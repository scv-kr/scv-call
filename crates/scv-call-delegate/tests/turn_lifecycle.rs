//! Turn lifecycle: completed / failed shapes (briefing items 1-4).
//!
//! Pinned contract (memo `decision/phase2-round`, architecture "## Phase 2"):
//! `completed` needs the agent's success event (`result` without error for
//! claude) and a zero exit. A missing success event, an error event or a
//! non-zero exit is `failed` with a short reason.

mod common;

use common::{
    NATIVE_CLAUDE, argv_invocations, claude_error_script, claude_no_result_script,
    claude_nonzero_script, claude_ok_script, fresh_paths, open_delegations, session_record,
    start_turn, stdin_texts, wait_turn, write_script,
};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::TurnState;

/// claude shape success: init -> assistant message -> `result` success,
/// exit 0. The turn completes, `final_message` is the result text and the
/// native id from init is stored on the session record.
#[test]
fn claude_success_completes_with_final_message_and_native_id() {
    let paths = fresh_paths("lifecycle-ok");
    let script = write_script(&paths, "fake-claude.sh", &claude_ok_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);

    let record = d
        .start(
            "task-ok",
            &paths.workspace,
            AgentKind::Claude,
            Some("test-model".to_owned()),
            &[],
            "implement the thing",
        )
        .expect("start turn");
    let session = record.id.clone();

    let read = wait_turn(&d, "task-ok", &session, TurnState::Completed);
    assert_eq!(read.final_message.as_deref(), Some("final answer here"));
    assert!(
        // The init event carries only the session id and yields no event.
        !read.events.is_empty(),
        "message event: {:?}",
        read.events
    );

    let stored = session_record(&d, "task-ok");
    assert_eq!(stored.id, session);
    assert_eq!(stored.task_id, "task-ok");
    assert_eq!(stored.agent, AgentKind::Claude);
    assert_eq!(stored.model.as_deref(), Some("test-model"));
    assert_eq!(stored.native_id.as_deref(), Some(NATIVE_CLAUDE));
    assert_eq!(stored.turns.len(), 1);
    assert_eq!(stored.turns[0].state, TurnState::Completed);
    assert!(stored.turns[0].finished_at.is_some());
    assert!(!stored.turns[0].started_at.is_empty());

    // The prompt reached the agent on stdin (never on the command line).
    assert_eq!(
        stdin_texts(&paths.base),
        vec!["implement the thing".to_owned()]
    );
    // First turn pins the session id; it does not resume.
    let invocations = argv_invocations(&paths.base);
    assert_eq!(invocations.len(), 1);
    assert!(
        !invocations[0].iter().any(|a| a == "resume"),
        "first turn must not resume: {:?}",
        invocations[0]
    );
}

/// `result` with `is_error: true` fails the turn and keeps the reason.
#[test]
fn claude_error_result_fails_with_reason() {
    let paths = fresh_paths("lifecycle-error");
    let script = write_script(&paths, "fake-claude.sh", &claude_error_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);

    let record = start_turn(&d, "task-err", &paths.workspace, AgentKind::Claude, "go");
    let read = wait_turn(&d, "task-err", &record.id, TurnState::Failed);

    let stored = session_record(&d, "task-err");
    assert_eq!(stored.turns[0].state, TurnState::Failed);
    let reason = stored.turns[0]
        .reason
        .clone()
        .expect("failed turn has a reason");
    assert!(
        reason.contains("boom"),
        "reason keeps the error text: {reason}"
    );
    assert!(read.final_message.is_none(), "no final message on failure");
}

/// Exit 0 without any success event still fails the turn.
#[test]
fn missing_success_event_fails_despite_zero_exit() {
    let paths = fresh_paths("lifecycle-nosuccess");
    let script = write_script(&paths, "fake-claude.sh", &claude_no_result_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);

    let record = start_turn(
        &d,
        "task-missing",
        &paths.workspace,
        AgentKind::Claude,
        "go",
    );
    let _read = wait_turn(&d, "task-missing", &record.id, TurnState::Failed);

    let stored = session_record(&d, "task-missing");
    assert_eq!(stored.turns[0].state, TurnState::Failed);
    let reason = stored.turns[0]
        .reason
        .clone()
        .expect("failed turn has a reason");
    assert!(!reason.is_empty(), "failure carries a short reason");
}

/// A success event followed by a non-zero exit fails the turn.
#[test]
fn success_event_with_nonzero_exit_fails() {
    let paths = fresh_paths("lifecycle-nonzero");
    let script = write_script(&paths, "fake-claude.sh", &claude_nonzero_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);

    let record = start_turn(&d, "task-exit3", &paths.workspace, AgentKind::Claude, "go");
    let _read = wait_turn(&d, "task-exit3", &record.id, TurnState::Failed);

    let stored = session_record(&d, "task-exit3");
    assert_eq!(stored.turns[0].state, TurnState::Failed);
    let reason = stored.turns[0]
        .reason
        .clone()
        .expect("failed turn has a reason");
    assert!(!reason.is_empty(), "failure carries a short reason");
}
