mod common;

use std::time::Duration;

use common::{
    NATIVE_CLAUDE, RECORD_PREAMBLE, claude_nonzero_script, fresh_paths, open_delegations,
    start_turn, wait_turn, write_script,
};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::TurnState;

#[test]
fn large_result_line_parses_and_is_truncated_by_adapter() {
    let paths = fresh_paths("stream-large-result");
    let body = format!(
        r#"{RECORD_PREAMBLE}long=$(/usr/bin/head -c 100000 /dev/zero | /usr/bin/tr '\000' a)
printf '{{"type":"system","subtype":"init","session_id":"{NATIVE_CLAUDE}"}}\n'
printf '{{"type":"result","subtype":"success","is_error":false,"result":"%s"}}\n' "$long"
"#
    );
    let script = write_script(&paths, "fake-large-result.sh", &body);
    let d = open_delegations(&paths, AgentKind::Claude, &script);
    let record = start_turn(
        &d,
        "task-large-result",
        &paths.workspace,
        AgentKind::Claude,
        "go",
    );
    let read = wait_turn(&d, "task-large-result", &record.id, TurnState::Completed);
    let final_message = read.final_message.expect("final message");
    assert_eq!(final_message.len(), 32 * 1024);
    assert!(final_message.bytes().all(|byte| byte == b'a'));
}

#[test]
fn oversized_line_emits_single_info_event_and_later_lines_parse() {
    let paths = fresh_paths("stream-oversized-line");
    let body = format!(
        r#"{RECORD_PREAMBLE}/usr/bin/head -c 1100000 /dev/zero | /usr/bin/tr '\000' x
echo
echo '{{"type":"system","subtype":"init","session_id":"{NATIVE_CLAUDE}"}}'
echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"after"}}]}}}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"done"}}'
"#
    );
    let script = write_script(&paths, "fake-oversized.sh", &body);
    let d = open_delegations(&paths, AgentKind::Claude, &script);
    let record = start_turn(
        &d,
        "task-oversized",
        &paths.workspace,
        AgentKind::Claude,
        "go",
    );
    let read = wait_turn(&d, "task-oversized", &record.id, TurnState::Completed);
    assert_eq!(read.final_message.as_deref(), Some("done"));
    let infos: Vec<_> = read
        .events
        .iter()
        .filter(|(_, event)| event.kind == "info")
        .collect();
    assert_eq!(infos.len(), 1, "events: {:?}", read.events);
    assert!(
        infos[0].1.text.contains("discarded"),
        "info event: {:?}",
        infos[0]
    );
    assert!(
        read.events
            .iter()
            .any(|(_, event)| event.kind == "message" && event.text == "after"),
        "events: {:?}",
        read.events
    );
}

#[test]
fn group_child_is_killed_before_reading_remaining_output() {
    let paths = fresh_paths("stream-group-order");
    let body = format!(
        r#"{RECORD_PREAMBLE}( /bin/sleep 0.2; echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"from-background"}}]}}}}' ) &
echo '{{"type":"system","subtype":"init","session_id":"{NATIVE_CLAUDE}"}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"foreground"}}'
"#
    );
    let script = write_script(&paths, "fake-group-order.sh", &body);
    let d = open_delegations(&paths, AgentKind::Claude, &script);
    let record = start_turn(
        &d,
        "task-group-order",
        &paths.workspace,
        AgentKind::Claude,
        "go",
    );
    let read = wait_turn(&d, "task-group-order", &record.id, TurnState::Completed);
    assert_eq!(read.final_message.as_deref(), Some("foreground"));
    assert!(
        !read
            .events
            .iter()
            .any(|(_, event)| event.text.contains("from-background")),
        "background output was read before the group kill: {:?}",
        read.events
    );
}

#[test]
fn late_events_after_terminal_are_ignored() {
    let paths = fresh_paths("stream-late-after-terminal");
    write_script(
        &paths,
        "late.sh",
        r#"/bin/sleep 5
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"late-after-terminal"}]}}'
"#,
    );
    let body = format!(
        r#"{RECORD_PREAMBLE}/usr/bin/setsid /bin/sh "$DIR/late.sh" &
echo '{{"type":"system","subtype":"init","session_id":"{NATIVE_CLAUDE}"}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"done"}}'
"#
    );
    let script = write_script(&paths, "fake-late-after-terminal.sh", &body);
    let d = open_delegations(&paths, AgentKind::Claude, &script);
    let record = start_turn(&d, "task-late", &paths.workspace, AgentKind::Claude, "go");
    let first = wait_turn(&d, "task-late", &record.id, TurnState::Completed);
    assert_eq!(first.final_message.as_deref(), Some("done"));
    std::thread::sleep(Duration::from_millis(3500));
    let after = d
        .read("task-late", &record.id, None)
        .expect("read after terminal");
    assert_eq!(after.state, TurnState::Completed);
    assert!(
        !after
            .events
            .iter()
            .any(|(_, event)| event.text.contains("late-after-terminal")),
        "late event was accepted after terminal: {:?}",
        after.events
    );
}

#[test]
fn failed_turn_does_not_expose_final_message() {
    let paths = fresh_paths("stream-failed-final");
    let script = write_script(&paths, "fake-failed-final.sh", &claude_nonzero_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);
    let record = start_turn(
        &d,
        "task-failed-final",
        &paths.workspace,
        AgentKind::Claude,
        "go",
    );
    let read = wait_turn(&d, "task-failed-final", &record.id, TurnState::Failed);
    assert!(
        read.final_message.is_none(),
        "failed turn exposed final message: {:?}",
        read.final_message
    );
}
