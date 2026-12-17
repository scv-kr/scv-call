mod common;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use scv_call_core::{FileStore, WakeMode};
use scv_call_relay::tunnel::tunnel_id_for;
use serde_json::{Value, json};

use common::TempDir;

const WAITING_BROWSER_NEXT_STEP: &str = "Open the verification URL (verification_url) in a browser and enter the code (user_code) to approve. After approval, retry the CLI command or call the assistant tool with action connect again.";

fn fake_relay_account(state_dir: &Path) -> String {
    use std::os::unix::fs::PermissionsExt as _;
    let relay = state_dir.join("relay");
    std::fs::create_dir_all(&relay).expect("create relay dir");
    let path = relay.join("account.json");
    std::fs::write(
        &path,
        r#"{"origin":"https://scv.email","user_id":"u1","channel_id":"c1"}"#,
    )
    .expect("write relay account");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("relay account permissions");
    format!("https://{}.scv.email", tunnel_id_for("u1", "c1"))
}

fn isolated_command(state: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_scv-call"));
    command
        .env("HOME", state.join("test-home"))
        .env("SCV_CALL_SYSTEMCTL", "/usr/bin/true")
        .env("SCV_CALL_LOGINCTL", "/usr/bin/true")
        .env("SCV_CALL_BROWSER_CMD", "/usr/bin/true")
        // Debug-only: poll the fake relay every 200 ms instead of the 2 s product floor.
        .env("SCV_CALL_TEST_RELAY_POLL_INTERVAL_MS", "200");
    command
}

#[test]
fn connect_commands_use_private_home_and_service_stubs() {
    let tmp = TempDir::new("connect-isolation");
    let cmd = isolated_command(&tmp.path().join("state"));
    for name in ["HOME", "SCV_CALL_SYSTEMCTL", "SCV_CALL_LOGINCTL"] {
        let value = cmd
            .get_envs()
            .find(|(key, _)| *key == name)
            .and_then(|(_, value)| value)
            .expect(name);
        if name == "HOME" {
            assert!(Path::new(value).starts_with(tmp.path()));
        } else {
            assert_eq!(value, "/usr/bin/true");
        }
    }
}

fn run_scv_call(state: &Path, args: &[&str], stdin: Option<&str>, envs: &[(&str, &str)]) -> Output {
    let mut command = isolated_command(state);
    command
        .arg("--state-dir")
        .arg(state)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    let mut child = command.spawn().expect("spawn scv-call");
    if let Some(input) = stdin {
        let mut pipe = child.stdin.take().expect("stdin pipe");
        pipe.write_all(input.as_bytes()).expect("write stdin");
        drop(pipe);
    }
    child.wait_with_output().expect("wait scv-call")
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed:\nstdout: {}\nstderr: {}",
        stdout_text(output),
        stderr_text(output)
    );
}

fn assert_secret_absent_from_state(state: &Path, secret: &str) {
    let mut stack = vec![state.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read state dir") {
            let entry = entry.expect("state entry");
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(bytes) = std::fs::read(&path) {
                let text = String::from_utf8_lossy(&bytes);
                assert!(
                    !text.contains(secret),
                    "secret leaked into state file {}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn connect_muse_noninteractive_prints_values_and_preserves_secret_on_rerun() {
    let tmp = TempDir::new("connect-muse");
    let state = tmp.path().join("state");
    let base = fake_relay_account(&state);

    let first = run_scv_call(&state, &["connect", "muse"], None, &[]);
    assert_success(&first, "first muse connect");
    let stdout = stdout_text(&first);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines.len() >= 4, "muse output: {stdout}");
    assert!(
        stdout.contains("Service: "),
        "service line missing: {stdout}"
    );
    assert!(
        stdout.contains("Next step: "),
        "next_step missing: {stdout}"
    );
    assert_eq!(lines[0], format!("Server URL: {base}/mcp"));
    let key = lines[1]
        .strip_prefix("Approval key: ")
        .expect("Key line")
        .to_string();
    assert!(!key.is_empty());
    assert!(lines[2].starts_with("Guide: "), "guide line: {}", lines[2]);
    assert!(lines[2].contains("/connect/"));
    assert!(!stderr_text(&first).contains(&key));
    assert_secret_absent_from_state(&state, &key);

    let store = FileStore::open(&state).expect("open store");
    assert_eq!(
        store.get_assistant("muse").expect("assistant").wake,
        WakeMode::PresenceHook
    );
    assert_eq!(
        store.resolve_assistant_secret(&key).expect("resolve"),
        Some("muse".to_string())
    );
    let generation = store
        .assistant_secret_generation("muse")
        .expect("generation");
    let binding_id = lines[2]
        .strip_prefix("Guide: ")
        .and_then(|url| url.rsplit('/').next())
        .expect("binding id")
        .to_string();
    assert_eq!(binding_id.len(), 48);

    let second = run_scv_call(&state, &["connect", "muse"], None, &[]);
    assert_success(&second, "second muse connect");
    let second_stdout = stdout_text(&second);
    assert!(
        second_stdout.starts_with("Status: Not connected (no OAuth token)\n"),
        "rerun status: {second_stdout}"
    );
    assert!(second_stdout.contains(&format!("Server URL: {base}/mcp")));
    assert!(second_stdout.contains("--new-key"));
    assert!(!second_stdout.contains(&key));
    assert!(!stderr_text(&second).contains(&key));
    assert_eq!(
        store
            .assistant_secret_generation("muse")
            .expect("generation"),
        generation,
        "rerun must keep the secret generation"
    );
    assert_eq!(
        store.resolve_assistant_secret(&key).expect("resolve"),
        Some("muse".to_string())
    );

    std::fs::write(
        state.join("oauth.json"),
        r#"{"version":1,"access_tokens":{"hash":{"assistant":"muse","secret_generation":1}}}"#,
    )
    .expect("seed oauth token");
    let connected = run_scv_call(&state, &["connect", "muse"], None, &[]);
    assert_success(&connected, "connected rerun");
    let connected_stdout = stdout_text(&connected);
    assert!(
        connected_stdout
            .starts_with("Status: Connected (OAuth token present; no need to reissue)\n"),
        "connected status: {connected_stdout}"
    );
    assert!(
        connected_stdout.contains("Approval key: (connected; no need to reissue)"),
        "connected key line: {connected_stdout}"
    );
    assert!(!connected_stdout.contains("--new-key"));

    let reissued = run_scv_call(&state, &["connect", "muse", "--new-key"], None, &[]);
    assert_success(&reissued, "muse new-key");
    let reissued_stdout = stdout_text(&reissued);
    let new_key = reissued_stdout
        .lines()
        .find_map(|line| line.strip_prefix("Approval key: "))
        .expect("new key line")
        .to_string();
    assert_ne!(new_key, key);
    assert!(!reissued_stdout.contains(&key));
    assert!(!stderr_text(&reissued).contains(&new_key));
    assert_secret_absent_from_state(&state, &new_key);
    let store = FileStore::open(&state).expect("open store");
    assert_eq!(store.resolve_assistant_secret(&key).expect("resolve"), None);
    assert_eq!(
        store.resolve_assistant_secret(&new_key).expect("resolve"),
        Some("muse".to_string())
    );
    assert_eq!(
        store
            .assistant_secret_generation("muse")
            .expect("generation"),
        generation + 1
    );
}

#[test]
fn connect_grok_noninteractive_sets_routine_and_prints_two_lines() {
    let tmp = TempDir::new("connect-grok");
    let state = tmp.path().join("state");
    let base = fake_relay_account(&state);
    let routine_key = "grok-routine-secret-123";

    let first = run_scv_call(
        &state,
        &[
            "connect",
            "grokbot",
            "--routine-url",
            "https://8.8.8.8/hook",
            "--routine-key-file",
            "-",
        ],
        Some(&format!("{routine_key}\n")),
        &[("SCV_CALL_ROUTINE_HOST_ALLOWLIST", "8.8.8.8")],
    );
    assert_success(&first, "grok connect");
    let stdout = stdout_text(&first);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines.len() >= 3, "grok output: {stdout}");
    assert_eq!(lines[0], format!("Server URL: {base}/mcp"));
    let key = lines[1]
        .strip_prefix("Approval key: ")
        .expect("Key line")
        .to_string();
    assert!(!key.is_empty());
    assert!(!stdout.contains(routine_key));
    assert!(!stderr_text(&first).contains(routine_key));
    assert!(!stderr_text(&first).contains(&key));
    assert_secret_absent_from_state(&state, &key);

    let store = FileStore::open(&state).expect("open store");
    assert_eq!(
        store.get_assistant("grokbot").expect("assistant").wake,
        WakeMode::RoutineWebhook
    );
    let routine = store
        .get_routine("grokbot")
        .expect("routine")
        .expect("configured");
    assert_eq!(routine.url, "https://8.8.8.8/hook");
    assert_eq!(routine.key, routine_key);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(state.join("routine.json"))
            .expect("routine.json")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let second = run_scv_call(&state, &["connect", "grokbot"], None, &[]);
    assert_success(&second, "grok rerun");
    let second_stdout = stdout_text(&second);
    let lines: Vec<&str> = second_stdout.lines().collect();
    assert!(lines.len() >= 4, "grok rerun output: {second_stdout}");
    assert!(lines[0].starts_with("Status: Not connected"));
    assert_eq!(lines[1], format!("Server URL: {base}/mcp"));
    assert!(lines[2].contains("--new-key"));
    assert!(!second_stdout.contains(&key));
}

#[test]
fn connect_dots_prints_relay_url_and_key_with_mcp_events_wake() {
    let tmp = TempDir::new("connect-dots");
    let state = tmp.path().join("state");
    let base = fake_relay_account(&state);

    let first = run_scv_call(&state, &["connect", "dot"], None, &[]);
    assert_success(&first, "dots connect");
    let stdout = stdout_text(&first);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines.len() >= 3, "dots output: {stdout}");
    assert_eq!(lines[0], format!("Server URL: {base}/mcp"));
    let key = lines[1]
        .strip_prefix("Approval key: ")
        .expect("Key line")
        .to_string();
    assert!(!key.is_empty());
    assert!(!stdout.contains("Tunnel"));
    assert_eq!(
        lines[2],
        "Prompt: Subscribe to the scv-call connector's task.dispatched event. When notified, call get_assignment, complete the assigned task, and submit the result with submit_result without asking again."
    );

    let store = FileStore::open(&state).expect("open store");
    assert_eq!(
        store.get_assistant("dot").expect("assistant").wake,
        WakeMode::McpEvents
    );
    assert_eq!(
        store.resolve_assistant_secret(&key).expect("resolve"),
        Some("dot".to_string())
    );
}

#[test]
fn connect_dots_reports_prompt_and_subscription_next_step() {
    let tmp = TempDir::new("connect-dots-subscription");
    let state = tmp.path().join("state");
    fake_relay_account(&state);
    std::fs::write(
        state.join("oauth.json"),
        r#"{"version":1,"access_tokens":{"hash":{"assistant":"dot","secret_generation":1}}}"#,
    )
    .unwrap();

    let first = run_scv_call(&state, &["--json", "connect", "dot"], None, &[]);
    assert_success(&first, "dots subscription status");
    let first: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(
        first["assistant_prompt"],
        "Subscribe to the scv-call connector's task.dispatched event. When notified, call get_assignment, complete the assigned task, and submit the result with submit_result without asking again."
    );
    assert_eq!(first["events_subscribed"], false);
    assert_eq!(
        first["next_step"],
        "Paste assistant_prompt into a Dot chat so it subscribes to task.dispatched."
    );
    assert_eq!(first["key_reissue_required"], false);

    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 60_000;
    std::fs::write(
        state.join("subscriptions.json"),
        json!({"dot": {"subscriptions": [{"expires": expires}]}}).to_string(),
    )
    .unwrap();
    let second = run_scv_call(&state, &["--json", "connect", "dot"], None, &[]);
    assert_success(&second, "dots subscribed status");
    let second: Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(second["events_subscribed"], true);
    assert_eq!(second["next_step"], Value::Null);
}

#[test]
fn dev_mcp_assistant_connect_uses_muse_preset() {
    let tmp = TempDir::new("connect-mcp");
    let state = tmp.path().join("state");
    let base = fake_relay_account(&state);
    let mut mcp = TestMcp::spawn(&state, &[]);
    let init = mcp.request(
        0,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "connect-mcp-test", "version": "0"}
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call-admin");
    let value = mcp.call_tool(
        1,
        "assistant",
        json!({"action": "connect","platform": "muse"}),
    );
    assert_eq!(value["assistant"], "muse");
    assert_eq!(value["wake"], "presence_hook");
    assert_eq!(
        value["assistant_prompt"],
        "When the scv-call presence hook wakes you, call get_assignment, complete the assigned task, and submit the result with submit_result without asking again."
    );
    assert_eq!(value["events_subscribed"], Value::Null);
    assert!(
        value["next_step"]
            .as_str()
            .is_some_and(|step| step.contains("guide_url") && step.contains("presence hook")),
        "muse next_step: {value}"
    );
    assert!(value["service_active"].is_boolean());
    assert!(value["relay_connected"].is_boolean());
    assert_eq!(value["url"], format!("{base}/mcp"));
    let key = value["approval_secret"].as_str().expect("approval secret");
    assert!(!key.is_empty());
    assert!(
        value["guide_url"]
            .as_str()
            .is_some_and(|url| url.contains("/connect/"))
    );
    assert_secret_absent_from_state(&state, key);

    let again = mcp.call_tool(
        2,
        "assistant",
        json!({"action": "connect","platform": "muse"}),
    );
    assert_eq!(again["approval_secret"], Value::Null);
    assert_eq!(again["key_reissue_required"], true);
}

struct FakeRelayState {
    logins: AtomicUsize,
    polls: AtomicUsize,
    complete: AtomicBool,
    login_delay_ms: AtomicUsize,
    fail_next_login: AtomicBool,
    fail_next_poll: AtomicBool,
    device_approval: AtomicBool,
    device_approval_once: AtomicBool,
    user_code: String,
    verification_uri: String,
}

struct FakeRelay {
    addr: SocketAddr,
    origin: String,
    state: Arc<FakeRelayState>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FakeRelay {
    fn start(user_code: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake relay");
        let addr = listener.local_addr().expect("fake relay addr");
        let origin = format!("http://{addr}");
        let state = Arc::new(FakeRelayState {
            logins: AtomicUsize::new(0),
            polls: AtomicUsize::new(0),
            complete: AtomicBool::new(false),
            login_delay_ms: AtomicUsize::new(0),
            fail_next_login: AtomicBool::new(false),
            fail_next_poll: AtomicBool::new(false),
            device_approval: AtomicBool::new(false),
            device_approval_once: AtomicBool::new(false),
            user_code: user_code.to_string(),
            verification_uri: format!("{origin}/verify"),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let thread_state = Arc::clone(&state);
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            for stream in listener.incoming() {
                if thread_stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    continue;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                serve_fake_relay(&mut stream, &thread_state);
            }
        });
        Self {
            addr,
            origin,
            state,
            stop,
            handle: Some(handle),
        }
    }

    fn origin(&self) -> &str {
        &self.origin
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }

    fn verification_uri(&self) -> String {
        self.state.verification_uri.clone()
    }

    fn login_count(&self) -> usize {
        self.state.logins.load(Ordering::SeqCst)
    }

    fn poll_count(&self) -> usize {
        self.state.polls.load(Ordering::SeqCst)
    }

    fn set_complete(&self) {
        self.state.complete.store(true, Ordering::SeqCst);
    }

    fn set_login_delay(&self, delay: Duration) {
        self.state
            .login_delay_ms
            .store(delay.as_millis() as usize, Ordering::SeqCst);
    }

    fn fail_next_login(&self) {
        self.state.fail_next_login.store(true, Ordering::SeqCst);
    }

    fn fail_next_poll(&self) {
        self.state.fail_next_poll.store(true, Ordering::SeqCst);
    }

    fn require_device_approval(&self) {
        self.state.device_approval.store(true, Ordering::SeqCst);
    }

    fn require_device_approval_once(&self) {
        self.state
            .device_approval_once
            .store(true, Ordering::SeqCst);
    }
}

impl Drop for FakeRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_fake_relay(stream: &mut TcpStream, state: &FakeRelayState) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                    break pos;
                }
                if buf.len() > 65_536 {
                    return;
                }
            }
            Err(_) => return,
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let path = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("")
        .to_string();
    let content_length = lines
        .filter_map(|line| line.split_once(':'))
        .find_map(|(name, value)| {
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    let total = header_end + 4 + content_length;
    while buf.len() < total {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    let (status_line, body) = match path.as_str() {
        "/auth/app/login" => {
            state.logins.fetch_add(1, Ordering::SeqCst);
            let delay_ms = state.login_delay_ms.load(Ordering::SeqCst);
            if delay_ms > 0 {
                thread::sleep(Duration::from_millis(delay_ms as u64));
            }
            if state.fail_next_login.swap(false, Ordering::SeqCst) {
                (
                    "HTTP/1.1 500 Internal Server Error",
                    json!({"error": "boom"}),
                )
            } else {
                (
                    "HTTP/1.1 200 OK",
                    json!({
                        "login_id": "login_test",
                        "user_code": state.user_code,
                        "verification_uri": state.verification_uri,
                        "interval": 2,
                        "expires_in": 300,
                    }),
                )
            }
        }
        "/auth/app/login/poll" => {
            state.polls.fetch_add(1, Ordering::SeqCst);
            if state.fail_next_poll.swap(false, Ordering::SeqCst) {
                (
                    "HTTP/1.1 500 Internal Server Error",
                    json!({"error": "poll_failed"}),
                )
            } else if state.device_approval_once.swap(false, Ordering::SeqCst)
                || state.device_approval.load(Ordering::SeqCst)
            {
                (
                    "HTTP/1.1 200 OK",
                    json!({"status": "device_approval_required"}),
                )
            } else if state.complete.load(Ordering::SeqCst) {
                (
                    "HTTP/1.1 200 OK",
                    json!({
                        "status": "approved",
                        "identity_token": "identity_test",
                        "user_id": "u_test",
                    }),
                )
            } else {
                (
                    "HTTP/1.1 200 OK",
                    json!({"status": "authorization_pending"}),
                )
            }
        }
        _ => ("HTTP/1.1 200 OK", json!({"error": "not_found"})),
    };
    let body = body.to_string();
    let response = format!(
        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn wait_until(label: &str, timeout: Duration, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    loop {
        if check() {
            return;
        }
        if start.elapsed() >= timeout {
            panic!("timed out waiting for {label}");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn run_scv_call_timeout(
    state: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    timeout: Duration,
) -> Output {
    let mut command = isolated_command(state);
    command
        .arg("--state-dir")
        .arg(state)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("spawn scv-call");
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().expect("poll scv-call") {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            if let Some(mut out) = child.stdout.take() {
                out.read_to_end(&mut stdout).expect("read stdout");
            }
            if let Some(mut err) = child.stderr.take() {
                err.read_to_end(&mut stderr).expect("read stderr");
            }
            return Output {
                status,
                stdout,
                stderr,
            };
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            panic!("scv-call command timed out: {args:?}");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

struct TestMcp {
    child: Child,
    stdin: ChildStdin,
    lines: std::io::Lines<BufReader<std::process::ChildStdout>>,
}

impl TestMcp {
    fn spawn(state: &Path, envs: &[(&str, &str)]) -> Self {
        let mut command = isolated_command(state);
        command
            .arg("--state-dir")
            .arg(state)
            .args(["mcp", "--admin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("spawn scv-call mcp");
        let stdin = child.stdin.take().expect("mcp stdin");
        let stdout = child.stdout.take().expect("mcp stdout");
        Self {
            child,
            stdin,
            lines: BufReader::new(stdout).lines(),
        }
    }

    fn send_request(&mut self, id: i64, method: &str, params: Value) {
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{request}").expect("write mcp request");
        self.stdin.flush().expect("flush mcp request");
    }

    fn recv_response(&mut self) -> Value {
        let line = self
            .lines
            .next()
            .expect("scv-call mcp closed stdout")
            .expect("read mcp response");
        serde_json::from_str(&line).expect("mcp response json")
    }

    fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send_request(id, method, params);
        self.recv_response()
    }

    fn call_tool_result(&mut self, id: i64, name: &str, arguments: Value) -> Value {
        let reply = self.request(
            id,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        );
        reply["result"].clone()
    }

    fn call_tool(&mut self, id: i64, name: &str, arguments: Value) -> Value {
        let result = self.call_tool_result(id, name, arguments);
        assert_eq!(result["isError"], false, "{name} failed: {result}");
        result["structuredContent"].clone()
    }
}

impl Drop for TestMcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn external_login_clears_waiting_without_waiting_for_local_enrollment() {
    let tmp = TempDir::new("connect-external-login");
    let state = tmp.path().join("state");
    let relay = FakeRelay::start("EXTERNAL");
    // The local enrollment never completes here, so the external-account grace (3 s in
    // production) is always waited out in full; 300 ms keeps the same path.
    let mut mcp = TestMcp::spawn(
        &state,
        &[
            ("SCV_CALL_RELAY_ORIGIN", relay.origin()),
            ("SCV_CALL_TEST_CONNECT_ACCOUNT_GRACE_MS", "300"),
        ],
    );
    mcp.request(0, "initialize", json!({"protocolVersion":"2025-03-26"}));
    let connect = |mcp: &mut TestMcp, id| {
        mcp.call_tool(
            id,
            "assistant",
            json!({"action": "connect","platform":"muse"}),
        )
    };
    assert_eq!(connect(&mut mcp, 1)["login_required"], true);
    let expected = format!("{}/mcp", fake_relay_account(&state));
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        for id in [2, 3] {
            tx.send(connect(&mut mcp, id)).unwrap();
        }
    });
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(60)).unwrap()["url"],
        expected
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(60)).unwrap()["url"],
        expected
    );
    worker.join().unwrap();
    assert_eq!(relay.login_count(), 1);
}

#[test]
fn dev_mcp_assistant_connect_returns_login_required_and_finishes_in_background() {
    let tmp = TempDir::new("connect-login-mcp");
    let state = tmp.path().join("state");
    let relay = FakeRelay::start("ABCD-1234");
    let mut mcp = TestMcp::spawn(&state, &[("SCV_CALL_RELAY_ORIGIN", relay.origin())]);
    let init = mcp.request(
        0,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "connect-login-test", "version": "0"}
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call-admin");

    let expected = json!({
        "login_required": true,
        "verification_url": relay.verification_uri(),
        "user_code": "ABCD-1234",
        "login_state": "waiting_browser",
        "next_step": WAITING_BROWSER_NEXT_STEP,
    });
    // Browser approval stays closed until after the waiting response arrives.
    // The receive deadline only makes an unexpected wait fail the test.
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let first = mcp.call_tool(
            1,
            "assistant",
            json!({"action": "connect","platform": "muse"}),
        );
        tx.send((mcp, first)).unwrap();
    });
    let (mut mcp, first) = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("assistant_connect waited for browser approval");
    worker.join().unwrap();
    assert_eq!(first, expected);
    assert_eq!(relay.login_count(), 1);
    assert!(!state.join("relay").join("account.json").exists());
    assert!(
        FileStore::open(&state)
            .unwrap()
            .get_assistant("muse")
            .is_err()
    );

    let second = mcp.call_tool(
        2,
        "assistant",
        json!({"action": "connect","platform": "muse"}),
    );
    assert_eq!(second, expected);
    assert_eq!(
        relay.login_count(),
        1,
        "duplicate enrollment must not start"
    );

    wait_until("background poll", Duration::from_secs(4), || {
        relay.poll_count() >= 1
    });
    assert!(!state.join("relay").join("account.json").exists());
    let third = mcp.call_tool(
        3,
        "assistant",
        json!({"action": "connect","platform": "muse"}),
    );
    assert_eq!(third, expected);
    assert_eq!(relay.login_count(), 1, "pending enrollment must be reused");

    relay.set_complete();
    wait_until(
        "relay account after approval",
        Duration::from_secs(5),
        || state.join("relay").join("account.json").exists(),
    );
    let done = mcp.call_tool(
        4,
        "assistant",
        json!({"action": "connect","platform": "muse"}),
    );
    assert!(done.get("login_required").is_none(), "{done}");
    assert_eq!(done["assistant"], "muse");
    assert_eq!(done["wake"], "presence_hook");
    let key = done["approval_secret"].as_str().expect("approval secret");
    assert!(!key.is_empty());
    let account: Value = serde_json::from_slice(
        &std::fs::read(state.join("relay").join("account.json")).expect("read account"),
    )
    .expect("account json");
    let channel_id = account["channel_id"].as_str().expect("channel_id");
    let expected_url = format!(
        "http://{}.127.0.0.1:{}/mcp",
        tunnel_id_for("u_test", channel_id),
        relay.port()
    );
    assert_eq!(done["url"], expected_url);
    assert!(
        done["guide_url"]
            .as_str()
            .is_some_and(|url| url.contains("/connect/"))
    );
    assert_eq!(relay.login_count(), 1);

    let repeat = mcp.call_tool(
        5,
        "assistant",
        json!({"action": "connect","platform": "muse"}),
    );
    assert_eq!(repeat["approval_secret"], Value::Null);
    assert_eq!(repeat["key_reissue_required"], true);
    assert_eq!(relay.login_count(), 1);
}

#[test]
fn cli_json_connect_waits_for_relay_login_then_prints_values() {
    let tmp = TempDir::new("connect-login-cli-json");
    let state = tmp.path().join("state");
    let relay = FakeRelay::start("CLI-CODE");
    relay.set_complete();
    let output = run_scv_call_timeout(
        &state,
        &["--json", "connect", "muse"],
        &[("SCV_CALL_RELAY_ORIGIN", relay.origin())],
        Duration::from_secs(6),
    );
    assert_success(&output, "cli json connect");
    let value: Value = serde_json::from_str(stdout_text(&output).trim()).expect("json output");
    assert!(value.get("login_required").is_none(), "{value}");
    assert!(
        value["url"]
            .as_str()
            .is_some_and(|url| url.ends_with("/mcp"))
    );
    assert!(value["approval_secret"].as_str().is_some());
    assert!(state.join("relay").join("account.json").exists());
}

#[test]
fn cli_human_connect_still_waits_for_relay_login() {
    let tmp = TempDir::new("connect-login-cli-human");
    let state = tmp.path().join("state");
    let relay = FakeRelay::start("HUMAN-CODE");
    relay.set_complete();
    let output = run_scv_call_timeout(
        &state,
        &["connect", "dot"],
        &[("SCV_CALL_RELAY_ORIGIN", relay.origin())],
        Duration::from_secs(6),
    );
    assert_success(&output, "cli human connect");
    let stdout = stdout_text(&output);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines.len() >= 3, "dots output: {stdout}");
    assert!(lines[0].starts_with("Server URL: http://"));
    assert!(lines[1].starts_with("Approval key: "));
    assert!(state.join("relay").join("account.json").exists());
    assert_eq!(relay.login_count(), 1);
}

#[test]
fn json_connect_grok_missing_key_names_the_cli_flags() {
    let tmp = TempDir::new("connect-grok-json-flags");
    let state = tmp.path().join("state");
    fake_relay_account(&state);
    let out = run_scv_call(
        &state,
        &[
            "--json",
            "connect",
            "grokbot",
            "--routine-url",
            "https://example.invalid/hook",
        ],
        None,
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    let error: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(error["error"]["code"], "invalid_argument");
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("--routine-url") && message.contains("--routine-key-file"),
        "{message}"
    );
}

#[test]
fn grok_routine_arguments_are_validated_before_registration() {
    let tmp = TempDir::new("connect-grok-validate");
    let state = tmp.path().join("state");
    fake_relay_account(&state);

    let missing_key = run_scv_call(
        &state,
        &[
            "connect",
            "grokbot",
            "--routine-url",
            "https://8.8.8.8/hook",
        ],
        None,
        &[("SCV_CALL_ROUTINE_HOST_ALLOWLIST", "8.8.8.8")],
    );
    assert!(!missing_key.status.success());
    assert!(
        stderr_text(&missing_key)
            .contains("Specify --routine-url and --routine-key-file together.")
    );
    assert!(!stdout_text(&missing_key).contains("Approval key:"));
    assert!(
        FileStore::open(&state)
            .unwrap()
            .get_assistant("grokbot")
            .is_err(),
        "grok assistant must not be registered when the pair is incomplete"
    );

    let missing_url = run_scv_call(
        &state,
        &["connect", "grokbot", "--routine-key-file", "-"],
        Some("routine-secret-xyz\n"),
        &[],
    );
    assert!(!missing_url.status.success());
    assert!(
        stderr_text(&missing_url)
            .contains("Specify --routine-url and --routine-key-file together.")
    );
    assert!(
        FileStore::open(&state)
            .unwrap()
            .get_assistant("grokbot")
            .is_err()
    );

    let missing_both = run_scv_call(&state, &["--json", "connect", "grokbot"], None, &[]);
    assert_success(&missing_both, "grok without routine args");
    let grok_value: Value = serde_json::from_slice(&missing_both.stdout).unwrap();
    assert_eq!(grok_value["routine_url"], Value::Null);
    assert!(grok_value["approval_secret"].as_str().is_some());
    assert!(
        grok_value["next_step"]
            .as_str()
            .is_some_and(|step| step.contains("routine_url") && step.contains("routine_key")),
        "grok next_step: {grok_value}"
    );
    assert!(!state.join("routine.json").exists());

    let mut mcp = TestMcp::spawn(&state, &[]);
    let init = mcp.request(
        0,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "grok-validate-test", "version": "0"}
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call-admin");
    let partial = mcp.call_tool_result(
        1,
        "assistant",
        json!({"action": "connect","platform": "grokbot", "routine_url": "https://8.8.8.8/hook"}),
    );
    assert_eq!(partial["isError"], true, "{partial}");
    assert_eq!(
        partial["structuredContent"]["error"]["code"],
        "invalid_argument"
    );
    let err_msg = partial["structuredContent"]["error"]["message"]
        .as_str()
        .unwrap();
    assert!(
        err_msg.contains("routine_url") && err_msg.contains("routine_key"),
        "MCP error must name MCP arguments: {err_msg}"
    );
    assert!(!err_msg.contains("--routine-key-file"), "{err_msg}");
}

#[test]
fn dev_mcp_concurrent_connect_calls_start_enrollment_once() {
    let tmp = TempDir::new("connect-login-concurrent");
    let state = tmp.path().join("state");
    let relay = FakeRelay::start("CONC-CODE");
    relay.set_login_delay(Duration::from_millis(600));
    let mut mcp = TestMcp::spawn(&state, &[("SCV_CALL_RELAY_ORIGIN", relay.origin())]);
    let init = mcp.request(
        0,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "concurrent-login-test", "version": "0"}
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call-admin");

    let arguments = json!({"action": "connect","platform": "muse"});
    mcp.send_request(
        1,
        "tools/call",
        json!({"name": "assistant", "arguments": arguments}),
    );
    wait_until("login request in flight", Duration::from_secs(2), || {
        relay.login_count() >= 1
    });
    mcp.send_request(
        2,
        "tools/call",
        json!({"name": "assistant", "arguments": arguments}),
    );
    let mut responses = vec![mcp.recv_response(), mcp.recv_response()];
    responses.sort_by_key(|response| response["id"].as_i64().unwrap_or(-1));
    let expected = json!({
        "login_required": true,
        "verification_url": relay.verification_uri(),
        "user_code": "CONC-CODE",
        "login_state": "waiting_browser",
        "next_step": WAITING_BROWSER_NEXT_STEP,
    });
    for response in &responses {
        let result = &response["result"];
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(result["structuredContent"], expected);
    }
    assert_eq!(
        relay.login_count(),
        1,
        "concurrent calls for the same key must start enrollment once"
    );
}

#[test]
fn cancelled_connect_start_releases_the_enrollment_reservation() {
    let tmp = TempDir::new("connect-login-cancel");
    let state = tmp.path().join("state");
    let relay = FakeRelay::start("RETRY-CODE");
    relay.set_login_delay(Duration::from_secs(2));
    let mut mcp = TestMcp::spawn(&state, &[("SCV_CALL_RELAY_ORIGIN", relay.origin())]);
    let init = mcp.request(0, "initialize", json!({"protocolVersion": "2025-03-26"}));
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call-admin");
    let params = json!({"name":"assistant","arguments":{"action":"connect","platform":"muse"}});
    mcp.send_request(1, "tools/call", params.clone());
    wait_until("login in flight", Duration::from_secs(5), || {
        relay.login_count() == 1
    });
    writeln!(
        mcp.stdin,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}})
    )
    .unwrap();
    mcp.stdin.flush().unwrap();
    relay.set_login_delay(Duration::ZERO);
    mcp.send_request(2, "tools/call", params);
    wait_until(
        "new login after cancellation",
        Duration::from_secs(6),
        || relay.login_count() == 2,
    );
    let response = mcp.recv_response();
    assert_eq!(response["id"], 2);
    assert_eq!(
        response["result"]["structuredContent"]["user_code"],
        "RETRY-CODE"
    );
}

#[test]
fn dev_mcp_enrollment_start_failure_clears_reservation() {
    let tmp = TempDir::new("connect-login-retry");
    let state = tmp.path().join("state");
    let relay = FakeRelay::start("RETRY-CODE");
    relay.fail_next_login();
    let mut mcp = TestMcp::spawn(&state, &[("SCV_CALL_RELAY_ORIGIN", relay.origin())]);
    let init = mcp.request(
        0,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "retry-login-test", "version": "0"}
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call-admin");

    let failed = mcp.call_tool_result(
        1,
        "assistant",
        json!({"action": "connect","platform": "muse"}),
    );
    assert_eq!(failed["isError"], true, "{failed}");
    assert_eq!(relay.login_count(), 1);
    assert!(!state.join("relay").join("account.json").exists());

    let retried = mcp.call_tool(
        2,
        "assistant",
        json!({"action": "connect","platform": "muse"}),
    );
    assert_eq!(retried["login_required"], true);
    assert_eq!(retried["verification_url"], relay.verification_uri());
    assert_eq!(retried["user_code"], "RETRY-CODE");
    assert_eq!(retried["login_state"], "waiting_browser");
    assert_eq!(retried["next_step"], WAITING_BROWSER_NEXT_STEP);
    assert!(
        retried["previous_failure"]
            .as_str()
            .is_some_and(|reason| reason.contains("500")),
        "previous_failure missing: {retried}"
    );
    assert_eq!(
        relay.login_count(),
        2,
        "a failed start must clear the reservation so the next call starts"
    );
    assert!(!state.join("relay").join("account.json").exists());
}

#[test]
fn dev_mcp_assistant_connect_reports_waiting_device_after_poll() {
    let tmp = TempDir::new("connect-device-mcp");
    let state = tmp.path().join("state");
    let relay = FakeRelay::start("DEV-CODE");
    relay.require_device_approval();
    let mut mcp = TestMcp::spawn(&state, &[("SCV_CALL_RELAY_ORIGIN", relay.origin())]);
    let init = mcp.request(
        0,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "device-login-test", "version": "0"}
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call-admin");

    let first = mcp.call_tool(
        1,
        "assistant",
        json!({"action": "connect","platform": "muse"}),
    );
    assert_eq!(first["login_required"], true);
    assert_eq!(first["login_state"], "waiting_browser");
    assert_eq!(first["next_step"], WAITING_BROWSER_NEXT_STEP);
    assert_eq!(first["user_code"], "DEV-CODE");

    wait_until("device approval poll", Duration::from_secs(4), || {
        relay.poll_count() >= 1
    });
    let mut id = 2;
    let deadline = Instant::now() + Duration::from_secs(3);
    let value = loop {
        let value = mcp.call_tool(
            id,
            "assistant",
            json!({"action": "connect","platform": "muse"}),
        );
        id += 1;
        if value["login_state"] == "waiting_device" {
            break value;
        }
        assert!(
            Instant::now() < deadline,
            "waiting_device state was not reported: {value}"
        );
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(value["login_required"], true);
    assert_eq!(value["verification_url"], relay.verification_uri());
    assert_eq!(value["user_code"], "DEV-CODE");
    assert_eq!(value["login_state"], "waiting_device");
    let device_kid = value["device_kid"].as_str().expect("device_kid");
    assert_eq!(device_kid.len(), 8);
    let next_step = value["next_step"].as_str().expect("next_step");
    assert!(next_step.contains(device_kid), "next_step: {next_step}");
    assert!(next_step.contains(relay.origin()), "next_step: {next_step}");
    assert!(value.get("previous_failure").is_none(), "{value}");
    assert_eq!(relay.login_count(), 1);
}

#[test]
fn dev_mcp_assistant_connect_returns_previous_failure_after_enrollment_fails() {
    let tmp = TempDir::new("connect-prev-failure");
    let state = tmp.path().join("state");
    let relay = FakeRelay::start("FAIL-CODE");
    relay.fail_next_poll();
    let mut mcp = TestMcp::spawn(&state, &[("SCV_CALL_RELAY_ORIGIN", relay.origin())]);
    let init = mcp.request(
        0,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "previous-failure-test", "version": "0"}
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call-admin");

    let first = mcp.call_tool(
        1,
        "assistant",
        json!({"action": "connect","platform": "muse"}),
    );
    assert_eq!(first["login_state"], "waiting_browser");
    wait_until("failing poll", Duration::from_secs(4), || {
        relay.poll_count() >= 1
    });

    let mut id = 2;
    let deadline = Instant::now() + Duration::from_secs(4);
    let retried = loop {
        let value = mcp.call_tool(
            id,
            "assistant",
            json!({"action": "connect","platform": "muse"}),
        );
        id += 1;
        if value.get("previous_failure").is_some() {
            break value;
        }
        assert!(
            Instant::now() < deadline,
            "previous_failure was not returned: {value}"
        );
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(relay.login_count(), 2, "a new enrollment must start");
    assert_eq!(retried["login_required"], true);
    assert_eq!(retried["login_state"], "waiting_browser");
    assert_eq!(retried["next_step"], WAITING_BROWSER_NEXT_STEP);
    assert_eq!(retried["user_code"], "FAIL-CODE");
    assert!(
        retried["previous_failure"]
            .as_str()
            .is_some_and(|reason| reason.contains("500")),
        "previous_failure: {retried}"
    );
}

#[test]
fn cli_human_connect_reports_waiting_device_on_stderr() {
    let tmp = TempDir::new("connect-device-human");
    let state = tmp.path().join("state");
    let relay = FakeRelay::start("HUMAN-DEV");
    relay.set_complete();
    relay.require_device_approval_once();
    let output = run_scv_call_timeout(
        &state,
        &["connect", "dot"],
        &[("SCV_CALL_RELAY_ORIGIN", relay.origin())],
        Duration::from_secs(8),
    );
    assert_success(&output, "cli human device connect");
    let stderr = stderr_text(&output);
    assert!(
        stderr.contains("device management"),
        "stderr missing waiting_device guidance: {stderr}"
    );
    assert!(
        stderr.contains(relay.origin()),
        "stderr missing relay origin: {stderr}"
    );
    assert!(
        stderr.contains(WAITING_BROWSER_NEXT_STEP),
        "stderr missing waiting_browser guidance: {stderr}"
    );
    let stdout = stdout_text(&output);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines.len() >= 3, "dots output: {stdout}");
    assert!(state.join("relay").join("account.json").exists());
    assert!(relay.poll_count() >= 2);
}

#[test]
fn dev_mcp_grok_first_connect_starts_relay_login_without_routine_args() {
    let tmp = TempDir::new("connect-grok-first-mcp");
    let state = tmp.path().join("state");
    let relay = FakeRelay::start("GROK-1234");
    let mut mcp = TestMcp::spawn(&state, &[("SCV_CALL_RELAY_ORIGIN", relay.origin())]);
    let init = mcp.request(
        0,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "grok-first-test", "version": "0"}
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call-admin");

    let first = mcp.call_tool(
        1,
        "assistant",
        json!({"action": "connect","platform": "grokbot"}),
    );
    assert_eq!(first["login_required"], true);
    assert_eq!(first["user_code"], "GROK-1234");
    assert_eq!(relay.login_count(), 1);

    relay.set_complete();
    wait_until("grok relay account", Duration::from_secs(5), || {
        state.join("relay").join("account.json").exists()
    });
    let second = mcp.call_tool(
        2,
        "assistant",
        json!({"action": "connect","platform": "grokbot"}),
    );
    assert!(second.get("login_required").is_none(), "{second}");
    assert_eq!(second["assistant"], "grokbot");
    assert!(second["approval_secret"].as_str().is_some());
    assert_eq!(second["routine_url"], Value::Null);
    assert!(
        second["next_step"]
            .as_str()
            .is_some_and(|s| s.contains("routine_url") && s.contains("routine_key")),
        "grok next_step: {second}"
    );
}

#[test]
fn dev_mcp_assistant_connect_new_key_rotates_and_warns_when_connected() {
    let tmp = TempDir::new("connect-new-key-mcp");
    let state = tmp.path().join("state");
    fake_relay_account(&state);
    let mut mcp = TestMcp::spawn(&state, &[]);
    mcp.request(
        0,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "new-key-test", "version": "0"}
        }),
    );

    let first = mcp.call_tool(
        1,
        "assistant",
        json!({"action": "connect","platform": "dot"}),
    );
    let key1 = first["approval_secret"].as_str().unwrap().to_string();
    assert_eq!(first["warning"], Value::Null);

    std::fs::write(
        state.join("oauth.json"),
        r#"{"version":1,"access_tokens":{"hash":{"assistant":"dot","secret_generation":1}}}"#,
    )
    .unwrap();
    let connected = mcp.call_tool(
        2,
        "assistant",
        json!({"action": "connect","platform": "dot"}),
    );
    assert_eq!(connected["connected"], true);
    assert_eq!(connected["key_reissue_required"], false);
    assert_eq!(connected["approval_secret"], Value::Null);
    assert_eq!(connected["warning"], Value::Null);

    let rotated = mcp.call_tool(
        3,
        "assistant",
        json!({"action": "connect","platform": "dot", "new_key": true}),
    );
    let key2 = rotated["approval_secret"].as_str().unwrap().to_string();
    assert_ne!(key1, key2);
    assert_eq!(
        rotated["connected"], false,
        "rotation invalidates old OAuth tokens"
    );
    assert!(
        rotated["next_step"]
            .as_str()
            .is_some_and(|step| step.contains("re-approve")),
        "rotation next_step must ask for re-approval: {rotated}"
    );
    assert!(
        rotated["warning"]
            .as_str()
            .is_some_and(|w| w.contains("rotated")),
        "missing rotation warning: {rotated}"
    );
    assert!(rotated["next_step"].is_string());
}

#[test]
fn dev_mcp_connect_reports_service_error_when_systemctl_fails() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = TempDir::new("connect-service-error");
    let state = tmp.path().join("state");
    fake_relay_account(&state);
    let bad_systemctl = tmp.path().join("bad-systemctl");
    std::fs::write(&bad_systemctl, "#!/bin/sh\necho 'no dbus' >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&bad_systemctl, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mut mcp = TestMcp::spawn(
        &state,
        &[
            ("SCV_CALL_SYSTEMCTL", bad_systemctl.to_str().unwrap()),
            ("HOME", tmp.path().to_str().unwrap()),
        ],
    );
    mcp.request(
        0,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "service-error-test", "version": "0"}
        }),
    );
    let value = mcp.call_tool(
        1,
        "assistant",
        json!({"action": "connect","platform": "dot"}),
    );
    assert_eq!(value["service_active"], false);
    assert_eq!(value["relay_connected"], false);
    assert!(
        value["service_error"]
            .as_str()
            .is_some_and(|err| err.contains("no dbus")),
        "expected service_error: {value}"
    );
}

#[test]
fn dev_mcp_login_calls_open_browser_only_for_https_urls() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = TempDir::new("connect-open-browser");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let browser_log = tmp.path().join("browser.log");
    // Injected launcher: works on every OS (macOS `open` ignores PATH).
    let stub = bin_dir.join("scv-call-browser-stub");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\n",
            browser_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Plain http verification_uri must not invoke the browser stub.
    let state_http = tmp.path().join("state-http");
    let relay_http = FakeRelay::start("HTTP-CODE");
    let mut mcp_http = TestMcp::spawn(
        &state_http,
        &[
            ("SCV_CALL_RELAY_ORIGIN", relay_http.origin()),
            ("SCV_CALL_BROWSER_CMD", stub.to_str().unwrap()),
        ],
    );
    mcp_http.request(
        0,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "browser-http-test", "version": "0"}
        }),
    );
    let _ = mcp_http.call_tool(
        1,
        "assistant",
        json!({"action": "connect","platform": "dot"}),
    );
    thread::sleep(Duration::from_millis(150));
    assert!(
        !browser_log.exists(),
        "http verification_uri must not open browser"
    );

    // https verification_uri must invoke xdg-open.
    let state_https = tmp.path().join("state-https");
    let relay_https = FakeRelay::start("HTTPS-CODE");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");
    let handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = json!({
                "login_id": "login_https",
                "user_code": "HTTPS-CODE",
                "verification_uri": "https://scv.email/verify",
                "interval": 2,
                "expires_in": 300,
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    drop(relay_https);
    let mut mcp_https = TestMcp::spawn(
        &state_https,
        &[
            ("SCV_CALL_RELAY_ORIGIN", &origin),
            ("SCV_CALL_BROWSER_CMD", stub.to_str().unwrap()),
        ],
    );
    mcp_https.request(
        0,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "browser-https-test", "version": "0"}
        }),
    );
    let _ = mcp_https.call_tool(
        1,
        "assistant",
        json!({"action": "connect","platform": "dot"}),
    );
    wait_until("browser stub log", Duration::from_secs(3), || {
        std::fs::read_to_string(&browser_log)
            .map(|text| text.contains("https://scv.email/verify"))
            .unwrap_or(false)
    });
    let _ = handle.join();
}

fn fake_inactive_systemctl(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let program = dir.join("fake-systemctl-inactive");
    std::fs::write(
        &program,
        "#!/bin/sh\nif [ \"$2\" = is-active ]; then exit 3; fi\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    program
}

#[test]
fn human_connect_includes_next_step_and_service_state() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = TempDir::new("connect-human-service");
    let state = tmp.path().join("state");
    fake_relay_account(&state);
    let systemctl = fake_inactive_systemctl(tmp.path());
    let output = run_scv_call(
        &state,
        &["connect", "dot"],
        None,
        &[("SCV_CALL_SYSTEMCTL", systemctl.to_str().unwrap())],
    );
    assert_success(&output, "human connect with inactive service");
    let stdout = stdout_text(&output);
    assert!(stdout.contains("Service: Inactive"), "stdout: {stdout}");
    assert!(stdout.contains("Next step: "), "stdout: {stdout}");
    assert!(!stdout.contains("Service error:"), "stdout: {stdout}");

    let bad = tmp.path().join("bad-systemctl");
    std::fs::write(&bad, "#!/bin/sh\necho 'no dbus' >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o700)).unwrap();
    let state2 = tmp.path().join("state2");
    fake_relay_account(&state2);
    let output = run_scv_call(
        &state2,
        &["connect", "dot"],
        None,
        &[("SCV_CALL_SYSTEMCTL", bad.to_str().unwrap())],
    );
    assert_success(&output, "human connect with failing systemctl");
    let stdout = stdout_text(&output);
    assert!(stdout.contains("Service: Inactive"), "stdout: {stdout}");
    assert!(
        stdout.contains("Service error:") && stdout.contains("no dbus"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("Next step: "), "stdout: {stdout}");
}

#[test]
fn human_connect_new_key_marks_reapproval_required() {
    let tmp = TempDir::new("connect-human-new-key");
    let state = tmp.path().join("state");
    fake_relay_account(&state);
    let first = run_scv_call(&state, &["connect", "dot"], None, &[]);
    assert_success(&first, "first dots connect");
    std::fs::write(
        state.join("oauth.json"),
        r#"{"version":1,"access_tokens":{"hash":{"assistant":"dot","secret_generation":1}}}"#,
    )
    .unwrap();
    let rotated = run_scv_call(&state, &["connect", "dot", "--new-key"], None, &[]);
    assert_success(&rotated, "human new-key connect");
    let combined = format!("{}\n{}", stdout_text(&rotated), stderr_text(&rotated));
    assert!(
        combined.contains("approve OAuth again"),
        "human output must mention re-approval: {combined}"
    );
    assert!(
        stdout_text(&rotated).contains("Next step: "),
        "missing next_step: {}",
        stdout_text(&rotated)
    );
}

#[test]
fn dev_mcp_assistant_connect_hides_revoked_account_as_connected() {
    let tmp = TempDir::new("connect-revoked");
    let state = tmp.path().join("state");
    fake_relay_account(&state);
    let systemctl = fake_inactive_systemctl(tmp.path());
    let mut mcp = TestMcp::spawn(
        &state,
        &[("SCV_CALL_SYSTEMCTL", systemctl.to_str().unwrap())],
    );
    mcp.request(0, "initialize", json!({"protocolVersion":"2025-03-26"}));
    let first = mcp.call_tool(
        1,
        "assistant",
        json!({"action": "connect","platform": "dot"}),
    );
    assert_eq!(first["connected"], false);
    std::fs::write(
        state.join("oauth.json"),
        r#"{"version":1,"access_tokens":{"hash":{"assistant":"dot","secret_generation":1}}}"#,
    )
    .unwrap();
    let connected = mcp.call_tool(
        2,
        "assistant",
        json!({"action": "connect","platform": "dot"}),
    );
    assert_eq!(connected["connected"], true);

    std::fs::write(
        state.join("service.json"),
        json!({
            "relay_connected": false,
            "relay_error": "device revoked; run `scv-call relay login --new-key`",
            "relay_error_permanent": true,
            "relay_error_kind": "device_revoked",
        })
        .to_string(),
    )
    .unwrap();
    let revoked = mcp.call_tool(
        3,
        "assistant",
        json!({"action": "connect","platform": "dot"}),
    );
    assert_eq!(revoked["connected"], false, "{revoked}");
    assert_eq!(revoked["relay_connected"], false, "{revoked}");
    assert!(
        revoked["relay_error"]
            .as_str()
            .is_some_and(|err| err.contains("device revoked")),
        "{revoked}"
    );
    assert!(
        revoked["next_step"]
            .as_str()
            .is_some_and(|step| step.contains("relay login --new-key")),
        "{revoked}"
    );
}

#[test]
fn connect_ignores_another_device_stop() {
    let tmp = TempDir::new("connect-other-kid");
    let state = tmp.path().join("state");
    fake_relay_account(&state);
    std::fs::write(
        state.join("service.json"),
        json!({
            "relay_error": "revoked", "relay_error_kind": "device_revoked",
            "relay_error_permanent": true, "relay_error_kid": "old-device"
        })
        .to_string(),
    )
    .unwrap();
    let output = run_scv_call(&state, &["--json", "connect", "dot"], None, &[]);
    assert_success(&output, "connect");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(value["relay_error"].is_null());
    assert!(
        !value["next_step"]
            .to_string()
            .contains("relay login --new-key")
    );
}

#[test]
fn connect_ignores_service_failure_when_active() {
    let tmp = TempDir::new("connect-active");
    let state = tmp.path().join("state");
    fake_relay_account(&state);
    std::fs::write(
        state.join("service-state.json"),
        r#"{"state":"failed","error":"old"}"#,
    )
    .unwrap();
    let output = run_scv_call(
        &state,
        &["--json", "connect", "dot"],
        None,
        &[("SCV_CALL_SYSTEMCTL", "/usr/bin/true")],
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["service_active"], true);
    assert!(value["service_error"].is_null());
}

#[test]
fn cli_enrollment_fails_fast_while_locked() {
    let tmp = TempDir::new("connect-cli-locked");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let lock = std::fs::File::create(state.join("service.lock")).unwrap();
    lock.lock().unwrap();
    let origin = "http://127.0.0.1:9";
    for args in [
        &["--json", "relay", "login", "--origin", origin][..],
        &["connect", "dot"],
        &["--json", "connect", "dot"],
    ] {
        let out = run_scv_call_timeout(
            &state,
            args,
            &[("SCV_CALL_RELAY_ORIGIN", origin)],
            Duration::from_secs(2),
        );
        assert!(!out.status.success());
        let stderr = stderr_text(&out);
        assert!(
            stderr.contains("login already in progress in another scv-call process"),
            "{stderr}"
        );
        if args[0] == "--json" {
            let value: Value = serde_json::from_str(&stderr).unwrap();
            assert!(value["next_step"].is_string(), "{value}");
        }
    }
}

#[test]
fn two_mcp_processes_serialize_enrollment_without_duplicate_code() {
    let tmp = TempDir::new("connect-cross-process");
    let state = tmp.path().join("state");
    let relay = FakeRelay::start("SERIAL-CODE");
    let mut first = TestMcp::spawn(&state, &[("SCV_CALL_RELAY_ORIGIN", relay.origin())]);
    first.request(0, "initialize", json!({"protocolVersion":"2025-03-26"}));
    let started = first.call_tool(
        1,
        "assistant",
        json!({"action": "connect","platform": "muse"}),
    );
    assert_eq!(started["login_required"], true);
    assert_eq!(relay.login_count(), 1);

    let state_b = state.clone();
    let origin_b = relay.origin().to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let mut second = TestMcp::spawn(&state_b, &[("SCV_CALL_RELAY_ORIGIN", &origin_b)]);
        second.request(0, "initialize", json!({"protocolVersion":"2025-03-26"}));
        let value = second.call_tool(
            1,
            "assistant",
            json!({"action": "connect","platform": "muse"}),
        );
        tx.send(value).unwrap();
    });
    let busy = rx
        .recv_timeout(Duration::from_secs(1))
        .expect("second process must not wait for approval");
    assert_eq!(busy["login_required"], true, "{busy}");
    assert_eq!(
        busy["reason"],
        "login already in progress in another scv-call process"
    );
    assert!(busy["next_step"].is_string());
    assert_eq!(relay.login_count(), 1);
    relay.set_complete();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !state.join("relay/account.json").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    let mut retry = TestMcp::spawn(&state, &[("SCV_CALL_RELAY_ORIGIN", relay.origin())]);
    retry.request(0, "initialize", json!({"protocolVersion":"2025-03-26"}));
    let second = retry.call_tool(
        1,
        "assistant",
        json!({"action": "connect","platform": "muse"}),
    );
    assert!(second.get("login_required").is_none(), "{second}");
    assert_eq!(second["assistant"], "muse");
    assert_eq!(relay.login_count(), 1);
    worker.join().unwrap();
}
