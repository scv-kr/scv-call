use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use scv_call_core::{FileStore, WakeMode};
use serde_json::{Value, json};

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "scv-call-stdio-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn mcp_stdio_round_trip_over_json_lines() {
    let state_dir = temp_dir("state");
    let workspace = temp_dir("workspace");
    let workspace = workspace.canonicalize().unwrap();
    let mut session = McpSession::spawn(&state_dir);
    session.send(&rpc_request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "scv-call-test", "version": "0" }
        }),
    ));
    let initialize = session.recv();
    assert_eq!(initialize["id"], 1);
    assert_eq!(initialize["result"]["protocolVersion"], "2025-03-26");
    assert!(initialize["result"]["capabilities"]["tools"].is_object());
    assert_eq!(initialize["result"]["serverInfo"]["name"], "scv-call-admin");
    assert!(
        initialize["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("scv-call-contract/2")
    );

    session.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    session.send(&rpc_request(2, "tools/list", json!({})));
    let tools_response = session.recv();
    assert_eq!(tools_response["id"], 2);
    let tools = &tools_response["result"]["tools"];
    let names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 16);
    for name in [
        "session",
        "task_send",
        "task_get",
        "task_wait",
        "task_create",
        "relay",
        "service",
    ] {
        assert!(names.contains(&name), "{name}");
    }

    session.send(&rpc_request(
        3,
        "tools/call",
        json!({ "name": "assistant", "arguments": {"action": "list",} }),
    ));
    let assistant_response = session.recv();
    assert_eq!(assistant_response["id"], 3);
    let assistant_list = &assistant_response["result"];
    assert_eq!(assistant_list["isError"], false);
    assert_eq!(assistant_list["structuredContent"]["assistants"], json!([]));

    session.send(&rpc_request(
        4,
        "tools/call",
        json!({ "name": "task_get", "arguments": { "id": "t_missing" } }),
    ));
    let missing_response = session.recv();
    assert_eq!(missing_response["id"], 4);
    let missing = &missing_response["result"];
    assert_eq!(missing["isError"], true);
    assert_eq!(
        missing["structuredContent"]["error"]["code"],
        "invalid_argument"
    );

    session.send(&rpc_request(
        5,
        "tools/call",
        json!({
            "name": "check",
            "arguments": {"action": "set",
                "workspace": workspace.to_string_lossy(),
                "name": "unit",
                "argv": ["cargo", "test"]
            }
        }),
    ));
    let check_set_response = session.recv();
    assert_eq!(check_set_response["id"], 5);
    let check_set = &check_set_response["result"];
    assert_eq!(check_set["isError"], false);
    assert_eq!(check_set["structuredContent"]["check"]["name"], "unit");
    assert_eq!(check_set["structuredContent"]["check"]["timeout_secs"], 600);

    session.send(&rpc_request(
        6,
        "tools/call",
        json!({
            "name": "check",
            "arguments": {"action": "list", "workspace": workspace.to_string_lossy() }
        }),
    ));
    let check_list_response = session.recv();
    assert_eq!(check_list_response["id"], 6);
    let check_list = &check_list_response["result"];
    assert_eq!(check_list["isError"], false);
    assert_eq!(
        check_list["structuredContent"]["checks"][0]["argv"],
        json!(["cargo", "test"])
    );

    let (status, stderr) = session.finish();
    assert!(status.success(), "scv-call mcp exited with {}", status);
    assert!(
        stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&stderr)
    );

    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

struct McpSession {
    child: Child,
    stdin: Option<ChildStdin>,
    responses: Receiver<Value>,
    stdout_thread: Option<thread::JoinHandle<()>>,
    stderr_thread: Option<thread::JoinHandle<Vec<u8>>>,
}

impl McpSession {
    /// Spawns with an isolated HOME so a service installed on the test
    /// machine (systemd unit under the real HOME) cannot leak into the test.
    fn spawn(state_dir: &Path) -> Self {
        let home = state_dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        Self::spawn_with_home(state_dir, Some(&home))
    }

    fn spawn_with_home(state_dir: &Path, home: Option<&Path>) -> Self {
        Self::spawn_mode(state_dir, home, true)
    }

    fn spawn_mode(state_dir: &Path, home: Option<&Path>, admin: bool) -> Self {
        let state_dir_arg = state_dir.to_string_lossy().to_string();
        let mut command = Command::new(env!("CARGO_BIN_EXE_scv-call"));
        command.args(["--state-dir", &state_dir_arg, "mcp"]);
        if admin {
            command.arg("--admin");
        }
        if let Some(home) = home {
            command.env("HOME", home);
        }
        let fake_systemctl = state_dir.join("fake-systemctl");
        if fake_systemctl.exists() {
            command
                .env("SCV_CALL_SYSTEMCTL", fake_systemctl)
                .env("SCV_CALL_SYSTEMCTL_LOG", state_dir.join("systemctl.log"));
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, responses) = mpsc::channel();
        let stdout_thread = thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.unwrap();
                if line.trim().is_empty() {
                    continue;
                }
                let value: Value = serde_json::from_str(&line).unwrap();
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        let stderr_thread = thread::spawn(move || {
            let mut bytes = Vec::new();
            BufReader::new(stderr).read_to_end(&mut bytes).unwrap();
            bytes
        });
        Self {
            child,
            stdin,
            responses,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
        }
    }

    fn send(&mut self, value: &Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{value}").unwrap();
        stdin.flush().unwrap();
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(bytes).unwrap();
        stdin.flush().unwrap();
    }

    fn recv(&self) -> Value {
        self.responses
            .recv_timeout(Duration::from_secs(10))
            .expect("timed out waiting for MCP response")
    }

    fn try_recv(&self, timeout: Duration) -> Option<Value> {
        self.responses.recv_timeout(timeout).ok()
    }

    fn finish(mut self) -> (ExitStatus, Vec<u8>) {
        drop(self.stdin.take());
        let status = self.child.wait().unwrap();
        if let Some(handle) = self.stdout_thread.take() {
            handle.join().unwrap();
        }
        let stderr = match self.stderr_thread.take() {
            Some(handle) => handle.join().unwrap(),
            None => Vec::new(),
        };
        (status, stderr)
    }
}

impl Drop for McpSession {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

fn rpc_request(id: u64, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

fn initialize_session(session: &mut McpSession) {
    session.send(&rpc_request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "scv-call-test", "version": "0" },
        }),
    ));
    let response = session.recv();
    assert_eq!(response["id"], 1);
    assert!(
        response["result"].is_object(),
        "initialize failed: {response}"
    );
}

fn setup_wake_task(state_dir: &Path, workspace: &Path) -> String {
    let state_arg = state_dir.to_string_lossy().to_string();
    let workspace_arg = workspace.to_string_lossy().to_string();
    let registered = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .args([
            "--state-dir",
            &state_arg,
            "assistant",
            "register",
            "muse",
            "--wake",
            "poll",
        ])
        .output()
        .unwrap();
    assert!(
        registered.status.success(),
        "register failed: {}",
        String::from_utf8_lossy(&registered.stderr)
    );
    let created = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .args([
            "--state-dir",
            &state_arg,
            "--json",
            "task",
            "create",
            "--assistant",
            "muse",
            "--kind",
            "review",
            "--workspace-exact",
            "--workspace",
            &workspace_arg,
            "--instructions",
            "wait test",
        ])
        .output()
        .unwrap();
    assert!(
        created.status.success(),
        "task create failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let value: Value = serde_json::from_slice(&created.stdout).unwrap();
    value["task_id"].as_str().unwrap().to_string()
}

fn install_slow_systemctl(state_dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let path = state_dir.join("fake-systemctl");
    std::fs::write(&path, "#!/bin/sh\nsleep 0.2\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn install_autostart_stub(state_dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let path = state_dir.join("fake-systemctl");
    std::fs::write(
        &path,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$SCV_CALL_SYSTEMCTL_LOG\"\nif [ \"$1\" = is-active ]; then exit 3; fi\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let relay = state_dir.join("relay");
    std::fs::create_dir_all(&relay).unwrap();
    let account = relay.join("account.json");
    std::fs::write(
        &account,
        r#"{"origin":"https://scv.email","user_id":"u1","channel_id":"c1"}"#,
    )
    .unwrap();
    std::fs::set_permissions(&account, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn task_wait_request(id: u64, task_id: &str, timeout_secs: u64) -> Value {
    rpc_request(
        id,
        "tools/call",
        json!({
            "name": "task_wait",
            "arguments": { "task_id": task_id, "timeout_secs": timeout_secs },
        }),
    )
}

#[test]
fn task_wait_without_capability_returns_error_and_stdio_stays_responsive() {
    let state_dir = temp_dir("wait-state");
    let workspace = temp_dir("wait-workspace");
    let task_id = setup_wake_task(&state_dir, &workspace);
    let mut session = McpSession::spawn(&state_dir);
    initialize_session(&mut session);

    session.send(&task_wait_request(2, &task_id, 60));
    let error = session.recv();
    assert_eq!(error["id"], 2);
    assert_eq!(error["error"]["code"], -32601);
    assert_eq!(
        error["error"]["message"],
        "task_wait requires MCP task support; use task_get"
    );
    session.send(&rpc_request(3, "ping", json!({})));
    let ping = session.recv();
    assert_eq!(ping["id"], 3);
    assert_eq!(ping["result"], json!({}));

    session.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 2 }
    }));
    session.send(&rpc_request(4, "ping", json!({})));
    let pong = session.recv();
    assert_eq!(pong["id"], 4);
    assert_eq!(pong["result"], json!({}));
    assert!(
        session.try_recv(Duration::from_millis(100)).is_none(),
        "cancelled request must not produce a response"
    );

    let (status, stderr) = session.finish();
    assert!(status.success(), "scv-call mcp exited with {status}");
    assert!(
        stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&stderr)
    );
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn mcp_initialize_gate_notification_rules_and_parse_resilience() {
    let state_dir = temp_dir("protocol-state");
    let mut session = McpSession::spawn(&state_dir);

    session.send(&rpc_request(1, "tools/list", json!({})));
    let denied = session.recv();
    assert_eq!(denied["id"], 1);
    assert_eq!(denied["error"]["code"], -32002);
    assert_eq!(denied["error"]["message"], "server not initialized");

    session.send(&rpc_request(2, "ping", json!({})));
    let pong = session.recv();
    assert_eq!(pong["id"], 2);
    assert_eq!(pong["result"], json!({}));

    initialize_session(&mut session);

    session.send(&rpc_request(
        4,
        "notifications/cancelled",
        json!({ "requestId": 1 }),
    ));
    let notification_with_id = session.recv();
    assert_eq!(notification_with_id["id"], 4);
    assert_eq!(notification_with_id["error"]["code"], -32601);

    session.send_raw(&[0xff, b'\n']);
    let invalid_utf8 = session.recv();
    assert_eq!(invalid_utf8["id"], Value::Null);
    assert_eq!(invalid_utf8["error"]["code"], -32700);

    let mut oversized = vec![b'a'; 4 * 1024 * 1024 + 1];
    oversized.push(b'\n');
    session.send_raw(&oversized);
    let too_long = session.recv();
    assert_eq!(too_long["id"], Value::Null);
    assert_eq!(too_long["error"]["code"], -32700);

    session.send(&rpc_request(5, "ping", json!({})));
    let after_errors = session.recv();
    assert_eq!(after_errors["id"], 5);
    assert_eq!(after_errors["result"], json!({}));

    let (status, stderr) = session.finish();
    assert!(status.success(), "scv-call mcp exited with {status}");
    let stderr = String::from_utf8_lossy(&stderr);
    assert!(stderr.contains("invalid UTF-8"), "stderr: {stderr}");
    assert!(stderr.contains("line exceeds"), "stderr: {stderr}");
    let _ = std::fs::remove_dir_all(state_dir);
}

#[test]
fn first_modern_request_autostarts_once_without_initialize() {
    let home = temp_dir("autostart-home");
    let state_dir = home.join(".scv-call");
    std::fs::create_dir_all(&state_dir).unwrap();
    install_autostart_stub(&state_dir);
    let mut session = McpSession::spawn_with_home(&state_dir, Some(&home));

    session.send(&rpc_request(
        1,
        "tools/call",
        json!({
            "name": "assistant",
            "arguments": {"action": "list",},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }),
    ));
    let response = session.recv();
    assert_eq!(response["result"]["isError"], false);
    // Autostart runs in a background blocking task (service::spawn_autostart)
    // and must not delay the response, so wait for it with a generous bound:
    // first for the first systemctl call, then for the install to finish
    // (`restart` is its last systemctl call) so the stability check below
    // compares against a completed autostart, not one still in progress.
    let log = state_dir.join("systemctl.log");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !log.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "autostart was not called"
        );
        thread::sleep(Duration::from_millis(20));
    }
    while !std::fs::read_to_string(&log)
        .unwrap()
        .contains("restart scv-call.service")
    {
        assert!(
            std::time::Instant::now() < deadline,
            "autostart did not finish: {}",
            std::fs::read_to_string(&log).unwrap()
        );
        thread::sleep(Duration::from_millis(20));
    }

    initialize_session(&mut session);
    thread::sleep(Duration::from_millis(200));
    let first = std::fs::read_to_string(&log).unwrap();
    thread::sleep(Duration::from_millis(200));
    assert_eq!(std::fs::read_to_string(&log).unwrap(), first);
    assert_eq!(first.matches("daemon-reload").count(), 1, "log: {first}");
    let (status, _stderr) = session.finish();
    assert!(status.success());
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn mcp_rejects_requests_over_the_concurrency_limit() {
    let state_dir = temp_dir("busy-state");
    install_slow_systemctl(&state_dir);
    let home = state_dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut session = McpSession::spawn_with_home(&state_dir, Some(&home));
    initialize_session(&mut session);

    for id in 2..=17 {
        session.send(&rpc_request(
            id,
            "tools/call",
            json!({ "name": "service", "arguments": {"action": "restart",} }),
        ));
    }
    session.send(&rpc_request(
        18,
        "tools/call",
        json!({ "name": "service", "arguments": {"action": "restart",} }),
    ));
    let busy = session.recv();
    assert_eq!(busy["id"], 18);
    assert_eq!(busy["error"]["code"], -32000);
    assert_eq!(busy["error"]["message"], "busy");

    for id in 2..=17 {
        session.send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": id }
        }));
    }
    let mut pong = None;
    for id in 19..=38 {
        session.send(&rpc_request(id, "ping", json!({})));
        loop {
            let response = session.recv();
            if response["id"] == id {
                if response["error"]["code"] != -32000 {
                    pong = Some(response);
                }
                break;
            }
            assert!(
                (2..=17).contains(&response["id"].as_i64().unwrap()),
                "unexpected response while waiting for ping: {response}"
            );
        }
        if pong.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let pong = pong.expect("ping stayed busy after cancelled requests drained");
    assert_eq!(pong["result"], json!({}));

    let (status, stderr) = session.finish();
    assert!(status.success(), "scv-call mcp exited with {status}");
    assert!(
        stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&stderr)
    );
    let _ = std::fs::remove_dir_all(state_dir);
}

#[test]
fn mcp_internal_errors_are_fixed_and_logged_to_stderr() {
    let state_dir = temp_dir("internal-state");
    let tasks_dir = state_dir.join("tasks");
    std::fs::create_dir_all(&tasks_dir).unwrap();
    let task_id = "t_00000000000000000000";
    std::fs::write(tasks_dir.join(format!("{task_id}.json")), b"{not json").unwrap();

    let mut session = McpSession::spawn(&state_dir);
    initialize_session(&mut session);
    session.send(&rpc_request(
        2,
        "tools/call",
        json!({
            "name": "task_get",
            "arguments": { "id": task_id }
        }),
    ));
    let response = session.recv();
    assert_eq!(response["result"]["isError"], true);
    assert_eq!(
        response["result"]["structuredContent"]["error"]["code"],
        "internal"
    );
    assert_eq!(
        response["result"]["structuredContent"]["error"]["message"],
        "tool operation failed"
    );
    assert!(!response.to_string().contains("not json"));

    let (status, stderr) = session.finish();
    assert!(status.success(), "scv-call mcp exited with {status}");
    let stderr = String::from_utf8_lossy(&stderr);
    assert!(
        stderr.contains("scv-call mcp: internal error:"),
        "stderr: {stderr}"
    );
    assert!(stderr.contains(task_id), "stderr: {stderr}");
    let _ = std::fs::remove_dir_all(state_dir);
}

#[test]
fn cli_json_runtime_errors_use_structured_shape() {
    let state_dir = temp_dir("cli-json-state");
    let state_arg = state_dir.to_string_lossy().to_string();
    let missing_id = "t_00000000000000000000";
    let missing = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .args([
            "--state-dir",
            &state_arg,
            "--json",
            "task",
            "status",
            missing_id,
        ])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(missing.stdout.is_empty());
    let payload: Value = serde_json::from_slice(&missing.stderr).unwrap();
    assert_eq!(payload["error"]["code"], "invalid_argument");
    assert_eq!(
        payload["error"]["message"],
        format!("task not found: {missing_id}")
    );

    let blocker = state_dir.join("state-file");
    std::fs::write(&blocker, b"not a directory").unwrap();
    let blocker_arg = blocker.to_string_lossy().to_string();
    let internal = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .args(["--state-dir", &blocker_arg, "--json", "assistant", "list"])
        .output()
        .unwrap();
    assert!(!internal.status.success());
    assert!(internal.stdout.is_empty());
    let payload: Value = serde_json::from_slice(&internal.stderr).unwrap();
    assert_eq!(payload["error"]["code"], "internal");
    assert_eq!(payload["error"]["message"], "tool operation failed");
    assert!(!String::from_utf8_lossy(&internal.stderr).contains(&blocker_arg));
    let _ = std::fs::remove_dir_all(state_dir);
}

#[test]
fn mcp_rejects_duplicate_in_flight_request_id() {
    let state_dir = temp_dir("dup-id-state");
    install_slow_systemctl(&state_dir);
    let home = state_dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut session = McpSession::spawn_with_home(&state_dir, Some(&home));
    initialize_session(&mut session);

    session.send(&rpc_request(
        42,
        "tools/call",
        json!({
            "name": "service",
            "arguments": {"action": "restart",}
        }),
    ));
    std::thread::sleep(Duration::from_millis(50));
    session.send(&rpc_request(42, "ping", json!({})));

    let dup = session.recv();
    assert_eq!(dup["id"], 42);
    assert_eq!(dup["error"]["code"], -32600);
    assert_eq!(dup["error"]["message"], "duplicate request id");

    session.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 42 }
    }));
    let (status, _stderr) = session.finish();
    assert!(status.success(), "scv-call mcp exited with {status}");
    let _ = std::fs::remove_dir_all(state_dir);
}

#[test]
fn mcp_eof_cancels_all_in_flight_requests() {
    use std::time::Instant;

    let state_dir = temp_dir("eof-state");
    install_slow_systemctl(&state_dir);
    let eof_home = state_dir.join("home");
    std::fs::create_dir_all(&eof_home).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["mcp", "--admin"])
        .env("HOME", &eof_home)
        .env("SCV_CALL_SYSTEMCTL", state_dir.join("fake-systemctl"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        "{}",
        rpc_request(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "eof-test", "version": "0" }
            })
        )
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut init_line = String::new();
    stdout.read_line(&mut init_line).unwrap();
    assert!(serde_json::from_str::<Value>(&init_line).unwrap()["result"].is_object());

    for id in [10, 11] {
        writeln!(
            stdin,
            "{}",
            rpc_request(
                id,
                "tools/call",
                json!({
                    "name": "service",
                    "arguments": {"action": "restart",}
                })
            )
        )
        .unwrap();
    }
    stdin.flush().unwrap();
    drop(stdin);

    let started = Instant::now();
    let mut responses = Vec::new();
    for line in stdout.lines() {
        let line = line.unwrap();
        if !line.trim().is_empty() {
            responses.push(serde_json::from_str::<Value>(&line).unwrap());
        }
    }
    let status = child.wait().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "EOF must cancel all in-flight requests immediately (took {:?})",
        started.elapsed()
    );
    assert!(status.success(), "scv-call mcp exited with {status}");
    assert!(
        responses.iter().all(|r| r["id"] != 10 && r["id"] != 11),
        "cancelled requests must not emit a response: {responses:?}"
    );
    let _ = std::fs::remove_dir_all(state_dir);
}

#[test]
fn mcp_exits_with_error_and_stops_work_when_stdout_closes() {
    use std::time::Instant;

    let state_dir = temp_dir("broken-stdout-state");
    let workspace = temp_dir("broken-stdout-ws");
    let store = FileStore::open(&state_dir).unwrap();
    store.register_assistant("muse", WakeMode::Poll).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["mcp", "--admin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        "{}",
        rpc_request(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "broken-stdout-test", "version": "0" }
            })
        )
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut init_line = String::new();
    stdout.read_line(&mut init_line).unwrap();

    // Close stdout so the writer fails on the next response.
    drop(stdout);

    let _ = writeln!(stdin, "{}", rpc_request(2, "ping", json!({})));
    let _ = stdin.flush();

    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "scv-call mcp did not exit after stdout closed"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        !status.success(),
        "scv-call mcp must exit non-zero when stdout fails"
    );

    // Writing a mutating request after stdout failure cannot create a task.
    let _ = writeln!(
        stdin,
        "{}",
        rpc_request(
            3,
            "tools/call",
            json!({
                "name": "task_create",
                "arguments": {
                    "assistant": "muse",
                    "kind": "review",
                    "workspace_exact": true,
                    "workspace": workspace.to_string_lossy(),
                    "instructions": "must not be created"
                }
            })
        )
    );
    drop(stdin);
    assert!(store.list(None).unwrap().is_empty());

    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn everyday_mcp_hides_admin_tools_and_rejects_calls_as_unknown() {
    let state = temp_dir("everyday");
    let home = state.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut mcp = McpSession::spawn_mode(&state, Some(&home), false);
    mcp.send(&rpc_request(
        1,
        "initialize",
        json!({"protocolVersion":"2025-03-26"}),
    ));
    let init = mcp.recv();
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call");
    let instructions = init["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("everyday"));
    assert!(!instructions.contains("service"));
    mcp.send(&rpc_request(2, "tools/list", json!({})));
    let listed = mcp.recv();
    let names: Vec<_> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "task_create",
            "task_list",
            "task_get",
            "task_wait",
            "task_send",
            "task_wake",
            "task_cancel",
            "session"
        ]
    );
    mcp.send(&rpc_request(
        3,
        "tools/call",
        json!({"name":"service","arguments":{"action":"status"}}),
    ));
    let refused = mcp.recv();
    assert_eq!(refused["result"]["isError"], true);
    assert_eq!(
        refused["result"]["structuredContent"]["error"],
        json!({
            "code":"invalid_argument","message":"unknown tool: service"
        })
    );
    mcp.send(&rpc_request(
        4,
        "tools/call",
        json!({"name":"session","arguments":{"action":"close","workspace":"unused"}}),
    ));
    let invalid = mcp.recv();
    assert_eq!(invalid["result"]["isError"], true);
    assert_eq!(
        invalid["result"]["structuredContent"]["error"]["code"],
        "invalid_argument"
    );
    assert!(
        invalid["result"]["structuredContent"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("workspace")
    );
    let (status, _) = mcp.finish();
    assert!(status.success());
    let _ = std::fs::remove_dir_all(state);
}

/// MCP file arguments must name regular files: a FIFO (or a device such as
/// /dev/zero) would block or grow the read forever, and the request could
/// never answer or be cancelled. Only the FIFO is exercised here, because an
/// unfixed build would exhaust memory on /dev/zero.
#[test]
fn mcp_file_arguments_refuse_non_regular_files() {
    let state_dir = temp_dir("fifo-state");
    let workspace = temp_dir("fifo-workspace").canonicalize().unwrap();
    let fifo = state_dir.join("instructions.fifo");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let mut session = McpSession::spawn(&state_dir);
    initialize_session(&mut session);
    let calls = [
        json!({
            "name": "task_create",
            "arguments": {
                "assistant": "muse",
                "kind": "review",
                "workspace": workspace,
                "workspace_exact": true,
                "instructions_file": fifo,
            },
        }),
        json!({
            "name": "rules",
            "arguments": { "action": "set", "default": true, "text_file": fifo },
        }),
    ];
    for (index, call) in calls.into_iter().enumerate() {
        let id = 2 + index as u64;
        session.send(&rpc_request(id, "tools/call", call.clone()));
        let response = session.try_recv(Duration::from_secs(3));
        if response.is_none() {
            // Release the reader stuck in open(2) so the child can exit.
            drop(std::fs::OpenOptions::new().write(true).open(&fifo));
        }
        let response = response.unwrap_or_else(|| panic!("no answer to {call}"));
        assert_eq!(response["id"], id);
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert_eq!(
            response["result"]["structuredContent"]["error"]["code"], "invalid_argument",
            "{response}"
        );
    }
    let (status, _) = session.finish();
    assert!(status.success());
    let _ = std::fs::remove_dir_all(&state_dir);
    let _ = std::fs::remove_dir_all(&workspace);
}
