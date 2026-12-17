use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

struct TestState {
    dir: PathBuf,
}

impl TestState {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "scv-call-activity-{tag}-{}-{}",
            std::process::id(),
            NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }
}

impl Drop for TestState {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

const TASK_ID: &str = "t_00000000000000000001";
const RESERVED_BYTES: u64 = 64 * 1024;

fn activity_file(state: &TestState) -> PathBuf {
    let path = activity_path(&state.dir, TASK_ID).unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    path
}

#[test]
fn record_activity_separates_a_truncated_tail_before_appending() {
    let state = TestState::new("truncated");
    let path = activity_file(&state);
    let partial = br#"{"at":"2026-01-01T00:00:00.000000000Z","assistant":"dots","kind":"tool""#;
    fs::write(&path, partial).unwrap();

    record_activity(
        &state.dir,
        TASK_ID,
        "dots",
        ActivityKind::Tool,
        "after truncation",
    )
    .unwrap();

    let bytes = fs::read(&path).unwrap();
    assert_eq!(bytes[partial.len()], b'\n', "separator newline missing");
    let (entries, next) = read_activity_since(&state.dir, TASK_ID, 0).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].text, "after truncation");
    assert_eq!(next, bytes.len());
}

#[test]
fn read_activity_since_resets_when_offset_exceeds_file_len() {
    let state = TestState::new("reset");
    let path = activity_file(&state);
    record_activity(&state.dir, TASK_ID, "dots", ActivityKind::Tool, "first").unwrap();
    record_activity(&state.dir, TASK_ID, "dots", ActivityKind::Tool, "second").unwrap();
    let (_, old_offset) = read_activity_since(&state.dir, TASK_ID, 0).unwrap();

    let fresh = ActivityEntry {
        at: crate::now_rfc3339(),
        assistant: "dots".to_string(),
        kind: ActivityKind::Tool,
        text: "fresh".to_string(),
    };
    let line = format!("{}\n", serde_json::to_string(&fresh).unwrap());
    fs::write(&path, line.as_bytes()).unwrap();
    assert!(old_offset > line.len());

    let (entries, next) = read_activity_since(&state.dir, TASK_ID, old_offset).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].text, "fresh");
    assert_eq!(next, line.len());
}

#[test]
fn read_activity_since_resets_when_log_is_missing_and_recreated() {
    let state = TestState::new("recreated");
    let path = activity_file(&state);
    record_activity(&state.dir, TASK_ID, "dots", ActivityKind::Tool, "old").unwrap();
    let (_, old_offset) = read_activity_since(&state.dir, TASK_ID, 0).unwrap();
    fs::remove_file(&path).unwrap();

    let (missing, next) = read_activity_since(&state.dir, TASK_ID, old_offset).unwrap();
    assert!(missing.is_empty());
    assert_eq!(next, 0);

    record_activity(&state.dir, TASK_ID, "dots", ActivityKind::Tool, "new").unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), old_offset as u64);
    let (entries, next) = read_activity_since(&state.dir, TASK_ID, next).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].text, "new");
    assert!(
        read_activity_since(&state.dir, TASK_ID, next)
            .unwrap()
            .0
            .is_empty()
    );
}

#[test]
fn tool_and_message_stop_before_reserved_result_and_state_space() {
    let state = TestState::new("reserved");
    let path = activity_file(&state);
    let tool_limit = MAX_ACTIVITY_FILE_BYTES - RESERVED_BYTES;
    fs::write(&path, vec![b'\n'; tool_limit as usize]).unwrap();

    let err = record_activity(
        &state.dir,
        TASK_ID,
        "dots",
        ActivityKind::Tool,
        "tool at limit",
    )
    .unwrap_err();
    assert!(err.to_string().contains("limit"), "{err}");
    assert_eq!(fs::metadata(&path).unwrap().len(), tool_limit);

    let err = record_activity(
        &state.dir,
        TASK_ID,
        "dots",
        ActivityKind::Message,
        "message at limit",
    )
    .unwrap_err();
    assert!(err.to_string().contains("limit"), "{err}");
    assert_eq!(fs::metadata(&path).unwrap().len(), tool_limit);

    record_activity(
        &state.dir,
        TASK_ID,
        "dots",
        ActivityKind::State,
        "state in reserve",
    )
    .unwrap();
    let after_state = fs::metadata(&path).unwrap().len();
    assert!(after_state > tool_limit);
    assert!(after_state <= MAX_ACTIVITY_FILE_BYTES);

    record_activity(
        &state.dir,
        TASK_ID,
        "dots",
        ActivityKind::Result,
        "result in reserve",
    )
    .unwrap();
    let after_result = fs::metadata(&path).unwrap().len();
    assert!(after_result > after_state);
    assert!(after_result <= MAX_ACTIVITY_FILE_BYTES);

    let (entries, next) = read_activity_since(&state.dir, TASK_ID, tool_limit as usize).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].kind, ActivityKind::State);
    assert_eq!(entries[1].kind, ActivityKind::Result);
    assert_eq!(next, after_result as usize);
}

#[test]
fn concurrent_appends_never_pass_the_cap() {
    let state = TestState::new("concurrent");
    let path = activity_file(&state);
    let limit = MAX_ACTIVITY_FILE_BYTES - RESERVED_BYTES;
    let sample = ActivityEntry {
        at: now_rfc3339(),
        assistant: "dots".to_string(),
        kind: ActivityKind::Tool,
        text: "x".to_string(),
    };
    let entry_len = serde_json::to_string(&sample).unwrap().len() as u64 + 1;
    for _round in 0..20 {
        // Room for exactly one more entry, not two.
        let filler_len = (limit - entry_len - entry_len / 2) as usize;
        let mut filler = vec![b' '; filler_len - 1];
        filler.push(b'\n');
        fs::write(&path, &filler).unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let dir = state.dir.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    record_activity(&dir, TASK_ID, "dots", ActivityKind::Tool, "x").is_ok()
                })
            })
            .collect();
        let accepted = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|ok| *ok)
            .count();
        let len = fs::metadata(&path).unwrap().len();
        assert_eq!(accepted, 1, "exactly one append fits");
        assert!(
            len <= limit,
            "file grew to {len}, past the {limit}-byte limit"
        );
    }
}
