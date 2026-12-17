//! Regression test for issue #65 finding 2: when persisting one refreshed
//! MCP task record fails, the remaining records for the same scv-call task
//! must still be refreshed instead of being skipped by an early `?`.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use scv_call_core::{FileStore, NewTask, TaskKind, TaskResult, TaskState, WakeMode, now_rfc3339};
use serde_json::{Value, json};

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "scv-call-refresh-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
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
        let mut child = Command::new(env!("CARGO_BIN_EXE_scv-call"))
            .args(["--state-dir", &state_dir.to_string_lossy(), "mcp"])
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
                if tx.send(serde_json::from_str(&line).unwrap()).is_err() {
                    break;
                }
            }
        });
        let stderr_thread = thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = BufReader::new(stderr).read_to_end(&mut bytes);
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

    fn finish(mut self) {
        drop(self.stdin.take());
        assert!(self.child.wait().unwrap().success());
        if let Some(handle) = self.stdout_thread.take() {
            handle.join().unwrap();
        }
        if let Some(handle) = self.stderr_thread.take() {
            handle.join().unwrap();
        }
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

fn create_wait(session: &mut McpSession, request_id: u64, task_id: &str) -> String {
    session.send(&json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "tools/call",
        "params": {
            "name": "task_wait",
            "arguments": { "task_id": task_id, "timeout_secs": 60 },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": { "name": "refresh-test", "version": "0" },
                "io.modelcontextprotocol/clientCapabilities": {
                    "extensions": { "io.modelcontextprotocol/tasks": {} }
                }
            }
        }
    }));
    session.recv()["result"]["taskId"]
        .as_str()
        .expect("task_wait taskId")
        .to_string()
}

#[test]
fn persist_failure_for_one_record_still_refreshes_the_rest() {
    let state_dir = temp_dir("state");
    let workspace = temp_dir("workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let task_id = store
        .create(NewTask {
            assistant: "muse".into(),
            kind: TaskKind::Review,
            workspace: workspace.clone(),
            instructions: "refresh persist".into(),
        })
        .unwrap()
        .id;

    let mut session = McpSession::spawn(&state_dir);
    let mut ids = [
        create_wait(&mut session, 1, &task_id),
        create_wait(&mut session, 2, &task_id),
    ];
    // Refresh processes records in sorted id order; make persisting the
    // first one fail by replacing its record file with a directory, so the
    // atomic rename onto it cannot succeed.
    ids.sort();
    let (blocked, other) = (ids[0].clone(), ids[1].clone());
    let blocked_path = state_dir.join("mcp_tasks").join(format!("{blocked}.json"));
    std::fs::remove_file(&blocked_path).unwrap();
    std::fs::create_dir(&blocked_path).unwrap();

    store
        .transition(&task_id, TaskState::Accepted, None)
        .unwrap();
    store
        .submit_result(
            "muse",
            &task_id,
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

    // The other record must reach completed even though every refresh pass
    // first hits the blocked record's persist failure. A refresh that
    // reports the failure may answer one poll with an error; keep polling.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut request_id = 10;
    loop {
        request_id += 1;
        session.send(&json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "tasks/get",
            "params": {
                "taskId": other,
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientInfo": { "name": "refresh-test", "version": "0" },
                    "io.modelcontextprotocol/clientCapabilities": {
                        "extensions": { "io.modelcontextprotocol/tasks": {} }
                    }
                }
            }
        }));
        let reply = session.recv();
        if reply["result"]["status"] == "completed" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "sibling record was never refreshed past the persist failure: {reply}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    session.finish();
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}
