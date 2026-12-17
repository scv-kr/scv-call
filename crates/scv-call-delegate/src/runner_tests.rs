use super::{
    Control, DelegateError, Delegations, EVENT_LIMIT, EventLog, ReaderActivity, SessionRecord,
    TermSignal, TurnRecord, TurnState, classify, load_record, merge_record_for_persist,
    read_stdout, record_path, save_record, valid_id, wait_readers,
};
use crate::adapter::{AgentEvent, AgentKind};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Regression (flaky corrupt_session_is_isolated_per_task): a reader still
/// handling lines after the child exited, e.g. stuck behind the session
/// lock or a slow fsync, is waited for past the idle limit, so the final
/// `result` frame is not dropped and a successful turn is not Failed.
#[test]
fn wait_readers_waits_for_a_busy_reader_past_the_idle_limit() {
    let activity = std::sync::Arc::new(ReaderActivity::default());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let handle = {
        let activity = std::sync::Arc::clone(&activity);
        let seen = std::sync::Arc::clone(&seen);
        std::thread::spawn(move || {
            let input: &[u8] = b"init\nslow\nresult\n";
            read_stdout(input, |line| {
                activity.track(|| {
                    if line == "slow" {
                        let _ = started_tx.send(());
                        std::thread::sleep(Duration::from_millis(400));
                    }
                    seen.lock().unwrap().push(line.to_string());
                })
            });
        })
    };
    started_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("reader reached the slow line");
    wait_readers(
        vec![handle],
        &activity,
        Duration::from_millis(50),
        Duration::from_secs(60),
        || false,
    );
    assert_eq!(*seen.lock().unwrap(), vec!["init", "slow", "result"]);
}

/// Regression: a cancelled (or timed-out) turn must not keep draining
/// readers that stay busy, e.g. an escaped descendant that keeps writing
/// lines to the inherited stdout pipe. Without the stop check the reset idle
/// deadline kept the turn in Cancelling until the 60 s hard cap, blocking
/// submit_result with delegation_running.
#[test]
fn wait_readers_stops_extending_once_the_turn_is_cancelled() {
    let activity = std::sync::Arc::new(ReaderActivity::default());
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handle = {
        let activity = std::sync::Arc::clone(&activity);
        let stop = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                activity.track(|| std::thread::sleep(Duration::from_millis(5)));
            }
        })
    };
    let started = Instant::now();
    wait_readers(
        vec![handle],
        &activity,
        Duration::from_millis(50),
        Duration::from_secs(20),
        || true,
    );
    let waited = started.elapsed();
    stop.store(true, std::sync::atomic::Ordering::Release);
    assert!(
        waited < Duration::from_secs(10),
        "a cancelled turn waited {waited:?} for a busy reader"
    );
}

/// A reader blocked in `read` on a pipe that stays open (an escaped
/// descendant) is still abandoned after the idle limit.
#[test]
fn wait_readers_abandons_an_idle_reader() {
    let activity = ReaderActivity::default();
    let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        let _ = hold_rx.recv();
    });
    let started = Instant::now();
    wait_readers(
        vec![handle],
        &activity,
        Duration::from_millis(50),
        Duration::from_secs(60),
        || false,
    );
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "idle reader must not hold the turn until the hard limit"
    );
    drop(hold_tx);
}

fn event(n: u64) -> AgentEvent {
    AgentEvent {
        kind: "info".into(),
        text: n.to_string(),
    }
}

fn turn(index: u32, state: TurnState) -> TurnRecord {
    TurnRecord {
        index,
        state,
        reason: None,
        started_at: "2026-12-15T00:00:00.000000000Z".into(),
        finished_at: None,
        pgid: None,
        pgid_start_time: None,
    }
}

fn record(task_id: &str, id: &str, state: TurnState) -> SessionRecord {
    SessionRecord {
        id: id.to_string(),
        task_id: task_id.to_string(),
        agent: AgentKind::Claude,
        model: None,
        native_id: None,
        turns: vec![turn(0, state)],
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "scv-call-delegate-{label}-{}-{nanos}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

#[test]
fn event_log_reports_gap_and_keeps_a_monotonic_cursor() {
    let mut log = EventLog::new();
    for n in 1..=EVENT_LIMIT as u64 {
        log.push(event(n));
    }
    let (events, cursor, gap) = log.read(None);
    assert!(
        !gap,
        "a full ring that has not dropped anything is not a gap"
    );
    assert_eq!(events.len(), EVENT_LIMIT);
    assert_eq!(events.first().map(|(id, _)| *id), Some(1));
    assert_eq!(events.last().map(|(id, _)| *id), Some(EVENT_LIMIT as u64));
    assert_eq!(cursor, EVENT_LIMIT as u64);

    let (again, next, gap) = log.read(Some(cursor));
    assert!(!gap);
    assert!(again.is_empty());
    assert_eq!(next, cursor);

    log.push(event(EVENT_LIMIT as u64 + 1));
    let (events, cursor, gap) = log.read(None);
    assert!(gap, "dropping the oldest event must set gap");
    assert_eq!(events.len(), EVENT_LIMIT);
    assert_eq!(events.first().map(|(id, _)| *id), Some(2));
    assert_eq!(
        events.last().map(|(id, _)| *id),
        Some(EVENT_LIMIT as u64 + 1)
    );
    assert_eq!(cursor, EVENT_LIMIT as u64 + 1);

    let (missed, _, gap) = log.read(Some(0));
    assert!(gap);
    assert_eq!(missed.first().map(|(id, _)| *id), Some(2));

    let (kept, next, gap) = log.read(Some(2));
    assert!(!gap, "a cursor still inside the ring is not a gap");
    assert_eq!(kept.first().map(|(id, _)| *id), Some(3));
    assert_eq!(next, EVENT_LIMIT as u64 + 1);

    log.push(event(EVENT_LIMIT as u64 + 2));
    let (only_new, next, gap) = log.read(Some(cursor));
    assert!(!gap);
    assert_eq!(
        only_new.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![EVENT_LIMIT as u64 + 2]
    );
    assert_eq!(next, EVENT_LIMIT as u64 + 2);
    assert!(next > cursor, "cursors only move forward");
}

#[test]
fn future_cursor_clamps_to_the_real_position_with_gap() {
    let mut log = EventLog::new();
    for n in 1..=10 {
        log.push(event(n));
    }
    // next_seq is 11: a cursor from another session (or the far future)
    // must not pin the read past all later events.
    let (events, next, gap) = log.read(Some(1_000_000));
    assert!(events.is_empty(), "nothing was issued past the clamp");
    assert_eq!(next, 10, "the cursor must name the real position");
    assert!(gap, "a cursor matching nothing is a desync");

    // The returned cursor resumes normally: new events are visible.
    log.push(event(11));
    let (events, next, gap) = log.read(Some(next));
    assert!(!gap);
    assert_eq!(
        events.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![11]
    );
    assert_eq!(next, 11);

    // The boundary itself is not clamped: exactly next_seq - 1 is current.
    let (events, next, gap) = log.read(Some(11));
    assert!(!gap);
    assert!(events.is_empty());
    assert_eq!(next, 11);
}

#[test]
fn valid_id_matches_the_documented_pattern() {
    assert!(valid_id("a"));
    assert!(valid_id("Z"));
    assert!(valid_id("0"));
    assert!(valid_id("task_1"));
    assert!(valid_id("A-b_9"));
    assert!(valid_id(&"a".repeat(64)));
    assert!(!valid_id(""));
    assert!(!valid_id(&"a".repeat(65)));
    assert!(!valid_id("a/b"));
    assert!(!valid_id("a.b"));
    assert!(!valid_id("a b"));
    assert!(!valid_id(".."));
    assert!(!valid_id("."));
    assert!(!valid_id("한글"));
}

#[test]
fn invalid_id_and_oversized_input_are_rejected_before_a_turn_starts() {
    let dir = TempDir::new("reject");
    let store = Delegations::open(&dir.0).expect("open");
    let err = store
        .start("../x", &dir.0, AgentKind::Claude, None, &[], "go")
        .expect_err("slash is not an id");
    assert!(
        matches!(err, DelegateError::Other(ref message) if message.to_string().contains("invalid id")),
        "{err:?}"
    );
    let err = store
        .start(
            "task",
            &dir.0,
            AgentKind::Codex,
            None,
            &[],
            &"x".repeat(256 * 1024 + 1),
        )
        .expect_err("over the input limit");
    assert!(matches!(err, DelegateError::TooLarge), "{err:?}");
    assert!(
        fs::read_dir(dir.0.join("delegations"))
            .expect("delegations dir")
            .next()
            .is_none(),
        "a rejected start must not write a session"
    );
}

/// A malformed session id names no session; it is a caller error
/// (`UnknownSession`), not `Other`, which the server reports as internal.
#[test]
fn malformed_session_id_is_unknown_session() {
    let dir = TempDir::new("bad-session");
    let store = Delegations::open(&dir.0).expect("open");
    let long = "a".repeat(65);
    for bad in ["a.b", "../x", "", long.as_str()] {
        let err = store.read("task", bad, None).expect_err("read");
        assert!(
            matches!(err, DelegateError::UnknownSession),
            "{bad}: {err:?}"
        );
        let err = store.cancel("task", bad).expect_err("cancel");
        assert!(
            matches!(err, DelegateError::UnknownSession),
            "{bad}: {err:?}"
        );
        let err = store
            .send("task", bad, &dir.0, &[], "go")
            .expect_err("send");
        assert!(
            matches!(err, DelegateError::UnknownSession),
            "{bad}: {err:?}"
        );
    }
}

#[test]
fn save_record_is_owner_only_and_open_marks_active_turns_lost() {
    let dir = TempDir::new("lost");
    let delegations = dir.0.join("delegations");
    let running = record("task1", "running-turn", TurnState::Running);
    let cancelling = record("task1", "cancelling-turn", TurnState::Cancelling);
    let completed = record("task1", "completed-turn", TurnState::Completed);
    save_record(&delegations, &running).expect("save running");
    save_record(&delegations, &cancelling).expect("save cancelling");
    save_record(&delegations, &completed).expect("save completed");

    let completed_path = record_path(&delegations, "task1", "completed-turn");
    let completed_bytes = fs::read(&completed_path).expect("read completed");
    #[cfg(unix)]
    {
        assert_eq!(mode(&delegations), 0o700, "delegations dir is owner-only");
        assert_eq!(
            mode(&delegations.join("task1")),
            0o700,
            "task dir is owner-only"
        );
        assert_eq!(
            mode(&record_path(&delegations, "task1", "running-turn")),
            0o600,
            "session file is owner-only"
        );
    }
    let leftovers: Vec<_> = fs::read_dir(delegations.join("task1"))
        .expect("task dir")
        .map(|entry| entry.expect("entry").file_name())
        .filter(|name| {
            name.to_str()
                .is_some_and(|name| name.contains(".tmp") || name.starts_with('.'))
        })
        .collect();
    assert!(leftovers.is_empty(), "atomic save left {leftovers:?}");

    let store = Delegations::open(&dir.0).expect("open");
    let mut sessions = store.sessions("task1").expect("sessions");
    sessions.sort_by(|left, right| left.id.cmp(&right.id));
    assert_eq!(sessions.len(), 3);
    assert!(!store.any_running("task1"));

    let loaded = |id: &str| {
        let bytes = fs::read(record_path(&delegations, "task1", id)).expect("reread");
        serde_json::from_slice::<SessionRecord>(&bytes).expect("parse")
    };
    let running = loaded("running-turn");
    assert_eq!(running.turns[0].state, TurnState::Lost);
    assert_eq!(running.turns[0].reason.as_deref(), Some("lost"));
    assert!(running.turns[0].finished_at.is_some());
    let cancelling = loaded("cancelling-turn");
    assert_eq!(cancelling.turns[0].state, TurnState::Lost);
    assert!(cancelling.turns[0].finished_at.is_some());
    assert_eq!(
        fs::read(&completed_path).expect("completed bytes"),
        completed_bytes,
        "a finished turn must not be rewritten"
    );
    assert_eq!(
        store
            .read("task1", "running-turn", None)
            .expect("read lost")
            .state,
        TurnState::Lost
    );
    #[cfg(unix)]
    assert_eq!(
        mode(&record_path(&delegations, "task1", "running-turn")),
        0o600
    );
}

#[test]
fn open_marks_active_turn_lost_when_stored_ids_differ_from_path() {
    let dir = TempDir::new("lost-mismatched-ids");
    let delegations = dir.0.join("delegations");
    let mismatched = record("elsewhere", "other-session", TurnState::Running);
    let path = record_path(&delegations, "task1", "session1");
    fs::create_dir_all(path.parent().expect("parent")).expect("task dir");
    fs::write(&path, serde_json::to_vec(&mismatched).expect("serialize")).expect("write record");

    let store = Delegations::open(&dir.0).expect("open");
    assert!(
        !store.any_running("task1"),
        "an active turn on disk must not block the task forever"
    );
    let sessions = store.sessions("task1").expect("sessions");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].task_id, "task1");
    assert_eq!(sessions[0].id, "session1");
    assert_eq!(sessions[0].turns[0].state, TurnState::Lost);
    let saved: SessionRecord =
        serde_json::from_slice(&fs::read(&path).expect("reread")).expect("parse saved");
    assert_eq!(saved.task_id, "task1");
    assert_eq!(saved.id, "session1");
    assert_eq!(saved.turns[0].state, TurnState::Lost);
}

#[test]
fn merge_prefers_disk_terminal_state_over_memory_running() {
    for disk_state in [
        TurnState::Completed,
        TurnState::Failed,
        TurnState::Cancelled,
        TurnState::Lost,
    ] {
        let memory = record("task1", "s1", TurnState::Running);
        let mut disk = record("task1", "s1", disk_state);
        disk.turns[0].reason = Some("disk reason".into());
        disk.turns[0].finished_at = Some("2026-12-15T00:00:01.000000000Z".into());

        let merged = merge_record_for_persist(&memory, Some(&disk));
        assert_eq!(
            merged.turns[0].state, disk_state,
            "disk {disk_state:?} must not be reverted to Running"
        );
        assert_eq!(merged.turns[0].reason.as_deref(), Some("disk reason"));
    }
}

#[test]
fn merge_prefers_disk_cancelling_over_memory_running_but_keeps_memory_terminal() {
    let memory = record("task1", "s1", TurnState::Running);
    let disk = record("task1", "s1", TurnState::Cancelling);
    let merged = merge_record_for_persist(&memory, Some(&disk));
    assert_eq!(merged.turns[0].state, TurnState::Cancelling);

    // A turn this process finished stays finished even when the disk still
    // shows the cancel that was in flight (finish() already resolved it).
    let memory = record("task1", "s1", TurnState::Completed);
    let merged = merge_record_for_persist(&memory, Some(&disk));
    assert_eq!(merged.turns[0].state, TurnState::Completed);
}

#[test]
fn merge_keeps_owner_observed_completed_over_disk_cancelled_or_lost() {
    // Cancellation only overwrites success when it actually signalled a
    // live process (see TurnLaunch::finish): a Completed the owner watched
    // must survive a racy disk Cancelled/Lost.
    for disk_state in [TurnState::Cancelled, TurnState::Lost] {
        let memory = record("task1", "s1", TurnState::Completed);
        let mut disk = record("task1", "s1", disk_state);
        disk.turns[0].reason = Some("disk reason".into());
        let merged = merge_record_for_persist(&memory, Some(&disk));
        assert_eq!(
            merged.turns[0].state,
            TurnState::Completed,
            "memory Completed must beat disk {disk_state:?}"
        );
        assert_eq!(merged.turns[0].reason, None);
    }
    // The exception is narrow: a disk failure still stands, and an active
    // memory turn still loses to disk terminal states.
    let memory = record("task1", "s1", TurnState::Completed);
    let disk = record("task1", "s1", TurnState::Failed);
    let merged = merge_record_for_persist(&memory, Some(&disk));
    assert_eq!(merged.turns[0].state, TurnState::Failed);
}

/// `finish` with an owner-observed `Completed` overwrites a disk
/// `Cancelled`/`Lost` written while the process was already gone, instead
/// of dropping the success into `sync_only`. Any other owner state still
/// defers to the disk verdict.
#[test]
fn finish_keeps_owner_observed_completed_over_disk_cancelled_or_lost() {
    use super::{Inner, LiveSession, TurnLaunch};
    for disk_state in [TurnState::Cancelled, TurnState::Lost] {
        let tmp = TempDir::new("finish-wins");
        let dir = tmp.0.join("delegations");
        let mut disk_record = record("task1", "s1", disk_state);
        disk_record.turns[0].reason = Some("disk reason".into());
        super::save_record(&dir, &disk_record).expect("write disk record");

        let control = std::sync::Arc::new(Control::new());
        let inner = std::sync::Arc::new(Inner {
            dir: dir.clone(),
            sessions: std::sync::Mutex::new(std::collections::HashMap::new()),
            io: std::sync::Mutex::new(()),
            overrides: std::sync::Mutex::new(Vec::new()),
        });
        let key = ("task1".to_string(), "s1".to_string());
        inner.sessions.lock().unwrap().insert(
            key.clone(),
            LiveSession {
                record: record("task1", "s1", TurnState::Running),
                events: EventLog::new(),
                final_message: None,
                control: Some(std::sync::Arc::clone(&control)),
            },
        );
        let launch = TurnLaunch {
            inner: std::sync::Arc::clone(&inner),
            key: key.clone(),
            turn_index: 0,
            workspace: PathBuf::from("/tmp"),
            env_pass: Vec::new(),
            prompt: String::new(),
            control,
            started: Instant::now(),
        };
        launch.finish(TurnState::Completed, None, Some("done".into()), true);

        let sessions = inner.sessions.lock().unwrap();
        let live = sessions.get(&key).expect("live session");
        assert_eq!(
            live.record.turns[0].state,
            TurnState::Completed,
            "owner-observed success must survive disk {disk_state:?}"
        );
        assert_eq!(live.final_message.as_deref(), Some("done"));
        drop(sessions);
        let stored = load_record(&dir, "task1", "s1")
            .expect("read back")
            .expect("record present");
        assert_eq!(stored.turns[0].state, TurnState::Completed);
    }

    // A non-success owner state still defers to the disk verdict.
    let tmp = TempDir::new("finish-defers");
    let dir = tmp.0.join("delegations");
    let disk_record = record("task1", "s1", TurnState::Cancelled);
    super::save_record(&dir, &disk_record).expect("write disk record");
    let control = std::sync::Arc::new(Control::new());
    let inner = std::sync::Arc::new(Inner {
        dir: dir.clone(),
        sessions: std::sync::Mutex::new(std::collections::HashMap::new()),
        io: std::sync::Mutex::new(()),
        overrides: std::sync::Mutex::new(Vec::new()),
    });
    let key = ("task1".to_string(), "s1".to_string());
    inner.sessions.lock().unwrap().insert(
        key.clone(),
        LiveSession {
            record: record("task1", "s1", TurnState::Running),
            events: EventLog::new(),
            final_message: None,
            control: Some(std::sync::Arc::clone(&control)),
        },
    );
    let launch = TurnLaunch {
        inner: std::sync::Arc::clone(&inner),
        key: key.clone(),
        turn_index: 0,
        workspace: PathBuf::from("/tmp"),
        env_pass: Vec::new(),
        prompt: String::new(),
        control,
        started: Instant::now(),
    };
    launch.finish(TurnState::Failed, Some("boom".into()), None, true);
    let sessions = inner.sessions.lock().unwrap();
    let live = sessions.get(&key).expect("live session");
    assert_eq!(live.record.turns[0].state, TurnState::Cancelled);
}

#[test]
fn merge_keeps_memory_progress_and_preserves_unknown_turns() {
    let mut memory = record("task1", "s1", TurnState::Completed);
    memory.native_id = Some("native-1".into());
    memory.turns.push(turn(1, TurnState::Running));
    let mut disk = record("task1", "s1", TurnState::Running);
    disk.native_id = Some("native-disk".into());
    disk.turns.push(turn(2, TurnState::Cancelled));

    let merged = merge_record_for_persist(&memory, Some(&disk));
    // Normal progress and learned ids come from memory ...
    assert_eq!(merged.turns[0].state, TurnState::Completed);
    assert_eq!(merged.native_id.as_deref(), Some("native-1"));
    // ... while turns only the disk knows are preserved, in index order.
    assert_eq!(merged.turns.len(), 3);
    assert_eq!(merged.turns[2].index, 2);
    assert_eq!(merged.turns[2].state, TurnState::Cancelled);
}

#[test]
fn read_does_not_publish_final_message_for_failed_turn() {
    use super::LiveSession;
    let dir = TempDir::new("read-final");
    let store = Delegations::open(&dir.0).expect("open");
    store.inner.sessions.lock().unwrap().insert(
        ("task1".to_string(), "s1".to_string()),
        LiveSession {
            record: record("task1", "s1", TurnState::Failed),
            events: EventLog::new(),
            final_message: Some("partial answer".into()),
            control: None,
        },
    );
    let read = store.read("task1", "s1", None).expect("read");
    assert_eq!(read.state, TurnState::Failed);
    assert_eq!(read.final_message, None);
}

#[cfg(unix)]
#[test]
fn cancel_task_turns_marks_already_gone_group_cancelled_not_lost() {
    use std::os::unix::process::CommandExt;

    let dir = TempDir::new("cancel-gone");
    let delegations = dir.0.join("delegations");
    let mut child = std::process::Command::new("/bin/true")
        .process_group(0)
        .spawn()
        .expect("spawn true");
    let pgid = child.id();
    child.wait().expect("wait true");

    let mut stored = record("task1", "s1", TurnState::Running);
    stored.turns[0].pgid = Some(pgid);
    stored.turns[0].pgid_start_time = Some(1);
    save_record(&delegations, &stored).expect("save");

    let outcome = super::cancel_task_turns(&dir.0, "task1").expect("cancel");
    assert_eq!(outcome.stopped, 1);
    assert_eq!(outcome.unverified, 0);
    let reloaded = load_record(&delegations, "task1", "s1")
        .expect("reload")
        .expect("record present");
    assert_eq!(reloaded.turns[0].state, TurnState::Cancelled);
}

#[test]
fn merge_without_disk_returns_memory_unchanged() {
    let memory = record("task1", "s1", TurnState::Running);
    let merged = merge_record_for_persist(&memory, None);
    assert_eq!(
        serde_json::to_value(&merged).expect("serialize"),
        serde_json::to_value(&memory).expect("serialize")
    );
}

#[test]
fn load_record_distinguishes_absent_from_corrupt() {
    let dir = TempDir::new("load-record");
    let delegations = dir.0.join("delegations");
    assert!(
        load_record(&delegations, "task1", "missing")
            .unwrap()
            .is_none()
    );

    let task_dir = delegations.join("task1");
    fs::create_dir_all(&task_dir).expect("create task dir");
    fs::write(task_dir.join("broken.json"), b"{not json").expect("write corrupt record");
    assert!(
        load_record(&delegations, "task1", "broken").is_err(),
        "a corrupt record must not read as absent"
    );
}

#[test]
fn classify_reports_cancel_signal_failures() {
    assert_eq!(
        classify(
            false,
            true,
            Err("exit status non-zero".into()),
            "",
            Some("SIGKILL failed: EPERM"),
        ),
        (
            TurnState::Cancelled,
            Some("SIGKILL failed: EPERM".to_string())
        )
    );
    let (state, reason) = classify(
        true,
        false,
        Err("no success event".into()),
        "",
        Some("SIGKILL failed: EPERM"),
    );
    assert_eq!(state, TurnState::Failed);
    assert_eq!(reason.as_deref(), Some("time limit; SIGKILL failed: EPERM"));
}

#[test]
fn control_combines_signal_failure_reasons() {
    let control = Control::new();
    control.record_signal_error(TermSignal::Term, "EPERM".into());
    control.record_signal_error(TermSignal::Kill, "EPERM".into());
    assert_eq!(
        control.signal_error().as_deref(),
        Some("SIGTERM failed: EPERM; SIGKILL failed: EPERM")
    );
}

#[cfg(unix)]
fn agent_group_alive(pgid: u32) -> bool {
    use nix::{errno::Errno, sys::signal::killpg, unistd::Pid};
    !matches!(killpg(Pid::from_raw(pgid as i32), None), Err(Errno::ESRCH))
}

#[cfg(unix)]
#[test]
fn reader_spawn_failure_kills_agent_and_fails_turn() {
    struct ForceFailure;
    impl Drop for ForceFailure {
        fn drop(&mut self) {
            super::FAIL_THREAD_SPAWN.store(false, Ordering::Release);
        }
    }

    let temp = TempDir::new("spawn-failure");
    let state = temp.0.join("state");
    let workspace = temp.0.join("work");
    fs::create_dir_all(&state).expect("create state");
    fs::create_dir_all(&workspace).expect("create workspace");
    let script = temp.0.join("fake.sh");
    let marker = workspace.join("survived");
    let pid_file = workspace.join("agent.pid");
    // The agent records its pid (which is also its process group id) and then
    // stays alive far longer than any scheduling delay, so the `survived`
    // marker only appears if the agent was not killed.
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho $$ > {}\n/bin/sleep 120\ntouch {}\n",
            pid_file.display(),
            marker.display()
        ),
    )
    .expect("write fake script");
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod script");

    let d = Delegations::open(&state)
        .expect("open delegations")
        .with_program_override(
            AgentKind::Claude,
            vec!["sh".to_owned(), script.to_string_lossy().into_owned()],
        );
    let _forced = ForceFailure;
    super::FAIL_THREAD_SPAWN.store(true, Ordering::Release);
    let record = d
        .start(
            "task-spawn-failure",
            &workspace,
            AgentKind::Claude,
            None,
            &[],
            "go",
        )
        .expect("start turn");
    let start = Instant::now();
    let read = loop {
        let read = d
            .read("task-spawn-failure", &record.id, None)
            .expect("read turn");
        if read.state == TurnState::Failed {
            break read;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "turn did not fail: {:?}",
            read.state
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    drop(_forced);
    let stored = d
        .sessions("task-spawn-failure")
        .expect("list sessions")
        .into_iter()
        .next()
        .expect("session record");
    let reason = stored
        .turns
        .last()
        .and_then(|turn| turn.reason.clone())
        .unwrap_or_default();
    assert!(
        reason.contains("could not start stderr reader"),
        "failure reason: {reason}"
    );
    assert!(read.final_message.is_none());
    // Wait on the real condition: the agent and its whole process group are
    // gone. If the turn failed before the agent recorded its pid, the agent
    // was killed before it could start working.
    if let Ok(text) = fs::read_to_string(&pid_file) {
        let pid: u32 = text.trim().parse().expect("agent pid");
        let start = Instant::now();
        while agent_group_alive(pid) {
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "agent child survived the spawn failure"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(!marker.exists(), "agent child survived the spawn failure");
}
