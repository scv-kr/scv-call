use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use scv_call_relay::auth::{PermanentRelayError, RelayAuth};
use scv_call_relay::tunnel::{TunnelEvent, tunnel_id_for};
use scv_call_server::{ServerConfig, serve};
use serde_json::{Value, json};

use crate::cli::{DEFAULT_RELAY_PORT, ServiceCommand};
use crate::{EXIT_OK, EXIT_RELAY_STOPPED, relay_public_url, relay_run};

pub(crate) const EXIT_NO_RELAY_ACCOUNT: u8 = 78;
const UNIT_NAME: &str = "scv-call.service";
const SERVICE_STATE_FILE: &str = "service-state.json";
/// Product limit for one systemctl/loginctl call; the timeout message names it.
const SERVICE_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const SERVICE_LOCK_FILE: &str = "service.lock";

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temporary_path(path: &Path) -> PathBuf {
    let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!("tmp-{}-{id}", std::process::id()))
}

pub(crate) async fn command(
    state_dir: &Path,
    command: ServiceCommand,
    machine: bool,
) -> Result<u8> {
    match command {
        ServiceCommand::Run => run(state_dir).await,
        ServiceCommand::Install => {
            let value = install_and_start(state_dir, InstallMode::Explicit, machine)?;
            if machine {
                println!("{value}");
            } else {
                println!("Installed: {}", value["unit"].as_str().unwrap_or_default());
                println!(
                    "Public URL: {}",
                    value["public_url"].as_str().unwrap_or_default()
                );
                print_linger_hint(&value);
            }
            Ok(EXIT_OK)
        }
        ServiceCommand::Status => {
            let (value, stop) = status_with_stop(state_dir)?;
            print_status(&value, machine, stop.as_ref());
            Ok(EXIT_OK)
        }
        ServiceCommand::Uninstall => {
            let value = uninstall(state_dir)?;
            if machine {
                println!("{value}");
            } else {
                println!("scv-call.service: Removed");
            }
            Ok(EXIT_OK)
        }
    }
}

async fn run(state_dir: &Path) -> Result<u8> {
    if RelayAuth::enrolled_origin(state_dir)?.is_none() {
        eprintln!(
            "scv-call service: No relay account is logged in. Run `scv-call relay login` first."
        );
        return Ok(EXIT_NO_RELAY_ACCOUNT);
    }
    let public_base_url = public_base_url(state_dir)?;
    if let Err(err) = record_running_fingerprint(state_dir) {
        eprintln!("scv-call service: Failed to record executable fingerprint: {err:#}");
    }
    update_runtime_connected(state_dir, false)?;

    let server = serve(ServerConfig {
        bind: format!("127.0.0.1:{DEFAULT_RELAY_PORT}").parse()?,
        public_base_url,
        state_dir: state_dir.to_path_buf(),
    });
    let relay = relay_run(
        state_dir,
        DEFAULT_RELAY_PORT,
        None,
        false,
        false,
        |event| match event {
            TunnelEvent::Ready { .. } => reset_runtime_status(state_dir, true),
            TunnelEvent::Disconnected { .. } | TunnelEvent::Stopped { .. } => {
                update_runtime_connected(state_dir, false)
            }
            // The old connection still serves requests; only logged.
            TunnelEvent::ReplacementFailed { .. } => Ok(()),
        },
    );
    // Approval watching is best effort and never stops the service.
    let _approver = scv_call_approver::spawn(state_dir.to_path_buf());
    tokio::pin!(server);
    tokio::pin!(relay);
    let result = tokio::select! {
        result = &mut server => result.context("scv-call service OAuth server").map(|()| EXIT_OK),
        result = &mut relay => result,
    };
    if let Err(err) = update_runtime_connected(state_dir, false) {
        eprintln!("scv-call service: Failed to record relay status: {err:#}");
    }
    result
}

enum InstallMode {
    Explicit,
    Automatic,
}

fn lock_unit(unit: &Path) -> Result<fs::File> {
    let parent = unit
        .parent()
        .context("Failed to locate the systemd user unit directory")?;
    fs::create_dir_all(parent)?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(unit.with_extension("service.lock"))?;
    lock.lock()
        .context("Failed to acquire the service installation lock")?;
    Ok(lock)
}

fn state_lock_file(state_dir: &Path, name: &str) -> Result<fs::File> {
    fs::create_dir_all(state_dir)?;
    let path = state_dir.join(name);
    let file = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("Failed to open the state lock file: {}", path.display()))?;
    Ok(file)
}

pub(crate) fn lock_state(state_dir: &Path, name: &str) -> Result<fs::File> {
    let file = state_lock_file(state_dir, name)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(crate::connect::LoginBusy.into()),
        Err(fs::TryLockError::Error(err)) => Err(err.into()),
    }
}

fn write_unit(unit: &Path, contents: &str) -> Result<()> {
    use std::io::Write;
    let tmp = unit.with_extension(format!("service.tmp-{}", std::process::id()));
    let mut file = fs::File::create_new(&tmp)?;
    let result = file.write_all(contents.as_bytes()).and_then(|_| {
        drop(file);
        fs::rename(&tmp, unit)
    });
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result.with_context(|| format!("Failed to write the systemd user unit: {}", unit.display()))
}

fn install_and_start(state_dir: &Path, mode: InstallMode, machine: bool) -> Result<Value> {
    // With --json, stderr carries only the one JSON error object.
    let warn = |err: &anyhow::Error| {
        if !machine {
            eprintln!("scv-call service: Failed to record service status: {err:#}");
        }
    };
    let record_failure = |err: &anyhow::Error| {
        let message = format!("{err:#}");
        if let Err(state_err) = write_service_state(state_dir, "failed", Some(&message)) {
            warn(&state_err);
        }
    };
    let unit = unit_path().inspect_err(record_failure)?;
    let lock = lock_unit(&unit).inspect_err(record_failure)?;
    if let Err(err) = write_service_state(state_dir, "in_progress", None) {
        warn(&err);
    }
    let mut value = install_and_start_inner(state_dir, mode, &unit).inspect_err(record_failure)?;
    if let Err(err) = clear_service_state(state_dir) {
        warn(&err);
    }
    drop(lock);
    if !value.is_null() {
        let (linger, linger_command) = linger_status()?;
        value["linger"] = json!(linger);
        value["linger_command"] = json!(linger_command);
    }
    Ok(value)
}

fn same_binary(left: &Path, right: &Path) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn install_and_start_inner(state_dir: &Path, mode: InstallMode, unit: &Path) -> Result<Value> {
    let exe = std::env::current_exe().context("Failed to locate the current executable")?;
    let exe = installed_path(&exe);
    if matches!(mode, InstallMode::Automatic) && unit.try_exists()? {
        let installed_exe = unit_executable(unit, state_dir)?;
        if same_binary(&installed_exe, &exe) {
            ensure_running(state_dir, unit)?;
            return Ok(Value::Null);
        }
    }
    let public_url = public_base_url(state_dir)?;
    let absolute =
        fs::canonicalize(state_dir).context("Failed to resolve the service state directory")?;
    write_unit(unit, &unit_contents(&exe, &absolute))?;
    complete_install(state_dir, &exe, "daemon-reload")?;
    Ok(json!({
        "installed": true,
        "unit": unit,
        "public_url": public_url,
    }))
}

fn complete_install(state_dir: &Path, exe: &Path, next: &str) -> Result<()> {
    let steps: &[&[&str]] = &[
        &["daemon-reload"],
        &["enable", UNIT_NAME],
        &["restart", UNIT_NAME],
    ];
    let pending = pending_install_path(state_dir);
    let start = steps
        .iter()
        .position(|args| args[0] == next)
        .with_context(|| {
            format!(
                "Invalid pending service installation step {next:?} in {}; run `scv-call service install` to start over",
                pending.display()
            )
        })?;
    for args in &steps[start..] {
        write_json_atomic(&pending, &json!(args[0]))?;
        systemctl(args)?;
    }
    write_install_fingerprint(state_dir, &fingerprint(exe)?)?;
    fs::remove_file(pending)?;
    Ok(())
}

pub(crate) fn status_json(state_dir: &Path) -> Result<Value> {
    Ok(status_with_stop(state_dir)?.0)
}

fn status_with_stop(state_dir: &Path) -> Result<(Value, Option<RelayStop>)> {
    let unit = unit_path()?;
    let _lock = match fs::File::open(unit.with_extension("service.lock")) {
        Ok(file) => {
            file.lock_shared()
                .context("Failed to acquire the service status read lock")?;
            Some(file)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    status_locked(state_dir, &unit)
}

fn status_locked(state_dir: &Path, unit: &Path) -> Result<(Value, Option<RelayStop>)> {
    let installed = unit.try_exists()?;
    if installed {
        unit_executable(unit, state_dir)?;
    }
    let active = is_active()?;
    let public_url = maybe_public_base_url(state_dir)?;
    let runtime = read_runtime_status(state_dir)?;
    let service_file = read_service_state(state_dir)?.filter(|s| !active || s["state"] != "failed");
    let service_state = service_file
        .as_ref()
        .and_then(|value| value["state"].as_str())
        .map(str::to_string);
    let service_error = service_file
        .as_ref()
        .and_then(|value| value["error"].as_str())
        .map(str::to_string);
    let stop = runtime.relay_stop();
    let device_revoked = stop.as_ref().is_some_and(|stop| stop.device_revoked);
    let next_step = next_step_for(
        service_state.as_deref(),
        service_error.as_deref(),
        stop.as_ref(),
    );
    let value = json!({
        "installed": installed,
        "active": active,
        "public_url": public_url,
        "relay_connected": active && runtime.connected && !device_revoked,
        "service_state": service_state,
        "service_error": service_error,
        "relay_error": stop.as_ref().map(|stop| stop.reason.clone()),
        "relay_device_revoked": device_revoked,
        "next_step": next_step,
    });
    Ok((value, stop))
}

pub(crate) fn restart_json(state_dir: &Path) -> Result<Value> {
    let unit = unit_path()?;
    let _lock = lock_unit(&unit)?;
    if unit.try_exists()? {
        unit_executable(&unit, state_dir)?;
    }
    systemctl(&["restart", UNIT_NAME])?;
    if read_service_state(state_dir)?.is_some_and(|s| s["state"] == "failed") {
        clear_service_state(state_dir)?;
    }
    let (mut value, _) = status_locked(state_dir, &unit)?;
    value["restarted"] = json!(true);
    Ok(value)
}

/// After `scv-call update` replaced `exe`: restart the service when its unit
/// runs that same file for `state_dir` and it is running. Returns whether it
/// restarted. An inactive service picks the new binary up when it next starts.
pub(crate) fn restart_if_running(state_dir: &Path, exe: &Path) -> Result<bool> {
    let unit = unit_path()?;
    let _lock = lock_unit(&unit)?;
    if !unit.try_exists()? {
        return Ok(false);
    }
    let Ok(installed) = unit_executable(&unit, state_dir) else {
        return Ok(false);
    };
    let same = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if same(&installed) != same(exe) || !is_active()? {
        return Ok(false);
    }
    systemctl(&["restart", UNIT_NAME])?;
    Ok(true)
}

fn uninstall(state_dir: &Path) -> Result<Value> {
    let unit = unit_path()?;
    let _lock = lock_unit(&unit)?;
    if unit.exists() {
        unit_executable(&unit, state_dir)?;
        systemctl(&["disable", "--now", UNIT_NAME])?;
        match fs::remove_file(&unit) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("Failed to remove the systemd user unit: {}", unit.display())
                });
            }
        }
        // Only a removed unit needs systemd to reload; without one there is
        // nothing to tell systemd, and its user bus may not even be running.
        systemctl(&["daemon-reload"])?;
    }
    for path in [
        runtime_path(state_dir),
        install_fingerprint_path(state_dir),
        pending_install_path(state_dir),
        service_state_path(state_dir),
    ] {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("Failed to remove {}", path.display()));
            }
        }
    }
    Ok(json!({ "installed": false }))
}

pub(crate) fn spawn_autostart(state_dir: &Path) {
    let state_dir = state_dir.to_path_buf();
    tokio::spawn(async move {
        let record_dir = state_dir.clone();
        match tokio::task::spawn_blocking(move || autostart(&state_dir)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                eprintln!("scv-call mcp: Failed to start the service automatically: {err:#}")
            }
            Err(err) => {
                let message = format!("{err}");
                let _ = write_service_state(&record_dir, "failed", Some(&message));
                eprintln!("scv-call mcp: Automatic service startup task failed: {message}");
            }
        }
    });
}

/// Automatic install/start (from `scv-call mcp` or a login) only manages the
/// default state dir. `scv-call.service` is a single per-user unit, so a run with
/// another `--state-dir` (tests, experiments) must not replace it; that case
/// still has the explicit `scv-call service install`.
pub(crate) fn manages_automatically(state_dir: &Path) -> bool {
    let default = std::env::var_os("HOME").map_or_else(
        || PathBuf::from(".scv-call"),
        |home| PathBuf::from(home).join(".scv-call"),
    );
    let canonical = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical(state_dir) == canonical(&default)
}

pub(crate) fn status_for_connect(state_dir: &Path) -> (Value, Option<RelayStop>) {
    match status_with_stop(state_dir) {
        Ok(value) => value,
        Err(err) => {
            let status_error = format!("{err:#}");
            let service_file = read_service_state(state_dir).ok().flatten();
            let service_state = service_file
                .as_ref()
                .and_then(|value| value["state"].as_str())
                .map(str::to_string);
            let recorded_error = service_file
                .as_ref()
                .and_then(|value| value["error"].as_str())
                .map(str::to_string);
            let service_error = recorded_error.or(Some(status_error));
            let stop = read_runtime_status(state_dir)
                .ok()
                .and_then(|runtime| runtime.relay_stop());
            let next_step = next_step_for(
                service_state.as_deref(),
                service_error.as_deref(),
                stop.as_ref(),
            );
            let value = json!({
                "installed": false,
                "active": false,
                "public_url": null,
                "relay_connected": false,
                "service_state": service_state,
                "service_error": service_error,
                "relay_error": stop.as_ref().map(|stop| stop.reason.clone()),
                "relay_device_revoked": stop.as_ref().is_some_and(|stop| stop.device_revoked),
                "next_step": next_step,
            });
            (value, stop)
        }
    }
}

/// After a relay login: install and start the service when it is managed
/// automatically. A failure is reported but does not undo the login.
pub(crate) fn after_login(state_dir: &Path) -> Option<String> {
    if !manages_automatically(state_dir) {
        return None;
    }
    if let Err(err) = autostart(state_dir) {
        let message = format!("{err:#}");
        let _ = write_service_state(state_dir, "failed", Some(&message));
        eprintln!("scv-call: Failed to install or start the service: {message}");
        return Some(message);
    }
    None
}

pub(crate) async fn after_login_async(state_dir: &Path) -> Option<String> {
    let state_dir = state_dir.to_path_buf();
    let record_dir = state_dir.clone();
    match tokio::task::spawn_blocking(move || after_login(&state_dir)).await {
        Ok(error) => error,
        Err(err) => {
            let message = format!("{err}");
            let _ = write_service_state(&record_dir, "failed", Some(&message));
            eprintln!("scv-call: Service installation or startup task failed: {message}");
            Some(message)
        }
    }
}

fn autostart(state_dir: &Path) -> Result<()> {
    if !manages_automatically(state_dir) || RelayAuth::enrolled_origin(state_dir)?.is_none() {
        return Ok(());
    }
    let _lock = match state_lock_file(state_dir, SERVICE_LOCK_FILE).and_then(|file| {
        file.lock()?;
        Ok(file)
    }) {
        Ok(lock) => lock,
        Err(err) => {
            let message = format!("{err:#}");
            let _ = write_service_state(state_dir, "failed", Some(&message));
            return Err(err);
        }
    };
    if !manages_automatically(state_dir) || RelayAuth::enrolled_origin(state_dir)?.is_none() {
        return Ok(());
    }
    // Only a revoked device needs a new login before the relay can run again.
    // Other permanent errors (endpoint, origin, grant) may be cured by an
    // update or a config change, so autostart still restarts the service.
    if relay_stop(state_dir)?.is_some_and(|stop| stop.device_revoked) {
        return Ok(());
    }
    install_and_start(state_dir, InstallMode::Automatic, false)?;
    Ok(())
}

fn installed_path(exe: &Path) -> PathBuf {
    let path = exe.to_string_lossy();
    PathBuf::from(path.strip_suffix(" (deleted)").unwrap_or(&path))
}

fn unit_arg(command: &mut &str) -> Result<String> {
    *command = command.trim_start();
    let value = if command.starts_with('"') {
        let mut stream = serde_json::Deserializer::from_str(command).into_iter::<String>();
        let value = stream
            .next()
            .context("Service command arguments are empty.")??;
        *command = &command[stream.byte_offset()..];
        value
    } else {
        let value = command
            .split_whitespace()
            .next()
            .context("Service command arguments are empty.")?;
        *command = &command[value.len()..];
        value.to_owned()
    };
    Ok(value.replace("%%", "%").replace("$$", "$"))
}

fn unit_executable(unit: &Path, requested: &Path) -> Result<PathBuf> {
    let contents = fs::read_to_string(unit)?;
    let mut command = contents
        .lines()
        .find_map(|line| line.trim().strip_prefix("ExecStart="))
        .context("Could not find the service ExecStart path.")?;
    let path = PathBuf::from(unit_arg(&mut command)?);
    if unit_arg(&mut command)? != "--state-dir" {
        bail!("Could not determine the installed service's state directory.");
    }
    let installed = PathBuf::from(unit_arg(&mut command)?);
    if !installed.is_absolute()
        || fs::canonicalize(&installed)
            .ok()
            .zip(fs::canonicalize(requested).ok())
            .is_none_or(|(a, b)| a != b)
    {
        return Err(crate::dev_mcp::ToolError::invalid_argument(
            "The service state directory does not match. Use the same --state-dir as the installed service. If it was installed with a relative path, reinstall with `scv-call service install`.",
        ).into());
    }
    if !path.is_absolute() {
        bail!("The service executable must use an absolute path.");
    }
    Ok(installed_path(&path))
}

fn fingerprint(exe: &Path) -> Result<Value> {
    let metadata = fs::metadata(exe)
        .with_context(|| format!("Failed to read executable metadata: {}", exe.display()))?;
    fingerprint_from(exe, &metadata)
}

fn fingerprint_from(exe: &Path, metadata: &fs::Metadata) -> Result<Value> {
    let modified = metadata
        .modified()
        .context("Failed to read the executable's modification time")?;
    Ok(json!({
        "exe_path": exe,
        "exe_mtime_ns": modified.duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos().to_string(),
        "exe_size": metadata.len(),
    }))
}

/// The running service records the binary it actually runs. Otherwise a
/// manual `systemctl --user restart` after an update leaves the install
/// fingerprint stale, and the next `scv-call` call restarts the service
/// again (`ensure_running`), cutting off a connected assistant.
fn record_running_fingerprint(state_dir: &Path) -> Result<()> {
    // systemd passes ExecStart's path as argv[0]; keep that spelling so it
    // matches what `ensure_running` reads from the unit.
    let exe = match std::env::args_os().next().map(PathBuf::from) {
        Some(path) if path.is_absolute() => path,
        _ => installed_path(
            &std::env::current_exe().context("Failed to locate the current executable")?,
        ),
    };
    // The running image, even if the path was replaced after it started.
    let metadata = fs::metadata("/proc/self/exe")
        .or_else(|_| fs::metadata(&exe))
        .with_context(|| format!("Failed to read executable metadata: {}", exe.display()))?;
    write_install_fingerprint(state_dir, &fingerprint_from(&exe, &metadata)?)
}

fn ensure_running(state_dir: &Path, unit: &Path) -> Result<()> {
    let exe = unit_executable(unit, state_dir)?;
    let pending = pending_install_path(state_dir);
    match fs::read(&pending) {
        Ok(bytes) => {
            let next: String = serde_json::from_slice(&bytes)
                .with_context(|| format!("Failed to parse JSON in {}", pending.display()))?;
            return complete_install(state_dir, &exe, &next);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("Failed to read {}", pending.display()));
        }
    }
    let current = fingerprint(&exe)?;
    let previous = read_install_fingerprint(state_dir)?;
    let upgraded = previous.as_ref().is_some_and(|old| {
        old["exe_path"] == current["exe_path"]
            && ((old["exe_mtime_ns"].is_string() && old["exe_mtime_ns"] != current["exe_mtime_ns"])
                || (old["exe_size"].is_u64() && old["exe_size"] != current["exe_size"]))
    });
    if upgraded {
        systemctl(&["restart", UNIT_NAME])?;
    } else if !is_active()? {
        systemctl(&["start", UNIT_NAME])?;
    } else if previous.is_none() {
        systemctl(&["restart", UNIT_NAME])?;
    }
    if previous.as_ref() != Some(&current) {
        write_install_fingerprint(state_dir, &current)?;
    }
    Ok(())
}

fn maybe_public_base_url(state_dir: &Path) -> Result<Option<String>> {
    if RelayAuth::enrolled_origin(state_dir)?.is_none() {
        return Ok(None);
    }
    public_base_url(state_dir).map(Some)
}

fn public_base_url(state_dir: &Path) -> Result<String> {
    let origin = RelayAuth::enrolled_origin(state_dir)?
        .context("No relay account is logged in. Run `scv-call relay login` first.")?;
    let auth = RelayAuth::open(state_dir, &origin)?;
    let account = auth
        .account()
        .context("No relay account is logged in. Run `scv-call relay login` first.")?;
    let tunnel_id = tunnel_id_for(&account.user_id, &account.channel_id);
    Ok(relay_public_url(&account.origin, &tunnel_id))
}

fn unit_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("The HOME environment variable is required.")?;
    Ok(PathBuf::from(home)
        .join(".config/systemd/user")
        .join(UNIT_NAME))
}

fn unit_contents(exe: &Path, state_dir: &Path) -> String {
    let path = std::env::var_os("PATH").unwrap_or_default();
    format!(
        "[Unit]\n\
Description=scv-call MCP relay and OAuth server\n\
After=network-online.target\n\
Wants=network-online.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={} --state-dir {} service run\n\
Restart=always\n\
RestartSec=2\n\
Nice=10\n\
IOSchedulingClass=best-effort\n\
IOSchedulingPriority=7\n\
RestartPreventExitStatus={EXIT_RELAY_STOPPED} {EXIT_NO_RELAY_ACCOUNT}\n\
Environment={}\n\
\n\
[Install]\n\
WantedBy=default.target\n",
        exec_unit_quote(&installed_path(exe).to_string_lossy()),
        exec_unit_quote(&state_dir.to_string_lossy()),
        environment_unit_quote(&format!("PATH={}", path.to_string_lossy())),
    )
}

fn exec_unit_quote(value: &str) -> String {
    unit_quote(value, true)
}

fn environment_unit_quote(value: &str) -> String {
    unit_quote(value, false)
}

fn unit_quote(value: &str, escape_dollars: bool) -> String {
    let mut quoted = String::from("\"");
    for ch in value.chars() {
        match ch {
            '%' => quoted.push_str("%%"),
            '$' if escape_dollars => quoted.push_str("$$"),
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            // A raw control character would not read back (JSON strings
            // refuse it); systemd and JSON both accept \uXXXX.
            ch if ch.is_control() => quoted.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

fn systemctl_program() -> OsString {
    std::env::var_os("SCV_CALL_SYSTEMCTL").unwrap_or_else(|| OsString::from("systemctl"))
}

/// Debug builds let tests shorten the wait with SCV_CALL_TEST_SERVICE_COMMAND_TIMEOUT_MS so the
/// kill-on-timeout path is exercised without waiting the full product limit. Release builds
/// always use SERVICE_COMMAND_TIMEOUT.
fn service_command_timeout() -> Duration {
    if cfg!(debug_assertions)
        && let Some(ms) = std::env::var("SCV_CALL_TEST_SERVICE_COMMAND_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    SERVICE_COMMAND_TIMEOUT
}

fn command_output(command: &mut Command) -> io::Result<Output> {
    let deadline = Instant::now() + service_command_timeout();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    fn drain(
        mut pipe: impl Read + Send + 'static,
    ) -> std::sync::mpsc::Receiver<io::Result<Vec<u8>>> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = pipe.read_to_end(&mut bytes).map(|_| bytes);
            let _ = tx.send(result);
        });
        rx
    }
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let timeout = || {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "The service command exceeded the 10-second timeout.",
        )
    };
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            child.wait()?;
            return Err(timeout());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let remaining = || deadline.saturating_duration_since(Instant::now());
    Ok(Output {
        status,
        stdout: stdout.recv_timeout(remaining()).map_err(|_| timeout())??,
        stderr: stderr.recv_timeout(remaining()).map_err(|_| timeout())??,
    })
}

fn systemctl_output(args: &[&str]) -> Result<Output> {
    command_output(
        Command::new(systemctl_program())
            .env("LC_ALL", "C")
            .arg("--user")
            .args(args),
    )
    .with_context(|| format!("Failed to run systemctl --user {}", args.join(" ")))
}

fn systemctl(args: &[&str]) -> Result<()> {
    let output = systemctl_output(args)?;
    if !output.status.success() {
        bail!(
            "systemctl --user {} failed ({}): {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn is_active() -> Result<bool> {
    let output = systemctl_output(&["is-active", "--quiet", UNIT_NAME])?;
    if output.status.success() {
        return Ok(true);
    }
    if matches!(output.status.code(), Some(3 | 4)) {
        return Ok(false);
    }
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    if diagnostic.lines().any(|line| {
        line.starts_with("Failed to connect to bus:")
            || line.starts_with("Failed to connect to user scope bus")
    }) {
        return Err(crate::dev_mcp::ToolError::new(
            "systemd_user_session_unavailable",
            "Cannot reach the systemd user session. Run this as the service user in a login session where `systemctl --user status` works.",
        )
        .into());
    }
    bail!(
        "systemctl --user is-active scv-call.service failed ({}): {}",
        output.status,
        diagnostic.trim()
    )
}

fn linger_status() -> Result<(Option<bool>, Option<String>)> {
    let Some(user) = std::env::var_os("USER").or_else(|| std::env::var_os("LOGNAME")) else {
        return Ok((None, None));
    };
    let loginctl =
        std::env::var_os("SCV_CALL_LOGINCTL").unwrap_or_else(|| OsString::from("loginctl"));
    let output = match command_output(
        Command::new(loginctl)
            .arg("show-user")
            .arg(&user)
            .arg("--property=Linger")
            .arg("--value"),
    ) {
        Ok(output) => output,
        Err(err) if err.kind() == io::ErrorKind::TimedOut => {
            eprintln!(
                "Warning: loginctl timed out; could not check whether lingering is enabled: {err}"
            );
            return Ok((None, None));
        }
        Err(_) => return Ok((None, None)),
    };
    if !output.status.success() {
        return Ok((None, None));
    }
    Ok(match String::from_utf8_lossy(&output.stdout).trim() {
        "yes" => (Some(true), None),
        "no" => (
            Some(false),
            Some(format!("loginctl enable-linger {}", user.to_string_lossy())),
        ),
        _ => (None, None),
    })
}

fn print_linger_hint(value: &Value) {
    if value["linger"].as_bool() == Some(false) {
        println!(
            "To keep scv-call.service running after logout, enable lingering with the following command:"
        );
        if let Some(command) = value["linger_command"].as_str() {
            println!("{command}");
        }
    }
}

fn runtime_path(state_dir: &Path) -> PathBuf {
    state_dir.join("service.json")
}

fn service_state_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SERVICE_STATE_FILE)
}

fn install_fingerprint_path(state_dir: &Path) -> PathBuf {
    state_dir.join("service-install.json")
}

fn pending_install_path(state_dir: &Path) -> PathBuf {
    state_dir.join("service-install-pending.json")
}

fn write_json_atomic(path: &Path, payload: &Value) -> Result<()> {
    let parent = path
        .parent()
        .context("Failed to locate the state file's parent directory")?;
    fs::create_dir_all(parent)?;
    let temporary = temporary_path(path);
    let result = fs::write(&temporary, serde_json::to_vec(payload)?)
        .and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        // Never leave `*.tmp-<pid>-<n>` files behind in the state directory.
        let _ = fs::remove_file(&temporary);
    }
    result.with_context(|| format!("Failed to write {}", path.display()))
}

fn write_service_state(state_dir: &Path, state: &str, error: Option<&str>) -> Result<()> {
    let payload = json!({ "state": state, "error": error });
    write_json_atomic(&service_state_path(state_dir), &payload)
}

fn clear_service_state(state_dir: &Path) -> Result<()> {
    match fs::remove_file(service_state_path(state_dir)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| {
            format!(
                "Failed to remove {}",
                service_state_path(state_dir).display()
            )
        }),
    }
}

fn read_service_state(state_dir: &Path) -> Result<Option<Value>> {
    let path = service_state_path(state_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("Failed to read {}", path.display())),
    };
    let value: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("Failed to parse JSON in {}", path.display()))?;
    Ok(Some(value))
}

fn write_runtime_status(state_dir: &Path, connected: bool) -> Result<()> {
    // Runtime status only records liveness; the install fingerprint lives in
    // its own file so daemon writes never race with install_and_start.
    let payload = json!({ "relay_connected": connected });
    write_json_atomic(&runtime_path(state_dir), &payload)
}

pub(crate) fn clear_relay_stop(state_dir: &Path) -> Result<()> {
    let path = runtime_path(state_dir);
    if path.try_exists()? {
        let value: Value = serde_json::from_slice(&fs::read(path)?)?;
        if value.get("relay_error").is_some() {
            reset_runtime_status(state_dir, false)?;
        }
    }
    Ok(())
}

fn reset_runtime_status(state_dir: &Path, connected: bool) -> Result<()> {
    write_runtime_status(state_dir, connected)
}

fn update_runtime_connected(state_dir: &Path, connected: bool) -> Result<()> {
    let path = runtime_path(state_dir);
    let mut value: Value = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("Failed to parse JSON in {}", path.display()))?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => json!({}),
        Err(err) => return Err(err).with_context(|| format!("Failed to read {}", path.display())),
    };
    if value.is_null() {
        value = json!({});
    }
    if !value.is_object() {
        bail!("Expected a JSON object in {}", path.display());
    }
    value["relay_connected"] = json!(connected);
    write_json_atomic(&path, &value)
}

pub(crate) fn mark_relay_ready(state_dir: &Path) -> Result<()> {
    reset_runtime_status(state_dir, true)
}

pub(crate) fn record_relay_permanent_error(
    state_dir: &Path,
    error: PermanentRelayError,
    kid: &str,
) -> Result<()> {
    let payload = json!({
        "relay_connected": false,
        "relay_error": error.to_string(),
        "relay_error_permanent": true,
        "relay_error_kind": permanent_error_kind(error),
        "relay_error_kid": kid,
    });
    write_json_atomic(&runtime_path(state_dir), &payload)
}

fn permanent_error_kind(error: PermanentRelayError) -> &'static str {
    match error {
        PermanentRelayError::DeviceRevoked => "device_revoked",
        PermanentRelayError::Forbidden => "forbidden",
        PermanentRelayError::OriginForbidden => "origin_forbidden",
        PermanentRelayError::NotFound => "not_found",
        PermanentRelayError::InvalidInput => "invalid_input",
        PermanentRelayError::InvalidGrant => "invalid_grant",
    }
}

#[derive(Default)]
struct RuntimeStatus {
    connected: bool,
    relay_error: Option<String>,
    relay_permanent: bool,
    relay_kind: Option<String>,
}

pub(crate) struct RelayStop {
    pub reason: String,
    kind: Option<String>,
    pub device_revoked: bool,
}

impl RuntimeStatus {
    fn relay_stop(&self) -> Option<RelayStop> {
        if !self.relay_permanent {
            return None;
        }
        let reason = self.relay_error.clone()?;
        Some(RelayStop {
            reason,
            kind: self.relay_kind.clone(),
            device_revoked: self.relay_kind.as_deref() == Some("device_revoked"),
        })
    }
}

pub(crate) fn relay_stop(state_dir: &Path) -> Result<Option<RelayStop>> {
    Ok(read_runtime_status(state_dir)?.relay_stop())
}

impl RelayStop {
    fn guidance(&self) -> &'static str {
        match self.kind.as_deref() {
            Some("not_found") => {
                "Update scv-call and check the relay URL, then run `scv-call service install` (it restarts the service)."
            }
            Some("forbidden" | "origin_forbidden" | "invalid_input") => {
                "Check the relay URL and origin settings, then run `scv-call service install` (it restarts the service)."
            }
            _ => {
                "Run `scv-call relay login --new-key` to enroll a new device key, then check `scv-call service status`."
            }
        }
    }

    pub(crate) fn next_step(&self) -> String {
        format!(
            "Relay stopped permanently: {}. {}",
            self.reason,
            self.guidance()
        )
    }
}

pub(crate) fn service_install_next_step(error: &str) -> String {
    format!(
        "Service installation/start failed: {error}. Fix the cause and run `scv-call service install` again, then check `scv-call service status`."
    )
}

pub(crate) fn service_in_progress_next_step() -> String {
    "Service installation/start is in progress; call `scv-call service status` again when it finishes."
        .to_string()
}

pub(crate) fn next_step_for(
    service_state: Option<&str>,
    service_error: Option<&str>,
    stop: Option<&RelayStop>,
) -> Option<String> {
    if let Some(stop) = stop {
        return Some(stop.next_step());
    }
    match service_state {
        Some("failed") => Some(service_install_next_step(
            service_error.unwrap_or("unknown error"),
        )),
        Some("in_progress") => Some(service_in_progress_next_step()),
        _ => None,
    }
}

fn write_install_fingerprint(state_dir: &Path, payload: &Value) -> Result<()> {
    write_json_atomic(&install_fingerprint_path(state_dir), payload)
}

fn read_install_fingerprint(state_dir: &Path) -> Result<Option<Value>> {
    let path = install_fingerprint_path(state_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("Failed to read {}", path.display())),
    };
    let value: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("Failed to parse JSON in {}", path.display()))?;
    Ok(Some(value))
}

fn read_runtime_status(state_dir: &Path) -> Result<RuntimeStatus> {
    let path = runtime_path(state_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RuntimeStatus::default());
        }
        Err(err) => return Err(err).with_context(|| format!("Failed to read {}", path.display())),
    };
    let value: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("Failed to parse JSON in {}", path.display()))?;
    if let Some(kid) = value["relay_error_kid"].as_str() {
        let Some(origin) = RelayAuth::enrolled_origin(state_dir)? else {
            return Ok(RuntimeStatus::default());
        };
        if !state_dir.join("relay/device.json").try_exists()?
            || RelayAuth::open(state_dir, &origin)?.key().kid() != kid
        {
            return Ok(RuntimeStatus::default());
        }
    }
    Ok(RuntimeStatus {
        connected: value["relay_connected"].as_bool().unwrap_or(false),
        relay_error: value["relay_error"].as_str().map(str::to_string),
        relay_permanent: value["relay_error_permanent"].as_bool().unwrap_or(false),
        relay_kind: value["relay_error_kind"].as_str().map(str::to_string),
    })
}

fn print_status(value: &Value, machine: bool, stop: Option<&RelayStop>) {
    if machine {
        println!("{value}");
        return;
    }
    println!(
        "Installation: {}",
        if value["installed"] == true {
            "Installed"
        } else {
            "Not installed"
        }
    );
    println!(
        "Runtime status: {}",
        if value["active"] == true {
            "Running"
        } else {
            "Stopped"
        }
    );
    println!(
        "Relay connection: {}",
        if value["relay_connected"] == true {
            "Connected"
        } else {
            "Disconnected"
        }
    );
    if let Some(url) = value["public_url"].as_str() {
        println!("Public URL: {url}");
    }
    match value["service_state"].as_str() {
        Some("in_progress") => println!("Service status: Installation/start in progress"),
        Some("failed") => println!("Service status: Installation/start failed"),
        _ => {}
    }
    // Recorded errors carry systemctl and relay text: escape it for the terminal.
    if let Some(error) = value["service_error"].as_str() {
        println!("Service error: {}", crate::printable(error));
    }
    if let Some(stop) = stop {
        println!("Relay error: {}", crate::printable(&stop.reason));
        println!("Next step: {}", crate::printable(&stop.next_step()));
    } else if let Some(error) = value["service_error"].as_str()
        && value["service_state"].as_str() == Some("failed")
    {
        println!(
            "Next step: {}",
            crate::printable(&service_install_next_step(error))
        );
    } else if value["service_state"].as_str() == Some("in_progress") {
        println!("Next step: {}", service_in_progress_next_step());
    }
}

#[test]
fn unit_uses_replacement_path_after_deleted_executable() {
    let unit = unit_contents(Path::new("/opt/scv-call (deleted)"), Path::new("/state"));
    assert!(unit.contains(r#"ExecStart="/opt/scv-call" --state-dir"#));
    // Assistant builds and tests run as children of the service: keep them
    // behind the owner's own work.
    assert!(unit.contains("\nNice=10\n"));
    assert!(unit.contains("\nIOSchedulingClass=best-effort\nIOSchedulingPriority=7\n"));
}
