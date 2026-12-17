mod common;

use common::{McpStdio, TempDir};
use scv_call_core::{
    FileStore, NewTask, TaskKind, TaskResult, WakeMode,
    activity::{ActivityKind, read_activity_since, record_activity},
    collab::{Action, OwnerCmd},
    now_rfc3339,
};
use serde_json::{Value, json};
use std::process::Command;

#[test]
fn resumed_task_falls_back_to_current_result_when_only_old_activity_exists() {
    let root = TempDir::new("watch-current-result");
    let state = root.path().join("state");
    let store = FileStore::open(&state).unwrap();
    store.register_assistant("dots", WakeMode::Poll).unwrap();
    let task = store
        .create(NewTask {
            assistant: "dots".into(),
            workspace: root.path().to_path_buf(),
            kind: TaskKind::Edit,
            instructions: "First pass".into(),
        })
        .unwrap();
    let result = |summary: &str| TaskResult {
        summary: summary.into(),
        checks: Vec::new(),
        submitted_at: now_rfc3339(),
        warnings: Vec::new(),
        delegations: Vec::new(),
        extras: Default::default(),
    };
    store.claim_next("dots").unwrap().unwrap();
    store
        .submit_result("dots", &task.id, result("first result"))
        .unwrap();
    record_activity(
        &state,
        &task.id,
        "dots",
        ActivityKind::Result,
        "first result",
    )
    .unwrap();
    let (_, cursor) = read_activity_since(&state, &task.id, 0).unwrap();

    store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: Some(1),
            request_id: None,
            action: Action::Resume("Second pass".into()),
        })
        .unwrap();
    store.claim_next("dots").unwrap().unwrap();
    // Persist the result but omit its activity entry, as can happen when the
    // activity log fills after a successful result write.
    store
        .submit_result("dots", &task.id, result("second result"))
        .unwrap();

    for offset in ["0".to_string(), cursor.to_string()] {
        let out = Command::new(env!("CARGO_BIN_EXE_scv-call"))
            .arg("--state-dir")
            .arg(&state)
            .env("SCV_CALL_TEST_WATCH_TERMINAL_SETTLE_MS", "0")
            .args(["--json", "task", "watch", &task.id, "--after", &offset])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let second_count = stdout
            .lines()
            .filter(|line| {
                let event: Value = serde_json::from_str(line).unwrap();
                event["kind"] == "result" && event["text"] == "second result"
            })
            .count();
        assert_eq!(second_count, 1, "{stdout}");
    }

    let mut mcp = McpStdio::spawn(&state);
    mcp.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26", "capabilities": {},
            "clientInfo": {"name": "result-fixture", "version": "0"}
        }),
    );
    let read = |mcp: &mut McpStdio, id, after| {
        mcp.call_tool(
            id,
            "task_get",
            json!({"id": task.id, "after": {"activity": after}}),
        )
    };
    assert_eq!(read(&mut mcp, 2, 0)["result_summary"], "second result");
    assert_eq!(read(&mut mcp, 3, cursor)["result_summary"], "second result");

    // If the current result is logged, fetching at a cursor past that entry
    // must not synthesize it again.
    record_activity(
        &state,
        &task.id,
        "dots",
        ActivityKind::Result,
        "second result",
    )
    .unwrap();
    let (_, end) = read_activity_since(&state, &task.id, 0).unwrap();
    let read_after = read(&mut mcp, 4, end);
    assert!(read_after["result_summary"].is_null(), "{read_after}");
    assert_eq!(read_after["entries"], json!([]));
}
