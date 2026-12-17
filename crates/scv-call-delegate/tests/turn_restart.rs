//! Restart with a turn still running: the turn is `Lost` (item 8).
//!
//! Pinned contract: `open` marks `Running`/`Cancelling` turns `Lost`.

mod common;

use common::{
    PATIENT, STEP, fresh_paths, open_delegations, sleep_script, start_turn, write_script,
};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::TurnState;

/// A second `open` on the same state dir — while the first handle still
/// exists and its turn sleeps — reports that turn as `Lost`.
#[test]
fn reopen_marks_running_turn_lost() {
    let paths = fresh_paths("restart");
    let script = write_script(&paths, "fake-sleep.sh", &sleep_script());
    let first = open_delegations(&paths, AgentKind::Claude, &script);

    let record = start_turn(
        &first,
        "task-lost",
        &paths.workspace,
        AgentKind::Claude,
        "go",
    );
    let session = record.id.clone();
    wait_running(&first, "task-lost", &session);

    // Reopen without dropping the first handle.
    let second = open_delegations(&paths, AgentKind::Claude, &script);
    let read = second.read("task-lost", &session, None).expect("read turn");
    assert_eq!(read.state, TurnState::Lost);

    // Hygiene (best effort, never asserted): ask the first handle to stop
    // the orphaned sleep. The lost record itself stays untouched.
    let _ = first.cancel("task-lost", &session);
    std::thread::sleep(STEP * 10);
}

fn wait_running(d: &scv_call_delegate::runner::Delegations, task: &str, session: &str) {
    let start = std::time::Instant::now();
    loop {
        let state = d.read(task, session, None).expect("read turn").state;
        if state == TurnState::Running {
            return;
        }
        if start.elapsed() > PATIENT {
            panic!("turn did not start running in time (still {state:?})");
        }
        std::thread::sleep(STEP);
    }
}
