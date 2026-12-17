//! A second handle (another process on the same state dir, or a restarted
//! server) must report the latest turn state, including a turn the first
//! handle is running. spec 008 makes `delegate` action `read` return the
//! latest state; memory alone goes stale as soon as the other handle starts
//! a turn.

mod common;

use common::{
    PATIENT, RECORD_PREAMBLE, STEP, fresh_paths, open_delegations, start_turn, wait_turn,
    write_script,
};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::TurnState;

/// The first invocation completes a turn; later ones stay alive so the other
/// handle can see a turn that is genuinely running.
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

/// Poll the stored record until turn `index` reaches `state` on disk.
fn wait_disk_turn(paths: &common::Paths, task: &str, session: &str, index: usize, state: &str) {
    let path = session_path(paths, task, session);
    let start = std::time::Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(record) = serde_json::from_str::<serde_json::Value>(&text)
            && record["turns"][index]["state"] == serde_json::json!(state)
        {
            return;
        }
        assert!(
            start.elapsed() < PATIENT,
            "disk record never showed turn {index} {state}"
        );
        std::thread::sleep(STEP);
    }
}

#[test]
fn second_handle_read_reports_the_turn_another_handle_runs() {
    let paths = fresh_paths("cross-handle-read");
    let task = "task-cross-read";
    let script = write_script(
        &paths,
        "first-ok-then-hang.sh",
        &first_ok_then_hang_script(),
    );
    let first = open_delegations(&paths, AgentKind::Claude, &script);
    let record = start_turn(&first, task, &paths.workspace, AgentKind::Claude, "go");
    let session = record.id.clone();
    wait_turn(&first, task, &session, TurnState::Completed);
    wait_disk_turn(&paths, task, &session, 0, "completed");

    // The second handle loads the session now: one completed turn in memory.
    let second = open_delegations(&paths, AgentKind::Claude, &script);
    assert_eq!(
        second
            .read(task, &session, None)
            .expect("read before the follow-up")
            .state,
        TurnState::Completed
    );

    // The first handle starts a second turn that stays alive.
    first
        .send(task, &session, &paths.workspace, &[], "again")
        .expect("send follow-up");
    wait_disk_turn(&paths, task, &session, 1, "running");

    let read = second
        .read(task, &session, None)
        .expect("read from the second handle");
    assert_eq!(
        read.state,
        TurnState::Running,
        "read must report the latest stored turn state, not this handle's older one"
    );

    // The second handle cannot stop a turn another handle runs: it must say
    // the turn is still running, not report the older turn's state as if
    // nothing were active.
    assert!(
        matches!(
            second.cancel(task, &session),
            Err(scv_call_delegate::runner::DelegateError::Busy)
        ),
        "cancel from the second handle must refuse the other handle's running turn"
    );
    wait_disk_turn(&paths, task, &session, 1, "running");

    // Stop the live turn through the handle that owns it, then both handles
    // must report the terminal state.
    first.cancel(task, &session).expect("cancel turn");
    wait_turn(&first, task, &session, TurnState::Cancelled);
    wait_disk_turn(&paths, task, &session, 1, "cancelled");
    assert_eq!(
        second
            .read(task, &session, None)
            .expect("read after the cancel")
            .state,
        TurnState::Cancelled
    );
}
