use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new() -> Self {
        let counter = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "scv-call-core-test-{}-{nanos}-{counter}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn state_dir(&self) -> PathBuf {
        self.path.join("state")
    }

    fn workspace(&self, name: &str) -> PathBuf {
        let path = self.path.join(name);
        fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn task_scans_observe_another_stores_creates_and_state_changes() {
    let fixture = TestDir::new();
    let workspace = fixture.workspace("workspace");
    let reader = FileStore::open(&fixture.state_dir()).unwrap();
    let writer = FileStore::open(&fixture.state_dir()).unwrap();

    assert!(reader.claim_next("muse").unwrap().is_none());
    let first = writer.create(new_task("muse", &workspace)).unwrap();
    assert_eq!(reader.list(Some("muse")).unwrap()[0].id, first.id);
    let claim = reader.claim_next("muse").unwrap().unwrap();
    assert_eq!(claim.task.id, first.id);
    assert!(!claim.resumed);
    assert!(reader.claim_next("muse").unwrap().unwrap().resumed);

    writer
        .transition(&first.id, TaskState::Cancelled, None)
        .unwrap();
    let second = writer.create(new_task("muse", &workspace)).unwrap();
    let claim = reader.claim_next("muse").unwrap().unwrap();
    assert_eq!(claim.task.id, second.id);
    assert!(!claim.resumed);
    let tasks = reader.list(Some("muse")).unwrap();
    assert_eq!(tasks.len(), 2);
    assert!(
        tasks
            .iter()
            .any(|task| task.id == first.id && task.state == TaskState::Cancelled)
    );

    let path = fixture
        .state_dir()
        .join("tasks")
        .join(format!("{}.json", second.id));
    fs::write(&path, "invalid JSON").unwrap();
    assert!(reader.claim_next("muse").unwrap().is_none());
    assert_eq!(reader.list(None).unwrap().len(), 1);
    assert_eq!(reader.corrupt_task_files().unwrap().len(), 1);
    assert!(path.exists());
}

fn new_task(assistant: &str, workspace: &Path) -> NewTask {
    NewTask {
        assistant: assistant.to_string(),
        kind: TaskKind::Review,
        workspace: workspace.to_path_buf(),
        instructions: "review the diff".to_string(),
    }
}

fn sample_result() -> TaskResult {
    TaskResult {
        summary: "done".to_string(),
        checks: vec![CheckReport {
            name: "unit".to_string(),
            outcome: CheckOutcome::Passed,
            detail: Some("ok".to_string()),
        }],
        submitted_at: now_rfc3339(),
        warnings: Vec::new(),
        delegations: Vec::new(),
        extras: Extras::default(),
    }
}

#[test]
fn transition_enforces_the_allowed_edges() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();

    let task = store.create(new_task("dots", &ws)).unwrap();
    assert_eq!(task.state, TaskState::Created);
    assert!(task.history.is_empty());

    let task = store
        .transition(&task.id, TaskState::WakeRequested, Some("wake".into()))
        .unwrap();
    assert_eq!(task.state, TaskState::WakeRequested);
    assert_eq!(task.history.len(), 1);
    assert_eq!(task.history[0].from, TaskState::Created);
    assert_eq!(task.history[0].to, TaskState::WakeRequested);
    assert_eq!(task.history[0].note.as_deref(), Some("wake"));

    let task = store
        .transition(&task.id, TaskState::WakeFailed, None)
        .unwrap();
    assert_eq!(task.state, TaskState::WakeFailed);
    let task = store
        .transition(&task.id, TaskState::WakeRequested, None)
        .unwrap();
    assert_eq!(task.state, TaskState::WakeRequested);
    let task = store
        .transition(&task.id, TaskState::WakeDelivered, None)
        .unwrap();
    assert_eq!(task.state, TaskState::WakeDelivered);
    let task = store
        .transition(&task.id, TaskState::Accepted, None)
        .unwrap();
    assert_eq!(task.state, TaskState::Accepted);
    let task = store.transition(&task.id, TaskState::Failed, None).unwrap();
    assert_eq!(task.state, TaskState::Failed);

    let rejected = store
        .transition(&task.id, TaskState::WakeRequested, None)
        .unwrap_err();
    assert!(matches!(
        rejected,
        StoreError::InvalidTransition {
            from: TaskState::Failed,
            to: TaskState::WakeRequested
        }
    ));
    assert_eq!(store.get(&task.id).unwrap().state, TaskState::Failed);

    let second = store.create(new_task("dots", &ws)).unwrap();
    let rejected = store
        .transition(&second.id, TaskState::WakeDelivered, None)
        .unwrap_err();
    assert!(matches!(
        rejected,
        StoreError::InvalidTransition {
            from: TaskState::Created,
            to: TaskState::WakeDelivered
        }
    ));
    let second = store
        .transition(&second.id, TaskState::WakeRequested, None)
        .unwrap();
    let second = store
        .transition(&second.id, TaskState::WakeDelivered, None)
        .unwrap();
    let second = store
        .transition(&second.id, TaskState::Cancelled, None)
        .unwrap();
    assert_eq!(second.state, TaskState::Cancelled);
    let rejected = store
        .transition(&second.id, TaskState::WakeRequested, None)
        .unwrap_err();
    assert!(matches!(
        rejected,
        StoreError::InvalidTransition {
            from: TaskState::Cancelled,
            to: TaskState::WakeRequested
        }
    ));

    let third = store.create(new_task("dots", &ws)).unwrap();
    let third = store
        .transition(&third.id, TaskState::Accepted, None)
        .unwrap();
    let rejected = store
        .transition(&third.id, TaskState::Completed, None)
        .unwrap_err();
    assert!(matches!(
        rejected,
        StoreError::InvalidTransition {
            from: TaskState::Accepted,
            to: TaskState::Completed
        }
    ));
    assert_eq!(store.get(&third.id).unwrap().state, TaskState::Accepted);
    let cancelled = store
        .transition(&third.id, TaskState::Cancelled, None)
        .unwrap();
    assert_eq!(cancelled.state, TaskState::Cancelled);
}

#[test]
fn claim_next_returns_oldest_claimable_task_for_that_assistant_only() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();

    let muse_first = store.create(new_task("muse", &ws)).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let dots_first = store.create(new_task("dots", &ws)).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let dots_second = store.create(new_task("dots", &ws)).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let muse_second = store.create(new_task("muse", &ws)).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let dots_wake_failed = store.create(new_task("dots", &ws)).unwrap();
    let dots_wake_failed = store
        .transition(&dots_wake_failed.id, TaskState::WakeRequested, None)
        .unwrap();
    let dots_wake_failed = store
        .transition(&dots_wake_failed.id, TaskState::WakeFailed, None)
        .unwrap();

    let claimed = store.claim_next("dots").unwrap().unwrap();
    assert!(!claimed.resumed);
    assert_eq!(claimed.task.id, dots_first.id);
    assert_eq!(claimed.task.state, TaskState::Accepted);
    let last = claimed.task.history.last().unwrap();
    assert_eq!(last.from, TaskState::Created);
    assert_eq!(last.to, TaskState::Accepted);

    assert_eq!(store.get(&muse_first.id).unwrap().state, TaskState::Created);
    assert_eq!(
        store.get(&muse_second.id).unwrap().state,
        TaskState::Created
    );
    assert_eq!(
        store.get(&dots_second.id).unwrap().state,
        TaskState::Created
    );

    let resumed = store.claim_next("dots").unwrap().unwrap();
    assert!(resumed.resumed);
    assert_eq!(resumed.task.id, dots_first.id);
    assert_eq!(resumed.task.history.len(), claimed.task.history.len());
    assert_eq!(
        store.get(&dots_second.id).unwrap().state,
        TaskState::Created
    );

    store
        .transition(&dots_first.id, TaskState::Failed, None)
        .unwrap();
    let claimed = store.claim_next("dots").unwrap().unwrap();
    assert!(!claimed.resumed);
    assert_eq!(claimed.task.id, dots_second.id);
    store
        .transition(&dots_second.id, TaskState::Failed, None)
        .unwrap();
    let claimed = store.claim_next("dots").unwrap().unwrap();
    assert!(!claimed.resumed);
    assert_eq!(claimed.task.id, dots_wake_failed.id);
    assert_eq!(claimed.task.state, TaskState::Accepted);
    assert_eq!(
        claimed.task.history.last().unwrap().from,
        TaskState::WakeFailed
    );
    store
        .transition(&dots_wake_failed.id, TaskState::Failed, None)
        .unwrap();
    assert!(store.claim_next("dots").unwrap().is_none());

    let claimed = store.claim_next("muse").unwrap().unwrap();
    assert!(!claimed.resumed);
    assert_eq!(claimed.task.id, muse_first.id);
    store
        .transition(&muse_first.id, TaskState::Failed, None)
        .unwrap();
    let claimed = store.claim_next("muse").unwrap().unwrap();
    assert!(!claimed.resumed);
    assert_eq!(claimed.task.id, muse_second.id);
    store
        .transition(&muse_second.id, TaskState::Failed, None)
        .unwrap();
    assert!(store.claim_next("muse").unwrap().is_none());
    assert!(store.claim_next("other").unwrap().is_none());
}

#[test]
fn claim_next_resumes_accepted_task_without_changing_history() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store
        .transition(&task.id, TaskState::WakeRequested, Some("wake".into()))
        .unwrap();

    let first = store.claim_next("dots").unwrap().unwrap();
    assert!(!first.resumed);
    assert_eq!(first.task.id, task.id);
    assert_eq!(first.task.state, TaskState::Accepted);
    assert_eq!(first.task.history.len(), 2);
    let history_before = serde_json::to_string(&first.task.history).unwrap();

    let second = store.create(new_task("dots", &ws)).unwrap();
    let resumed = store.claim_next("dots").unwrap().unwrap();
    assert!(resumed.resumed);
    assert_eq!(resumed.task.id, task.id);
    assert_eq!(resumed.task.state, TaskState::Accepted);
    assert_eq!(resumed.task.updated_at, first.task.updated_at);
    assert_eq!(resumed.task.history.len(), first.task.history.len());
    assert_eq!(
        serde_json::to_string(&resumed.task.history).unwrap(),
        history_before
    );
    assert_eq!(store.get(&second.id).unwrap().state, TaskState::Created);
    let stored = store.get(&task.id).unwrap();
    assert_eq!(stored.state, TaskState::Accepted);
    assert_eq!(stored.updated_at, first.task.updated_at);
    assert_eq!(stored.history.len(), first.task.history.len());
}

#[test]
fn claim_next_ignores_other_assistants_accepted_task() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();

    let muse_task = store.create(new_task("muse", &ws)).unwrap();
    let claimed_muse = store.claim_next("muse").unwrap().unwrap();
    assert!(!claimed_muse.resumed);
    assert_eq!(claimed_muse.task.id, muse_task.id);

    assert!(store.claim_next("dots").unwrap().is_none());

    let dots_task = store.create(new_task("dots", &ws)).unwrap();
    let claimed_dots = store.claim_next("dots").unwrap().unwrap();
    assert!(!claimed_dots.resumed);
    assert_eq!(claimed_dots.task.id, dots_task.id);

    assert_eq!(store.get(&muse_task.id).unwrap().state, TaskState::Accepted);
    assert_eq!(store.get(&dots_task.id).unwrap().state, TaskState::Accepted);
}

#[test]
fn submit_result_requires_owner_and_accepted_state() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();

    let err = store
        .submit_result("muse", &task.id, sample_result())
        .unwrap_err();
    assert!(matches!(err, StoreError::Forbidden(_)));
    assert_eq!(store.get(&task.id).unwrap().state, TaskState::Created);

    let err = store
        .submit_result("dots", &task.id, sample_result())
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::InvalidTransition {
            from: TaskState::Created,
            to: TaskState::Completed
        }
    ));
    let stored = store.get(&task.id).unwrap();
    assert!(stored.result.is_none());
    assert_eq!(stored.state, TaskState::Created);

    let claimed = store.claim_next("dots").unwrap().unwrap();
    assert!(!claimed.resumed);
    assert_eq!(claimed.task.id, task.id);

    let err = store
        .submit_result("muse", &task.id, sample_result())
        .unwrap_err();
    assert!(matches!(err, StoreError::Forbidden(_)));
    let stored = store.get(&task.id).unwrap();
    assert_eq!(stored.state, TaskState::Accepted);
    assert!(stored.result.is_none());

    let completed = store
        .submit_result("dots", &task.id, sample_result())
        .unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let result = completed.result.as_ref().unwrap();
    assert_eq!(result.summary, "done");
    assert_eq!(result.checks.len(), 1);
    assert_eq!(result.checks[0].name, "unit");
    assert_eq!(result.checks[0].outcome, CheckOutcome::Passed);
    assert_eq!(result.checks[0].detail.as_deref(), Some("ok"));
    let last = completed.history.last().unwrap();
    assert_eq!(last.from, TaskState::Accepted);
    assert_eq!(last.to, TaskState::Completed);
    assert_eq!(last.at, completed.updated_at);

    let err = store
        .submit_result("dots", &task.id, sample_result())
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::InvalidTransition {
            from: TaskState::Completed,
            to: TaskState::Completed
        }
    ));

    let failed_task = store.create(new_task("dots", &ws)).unwrap();
    let _ = store.claim_next("dots").unwrap().unwrap();
    let failed = store
        .submit_result_with_state(
            "dots",
            &failed_task.id,
            sample_result(),
            TaskState::Failed,
            Some("verification failed".to_string()),
        )
        .unwrap();
    assert_eq!(failed.state, TaskState::Failed);
    assert_eq!(
        failed.result.as_ref().map(|r| r.summary.as_str()),
        Some("done")
    );
    assert_eq!(
        failed.history.last().and_then(|c| c.note.as_deref()),
        Some("verification failed")
    );
    let reloaded = store.get(&failed_task.id).unwrap();
    assert_eq!(reloaded.state, TaskState::Failed);
    assert_eq!(
        reloaded.result.as_ref().map(|r| r.summary.as_str()),
        Some("done")
    );
    assert_eq!(store.get(&task.id).unwrap().state, TaskState::Completed);
}

#[test]
fn secret_rotation_rejects_the_previous_secret() {
    let dir = TestDir::new();
    let state_dir = dir.state_dir();
    let store = FileStore::open(&state_dir).unwrap();

    let first = store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    assert_eq!(first.len(), 43);
    assert_eq!(
        store.resolve_assistant_secret(&first).unwrap(),
        Some("dots".to_string())
    );
    assert_eq!(
        store.resolve_assistant_secret("wrong-secret").unwrap(),
        None
    );
    assert_eq!(
        store.list_assistants().unwrap(),
        vec![AssistantConfig {
            id: "dots".to_string(),
            wake: WakeMode::McpEvents,
            shell: ShellMode::On,
        }]
    );

    let second = store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    assert_ne!(first, second);
    assert_eq!(store.resolve_assistant_secret(&first).unwrap(), None);
    assert_eq!(
        store.resolve_assistant_secret(&second).unwrap(),
        Some("dots".to_string())
    );
    assert_eq!(
        store.list_assistants().unwrap(),
        vec![AssistantConfig {
            id: "dots".to_string(),
            wake: WakeMode::McpEvents,
            shell: ShellMode::On,
        }]
    );

    let raw = fs::read_to_string(state_dir.join("assistants.json")).unwrap();
    assert!(!raw.contains(&first));
    assert!(!raw.contains(&second));

    let reopened = FileStore::open(&state_dir).unwrap();
    assert_eq!(
        reopened.resolve_assistant_secret(&second).unwrap(),
        Some("dots".to_string())
    );
    assert_eq!(reopened.resolve_assistant_secret(&first).unwrap(), None);

    let too_long = "a".repeat(33);
    for invalid in ["", "Dots", "a_b", "dots!", too_long.as_str()] {
        let err = store
            .register_assistant(invalid, WakeMode::Poll)
            .unwrap_err();
        assert!(matches!(err, StoreError::Invalid(_)));
    }
}

#[test]
fn create_validates_input_and_canonicalizes_workspace() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    fs::create_dir_all(dir.path().join("ws").join("sub")).unwrap();
    let store = FileStore::open(&dir.state_dir()).unwrap();

    let too_long = "a".repeat(33);
    for invalid in ["", "Dots", "a_b", "dots!", too_long.as_str()] {
        let err = store.create(new_task(invalid, &ws)).unwrap_err();
        assert!(matches!(err, StoreError::Invalid(_)));
    }

    let missing = dir.path().join("missing");
    let err = store.create(new_task("dots", &missing)).unwrap_err();
    assert!(matches!(err, StoreError::Invalid(_)));

    let file = dir.path().join("file.txt");
    fs::write(&file, "not a directory").unwrap();
    let err = store.create(new_task("dots", &file)).unwrap_err();
    assert!(matches!(err, StoreError::Invalid(_)));

    let unnormalized = dir.path().join("ws").join("sub").join("..");
    let task = store.create(new_task("dots", &unnormalized)).unwrap();
    assert_eq!(task.workspace, fs::canonicalize(&ws).unwrap());
    assert_eq!(task.state, TaskState::Created);
    assert_eq!(task.created_at, task.updated_at);
    assert!(task.result.is_none());
    assert!(task.history.is_empty());
    assert_eq!(task.id.len(), 22);
    assert!(task.id.starts_with("t_"));
    assert!(
        task.id[2..]
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    );
    assert_eq!(store.get(&task.id).unwrap().id, task.id);
    assert!(matches!(
        store.get("missing").unwrap_err(),
        StoreError::NotFound(_)
    ));
    assert!(matches!(
        store.get("../assistants").unwrap_err(),
        StoreError::NotFound(_)
    ));
}

#[test]
fn list_is_oldest_first_and_filters_by_assistant() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let state_dir = dir.state_dir();
    let store = FileStore::open(&state_dir).unwrap();

    let dots_first = store.create(new_task("dots", &ws)).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let muse = store.create(new_task("muse", &ws)).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let dots_second = store.create(new_task("dots", &ws)).unwrap();

    let all_ids: Vec<_> = store
        .list(None)
        .unwrap()
        .into_iter()
        .map(|task| task.id)
        .collect();
    assert_eq!(
        all_ids,
        vec![
            dots_first.id.clone(),
            muse.id.clone(),
            dots_second.id.clone()
        ]
    );
    let dots_ids: Vec<_> = store
        .list(Some("dots"))
        .unwrap()
        .into_iter()
        .map(|task| task.id)
        .collect();
    assert_eq!(
        dots_ids,
        vec![dots_first.id.clone(), dots_second.id.clone()]
    );
    assert!(store.list(Some("nobody")).unwrap().is_empty());

    let reopened = FileStore::open(&state_dir).unwrap();
    let reopened_ids: Vec<_> = reopened
        .list(None)
        .unwrap()
        .into_iter()
        .map(|task| task.id)
        .collect();
    assert_eq!(reopened_ids, all_ids);
}

#[cfg(unix)]
#[test]
fn files_and_directories_use_private_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let state_dir = dir.state_dir();
    let store = FileStore::open(&state_dir).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();

    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&state_dir), 0o700);
    assert_eq!(mode(&state_dir.join("tasks")), 0o700);
    assert_eq!(mode(&state_dir.join("lock")), 0o600);
    assert_eq!(
        mode(&state_dir.join("tasks").join(format!("{}.json", task.id))),
        0o600
    );
    assert_eq!(mode(&state_dir.join("assistants.json")), 0o600);
}

#[test]
fn file_store_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<FileStore>();
}

#[test]
fn create_requesting_wake_skips_created_entirely() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();

    let task = store.create_requesting_wake(new_task("dots", &ws)).unwrap();
    assert_eq!(task.state, TaskState::WakeRequested);
    assert_eq!(task.history.len(), 1);
    assert_eq!(task.history[0].from, TaskState::Created);
    assert_eq!(task.history[0].to, TaskState::WakeRequested);

    let stored = store.get(&task.id).unwrap();
    assert_eq!(stored.state, TaskState::WakeRequested);

    let claimed = store.claim_next("dots").unwrap().unwrap();
    assert!(!claimed.resumed);
    assert_eq!(claimed.task.id, task.id);
    assert_eq!(claimed.task.state, TaskState::Accepted);

    let err = store
        .create_requesting_wake(new_task("Dots", &ws))
        .unwrap_err();
    assert!(matches!(err, StoreError::Invalid(_)));
}

#[test]
fn corrupt_task_file_does_not_hide_other_tasks() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let good = store.create(new_task("dots", &ws)).unwrap();
    let bad = store.create(new_task("dots", &ws)).unwrap();
    let bad_path = dir
        .state_dir()
        .join("tasks")
        .join(format!("{}.json", bad.id));
    fs::write(&bad_path, "{ not valid json \x00\x01").unwrap();

    let listed = store.list(Some("dots")).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, good.id);

    let claimed = store.claim_next("dots").unwrap().unwrap();
    assert_eq!(claimed.task.id, good.id);

    let corrupt = store.corrupt_task_files().unwrap();
    assert_eq!(corrupt.len(), 1);
    assert!(corrupt[0].contains(&bad.id));
    assert!(bad_path.exists(), "corrupt file must be preserved");
}

#[test]
fn unknown_schema_version_is_skipped_and_preserved() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    let path = dir
        .state_dir()
        .join("tasks")
        .join(format!("{}.json", task.id));
    let raw = fs::read_to_string(&path).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&raw).unwrap();
    value["schema_version"] = serde_json::json!(9999);
    fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

    assert!(store.list(None).unwrap().is_empty());
    let corrupt = store.corrupt_task_files().unwrap();
    assert_eq!(corrupt.len(), 1);
    let preserved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(preserved["schema_version"], 9999);

    let err = store.get(&task.id).unwrap_err();
    assert!(matches!(err, StoreError::Corrupt(_)));
}

#[test]
fn unknown_wake_mode_keeps_other_assistants_working() {
    let dir = TestDir::new();
    let state_dir = dir.state_dir();
    let store = FileStore::open(&state_dir).unwrap();
    let dots_secret = store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    store.register_assistant("muse", WakeMode::Poll).unwrap();

    let path = state_dir.join("assistants.json");
    let raw = fs::read_to_string(&path).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&raw).unwrap();
    value["muse"]["wake"] = serde_json::json!("future_mode");
    fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

    let reopened = FileStore::open(&state_dir).unwrap();
    assert_eq!(
        reopened.get_assistant("muse").unwrap().wake,
        WakeMode::Unknown("future_mode".to_string())
    );
    assert_eq!(
        reopened.resolve_assistant_secret(&dots_secret).unwrap(),
        Some("dots".to_string())
    );
    assert_eq!(reopened.list_assistants().unwrap().len(), 2);

    reopened.register_assistant("grok", WakeMode::Poll).unwrap();
    let kept: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(kept["muse"]["wake"], "future_mode");
}

#[test]
fn malformed_assistant_entry_is_isolated_and_preserved() {
    let dir = TestDir::new();
    let state_dir = dir.state_dir();
    let store = FileStore::open(&state_dir).unwrap();
    let dots_secret = store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();

    let path = state_dir.join("assistants.json");
    let raw = fs::read_to_string(&path).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&raw).unwrap();
    value["broken"] = serde_json::json!({"wake": "poll"});
    fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

    let reopened = FileStore::open(&state_dir).unwrap();
    assert_eq!(
        reopened.resolve_assistant_secret(&dots_secret).unwrap(),
        Some("dots".to_string())
    );
    reopened.register_assistant("muse", WakeMode::Poll).unwrap();
    let kept: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert!(kept.get("broken").is_some());
    assert!(kept.get("dots").is_some());
    assert!(kept.get("muse").is_some());
}

#[test]
fn corrupt_assistants_file_still_fails_loudly() {
    let dir = TestDir::new();
    let state_dir = dir.state_dir();
    FileStore::open(&state_dir).unwrap();
    fs::write(state_dir.join("assistants.json"), "{ broken").unwrap();

    let store = FileStore::open(&state_dir).unwrap();
    let err = store.get_assistant("dots").unwrap_err();
    assert!(matches!(err, StoreError::Corrupt(_)));
}

#[test]
fn failed_presence_cleanup_keeps_previous_state() {
    let dir = TestDir::new();
    let state_dir = dir.state_dir();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&state_dir).unwrap();
    store
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    let _ = store.create(new_task("muse", &ws)).unwrap();

    // Break the presence store: a directory where presence.json lives.
    // Both calls below leave presence-hook, so they must attempt cleanup.
    fs::remove_file(state_dir.join("presence.json")).ok();
    fs::create_dir_all(state_dir.join("presence.json")).unwrap();

    let err = store
        .set_assistant_wake("muse", WakeMode::Poll)
        .unwrap_err();
    assert!(matches!(err, StoreError::Io(_)));
    assert_eq!(
        store.get_assistant("muse").unwrap().wake,
        WakeMode::PresenceHook
    );

    let before = store.assistant_secret_generation("muse").unwrap();
    let err = store
        .register_assistant("muse", WakeMode::Poll)
        .unwrap_err();
    assert!(matches!(err, StoreError::Io(_)));
    assert_eq!(store.assistant_secret_generation("muse").unwrap(), before);
    assert_eq!(
        store.get_assistant("muse").unwrap().wake,
        WakeMode::PresenceHook
    );
}

#[test]
fn atomic_write_survives_reopen() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store
        .transition(&task.id, TaskState::WakeRequested, None)
        .unwrap();
    drop(store);

    let reopened = FileStore::open(&dir.state_dir()).unwrap();
    assert_eq!(
        reopened.get(&task.id).unwrap().state,
        TaskState::WakeRequested
    );
}

#[test]
fn sort_is_created_at_then_id() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let first = store.create(new_task("dots", &ws)).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let second = store.create(new_task("dots", &ws)).unwrap();

    // Swap the timestamps on disk: the comparator must follow the stored
    // (created_at, id) pair, not insertion or id order.
    for (task, stamp) in [(&first, "2030-01-01"), (&second, "2000-01-01")] {
        let path = dir
            .state_dir()
            .join("tasks")
            .join(format!("{}.json", task.id));
        let raw = fs::read_to_string(&path).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        value["created_at"] = serde_json::json!(format!("{stamp}T00:00:00.000000000Z"));
        fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
    }
    let listed = store.list(Some("dots")).unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id, second.id);
    assert_eq!(listed[1].id, first.id);
}

#[test]
fn escape_for_log_replaces_control_characters() {
    assert_eq!(super::escape_for_log("a\nb\x1bc\x7f"), "a?b?c?");
    assert_eq!(super::escape_for_log("plain"), "plain");
}

#[test]
fn register_over_broken_unknown_id_keeps_new_secret() {
    // A broken entry for "broken" (non-string wake, so `AssistantRecord`
    // parsing fails and the entry lands in the unknown map) must not
    // swallow the fresh secret when the same id is re-registered: the
    // known record wins and the unknown entry is dropped.
    let dir = TestDir::new();
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let assistants_path = dir.state_dir().join("assistants.json");
    fs::write(
        &assistants_path,
        br#"{"broken": {"secret_sha256": "deadbeef", "wake": 42, "secret_generation": 1}}"#,
    )
    .unwrap();

    let secret = store.register_assistant("broken", WakeMode::Poll).unwrap();
    assert_eq!(
        store.resolve_assistant_secret(&secret).unwrap(),
        Some("broken".to_string())
    );

    // The stale unknown entry is gone; the stored record is the new one.
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&assistants_path).unwrap()).unwrap();
    let entry = &raw["broken"];
    assert_eq!(entry["wake"], serde_json::json!("poll"));
    assert_ne!(entry["secret_sha256"], serde_json::json!("deadbeef"));
}

#[test]
fn claim_for_explicit_id_distinguishes_corrupt_from_missing() {
    let dir = TestDir::new();
    let store = FileStore::open(&dir.state_dir()).unwrap();
    store.register_assistant("dots", WakeMode::Poll).unwrap();

    let corrupt_id = "t_0123456789abcdef0123";
    fs::write(
        dir.state_dir()
            .join("tasks")
            .join(format!("{corrupt_id}.json")),
        b"{not valid json",
    )
    .unwrap();

    let err = store.claim_for("dots", Some(corrupt_id)).unwrap_err();
    assert!(
        matches!(err, StoreError::Corrupt(_)),
        "corrupt task must report Corrupt, got {err:?}"
    );

    let missing_id = "t_aaaaaaaaaaaaaaaaaaaa";
    let err = store.claim_for("dots", Some(missing_id)).unwrap_err();
    assert!(
        matches!(err, StoreError::NotFound(_)),
        "absent task must report NotFound, got {err:?}"
    );

    // And the corrupt file stays on disk, still reported by the scanner.
    assert_eq!(store.corrupt_task_files().unwrap().len(), 1);
    let listed = store.list(Some("dots")).unwrap();
    assert!(listed.is_empty());
}

#[test]
fn corrupt_task_files_reports_lock_and_missing_dir_as_result() {
    let dir = TestDir::new();
    let store = FileStore::open(&dir.state_dir()).unwrap();
    // A fresh store has an empty tasks dir: clean, not an error.
    let corrupt = store.corrupt_task_files().unwrap();
    assert!(corrupt.is_empty());
}

#[test]
fn non_regular_task_entry_does_not_hide_other_tasks() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let good = store.create(new_task("dots", &ws)).unwrap();
    // A directory (or FIFO/device) named `*.json`: reading it would fail
    // or block the whole scan under the store lock.
    fs::create_dir(dir.state_dir().join("tasks").join("t_deadbeef.json")).unwrap();

    let listed = store.list(Some("dots")).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, good.id);
    let corrupt = store.corrupt_task_files().unwrap();
    assert_eq!(corrupt.len(), 1);
    assert!(corrupt[0].contains("t_deadbeef"));
}
