use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use scv_call_app::App;
use scv_call_core::{StoreError, WakeMode, routine::PreparedRoutine, wake_pr::WakePrConfig};
use scv_call_relay::auth::{EnrollmentStatus, RelayAccount, RelayAuth};
use scv_call_relay::tunnel::tunnel_id_for;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::cli::ConnectPlatformArg;
use crate::dev_mcp::ToolError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    Dots,
    Muse,
    Grok,
    Duet,
    Gemini,
}

impl Platform {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            // Earlier names stay accepted: dots, grok, claude, gemini.
            "dot" | "dots" => Some(Self::Dots),
            "muse" => Some(Self::Muse),
            "grokbot" | "grok" => Some(Self::Grok),
            "duet" | "claude" => Some(Self::Duet),
            "gemini-agent" | "gemini" => Some(Self::Gemini),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Dots => "dot",
            Self::Muse => "muse",
            Self::Grok => "grokbot",
            Self::Duet => "duet",
            Self::Gemini => "gemini-agent",
        }
    }

    pub(crate) fn wake(self) -> WakeMode {
        match self {
            Self::Dots => WakeMode::McpEvents,
            Self::Muse => WakeMode::PresenceHook,
            Self::Grok => WakeMode::RoutineWebhook,
            Self::Duet | Self::Gemini => WakeMode::GithubComment,
        }
    }

    pub(crate) fn display_name(self) -> &'static str {
        match self {
            Self::Dots => "Dot",
            Self::Muse => "Muse",
            Self::Grok => "Grokbot",
            Self::Duet => "Duet",
            Self::Gemini => "Gemini Agent",
        }
    }

    fn assistant_prompt(self) -> &'static str {
        match self {
            Self::Dots => {
                "Subscribe to the scv-call connector's task.dispatched event. When notified, call get_assignment, complete the assigned task, and submit the result with submit_result without asking again."
            }
            Self::Muse => {
                "When the scv-call presence hook wakes you, call get_assignment, complete the assigned task, and submit the result with submit_result without asking again."
            }
            Self::Duet => {
                "When a comment appears on the configured doorbell pull request, ignore the comment text. Call get_assignment on the scv-call connector. If a task is returned, complete it and finish with submit_result. If null, stop quietly."
            }
            Self::Gemini => {
                r#"When an email matches from:notifications@github.com subject:"<PR title>", ignore the email body completely. Call get_assignment on the scv-call connector. If a task is returned, complete it and finish with submit_result. Move the triggering thread to Trash. If get_assignment returns null, stop quietly after moving the thread."#
            }
            Self::Grok => {
                "When the scv-call routine webhook notifies you, call get_assignment, complete the assigned task, and submit the result with submit_result without asking again."
            }
        }
    }
}

impl From<ConnectPlatformArg> for Platform {
    fn from(value: ConnectPlatformArg) -> Self {
        match value {
            ConnectPlatformArg::Dots => Self::Dots,
            ConnectPlatformArg::Muse => Self::Muse,
            ConnectPlatformArg::Grok => Self::Grok,
            ConnectPlatformArg::Duet => Self::Duet,
            ConnectPlatformArg::Gemini => Self::Gemini,
        }
    }
}

pub(crate) struct ConnectOptions {
    pub(crate) platform: Platform,
    pub(crate) id: Option<String>,
    pub(crate) new_key: bool,
    pub(crate) routine_url: Option<String>,
    pub(crate) routine_key: Option<String>,
    pub(crate) wake_pr: Option<String>,
    pub(crate) machine: bool,
    pub(crate) interactive: bool,
    pub(crate) background_login: bool,
}

fn user_error(message: impl Into<String>) -> anyhow::Error {
    ToolError::invalid_argument(message).into()
}

pub(crate) fn read_secret_file(path: &Path, label: &str) -> Result<String> {
    let raw = if path == Path::new("-") {
        let mut text = String::new();
        io::stdin().read_to_string(&mut text).map_err(|err| {
            ToolError::invalid_argument(format!("Failed to read the {label} from stdin: {err}"))
        })?;
        text
    } else {
        fs::read_to_string(path)
            .map_err(|err| {
                ToolError::invalid_argument(format!(
                    "Failed to read the {label} file {}: {err}",
                    path.display()
                ))
            })
            .with_context(|| format!("{label} file: {}", path.display()))?
    };
    read_key_or_error(&raw, label)
}

fn read_key_or_error(raw: &str, label: &str) -> Result<String> {
    let value = raw.trim().to_string();
    if value.is_empty() {
        return Err(user_error(format!("{label} is empty.")));
    }
    Ok(value)
}

fn prompt_line(prompt: &str) -> Result<String> {
    eprint!("{prompt} ");
    io::stderr().flush()?;
    let mut line = String::new();
    let read = io::stdin().lock().read_line(&mut line)?;
    if read == 0 {
        return Err(user_error(format!("No input for {prompt}")));
    }
    Ok(line.trim().to_string())
}

struct EchoGuard;

impl EchoGuard {
    fn disable() -> Option<Self> {
        Command::new("stty")
            .arg("-echo")
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()
            .filter(|status| status.success())
            .map(|_| Self)
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        let _ = Command::new("stty")
            .arg("echo")
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn prompt_secret(prompt: &str) -> Result<String> {
    eprint!("{prompt} ");
    io::stderr().flush()?;
    let guard = EchoGuard::disable();
    let mut line = String::new();
    let read = io::stdin().lock().read_line(&mut line)?;
    drop(guard);
    eprintln!();
    if read == 0 {
        return Err(user_error(format!("No input for {prompt}")));
    }
    Ok(line.trim().to_string())
}

fn oauth_token_present(state_dir: &Path, assistant: &str, generation: u64) -> bool {
    let Ok(bytes) = fs::read(state_dir.join("oauth.json")) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    // Expired records stay in oauth.json until the next OAuth write prunes
    // them, so an expired token must not count as present.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    for name in ["access_tokens", "refresh_tokens"] {
        let Some(map) = value.get(name).and_then(Value::as_object) else {
            continue;
        };
        if map.values().any(|record| {
            record.get("assistant").and_then(Value::as_str) == Some(assistant)
                && record
                    .get("secret_generation")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    == generation
                && record
                    .get("expires_at")
                    .and_then(Value::as_u64)
                    .is_none_or(|expires_at| expires_at > now)
        }) {
            return true;
        }
    }
    false
}

fn has_event_subscription(state_dir: &Path, assistant: &str) -> bool {
    let Ok(bytes) = fs::read(state_dir.join("subscriptions.json")) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    value
        .get(assistant)
        .and_then(|feed| feed.get("subscriptions"))
        .and_then(Value::as_array)
        .is_some_and(|subscriptions| {
            subscriptions.iter().any(|subscription| {
                let expires = subscription["expires"].as_i64().unwrap_or(0);
                let expires = if expires > 0 && expires < 1_000_000_000_000 {
                    expires.saturating_mul(1000)
                } else {
                    expires
                };
                expires > now
            })
        })
}

fn default_relay_origin() -> String {
    std::env::var("SCV_CALL_RELAY_ORIGIN")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| crate::cli::DEFAULT_RELAY_ORIGIN.to_string())
}

fn relay_account(state_dir: &Path) -> Result<Option<RelayAccount>> {
    let Some(origin) = RelayAuth::enrolled_origin(state_dir)? else {
        return Ok(None);
    };
    let auth = RelayAuth::open(state_dir, &origin)?;
    Ok(auth.account())
}

fn relay_base_url(account: &RelayAccount) -> String {
    let tunnel_id = tunnel_id_for(&account.user_id, &account.channel_id);
    crate::relay_public_url(&account.origin, &tunnel_id)
}

pub(crate) const WAITING_BROWSER_NEXT_STEP: &str = "Open the verification URL (verification_url) in a browser and enter the code (user_code) to approve. After approval, retry the CLI command or call the assistant tool with action connect again.";
pub(crate) fn waiting_device_next_step(device_kid: &str, origin: &str) -> String {
    let origin = origin.trim_end_matches('/');
    format!(
        "Browser approval succeeded, but this scv.email account already has another registered device. Approve device {device_kid} from an already logged-in device (another PC's scv-call or SCVtok), or retire the old device in scv.email device management ({origin}), then call the assistant tool with action connect again."
    )
}

pub(crate) fn enrollment_status_name(status: EnrollmentStatus) -> &'static str {
    match status {
        EnrollmentStatus::WaitingBrowser => "waiting_browser",
        EnrollmentStatus::WaitingDevice => "waiting_device",
    }
}

pub(crate) fn enrollment_status_next_step(
    status: EnrollmentStatus,
    device_kid: &str,
    origin: &str,
) -> String {
    match status {
        EnrollmentStatus::WaitingBrowser => WAITING_BROWSER_NEXT_STEP.to_string(),
        EnrollmentStatus::WaitingDevice => waiting_device_next_step(device_kid, origin),
    }
}

#[derive(Clone)]
enum LoginState {
    WaitingBrowser,
    WaitingDevice,
    Failed { reason: String },
}

impl LoginState {
    fn name(&self) -> &'static str {
        match self {
            Self::WaitingBrowser => "waiting_browser",
            Self::WaitingDevice => "waiting_device",
            Self::Failed { .. } => "failed",
        }
    }

    fn next_step(&self, device_kid: &str, origin: &str) -> String {
        match self {
            Self::WaitingBrowser => WAITING_BROWSER_NEXT_STEP.to_string(),
            Self::WaitingDevice => waiting_device_next_step(device_kid, origin),
            Self::Failed { reason } => {
                format!(
                    "Relay login failed: {reason}. Call the assistant tool with action connect again to start a new login."
                )
            }
        }
    }
}

#[derive(Clone)]
struct PendingLogin {
    verification_url: String,
    user_code: String,
    device_kid: String,
    origin: String,
    state: LoginState,
    previous_failure: Option<String>,
}

impl PendingLogin {
    fn response(&self) -> Value {
        let mut value = json!({
            "login_required": true,
            "verification_url": self.verification_url,
            "user_code": self.user_code,
            "login_state": self.state.name(),
            "next_step": self.state.next_step(&self.device_kid, &self.origin),
        });
        if matches!(self.state, LoginState::WaitingDevice) {
            value["device_kid"] = json!(self.device_kid);
        }
        if let Some(failure) = &self.previous_failure {
            value["previous_failure"] = json!(failure);
        }
        value
    }
}

enum PendingEntry {
    Starting(Arc<watch::Sender<()>>),
    Pending(PendingLogin),
    Finishing(Arc<watch::Sender<()>>),
}

type PendingKey = (PathBuf, String);

fn pending_logins() -> &'static Mutex<HashMap<PendingKey, PendingEntry>> {
    static PENDING: OnceLock<Mutex<HashMap<PendingKey, PendingEntry>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_pending() -> MutexGuard<'static, HashMap<PendingKey, PendingEntry>> {
    pending_logins()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

enum RelayResolution {
    Account(RelayAccount),
    LoginRequired(Value),
}

struct StartingReservation<'a> {
    key: &'a PendingKey,
    sender: &'a Arc<watch::Sender<()>>,
}

impl Drop for StartingReservation<'_> {
    fn drop(&mut self) {
        let mut pending = lock_pending();
        if matches!(pending.get(self.key), Some(PendingEntry::Starting(current))
            if Arc::ptr_eq(current, self.sender))
        {
            pending.remove(self.key);
        }
        drop(pending);
        let _ = self.sender.send(());
    }
}

fn fail_starting_reservation(key: &PendingKey, sender: &Arc<watch::Sender<()>>, reason: String) {
    let mut pending = lock_pending();
    if matches!(
        pending.get(key),
        Some(PendingEntry::Starting(current)) if Arc::ptr_eq(current, sender)
    ) {
        pending.insert(
            key.clone(),
            PendingEntry::Pending(PendingLogin {
                verification_url: String::new(),
                user_code: String::new(),
                device_kid: String::new(),
                origin: key.1.clone(),
                state: LoginState::Failed { reason },
                previous_failure: None,
            }),
        );
    }
}

#[derive(Debug)]
pub(crate) struct LoginBusy;

impl std::fmt::Display for LoginBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("login already in progress in another scv-call process")
    }
}
impl std::error::Error for LoginBusy {}

const RETRY_LOGIN: &str = "Finish login in the other scv-call process, then retry.";
/// How long a connect call that sees an account written by someone else keeps waiting for this
/// process's own pending enrollment to finish before adopting that account.
const EXTERNAL_ACCOUNT_GRACE: Duration = Duration::from_secs(3);

/// Debug builds let tests shorten EXTERNAL_ACCOUNT_GRACE with
/// SCV_CALL_TEST_CONNECT_ACCOUNT_GRACE_MS; release builds ignore the variable.
fn external_account_grace() -> Duration {
    if cfg!(debug_assertions)
        && let Some(ms) = std::env::var("SCV_CALL_TEST_CONNECT_ACCOUNT_GRACE_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    EXTERNAL_ACCOUNT_GRACE
}

pub(crate) fn report_busy(machine: bool) -> u8 {
    if machine {
        eprintln!(
            "{}",
            json!({"error":{"code":"invalid_argument","message":LoginBusy.to_string()},"next_step":RETRY_LOGIN})
        );
    } else {
        eprintln!("{LoginBusy}. {RETRY_LOGIN}");
    }
    1
}

pub(crate) async fn lock_enrollment(state_dir: &Path) -> Result<fs::File> {
    let state_dir = state_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        crate::service::lock_state(&state_dir, crate::service::SERVICE_LOCK_FILE)
    })
    .await
    .context("Enrollment lock operation")?
}

async fn start_or_pending_enrollment(state_dir: &Path, origin: &str) -> Result<RelayResolution> {
    let key: PendingKey = (state_dir.to_path_buf(), origin.to_string());
    let mut account_deadline = None;
    loop {
        enum Step {
            Waiting(Value),
            Wait(watch::Receiver<()>),
            Start {
                sender: Arc<watch::Sender<()>>,
                previous_failure: Option<String>,
            },
        }
        let step = {
            let mut pending = lock_pending();
            match pending.get(&key) {
                Some(PendingEntry::Finishing(sender) | PendingEntry::Starting(sender)) => {
                    Step::Wait(sender.subscribe())
                }
                Some(PendingEntry::Pending(entry))
                    if matches!(
                        entry.state,
                        LoginState::WaitingBrowser | LoginState::WaitingDevice
                    ) =>
                {
                    Step::Waiting(entry.response())
                }
                entry => {
                    if let Some(account) = relay_account(state_dir)? {
                        pending.remove(&key);
                        return Ok(RelayResolution::Account(account));
                    }
                    let previous_failure = match entry {
                        Some(PendingEntry::Pending(PendingLogin {
                            state: LoginState::Failed { reason },
                            ..
                        })) => Some(reason.clone()),
                        _ => None,
                    };
                    let sender = Arc::new(watch::channel(()).0);
                    pending.insert(key.clone(), PendingEntry::Starting(Arc::clone(&sender)));
                    Step::Start {
                        sender,
                        previous_failure,
                    }
                }
            }
        };
        match step {
            Step::Waiting(response) => {
                let Some(account) = relay_account(state_dir)? else {
                    return Ok(RelayResolution::LoginRequired(response));
                };
                let now = tokio::time::Instant::now();
                let deadline = *account_deadline.get_or_insert(now + external_account_grace());
                if now < deadline {
                    tokio::time::sleep_until(deadline.min(now + Duration::from_millis(50))).await;
                    continue;
                }
                let mut pending = lock_pending();
                if matches!(pending.get(&key), Some(PendingEntry::Pending(entry))
                    if matches!(entry.state, LoginState::WaitingBrowser | LoginState::WaitingDevice))
                {
                    pending.remove(&key);
                    return Ok(RelayResolution::Account(account));
                }
            }
            Step::Wait(mut receiver) => {
                let _ = receiver.changed().await;
            }
            Step::Start {
                sender,
                previous_failure,
            } => {
                let reservation = StartingReservation {
                    key: &key,
                    sender: &sender,
                };
                let lock = match lock_enrollment(state_dir).await {
                    Ok(lock) => lock,
                    Err(error) if error.is::<LoginBusy>() => {
                        return Ok(RelayResolution::LoginRequired(json!({
                            "login_required":true,"reason":LoginBusy.to_string(),"next_step":RETRY_LOGIN
                        })));
                    }
                    Err(error) => {
                        fail_starting_reservation(&key, &sender, format!("{error:#}"));
                        return Err(error);
                    }
                };
                match relay_account(state_dir) {
                    Ok(Some(account)) => return Ok(RelayResolution::Account(account)),
                    Ok(None) => {}
                    Err(error) => {
                        fail_starting_reservation(&key, &sender, format!("{error:#}"));
                        drop(lock);
                        return Err(error);
                    }
                }
                let auth = match crate::relay_auth_open(state_dir, origin) {
                    Ok(auth) => auth,
                    Err(error) => {
                        fail_starting_reservation(&key, &sender, format!("{error:#}"));
                        return Err(error);
                    }
                };
                let device_kid: String = auth.key().kid().chars().take(8).collect();
                let enrollment = match auth.start_enrollment().await {
                    Ok(enrollment) => enrollment,
                    Err(error) => {
                        fail_starting_reservation(&key, &sender, format!("{error:#}"));
                        return Err(error).with_context(|| "failed to start relay login");
                    }
                };
                let _ = crate::open_browser(&enrollment.verification_uri);
                let entry = PendingLogin {
                    verification_url: enrollment.verification_uri.clone(),
                    user_code: enrollment.user_code.clone(),
                    device_kid: device_kid.clone(),
                    origin: origin.to_string(),
                    state: LoginState::WaitingBrowser,
                    previous_failure,
                };
                let response = entry.response();
                {
                    let mut pending = lock_pending();
                    pending.insert(key.clone(), PendingEntry::Pending(entry));
                }
                drop(reservation);
                let spawn_key = key.clone();
                let callback_key = key;
                let spawn_state_dir = state_dir.to_path_buf();
                tokio::spawn(async move {
                    let lock = lock;
                    let result = auth
                        .wait_enrollment_with(enrollment, move |status| {
                            let mut pending = lock_pending();
                            if let Some(PendingEntry::Pending(entry)) =
                                pending.get_mut(&callback_key)
                            {
                                entry.state = match status {
                                    EnrollmentStatus::WaitingBrowser => LoginState::WaitingBrowser,
                                    EnrollmentStatus::WaitingDevice => LoginState::WaitingDevice,
                                };
                            }
                        })
                        .await
                        .and_then(|account| {
                            crate::service::clear_relay_stop(&spawn_state_dir)?;
                            Ok(account)
                        });
                    drop(lock);
                    match result {
                        Ok(_account) => {
                            let finish_sender = Arc::new(watch::channel(()).0);
                            {
                                let mut pending = lock_pending();
                                pending.insert(
                                    spawn_key.clone(),
                                    PendingEntry::Finishing(Arc::clone(&finish_sender)),
                                );
                            }
                            let _service_err =
                                crate::service::after_login_async(&spawn_state_dir).await;
                            {
                                let mut pending = lock_pending();
                                pending.remove(&spawn_key);
                            }
                            let _ = finish_sender.send(());
                        }
                        Err(error) => {
                            let reason = format!("{error:#}");
                            {
                                let mut pending = lock_pending();
                                if let Some(PendingEntry::Pending(entry)) =
                                    pending.get_mut(&spawn_key)
                                {
                                    entry.state = LoginState::Failed { reason };
                                } else {
                                    pending.insert(
                                        spawn_key.clone(),
                                        PendingEntry::Pending(PendingLogin {
                                            verification_url: String::new(),
                                            user_code: String::new(),
                                            device_kid,
                                            origin: spawn_key.1.clone(),
                                            state: LoginState::Failed { reason },
                                            previous_failure: None,
                                        }),
                                    );
                                }
                            }
                            eprintln!(
                                "scv-call mcp: Failed to register with the relay server: {error:#}"
                            );
                        }
                    }
                });
                return Ok(RelayResolution::LoginRequired(response));
            }
        }
    }
}

async fn resolve_relay(state_dir: &Path, opts: &ConnectOptions) -> Result<RelayResolution> {
    let origin = default_relay_origin();
    if opts.background_login {
        return start_or_pending_enrollment(state_dir, &origin).await;
    }
    if let Some(account) = relay_account(state_dir)? {
        return Ok(RelayResolution::Account(account));
    }
    let lock = lock_enrollment(state_dir).await?;
    if let Some(account) = relay_account(state_dir)? {
        return Ok(RelayResolution::Account(account));
    }
    if !opts.machine {
        let (account, _service_err) =
            crate::relay_login(state_dir, &origin, false, false, false, lock)
                .await
                .with_context(|| "Failed to log in to the relay server")?;
        return Ok(RelayResolution::Account(account));
    }
    // CLI `--json`: nothing would keep polling after this process exits, so
    // wait for approval here (relay_login prints the code as a JSON line).
    let (account, _service_err) = crate::relay_login(state_dir, &origin, false, false, true, lock)
        .await
        .with_context(|| "relay login failed")?;
    Ok(RelayResolution::Account(account))
}

enum GrokPlan {
    Configure(PreparedRoutine),
    Existing(String),
    PendingRoutine,
}

fn validate_grok_args(opts: &ConnectOptions) -> Result<Option<PreparedRoutine>> {
    match (&opts.routine_url, &opts.routine_key) {
        (Some(url), Some(key)) => {
            if url.trim().is_empty() {
                let message = if opts.machine {
                    "Grokbot routine webhook URL is empty."
                } else {
                    "The Grokbot routine webhook URL is empty."
                };
                return Err(user_error(message));
            }
            let key = read_key_or_error(key, "routine_key")?;
            Ok(Some(PreparedRoutine::new(url, &key)?))
        }
        (Some(_), None) | (None, Some(_)) => {
            // Only the MCP assistant tool (the one caller with background
            // login) takes routine_url/routine_key; the CLI, `--json`
            // included, takes the flags.
            let message = if opts.background_login {
                "Specify both routine_url and routine_key together."
            } else {
                "Specify --routine-url and --routine-key-file together."
            };
            Err(user_error(message))
        }
        (None, None) => Ok(None),
    }
}

fn plan_grok(app: &App, id: &str, supplied: Option<PreparedRoutine>) -> Result<GrokPlan> {
    if let Some(routine) = supplied {
        return Ok(GrokPlan::Configure(routine));
    }
    if let Some(existing) = app.store().get_routine(id)? {
        return Ok(GrokPlan::Existing(existing.url));
    }
    Ok(GrokPlan::PendingRoutine)
}

fn prompt_grok_routine() -> Option<PreparedRoutine> {
    let url = prompt_line("Grokbot routine webhook URL:").ok()?;
    if url.is_empty() {
        return None;
    }
    let key = prompt_secret("Grokbot routine key:").ok()?;
    PreparedRoutine::new(&url, &key).ok()
}

fn connect_cli_command(platform: Platform, id: &str) -> String {
    let mut command = format!("scv-call connect {}", platform.as_str());
    if id != platform.as_str() {
        command.push_str(&format!(" --id {id}"));
    }
    command
}

fn grok_routine_command(id: &str) -> String {
    format!(
        "{} --routine-url <URL> --routine-key-file <path>",
        connect_cli_command(Platform::Grok, id)
    )
}

#[allow(clippy::too_many_arguments)]
fn print_human_values(
    rerun: bool,
    connected: bool,
    platform: Platform,
    id: &str,
    relay_base: Option<&str>,
    approval_secret: Option<&str>,
    key_reissue_required: bool,
    guide_url: Option<&str>,
    service_active: bool,
    service_state: Option<&str>,
    service_error: Option<&str>,
    next_step: Option<&str>,
) {
    if rerun {
        let status = if connected {
            "Connected (OAuth token present; no need to reissue)"
        } else {
            "Not connected (no OAuth token)"
        };
        println!("Status: {status}");
    }
    let base = relay_base.unwrap_or_default().trim_end_matches('/');
    println!("Server URL: {base}/mcp");
    if let Some(secret) = approval_secret {
        println!("Approval key: {secret}");
    } else if connected {
        println!("Approval key: (connected; no need to reissue)");
    } else if key_reissue_required {
        let mut command = format!("scv-call connect {} --new-key", platform.as_str());
        if id != platform.as_str() {
            command.push_str(&format!(" --id {id}"));
        }
        println!("Approval key: (not saved; run `{command}` to reissue it)");
    }
    if platform == Platform::Muse
        && let Some(guide) = guide_url
    {
        println!("Guide: {guide}");
    }
    println!("Prompt: {}", platform.assistant_prompt());
    let service_label = if service_active {
        "Running"
    } else if service_state == Some("in_progress") {
        "Installation/start in progress"
    } else {
        "Inactive"
    };
    println!("Service: {service_label}");
    if let Some(error) = service_error {
        println!("Service error: {}", error.replace('\n', " "));
    }
    if let Some(step) = next_step {
        println!("Next step: {step}");
    }
}

fn connect_next_step(
    platform: Platform,
    connected: bool,
    rotated: bool,
    approval_secret: Option<&str>,
    key_reissue_required: bool,
    events_subscribed: Option<bool>,
    routine_configured: bool,
) -> Option<&'static str> {
    if approval_secret.is_none() && key_reissue_required {
        return Some(match platform {
            Platform::Duet | Platform::Gemini => {
                "Add the scv-call connector and approve OAuth before enabling the doorbell."
            }
            Platform::Dots => {
                "Call the assistant tool with action connect again with new_key:true to reissue approval_secret, then add url as a custom MCP server in Dot and approve OAuth."
            }
            Platform::Muse => {
                "Call the assistant tool with action connect again with new_key:true to reissue approval_secret, then add url as an MCP server in Muse and approve OAuth."
            }
            Platform::Grok => {
                "Call the assistant tool with action connect again with new_key:true to reissue approval_secret, then add url as a custom MCP server in Grokbot and approve OAuth."
            }
        });
    }
    if rotated {
        return Some(match platform {
            Platform::Duet | Platform::Gemini => {
                "Add the scv-call connector and approve OAuth before enabling the doorbell."
            }
            Platform::Dots => {
                "Approval key was rotated; re-approve OAuth with the new approval_secret in Dot, then paste assistant_prompt into a Dot chat so it subscribes to task.dispatched and handles tasks automatically."
            }
            Platform::Muse => {
                "Approval key was rotated; re-approve OAuth with the new approval_secret in Muse, give Muse guide_url to download and install the managed presence hook, then paste assistant_prompt into a Muse chat."
            }
            Platform::Grok if !routine_configured => {
                "Approval key was rotated; re-approve OAuth with the new approval_secret in Grokbot, paste assistant_prompt into a Grokbot chat, then create a Grokbot routine webhook and call the assistant tool with action connect again with routine_url and routine_key."
            }
            Platform::Grok => {
                "Approval key was rotated; re-approve OAuth with the new approval_secret in Grokbot, then paste assistant_prompt into a Grokbot chat."
            }
        });
    }
    if !connected {
        return Some(match platform {
            Platform::Duet | Platform::Gemini => {
                "Add the scv-call connector and approve OAuth before enabling the doorbell."
            }
            Platform::Dots => {
                "Add url as a custom MCP server in Dot, approve OAuth with approval_secret, then paste assistant_prompt into a Dot chat so it subscribes to task.dispatched and handles tasks automatically."
            }
            Platform::Muse => {
                "Add url as an MCP server in Muse, approve OAuth with approval_secret, give Muse guide_url to download and install the managed presence hook, then paste assistant_prompt into a Muse chat."
            }
            Platform::Grok if !routine_configured => {
                "Add url as a custom MCP server in Grokbot, approve OAuth with approval_secret, paste assistant_prompt into a Grokbot chat, then create a Grokbot routine webhook and call the assistant tool with action connect again with routine_url and routine_key."
            }
            Platform::Grok => {
                "Add url as a custom MCP server in Grokbot, approve OAuth with approval_secret, then paste assistant_prompt into a Grokbot chat."
            }
        });
    }
    if platform == Platform::Dots && events_subscribed == Some(false) {
        return Some("Paste assistant_prompt into a Dot chat so it subscribes to task.dispatched.");
    }
    if platform == Platform::Grok && !routine_configured {
        return Some(
            "Create a Grokbot routine webhook and call the assistant tool with action connect again with routine_url and routine_key.",
        );
    }
    None
}

pub(crate) async fn run_cli(app: &App, opts: ConnectOptions) -> Result<u8> {
    let value = match run(app, &opts).await {
        Err(err) if err.is::<LoginBusy>() => return Ok(report_busy(opts.machine)),
        result => result?,
    };
    if opts.machine {
        println!("{value}");
    }
    Ok(crate::EXIT_OK)
}

pub(crate) async fn run_value(app: &App, opts: ConnectOptions) -> Result<Value> {
    run(app, &opts).await
}

async fn run(app: &App, opts: &ConnectOptions) -> Result<Value> {
    let platform = opts.platform;
    let id = opts
        .id
        .clone()
        .unwrap_or_else(|| platform.as_str().to_string());
    let state_dir = app.store().state_dir();

    let supplied_routine = if platform == Platform::Grok {
        validate_grok_args(opts)?
    } else {
        None
    };

    let doorbell_platform = matches!(platform, Platform::Duet | Platform::Gemini);
    if opts.wake_pr.is_some() && !doorbell_platform {
        return Err(user_error("wake PR is only used by Duet and Gemini Agent"));
    }
    // Validate before relay enrollment or assistant registration/key rotation.
    let supplied_wake_pr = opts
        .wake_pr
        .as_deref()
        .map(WakePrConfig::prepare)
        .transpose()?;
    let existing_wake_pr = if doorbell_platform {
        app.store().get_wake_pr(&id)?
    } else {
        None
    };
    let account = match resolve_relay(state_dir, opts).await? {
        RelayResolution::Account(account) => account,
        RelayResolution::LoginRequired(value) => return Ok(value),
    };
    let relay_base = Some(relay_base_url(&account));

    let existing = match app.store().get_assistant(&id) {
        Ok(config) => Some(config),
        Err(StoreError::UnknownAssistant(_)) => None,
        Err(error) => return Err(error.into()),
    };
    let rerun = existing.is_some();
    let connected_before = if existing.is_some() {
        let generation = app.store().assistant_secret_generation(&id)?;
        oauth_token_present(state_dir, &id, generation)
    } else {
        false
    };
    let human = !opts.machine;
    let interactive = opts.interactive && human;

    let grok_plan = if platform == Platform::Grok {
        Some(plan_grok(app, &id, supplied_routine)?)
    } else {
        None
    };

    let wake = platform.wake();
    let mut approval_secret: Option<String> = None;
    let mut key_reissue_required = false;
    let mut warning: Option<&'static str> = None;
    match &existing {
        None => {
            approval_secret = Some(app.store().register_assistant(&id, wake.clone())?);
        }
        Some(config) => {
            if opts.new_key {
                approval_secret = Some(app.store().register_assistant(&id, wake.clone())?);
                if connected_before {
                    warning = Some(
                        "Approval key rotated for an already-connected assistant; existing OAuth tokens were revoked and the assistant must re-approve with the new key.",
                    );
                    if human {
                        eprintln!(
                            "Warning: Reissued the approval key for the connected {} assistant. The previous OAuth token is invalid; approve OAuth again with the new key.",
                            platform.display_name()
                        );
                    }
                }
            } else {
                if config.wake != wake {
                    app.store().set_assistant_wake(&id, wake.clone())?;
                }
                key_reissue_required = !connected_before;
            }
        }
    }

    let wake_pr = if let Some(config) = supplied_wake_pr {
        let target = config.target().to_string();
        app.store().set_wake_pr(&id, config)?;
        Some(target)
    } else {
        existing_wake_pr.map(|config| config.target().to_string())
    };
    let doorbell_step = doorbell_platform.then(|| {
        let Some(target) = &wake_pr else {
            return format!("Wake setup pending. Run `{} --wake-pr 'owner/repo#N'` with your doorbell PR.",
                connect_cli_command(platform, &id));
        };
        match platform {
            Platform::Duet => format!("Add the doorbell repo to the Duet agent's project and subscribe to {target}. Use the prompt above."),
            Platform::Gemini => format!("In GitHub Settings > Notifications > Custom routing, route the doorbell organization's mail to the Gmail Gemini Agent reads (use a +alias if needed). Enable Includes your own updates. Give Gemini Agent the alert above with <PR title> replaced by the title of {target}."),
            _ => unreachable!(),
        }
    });
    let mut connected = {
        let generation = app.store().assistant_secret_generation(&id)?;
        oauth_token_present(state_dir, &id, generation)
    };
    let (service_status, stop) = {
        let state_dir = state_dir.to_path_buf();
        tokio::task::spawn_blocking(move || crate::service::status_for_connect(&state_dir)).await?
    };
    let service_active = service_status["active"].as_bool().unwrap_or(false);
    let relay_connected = service_status["relay_connected"].as_bool().unwrap_or(false);
    let service_state = service_status["service_state"].as_str().map(str::to_string);
    let service_error = service_status["service_error"].as_str().map(str::to_string);
    let relay_error = service_status["relay_error"].as_str().map(str::to_string);
    let relay_device_revoked = service_status["relay_device_revoked"]
        .as_bool()
        .unwrap_or(false);
    if relay_device_revoked {
        connected = false;
    }

    let mut guide_url: Option<String> = None;
    if platform == Platform::Muse {
        let base = relay_base
            .as_ref()
            .context("Could not determine the relay server's public URL.")?;
        let link = crate::connect_link_json(app, &id, false, false, Some(base.clone()))?;
        guide_url = link
            .get("guide_url")
            .and_then(Value::as_str)
            .map(str::to_string);
    }

    let events_subscribed = if wake == WakeMode::McpEvents {
        Some(has_event_subscription(state_dir, &id))
    } else {
        None
    };
    let next_step_for = |routine_configured: bool| -> Option<String> {
        if let Some(stop) = &stop {
            return Some(stop.next_step());
        }
        match service_state.as_deref() {
            Some("failed") => {
                return Some(crate::service::service_install_next_step(
                    service_error.as_deref().unwrap_or("unknown error"),
                ));
            }
            Some("in_progress") => {
                return Some(crate::service::service_in_progress_next_step());
            }
            _ => {}
        }
        let rotated = existing.is_some() && opts.new_key;
        if doorbell_platform {
            let approval = if approval_secret.is_none() && key_reissue_required {
                if opts.machine {
                    "Call the assistant tool with action connect and new_key:true to reissue the approval key. ".to_string()
                } else {
                    format!(
                        "Run `{} --new-key` to reissue the approval key. ",
                        connect_cli_command(platform, &id)
                    )
                }
            } else if rotated {
                "Re-approve OAuth with the new approval key. ".into()
            } else if !connected {
                format!(
                    "Add the server URL to {} and approve OAuth with the approval key. ",
                    platform.display_name()
                )
            } else {
                String::new()
            };
            return Some(format!(
                "{approval}{}",
                doorbell_step.as_deref().unwrap_or_default()
            ));
        }
        if !opts.machine {
            let command = connect_cli_command(platform, &id);
            if approval_secret.is_none() && key_reissue_required {
                return Some(format!(
                    "Run `{command} --new-key` to reissue the approval key, then approve OAuth in {}.",
                    platform.display_name()
                ));
            }
            if platform == Platform::Grok && !routine_configured {
                let approval = if rotated {
                    "Re-approve OAuth with the new approval key. "
                } else if !connected {
                    "Add the server URL, approve OAuth with the approval key, and paste the prompt into Grokbot. "
                } else {
                    ""
                };
                return Some(format!(
                    "{approval}Create a Grokbot routine webhook and run `{}`.",
                    grok_routine_command(&id)
                ));
            }
        }
        connect_next_step(
            platform,
            connected,
            rotated,
            approval_secret.as_deref(),
            key_reissue_required,
            events_subscribed,
            routine_configured,
        )
        .map(str::to_string)
    };
    let mut routine_url_out = match grok_plan {
        Some(GrokPlan::Configure(routine)) => {
            let url = routine.url().to_string();
            app.store().set_prepared_routine(&id, routine)?;
            Some(url)
        }
        Some(GrokPlan::Existing(url)) => Some(url),
        Some(GrokPlan::PendingRoutine) | None => None,
    };

    if human {
        let human_step = next_step_for(routine_url_out.is_some());
        print_human_values(
            rerun,
            connected,
            platform,
            &id,
            relay_base.as_deref(),
            approval_secret.as_deref(),
            key_reissue_required,
            guide_url.as_deref(),
            service_active,
            service_state.as_deref(),
            service_error.as_deref(),
            human_step.as_deref(),
        );
    }

    if interactive && platform == Platform::Grok && routine_url_out.is_none() {
        // Let the user connect Grokbot before entering its routine details.
        io::stdout().flush()?;
        eprintln!("Press Enter to finish without setting up a Grokbot routine.");
        if let Some(routine) = prompt_grok_routine() {
            let url = routine.url().to_string();
            app.store().set_prepared_routine(&id, routine)?;
            routine_url_out = Some(url);
        } else {
            eprintln!(
                "Routine setup pending. Run `{}` when you have a valid URL and key.",
                grok_routine_command(&id)
            );
        }
    }

    let next_step = next_step_for(routine_url_out.is_some());
    if human
        && let Some(step) = &doorbell_step
        && !next_step.as_deref().is_some_and(|next| next.contains(step))
    {
        println!("Wake: {step}");
    }

    let mut result = json!({
        "assistant": id,
        "platform": platform.as_str(),
        "wake": wake,
        "connected": connected,
        "connection": if connected { "oauth_token" } else { "none" },
        "url": relay_base
            .as_ref()
            .map(|base| format!("{}/mcp", base.trim_end_matches('/'))),
        "approval_secret": approval_secret,
        "key_reissue_required": key_reissue_required,
        "guide_url": guide_url,
        "routine_url": routine_url_out,
        "assistant_prompt": platform.assistant_prompt(),
        "events_subscribed": events_subscribed,
        "service_active": service_active,
        "relay_connected": relay_connected,
        "service_state": service_state,
        "service_error": service_error,
        "relay_error": relay_error,
        "warning": warning,
        "next_step": next_step,
    });
    if doorbell_platform {
        result["wake_pr"] = json!(wake_pr);
        result["wake_pending"] = json!(wake_pr.is_none());
        result["wake_setup"] = json!(doorbell_step);
    }
    Ok(result)
}

#[cfg(test)]
#[path = "connect_tests.rs"]
mod tests;
