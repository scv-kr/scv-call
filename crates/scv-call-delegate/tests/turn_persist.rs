//! Persist failures and corrupt records.
//!
//! #3: a session file that cannot be read or parsed makes `send` fail
//! instead of launching an unrecorded turn. #8: when that failure rolls
//! the turn back, the previous `final_message` is restored. A single
//! corrupt session is isolated: opening still works and other tasks are
//! unaffected.

mod common;

use common::{fresh_paths, open_delegations, session_record, start_turn, wait_turn, write_script};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::TurnState;

fn session_file(paths: &common::Paths, task: &str, session: &str) -> std::path::PathBuf {
    paths
        .state
        .join("delegations")
        .join(task)
        .join(format!("{session}.json"))
}

/// `wait_turn` observes memory, which can lead the disk persist. Poll the
/// file until the turn is durably `Completed`, so later file surgery
/// cannot race the owner's final save.
fn wait_disk_completed(paths: &common::Paths, task: &str, session: &str) {
    use common::{PATIENT, STEP};
    let path = session_file(paths, task, session);
    let start = std::time::Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(record) = serde_json::from_str::<serde_json::Value>(&text)
            && record["turns"][0]["state"] == serde_json::json!("completed")
        {
            return;
        }
        assert!(
            start.elapsed() < PATIENT,
            "disk record for {session} never completed"
        );
        std::thread::sleep(STEP);
    }
}

/// A turn that completes with a final message, for rollback tests.
fn completed_session(paths: &common::Paths, task: &str) -> (String, String) {
    let script = write_script(paths, "fake-ok.sh", &common::claude_ok_script());
    let d = open_delegations(paths, AgentKind::Claude, &script);
    let record = start_turn(&d, task, &paths.workspace, AgentKind::Claude, "go");
    let session = record.id.clone();
    let done = wait_turn(&d, task, &session, TurnState::Completed);
    wait_disk_completed(paths, task, &session);
    assert_eq!(
        done.final_message.as_deref(),
        Some("final answer here"),
        "setup: completed turn carries its message"
    );
    drop(d);
    (session, "final answer here".to_string())
}

/// #3: an unreadable session file fails `send` instead of launching a
/// turn that is recorded nowhere. The session is corrupted while its
/// handle is live, so `send` reaches `begin_turn` and its persist instead
/// of failing earlier at open/`UnknownSession`.
#[test]
fn unreadable_session_fails_send_without_recording_a_turn() {
    let paths = fresh_paths("persist-err");
    let script = write_script(&paths, "fake-ok.sh", &common::claude_ok_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);
    let record = start_turn(
        &d,
        "task-persist",
        &paths.workspace,
        AgentKind::Claude,
        "go",
    );
    let session = record.id.clone();
    let done = wait_turn(&d, "task-persist", &session, TurnState::Completed);
    assert_eq!(
        done.final_message.as_deref(),
        Some("final answer here"),
        "setup: completed turn carries its message"
    );
    wait_disk_completed(&paths, "task-persist", &session);
    std::fs::write(
        session_file(&paths, "task-persist", &session),
        b"{not valid json",
    )
    .expect("corrupt session");
    let err = d
        .send("task-persist", &session, &paths.workspace, &[], "follow up")
        .expect_err("send over a corrupt session must fail");
    let stored = session_record(&d, "task-persist");
    assert_eq!(
        stored.turns.len(),
        1,
        "no unrecorded turn may be launched: {err:?}"
    );
    assert_eq!(stored.turns[0].state, TurnState::Completed);
}

/// #8: when the persist after a follow-up fails, the rollback restores the
/// previous `final_message` instead of leaving `None` behind. The file is
/// replaced while its handle is live, so `send` reaches `begin_turn` and
/// its rollback instead of failing earlier at open/`UnknownSession`.
#[test]
fn failed_followup_persist_restores_final_message() {
    let paths = fresh_paths("persist-rollback");
    let script = write_script(&paths, "fake-ok.sh", &common::claude_ok_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);
    let record = start_turn(
        &d,
        "task-rollback",
        &paths.workspace,
        AgentKind::Claude,
        "go",
    );
    let session = record.id.clone();
    let done = wait_turn(&d, "task-rollback", &session, TurnState::Completed);
    let message = done.final_message.clone().expect("setup message");
    wait_disk_completed(&paths, "task-rollback", &session);
    // Replace the record with a directory: the lock still works, but both
    // loading and saving the session fail.
    let path = session_file(&paths, "task-rollback", &session);
    std::fs::remove_file(&path).expect("remove session file");
    std::fs::create_dir(&path).expect("block session file");
    d.send(
        "task-rollback",
        &session,
        &paths.workspace,
        &[],
        "follow up",
    )
    .expect_err("send over an unwritable session must fail");

    let read = d
        .read("task-rollback", &session, None)
        .expect("read after rollback");
    assert_eq!(read.state, TurnState::Completed);
    assert_eq!(
        read.final_message.as_deref(),
        Some(message.as_str()),
        "rollback must restore the previous final message"
    );
    let stored = session_record(&d, "task-rollback");
    assert_eq!(stored.turns.len(), 1, "the pushed turn is rolled back");
}

#[test]
fn sequential_followups_from_two_handles_append_distinct_turns() {
    let paths = fresh_paths("followup-indices");
    let task = "task-indices";
    let (session, _) = completed_session(&paths, task);
    let script = paths.base.join("fake-ok.sh");
    let first = open_delegations(&paths, AgentKind::Claude, &script);
    let second = open_delegations(&paths, AgentKind::Claude, &script);
    for (handle, prompt) in [(&first, "one"), (&second, "two")] {
        handle
            .send(task, &session, &paths.workspace, &[], prompt)
            .unwrap();
        wait_turn(handle, task, &session, TurnState::Completed);
    }
    assert_eq!(common::argv_invocations(&paths.base).len(), 3);
    let turns = session_record(&second, task).turns;
    assert_eq!(
        turns.iter().map(|turn| turn.index).collect::<Vec<_>>(),
        [0, 1, 2]
    );
}

#[test]
fn any_running_sees_a_session_started_by_another_handle() {
    let paths = fresh_paths("external-running");
    let task = "task-external";
    let slow = write_script(&paths, "slow.sh", "exec /bin/sleep 30");
    let observer = open_delegations(&paths, AgentKind::Claude, &slow);
    let owner = open_delegations(&paths, AgentKind::Claude, &slow);
    let record = start_turn(&owner, task, &paths.workspace, AgentKind::Claude, "go");
    let owner_running = owner.any_running(task);
    let observed = observer.any_running(task);
    owner.cancel(task, &record.id).unwrap();
    wait_turn(&owner, task, &record.id, TurnState::Cancelled);
    assert!(owner_running);
    assert!(
        observed,
        "submission must be blocked while another handle runs a turn"
    );
}

#[test]
fn second_handle_rejects_send_while_first_handle_runs_a_followup() {
    let paths = fresh_paths("followup-busy");
    let task = "task-busy";
    let (session, _) = completed_session(&paths, task);
    let slow = write_script(&paths, "slow.sh", "exec /bin/sleep 30");
    let owner = open_delegations(&paths, AgentKind::Claude, &slow);
    let other = open_delegations(&paths, AgentKind::Claude, &paths.base.join("fake-ok.sh"));

    owner
        .send(task, &session, &paths.workspace, &[], "first")
        .unwrap();
    assert_eq!(
        owner.read(task, &session, None).unwrap().state,
        TurnState::Running
    );
    let result = other.send(task, &session, &paths.workspace, &[], "second");
    if result.is_ok() {
        wait_turn(&other, task, &session, TurnState::Completed);
    }
    owner.cancel(task, &session).unwrap();
    wait_turn(&owner, task, &session, TurnState::Cancelled);
    assert!(
        matches!(result, Err(scv_call_delegate::runner::DelegateError::Busy)),
        "second handle must not admit another turn: {result:?}"
    );
}

/// One corrupt session does not stop opening, other tasks, or new turns.
#[test]
fn corrupt_session_is_isolated_per_task() {
    let paths = fresh_paths("corrupt-isolation");
    let (bad_session, _) = completed_session(&paths, "task-bad");
    let (good_session, _) = completed_session(&paths, "task-good");
    std::fs::write(
        session_file(&paths, "task-bad", &bad_session),
        b"{not valid json",
    )
    .expect("corrupt session");

    // Opening succeeds despite the corrupt file.
    let script = write_script(&paths, "fake-ok.sh", &common::claude_ok_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);

    // The healthy task is fully usable, including follow-ups.
    let good = session_record(&d, "task-good");
    assert_eq!(good.turns.len(), 1);
    assert_eq!(good.turns[0].state, TurnState::Completed);
    assert_eq!(good.id, good_session);
    let followup = d
        .send(
            "task-good",
            &good_session,
            &paths.workspace,
            &[],
            "more work",
        )
        .expect("send on the healthy task");
    assert_eq!(followup.turns.len(), 2);

    // The corrupt task loads empty and heals on the next start: a new
    // session id writes a fresh file.
    assert!(
        d.sessions("task-bad").expect("list").is_empty(),
        "corrupt session is skipped, not fatal"
    );
    let healed = d
        .start(
            "task-bad",
            &paths.workspace,
            AgentKind::Claude,
            None,
            &[],
            "fresh start",
        )
        .expect("start heals the corrupt task");
    wait_turn(&d, "task-bad", &healed.id, TurnState::Completed);
    assert_eq!(session_record(&d, "task-bad").turns.len(), 1);
}
