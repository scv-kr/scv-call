//! Regression: a later stream frame must not replace the native session id
//! already learned in this turn. Overwriting it would resume the wrong
//! session next turn, and alternating ids forced a disk persist per line.

use scv_call_delegate::adapter::{AgentKind, StreamState};

#[test]
fn later_frames_do_not_replace_the_native_id() {
    let mut claude = StreamState::new(AgentKind::Claude);
    claude.feed_line(r#"{"type":"system","subtype":"init","session_id":"session-1"}"#);
    claude.feed_line(r#"{"type":"system","subtype":"init","session_id":"session-2"}"#);
    claude.feed_line(
        r#"{"type":"result","subtype":"success","is_error":false,"session_id":"session-3","result":"done"}"#,
    );
    assert_eq!(claude.native_id(), Some("session-1"));

    let mut codex = StreamState::new(AgentKind::Codex);
    codex.feed_line(r#"{"type":"thread.started","thread_id":"thread-1"}"#);
    codex.feed_line(r#"{"type":"thread.started","thread_id":"thread-2"}"#);
    assert_eq!(codex.native_id(), Some("thread-1"));
}
