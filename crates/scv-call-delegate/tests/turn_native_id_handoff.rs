//! A follow-up sent from a handle that missed turns run by another handle
//! resumes the agent session those later turns reported, not the stale
//! native id this handle loaded when it opened.

mod common;

use common::{
    PATIENT, RECORD_PREAMBLE, STEP, argv_invocations, fresh_paths, open_delegations, start_turn,
    wait_turn, write_script,
};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::TurnState;

/// Reports `native-<n>` for the n-th invocation.
fn numbered_native_id_script() -> String {
    format!(
        r#"{RECORD_PREAMBLE}N=$(grep -c '^---$' "$DIR/args.log")
echo "{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"native-$N\"}}"
echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
"#
    )
}

/// Poll the session file until turn `index` is completed with `native`.
fn wait_disk_turn(paths: &common::Paths, task: &str, session: &str, index: usize, native: &str) {
    let path = paths
        .state
        .join("delegations")
        .join(task)
        .join(format!("{session}.json"));
    let start = std::time::Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(record) = serde_json::from_str::<serde_json::Value>(&text)
            && record["turns"][index]["state"] == serde_json::json!("completed")
            && record["native_id"] == serde_json::json!(native)
        {
            return;
        }
        assert!(
            start.elapsed() < PATIENT,
            "disk record never showed turn {index} completed with {native}"
        );
        std::thread::sleep(STEP);
    }
}

#[test]
fn followup_from_a_second_handle_resumes_the_latest_native_session() {
    let paths = fresh_paths("native-handoff");
    let task = "task-native-handoff";
    let script = write_script(&paths, "numbered.sh", &numbered_native_id_script());
    let first = open_delegations(&paths, AgentKind::Claude, &script);
    let record = start_turn(&first, task, &paths.workspace, AgentKind::Claude, "go");
    let session = record.id.clone();
    wait_turn(&first, task, &session, TurnState::Completed);
    wait_disk_turn(&paths, task, &session, 0, "native-1");

    // The second handle loads the session while its native id is native-1.
    let second = open_delegations(&paths, AgentKind::Claude, &script);

    first
        .send(task, &session, &paths.workspace, &[], "one")
        .unwrap();
    wait_turn(&first, task, &session, TurnState::Completed);
    wait_disk_turn(&paths, task, &session, 1, "native-2");

    second
        .send(task, &session, &paths.workspace, &[], "two")
        .unwrap();
    wait_turn(&second, task, &session, TurnState::Completed);

    let invocations = argv_invocations(&paths.base);
    assert_eq!(invocations.len(), 3, "{invocations:?}");
    assert!(
        invocations[1].iter().any(|arg| arg == "native-1"),
        "turn 1 resumes turn 0's session: {:?}",
        invocations[1]
    );
    assert!(
        invocations[2].iter().any(|arg| arg == "native-2"),
        "turn 2 must resume the session turn 1 reported: {:?}",
        invocations[2]
    );
    assert!(
        !invocations[2].iter().any(|arg| arg == "native-1"),
        "turn 2 resumed a stale session: {:?}",
        invocations[2]
    );
}
