//! Concurrency and size limits on `send` (item 7).
//!
//! Pinned contract: `send` while a turn runs is refused with `Busy`;
//! instructions and messages over 256 KiB are refused with `TooLarge`.

mod common;

use common::{
    argv_invocations, claude_ok_script, fresh_paths, open_delegations, session_record,
    sleep_script, start_turn, wait_turn, write_script,
};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::{DelegateError, Delegations, TurnState};

/// `send` into a running turn is refused without spawning anything new.
#[test]
fn send_while_running_is_busy() {
    let paths = fresh_paths("limits-busy");
    let script = write_script(&paths, "fake-sleep.sh", &sleep_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);

    let record = start_turn(&d, "task-busy", &paths.workspace, AgentKind::Claude, "go");
    let session = record.id.clone();
    wait_turn_running(&d, "task-busy", &session);
    // Running is recorded before the child writes its argv log; wait for it.
    let start = std::time::Instant::now();
    while argv_invocations(&paths.base).is_empty() {
        assert!(start.elapsed() < common::PATIENT, "agent never started");
        std::thread::sleep(common::STEP);
    }

    let err = d
        .send("task-busy", &session, &paths.workspace, &[], "interrupt?")
        .expect_err("send while running must fail");
    assert!(
        matches!(err, DelegateError::Busy),
        "expected Busy, got {err:?}"
    );
    // No second spawn happened.
    assert_eq!(argv_invocations(&paths.base).len(), 1);

    d.cancel("task-busy", &session).expect("cancel turn");
    wait_turn(&d, "task-busy", &session, TurnState::Cancelled);
}

fn wait_turn_running(d: &Delegations, task: &str, session: &str) {
    let start = std::time::Instant::now();
    loop {
        let state = d.read(task, session, None).expect("read turn").state;
        if state == TurnState::Running || state == TurnState::Cancelling {
            return;
        }
        if start.elapsed() > common::PATIENT {
            panic!("turn did not start running in time (still {state:?})");
        }
        std::thread::sleep(common::STEP);
    }
}

/// Messages over 256 KiB are refused before anything spawns.
#[test]
fn oversized_message_is_too_large() {
    let paths = fresh_paths("limits-size");
    let script = write_script(&paths, "fake-claude.sh", &claude_ok_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);

    let record = start_turn(&d, "task-big", &paths.workspace, AgentKind::Claude, "go");
    let session = record.id.clone();
    wait_turn(&d, "task-big", &session, TurnState::Completed);

    let big = "x".repeat(300 * 1024);
    let err = d
        .send("task-big", &session, &paths.workspace, &[], &big)
        .expect_err("oversized send must fail");
    assert!(
        matches!(err, DelegateError::TooLarge),
        "expected TooLarge, got {err:?}"
    );
    // The oversized message never spawned a turn.
    assert_eq!(argv_invocations(&paths.base).len(), 1);
    assert_eq!(session_record(&d, "task-big").turns.len(), 1);
}
