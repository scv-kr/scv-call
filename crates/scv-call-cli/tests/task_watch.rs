mod common;

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::{TempDir, git_init_with_commit};
use scv_call_app::{ActivityKind, App, MAX_ACTIVITY_FILE_BYTES, MAX_RESULT_ACTIVITY_CHARS};
use scv_call_core::{
    CheckOutcome, CheckReport, FileStore, NewTask, Task, TaskKind, TaskResult, TaskState, WakeMode,
};
use serde_json::Value;

async fn new_task(label: &str, wake: WakeMode) -> (TempDir, App, Task) {
    let tmp = TempDir::new(label);
    let state_dir = tmp.path().join("state");
    let workspace = tmp.path().join("ws");
    git_init_with_commit(&workspace);
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("dots", wake).unwrap();
    let app = App::new(store);
    let (task, _) = app
        .create_task(NewTask {
            assistant: "dots".into(),
            kind: TaskKind::Review,
            workspace,
            instructions: "inspect".into(),
        })
        .await
        .unwrap();
    (tmp, app, task)
}

struct RunningWatch {
    child: Child,
    rx: mpsc::Receiver<String>,
    reader: std::thread::JoinHandle<Vec<String>>,
}

/// Debug-only override: the 2 s terminal settle is waited out in full when a resumed watch
/// never sees a result entry; tests that do not append a late result use 100 ms.
const FAST_SETTLE: (&str, &str) = ("SCV_CALL_TEST_WATCH_TERMINAL_SETTLE_MS", "100");

fn spawn_watch(state_dir: &Path, args: &[&str]) -> RunningWatch {
    spawn_watch_with(state_dir, args, &[])
}

fn spawn_watch_with(state_dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> RunningWatch {
    let mut child = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(state_dir)
        .args(args)
        .envs(envs.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn scv-call task watch");
    let stdout = child.stdout.take().expect("watch stdout");
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut lines = Vec::new();
        for line in BufReader::new(stdout).lines() {
            let line = line.expect("read watch stdout");
            let _ = tx.send(line.clone());
            lines.push(line);
        }
        lines
    });
    RunningWatch { child, rx, reader }
}

impl RunningWatch {
    fn finish(self) -> (Vec<String>, std::process::ExitStatus, String) {
        let lines = self.reader.join().expect("join watch reader");
        let output = self.child.wait_with_output().expect("wait watch");
        (
            lines,
            output.status,
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }
}

fn send_mcp(stdin: &mut impl Write, value: Value) {
    writeln!(stdin, "{value}").unwrap();
    stdin.flush().unwrap();
}

fn recv_mcp(stdout: &mut impl BufRead) -> Value {
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn mcp_task_watch(state_dir: &Path, task_id: &str, after: Option<u64>) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(state_dir)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn scv-call mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    send_mcp(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2026-07-28",
                "capabilities": {},
                "clientInfo": { "name": "task-watch-test", "version": "0" },
            }
        }),
    );
    let init = recv_mcp(&mut stdout);
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call");
    send_mcp(
        &mut stdin,
        serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );
    let mut arguments = serde_json::json!({ "id": task_id });
    if let Some(after) = after {
        arguments["after"] = serde_json::json!({"activity": after});
    }
    send_mcp(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "task_get", "arguments": arguments }
        }),
    );
    let reply = recv_mcp(&mut stdout);
    drop(stdin);
    let status = child.wait().expect("wait scv-call mcp");
    assert!(status.success());
    assert_eq!(reply["result"]["isError"], false, "reply: {reply}");
    reply["result"]["structuredContent"].clone()
}

fn aid_out(state_dir: &Path, args: &[&str]) -> std::process::Output {
    aid_out_with(state_dir, args, &[])
}

fn aid_out_with(state_dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(state_dir)
        .args(args)
        .envs(envs.iter().copied())
        .output()
        .expect("run scv-call")
}

fn append_raw(path: &Path, text: &str) {
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(text.as_bytes()).unwrap();
    file.flush().unwrap();
}

fn activity_path(state_dir: &Path, task_id: &str) -> std::path::PathBuf {
    state_dir.join("activity").join(format!("{task_id}.jsonl"))
}

fn backdate_task_state(state_dir: &Path, task_id: &str, secs: u64) {
    let task_path = state_dir.join("tasks").join(format!("{task_id}.json"));
    let mut stored: Value = serde_json::from_slice(&std::fs::read(&task_path).unwrap()).unwrap();
    let old = scv_call_core::rfc3339_at(std::time::SystemTime::now() - Duration::from_secs(secs));
    stored["history"][0]["at"] = serde_json::json!(old);
    stored["created_at"] = serde_json::json!(old);
    stored["updated_at"] = serde_json::json!(old);
    std::fs::write(&task_path, serde_json::to_vec_pretty(&stored).unwrap()).unwrap();
}

#[tokio::test]
async fn task_status_and_list_report_unclaimed_secs_and_stall_notice() {
    let (tmp, _app, task) = new_task("watch-unclaimed-status", WakeMode::Poll).await;
    let state_dir = tmp.path().join("state");
    backdate_task_state(&state_dir, &task.id, 71 * 60);

    let status = aid_out(&state_dir, &["--json", "task", "status", &task.id]);
    assert!(status.status.success(), "status: {status:?}");
    let value: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert!(
        value["unclaimed_secs"].as_u64().unwrap() >= 71 * 60,
        "value: {value}"
    );
    let notice = value["stall_notice"].as_str().expect("stall_notice");
    assert!(
        notice.contains("ChatGPT has not claimed the task 70 min after the wake"),
        "notice: {notice}"
    );
    assert!(
        notice.contains("checks on its own schedule"),
        "notice: {notice}"
    );

    let list = aid_out(&state_dir, &["--json", "task", "list"]);
    assert!(list.status.success(), "list: {list:?}");
    let list_value: Value = serde_json::from_slice(&list.stdout).unwrap();
    let listed = list_value["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == task.id)
        .expect("task in list");
    assert_eq!(listed["unclaimed_secs"], value["unclaimed_secs"]);
    assert_eq!(listed["stall_notice"], value["stall_notice"]);

    // Poll waits 90 min before calling a wake stale; 71 min is not yet.
    assert_eq!(value["wake_age_secs"], value["unclaimed_secs"]);
    assert_eq!(value["stale_wake"], false);
    assert_eq!(value["stale_wake_after_secs"], 90 * 60);
    assert_eq!(listed["stale_wake"], value["stale_wake"]);

    backdate_task_state(&state_dir, &task.id, 2 * 3_600 + 14 * 60 + 30);
    let summary = aid_out(&state_dir, &["--json", "task", "list", "--summary"]);
    assert!(summary.status.success(), "summary: {summary:?}");
    let summary_value: Value = serde_json::from_slice(&summary.stdout).unwrap();
    let row = summary_value["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == task.id)
        .expect("task in summary");
    assert_eq!(row["stale_wake"], true, "row: {row}");
    assert!(row["wake_age_secs"].as_u64().unwrap() >= 2 * 3_600 + 14 * 60);

    let human = aid_out(&state_dir, &["task", "status", &task.id]);
    assert!(human.status.success(), "human: {human:?}");
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(
        text.contains("wake requested 2h14m ago, not claimed — ChatGPT polls on its own schedule"),
        "text: {text}"
    );
    let human_list = aid_out(&state_dir, &["task", "list"]);
    let list_text = String::from_utf8(human_list.stdout).unwrap();
    assert!(
        list_text.contains("\twake requested 2h14m ago, not claimed"),
        "list: {list_text}"
    );
}

#[tokio::test]
async fn task_watch_prints_both_stall_notices_without_ending() {
    for machine in [false, true] {
        let (tmp, app, task) = new_task("watch-unclaimed-notice", WakeMode::Poll).await;
        let state_dir = tmp.path().join("state");
        backdate_task_state(&state_dir, &task.id, 211 * 60);
        let mut watch = if machine {
            spawn_watch(&state_dir, &["--json", "task", "watch", &task.id])
        } else {
            spawn_watch(&state_dir, &["task", "watch", &task.id])
        };
        let mut notices = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(8);
        while notices.len() < 2 && Instant::now() < deadline {
            match watch.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(line) if machine => {
                    if let Ok(value) = serde_json::from_str::<Value>(&line)
                        && value["event"] == "stall"
                    {
                        notices.push(value);
                    }
                }
                Ok(line) if line.contains("has not claimed the task") => {
                    notices.push(serde_json::json!(line));
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert_eq!(notices.len(), 2, "two notices: {notices:?}");
        if machine {
            assert_eq!(notices[0]["task_id"], task.id.as_str());
            assert_eq!(notices[0]["assistant"], "ChatGPT");
            assert_eq!(notices[0]["state"], "wake_requested");
            assert_eq!(notices[1]["event"], "stall");
            assert!(
                notices[0]["stall_notice"]
                    .as_str()
                    .unwrap()
                    .contains("task 70 min after the wake")
            );
            assert!(
                notices[1]["stall_notice"]
                    .as_str()
                    .unwrap()
                    .contains("task 210 min after the wake")
            );
        } else {
            assert!(
                notices[0]
                    .as_str()
                    .unwrap()
                    .starts_with("ChatGPT has not claimed the task 70 min after the wake; the assistant checks on its own schedule"),
                "first: {:?}",
                notices[0]
            );
            assert!(
                notices[1]
                    .as_str()
                    .unwrap()
                    .starts_with("ChatGPT has not claimed the task 210 min after the wake"),
                "second: {:?}",
                notices[1]
            );
        }
        std::thread::sleep(Duration::from_millis(600));
        assert!(
            watch.child.try_wait().unwrap().is_none(),
            "stall notices must not end the watch"
        );
        app.cancel(&task.id).unwrap();
        let (_lines, status, stderr) = watch.finish();
        assert_eq!(status.code(), Some(3), "stderr: {stderr}");
    }
}

#[tokio::test]
async fn task_watch_streams_lines_promptly_and_finishes_once() {
    let (tmp, app, task) = new_task("task-watch-stream", WakeMode::Poll).await;
    let state_dir = tmp.path().join("state");
    app.claim("dots").unwrap().unwrap();
    app.record_activity(&task.id, "dots", ActivityKind::Tool, "get_assignment")
        .unwrap();
    app.record_activity(&task.id, "dots", ActivityKind::Tool, "read_file mul.py")
        .unwrap();

    let watch = spawn_watch(&state_dir, &["task", "watch", &task.id]);

    // An existing line must cross the pipe within 1s (line-buffered stdout).
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut first_line = None;
    while Instant::now() < deadline {
        match watch.rx.recv_timeout(Duration::from_millis(50)) {
            Ok(line) if line.contains("ChatGPT  read_file mul.py") => {
                first_line = Some(line);
                break;
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(first_line.is_some(), "first activity line within 1s");

    // A newly appended line must also arrive within 1s.
    app.post_message("dots", &task.id, "Looks clean so far")
        .unwrap();
    let started = Instant::now();
    let mut got_message = false;
    while started.elapsed() < Duration::from_secs(1) {
        if let Ok(line) = watch.rx.recv_timeout(Duration::from_millis(25))
            && line.contains("ChatGPT said: Looks clean so far")
        {
            got_message = true;
            break;
        }
    }
    assert!(got_message, "new activity line within 1s");

    // Invisible formatting characters are escaped instead of reaching the terminal.
    app.post_message("dots", &task.id, "ok\u{2028}split\u{202e}bidi")
        .unwrap();
    let long_summary = "x".repeat(800);
    app.submit("dots", &task.id, long_summary, vec![]).unwrap();

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match watch.rx.recv_timeout(Duration::from_millis(100)) {
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    break;
                }
            }
        }
    }
    let (lines, status, stderr) = watch.finish();
    assert!(status.success(), "status: {status}, stderr: {stderr}");
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
    let joined = lines.join("\n");
    assert!(
        joined.contains("ChatGPT  read_file mul.py"),
        "lines: {lines:?}"
    );
    assert!(
        joined.contains("ChatGPT said: Looks clean so far"),
        "lines: {lines:?}"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("ChatGPT  completed"))
            .count(),
        1,
        "completed line exactly once: {lines:?}"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("claimed the task"))
            .count(),
        1,
        "claim line exactly once: {lines:?}"
    );
    let submitted: Vec<&String> = lines
        .iter()
        .filter(|line| line.contains("ChatGPT  submitted: "))
        .collect();
    assert_eq!(submitted.len(), 1, "submitted once: {lines:?}");
    let summary = submitted[0]
        .split("  submitted: ")
        .nth(1)
        .expect("submitted text");
    assert_eq!(summary.chars().count(), MAX_RESULT_ACTIVITY_CHARS);
    assert!(!joined.contains(&"x".repeat(MAX_RESULT_ACTIVITY_CHARS + 1)));
    assert!(
        joined.contains("ChatGPT said: ok\\u{2028}split\\u{202e}bidi"),
        "invisible format chars must be escaped: {lines:?}"
    );
    assert!(!joined.contains('\u{2028}') && !joined.contains('\u{202e}'));

    let stored = app.store().get(&task.id).unwrap();
    assert_eq!(
        stored.result.unwrap().summary.chars().count(),
        800,
        "task result keeps the full summary"
    );
}

#[tokio::test]
async fn task_watch_json_emits_state_event_and_resumes_from_cursor() {
    let (tmp, app, task) = new_task("task-watch-json", WakeMode::Poll).await;
    let state_dir = tmp.path().join("state");
    app.claim("dots").unwrap().unwrap();
    app.record_activity(&task.id, "dots", ActivityKind::Tool, "read_file mul.py")
        .unwrap();
    app.submit("dots", &task.id, "done".into(), vec![]).unwrap();

    let first = aid_out(&state_dir, &["--json", "task", "watch", &task.id]);
    assert!(first.status.success());
    let values: Vec<Value> = String::from_utf8(first.stdout)
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let entries: Vec<&Value> = values.iter().filter(|v| v.get("kind").is_some()).collect();
    assert!(entries.len() >= 4, "raw entries: {values:?}");
    let last = values.last().unwrap();
    assert_eq!(last["event"], "state", "last line: {last}");
    assert_eq!(last["state"], "completed");
    let cursor = last["next_cursor"].as_u64().expect("next_cursor");
    assert!(cursor > 0);

    let cursor_arg = cursor.to_string();
    let resumed = aid_out_with(
        &state_dir,
        &["--json", "task", "watch", &task.id, "--after", &cursor_arg],
        &[FAST_SETTLE],
    );
    assert!(resumed.status.success());
    let values: Vec<Value> = String::from_utf8(resumed.stdout)
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(values.len(), 1, "only the state event: {values:?}");
    assert_eq!(values[0]["event"], "state");
    assert_eq!(values[0]["next_cursor"].as_u64(), Some(cursor));
}

#[tokio::test]
async fn task_watch_shows_wake_failed_and_exits_not_completed() {
    let (tmp, _app, task) = new_task("task-watch-wake-failed", WakeMode::PresenceHook).await;
    let state_dir = tmp.path().join("state");
    let started = Instant::now();
    // Nothing is appended during the grace here, so 200 ms (3 s in production) exercises
    // the same synthesized wake-failed line and exit path.
    let output = aid_out_with(
        &state_dir,
        &["task", "watch", &task.id],
        &[("SCV_CALL_TEST_WATCH_WAKE_FAILED_GRACE_MS", "200")],
    );
    assert_eq!(output.status.code(), Some(3));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("ChatGPT  wake failed: no active presence link"),
        "stdout: {stdout}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "wake_failed watch must exit after a short grace period"
    );
}

#[tokio::test]
async fn task_watch_tolerates_partial_line_and_prints_it_when_completed() {
    let (tmp, app, task) = new_task("task-watch-partial", WakeMode::Poll).await;
    let state_dir = tmp.path().join("state");
    app.claim("dots").unwrap().unwrap();
    let path = activity_path(&state_dir, &task.id);
    let entry = serde_json::json!({
        "at": "2026-02-03T04:05:06.000000000Z",
        "assistant": "dots",
        "kind": "tool",
        "text": "write_file partial.py"
    })
    .to_string();
    let (first, second) = entry.split_at(entry.len() / 2);
    append_raw(&path, first);

    let mut watch = spawn_watch(&state_dir, &["task", "watch", &task.id]);
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        watch.child.try_wait().unwrap().is_none(),
        "a partial trailing line must not kill watch"
    );
    append_raw(&path, &format!("{second}\n"));

    let deadline = Instant::now() + Duration::from_secs(1);
    let mut got_line = false;
    while Instant::now() < deadline {
        if let Ok(line) = watch.rx.recv_timeout(Duration::from_millis(25))
            && line.contains("ChatGPT  write_file partial.py")
        {
            got_line = true;
            break;
        }
    }
    assert!(
        got_line,
        "completed line must be printed once newline arrives"
    );

    app.submit("dots", &task.id, "done".into(), vec![]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match watch.rx.recv_timeout(Duration::from_millis(100)) {
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    break;
                }
            }
        }
    }
    let (lines, status, stderr) = watch.finish();
    assert!(status.success(), "status: {status}, stderr: {stderr}");
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
    assert!(
        lines
            .iter()
            .any(|line| line.contains("ChatGPT  write_file partial.py")),
        "lines: {lines:?}"
    );
}

#[tokio::test]
async fn task_watch_prints_date_separator_when_local_date_changes() {
    let (tmp, app, task) = new_task("task-watch-dates", WakeMode::Poll).await;
    let state_dir = tmp.path().join("state");
    app.claim("dots").unwrap().unwrap();
    app.record_activity(&task.id, "dots", ActivityKind::Tool, "first day")
        .unwrap();
    let path = activity_path(&state_dir, &task.id);
    for (at, text) in [
        ("2026-01-01T00:00:00.000000000Z", "second day"),
        ("2026-01-03T00:00:00.000000000Z", "third day"),
    ] {
        let line = serde_json::json!({
            "at": at,
            "assistant": "dots",
            "kind": "tool",
            "text": text
        })
        .to_string();
        append_raw(&path, &format!("{line}\n"));
    }
    app.submit("dots", &task.id, "done".into(), vec![]).unwrap();
    let output = aid_out(&state_dir, &["task", "watch", &task.id]);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    let second = lines
        .iter()
        .position(|line| line.contains("ChatGPT  second day"))
        .unwrap();
    let third = lines
        .iter()
        .position(|line| line.contains("ChatGPT  third day"))
        .unwrap();
    fn is_separator(line: &str) -> bool {
        line.starts_with("--- ") && line.ends_with(" ---")
    }
    assert!(
        lines[..second].iter().any(|line| is_separator(line)),
        "separator before first dated line: {lines:?}"
    );
    assert!(
        lines[second..third].iter().any(|line| is_separator(line)),
        "separator between lines on different local dates: {lines:?}"
    );
    let dates: BTreeSet<&str> = lines
        .iter()
        .filter(|line| is_separator(line))
        .map(|line| {
            let text: &str = line;
            &text[4..text.len() - 4]
        })
        .collect();
    assert!(dates.len() >= 2, "distinct date separators: {dates:?}");
}

#[tokio::test]
async fn task_watch_reports_failed_state_and_exit_code() {
    let (tmp, app, task) = new_task("task-watch-failed", WakeMode::Poll).await;
    let state_dir = tmp.path().join("state");
    app.claim("dots").unwrap().unwrap();
    app.store()
        .transition(
            &task.id,
            scv_call_core::TaskState::Failed,
            Some("checks failed".into()),
        )
        .unwrap();
    app.record_activity(
        &task.id,
        "dots",
        ActivityKind::State,
        "failed: checks failed",
    )
    .unwrap();
    let output = aid_out(&state_dir, &["task", "watch", &task.id]);
    assert_eq!(output.status.code(), Some(3));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("ChatGPT  failed: checks failed"),
        "stdout: {stdout}"
    );
    assert_eq!(
        stdout
            .lines()
            .filter(|line| *line == "ChatGPT  failed")
            .count(),
        1,
        "single final state line: {stdout}"
    );
}

#[tokio::test]
async fn task_watch_cursor_reads_by_byte_offset_and_enforces_limits() {
    let (tmp, app, task) = new_task("task-watch-cursor", WakeMode::Poll).await;
    let state_dir = tmp.path().join("state");
    let path = activity_path(&state_dir, &task.id);

    let (entries, offset) = app.task_activity_since(&task.id, 0).unwrap();
    assert_eq!(entries.len(), 1);
    assert!(offset > 0);
    let (more, same) = app.task_activity_since(&task.id, offset).unwrap();
    assert!(more.is_empty());
    assert_eq!(same, offset);

    app.record_activity(&task.id, "dots", ActivityKind::Tool, "read_file a.py")
        .unwrap();
    let (new_entries, next) = app.task_activity_since(&task.id, offset).unwrap();
    assert_eq!(new_entries.len(), 1);
    assert_eq!(new_entries[0].text, "read_file a.py");
    assert!(next > offset);

    // A partial trailing line is left unread until its newline arrives.
    let partial = serde_json::json!({
        "at": "2026-02-03T04:05:06.000000000Z",
        "assistant": "dots",
        "kind": "tool",
        "text": "later"
    })
    .to_string();
    append_raw(&path, &partial);
    let (none, unchanged) = app.task_activity_since(&task.id, next).unwrap();
    assert!(none.is_empty());
    assert_eq!(unchanged, next);
    append_raw(&path, "\n");
    let (late, after_late) = app.task_activity_since(&task.id, next).unwrap();
    assert_eq!(late.len(), 1);
    assert_eq!(late[0].text, "later");
    assert!(after_late > next);

    // An unreadable complete line is skipped, not fatal.
    append_raw(&path, "not json\n");
    let corrupt = serde_json::json!({
        "at": "2026-02-03T04:05:07.000000000Z",
        "assistant": "dots",
        "kind": "tool",
        "text": "after corrupt"
    })
    .to_string();
    append_raw(&path, &format!("{corrupt}\n"));
    let (after_corrupt, after_corrupt_offset) =
        app.task_activity_since(&task.id, after_late).unwrap();
    assert_eq!(after_corrupt.len(), 1);
    assert_eq!(after_corrupt[0].text, "after corrupt");
    assert!(after_corrupt_offset > after_late);

    // Result activity text is bounded for display.
    app.record_activity(&task.id, "dots", ActivityKind::Result, &"y".repeat(800))
        .unwrap();
    let (all, _) = app.task_activity_since(&task.id, 0).unwrap();
    let result = all
        .iter()
        .find(|entry| entry.kind == ActivityKind::Result)
        .unwrap();
    assert_eq!(result.text.chars().count(), MAX_RESULT_ACTIVITY_CHARS);

    // Once the log would pass the cap, new entries are refused and old bytes stay.
    let (task2, _) = app
        .create_task(NewTask {
            assistant: "dots".into(),
            kind: TaskKind::Review,
            workspace: tmp.path().join("ws"),
            instructions: "cap".into(),
        })
        .await
        .unwrap();
    let cap_path = activity_path(&state_dir, &task2.id);
    OpenOptions::new()
        .write(true)
        .open(&cap_path)
        .unwrap()
        .set_len(MAX_ACTIVITY_FILE_BYTES - 10)
        .unwrap();
    let err = app
        .record_activity(&task2.id, "dots", ActivityKind::Tool, "read_file x")
        .unwrap_err();
    assert!(err.to_string().contains("limit"), "error: {err}");
    assert_eq!(
        std::fs::metadata(&cap_path).unwrap().len(),
        MAX_ACTIVITY_FILE_BYTES - 10
    );
}

#[tokio::test]
async fn resumed_watch_catches_late_result_once() {
    let (tmp, app, task) = new_task("watch-late-result", WakeMode::Poll).await;
    let dir = tmp.path().join("state");
    app.claim("dots").unwrap().unwrap();
    let (_, cursor) = app.task_activity_since(&task.id, 0).unwrap();
    app.record_activity(&task.id, "dots", ActivityKind::Message, "ready")
        .unwrap();
    let (_, before_result) = app.task_activity_since(&task.id, 0).unwrap();
    app.submit("dots", &task.id, "summary".into(), vec![])
        .unwrap();
    let path = activity_path(&dir, &task.id);
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(before_result as u64)
        .unwrap();
    let watch = spawn_watch(
        &dir,
        &["task", "watch", &task.id, "--after", &cursor.to_string()],
    );
    while !watch
        .rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .contains("ChatGPT said: ready")
    {}
    app.record_activity(&task.id, "dots", ActivityKind::Result, "late entry")
        .unwrap();
    let (lines, status, _) = watch.finish();
    assert!(status.success());
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.contains("submitted: late entry"))
            .count(),
        1
    );
    let (_, end) = app.task_activity_since(&task.id, 0).unwrap();
    let out = aid_out_with(
        &dir,
        &["task", "watch", &task.id, "--after", &end.to_string()],
        &[FAST_SETTLE],
    );
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("submitted:"));
}

#[tokio::test]
async fn resumed_watch_falls_back_when_activity_full() {
    let (tmp, app, task) = new_task("watch-full", WakeMode::Poll).await;
    let dir = tmp.path().join("state");
    app.claim("dots").unwrap().unwrap();
    let (_, cursor) = app.task_activity_since(&task.id, 0).unwrap();
    OpenOptions::new()
        .write(true)
        .open(activity_path(&dir, &task.id))
        .unwrap()
        .set_len(MAX_ACTIVITY_FILE_BYTES)
        .unwrap();
    app.submit("dots", &task.id, "first\nsecond".into(), vec![])
        .unwrap();
    let out = aid_out_with(
        &dir,
        &["task", "watch", &task.id, "--after", &cursor.to_string()],
        &[FAST_SETTLE],
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success());
    assert_eq!(text.matches("ChatGPT  submitted: first").count(), 1);
    assert!(!text.contains("second"));
}

#[tokio::test]
async fn failed_task_result_is_visible_in_json_and_human_output() {
    let (tmp, app, task) = new_task("failed-result-visible", WakeMode::Poll).await;
    let dir = tmp.path().join("state");
    app.claim("dots").unwrap().unwrap();
    app.store()
        .submit_result_with_state(
            "dots",
            &task.id,
            TaskResult {
                summary: "review summary\nsecond \u{1b}[31mline".into(),
                checks: vec![CheckReport {
                    name: "workspace_unchanged".into(),
                    outcome: CheckOutcome::NotRun,
                    detail: Some("claim-time snapshot failed: not found".into()),
                }],
                submitted_at: "2026-02-03T04:05:06.000000000Z".into(),
                warnings: Vec::new(),
                delegations: Vec::new(),
                extras: Default::default(),
            },
            TaskState::Failed,
            Some("workspace_unchanged could not be verified".into()),
        )
        .unwrap();

    let json_out = aid_out(&dir, &["--json", "task", "result", &task.id]);
    assert_eq!(json_out.status.code(), Some(3));
    let value: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(value["state"], "failed");
    assert_eq!(
        value["result"]["summary"],
        "review summary\nsecond \u{1b}[31mline"
    );
    assert_eq!(value["result"]["checks"][0]["name"], "workspace_unchanged");
    assert_eq!(value["result"]["checks"][0]["outcome"], "not_run");

    let human_out = aid_out(&dir, &["task", "result", &task.id]);
    assert_eq!(human_out.status.code(), Some(3));
    let human = String::from_utf8_lossy(&human_out.stdout);
    assert!(human.contains("review summary\nsecond "), "stdout: {human}");
    assert!(
        !human.contains('\u{1b}'),
        "escape reached the terminal: {human}"
    );
    assert!(human.contains("workspace_unchanged"), "stdout: {human}");
    assert!(
        human.contains("claim-time snapshot failed: not found"),
        "stdout: {human}"
    );
    assert!(
        human.contains("workspace_unchanged could not be verified"),
        "stdout: {human}"
    );
}

#[tokio::test]
async fn failed_review_watch_shows_recorded_result_once_in_human_json_and_mcp() {
    let (tmp, app, task) = new_task("watch-failed-review", WakeMode::Poll).await;
    let dir = tmp.path().join("state");
    app.claim("dots").unwrap().unwrap();
    std::fs::rename(&task.workspace, tmp.path().join("moved")).unwrap();
    let failed = app
        .submit("dots", &task.id, "review summary".into(), Vec::new())
        .unwrap();
    assert_eq!(failed.state, TaskState::Failed);
    let (activity, _) = app.task_activity_since(&task.id, 0).unwrap();
    assert_eq!(
        activity
            .iter()
            .filter(|entry| entry.kind == ActivityKind::Result)
            .count(),
        1
    );

    let human = aid_out(&dir, &["task", "watch", &task.id]);
    assert_eq!(human.status.code(), Some(3));
    let human = String::from_utf8_lossy(&human.stdout);
    assert_eq!(human.matches("submitted:").count(), 1, "{human}");
    assert!(human.contains("submitted: review summary"), "{human}");

    let json = aid_out(&dir, &["--json", "task", "watch", &task.id]);
    assert_eq!(json.status.code(), Some(3));
    let events: Vec<Value> = String::from_utf8(json.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let payload = mcp_task_watch(&dir, &task.id, None);
    for entries in [&events, payload["entries"].as_array().unwrap()] {
        let results: Vec<_> = entries
            .iter()
            .filter(|entry| entry["kind"] == "result")
            .collect();
        assert_eq!(results.len(), 1, "{entries:?}");
        assert_eq!(results[0]["text"], "review summary");
    }
    assert_eq!(
        payload["lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|line| line.as_str().unwrap().contains("submitted:"))
            .count(),
        1,
        "{payload}"
    );
}

#[tokio::test]
async fn watch_fallback_matches_human_json_and_mcp_at_activity_limit() {
    for failed in [false, true] {
        let label = if failed {
            "full-failed"
        } else {
            "full-completed"
        };
        let (tmp, app, task) = new_task(label, WakeMode::Poll).await;
        let dir = tmp.path().join("state");
        app.claim("dots").unwrap().unwrap();
        let (_, cursor) = app.task_activity_since(&task.id, 0).unwrap();
        OpenOptions::new()
            .write(true)
            .open(activity_path(&dir, &task.id))
            .unwrap()
            .set_len(MAX_ACTIVITY_FILE_BYTES)
            .unwrap();
        let expected_code = if failed {
            app.store()
                .submit_result_with_state(
                    "dots",
                    &task.id,
                    TaskResult {
                        summary: "fallback summary".into(),
                        checks: Vec::new(),
                        submitted_at: "2026-02-03T04:05:06.000000000Z".into(),
                        warnings: Vec::new(),
                        delegations: Vec::new(),
                        extras: Default::default(),
                    },
                    TaskState::Failed,
                    Some("review verification failed".into()),
                )
                .unwrap();
            3
        } else {
            app.submit("dots", &task.id, "fallback summary".into(), Vec::new())
                .unwrap();
            0
        };
        let stored = app.store().get(&task.id).unwrap();
        let submitted_at = stored.result.as_ref().unwrap().submitted_at.clone();
        let cursor_arg = cursor.to_string();

        let human = aid_out_with(
            &dir,
            &["task", "watch", &task.id, "--after", &cursor_arg],
            &[FAST_SETTLE],
        );
        assert_eq!(human.status.code(), Some(expected_code), "label: {label}");
        let human = String::from_utf8_lossy(&human.stdout);
        assert_eq!(
            human
                .matches("ChatGPT  submitted: fallback summary")
                .count(),
            1,
            "human output for {label}: {human}"
        );

        let json_out = aid_out_with(
            &dir,
            &["--json", "task", "watch", &task.id, "--after", &cursor_arg],
            &[FAST_SETTLE],
        );
        assert_eq!(
            json_out.status.code(),
            Some(expected_code),
            "label: {label}"
        );
        let values: Vec<Value> = String::from_utf8(json_out.stdout)
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let result_entry = values
            .iter()
            .find(|value| value.get("kind").and_then(Value::as_str) == Some("result"))
            .unwrap_or_else(|| panic!("no synthetic result entry for {label}: {values:?}"));
        assert_eq!(result_entry["at"], submitted_at.as_str());
        assert_eq!(result_entry["assistant"], "dots");
        assert_eq!(result_entry["text"], "fallback summary");
        let state_event = values.last().unwrap();
        assert_eq!(state_event["event"], "state");
        assert_eq!(state_event["result_summary"], "fallback summary");

        let payload = mcp_task_watch(&dir, &task.id, Some(cursor as u64));
        let entries = payload["entries"].as_array().unwrap();
        let result_entry = entries
            .iter()
            .find(|entry| entry["kind"] == "result")
            .unwrap_or_else(|| panic!("no MCP synthetic result for {label}: {payload:?}"));
        assert_eq!(result_entry["at"], submitted_at.as_str());
        assert_eq!(result_entry["assistant"], "dots");
        assert_eq!(result_entry["text"], "fallback summary");
        assert_eq!(payload["result_summary"], "fallback summary");
        assert!(
            payload["lines"].as_array().unwrap().iter().any(|line| line
                .as_str()
                .is_some_and(|line| line.contains("ChatGPT  submitted: fallback summary"))),
            "MCP lines for {label}: {:?}",
            payload["lines"]
        );
    }
}

#[tokio::test]
async fn late_wake_failure_is_not_printed_twice() {
    let (tmp, app, task) = new_task("watch-late-wake", WakeMode::PresenceHook).await;
    let dir = tmp.path().join("state");
    let path = activity_path(&dir, &task.id);
    std::fs::write(&path, "").unwrap();
    app.record_activity(&task.id, "dots", ActivityKind::State, "wake_requested")
        .unwrap();
    // The late wake_failed entry is appended right after the "waking" line arrives; a 1 s
    // grace (3 s in production) still leaves it far inside the window it must land in.
    let watch = spawn_watch_with(
        &dir,
        &["task", "watch", &task.id],
        &[("SCV_CALL_TEST_WATCH_WAKE_FAILED_GRACE_MS", "1000")],
    );
    while !watch
        .rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .contains("waking")
    {}
    app.record_activity(
        &task.id,
        "dots",
        ActivityKind::State,
        "wake_failed: no active presence link",
    )
    .unwrap();
    let (lines, status, _) = watch.finish();
    assert_eq!(status.code(), Some(3));
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.contains("ChatGPT  wake failed:"))
            .count(),
        1
    );
}

#[tokio::test]
async fn watch_broken_pipe_is_not_completion() {
    let (tmp, app, task) = new_task("watch-pipe", WakeMode::Poll).await;
    app.cancel(&task.id).unwrap();
    for machine in [false, true] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_scv-call"));
        cmd.arg("--state-dir").arg(tmp.path().join("state"));
        if machine {
            cmd.arg("--json");
        }
        let status = cmd
            .args(["task", "watch", &task.id])
            .stdout(writer)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(141));
    }
}

#[tokio::test]
async fn mcp_task_watch_accepts_after_cursor() {
    let (tmp, app, task) = new_task("task-watch-mcp", WakeMode::Poll).await;
    let state_dir = tmp.path().join("state");
    app.claim("dots").unwrap().unwrap();
    app.submit("dots", &task.id, "done".into(), vec![]).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(&state_dir)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn scv-call mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_mcp(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2026-07-28",
                "capabilities": {},
                "clientInfo": { "name": "task-watch-test", "version": "0" },
            }
        }),
    );
    let init = recv_mcp(&mut stdout);
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call");
    send_mcp(
        &mut stdin,
        serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );

    send_mcp(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "task_get", "arguments": { "id": task.id } }
        }),
    );
    let first = recv_mcp(&mut stdout);
    assert_eq!(first["result"]["isError"], false, "reply: {first}");
    let payload = &first["result"]["structuredContent"];
    assert!(!payload["entries"].as_array().unwrap().is_empty());
    let cursor = payload["next_cursor"]["activity"]
        .as_u64()
        .expect("next_cursor");
    assert!(cursor > 0);

    send_mcp(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "task_get",
                "arguments": { "id": task.id, "after": {"activity": cursor} }
            }
        }),
    );
    let second = recv_mcp(&mut stdout);
    assert_eq!(second["result"]["isError"], false, "reply: {second}");
    let payload = &second["result"]["structuredContent"];
    assert_eq!(payload["entries"].as_array().unwrap().len(), 0);
    assert_eq!(payload["next_cursor"]["activity"].as_u64(), Some(cursor));
    assert_eq!(payload["state"], "completed");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn idle_watch_reports_resumable_cursor_not_failure() {
    let (tmp, app, task) = new_task("watch-idle", WakeMode::Poll).await;
    let dir = tmp.path().join("state");
    app.claim("dots").unwrap().unwrap();
    let (_, cursor) = app.task_activity_since(&task.id, 0).unwrap();
    for machine in [false, true] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_scv-call"));
        cmd.arg("--state-dir")
            .arg(&dir)
            .env("SCV_CALL_TEST_WATCH_IDLE_NOW", "1");
        if machine {
            cmd.arg("--json");
        }
        let out = cmd
            .args(["task", "watch", &task.id, "--after", &cursor.to_string()])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(4));
        let text = String::from_utf8(out.stdout).unwrap();
        assert_eq!(text.lines().count(), 1);
        if machine {
            let event: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(event["event"], "idle");
            assert_eq!(event["next_cursor"], cursor);
        } else {
            assert!(text.starts_with("ChatGPT  still running; resume with: scv-call --state-dir "));
            assert!(
                text.trim_end()
                    .ends_with(&format!("task watch {} --after {cursor}", task.id))
            );
        }
    }
}

// --- task watch --all ---

/// Debug-only override: list the store for new tasks every 100 ms instead of 2 s.
const FAST_DISCOVER: (&str, &str) = ("SCV_CALL_TEST_WATCH_ALL_DISCOVER_MS", "100");

fn short(id: &str) -> &str {
    &id[id.len() - 6..]
}

async fn add_task(app: &App, tmp: &TempDir, assistant: &str) -> Task {
    app.create_task(NewTask {
        assistant: assistant.into(),
        kind: TaskKind::Review,
        workspace: tmp.path().join("ws"),
        instructions: "inspect".into(),
    })
    .await
    .unwrap()
    .0
}

/// Waits until `count` lines satisfy `pred`, or the deadline passes.
fn wait_for(
    watch: &RunningWatch,
    seen: &mut Vec<String>,
    secs: u64,
    pred: impl Fn(&[String]) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !pred(seen) && Instant::now() < deadline {
        if let Ok(line) = watch.rx.recv_timeout(Duration::from_millis(50)) {
            seen.push(line);
        }
    }
}

/// Stops a `--all` watch with SIGTERM, as a monitor would.
fn terminate(watch: RunningWatch) -> (Vec<String>, std::process::ExitStatus, String) {
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(watch.child.id().to_string())
        .status()
        .unwrap();
    assert!(status.success());
    watch.finish()
}

/// Lets the watch take its start snapshot before the test records new activity.
fn let_watch_start() {
    std::thread::sleep(Duration::from_millis(800));
}

#[tokio::test]
async fn watch_all_starts_from_now_follows_new_tasks_and_prints_end_lines() {
    let (tmp, app, first) = new_task("watch-all", WakeMode::Poll).await;
    let state_dir = tmp.path().join("state");
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.claim("dots").unwrap().unwrap();
    app.record_activity(&first.id, "dots", ActivityKind::Tool, "read_file old.py")
        .unwrap();
    // A task finished before start is never printed.
    let done_before = add_task(&app, &tmp, "muse").await;
    app.cancel(&done_before.id).unwrap();

    let watch = spawn_watch_with(
        &state_dir,
        &["task", "watch", "--all"],
        &[FAST_DISCOVER, FAST_SETTLE],
    );
    let_watch_start();

    app.record_activity(&first.id, "dots", ActivityKind::Tool, "read_file new.py")
        .unwrap();
    let second = add_task(&app, &tmp, "muse").await;
    app.claim("muse").unwrap().unwrap();
    app.record_activity(&second.id, "muse", ActivityKind::Tool, "run_command ls")
        .unwrap();
    app.record_activity(&first.id, "dots", ActivityKind::Tool, "search_files TODO")
        .unwrap();
    app.submit("dots", &first.id, "done one\nsecond line".into(), vec![])
        .unwrap();
    app.submit("muse", &second.id, "x".repeat(300), vec![])
        .unwrap();

    let (a, b) = (short(&first.id).to_owned(), short(&second.id).to_owned());
    let mut seen = Vec::new();
    wait_for(&watch, &mut seen, 10, |lines| {
        lines
            .iter()
            .any(|l| l == &format!("ChatGPT [{a}]  completed: done one second line"))
            && lines
                .iter()
                .any(|l| l.starts_with(&format!("Muse [{b}]  completed: ")))
    });
    // Never exits on idle: still running after both tasks ended.
    std::thread::sleep(Duration::from_millis(300));
    // finish() returns every line the watch printed, including those already seen.
    let (seen, status, stderr) = terminate(watch);
    assert!(status.success(), "status: {status}, stderr: {stderr}");
    let joined = seen.join("\n");

    assert!(
        !joined.contains("old.py"),
        "activity before start: {seen:?}"
    );
    assert!(
        !joined.contains(short(&done_before.id)),
        "finished task: {seen:?}"
    );
    assert!(
        joined.contains(&format!("ChatGPT [{a}]  read_file new.py")),
        "{seen:?}"
    );
    assert!(
        joined.contains(&format!("ChatGPT [{a}]  search_files TODO")),
        "{seen:?}"
    );
    // The task created after start prints from its beginning.
    assert!(
        seen.iter()
            .any(|l| l.contains(&format!("Muse [{b}]")) && l.contains("claimed")),
        "{seen:?}"
    );
    assert!(
        joined.contains(&format!("Muse [{b}]  run_command ls")),
        "{seen:?}"
    );
    // Each task's lines keep their recorded order.
    let pos = |needle: &str| seen.iter().position(|l| l.contains(needle)).unwrap();
    assert!(pos("read_file new.py") < pos("search_files TODO"));
    assert!(pos("search_files TODO") < pos(&format!("[{a}]  completed")));
    assert!(pos("run_command ls") < pos(&format!("[{b}]  completed")));
    let end = seen
        .iter()
        .find(|l| l.starts_with(&format!("Muse [{b}]  completed: ")))
        .unwrap();
    assert_eq!(end.split(": ").nth(1).unwrap().chars().count(), 200);
    assert_eq!(
        seen.iter()
            .filter(|l| l.contains(&format!("[{a}]  completed")))
            .count(),
        1,
        "end line once: {seen:?}"
    );
}

#[tokio::test]
async fn watch_all_json_reports_wake_failure_cursor_even_when_activity_was_logged() {
    let (tmp, app, poll) = new_task("watch-all-failed-wake", WakeMode::Poll).await;
    let state = tmp.path().join("state");
    backdate_task_state(&state, &poll.id, 71 * 60);
    app.store()
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    let watch = spawn_watch_with(
        &state,
        &["--json", "task", "watch", "--all"],
        &[
            FAST_DISCOVER,
            ("SCV_CALL_TEST_WATCH_WAKE_FAILED_GRACE_MS", "200"),
        ],
    );
    let mut seen = Vec::new();
    wait_for(&watch, &mut seen, 5, |lines| !lines.is_empty());
    let task = add_task(&app, &tmp, "muse").await;
    wait_for(&watch, &mut seen, 6, |lines| {
        lines
            .iter()
            .any(|line| line.contains("\"event\":\"state\""))
    });
    let (lines, status, stderr) = terminate(watch);
    assert!(status.success(), "{stderr}");
    assert_eq!(task.state, TaskState::WakeFailed);
    let (_, cursor) = app.task_activity_since(&task.id, 0).unwrap();
    let events: Vec<Value> = lines
        .iter()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["task_id"] == task.id)
        .collect();
    assert!(
        events.iter().any(|event| event["kind"] == "state"
            && event["text"]
                .as_str()
                .is_some_and(|s| s.starts_with("wake_failed: "))),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| event["event"] == "state"
            && event["state"] == "wake_failed"
            && event["next_cursor"] == cursor),
        "{events:?}"
    );
}

#[tokio::test]
async fn watch_all_json_filters_by_assistant_and_emits_end_object() {
    let (tmp, app, _) = new_task("watch-all-json", WakeMode::Poll).await;
    let state_dir = tmp.path().join("state");
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    let watch = spawn_watch_with(
        &state_dir,
        &["--json", "task", "watch", "--all", "--assistant", "muse"],
        &[FAST_DISCOVER, FAST_SETTLE],
    );
    let_watch_start();

    let muse = add_task(&app, &tmp, "muse").await;
    app.store()
        .transition(
            &muse.id,
            TaskState::WakeFailed,
            Some("old wake error".into()),
        )
        .unwrap();
    app.claim("dots").unwrap().unwrap();
    app.claim("muse").unwrap().unwrap();
    app.record_activity(&muse.id, "muse", ActivityKind::Tool, "read_file a.rs")
        .unwrap();
    app.cancel(&muse.id).unwrap();

    let mut seen = Vec::new();
    wait_for(&watch, &mut seen, 10, |lines| {
        lines.iter().any(|l| l.contains("\"kind\":\"end\""))
    });
    // finish() returns every line the watch printed, including those already seen.
    let (seen, status, stderr) = terminate(watch);
    assert!(status.success(), "status: {status}, stderr: {stderr}");
    let values: Vec<Value> = seen
        .iter()
        .map(|line| serde_json::from_str(line).expect("json line"))
        .collect();
    assert!(!values.is_empty());
    for value in &values {
        assert_eq!(value["task_id"], muse.id.as_str(), "only muse: {value}");
    }
    assert!(
        values
            .iter()
            .any(|v| v["kind"] == "tool" && v["text"] == "read_file a.rs"),
        "{values:?}"
    );
    let end = values.last().unwrap();
    assert_eq!(end["kind"], "end");
    assert_eq!(end["state"], "cancelled");
    assert!(end.get("reason").is_none(), "{end}");
    assert_eq!(
        values.iter().filter(|v| v["kind"] == "end").count(),
        1,
        "{values:#?}"
    );
}

#[tokio::test]
async fn watch_all_argument_conflicts_are_clap_errors() {
    let (tmp, _app, task) = new_task("watch-all-args", WakeMode::Poll).await;
    let state_dir = tmp.path().join("state");
    for args in [
        vec!["task", "watch", task.id.as_str(), "--all"],
        vec!["task", "watch", "--all", "--after", "3"],
        vec!["task", "watch", task.id.as_str(), "--assistant", "dots"],
        vec!["task", "watch"],
    ] {
        let out = aid_out(&state_dir, &args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.starts_with("error: "), "{args:?}: {stderr}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
}
