//! Follow-up turns resume the native session (item 6).
//!
//! Pinned contract: the second `send` passes `--resume <native id>` for
//! claude (native id from init/result `session_id`) and `resume <thread id>`
//! for codex (id from `thread.started`). The prompt travels on stdin.

mod common;

use common::{
    NATIVE_CLAUDE, NATIVE_CODEX, argv_invocations, claude_ok_script, codex_ok_script, fresh_paths,
    open_delegations, session_record, start_turn, stdin_texts, wait_turn, write_script,
};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::TurnState;

/// Second `send` for claude carries `--resume <native id>`; both prompts
/// arrived on stdin.
#[test]
fn claude_followup_resumes_native_session() {
    let paths = fresh_paths("followup-claude");
    let script = write_script(&paths, "fake-claude.sh", &claude_ok_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);

    let record = start_turn(
        &d,
        "task-re",
        &paths.workspace,
        AgentKind::Claude,
        "first prompt",
    );
    let session = record.id.clone();
    wait_turn(&d, "task-re", &session, TurnState::Completed);

    d.send("task-re", &session, &paths.workspace, &[], "second prompt")
        .expect("follow-up send");
    wait_turn(&d, "task-re", &session, TurnState::Completed);

    let invocations = argv_invocations(&paths.base);
    assert_eq!(invocations.len(), 2, "one spawn per turn: {invocations:?}");
    assert!(
        invocations[1].iter().any(|a| a == "--resume"),
        "follow-up resumes: {:?}",
        invocations[1]
    );
    assert!(
        invocations[1].iter().any(|a| a == NATIVE_CLAUDE),
        "follow-up names the native id: {:?}",
        invocations[1]
    );

    let mut prompts = stdin_texts(&paths.base);
    prompts.sort();
    assert_eq!(
        prompts,
        vec!["first prompt".to_owned(), "second prompt".to_owned()]
    );

    let stored = session_record(&d, "task-re");
    assert_eq!(stored.turns.len(), 2);
    assert!(stored.turns.iter().all(|t| t.state == TurnState::Completed));
    assert_eq!(stored.native_id.as_deref(), Some(NATIVE_CLAUDE));
}

/// Second `send` for codex runs `resume <thread id>` with the id from
/// `thread.started`.
#[test]
fn codex_followup_resumes_thread() {
    let paths = fresh_paths("followup-codex");
    let script = write_script(&paths, "fake-codex.sh", &codex_ok_script());
    let d = open_delegations(&paths, AgentKind::Codex, &script);

    let record = start_turn(
        &d,
        "task-codex",
        &paths.workspace,
        AgentKind::Codex,
        "first prompt",
    );
    let session = record.id.clone();
    wait_turn(&d, "task-codex", &session, TurnState::Completed);
    assert_eq!(
        session_record(&d, "task-codex").native_id.as_deref(),
        Some(NATIVE_CODEX)
    );

    d.send(
        "task-codex",
        &session,
        &paths.workspace,
        &[],
        "second prompt",
    )
    .expect("follow-up send");
    wait_turn(&d, "task-codex", &session, TurnState::Completed);

    let invocations = argv_invocations(&paths.base);
    assert_eq!(invocations.len(), 2, "one spawn per turn: {invocations:?}");
    assert!(
        !invocations[0].iter().any(|a| a == "resume"),
        "first turn starts fresh: {:?}",
        invocations[0]
    );
    assert!(
        invocations[1].iter().any(|a| a == "resume"),
        "follow-up resumes: {:?}",
        invocations[1]
    );
    assert!(
        invocations[1].iter().any(|a| a == NATIVE_CODEX),
        "follow-up names the thread id: {:?}",
        invocations[1]
    );

    let mut prompts = stdin_texts(&paths.base);
    prompts.sort();
    assert_eq!(
        prompts,
        vec!["first prompt".to_owned(), "second prompt".to_owned()]
    );
}
