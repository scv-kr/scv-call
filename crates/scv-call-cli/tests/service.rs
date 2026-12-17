mod common;

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

use common::TempDir;
use serde_json::{Value, json};

struct FakeSystemctl {
    program: PathBuf,
    loginctl: PathBuf,
    log: PathBuf,
}

impl FakeSystemctl {
    fn new(dir: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt as _;

        let program = dir.join("fake-systemctl");
        let loginctl = dir.join("fake-loginctl");
        let log = dir.join("systemctl.log");
        std::fs::write(
            &program,
            "#!/bin/sh\n\
printf '%s\\n' \"$*\" >> \"$SCV_CALL_SYSTEMCTL_LOG\"\n\
if [ \"$2\" = \"$SCV_CALL_FAKE_FAIL_STEP\" ]; then exit 1; fi\n\
if [ \"$2\" = is-active ]; then\n\
  if [ \"${SCV_CALL_FAKE_ACTIVE:-0}\" = 1 ]; then exit 0; fi\n\
  exit 3\n\
fi\n\
exit 0\n",
        )
        .expect("write fake systemctl");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))
            .expect("make fake systemctl executable");
        std::fs::write(
            &loginctl,
            "#!/bin/sh\nprintf '%s\\n' \"${SCV_CALL_FAKE_LINGER:-yes}\"\n",
        )
        .expect("write fake loginctl");
        std::fs::set_permissions(&loginctl, std::fs::Permissions::from_mode(0o700))
            .expect("make fake loginctl executable");
        Self {
            program,
            loginctl,
            log,
        }
    }

    fn command_with_json(&self, state: &Path, home: &Path, machine: bool) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_scv-call"));
        command.arg("--state-dir").arg(state);
        if machine {
            command.arg("--json");
        }
        command
            .env("HOME", home)
            .env("SCV_CALL_SYSTEMCTL", &self.program)
            .env("SCV_CALL_LOGINCTL", &self.loginctl)
            .env("SCV_CALL_SYSTEMCTL_LOG", &self.log)
            .env_remove("SCV_CALL_FAKE_FAIL_STEP")
            .env("SCV_CALL_FAKE_ACTIVE", "0")
            .env("SCV_CALL_FAKE_LINGER", "yes")
            .env("USER", "scv-call-test");
        command
    }

    fn command(&self, state: &Path, home: &Path) -> Command {
        self.command_with_json(state, home, true)
    }

    fn human_command(&self, state: &Path, home: &Path) -> Command {
        self.command_with_json(state, home, false)
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

fn fake_relay_account(state_dir: &Path) {
    fake_relay_account_at_origin(state_dir, "https://scv.email");
}

fn fake_relay_account_at_origin(state_dir: &Path, origin: &str) {
    use std::os::unix::fs::PermissionsExt as _;

    let relay = state_dir.join("relay");
    std::fs::create_dir_all(&relay).expect("create relay state");
    let path = relay.join("account.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&json!({
            "origin": origin,
            "user_id": "u1",
            "channel_id": "c1",
        }))
        .unwrap(),
    )
    .expect("write fake relay account");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("protect fake relay account");
}

#[test]
fn permanent_relay_guidance_matches_error_kind() {
    let tmp = TempDir::new("relay-guidance");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(tmp.path());
    for (kind, guidance) in [
        ("not_found", "Update scv-call"),
        ("forbidden", "origin"),
        ("origin_forbidden", "origin"),
        ("invalid_input", "origin"),
        ("device_revoked", "new device key"),
        ("invalid_grant", "new device key"),
    ] {
        std::fs::write(
            state.join("service.json"),
            json!({
                "relay_error": "stopped", "relay_error_permanent": true, "relay_error_kind": kind
            })
            .to_string(),
        )
        .unwrap();
        for args in [
            ["service", "status"],
            ["relay", "status"],
            ["connect", "dots"],
        ] {
            for machine in [true, false] {
                let output = fake
                    .command_with_json(&state, &home, machine)
                    .env("SCV_CALL_BROWSER_CMD", "/usr/bin/true")
                    .args(args)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{kind} {args:?}: {output:?}");
                let stdout = String::from_utf8(output.stdout).unwrap();
                let step = if machine {
                    let value: Value = serde_json::from_str(&stdout).unwrap();
                    value["next_step"].as_str().unwrap().to_owned()
                } else {
                    stdout
                        .lines()
                        .find(|line| line.contains("stopped") && line.contains("scv-call "))
                        .unwrap_or_else(|| panic!("{kind} {args:?}: {stdout}"))
                        .to_owned()
                };
                let login = matches!(kind, "device_revoked" | "invalid_grant");
                assert_eq!(
                    step.contains("scv-call relay login --new-key"),
                    login,
                    "{kind} {args:?}: {step}"
                );
                assert_eq!(
                    step.contains("scv-call service install"),
                    !login,
                    "{kind} {args:?}: {step}"
                );
                assert!(step.contains(guidance), "{kind} {args:?}: {step}");
                if !login {
                    assert!(step.contains("relay URL"), "{step}");
                }
            }
        }
    }
}

#[test]
fn install_reports_linger_in_json_and_prints_it_only_for_humans() {
    let temp = TempDir::new("service-linger-output");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(temp.path());

    let output = fake
        .command(&state, &home)
        .args(["service", "install"])
        .env("SCV_CALL_FAKE_LINGER", "no")
        .output()
        .expect("run JSON service install");
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout)
        .expect("stdout must contain only one JSON value, without linger text");
    assert_eq!(value["linger"], false);
    assert_eq!(
        value["linger_command"],
        "loginctl enable-linger scv-call-test"
    );

    let output = fake
        .human_command(&state, &home)
        .args(["service", "install"])
        .env("SCV_CALL_FAKE_LINGER", "no")
        .output()
        .expect("run human service install");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("running after logout"));
    assert!(stdout.contains("loginctl enable-linger scv-call-test"));
}

#[test]
fn execstart_escapes_dollars_without_changing_environment_dollars() {
    let temp = TempDir::new("service-exec-quoting");
    let state = temp.path().join("state$bucket%");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(temp.path());
    let path = std::env::var("PATH").unwrap();

    let output = fake
        .command(&state, &home)
        .args(["service", "install"])
        .env("PATH", format!("/opt/scv-call$bin/%:{path}"))
        .output()
        .expect("run service install");
    assert!(output.status.success());
    let unit = std::fs::read_to_string(home.join(".config/systemd/user/scv-call.service"))
        .expect("read installed unit");
    assert!(unit.contains("state$$bucket%%"), "{unit}");
    assert!(
        unit.contains("Environment=\"PATH=/opt/scv-call$bin/%%:"),
        "{unit}"
    );
}

#[test]
fn install_linger_probe_does_not_clear_a_later_install_failure() {
    let tmp = TempDir::new("service-overlapping-installs");
    let home = tmp.path().join("home");
    let state = home.join(".scv-call");
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(tmp.path());
    std::fs::write(
        &fake.loginctl,
        "#!/bin/sh\nSCV_CALL_SYSTEMCTL=/bin/false \"$SCV_TEST_EXE\" --state-dir \"$HOME/.scv-call\" service install || echo yes\n",
    )
    .unwrap();
    let output = fake
        .command(&state, &home)
        .env("SCV_TEST_EXE", env!("CARGO_BIN_EXE_scv-call"))
        .args(["service", "install"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["linger"], true);
    let recorded: Value =
        serde_json::from_slice(&std::fs::read(state.join("service-state.json")).unwrap()).unwrap();
    assert_eq!(recorded["state"], "failed");
    assert!(
        recorded["error"]
            .as_str()
            .unwrap()
            .contains("daemon-reload")
    );
}

#[test]
fn service_run_rejects_non_object_runtime_state_without_panicking() {
    let temp = TempDir::new("service-bad-runtime");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    fake_relay_account_at_origin(&state, "http://127.0.0.1:9");
    let fake = FakeSystemctl::new(temp.path());
    let path = state.join("service.json");
    std::fs::write(&path, "[]").unwrap();
    let output = fake
        .human_command(&state, &home)
        .args(["service", "run"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("service.json"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "[]");
}

#[test]
fn service_run_clears_runtime_status_when_server_startup_fails() {
    let temp = TempDir::new("service-server-startup-error");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    fake_relay_account_at_origin(&state, "http://127.0.0.1:9");
    std::fs::write(state.join("service.json"), r#"{"relay_connected":true,"relay_error":"revoked","relay_error_permanent":true,"relay_error_kind":"device_revoked"}"#).unwrap();
    let _occupied = match std::net::TcpListener::bind("127.0.0.1:8787") {
        Ok(listener) => Some(listener),
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => None,
        Err(err) => panic!("bind service regression port: {err}"),
    };
    let fake = FakeSystemctl::new(temp.path());

    let output = fake
        .command(&state, &home)
        .args(["service", "run"])
        .output()
        .expect("run service with an occupied server port");
    assert!(!output.status.success());
    let status: Value =
        serde_json::from_slice(&std::fs::read(state.join("service.json")).unwrap()).unwrap();
    assert_eq!(status["relay_connected"], false);
    assert_eq!(status["relay_error"], "revoked");
}

#[test]
fn install_error_stays_json_when_service_state_cannot_be_written() {
    let home = TempDir::new("service-error-json");
    let state = home.path().join("state");
    std::fs::write(&state, b"not a directory").unwrap();
    let output = FakeSystemctl::new(home.path())
        .command(&state, home.path())
        .args(["service", "install"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let error: Value = serde_json::from_slice(&output.stderr)
        .unwrap_or_else(|err| panic!("{err}: {}", String::from_utf8_lossy(&output.stderr)));
    assert!(error["error"]["code"].is_string());
    assert!(error["error"]["message"].is_string());
}

#[test]
fn install_refuses_a_missing_relay_account_without_calling_systemctl() {
    let temp = TempDir::new("service-no-account");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let fake = FakeSystemctl::new(temp.path());

    let output = fake
        .command(&state, &home)
        .args(["service", "install"])
        .output()
        .expect("run service install");

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("\"code\":\"internal\""));
    assert!(!home.join(".config/systemd/user/scv-call.service").exists());
    assert!(!fake.log.exists());
}

#[test]
fn install_writes_the_snapshot_unit_and_enables_it_now() {
    let temp = TempDir::new("service-install");
    let state = temp.path().join("state with space");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(temp.path());

    let output = fake
        .command(&state, &home)
        .args(["service", "install"])
        .output()
        .expect("run service install");
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let unit = std::fs::read_to_string(home.join(".config/systemd/user/scv-call.service"))
        .expect("read installed unit");
    let normalized = unit
        .replace(
            &std::fs::read_link(env!("CARGO_BIN_EXE_scv-call"))
                .unwrap_or_else(|_| PathBuf::from(env!("CARGO_BIN_EXE_scv-call")))
                .to_string_lossy()
                .into_owned(),
            "<SCV_CALL>",
        )
        .replace(
            &PathBuf::from(env!("CARGO_BIN_EXE_scv-call"))
                .to_string_lossy()
                .into_owned(),
            "<SCV_CALL>",
        )
        .replace(&state.to_string_lossy().into_owned(), "<STATE_DIR>")
        .replace(&std::env::var("PATH").unwrap_or_default(), "<PATH>");
    let snapshot = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/scv-call.service"),
    )
    .expect("read unit snapshot");
    assert_eq!(normalized, snapshot);
    assert_eq!(
        fake.calls(),
        [
            "--user daemon-reload",
            "--user enable scv-call.service",
            "--user restart scv-call.service",
        ]
    );
}

#[test]
fn service_run_without_an_account_exits_78_for_restart_prevention() {
    let temp = TempDir::new("service-run-no-account");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let fake = FakeSystemctl::new(temp.path());

    let output = fake
        .command(&state, &home)
        .args(["service", "run"])
        .output()
        .expect("run hidden service command");

    assert_eq!(output.status.code(), Some(78));
    assert!(String::from_utf8_lossy(&output.stderr).contains("No relay account is logged in"));
    assert!(!fake.log.exists());
}

struct TestMcp {
    child: Child,
    stdin: ChildStdin,
    lines: std::io::Lines<BufReader<std::process::ChildStdout>>,
}

impl TestMcp {
    fn spawn(fake: &FakeSystemctl, state: &Path, home: &Path) -> Self {
        Self::spawn_with_state_env(fake, state, home, false)
    }

    fn spawn_with_state_env(
        fake: &FakeSystemctl,
        state: &Path,
        home: &Path,
        set_state_env: bool,
    ) -> Self {
        let mut command = fake.command(state, home);
        if set_state_env {
            command.env("SCV_CALL_STATE_DIR", state);
        }
        Self::from_command(command)
    }

    fn from_command(mut command: Command) -> Self {
        let mut child = command
            .args(["mcp", "--admin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn scv-call mcp");
        let stdin = child.stdin.take().expect("mcp stdin");
        let stdout = child.stdout.take().expect("mcp stdout");
        Self {
            child,
            stdin,
            lines: BufReader::new(stdout).lines(),
        }
    }

    fn initialize(&mut self) -> Value {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2025-03-26"},
        });
        writeln!(self.stdin, "{request}").unwrap();
        self.stdin.flush().unwrap();
        serde_json::from_str(&self.lines.next().unwrap().unwrap()).unwrap()
    }

    fn call_tool(&mut self, id: i64, name: &str, arguments: Value) -> Value {
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        });
        writeln!(self.stdin, "{request}").unwrap();
        self.stdin.flush().unwrap();
        let response: Value = serde_json::from_str(&self.lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(response["result"]["isError"], false, "{response}");
        response["result"]["structuredContent"].clone()
    }
}

impl Drop for TestMcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for_call(fake: &FakeSystemctl, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if fake.calls().iter().any(|call| call == expected) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("missing {expected:?}; calls={:?}", fake.calls());
}

#[test]
fn mcp_initialize_installs_a_missing_unit_without_blocking_the_response() {
    let temp = TempDir::new("service-mcp-install");
    // Automatic install/start only manages the default state dir ($HOME/.scv-call).
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(temp.path());
    let mut mcp = TestMcp::spawn(&fake, &state, &home);

    let response = mcp.initialize();
    assert!(response["result"]["serverInfo"].is_object());
    wait_for_call(&fake, "--user daemon-reload");
    wait_for_call(&fake, "--user restart scv-call.service");
    assert!(home.join(".config/systemd/user/scv-call.service").is_file());
}

#[test]
fn mcp_initialize_leaves_a_non_default_state_dir_alone() {
    let temp = TempDir::new("service-mcp-other-state");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(temp.path());
    // The override must not turn a temporary directory into the automatic
    // management target: only $HOME/.scv-call is managed automatically.
    let mut mcp = TestMcp::spawn_with_state_env(&fake, &state, &home, true);

    let response = mcp.initialize();
    assert!(response["result"]["serverInfo"].is_object());
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    assert!(!home.join(".config/systemd/user/scv-call.service").exists());
}

#[test]
fn mcp_initialize_resumes_failed_install_without_repeating_completed_steps() {
    let steps = [
        "--user daemon-reload",
        "--user enable scv-call.service",
        "--user restart scv-call.service",
    ];
    for (index, failed) in ["daemon-reload", "enable", "restart"].iter().enumerate() {
        let temp = TempDir::new("service-resume-install");
        let home = temp.path().join("home");
        let state = home.join(".scv-call");
        fake_relay_account(&state);
        let fake = FakeSystemctl::new(temp.path());
        let install = fake
            .command(&state, &home)
            .env("SCV_CALL_FAKE_FAIL_STEP", failed)
            .args(["service", "install"])
            .output()
            .unwrap();
        assert!(!install.status.success());
        assert_eq!(fake.calls(), &steps[..=index]);

        std::fs::write(&fake.log, "").unwrap();
        let mut retry = TestMcp::spawn(&fake, &state, &home);
        assert!(retry.initialize()["result"]["serverInfo"].is_object());
        wait_for_call(&fake, "--user restart scv-call.service");
        let deadline = Instant::now() + Duration::from_secs(20);
        while state.join("service-state.json").exists() {
            assert!(
                Instant::now() < deadline,
                "install did not finish: {failed}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(fake.calls(), &steps[index..]);
        assert!(state.join("service-install.json").is_file());
        drop(retry);

        std::fs::write(&fake.log, "").unwrap();
        let mut next = TestMcp::spawn(&fake, &state, &home);
        assert!(next.initialize()["result"]["serverInfo"].is_object());
        wait_for_call(&fake, "--user start scv-call.service");
        assert_eq!(
            fake.calls(),
            [
                "--user is-active --quiet scv-call.service",
                "--user start scv-call.service",
            ]
        );
    }
}

#[test]
fn mcp_initialize_starts_an_inactive_existing_unit() {
    let temp = TempDir::new("service-mcp-start");
    // Automatic install/start only manages the default state dir ($HOME/.scv-call).
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    let unit = home.join(".config/systemd/user/scv-call.service");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(temp.path());
    let install = fake
        .command(&state, &home)
        .args(["service", "install"])
        .output()
        .expect("seed service install fingerprint");
    assert!(install.status.success());
    assert!(unit.is_file());
    std::fs::write(temp.path().join("systemctl.log"), "").unwrap();
    let mut mcp = TestMcp::spawn(&fake, &state, &home);

    let response = mcp.initialize();
    assert!(response["result"]["serverInfo"].is_object());
    wait_for_call(&fake, "--user is-active --quiet scv-call.service");
    wait_for_call(&fake, "--user start scv-call.service");
    assert!(!fake.calls().iter().any(|call| call.contains("enable")));
}

#[test]
fn mcp_initialize_restarts_active_unit_once_when_install_fingerprint_is_missing() {
    let temp = TempDir::new("service-mcp-upgrade-missing");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    let unit = home.join(".config/systemd/user/scv-call.service");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    let installed = std::fs::canonicalize(env!("CARGO_BIN_EXE_scv-call")).unwrap();
    let original = format!("ExecStart={installed:?} --state-dir {state:?} service run\n");
    std::fs::write(&unit, &original).unwrap();
    std::fs::write(state.join("service.json"), r#"{"relay_connected":true}"#).unwrap();
    assert!(!state.join("service-install.json").exists());
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(temp.path());
    let spawn_active = || {
        let mut command = fake.command(&state, &home);
        command.env("SCV_CALL_FAKE_ACTIVE", "1");
        TestMcp::from_command(command)
    };
    let mut mcp = spawn_active();

    let response = mcp.initialize();
    assert!(response["result"]["serverInfo"].is_object());
    wait_for_call(&fake, "--user restart scv-call.service");
    let fingerprint = state.join("service-install.json");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !fingerprint.is_file() {
        assert!(Instant::now() < deadline, "missing install fingerprint");
        std::thread::sleep(Duration::from_millis(20));
    }
    let recorded: Value = serde_json::from_slice(&std::fs::read(fingerprint).unwrap()).unwrap();
    assert_eq!(recorded["exe_path"], installed.to_str().unwrap());
    assert_eq!(std::fs::read_to_string(&unit).unwrap(), original);
    drop(mcp);
    std::fs::write(&fake.log, "").unwrap();
    let mut next = spawn_active();
    assert!(next.initialize()["result"]["serverInfo"].is_object());
    wait_for_call(&fake, "--user is-active --quiet scv-call.service");
    assert!(!fake.calls().iter().any(|call| call.contains("restart")));
}

#[test]
fn explicit_install_replaces_other_binary_and_restarts() {
    let temp = TempDir::new("service-explicit-replace");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    let unit = home.join(".config/systemd/user/scv-call.service");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    std::fs::write(&unit, "ExecStart=/old/scv-call service run\n").unwrap();
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(temp.path());
    let output = fake
        .command(&state, &home)
        .env("SCV_CALL_FAKE_ACTIVE", "1")
        .args(["service", "install"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let exe = std::fs::canonicalize(env!("CARGO_BIN_EXE_scv-call")).unwrap();
    let contents = std::fs::read_to_string(unit).unwrap();
    assert!(contents.contains(&format!("ExecStart={exe:?} --state-dir")));
    assert!(
        fake.calls()
            .iter()
            .any(|call| call == "--user restart scv-call.service")
    );
}

#[test]
fn mcp_initialize_restarts_installed_service_when_binary_fingerprint_changes() {
    let temp = TempDir::new("service-mcp-upgrade");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    let unit = home.join(".config/systemd/user/scv-call.service");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    let installed = std::fs::canonicalize(env!("CARGO_BIN_EXE_scv-call")).unwrap();
    let original = format!("ExecStart={installed:?} --state-dir {state:?} service run\n");
    std::fs::write(&unit, &original).unwrap();
    std::fs::write(
        state.join("service-install.json"),
        json!({
            "exe_path": installed,
            "exe_mtime_ns": "1",
        })
        .to_string(),
    )
    .unwrap();
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(temp.path());

    let mut command = fake.command(&state, &home);
    command.env("SCV_CALL_FAKE_ACTIVE", "1");
    let mut child = command
        .args(["mcp", "--admin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn scv-call mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": "2025-03-26"},
    });
    writeln!(stdin, "{request}").unwrap();
    stdin.flush().unwrap();
    let response: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert!(response["result"]["serverInfo"].is_object());

    assert_eq!(std::fs::read_to_string(&unit).unwrap(), original);

    wait_for_call(&fake, "--user restart scv-call.service");

    // The fingerprint is recorded after the restart call returns.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let recorded = loop {
        let recorded: Value =
            serde_json::from_slice(&std::fs::read(state.join("service-install.json")).unwrap())
                .unwrap();
        if recorded["exe_mtime_ns"] != "1" || std::time::Instant::now() > deadline {
            break recorded;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(recorded["exe_path"], installed.to_str().unwrap());
    assert_ne!(recorded["exe_mtime_ns"], "1");

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn relative_install_uses_absolute_state_and_rejects_foreign_status_and_restart() {
    let tmp = TempDir::new("service-scope");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state $% space");
    let other = tmp.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(tmp.path());
    let output = fake
        .human_command(Path::new("state $% space"), &home)
        .current_dir(tmp.path())
        .args(["service", "install"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("Installed:"));
    let unit = std::fs::read_to_string(home.join(".config/systemd/user/scv-call.service")).unwrap();
    let escaped = state
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .replace('$', "$$")
        .replace('%', "%%");
    assert!(unit.contains(&format!("--state-dir \"{escaped}\"")));
    let status = fake
        .human_command(&state, &home)
        .args(["service", "status"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    assert!(String::from_utf8_lossy(&status.stdout).contains("Runtime status: Stopped"));
    std::fs::write(&fake.log, "").unwrap();
    let denied = fake
        .human_command(&other, &home)
        .args(["service", "status"])
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert!(
        String::from_utf8_lossy(&denied.stderr)
            .contains("The service state directory does not match.")
    );
    let denied = fake
        .human_command(&other, &home)
        .args(["service", "uninstall"])
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("scv-call service install"));
    assert_eq!(
        std::fs::read_to_string(home.join(".config/systemd/user/scv-call.service")).unwrap(),
        unit
    );
    let mut mcp = TestMcp::spawn(&fake, &other, &home);
    mcp.initialize();
    let request = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name": "service","arguments":{"action": "restart",}}});
    writeln!(mcp.stdin, "{request}").unwrap();
    mcp.stdin.flush().unwrap();
    let response: Value = serde_json::from_str(&mcp.lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(response["result"]["isError"], true, "{response}");
    let error = &response["result"]["structuredContent"]["error"];
    assert_eq!(error["code"], "invalid_argument");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("The service state directory does not match.")
    );
    let path = home.join(".config/systemd/user/scv-call.service");
    let legacy = unit.replace(&escaped, "relative-state");
    std::fs::write(&path, &legacy).unwrap();
    let denied = fake
        .human_command(&state, &home)
        .args(["service", "uninstall"])
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("scv-call service install"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), legacy);
    assert!(fake.calls().is_empty());
}

#[test]
fn uninstall_without_a_unit_cleans_local_state_without_a_working_user_bus() {
    let home = TempDir::new("service-uninstall-no-bus");
    let state = home.path().join(".scv-call");
    std::fs::create_dir(&state).unwrap();
    let files = [
        "service.json",
        "service-install.json",
        "service-install-pending.json",
    ];
    for name in files {
        std::fs::write(state.join(name), "{}").unwrap();
    }
    let output = FakeSystemctl::new(home.path())
        .command(&state, home.path())
        .env("SCV_CALL_FAKE_FAIL_STEP", "daemon-reload")
        .args(["service", "uninstall"])
        .output()
        .unwrap();
    for name in files {
        assert!(!state.join(name).try_exists().unwrap(), "left {name}");
    }
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["installed"],
        false
    );
}

#[test]
fn uninstall_removes_pending_install_file() {
    let home = TempDir::new("service-uninstall");
    let state = home.path().join(".scv-call");
    std::fs::create_dir(&state).unwrap();
    let pending = state.join("service-install-pending.json");
    std::fs::write(&pending, "{}").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(&state)
        .args(["--json", "service", "uninstall"])
        .env("HOME", home.path())
        .env("SCV_CALL_SYSTEMCTL", "/bin/true")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!pending.try_exists().unwrap());
}

#[test]
fn concurrent_autostart_rechecks_unit_under_lock() {
    let tmp = TempDir::new("service-lock");
    let home = tmp.path().join("home");
    let state = home.join(".scv-call");
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(tmp.path());
    let dir = home.join(".config/systemd/user");
    std::fs::create_dir_all(&dir).unwrap();
    let lock_path = dir.join("scv-call.service.lock");
    let lock = std::fs::File::create(&lock_path).unwrap();
    lock.lock().unwrap();
    let previous = json!({"state": "failed", "error": "previous install failed"});
    std::fs::write(state.join("service-state.json"), previous.to_string()).unwrap();
    let spawn = || {
        let mut command = fake.command(&state, &home);
        command.env("SCV_CALL_FAKE_ACTIVE", "1");
        TestMcp::from_command(command)
    };
    let mut first = spawn();
    let mut second = spawn();
    assert!(first.initialize()["result"]["serverInfo"].is_object());
    assert!(second.initialize()["result"]["serverInfo"].is_object());
    #[cfg(target_os = "linux")]
    {
        let lock_path = std::fs::canonicalize(lock_path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while ![&first, &second].iter().any(|mcp| {
            std::fs::read_dir(format!("/proc/{}/fd", mcp.child.id()))
                .unwrap()
                .flatten()
                .filter_map(|fd| std::fs::read_link(fd.path()).ok())
                .any(|path| path == lock_path)
        }) {
            assert!(
                Instant::now() < deadline,
                "installer did not open unit lock"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    #[cfg(not(target_os = "linux"))]
    std::thread::sleep(Duration::from_millis(100));
    assert!(!dir.join("scv-call.service").exists());
    assert!(fake.calls().is_empty());
    let pending: Value =
        serde_json::from_slice(&std::fs::read(state.join("service-state.json")).unwrap()).unwrap();
    assert_eq!(pending, previous);
    drop(lock);
    wait_for_call(&fake, "--user is-active --quiet scv-call.service");
    for operation in ["--user daemon-reload", "--user restart scv-call.service"] {
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| *call == operation)
                .count(),
            1
        );
    }
    assert!(state.join("service-install.json").exists());
    let deadline = Instant::now() + Duration::from_secs(20);
    while state.join("service-state.json").exists() {
        assert!(Instant::now() < deadline, "autostart state was not cleared");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn assert_command_timeout(login: bool) {
    let tmp = TempDir::new("service-timeout");
    let home = tmp.path().join("home");
    let state = home.join(".scv-call");
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(tmp.path());
    let (program, action) = if login {
        (&fake.loginctl, "install")
    } else {
        (&fake.program, "status")
    };
    std::fs::write(program, "#!/bin/sh\nexec sleep 30\n").unwrap();
    let start = Instant::now();
    // The fake sleeps 30 s; a 500 ms test-only limit still proves the child is killed
    // (finishing well under 30 s) and that the timeout error is reported.
    let output = fake
        .human_command(&state, &home)
        .env("SCV_CALL_TEST_SERVICE_COMMAND_TIMEOUT_MS", "500")
        .args(["service", action])
        .output()
        .unwrap();
    assert_eq!(output.status.success(), login, "{output:?}");
    if login {
        assert!(String::from_utf8_lossy(&output.stderr).contains("Warning: loginctl"));
        assert!(String::from_utf8_lossy(&output.stdout).contains("Installed:"));
    }
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("10-second timeout"),
        "{output:?}"
    );
    assert!(start.elapsed() < Duration::from_secs(20));
}

#[test]
fn systemctl_is_killed_on_timeout() {
    assert_command_timeout(false);
}

#[test]
fn loginctl_is_killed_on_timeout() {
    assert_command_timeout(true);
}

fn current_binary() -> PathBuf {
    std::fs::canonicalize(env!("CARGO_BIN_EXE_scv-call")).unwrap()
}

#[test]
fn automatic_install_rewrites_unit_when_execstart_differs_or_is_missing() {
    for missing in [false, true] {
        let temp = TempDir::new(if missing {
            "service-auto-missing-exe"
        } else {
            "service-auto-other-exe"
        });
        let home = temp.path().join("home");
        let state = home.join(".scv-call");
        let unit = home.join(".config/systemd/user/scv-call.service");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        let other = if missing {
            temp.path().join("gone-scv-call")
        } else {
            temp.path().join("other-scv-call")
        };
        if !missing {
            std::fs::write(&other, "old").unwrap();
        }
        std::fs::write(
            &unit,
            format!("ExecStart={other:?} --state-dir {state:?} service run\n"),
        )
        .unwrap();
        fake_relay_account(&state);
        let fake = FakeSystemctl::new(temp.path());
        let mut command = fake.command(&state, &home);
        command.env("SCV_CALL_FAKE_ACTIVE", "1");
        let mut mcp = TestMcp::from_command(command);
        assert!(mcp.initialize()["result"]["serverInfo"].is_object());
        wait_for_call(&fake, "--user restart scv-call.service");
        let expected = current_binary();
        let contents = std::fs::read_to_string(&unit).unwrap();
        assert!(
            contents.contains(&format!("ExecStart={expected:?} --state-dir")),
            "{contents}"
        );
        let calls = fake.calls();
        for expected_call in [
            "--user daemon-reload",
            "--user enable scv-call.service",
            "--user restart scv-call.service",
        ] {
            assert!(calls.iter().any(|call| call == expected_call), "{calls:?}");
        }
        let fingerprint = state.join("service-install.json");
        let deadline = Instant::now() + Duration::from_secs(20);
        while !fingerprint.is_file() {
            assert!(Instant::now() < deadline, "missing install fingerprint");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn autostart_failure_is_recorded_and_exposed_in_status_and_connect() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = TempDir::new("service-autostart-failure-state");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    fake_relay_account(&state);
    let systemctl = temp.path().join("failing-reload-systemctl");
    let log = temp.path().join("systemctl.log");
    std::fs::write(
        &systemctl,
        "#!/bin/sh\n\
printf '%s\\n' \"$*\" >> \"$SCV_CALL_SYSTEMCTL_LOG\"\n\
if [ \"$2\" = is-active ]; then exit 3; fi\n\
if [ \"$2\" = daemon-reload ]; then echo 'reload failed' >&2; exit 1; fi\n\
exit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o700)).unwrap();
    let loginctl = temp.path().join("fake-loginctl");
    std::fs::write(&loginctl, "#!/bin/sh\necho yes\n").unwrap();
    std::fs::set_permissions(&loginctl, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_scv-call"));
    command
        .arg("--state-dir")
        .arg(&state)
        .env("HOME", &home)
        .env("SCV_CALL_SYSTEMCTL", &systemctl)
        .env("SCV_CALL_SYSTEMCTL_LOG", &log)
        .env("SCV_CALL_LOGINCTL", &loginctl)
        .env("USER", "scv-call-test")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut mcp = TestMcp::from_command(command);
    assert!(mcp.initialize()["result"]["serverInfo"].is_object());

    let state_path = state.join("service-state.json");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(bytes) = std::fs::read(&state_path)
            && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
            && value["state"] == "failed"
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "autostart failure was not recorded"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let recorded: Value = serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    assert!(
        recorded["error"]
            .as_str()
            .is_some_and(|err| err.contains("reload failed")),
        "{recorded}"
    );

    let status = mcp.call_tool(2, "service", json!({"action": "status",}));
    assert_eq!(status["service_state"], "failed", "{status}");
    assert!(
        status["service_error"]
            .as_str()
            .is_some_and(|err| err.contains("reload failed")),
        "{status}"
    );
    assert!(
        status["next_step"].as_str().is_some_and(
            |step| step.contains("scv-call service install") && step.contains("reload failed")
        ),
        "{status}"
    );

    let connect = mcp.call_tool(
        3,
        "assistant",
        json!({"action": "connect","platform": "dots"}),
    );
    assert_eq!(connect["service_state"], "failed", "{connect}");
    assert!(
        connect["service_error"]
            .as_str()
            .is_some_and(|err| err.contains("reload failed")),
        "{connect}"
    );
    assert!(
        connect["next_step"].as_str().is_some_and(
            |step| step.contains("scv-call service install") && step.contains("reload failed")
        ),
        "{connect}"
    );

    std::fs::write(
        &state_path,
        json!({"state": "in_progress", "error": null}).to_string(),
    )
    .unwrap();
    let progress = mcp.call_tool(4, "service", json!({"action": "status",}));
    assert_eq!(progress["service_state"], "in_progress", "{progress}");
    assert_eq!(progress["service_error"], Value::Null, "{progress}");
    assert!(
        progress["next_step"]
            .as_str()
            .is_some_and(|step| step.contains("in progress")),
        "{progress}"
    );
}

#[test]
fn active_or_restarted_service_does_not_report_old_failure() {
    let tmp = TempDir::new("service-recovered");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let fake = FakeSystemctl::new(tmp.path());
    let failure = state.join("service-state.json");
    for (active, action) in [("1", "status"), ("0", "restart")] {
        std::fs::write(&failure, r#"{"state":"failed","error":"old"}"#).unwrap();
        let mut command = fake.command(&state, &home);
        command.env("SCV_CALL_FAKE_ACTIVE", active);
        let mut mcp = TestMcp::from_command(command);
        mcp.initialize();
        let status = mcp.call_tool(2, "service", json!({"action": action}));
        assert!(status["service_state"].is_null(), "{status}");
        assert!(status["service_error"].is_null(), "{status}");
        assert!(status["next_step"].is_null(), "{status}");
    }
    assert!(!failure.exists());
}

#[test]
fn autostart_skips_permanently_stopped_device() {
    let tmp = TempDir::new("service-revoked");
    let home = tmp.path().join("home");
    let state = home.join(".scv-call");
    fake_relay_account(&state);
    let auth = scv_call_relay::auth::RelayAuth::open(&state, "https://scv.email").unwrap();
    std::fs::write(
        state.join("service.json"),
        json!({
            "relay_error":"revoked", "relay_error_kind":"device_revoked",
            "relay_error_permanent":true, "relay_error_kid":auth.key().kid()
        })
        .to_string(),
    )
    .unwrap();
    let fake = FakeSystemctl::new(tmp.path());
    let mut mcp = TestMcp::spawn(&fake, &state, &home);
    mcp.initialize();
    std::thread::sleep(Duration::from_millis(400));
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    assert!(!home.join(".config/systemd/user/scv-call.service").exists());
}

#[test]
fn autostart_waits_for_the_state_dir_lock() {
    let temp = TempDir::new("service-state-lock");
    let home = temp.path().join("home");
    let state = home.join(".scv-call");
    std::fs::create_dir_all(&state).unwrap();
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(temp.path());
    let lock = std::fs::File::create(state.join("service.lock")).unwrap();
    lock.lock().unwrap();
    let mut command = fake.command(&state, &home);
    command.env("SCV_CALL_FAKE_ACTIVE", "1");
    let mut mcp = TestMcp::from_command(command);
    assert!(mcp.initialize()["result"]["serverInfo"].is_object());
    std::thread::sleep(Duration::from_millis(300));
    assert!(!home.join(".config/systemd/user/scv-call.service").exists());
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    drop(lock);
    wait_for_call(&fake, "--user daemon-reload");
    assert!(home.join(".config/systemd/user/scv-call.service").is_file());
}

#[test]
fn control_characters_in_the_state_path_round_trip_through_the_unit() {
    let temp = TempDir::new("service-control-path");
    let state = temp.path().join("state\u{1}x");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    fake_relay_account(&state);
    let fake = FakeSystemctl::new(temp.path());

    let install = fake
        .command(&state, &home)
        .args(["service", "install"])
        .output()
        .unwrap();
    assert!(install.status.success(), "{install:?}");
    let status = fake
        .command(&state, &home)
        .args(["service", "status"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&status.stdout).unwrap()["installed"],
        true
    );
    let unit = std::fs::read_to_string(home.join(".config/systemd/user/scv-call.service")).unwrap();
    assert!(!unit.contains('\u{1}'), "{unit:?}");
    let uninstall = fake
        .command(&state, &home)
        .args(["service", "uninstall"])
        .output()
        .unwrap();
    assert!(uninstall.status.success(), "{uninstall:?}");
}

#[test]
fn human_status_escapes_terminal_sequences_in_a_recorded_service_error() {
    let temp = TempDir::new("service-error-escape");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        state.join("service-state.json"),
        serde_json::to_vec(&json!({
            "state": "failed",
            "error": "systemctl daemon-reload failed: \u{1b}]0;pwned\u{7}",
        }))
        .unwrap(),
    )
    .unwrap();
    let fake = FakeSystemctl::new(temp.path());

    let status = fake
        .human_command(&state, &home)
        .args(["service", "status"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains("Service error: systemctl daemon-reload failed"),
        "{stdout}"
    );
    assert!(!stdout.contains('\u{1b}'), "{stdout:?}");
    assert!(!stdout.contains('\u{7}'), "{stdout:?}");
}
