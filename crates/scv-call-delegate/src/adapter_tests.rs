use std::path::Path;

use serde_json::json;

use super::{AgentKind, StreamState, TurnSpec, argv, valid_native_id};

#[test]
fn parses_agent_names() {
    assert_eq!(AgentKind::parse("claude"), Some(AgentKind::Claude));
    assert_eq!(AgentKind::parse("codex"), Some(AgentKind::Codex));
    assert_eq!(AgentKind::parse("other"), None);
    assert_eq!(AgentKind::Claude.name(), "claude");
    assert_eq!(AgentKind::Codex.name(), "codex");
}

#[test]
fn builds_claude_first_and_resume_argv() {
    let spec = TurnSpec {
        workspace: Path::new("/work dir"),
        model: Some("sonnet"),
        native_id: None,
        new_session_id: "new-id",
    };
    assert_eq!(
        argv(AgentKind::Claude, &spec),
        [
            "claude",
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-mode",
            "acceptEdits",
            "--permission-prompts",
            "none",
            "--session-id",
            "new-id",
            "--model",
            "sonnet",
        ]
    );
    let resume = TurnSpec {
        native_id: Some("native-id"),
        model: None,
        ..spec
    };
    assert_eq!(
        argv(AgentKind::Claude, &resume),
        [
            "claude",
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-mode",
            "acceptEdits",
            "--permission-prompts",
            "none",
            "--resume",
            "native-id",
        ]
    );
}

#[test]
fn builds_codex_first_and_resume_argv() {
    let spec = TurnSpec {
        workspace: Path::new("/work dir"),
        model: Some("gpt-test"),
        native_id: None,
        new_session_id: "unused",
    };
    assert_eq!(
        argv(AgentKind::Codex, &spec),
        [
            "codex",
            "exec",
            "--sandbox",
            "workspace-write",
            "--json",
            "--skip-git-repo-check",
            "-C",
            "/work dir",
            "-m",
            "gpt-test",
            "-",
        ]
    );
    let resume = TurnSpec {
        native_id: Some("thread-id"),
        model: None,
        ..spec
    };
    assert_eq!(
        argv(AgentKind::Codex, &resume),
        [
            "codex",
            "exec",
            "--sandbox",
            "workspace-write",
            "resume",
            "--json",
            "--skip-git-repo-check",
            "thread-id",
            "-",
        ]
    );
}

#[test]
fn parses_claude_success_and_final_message() {
    let mut state = StreamState::new(AgentKind::Claude);
    assert!(
        state
            .feed_line(
                &json!({"type":"system","subtype":"init","session_id":"session-1"}).to_string()
            )
            .is_empty()
    );
    let events = state.feed_line(
        &json!({"type":"assistant","message":{"content":[
            {"type":"text","text":"working"},
            {"type":"tool_use","id":"tool-1","name":"Bash","input":{"command":"ls"}}
        ]}})
        .to_string(),
    );
    assert_eq!(events.len(), 2);
    assert_eq!(
        (events[0].kind.as_str(), events[0].text.as_str()),
        ("message", "working")
    );
    assert_eq!(
        (events[1].kind.as_str(), events[1].text.as_str()),
        ("tool", "Bash")
    );
    assert!(
        state
            .feed_line(
                &json!({"type":"result","subtype":"success","is_error":false,"result":"done"})
                    .to_string()
            )
            .is_empty()
    );
    assert_eq!(state.native_id(), Some("session-1"));
    assert_eq!(state.final_message(), Some("done"));
    assert_eq!(state.outcome(true), Ok(()));
    assert_eq!(state.outcome(false), Err("exit status non-zero".into()));
}

#[test]
fn ignores_empty_claude_success_text() {
    // A success result with an empty (or missing) `result` must not record
    // the "success" subtype as the final message.
    for payload in [
        json!({"type":"result","subtype":"success","is_error":false,"result":""}),
        json!({"type":"result","subtype":"success","is_error":false}),
    ] {
        let mut state = StreamState::new(AgentKind::Claude);
        assert!(state.feed_line(&payload.to_string()).is_empty());
        assert_eq!(state.final_message(), None);
        assert_eq!(state.outcome(true), Ok(()));
    }
}

#[test]
fn rejects_claude_error_result() {
    let mut state = StreamState::new(AgentKind::Claude);
    let events = state.feed_line(
        &json!({"type":"result","subtype":"error_during_execution","is_error":true,
            "session_id":"session-2","errors":["first problem","second problem"]})
        .to_string(),
    );
    assert_eq!(events[0].kind, "error");
    assert_eq!(state.native_id(), Some("session-2"));
    assert_eq!(state.final_message(), None);
    assert_eq!(
        state.outcome(true),
        Err("agent reported error: first problem; second problem".into())
    );
}

#[test]
fn rejects_claude_exit_without_result() {
    let state = StreamState::new(AgentKind::Claude);
    assert_eq!(state.outcome(true), Err("no success event".into()));
    assert_eq!(state.outcome(false), Err("exit status non-zero".into()));
}

#[test]
fn parses_codex_completion_and_thread_id() {
    let mut state = StreamState::new(AgentKind::Codex);
    state.feed_line(&json!({"type":"thread.started","thread_id":"thread-1"}).to_string());
    let events = state.feed_line(
        &json!({"type":"item.completed","item":{
            "id":"item-1","type":"command_execution","command":"pwd",
            "aggregated_output":"/work\n","exit_code":0,"status":"completed"
        }})
        .to_string(),
    );
    assert_eq!(
        (events[0].kind.as_str(), events[0].text.as_str()),
        ("tool", "pwd")
    );
    let events = state.feed_line(
        &json!({"type":"item.completed","item":{"id":"item-2","type":"agent_message","text":"finished"}})
            .to_string(),
    );
    assert_eq!(
        (events[0].kind.as_str(), events[0].text.as_str()),
        ("message", "finished")
    );
    state.feed_line(&json!({"type":"turn.completed"}).to_string());
    assert_eq!(state.native_id(), Some("thread-1"));
    assert_eq!(state.final_message(), Some("finished"));
    assert_eq!(state.outcome(true), Ok(()));
}

#[test]
fn rejects_codex_failed_turn() {
    let mut state = StreamState::new(AgentKind::Codex);
    let events = state.feed_line(
        &json!({"type":"turn.failed","error":{"message":"model unavailable"}}).to_string(),
    );
    assert_eq!(events[0].kind, "error");
    assert_eq!(
        state.outcome(true),
        Err("agent reported error: model unavailable".into())
    );
}

#[test]
fn rejects_codex_error_even_with_completed_turn() {
    let mut state = StreamState::new(AgentKind::Codex);
    state.feed_line(&json!({"type":"error","message":"stream disconnected"}).to_string());
    state.feed_line(&json!({"type":"turn.completed"}).to_string());
    assert_eq!(
        state.outcome(true),
        Err("agent reported error: stream disconnected".into())
    );
}

#[test]
fn reports_non_json_lines_as_info() {
    let mut state = StreamState::new(AgentKind::Codex);
    let events = state.feed_line("not json");
    assert_eq!(
        (events[0].kind.as_str(), events[0].text.as_str()),
        ("info", "not json")
    );
    assert_eq!(state.outcome(true), Err("no success event".into()));
}

#[test]
fn bounds_event_error_and_final_message_on_utf8_boundaries() {
    let long = "가".repeat(4 * 1024);
    let mut state = StreamState::new(AgentKind::Codex);
    let events = state.feed_line(
        &json!({"type":"item.completed","item":{"type":"agent_message","text":long.clone()}})
            .to_string(),
    );
    assert!(events[0].text.len() <= 4 * 1024);
    assert!(state.final_message().unwrap().len() <= 32 * 1024);
    assert!(
        state
            .final_message()
            .unwrap()
            .is_char_boundary(state.final_message().unwrap().len())
    );

    let mut state = StreamState::new(AgentKind::Claude);
    state.feed_line(
        &json!({"type":"result","subtype":"error","is_error":true,"result":long}).to_string(),
    );
    let reason = state.outcome(true).unwrap_err();
    assert!(reason.len() <= 4 * 1024);
    assert!(reason.is_char_boundary(reason.len()));
}

#[test]
fn native_ids_that_look_like_flags_are_not_kept() {
    assert!(valid_native_id("0b8f6f2e-1c3d-4e5f-9a7b-123456789abc"));
    for bad in [
        "",
        "-x",
        "--dangerously-skip-permissions",
        "a b",
        "a/b",
        &"a".repeat(129),
    ] {
        assert!(!valid_native_id(bad), "{bad}");
    }
}

#[test]
fn empty_codex_agent_message_does_not_clear_final_message() {
    let mut state = StreamState::new(AgentKind::Codex);
    state.feed_line(
        &json!({"type":"item.completed","item":{"type":"agent_message","text":"finished"}})
            .to_string(),
    );
    state.feed_line(
        &json!({"type":"item.completed","item":{"type":"agent_message","text":""}}).to_string(),
    );
    state.feed_line(&json!({"type":"turn.completed"}).to_string());
    assert_eq!(state.final_message(), Some("finished"));
    assert_eq!(state.outcome(true), Ok(()));
}

#[test]
fn codex_error_items_before_a_completed_turn_do_not_fail_it() {
    // Event order observed from codex-cli 0.177.3 for a plain "reply ok" turn.
    let mut state = StreamState::new(AgentKind::Codex);
    for line in [
        json!({"type": "thread.started", "thread_id": "01a2797f-0000-0000-0000-000000000000"}),
        json!({"type": "item.completed", "item": {"type": "error", "message": "warning"}}),
        json!({"type": "item.completed", "item": {"type": "error", "message": "warning"}}),
        json!({"type": "turn.started"}),
        json!({"type": "item.completed", "item": {"type": "agent_message", "text": "ok"}}),
        json!({"type": "turn.completed"}),
    ] {
        state.feed_line(&line.to_string());
    }
    assert_eq!(
        state.native_id(),
        Some("01a2797f-0000-0000-0000-000000000000")
    );
    assert_eq!(state.final_message(), Some("ok"));
    assert_eq!(state.outcome(true), Ok(()));
}
