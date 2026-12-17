use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use scv_call_app::App;
use scv_call_core::{FileStore, NewTask, TaskKind, TaskResult, TaskState, WakeMode, now_rfc3339};
use serde_json::{Value, json};

const TASK_CAPABILITY_ERROR: &str = "task_wait requires MCP task support; use task_get";

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "scv-call-tasks-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn rpc_request(id: u64, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "scv-call-task-test", "version": "0" },
        "io.modelcontextprotocol/clientCapabilities": {
            "extensions": {
                "io.modelcontextprotocol/tasks": {},
            },
        },
    })
}

fn modern_meta_without_tasks() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "scv-call-task-test", "version": "0" },
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

fn modern_request(id: u64, method: &str, mut params: Value) -> Value {
    params["_meta"] = modern_meta();
    rpc_request(id, method, params)
}

struct McpSession {
    child: Child,
    stdin: Option<ChildStdin>,
    responses: Receiver<Value>,
    stdout_thread: Option<thread::JoinHandle<()>>,
    stderr_thread: Option<thread::JoinHandle<Vec<u8>>>,
}

impl McpSession {
    fn spawn(state_dir: &Path) -> Self {
        let state_dir_arg = state_dir.to_string_lossy().to_string();
        let mut child = Command::new(env!("CARGO_BIN_EXE_scv-call"))
            .args(["--state-dir", &state_dir_arg, "mcp"])
            .env("HOME", state_dir)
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

    fn recv(&self) -> Value {
        self.responses
            .recv_timeout(Duration::from_secs(10))
            .expect("timed out waiting for MCP response")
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

fn initialize_legacy(session: &mut McpSession) {
    session.send(&rpc_request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "scv-call-task-test", "version": "0" },
        }),
    ));
    assert!(session.recv()["result"].is_object());
}

fn new_store_task(store: &FileStore, workspace: &Path, instructions: &str) -> String {
    store
        .create(NewTask {
            assistant: "muse".into(),
            kind: TaskKind::Review,
            workspace: workspace.to_path_buf(),
            instructions: instructions.into(),
        })
        .unwrap()
        .id
}

fn complete_task(store: &FileStore, task_id: &str) {
    store
        .transition(task_id, TaskState::Accepted, None)
        .unwrap();
    store
        .submit_result(
            "muse",
            task_id,
            TaskResult {
                summary: "done".into(),
                checks: Vec::new(),
                submitted_at: now_rfc3339(),
                warnings: Vec::new(),
                delegations: Vec::new(),
                extras: Default::default(),
            },
        )
        .unwrap();
}

fn create_wait(session: &mut McpSession, request_id: u64, task_id: &str, timeout: u64) -> Value {
    session.send(&modern_request(
        request_id,
        "tools/call",
        json!({
            "name": "task_wait",
            "arguments": { "task_id": task_id, "timeout_secs": timeout },
        }),
    ));
    session.recv()
}

fn get_task(session: &mut McpSession, request_id: u64, mcp_task_id: &str) -> Value {
    session.send(&modern_request(
        request_id,
        "tasks/get",
        json!({ "taskId": mcp_task_id }),
    ));
    session.recv()
}

fn wait_for_terminal(session: &mut McpSession, first_request_id: u64, mcp_task_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(8);
    for offset in 0.. {
        let response = get_task(session, first_request_id + offset, mcp_task_id);
        if response["result"]["status"] != "working" {
            return response;
        }
        assert!(Instant::now() < deadline, "MCP task did not finish");
        thread::sleep(Duration::from_millis(100));
    }
    unreachable!()
}

fn assert_cacheable_modern_result(result: &Value) {
    assert_eq!(result["resultType"], "complete");
    assert_eq!(result["ttlMs"], 0);
    assert_eq!(result["cacheScope"], "private");
}

fn assert_task_metadata(result: &Value) {
    assert!(result["taskId"].as_str().unwrap().starts_with("tw_"));
    assert!(result["status"].is_string());
    assert!(result["createdAt"].is_string());
    assert!(result["lastUpdatedAt"].is_string());
    assert!(result["ttlMs"].as_u64().unwrap() >= 3_600_000);
    assert_eq!(result["pollIntervalMs"], 2000);
}

fn finish_cleanly(session: McpSession) {
    let (status, stderr) = session.finish();
    assert!(status.success(), "scv-call mcp exited with {status}");
    assert!(
        stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&stderr)
    );
}

#[test]
fn modern_exchange_schema_progress_and_completion() {
    let state_dir = temp_dir("modern-state");
    let workspace = temp_dir("modern-workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let task_id = new_store_task(&store, &workspace, "modern");

    let mut session = McpSession::spawn(&state_dir);
    session.send(&modern_request(1, "server/discover", json!({})));
    let discover = session.recv();
    assert_cacheable_modern_result(&discover["result"]);
    assert_eq!(
        discover["result"]["supportedVersions"],
        json!(["2026-07-28"])
    );
    assert!(
        discover["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/tasks"]
            .is_object()
    );

    session.send(&modern_request(2, "tools/list", json!({})));
    let listed = session.recv();
    assert_cacheable_modern_result(&listed["result"]);
    let tools = listed["result"]["tools"].as_array().unwrap();
    for name in ["task_create", "task_wait", "task_wake"] {
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == name)
            .expect("listed tool");
        assert!(tool["description"].as_str().unwrap().contains("task_wait"));
    }
    assert_eq!(
        tools
            .iter()
            .find(|tool| tool["name"] == "task_wait")
            .unwrap()["execution"]["taskSupport"],
        "required"
    );

    session.send(&modern_request(3, "ping", json!({})));
    assert_eq!(session.recv()["result"]["resultType"], "complete");
    session.send(&modern_request(
        4,
        "tools/call",
        json!({ "name": "task_get", "arguments": { "id": task_id } }),
    ));
    let status = session.recv();
    assert_eq!(status["result"]["resultType"], "complete");
    assert_eq!(status["result"]["isError"], false);

    let created = create_wait(&mut session, 5, &task_id, 60);
    assert_eq!(created["result"]["resultType"], "task");
    assert_eq!(created["result"]["status"], "working");
    assert_eq!(created["result"]["statusMessage"], "Waiting for Muse.");
    assert_eq!(created["result"]["ttlMs"], 3_660_000);
    assert_task_metadata(&created["result"]);
    assert_eq!(
        created["result"]["createdAt"],
        created["result"]["lastUpdatedAt"]
    );
    assert!(created["result"].get("task").is_none());
    let mcp_task_id = created["result"]["taskId"].as_str().unwrap().to_string();

    let working = get_task(&mut session, 6, &mcp_task_id);
    assert_task_metadata(&working["result"]);
    assert_eq!(
        working["result"]["createdAt"],
        created["result"]["createdAt"]
    );
    assert_eq!(
        working["result"]["lastUpdatedAt"],
        created["result"]["lastUpdatedAt"]
    );

    thread::sleep(Duration::from_millis(1100));
    App::new(store.clone())
        .record_activity(
            &task_id,
            "muse",
            scv_call_app::ActivityKind::Message,
            "reviewing",
        )
        .unwrap();
    let progress = get_task(&mut session, 7, &mcp_task_id);
    assert_eq!(progress["result"]["status"], "working");
    assert!(
        progress["result"]["statusMessage"]
            .as_str()
            .unwrap()
            .contains("Muse said: reviewing")
    );
    assert_ne!(
        progress["result"]["lastUpdatedAt"],
        created["result"]["lastUpdatedAt"]
    );

    complete_task(&store, &task_id);
    let completed = wait_for_terminal(&mut session, 8, &mcp_task_id);
    assert_task_metadata(&completed["result"]);
    assert_eq!(completed["result"]["status"], "completed");
    assert_eq!(
        completed["result"]["statusMessage"],
        "Muse completed the task."
    );
    assert_eq!(completed["result"]["result"]["resultType"], "complete");
    assert_eq!(
        completed["result"]["result"]["structuredContent"]["state"],
        "completed"
    );
    assert_eq!(
        completed["result"]["result"]["structuredContent"]["timed_out"],
        false
    );

    session.send(&modern_request(
        100,
        "tasks/result",
        json!({ "taskId": mcp_task_id }),
    ));
    assert_eq!(session.recv()["error"]["code"], -32601);
    finish_cleanly(session);
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn task_wait_without_capability_or_with_only_legacy_task_fails_immediately() {
    let state_dir = temp_dir("capability-state");
    let workspace = temp_dir("capability-workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let task_id = new_store_task(&store, &workspace, "pending");
    let mut session = McpSession::spawn(&state_dir);
    initialize_legacy(&mut session);

    for (request_id, extra) in [(2, json!({})), (3, json!({ "task": {} }))] {
        let mut params = json!({
            "name": "task_wait",
            "arguments": { "task_id": task_id, "timeout_secs": 600 },
        });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        session.send(&rpc_request(request_id, "tools/call", params));
        // The task never completes; recv's watchdog catches an unintended wait.
        let response = session.recv();
        assert_eq!(response["error"]["code"], -32601);
        assert_eq!(response["error"]["message"], TASK_CAPABILITY_ERROR);
    }

    let mut modern = json!({
        "name": "task_wait",
        "arguments": { "task_id": task_id, "timeout_secs": 600 },
        "_meta": modern_meta_without_tasks(),
    });
    modern.as_object_mut().unwrap().remove("task");
    session.send(&rpc_request(4, "tools/call", modern));
    let response = session.recv();
    assert_eq!(response["error"]["code"], -32601);
    assert_eq!(response["error"]["message"], TASK_CAPABILITY_ERROR);
    finish_cleanly(session);
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn requested_ttl_and_list_cursor_are_ignored_after_validation() {
    let state_dir = temp_dir("request-metadata-state");
    let workspace = temp_dir("request-metadata-workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let task_id = new_store_task(&store, &workspace, "request metadata");
    let mut session = McpSession::spawn(&state_dir);

    session.send(&modern_request(
        1,
        "tools/call",
        json!({
            "name": "task_wait",
            "arguments": { "task_id": task_id, "timeout_secs": 60 },
            "task": { "ttl": 1 },
        }),
    ));
    let first = session.recv();
    assert_eq!(first["result"]["ttlMs"], 3_660_000);
    let first_id = first["result"]["taskId"].as_str().unwrap().to_string();
    let second = create_wait(&mut session, 2, &task_id, 60);
    let second_id = second["result"]["taskId"].as_str().unwrap().to_string();

    session.send(&modern_request(
        3,
        "tasks/list",
        json!({ "cursor": "opaque" }),
    ));
    let listed = session.recv();
    let mut actual: Vec<String> = listed["result"]["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["taskId"].as_str().unwrap().to_string())
        .collect();
    actual.sort();
    let mut expected = vec![first_id, second_id];
    expected.sort();
    assert_eq!(actual, expected);

    session.send(&modern_request(
        4,
        "tools/call",
        json!({
            "name": "task_wait",
            "arguments": { "task_id": task_id, "timeout_secs": 60 },
            "task": { "ttl": "1" },
        }),
    ));
    assert_eq!(session.recv()["error"]["code"], -32602);
    session.send(&modern_request(5, "tasks/list", json!({ "cursor": 1 })));
    assert_eq!(session.recv()["error"]["code"], -32602);
    finish_cleanly(session);
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn task_wait_timeout_completes_with_timed_out_result() {
    let state_dir = temp_dir("timeout-state");
    let workspace = temp_dir("timeout-workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let task_id = new_store_task(&store, &workspace, "timeout");
    let mut session = McpSession::spawn(&state_dir);

    let created = create_wait(&mut session, 1, &task_id, 1);
    let mcp_task_id = created["result"]["taskId"].as_str().unwrap().to_string();
    let long = create_wait(&mut session, 100, &task_id, 60);
    let long_id = long["result"]["taskId"].as_str().unwrap().to_string();
    let completed = wait_for_terminal(&mut session, 2, &mcp_task_id);
    assert_eq!(completed["result"]["status"], "completed");
    assert_eq!(completed["result"]["statusMessage"], "Muse wait timed out.");
    assert_eq!(
        completed["result"]["result"]["structuredContent"]["timed_out"],
        true
    );
    assert_eq!(
        completed["result"]["result"]["structuredContent"]["state"],
        "created"
    );
    assert_eq!(
        get_task(&mut session, 200, &long_id)["result"]["status"],
        "working"
    );
    session.send(&modern_request(
        201,
        "tasks/cancel",
        json!({ "taskId": long_id }),
    ));
    assert_eq!(session.recv()["result"]["resultType"], "complete");
    session.send(&modern_request(202, "tasks/list", json!({})));
    assert_eq!(session.recv()["id"], 202);
    finish_cleanly(session);
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn task_records_resume_after_restart_and_expire_after_retention() {
    let state_dir = temp_dir("restart-state");
    let workspace = temp_dir("restart-workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let task_id = new_store_task(&store, &workspace, "restart");

    let mut first = McpSession::spawn(&state_dir);
    let created = create_wait(&mut first, 1, &task_id, 60);
    let mcp_task_id = created["result"]["taskId"].as_str().unwrap().to_string();
    let record_path = state_dir
        .join("mcp_tasks")
        .join(format!("{mcp_task_id}.json"));
    assert!(
        record_path.is_file(),
        "record must exist before response use"
    );
    finish_cleanly(first);

    let mut second = McpSession::spawn(&state_dir);
    let working = get_task(&mut second, 1, &mcp_task_id);
    assert_eq!(working["result"]["status"], "working");
    finish_cleanly(second);

    complete_task(&store, &task_id);
    let mut third = McpSession::spawn(&state_dir);
    let completed = get_task(&mut third, 1, &mcp_task_id);
    assert_eq!(completed["result"]["status"], "completed");
    assert_eq!(
        completed["result"]["result"]["structuredContent"]["result"]["summary"],
        "done"
    );
    assert!(completed["result"]["ttlMs"].as_u64().unwrap() >= 3_600_000);
    finish_cleanly(third);

    let mut expired: Value = serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
    expired["expires_at_ms"] = json!(0);
    std::fs::write(&record_path, serde_json::to_vec_pretty(&expired).unwrap()).unwrap();
    let mut fourth = McpSession::spawn(&state_dir);
    let missing = get_task(&mut fourth, 1, &mcp_task_id);
    assert_eq!(missing["error"]["code"], -32602);
    assert!(!record_path.exists());
    finish_cleanly(fourth);
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn cancel_shared_scv_call_task_and_legacy_result_and_eof_are_prompt() {
    let state_dir = temp_dir("shared-state");
    let workspace = temp_dir("shared-workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let task_id = new_store_task(&store, &workspace, "shared");
    let pending_id = new_store_task(&store, &workspace, "eof");
    let mut session = McpSession::spawn(&state_dir);
    initialize_legacy(&mut session);

    let first = create_wait(&mut session, 2, &task_id, 60);
    let second = create_wait(&mut session, 3, &task_id, 60);
    let first_id = first["result"]["taskId"].as_str().unwrap().to_string();
    let second_id = second["result"]["taskId"].as_str().unwrap().to_string();
    session.send(&modern_request(
        4,
        "tasks/cancel",
        json!({ "taskId": first_id }),
    ));
    assert_eq!(session.recv()["result"]["resultType"], "complete");
    assert_eq!(
        get_task(&mut session, 5, &first_id)["result"]["status"],
        "cancelled"
    );
    assert_eq!(store.get(&task_id).unwrap().state, TaskState::Created);

    let completion_store = Arc::clone(&store);
    let completion_task_id = task_id.clone();
    let completer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        complete_task(&completion_store, &completion_task_id);
    });
    session.send(&rpc_request(
        6,
        "tasks/result",
        json!({ "taskId": second_id }),
    ));
    let working_result = session.recv();
    completer.join().unwrap();
    assert_eq!(working_result["result"]["isError"], false);
    assert_eq!(
        working_result["result"]["structuredContent"]["state"],
        "completed"
    );
    assert_eq!(
        working_result["result"]["_meta"]["io.modelcontextprotocol/related-task"]["taskId"],
        second_id.as_str()
    );

    assert_eq!(
        wait_for_terminal(&mut session, 7, &second_id)["result"]["status"],
        "completed"
    );
    assert_eq!(
        get_task(&mut session, 100, &first_id)["result"]["status"],
        "cancelled"
    );

    let eof = create_wait(&mut session, 101, &pending_id, 60);
    assert_eq!(eof["result"]["status"], "working");
    let started = Instant::now();
    finish_cleanly(session);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "EOF must abort all watchers promptly"
    );
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn task_create_and_task_wake_return_requested_and_keep_output_shape() {
    let state_dir = temp_dir("next-step-state");
    let workspace = temp_dir("next-step-workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let workspace_arg = workspace.to_string_lossy().to_string();
    let mut session = McpSession::spawn(&state_dir);
    initialize_legacy(&mut session);

    session.send(&rpc_request(
        2,
        "tools/call",
        json!({
            "name": "task_create",
            "arguments": {
                "assistant": "muse",
                "kind": "review",
                "workspace_exact": true,
                "workspace": workspace_arg,
                "instructions": "next step test",
            },
        }),
    ));
    // Poll mode never performs a delivery; recv already bounds the wait.
    let created = session.recv();
    assert_eq!(created["result"]["resultType"], "complete");
    assert_eq!(created["result"]["isError"], false);
    let created_json = &created["result"]["structuredContent"];
    assert_eq!(created_json["wake"]["outcome"], "pending");
    assert_eq!(created_json["wake"]["reason"], "requested");
    for key in [
        "next_step",
        "state",
        "task",
        "task_id",
        "wake",
        "wake_message",
    ] {
        assert!(created_json.get(key).is_some(), "missing {key}");
    }
    let task_id = created_json["task_id"].as_str().unwrap().to_string();
    let created_next = created_json["next_step"].as_str().unwrap();
    assert!(
        created_next.contains(&task_id) && created_next.contains("task watch"),
        "task_create next_step must name the concrete watch command: {created_next}"
    );
    assert!(
        created_next.contains("--state-dir"),
        "non-default state dir must appear in next_step: {created_next}"
    );

    session.send(&rpc_request(
        3,
        "tools/call",
        json!({
            "name": "task_wake",
            "arguments": { "id": task_id },
        }),
    ));
    let woken = session.recv();
    assert_eq!(woken["result"]["isError"], false);
    assert_eq!(
        woken["result"]["structuredContent"]["wake"]["reason"],
        "requested"
    );
    let woken_next = woken["result"]["structuredContent"]["next_step"]
        .as_str()
        .unwrap();
    assert!(
        woken_next.contains(&task_id) && woken_next.contains("task watch"),
        "task_wake next_step must name the concrete watch command: {woken_next}"
    );

    finish_cleanly(session);
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn cli_task_create_and_wake_wait_for_the_real_wake_outcome() {
    let state_dir = temp_dir("cli-wake-state");
    let workspace = temp_dir("cli-wake-workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let state_arg = state_dir.to_string_lossy().to_string();
    let workspace_arg = workspace.to_string_lossy().to_string();

    let created = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .args([
            "--state-dir",
            &state_arg,
            "--json",
            "task",
            "create",
            "--assistant",
            "dots",
            "--kind",
            "review",
            "--workspace-exact",
            "--workspace",
            &workspace_arg,
            "--instructions",
            "CLI wake must finish",
        ])
        .output()
        .unwrap();
    assert_eq!(created.status.code(), Some(2));
    let created: Value = serde_json::from_slice(&created.stdout).unwrap();
    assert_eq!(created["wake"]["outcome"], "no_subscription");
    assert_eq!(created["state"], "wake_failed");
    let task_id = created["task_id"].as_str().unwrap();

    let woken = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .args(["--state-dir", &state_arg, "--json", "task", "wake", task_id])
        .output()
        .unwrap();
    assert_eq!(woken.status.code(), Some(2));
    let woken: Value = serde_json::from_slice(&woken.stdout).unwrap();
    assert_eq!(woken["wake"]["outcome"], "no_subscription");
    assert_eq!(woken["state"], "wake_failed");
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn legacy_task_capability_and_metadata_are_supported() {
    let state_dir = temp_dir("legacy-state");
    let workspace = temp_dir("legacy-workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let task_id = new_store_task(&store, &workspace, "legacy");
    let mut session = McpSession::spawn(&state_dir);
    session.send(&rpc_request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": { "tasks": { "requests": { "tools": { "call": {} } } } },
            "clientInfo": { "name": "legacy-task-test", "version": "0" },
        }),
    ));
    assert!(session.recv()["result"].is_object());
    session.send(&rpc_request(
        2,
        "tools/call",
        json!({
            "name": "task_wait",
            "arguments": { "task_id": task_id, "timeout_secs": 60 },
            "task": {},
        }),
    ));
    let created = session.recv();
    assert_eq!(created["result"]["resultType"], "task");
    assert_eq!(
        created["result"]["task"]["taskId"],
        created["result"]["taskId"]
    );
    assert!(created["result"]["task"]["ttl"].is_number());
    assert_eq!(created["result"]["task"]["pollInterval"], 2000);
    let mcp_task_id = created["result"]["taskId"].as_str().unwrap().to_string();

    App::new(store.clone())
        .record_activity(
            &task_id,
            "muse",
            scv_call_app::ActivityKind::Message,
            "legacy progress",
        )
        .unwrap();
    let notification = session.recv();
    assert_eq!(notification["method"], "notifications/tasks/status");
    assert_eq!(notification["params"]["taskId"], mcp_task_id);
    assert!(
        notification["params"]["statusMessage"]
            .as_str()
            .unwrap()
            .contains("Muse said: legacy progress")
    );
    assert!(notification["params"]["ttl"].is_number());
    assert_eq!(notification["params"]["pollInterval"], 2000);

    session.send(&rpc_request(
        3,
        "tasks/get",
        json!({ "taskId": mcp_task_id }),
    ));
    let working = session.recv();
    assert!(working["result"]["ttl"].is_number());
    assert_eq!(working["result"]["pollInterval"], 2000);
    session.send(&rpc_request(4, "tasks/list", json!({})));
    let listed = session.recv();
    let listed = listed["result"]["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["taskId"] == mcp_task_id)
        .unwrap()
        .clone();
    assert!(listed["ttl"].is_number());
    assert_eq!(listed["pollInterval"], 2000);
    finish_cleanly(session);
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn legacy_fail_and_cancel_emit_status_notifications() {
    let state_dir = temp_dir("legacy-terminal-notification-state");
    let workspace = temp_dir("legacy-terminal-notification-workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let cancel_task_id = new_store_task(&store, &workspace, "legacy cancel");
    let fail_task_id = new_store_task(&store, &workspace, "legacy fail");
    let mut session = McpSession::spawn(&state_dir);
    session.send(&rpc_request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": { "tasks": { "requests": { "tools": { "call": {} } } } },
            "clientInfo": { "name": "legacy-task-test", "version": "0" },
        }),
    ));
    assert!(session.recv()["result"].is_object());

    session.send(&rpc_request(
        2,
        "tools/call",
        json!({
            "name": "task_wait",
            "arguments": { "task_id": cancel_task_id, "timeout_secs": 60 },
            "task": {},
        }),
    ));
    let created = session.recv();
    let cancel_id = created["result"]["taskId"].as_str().unwrap().to_string();
    session.send(&rpc_request(
        3,
        "tasks/cancel",
        json!({ "taskId": cancel_id }),
    ));
    let notification = session.recv();
    assert_eq!(notification["method"], "notifications/tasks/status");
    assert_eq!(notification["params"]["taskId"], cancel_id);
    assert_eq!(notification["params"]["status"], "cancelled");
    assert_eq!(session.recv()["id"], 3);

    session.send(&rpc_request(
        4,
        "tools/call",
        json!({
            "name": "task_wait",
            "arguments": { "task_id": fail_task_id, "timeout_secs": 60 },
            "task": {},
        }),
    ));
    let created = session.recv();
    let fail_id = created["result"]["taskId"].as_str().unwrap().to_string();
    std::fs::remove_file(state_dir.join("tasks").join(format!("{fail_task_id}.json"))).unwrap();
    let notification = session.recv();
    assert_eq!(notification["method"], "notifications/tasks/status");
    assert_eq!(notification["params"]["taskId"], fail_id);
    assert_eq!(notification["params"]["status"], "failed");
    assert_eq!(notification["params"]["statusMessage"], "Muse wait failed.");
    session.send(&rpc_request(5, "tasks/get", json!({ "taskId": fail_id })));
    let failed = session.recv();
    assert_eq!(failed["result"]["status"], "failed");
    assert_eq!(failed["result"]["error"]["code"], -32602);
    finish_cleanly(session);
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn wake_failed_is_not_terminal_and_terminal_messages_distinguish_outcomes() {
    let state_dir = temp_dir("outcome-state");
    let workspace = temp_dir("outcome-workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let wake_failed_id = new_store_task(&store, &workspace, "wake failed");
    store
        .transition(&wake_failed_id, TaskState::WakeRequested, None)
        .unwrap();
    store
        .transition(
            &wake_failed_id,
            TaskState::WakeFailed,
            Some("no route".to_string()),
        )
        .unwrap();
    let failed_id = new_store_task(&store, &workspace, "failed");
    store
        .transition(&failed_id, TaskState::Accepted, None)
        .unwrap();
    store
        .transition(&failed_id, TaskState::Failed, Some("boom".to_string()))
        .unwrap();
    let cancelled_id = new_store_task(&store, &workspace, "cancelled");
    App::new(store.clone()).cancel(&cancelled_id).unwrap();
    let mut session = McpSession::spawn(&state_dir);

    let wake_wait = create_wait(&mut session, 1, &wake_failed_id, 2);
    let wake_wait_id = wake_wait["result"]["taskId"].as_str().unwrap().to_string();
    let wake_status = get_task(&mut session, 2, &wake_wait_id);
    assert_eq!(wake_status["result"]["status"], "working");
    assert_eq!(
        wake_status["result"]["statusMessage"],
        "Wake failed: no route; run task_wake to retry"
    );

    let failed_wait = create_wait(&mut session, 3, &failed_id, 2);
    let failed_wait_id = failed_wait["result"]["taskId"]
        .as_str()
        .unwrap()
        .to_string();
    let failed = wait_for_terminal(&mut session, 4, &failed_wait_id);
    assert_eq!(
        failed["result"]["statusMessage"],
        "Muse's task failed: boom"
    );

    let cancelled_wait = create_wait(&mut session, 100, &cancelled_id, 2);
    let cancelled_wait_id = cancelled_wait["result"]["taskId"]
        .as_str()
        .unwrap()
        .to_string();
    let cancelled = wait_for_terminal(&mut session, 101, &cancelled_wait_id);
    assert_eq!(cancelled["result"]["statusMessage"], "Task cancelled.");

    complete_task(&store, &wake_failed_id);
    let completed = wait_for_terminal(&mut session, 200, &wake_wait_id);
    assert_eq!(completed["result"]["status"], "completed");
    finish_cleanly(session);
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn corrupt_record_is_skipped_and_working_records_resume_on_startup() {
    let state_dir = temp_dir("startup-state");
    let workspace = temp_dir("startup-workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let task_id = new_store_task(&store, &workspace, "startup");
    let mut first = McpSession::spawn(&state_dir);
    let created = create_wait(&mut first, 1, &task_id, 60);
    let mcp_task_id = created["result"]["taskId"].as_str().unwrap().to_string();
    finish_cleanly(first);

    complete_task(&store, &task_id);
    let records_dir = state_dir.join("mcp_tasks");
    std::fs::write(records_dir.join("tw_corrupt\u{1}.json"), [b'{', 1]).unwrap();
    let record_path = records_dir.join(format!("{mcp_task_id}.json"));
    let mut second = McpSession::spawn(&state_dir);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let record: Value = serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
        if record["status"] == "completed" {
            break;
        }
        assert!(Instant::now() < deadline, "startup scheduler did not run");
        thread::sleep(Duration::from_millis(100));
    }
    let completed = get_task(&mut second, 1, &mcp_task_id);
    assert_eq!(completed["result"]["status"], "completed");
    let (status, stderr) = second.finish();
    assert!(status.success());
    let stderr = String::from_utf8_lossy(&stderr);
    assert!(
        stderr.contains("skipping MCP task record"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("\\u{1}"),
        "warning was not escaped: {stderr}"
    );
    assert!(!stderr.contains('\u{1}'));
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn live_other_process_records_are_hidden_until_adoption() {
    let state_dir = temp_dir("owner-state");
    let workspace = temp_dir("owner-workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let task_id = new_store_task(&store, &workspace, "owner");
    let mut first = McpSession::spawn(&state_dir);
    let created = create_wait(&mut first, 1, &task_id, 60);
    let mcp_task_id = created["result"]["taskId"].as_str().unwrap().to_string();

    let mut second = McpSession::spawn(&state_dir);
    initialize_legacy(&mut second);
    second.send(&rpc_request(
        2,
        "tasks/get",
        json!({ "taskId": mcp_task_id }),
    ));
    assert_eq!(second.recv()["error"]["code"], -32602);
    second.send(&rpc_request(3, "tasks/list", json!({})));
    let listed = second.recv();
    assert!(
        listed["result"]["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["taskId"] != mcp_task_id)
    );
    second.send(&rpc_request(
        4,
        "tasks/result",
        json!({ "taskId": mcp_task_id }),
    ));
    assert_eq!(second.recv()["error"]["code"], -32602);
    second.send(&rpc_request(
        5,
        "tasks/cancel",
        json!({ "taskId": mcp_task_id }),
    ));
    assert_eq!(second.recv()["error"]["code"], -32602);
    finish_cleanly(second);

    assert_eq!(
        get_task(&mut first, 2, &mcp_task_id)["result"]["status"],
        "working"
    );
    finish_cleanly(first);

    let mut third = McpSession::spawn(&state_dir);
    initialize_legacy(&mut third);
    third.send(&rpc_request(
        2,
        "tasks/get",
        json!({ "taskId": mcp_task_id }),
    ));
    let adopted = third.recv();
    assert_eq!(adopted["result"]["taskId"], mcp_task_id);
    finish_cleanly(third);
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}
