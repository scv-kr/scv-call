//! Event cursors and the 2000-event ring with `gap` (item 10).
//!
//! Pinned contract: at most 2000 events are kept per session in memory
//! (older ones dropped with `gap`); `read` returns events after `cursor`,
//! `next_cursor`, `gap`, the turn state and the final message.

mod common;

use common::{
    fresh_paths, many_events_script, open_delegations, start_turn, wait_turn, write_script,
};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::TurnState;

/// After 2100 message events, the first read returns the newest 2000 with
/// `gap` set; reading from the returned cursor continues without a gap.
#[test]
fn read_cursor_and_gap_over_ring() {
    let paths = fresh_paths("read");
    let script = write_script(&paths, "fake-many.sh", &many_events_script(2100));
    let d = open_delegations(&paths, AgentKind::Claude, &script);

    let record = start_turn(&d, "task-read", &paths.workspace, AgentKind::Claude, "go");
    let session = record.id.clone();
    let done = wait_turn(&d, "task-read", &session, TurnState::Completed);
    assert_eq!(done.final_message.as_deref(), Some("many done"));

    let first = d
        .read("task-read", &session, None)
        .expect("read from start");
    assert_eq!(first.state, TurnState::Completed);
    assert!(first.gap, "oldest events were dropped");
    assert_eq!(first.events.len(), 2000, "ring keeps at most 2000");
    for pair in first.events.windows(2) {
        assert_eq!(pair[1].0, pair[0].0 + 1, "cursors are consecutive");
    }
    assert!(first.next_cursor > 2000, "cursor counts every event");

    let tail = d
        .read("task-read", &session, Some(first.next_cursor - 3))
        .expect("read tail");
    assert!(!tail.gap, "nothing dropped inside the window");
    assert_eq!(tail.events.len(), 3);
    assert_eq!(tail.next_cursor, first.next_cursor);
    assert_eq!(tail.events[2].0, tail.next_cursor);
}
