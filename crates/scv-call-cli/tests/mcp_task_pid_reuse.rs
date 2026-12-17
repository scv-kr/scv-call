//! Regression test for issue #65 finding 1: a persisted MCP task record
//! whose owner PID has been reused by an unrelated live process must be
//! adopted on startup, not hidden forever. The record below names this
//! test process (alive) as owner but with a start time long before this
//! process started, which is exactly the pid-reuse shape.

#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use scv_call_core::{FileStore, NewTask, TaskKind, WakeMode};
use serde_json::{Value, json};

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "scv-call-pid-reuse-{label}-{}-{nanos}",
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

#[test]
fn record_with_reused_owner_pid_is_adopted_on_startup() {
    let state_dir = temp_dir("state");
    let workspace = temp_dir("workspace");
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let task_id = store
        .create(NewTask {
            assistant: "muse".into(),
            kind: TaskKind::Review,
            workspace: workspace.clone(),
            instructions: "pid reuse".into(),
        })
        .unwrap()
        .id;

    let mut first = McpSession::spawn(&state_dir);
    first.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "task_wait",
            "arguments": { "task_id": task_id, "timeout_secs": 60 },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": { "name": "pid-reuse-test", "version": "0" },
                "io.modelcontextprotocol/clientCapabilities": {
                    "extensions": { "io.modelcontextprotocol/tasks": {} }
                }
            }
        }
    }));
    let created = first.recv();
    let mcp_task_id = created["result"]["taskId"]
        .as_str()
        .expect("task_wait taskId")
        .to_string();
    first.finish();

    // Simulate pid reuse: the recorded owner pid now belongs to this live
    // test process, but the recorded owner start predates it by decades.
    let record_path = state_dir
        .join("mcp_tasks")
        .join(format!("{mcp_task_id}.json"));
    let mut record: Value = serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
    record["owner_pid"] = json!(std::process::id());
    record["owner_started_at_ms"] = json!(1);
    if let Some(object) = record.as_object_mut() {
        object.remove("owner_start_ticks");
    }
    std::fs::write(&record_path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();

    let mut second = McpSession::spawn(&state_dir);
    second.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "pid-reuse-test", "version": "0" }
        }
    }));
    assert!(second.recv()["result"].is_object());
    second.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tasks/get",
        "params": { "taskId": mcp_task_id }
    }));
    let adopted = second.recv();
    assert_eq!(
        adopted["result"]["taskId"], mcp_task_id,
        "record with a reused owner pid must be adopted, got: {adopted}"
    );
    second.finish();

    let record: Value = serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
    assert_ne!(
        record["owner_pid"],
        json!(std::process::id()),
        "adoption must rewrite the owner"
    );
    let _ = std::fs::remove_dir_all(state_dir);
    let _ = std::fs::remove_dir_all(workspace);
}
