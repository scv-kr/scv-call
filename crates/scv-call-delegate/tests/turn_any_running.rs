//! `any_running` must see a turn another handle runs, even when this handle
//! already knows the session. It gates task submission (spec 008: active
//! delegation blocks submission), so a miss lets a submit run alongside a
//! live agent turn.

mod common;

use common::{
    PATIENT, RECORD_PREAMBLE, STEP, fresh_paths, open_delegations, start_turn, wait_turn,
    write_script,
};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::TurnState;

/// The first invocation completes a turn; later ones stay alive so another
/// handle sees a turn that is genuinely running.
fn first_ok_then_hang_script() -> String {
    format!(
        r#"{RECORD_PREAMBLE}if [ -f "$DIR/ran" ]; then
/bin/sleep 120
fi
touch "$DIR/ran"
echo '{{"type":"system","subtype":"init","session_id":"123e4567-e89b-12d3-a456-426614174000"}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
"#
    )
}

fn session_path(paths: &common::Paths, task: &str, session: &str) -> std::path::PathBuf {
    paths
        .state
        .join("delegations")
        .join(task)
        .join(format!("{session}.json"))
}

/// Poll the stored record until turn `index` is `running` on disk.
fn wait_disk_turn_running(paths: &common::Paths, task: &str, session: &str, index: usize) {
    let path = session_path(paths, task, session);
    let start = std::time::Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(record) = serde_json::from_str::<serde_json::Value>(&text)
            && record["turns"][index]["state"] == serde_json::json!("running")
        {
            return;
        }
        assert!(
            start.elapsed() < PATIENT,
            "disk record never showed turn {index} running"
        );
        std::thread::sleep(STEP);
    }
}

#[test]
fn any_running_sees_another_handles_turn_on_a_known_session() {
    let paths = fresh_paths("any-running");
    let task = "task-any-running";
    let script = write_script(
        &paths,
        "first-ok-then-hang.sh",
        &first_ok_then_hang_script(),
    );
    let first = open_delegations(&paths, AgentKind::Claude, &script);
    let record = start_turn(&first, task, &paths.workspace, AgentKind::Claude, "go");
    let session = record.id.clone();
    wait_turn(&first, task, &session, TurnState::Completed);

    // The second handle loads the session while its only turn is completed,
    // and keeps that record in memory from here on.
    let second = open_delegations(&paths, AgentKind::Claude, &script);
    assert_eq!(second.sessions(task).expect("list sessions").len(), 1);
    assert!(!second.any_running(task), "no turn is running yet");

    // The owning handle starts a second turn that stays alive.
    first
        .send(task, &session, &paths.workspace, &[], "again")
        .expect("send follow-up");
    wait_disk_turn_running(&paths, task, &session, 1);

    assert!(
        second.any_running(task),
        "the turn another handle is running on a known session must count"
    );

    // Clean up: stop the live turn through the handle that owns it.
    first.cancel(task, &session).expect("cancel turn");
    wait_turn(&first, task, &session, TurnState::Cancelled);
}
