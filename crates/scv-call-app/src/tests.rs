use super::*;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use scv_call_core::{
    CheckDef, CheckOutcome, FileStore, NewTask, StoreError, TaskKind, TaskState, WakeMode,
};
use scv_call_wake::WakeOutcome;
use scv_call_workspace::AccessMode;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "scv-call-app-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn app_at(root: &Path) -> App {
    let store = FileStore::open(&root.join("state")).unwrap();
    App::new(Arc::new(store))
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_git_repo(dir: &Path) {
    git(dir, &["init", "-q"]);
    fs::write(dir.join("notes.txt"), "initial\n").unwrap();
    fs::write(
        dir.join(".gitignore"),
        "count.txt\nrelease\nstarted\nignored.bin\n",
    )
    .unwrap();
    git(dir, &["add", "-A"]);
    git(
        dir,
        &[
            "-c",
            "user.name=Scv Call Test",
            "-c",
            "user.email=scv-call@example.test",
            "commit",
            "-q",
            "-m",
            "initial",
        ],
    );
}

fn new_task(assistant: &str, kind: TaskKind, workspace: PathBuf) -> NewTask {
    NewTask {
        assistant: assistant.to_string(),
        kind,
        workspace,
        instructions: "check the change".to_string(),
    }
}

#[test]
fn task_store_hot_path_measurement() {
    let root = TempDir::new("store-hot-path");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let app = app_at(root.path());
    let writer = FileStore::open(app.store().state_dir()).unwrap();
    let mut task = writer
        .create(new_task("muse", TaskKind::Edit, workspace.clone()))
        .unwrap();
    task.state = TaskState::Completed;
    task.instructions = "synthetic task history ".repeat(50);
    let paths = app.store().state_dir().join("tasks");
    fs::remove_file(paths.join(format!("{}.json", task.id))).unwrap();
    for i in 0..1000 {
        task.id = format!("t_{i:020x}");
        task.assistant = if i % 10 == 0 { "muse" } else { "dots" }.into();
        fs::write(
            paths.join(format!("{}.json", task.id)),
            serde_json::to_vec(&task).unwrap(),
        )
        .unwrap();
    }
    assert_eq!(app.store().list(None).unwrap().len(), 1000);
    let mut samples = [[0; 11]; 4];
    for i in 0..11 {
        let mut run = [0; 4];
        let started = Instant::now();
        assert!(app.claim("muse").unwrap().is_none());
        run[0] = started.elapsed().as_micros();
        let started = Instant::now();
        assert_eq!(app.store().list(None).unwrap().len(), 1000);
        run[2] = started.elapsed().as_micros();
        let started = Instant::now();
        assert_eq!(app.store().list(Some("muse")).unwrap().len(), 100);
        run[3] = started.elapsed().as_micros();
        let pending = writer
            .create(new_task("muse", TaskKind::Edit, workspace.clone()))
            .unwrap();
        let started = Instant::now();
        assert_eq!(app.claim("muse").unwrap().unwrap().task.id, pending.id);
        run[1] = started.elapsed().as_micros();
        fs::remove_file(paths.join(format!("{}.json", pending.id))).unwrap();
        for (row, sample) in samples.iter_mut().zip(run) {
            row[i] = sample;
        }
    }
    for sample in &mut samples {
        sample.sort_unstable();
    }
    eprintln!(
        "task hot paths median us (11 samples, warm): claim_idle={}, claim_pending={}, list_all={}, list_muse={}",
        samples[0][5], samples[1][5], samples[2][5], samples[3][5],
    );
}

fn sh_check(name: &str, script: &str) -> CheckDef {
    CheckDef {
        name: name.to_string(),
        argv: vec!["sh".to_string(), "-c".to_string(), script.to_string()],
        timeout_secs: 30,
        env_pass: Vec::new(),
    }
}

fn finished_report(run: &CheckRun) -> CheckReport {
    match &run.progress {
        CheckProgress::Finished(report) => report.clone(),
        CheckProgress::Running => panic!("expected a finished check, got running"),
    }
}

fn run_count(workspace: &Path) -> usize {
    fs::read_to_string(workspace.join("count.txt"))
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

fn entries_for_task(app: &App, task_id: &str) -> usize {
    let state = app.checks.lock();
    state
        .entries
        .keys()
        .filter(|(entry_task, _)| entry_task.as_str() == task_id)
        .count()
}

fn wait_for_finished_entry(app: &App, task_id: &str, check_name: &str) {
    let key = (task_id.to_string(), check_name.to_string());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let finished = {
            let state = app.checks.lock();
            matches!(state.entries.get(&key), Some(CheckEntry::Finished { .. }))
        };
        if finished {
            break;
        }
        assert!(Instant::now() < deadline, "check did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test]
async fn poll_create_task_stays_wake_requested() {
    let root = TempDir::new("poll");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();

    let (task, outcome) = app
        .create_task(new_task("muse", TaskKind::Review, workspace))
        .await
        .unwrap();

    assert_eq!(task.state, TaskState::WakeRequested);
    assert!(matches!(outcome, WakeOutcome::Pending { .. }));
    let stored = app.store().get(&task.id).unwrap();
    assert_eq!(stored.state, TaskState::WakeRequested);
    assert!(
        stored
            .history
            .iter()
            .all(|change| change.to != TaskState::WakeDelivered
                && change.to != TaskState::WakeFailed
                && change.to != TaskState::Accepted
                && change.to != TaskState::Completed)
    );
}

#[tokio::test]
async fn unregistered_assistant_is_rejected() {
    let root = TempDir::new("unregistered");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let app = app_at(root.path());

    let error = app
        .create_task(new_task("ghost", TaskKind::Review, workspace))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        AppError::Store(StoreError::UnknownAssistant(ref id)) if id == "ghost"
    ));
    assert!(app.store().list(None).unwrap().is_empty());
}

#[tokio::test]
async fn workspace_access_is_limited_to_claiming_assistant() {
    let root = TempDir::new("ownership");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Review, workspace))
        .await
        .unwrap();

    let error = match app.workspace("muse", &task.id) {
        Err(error) => error,
        Ok(_) => panic!("workspace opened before claim"),
    };
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &task.id));

    let assignment = app.claim("muse").unwrap().unwrap();
    assert_eq!(assignment.task.id, task.id);
    assert_eq!(assignment.access, AccessMode::ReadOnly);

    let error = match app.workspace("dots", &task.id) {
        Err(error) => error,
        Ok(_) => panic!("other assistant opened workspace"),
    };
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &task.id));

    let workspace = app.workspace("muse", &task.id).unwrap();
    assert_eq!(workspace.mode(), AccessMode::ReadOnly);
}

#[tokio::test]
async fn review_submit_records_failed_workspace_unchanged() {
    let root = TempDir::new("review");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Review, workspace.clone()))
        .await
        .unwrap();

    let assignment = app.claim("muse").unwrap().unwrap();
    assert_eq!(assignment.task.id, task.id);
    assert_eq!(assignment.access, AccessMode::ReadOnly);
    let snapshot_path = root
        .path()
        .join("state")
        .join("snapshots")
        .join(format!("{}.json", task.id));
    assert!(
        snapshot_path.is_file(),
        "claim-time snapshot missing: {}",
        snapshot_path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&snapshot_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    fs::write(workspace.join("notes.txt"), "changed during review\n").unwrap();

    let completed = app
        .submit(
            "muse",
            &task.id,
            "reviewed".to_string(),
            // An assistant must not be able to vouch for the server's own check.
            vec![scv_call_core::CheckReport {
                name: WORKSPACE_CHECK.to_string(),
                outcome: CheckOutcome::Passed,
                detail: None,
            }],
        )
        .unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let result = completed.result.as_ref().unwrap();
    let matching: Vec<_> = result
        .checks
        .iter()
        .filter(|check| check.name == WORKSPACE_CHECK)
        .collect();
    assert_eq!(matching.len(), 1, "forged check was kept: {matching:?}");
    let check = matching[0];
    assert_eq!(check.outcome, CheckOutcome::Failed);
    let detail = check.detail.as_deref().unwrap_or_default();
    assert!(detail.contains("notes.txt"), "unexpected detail: {detail}");
}

#[tokio::test]
async fn review_claim_records_exact_reason_when_snapshot_is_impossible() {
    let root = TempDir::new("review-non-git");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(
        workspace.join("add.py"),
        "def add(a, b):\n    return a - b\n",
    )
    .unwrap();
    let app = app_at(root.path());
    app.store()
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("dots", TaskKind::Review, workspace.clone()))
        .await
        .unwrap();
    fs::remove_dir_all(&workspace).unwrap();

    let assignment = app.claim("dots").unwrap().unwrap();
    assert_eq!(assignment.task.id, task.id);
    let snapshot_dir = root.path().join("state").join("snapshots");
    assert!(
        snapshot_dir.is_dir(),
        "claim must create the snapshots directory even when capture fails"
    );
    let failed = app
        .submit("dots", &task.id, "reviewed".to_string(), Vec::new())
        .unwrap();
    assert_eq!(failed.state, TaskState::Failed);
    let result = failed
        .result
        .as_ref()
        .expect("result must be preserved on failed review");
    assert_eq!(result.summary, "reviewed");
    let check = result
        .checks
        .iter()
        .find(|c| c.name == WORKSPACE_CHECK)
        .expect("workspace_unchanged check");
    assert_eq!(check.outcome, CheckOutcome::NotRun);
    let stored = app.store().get(&task.id).unwrap();
    assert_eq!(stored.state, TaskState::Failed);
    assert_eq!(
        stored.result.as_ref().map(|r| r.summary.as_str()),
        Some("reviewed")
    );
    let note = failed
        .history
        .last()
        .and_then(|change| change.note.as_deref())
        .unwrap_or_default();
    assert!(
        note.contains("workspace_unchanged could not be verified"),
        "note must record the verification failure: {note}"
    );
    assert!(
        note.contains("claim-time snapshot failed: not found"),
        "note must name the snapshot failure: {note}"
    );
    assert!(
        !note.contains("snapshot missing"),
        "note must not fall back to a missing-snapshot message: {note}"
    );
}

#[tokio::test]
async fn review_claim_records_snapshot_write_failure_reason() {
    let root = TempDir::new("review-write-fail");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    fs::write(root.path().join("state").join("snapshots"), b"blocked").unwrap();
    let (task, _) = app
        .create_task(new_task("dots", TaskKind::Review, workspace))
        .await
        .unwrap();

    app.claim("dots").unwrap().unwrap();
    let failed = app
        .submit("dots", &task.id, "reviewed".to_string(), Vec::new())
        .unwrap();
    assert_eq!(failed.state, TaskState::Failed);
    let result = failed
        .result
        .as_ref()
        .expect("result must be preserved on snapshot write failure");
    assert_eq!(result.summary, "reviewed");
    assert!(
        result
            .checks
            .iter()
            .any(|c| c.name == WORKSPACE_CHECK && c.outcome == CheckOutcome::NotRun)
    );
    let note = failed
        .history
        .last()
        .and_then(|change| change.note.as_deref())
        .unwrap_or_default();
    assert!(
        note.contains("cannot create snapshot directory"),
        "note must name the snapshot write failure: {note}"
    );
}

#[tokio::test]
async fn review_submit_fails_when_claim_snapshot_is_missing() {
    let root = TempDir::new("review-missing-snapshot");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(
        workspace.join("add.py"),
        "def add(a, b):\n    return a + b\n",
    )
    .unwrap();
    let app = app_at(root.path());
    app.store()
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("dots", TaskKind::Review, workspace))
        .await
        .unwrap();
    app.claim("dots").unwrap().unwrap();
    let snapshot = root
        .path()
        .join("state")
        .join("snapshots")
        .join(format!("{}.json", task.id));
    fs::remove_file(snapshot).unwrap();
    let failed = app
        .submit("dots", &task.id, "reviewed".to_string(), Vec::new())
        .unwrap();
    assert_eq!(failed.state, TaskState::Failed);
    let note = failed
        .history
        .last()
        .and_then(|change| change.note.as_deref())
        .unwrap_or_default();
    assert!(
        note.contains("claim-time snapshot missing"),
        "note must name the missing snapshot: {note}"
    );
}

#[tokio::test]
async fn review_submit_fails_when_current_snapshot_cannot_be_read() {
    let root = TempDir::new("review-current-error");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(
        workspace.join("add.py"),
        "def add(a, b):\n    return a + b\n",
    )
    .unwrap();
    let app = app_at(root.path());
    app.store()
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("dots", TaskKind::Review, workspace.clone()))
        .await
        .unwrap();
    app.claim("dots").unwrap().unwrap();
    fs::remove_dir_all(&workspace).unwrap();
    let failed = app
        .submit("dots", &task.id, "reviewed".to_string(), Vec::new())
        .unwrap();
    assert_eq!(failed.state, TaskState::Failed);
    let note = failed
        .history
        .last()
        .and_then(|change| change.note.as_deref())
        .unwrap_or_default();
    assert!(
        note.contains("workspace snapshot failed: not found"),
        "note must name the snapshot error: {note}"
    );
}

#[tokio::test]
async fn review_submit_passes_on_unchanged_non_git_workspace() {
    let root = TempDir::new("review-non-git-unchanged");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(
        workspace.join("add.py"),
        "def add(a, b):\n    return a - b\n",
    )
    .unwrap();
    let app = app_at(root.path());
    app.store()
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("dots", TaskKind::Review, workspace))
        .await
        .unwrap();
    app.claim("dots").unwrap().unwrap();
    let completed = app
        .submit("dots", &task.id, "reviewed".to_string(), Vec::new())
        .unwrap();
    let check = completed
        .result
        .as_ref()
        .unwrap()
        .checks
        .iter()
        .find(|check| check.name == WORKSPACE_CHECK)
        .expect("workspace_unchanged check");
    assert_eq!(check.outcome, CheckOutcome::Passed);
    assert_eq!(check.detail, None);
}

#[tokio::test]
async fn review_submit_fails_with_changed_paths_on_non_git_workspace() {
    let root = TempDir::new("review-non-git-changed");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("add.py"), "before\n").unwrap();
    fs::write(workspace.join("keep.txt"), "keep\n").unwrap();
    let app = app_at(root.path());
    app.store()
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("dots", TaskKind::Review, workspace.clone()))
        .await
        .unwrap();
    app.claim("dots").unwrap().unwrap();
    fs::write(workspace.join("add.py"), "after\n").unwrap();
    fs::write(workspace.join("new.txt"), "new\n").unwrap();
    fs::remove_file(workspace.join("keep.txt")).unwrap();
    let completed = app
        .submit("dots", &task.id, "reviewed".to_string(), Vec::new())
        .unwrap();
    let check = completed
        .result
        .as_ref()
        .unwrap()
        .checks
        .iter()
        .find(|check| check.name == WORKSPACE_CHECK)
        .expect("workspace_unchanged check");
    assert_eq!(check.outcome, CheckOutcome::Failed);
    let detail = check.detail.as_deref().unwrap_or_default();
    assert!(detail.contains("changed add.py"), "detail: {detail}");
    assert!(detail.contains("added new.txt"), "detail: {detail}");
    assert!(detail.contains("deleted keep.txt"), "detail: {detail}");
}

#[tokio::test]
async fn review_submit_limits_non_git_changed_paths_to_twenty() {
    let root = TempDir::new("review-non-git-limit");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("add.py"), "same\n").unwrap();
    let app = app_at(root.path());
    app.store()
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("dots", TaskKind::Review, workspace.clone()))
        .await
        .unwrap();
    app.claim("dots").unwrap().unwrap();
    for index in 0..25 {
        fs::write(workspace.join(format!("new-{index:02}.txt")), "new\n").unwrap();
    }
    let completed = app
        .submit("dots", &task.id, "reviewed".to_string(), Vec::new())
        .unwrap();
    let check = completed
        .result
        .as_ref()
        .unwrap()
        .checks
        .iter()
        .find(|check| check.name == WORKSPACE_CHECK)
        .expect("workspace_unchanged check");
    assert_eq!(check.outcome, CheckOutcome::Failed);
    let detail = check.detail.as_deref().unwrap_or_default();
    assert_eq!(detail.matches("added ").count(), 20, "detail: {detail}");
    assert!(detail.contains("and 5 more"), "detail: {detail}");
}

#[tokio::test]
async fn review_claim_reports_workspace_too_large_for_non_git_snapshot() {
    let root = TempDir::new("review-non-git-large");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let large = fs::File::create(workspace.join("large.bin")).unwrap();
    large.set_len(512 * 1024 * 1024 + 1).unwrap();
    let app = app_at(root.path());
    app.store()
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("dots", TaskKind::Review, workspace))
        .await
        .unwrap();
    app.claim("dots").unwrap().unwrap();
    let failed = app
        .submit("dots", &task.id, "reviewed".to_string(), Vec::new())
        .unwrap();
    assert_eq!(failed.state, TaskState::Failed);
    let result = failed
        .result
        .as_ref()
        .expect("result must be preserved on oversized workspace");
    assert_eq!(result.summary, "reviewed");
    assert!(
        result
            .checks
            .iter()
            .any(|c| c.name == WORKSPACE_CHECK && c.outcome == CheckOutcome::NotRun)
    );
    let note = failed
        .history
        .last()
        .and_then(|change| change.note.as_deref())
        .unwrap_or_default();
    assert!(
        note.contains("workspace too large for snapshot:"),
        "note: {note}"
    );
}

#[tokio::test]
async fn wake_result_after_claim_keeps_the_claim() {
    let temp = TempDir::new("claim-race");
    let workspace = temp.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let app = app_at(temp.path());
    app.store()
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(NewTask {
            assistant: "dots".into(),
            kind: TaskKind::Review,
            workspace,
            instructions: "review".into(),
        })
        .await
        .unwrap();
    // The assistant claims before the wake result is recorded.
    let claimed = app.claim("dots").unwrap().unwrap();
    assert_eq!(claimed.task.state, TaskState::Accepted);

    let recorded = app
        .record_outcome(
            app.begin_wake(&task.id),
            &WakeOutcome::Delivered { subscriptions: 1 },
        )
        .unwrap();
    assert_eq!(recorded.state, TaskState::Accepted);
}

#[tokio::test]
async fn submit_rejects_other_assistant_without_touching_snapshot_or_workspace() {
    let root = TempDir::new("other-assistant-submit");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Review, workspace.clone()))
        .await
        .unwrap();
    let assignment = app.claim("muse").unwrap().unwrap();
    assert_eq!(assignment.task.id, task.id);
    let snapshot_path = root
        .path()
        .join("state")
        .join("snapshots")
        .join(format!("{}.json", task.id));
    let snapshot_before = fs::read(&snapshot_path).unwrap();
    let notes_before = fs::read(workspace.join("notes.txt")).unwrap();

    let error = app
        .submit(
            "dots",
            &task.id,
            "forged".to_string(),
            vec![scv_call_core::CheckReport {
                name: WORKSPACE_CHECK.to_string(),
                outcome: CheckOutcome::Passed,
                detail: None,
            }],
        )
        .unwrap_err();

    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &task.id));
    assert_eq!(fs::read(&snapshot_path).unwrap(), snapshot_before);
    assert_eq!(fs::read(workspace.join("notes.txt")).unwrap(), notes_before);
    let stored = app.store().get(&task.id).unwrap();
    assert_eq!(stored.state, TaskState::Accepted);
    assert!(stored.result.is_none());
}

#[tokio::test]
async fn missing_task_is_not_claimed_for_submit_and_workspace() {
    let root = TempDir::new("missing-task");
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    let missing = "t_missing";

    let error = app
        .submit("muse", missing, "done".to_string(), Vec::new())
        .unwrap_err();
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == missing));

    let error = match app.workspace("muse", missing) {
        Err(error) => error,
        Ok(_) => panic!("workspace opened for missing task"),
    };
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == missing));

    let snapshot_path = root
        .path()
        .join("state")
        .join("snapshots")
        .join(format!("{missing}.json"));
    assert!(!snapshot_path.exists());
}

#[tokio::test]
async fn reclaim_returns_same_task_and_keeps_claim_snapshot() {
    let root = TempDir::new("reclaim");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Review, workspace.clone()))
        .await
        .unwrap();

    let first = app.claim("muse").unwrap().unwrap();
    assert_eq!(first.task.id, task.id);
    assert_eq!(first.access, AccessMode::ReadOnly);
    let snapshot_path = root
        .path()
        .join("state")
        .join("snapshots")
        .join(format!("{}.json", task.id));
    let snapshot_before = fs::read(&snapshot_path).unwrap();

    fs::write(workspace.join("notes.txt"), "changed during claim\n").unwrap();
    let changed_before = fs::read(workspace.join("notes.txt")).unwrap();

    let second = app.claim("muse").unwrap().unwrap();
    assert_eq!(second.task.id, task.id);
    assert_eq!(second.task.state, TaskState::Accepted);
    assert_eq!(second.access, AccessMode::ReadOnly);
    assert_eq!(fs::read(&snapshot_path).unwrap(), snapshot_before);
    assert_eq!(
        fs::read(workspace.join("notes.txt")).unwrap(),
        changed_before
    );
    assert!(app.claim("dots").unwrap().is_none());
}

#[tokio::test]
async fn edit_check_runs_are_recorded_and_replace_forged_reports() {
    let root = TempDir::new("checks-submit");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("ok", "exit 0"))
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("fail", "exit 3"))
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("unrun", "exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    let assignment = app.claim("muse").unwrap().unwrap();
    assert_eq!(assignment.task.id, task.id);
    assert_eq!(assignment.access, AccessMode::ReadWrite);
    assert_eq!(
        assignment.checks,
        vec!["fail".to_string(), "ok".to_string(), "unrun".to_string()]
    );

    let ok = app
        .run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
        .unwrap();
    assert_eq!(ok.name, "ok");
    let ok_report = finished_report(&ok);
    assert_eq!(ok_report.name, "ok");
    assert_eq!(ok_report.outcome, CheckOutcome::Passed);
    assert_eq!(ok_report.detail, None);

    let fail = app
        .run_check("muse", &task.id, "fail", Duration::from_secs(10), None)
        .unwrap();
    let fail_report = finished_report(&fail);
    assert_eq!(fail_report.name, "fail");
    assert_eq!(fail_report.outcome, CheckOutcome::Failed);
    assert_eq!(fail_report.detail.as_deref(), Some("exit code 3"));
    assert_eq!(app.store().check_runs(&task.id).unwrap().len(), 2);

    let completed = app
        .submit(
            "muse",
            &task.id,
            "done".to_string(),
            vec![
                CheckReport {
                    name: "ok".to_string(),
                    outcome: CheckOutcome::Failed,
                    detail: Some("forged".to_string()),
                },
                CheckReport {
                    name: "fail".to_string(),
                    outcome: CheckOutcome::Passed,
                    detail: None,
                },
                CheckReport {
                    name: "unrun".to_string(),
                    outcome: CheckOutcome::Passed,
                    detail: None,
                },
                CheckReport {
                    name: "custom".to_string(),
                    outcome: CheckOutcome::Passed,
                    detail: None,
                },
            ],
        )
        .unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let result = completed.result.as_ref().unwrap();
    let matching = |name: &str| -> Vec<&CheckReport> {
        result
            .checks
            .iter()
            .filter(|check| check.name == name)
            .collect()
    };
    let ok_reports = matching("ok");
    assert_eq!(ok_reports.len(), 1);
    assert_eq!(ok_reports[0].outcome, CheckOutcome::Passed);
    assert_eq!(ok_reports[0].detail, None);
    let fail_reports = matching("fail");
    assert_eq!(fail_reports.len(), 1);
    assert_eq!(fail_reports[0].outcome, CheckOutcome::Failed);
    assert_eq!(fail_reports[0].detail.as_deref(), Some("exit code 3"));
    let unrun_reports = matching("unrun");
    assert_eq!(unrun_reports.len(), 1);
    assert_eq!(unrun_reports[0].outcome, CheckOutcome::NotRun);
    assert_eq!(
        unrun_reports[0].detail.as_deref(),
        Some("not run during this task")
    );
    let custom_reports = matching("custom");
    assert_eq!(custom_reports.len(), 1);
    assert_eq!(custom_reports[0].outcome, CheckOutcome::Passed);
}

#[tokio::test]
async fn run_check_rejects_review_task() {
    let root = TempDir::new("check-review");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("ok", "exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Review, workspace))
        .await
        .unwrap();
    let assignment = app.claim("muse").unwrap().unwrap();
    assert_eq!(assignment.task.id, task.id);
    assert!(assignment.checks.is_empty());

    let error = app
        .run_check("muse", &task.id, "ok", Duration::ZERO, None)
        .unwrap_err();
    assert!(matches!(
        error,
        AppError::Workspace(scv_call_workspace::WorkspaceError::ReadOnly)
    ));
    assert!(app.store().check_runs(&task.id).unwrap().is_empty());
}

#[tokio::test]
async fn run_check_rejects_unknown_name_and_other_assistant() {
    let root = TempDir::new("check-errors");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("ok", "exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let error = app
        .run_check("muse", &task.id, "missing", Duration::ZERO, None)
        .unwrap_err();
    assert!(matches!(error, AppError::UnknownCheck(ref name) if name == "missing"));
    let error = app
        .run_check("dots", &task.id, "ok", Duration::ZERO, None)
        .unwrap_err();
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &task.id));
    assert!(app.store().check_runs(&task.id).unwrap().is_empty());
}

#[tokio::test]
async fn assignment_lists_registered_checks_for_edit_and_resumed_claims() {
    let root = TempDir::new("check-assignment");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("lint", "exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();

    let first = app.claim("muse").unwrap().unwrap();
    assert_eq!(first.task.id, task.id);
    assert_eq!(first.checks, vec!["lint".to_string()]);

    app.store()
        .set_check(&workspace, sh_check("test", "exit 0"))
        .unwrap();
    let resumed = app.claim("muse").unwrap().unwrap();
    assert_eq!(resumed.task.id, task.id);
    assert_eq!(resumed.access, AccessMode::ReadWrite);
    assert_eq!(resumed.checks, vec!["lint".to_string(), "test".to_string()]);
}

#[tokio::test]
async fn run_check_wait_zero_returns_running_then_finished_without_rerun() {
    let root = TempDir::new("check-wait");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(
            &workspace,
            sh_check("slow", "echo run >> count.txt; sleep 1; exit 0"),
        )
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let first = app
        .run_check("muse", &task.id, "slow", Duration::ZERO, None)
        .unwrap();
    assert_eq!(first.name, "slow");
    assert!(matches!(first.progress, CheckProgress::Running));
    assert!(first.output.is_empty());

    let second = app
        .run_check("muse", &task.id, "slow", Duration::from_secs(5), None)
        .unwrap();
    let report = finished_report(&second);
    assert_eq!(report.name, "slow");
    assert_eq!(report.outcome, CheckOutcome::Passed);
    assert_eq!(report.detail, None);
    assert_eq!(run_count(&workspace), 1);
    let recorded = app.store().check_runs(&task.id).unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].outcome, CheckOutcome::Passed);
}

#[tokio::test]
async fn run_check_reports_combined_output_while_running() {
    let root = TempDir::new("check-progress");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(
            &workspace,
            sh_check(
                "slow",
                "echo first; echo warning >&2; while [ ! -f ../release ]; do sleep 0.05; done; echo second",
            ),
        )
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let deadline = Instant::now() + Duration::from_secs(15);
    let running = loop {
        let poll = app
            .run_check("muse", &task.id, "slow", Duration::from_millis(200), None)
            .unwrap();
        assert!(matches!(poll.progress, CheckProgress::Running));
        if poll.elapsed_secs >= 1
            && poll.output.contains("first")
            && poll.output.contains("warning")
        {
            break poll;
        }
        assert!(Instant::now() < deadline, "no live check output: {poll:?}");
    };
    assert!(!running.output.contains("second"));
    fs::write(root.path().join("release"), "").unwrap();
    let finished = app
        .run_check("muse", &task.id, "slow", Duration::from_secs(25), None)
        .unwrap();
    assert_eq!(finished_report(&finished).outcome, CheckOutcome::Passed);
    assert!(finished.elapsed_secs >= running.elapsed_secs);
    assert!(finished.output.contains("first"));
    assert!(finished.output.contains("second"));
}

#[tokio::test]
async fn run_check_since_returns_only_new_output() {
    let root = TempDir::new("check-since");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(
            &workspace,
            sh_check(
                "slow",
                "echo first; while [ ! -f ../one ]; do sleep 0.05; done; echo second; while [ ! -f ../two ]; do sleep 0.05; done; echo third",
            ),
        )
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let poll_until = |since: Option<u64>, want: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let poll = app
                .run_check("muse", &task.id, "slow", Duration::from_millis(100), since)
                .unwrap();
            assert!(matches!(poll.progress, CheckProgress::Running));
            if poll.output.contains(want) {
                return poll;
            }
            assert!(Instant::now() < deadline, "no {want:?}: {poll:?}");
        }
    };

    // Without since: today's tail, no dropped flag, plus a cursor.
    let first = poll_until(None, "first");
    assert_eq!(first.output, "first\n");
    assert_eq!(first.next, 6);
    assert_eq!(first.dropped, None);

    // With since and nothing new: empty page, cursor unchanged.
    let idle = app
        .run_check("muse", &task.id, "slow", Duration::ZERO, Some(first.next))
        .unwrap();
    assert_eq!(idle.output, "");
    assert_eq!(idle.next, first.next);
    assert_eq!(idle.dropped, Some(false));

    fs::write(root.path().join("one"), "").unwrap();
    let mut cursor = first.next;
    let second = loop {
        let poll = app
            .run_check(
                "muse",
                &task.id,
                "slow",
                Duration::from_millis(100),
                Some(cursor),
            )
            .unwrap();
        assert!(!poll.output.contains("first"), "{poll:?}");
        cursor = poll.next;
        if poll.output.contains("second") {
            break poll;
        }
    };
    assert_eq!(second.output, "second\n");
    assert_eq!(second.next, 13);

    fs::write(root.path().join("two"), "").unwrap();
    let finished = app
        .run_check(
            "muse",
            &task.id,
            "slow",
            Duration::from_secs(25),
            Some(second.next),
        )
        .unwrap();
    assert_eq!(finished_report(&finished).outcome, CheckOutcome::Passed);
    // The verdict keeps the whole bounded output.
    assert_eq!(finished.output, "first\nsecond\nthird\n");
    assert_eq!(finished.next, 19);
    assert_eq!(finished.dropped, None);
}

#[tokio::test]
async fn concurrent_run_check_attaches_to_running_check() {
    let root = TempDir::new("check-attach");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(
            &workspace,
            sh_check("slow", "echo run >> count.txt; sleep 1; exit 0"),
        )
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let first_app = app.clone();
    let first_task = task.id.clone();
    let first = std::thread::spawn(move || {
        first_app
            .run_check("muse", &first_task, "slow", Duration::from_secs(5), None)
            .unwrap()
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while run_count(&workspace) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(run_count(&workspace), 1, "check did not start");

    let second = app
        .run_check("muse", &task.id, "slow", Duration::from_secs(5), None)
        .unwrap();
    let first = first.join().unwrap();
    let first_report = finished_report(&first);
    let second_report = finished_report(&second);
    assert_eq!(first_report.outcome, CheckOutcome::Passed);
    assert_eq!(second_report.outcome, CheckOutcome::Passed);
    assert_eq!(run_count(&workspace), 1);
    assert_eq!(app.store().check_runs(&task.id).unwrap().len(), 1);
}

#[tokio::test]
async fn submit_rejects_running_check_with_check_running() {
    let root = TempDir::new("check-submit-running");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(
            &workspace,
            sh_check(
                "wait",
                "while [ ! -f release ]; do sleep 0.05; done; echo run >> count.txt; exit 0",
            ),
        )
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let first = app
        .run_check("muse", &task.id, "wait", Duration::ZERO, None)
        .unwrap();
    assert!(matches!(first.progress, CheckProgress::Running));

    let error = app
        .submit(
            "muse",
            &task.id,
            "done".to_string(),
            vec![CheckReport {
                name: "wait".to_string(),
                outcome: CheckOutcome::Passed,
                detail: None,
            }],
        )
        .unwrap_err();
    assert!(matches!(error, AppError::CheckRunning(ref name) if name == "wait"));
    let stored = app.store().get(&task.id).unwrap();
    assert_eq!(stored.state, TaskState::Accepted);
    assert!(stored.result.is_none());
    assert!(app.store().check_runs(&task.id).unwrap().is_empty());
    assert_eq!(entries_for_task(&app, &task.id), 1);

    fs::write(workspace.join("release"), "go").unwrap();
    wait_for_finished_entry(&app, &task.id, "wait");
    assert_eq!(run_count(&workspace), 1);

    let completed = app
        .submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let result = completed.result.as_ref().unwrap();
    let reports: Vec<&CheckReport> = result
        .checks
        .iter()
        .filter(|check| check.name == "wait")
        .collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].outcome, CheckOutcome::Passed);
    assert_eq!(reports[0].detail, None);
    assert_eq!(entries_for_task(&app, &task.id), 0);
}

#[tokio::test]
async fn submit_removes_task_check_entries() {
    let root = TempDir::new("check-submit-clears");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(
            &workspace,
            sh_check(
                "wait",
                "while [ ! -f release ]; do sleep 0.05; done; exit 0",
            ),
        )
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let first = app
        .run_check("muse", &task.id, "wait", Duration::ZERO, None)
        .unwrap();
    assert!(matches!(first.progress, CheckProgress::Running));
    fs::write(workspace.join("release"), "go").unwrap();
    wait_for_finished_entry(&app, &task.id, "wait");
    assert_eq!(entries_for_task(&app, &task.id), 1);

    let completed = app
        .submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    assert_eq!(entries_for_task(&app, &task.id), 0);
}

#[tokio::test]
async fn stale_check_detail_lists_a_path_with_spaces_only_once() {
    let root = TempDir::new("check-spaced-path");
    let (app, task) = claimed_check_task(&root).await;
    let run = app
        .run_check("muse", &task.id, "ok", CHECK_WAIT, None)
        .unwrap();
    assert_eq!(finished_report(&run).outcome, CheckOutcome::Passed);
    fs::write(task.workspace.join("release notes.txt"), "notes").unwrap();

    let submitted = app.submit("muse", &task.id, "done".into(), vec![]).unwrap();
    let result = submitted.result.unwrap();
    let report = result
        .checks
        .iter()
        .find(|report| report.name == "ok")
        .unwrap();
    assert_eq!(report.outcome, CheckOutcome::NotRun);
    let detail = report.detail.as_deref().unwrap();
    assert_eq!(detail.matches("release notes.txt").count(), 1, "{detail}");
}

#[tokio::test]
async fn submit_reports_workspace_changed_after_passing_check() {
    let root = TempDir::new("check-workspace-changed");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("ok", "exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let run = app
        .run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
        .unwrap();
    assert_eq!(finished_report(&run).outcome, CheckOutcome::Passed);
    fs::write(workspace.join("notes.txt"), "changed after the check\n").unwrap();

    let completed = app
        .submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let result = completed.result.as_ref().unwrap();
    let reports: Vec<&CheckReport> = result
        .checks
        .iter()
        .filter(|check| check.name == "ok")
        .collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].outcome, CheckOutcome::NotRun);
    assert!(
        reports[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("workspace changed after the run")),
        "{:?}",
        reports[0].detail
    );
}

#[cfg(target_os = "linux")]
pub(super) fn supports_landlock_v2() -> bool {
    use landlock::{ABI, Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr};

    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(ABI::V2))
        .is_ok()
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandboxed_registered_check_cannot_read_outside_workspace() {
    if !supports_landlock_v2() {
        return;
    }
    let root = TempDir::new("sandbox-check");
    let (app, task) = claimed_check_task(&root).await;
    fs::write(root.path().join("outside"), "outside-content").unwrap();
    app.store()
        .set_check(&task.workspace, sh_check("read", "LC_ALL=C cat ../outside"))
        .unwrap();
    let sandboxed = app.clone().with_sandbox(Some(SandboxPolicy {
        temp_dir: task.workspace.join(".scv-call-tmp").join(&task.id),
        cache_dir: task.workspace.join(".scv-call-cache"),
    }));
    let run = sandboxed
        .run_check("muse", &task.id, "read", CHECK_WAIT, None)
        .unwrap();
    assert_eq!(
        finished_report(&run).outcome,
        CheckOutcome::Failed,
        "{run:?}"
    );
    assert!(run.output.contains("Permission denied"), "{run:?}");
    assert!(!run.output.contains("outside-content"));

    let run = app
        .run_check("muse", &task.id, "read", CHECK_WAIT, None)
        .unwrap();
    assert_eq!(finished_report(&run).outcome, CheckOutcome::Passed);
    assert!(run.output.contains("outside-content"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shell_off_registered_check_runs_in_the_sandbox() {
    if !supports_landlock_v2() {
        return;
    }
    let root = TempDir::new("off-check");
    let (app, task) = claimed_check_task(&root).await;
    app.store()
        .set_assistant_shell("muse", scv_call_core::ShellMode::Off)
        .unwrap();
    fs::write(root.path().join("outside"), "outside-content").unwrap();
    app.store()
        .set_check(&task.workspace, sh_check("read", "LC_ALL=C cat ../outside"))
        .unwrap();
    let run = app
        .run_check("muse", &task.id, "read", CHECK_WAIT, None)
        .unwrap();
    assert_eq!(
        finished_report(&run).outcome,
        CheckOutcome::Failed,
        "{run:?}"
    );
    assert!(run.output.contains("Permission denied"), "{run:?}");
    assert!(!run.output.contains("outside-content"));
}

async fn claimed_check_task(root: &TempDir) -> (App, Task) {
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("ok", "exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    (app, task)
}

#[tokio::test]
async fn failed_spawn_invalidates_previous_success() {
    let root = TempDir::new("spawn-failure");
    let (app, task) = claimed_check_task(&root).await;
    let run = || {
        app.run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
            .unwrap()
    };
    assert_eq!(finished_report(&run()).outcome, CheckOutcome::Passed);
    app.fail_check_spawn.store(true, Ordering::Relaxed);
    assert_eq!(finished_report(&run()).outcome, CheckOutcome::NotRun);
    let reports = app.store.check_runs(&task.id).unwrap();
    assert_eq!(reports[0].outcome, CheckOutcome::NotRun);
    assert_eq!(reports[0].detail.as_deref(), Some("could not start"));
    assert!(read_check_fingerprint(app.store.state_dir(), &task.id, "ok").is_none());
    let done = app.submit("muse", &task.id, "done".into(), vec![]).unwrap();
    let result = done.result.unwrap();
    assert_eq!(result.checks[0].outcome, CheckOutcome::NotRun);
    assert_eq!(result.checks[0].detail.as_deref(), Some("could not start"));
}

fn resume_completed(app: &App, task: &Task) {
    use scv_call_core::collab::{Action, OwnerCmd};

    let receipt = app
        .store()
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: Some(task.epoch),
            request_id: None,
            action: Action::Resume("Look again.".into()),
        })
        .unwrap();
    assert_eq!(receipt.epoch, task.epoch + 1);
}

#[tokio::test]
async fn late_wake_delivery_does_not_settle_the_next_attempt() {
    let root = TempDir::new("wake-next-attempt");
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace))
        .await
        .unwrap();
    let (_, _, old) = app.prepare_rewake(&task.id).unwrap();
    app.claim("muse").unwrap().unwrap();
    app.submit("muse", &task.id, "done".into(), vec![]).unwrap();
    resume_completed(&app, &task);
    let (current, _, _pending) = app.prepare_rewake(&task.id).unwrap();
    assert_eq!(current.state, TaskState::WakeRequested);

    app.record_outcome(old.unwrap(), &WakeOutcome::Delivered { subscriptions: 1 })
        .unwrap();
    assert_eq!(
        app.store().get(&task.id).unwrap().state,
        TaskState::WakeRequested
    );
}

#[tokio::test]
async fn overlapping_wakes_prefer_delivery() {
    let root = TempDir::new("overlapping-wakes");
    let app = app_at(root.path());
    app.store
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("dots", TaskKind::Review, root.path().to_owned()))
        .await
        .unwrap();
    let first = app.begin_wake(&task.id);
    let (_, _, second) = app.prepare_rewake(&task.id).unwrap();
    app.record_outcome(second.unwrap(), &WakeOutcome::NoSubscription)
        .unwrap();
    let final_task = app
        .record_outcome(first, &WakeOutcome::Delivered { subscriptions: 1 })
        .unwrap();
    assert_eq!(final_task.state, TaskState::WakeDelivered);
    assert_eq!(
        app.task_activity(&task.id, 0).unwrap().last().unwrap().text,
        "wake_delivered"
    );
}

#[tokio::test]
async fn older_wake_is_only_used_when_delivery_beats_failure() {
    for delivered in [false, true] {
        let root = TempDir::new("older-wake");
        let app = app_at(root.path());
        app.store
            .register_assistant("dots", WakeMode::Poll)
            .unwrap();
        let (task, _) = app
            .create_task(new_task("dots", TaskKind::Review, root.path().to_owned()))
            .await
            .unwrap();
        let first = app.begin_wake(&task.id);
        let (_, _, second) = app.prepare_rewake(&task.id).unwrap();
        let success = WakeOutcome::Delivered { subscriptions: 2 };
        let failure = WakeOutcome::Failed {
            reason: "failed".into(),
        };
        let old = if delivered { &success } else { &failure };
        // An older delivery is recorded at once; an older failure is ignored.
        let after_old = if delivered {
            TaskState::WakeDelivered
        } else {
            TaskState::WakeRequested
        };
        assert_eq!(app.record_outcome(first, old).unwrap().state, after_old);
        let latest = if delivered { &failure } else { &success };
        assert_eq!(
            app.record_outcome(second.unwrap(), latest).unwrap().state,
            TaskState::WakeDelivered
        );
        assert_eq!(
            app.task_activity(&task.id, 0)
                .unwrap()
                .iter()
                .filter(|e| e.text == "wake_delivered")
                .count(),
            1
        );
        assert!(app.task_locks.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn wake_result_waits_for_claim_activity_and_does_not_append_after_acceptance() {
    let root = TempDir::new("wake-claim-order");
    let app = app_at(root.path());
    app.store
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("dots", TaskKind::Review, root.path().to_owned()))
        .await
        .unwrap();
    let attempt = app.begin_wake(&task.id);
    let lock = app.task_lock(&task.id);
    let guard = lock.lock();
    let peer = app.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        tx.send(()).unwrap();
        let result = peer
            .record_outcome(attempt, &WakeOutcome::Delivered { subscriptions: 1 })
            .unwrap();
        tx.send(()).unwrap();
        result
    });
    rx.recv().unwrap();
    assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    assert_eq!(
        app.store.get(&task.id).unwrap().state,
        TaskState::WakeRequested
    );
    app.store.claim_next("dots").unwrap().unwrap();
    app.record_activity(&task.id, "dots", ActivityKind::State, "accepted")
        .unwrap();
    drop(guard);
    assert_eq!(worker.join().unwrap().state, TaskState::Accepted);
    assert_eq!(
        app.task_activity(&task.id, 0).unwrap().last().unwrap().text,
        "accepted"
    );
}

#[tokio::test]
async fn review_cannot_resume_or_submit_before_snapshot_is_ready() {
    let root = TempDir::new("claim-pending");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let app = app_at(root.path());
    app.store
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("dots", TaskKind::Review, workspace))
        .await
        .unwrap();
    let lock = app.task_lock(&task.id);
    let guard = lock.lock();
    let other = app.clone();
    let claiming = std::thread::spawn(move || other.claim("dots").unwrap().unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.store.get(&task.id).unwrap().state != TaskState::Accepted {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    let peer = app_at(root.path());
    assert!(
        peer.claim("dots")
            .unwrap_err()
            .to_string()
            .contains("retry")
    );
    assert!(
        peer.submit("dots", &task.id, "early".into(), vec![])
            .unwrap_err()
            .to_string()
            .contains("retry")
    );
    assert_eq!(app.store.get(&task.id).unwrap().state, TaskState::Accepted);
    drop(guard);
    assert!(!claiming.join().unwrap().resumed);
    assert!(peer.claim("dots").unwrap().unwrap().resumed);
    assert_eq!(
        peer.submit("dots", &task.id, "done".into(), vec![])
            .unwrap()
            .state,
        TaskState::Completed
    );
}

#[tokio::test]
async fn resumed_review_cannot_submit_against_the_previous_epoch_snapshot() {
    let root = TempDir::new("resume-snapshot-pending");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("dots", TaskKind::Review, workspace.clone()))
        .await
        .unwrap();
    app.claim("dots").unwrap().unwrap();
    app.submit("dots", &task.id, "first".into(), vec![])
        .unwrap();
    fs::write(workspace.join("notes.txt"), "between attempts").unwrap();
    resume_completed(&app, &task);

    let lock = app.task_lock(&task.id);
    let guard = lock.lock();
    let other = app.clone();
    let claiming = std::thread::spawn(move || other.claim("dots"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.store().get(&task.id).unwrap().state != TaskState::Accepted {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    let peer = app_at(root.path());
    let early = peer.submit("dots", &task.id, "early".into(), vec![]);
    drop(guard);
    claiming.join().unwrap().unwrap().unwrap();
    assert!(early.unwrap_err().to_string().contains("retry"));
    let done = peer
        .submit("dots", &task.id, "second".into(), vec![])
        .unwrap();
    assert_eq!(done.result.unwrap().checks[0].outcome, CheckOutcome::Passed);
}

#[tokio::test]
async fn cancelled_during_claim_does_not_append_accepted() {
    let root = TempDir::new("cancel-claim");
    let app = app_at(root.path());
    app.store
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("dots", TaskKind::Review, root.path().to_owned()))
        .await
        .unwrap();
    let lock = app.task_lock(&task.id);
    let guard = lock.lock();
    let other = app.clone();
    let claiming = std::thread::spawn(move || other.claim("dots").unwrap().unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.store.get(&task.id).unwrap().state != TaskState::Accepted {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    app_at(root.path()).cancel(&task.id).unwrap();
    drop(guard);
    assert_eq!(claiming.join().unwrap().task.state, TaskState::Cancelled);
    assert_eq!(
        app.task_activity(&task.id, 0).unwrap().last().unwrap().text,
        "cancelled"
    );
}

#[tokio::test]
async fn submit_invalidates_changed_check_definition() {
    let root = TempDir::new("changed-definition");
    let (app, task) = claimed_check_task(&root).await;
    let run = app
        .run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
        .unwrap();
    assert_eq!(finished_report(&run).outcome, CheckOutcome::Passed);
    app.store()
        .set_check(&task.workspace, sh_check("ok", "exit 1"))
        .unwrap();
    let completed = app.submit("muse", &task.id, "done".into(), vec![]).unwrap();
    assert_eq!(
        completed.result.unwrap().checks[0].outcome,
        CheckOutcome::NotRun
    );
}

#[tokio::test]
async fn submit_invalidates_legacy_check_fingerprint() {
    let root = TempDir::new("legacy-definition");
    let (app, task) = claimed_check_task(&root).await;
    let run = app
        .run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
        .unwrap();
    assert_eq!(finished_report(&run).outcome, CheckOutcome::Passed);
    let path = check_fingerprint_path(app.store().state_dir(), &task.id, "ok").unwrap();
    let mut stored: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    stored.as_object_mut().unwrap().remove("def_sha256");
    fs::write(path, serde_json::to_vec(&stored).unwrap()).unwrap();
    let completed = app.submit("muse", &task.id, "done".into(), vec![]).unwrap();
    assert_eq!(
        completed.result.unwrap().checks[0].outcome,
        CheckOutcome::NotRun
    );
}

#[tokio::test]
async fn resumed_check_does_not_consume_a_previous_epoch_result_after_peer_submit() {
    let root = TempDir::new("check-next-attempt");
    let (app, task) = claimed_check_task(&root).await;
    app.store()
        .set_check(&task.workspace, sh_check("ok", "test ! -f release"))
        .unwrap();
    app.run_check("muse", &task.id, "ok", Duration::ZERO, None)
        .unwrap();
    wait_for_finished_entry(&app, &task.id, "ok");
    let peer = app_at(root.path());
    let first = peer
        .submit("muse", &task.id, "first".into(), vec![])
        .unwrap();
    assert_eq!(
        first.result.unwrap().checks[0].outcome,
        CheckOutcome::Passed
    );

    resume_completed(&peer, &task);
    fs::write(task.workspace.join("release"), "ready").unwrap();
    app.claim("muse").unwrap().unwrap();
    assert!(app.store().check_runs(&task.id).unwrap().is_empty());
    let run = app
        .run_check("muse", &task.id, "ok", CHECK_WAIT, None)
        .unwrap();
    assert_eq!(finished_report(&run).outcome, CheckOutcome::Failed);
}

#[tokio::test]
async fn changed_definition_skips_unconsumed_result() {
    let root = TempDir::new("changed-unconsumed");
    let (app, task) = claimed_check_task(&root).await;
    app.run_check("muse", &task.id, "ok", Duration::ZERO, None)
        .unwrap();
    wait_for_finished_entry(&app, &task.id, "ok");
    app.store()
        .set_check(&task.workspace, sh_check("ok", "exit 1"))
        .unwrap();
    let run = app
        .run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
        .unwrap();
    assert_eq!(finished_report(&run).outcome, CheckOutcome::Failed);
}

#[tokio::test]
async fn submit_keeps_passing_check_when_workspace_is_unchanged() {
    let root = TempDir::new("check-workspace-unchanged");
    let (app, task) = claimed_check_task(&root).await;
    let run = app
        .run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
        .unwrap();
    assert_eq!(finished_report(&run).outcome, CheckOutcome::Passed);

    let completed = app
        .submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let result = completed.result.as_ref().unwrap();
    let reports: Vec<&CheckReport> = result
        .checks
        .iter()
        .filter(|check| check.name == "ok")
        .collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].outcome, CheckOutcome::Passed);
    assert_eq!(reports[0].detail, None);
}

#[tokio::test]
async fn run_check_marks_direct_fingerprint_change_during_run_as_not_run() {
    let root = TempDir::new("check-fingerprint-during");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(
            &workspace,
            sh_check(
                "wait",
                "touch started; while [ ! -f release ]; do sleep 0.05; done; exit 0",
            ),
        )
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let first = app
        .run_check("muse", &task.id, "wait", Duration::ZERO, None)
        .unwrap();
    assert!(matches!(first.progress, CheckProgress::Running));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !workspace.join("started").exists() {
        assert!(Instant::now() < deadline, "check did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Bypass TaskWorkspace so only the workspace fingerprint changes (generation stays 0).
    fs::write(workspace.join("notes.txt"), "changed directly during run\n").unwrap();
    assert!(
        !root
            .path()
            .join("state")
            .join("write-gen")
            .join(&task.id)
            .exists()
    );
    fs::write(workspace.join("release"), "go").unwrap();
    wait_for_finished_entry(&app, &task.id, "wait");

    let finished = app
        .run_check("muse", &task.id, "wait", Duration::from_secs(5), None)
        .unwrap();
    let report = finished_report(&finished);
    assert_eq!(report.outcome, CheckOutcome::NotRun);
    assert!(
        report
            .detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("workspace changed during the run")),
        "{:?}",
        report.detail
    );
    // The detail says why: only the tree digest changed, naming the path.
    assert_eq!(
        report.detail.as_deref(),
        Some("workspace changed during the run: tree digest changed: notes.txt")
    );

    let completed = app
        .submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap();
    let result = completed.result.as_ref().unwrap();
    let reports: Vec<&CheckReport> = result
        .checks
        .iter()
        .filter(|check| check.name == "wait")
        .collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].outcome, CheckOutcome::NotRun);
    assert!(
        reports[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("workspace changed during the run")),
        "{:?}",
        reports[0].detail
    );
}

#[tokio::test]
async fn run_check_marks_gitignored_wrapper_write_during_run_as_not_run() {
    let root = TempDir::new("check-generation-during");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(
            &workspace,
            sh_check(
                "wait",
                "touch started; while [ ! -f release ]; do sleep 0.05; done; exit 0",
            ),
        )
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let first = app
        .run_check("muse", &task.id, "wait", Duration::ZERO, None)
        .unwrap();
    assert!(matches!(first.progress, CheckProgress::Running));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !workspace.join("started").exists() {
        assert!(Instant::now() < deadline, "check did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Write only to a gitignored file via TaskWorkspace so only the write generation changes.
    let task_workspace = app.workspace("muse", &task.id).unwrap();
    task_workspace
        .write_file("ignored.bin", "ignored during run\n")
        .unwrap();
    fs::write(workspace.join("release"), "go").unwrap();
    wait_for_finished_entry(&app, &task.id, "wait");

    let finished = app
        .run_check("muse", &task.id, "wait", Duration::from_secs(5), None)
        .unwrap();
    let report = finished_report(&finished);
    assert_eq!(report.outcome, CheckOutcome::NotRun);
    assert!(
        report
            .detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("workspace changed during the run")),
        "{:?}",
        report.detail
    );
    // The detail names the bumping tool and path; the digest did not change.
    let detail = report.detail.as_deref().unwrap();
    assert!(
        detail.starts_with(
            "workspace changed during the run: write generation 0 -> 2, last by write_file ignored.bin at "
        ),
        "{detail}"
    );
    assert!(!detail.contains("tree digest"), "{detail}");

    let completed = app
        .submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap();
    let result = completed.result.as_ref().unwrap();
    let reports: Vec<&CheckReport> = result
        .checks
        .iter()
        .filter(|check| check.name == "wait")
        .collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].outcome, CheckOutcome::NotRun);
    assert!(
        reports[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("workspace changed during the run")),
        "{:?}",
        reports[0].detail
    );
}

#[tokio::test]
async fn failed_write_generation_persist_refuses_workspace_write() {
    let root = TempDir::new("check-generation-fail");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    // Block <state>/write-gen with a regular file so persisting the generation fails.
    fs::write(root.path().join("state").join("write-gen"), "not-a-dir").unwrap();

    let task_workspace = app.workspace("muse", &task.id).unwrap();
    assert!(
        task_workspace
            .write_file("notes.txt", "must not be written\n")
            .is_err()
    );
    assert!(
        task_workspace
            .replace_in_file("notes.txt", "initial", "must not change")
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(workspace.join("notes.txt")).unwrap(),
        "initial\n"
    );
}

#[tokio::test]
async fn write_file_to_gitignored_path_after_passing_check_is_not_run_at_submit() {
    let root = TempDir::new("check-ignored-after");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("ok", "exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let run = app
        .run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
        .unwrap();
    assert_eq!(finished_report(&run).outcome, CheckOutcome::Passed);

    let task_workspace = app.workspace("muse", &task.id).unwrap();
    task_workspace
        .write_file("ignored.bin", "ignored change\n")
        .unwrap();

    let completed = app
        .submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let result = completed.result.as_ref().unwrap();
    let reports: Vec<&CheckReport> = result
        .checks
        .iter()
        .filter(|check| check.name == "ok")
        .collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].outcome, CheckOutcome::NotRun);
    assert!(
        reports[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("workspace changed after the run")),
        "{:?}",
        reports[0].detail
    );
    // The detail names the write tool that bumped the generation.
    let detail = reports[0].detail.as_deref().unwrap();
    assert!(
        detail.contains(", last by write_file ignored.bin at "),
        "{detail}"
    );
    assert!(!detail.contains("tree digest"), "{detail}");
}

#[tokio::test]
async fn write_generation_survives_app_restart() {
    let root = TempDir::new("check-generation-restart");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let task = {
        let app = app_at(root.path());
        app.store()
            .register_assistant("muse", WakeMode::Poll)
            .unwrap();
        app.store()
            .set_check(&workspace, sh_check("ok", "exit 0"))
            .unwrap();
        let (task, _) = app
            .create_task(new_task("muse", TaskKind::Edit, workspace))
            .await
            .unwrap();
        app.claim("muse").unwrap().unwrap();

        let run = app
            .run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
            .unwrap();
        assert_eq!(finished_report(&run).outcome, CheckOutcome::Passed);

        let task_workspace = app.workspace("muse", &task.id).unwrap();
        task_workspace.write_file("ignored.bin", "one\n").unwrap();
        task_workspace
            .replace_in_file("ignored.bin", "one", "two")
            .unwrap();
        let generation_path = root.path().join("state").join("write-gen").join(&task.id);
        assert!(generation_path.is_file());
        let generation_file = fs::read_to_string(&generation_path).unwrap();
        assert_eq!(
            generation_file.lines().next(),
            Some("4"),
            "two bumps per write"
        );
        assert!(
            generation_file
                .lines()
                .nth(1)
                .is_some_and(|note| note.starts_with("edit_file ignored.bin at ")),
            "last-bump note: {generation_file:?}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(generation_path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let file_mode = fs::metadata(&generation_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }
        task
    };

    let reopened = app_at(root.path());
    let completed = reopened
        .submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap();
    let result = completed.result.as_ref().unwrap();
    let reports: Vec<&CheckReport> = result
        .checks
        .iter()
        .filter(|check| check.name == "ok")
        .collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].outcome, CheckOutcome::NotRun);
    assert!(
        reports[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("workspace changed after the run")),
        "{:?}",
        reports[0].detail
    );
}

#[tokio::test]
async fn run_finishing_after_task_terminal_leaves_no_entry() {
    let root = TempDir::new("check-terminal-finish");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(
            &workspace,
            sh_check(
                "wait",
                "while [ ! -f release ]; do sleep 0.05; done; exit 0",
            ),
        )
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let first = app
        .run_check("muse", &task.id, "wait", Duration::ZERO, None)
        .unwrap();
    assert!(matches!(first.progress, CheckProgress::Running));
    let cancelled = app.cancel(&task.id).unwrap();
    assert_eq!(cancelled.state, TaskState::Cancelled);
    assert_eq!(entries_for_task(&app, &task.id), 0);

    fs::write(workspace.join("release"), "go").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let recorded = app.store().check_runs(&task.id).unwrap().len() == 1;
        if recorded && entries_for_task(&app, &task.id) == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "background check did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test]
async fn run_check_rejects_task_while_submitting() {
    let root = TempDir::new("check-submitting");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("ok", "echo run >> count.txt; exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    app.checks.lock().submitting.insert(task.id.clone());
    let error = app
        .run_check("muse", &task.id, "ok", Duration::ZERO, None)
        .unwrap_err();
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &task.id));
    assert_eq!(run_count(&workspace), 0);
    assert_eq!(entries_for_task(&app, &task.id), 0);
    app.checks.lock().submitting.remove(&task.id);
}

#[tokio::test]
async fn run_check_after_completed_task_is_not_claimed_and_does_not_start() {
    let root = TempDir::new("check-completed");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("ok", "echo run >> count.txt; exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let completed = app
        .submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let error = app
        .run_check("muse", &task.id, "ok", Duration::ZERO, None)
        .unwrap_err();
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &task.id));
    assert_eq!(run_count(&workspace), 0);
    assert_eq!(entries_for_task(&app, &task.id), 0);
}

#[tokio::test]
async fn failed_submit_releases_submitting_marker() {
    let root = TempDir::new("check-submit-marker-error");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("ok", "exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    fs::remove_dir_all(&workspace).unwrap();
    let error = app
        .submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap_err();
    assert!(matches!(error, AppError::Store(_)));
    assert!(!app.checks.lock().submitting.contains(&task.id));
}

#[tokio::test]
async fn claim_succeeds_when_registered_checks_cannot_be_listed() {
    let root = TempDir::new("check-claim-missing-workspace");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("lint", "exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();

    fs::remove_dir_all(&workspace).unwrap();
    assert!(app.store().list_checks(&workspace).is_err());
    let assignment = app
        .claim("muse")
        .unwrap()
        .expect("claim should survive a failed check listing");
    assert_eq!(assignment.task.id, task.id);
    assert_eq!(assignment.access, AccessMode::ReadWrite);
    assert!(assignment.checks.is_empty());
}

fn waiters_for(app: &App, task_id: &str, check_name: &str) -> Option<usize> {
    let key = (task_id.to_string(), check_name.to_string());
    let state = app.checks.lock();
    match state.entries.get(&key) {
        Some(CheckEntry::Running { waiters, .. }) | Some(CheckEntry::Finished { waiters, .. }) => {
            Some(*waiters)
        }
        None => None,
    }
}

#[tokio::test]
async fn cancel_waits_for_an_in_flight_write_and_task_locks_are_released() {
    let root = TempDir::new("workspace-lock-cancel");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    // Hold the task lock as a write would, and cancel from another thread:
    // the cancel must not finish while the lock is held.
    let held = app.task_lock(&task.id);
    let guard = held.lock();
    let (tx, rx) = std::sync::mpsc::channel();
    let cancelling = {
        let app = app.clone();
        let id = task.id.clone();
        std::thread::spawn(move || {
            let outcome = app.cancel(&id);
            tx.send(()).unwrap();
            outcome
        })
    };
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(300))
            .is_err(),
        "cancel finished while a write held the task lock"
    );
    drop(guard);
    drop(held);
    cancelling.join().unwrap().unwrap();

    // Unknown ids and finished tasks leave no entry behind.
    let _ = app.submit("muse", "t_unknown", "x".to_string(), Vec::new());
    let stale = app.workspace("muse", &task.id);
    if let Ok(stale) = stale {
        let _ = stale.write_file("late.txt", "no\n");
    }
    assert!(app.task_locks.lock().unwrap().is_empty());
}

#[tokio::test]
async fn workspace_writes_after_submit_or_cancel_are_not_claimed() {
    let root = TempDir::new("workspace-lock");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();
    let stale = app.workspace("muse", &task.id).unwrap();
    app.submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap();
    let error = stale
        .write_file("after.txt", "must not be written\n")
        .unwrap_err();
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &task.id));
    let error = stale
        .replace_in_file("notes.txt", "initial", "changed")
        .unwrap_err();
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &task.id));
    assert!(!workspace.join("after.txt").exists());
    assert_eq!(
        fs::read_to_string(workspace.join("notes.txt")).unwrap(),
        "initial\n"
    );

    let (cancelled_task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();
    let stale = app.workspace("muse", &cancelled_task.id).unwrap();
    app.cancel(&cancelled_task.id).unwrap();
    let error = stale.write_file("after-cancel.txt", "no\n").unwrap_err();
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &cancelled_task.id));
    assert!(!workspace.join("after-cancel.txt").exists());

    let (submitting_task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();
    let workspace_handle = app.workspace("muse", &submitting_task.id).unwrap();
    app.checks
        .lock()
        .submitting
        .insert(submitting_task.id.clone());
    let error = workspace_handle
        .write_file("during-submit.txt", "no\n")
        .unwrap_err();
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &submitting_task.id));
    app.checks.lock().submitting.remove(&submitting_task.id);
    assert!(!workspace.join("during-submit.txt").exists());
}

#[tokio::test]
async fn wake_state_activity_records_delivered_failed_and_rewake() {
    let root = TempDir::new("wake-activity");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    let (task, outcome) = app
        .create_task(new_task("muse", TaskKind::Review, workspace.clone()))
        .await
        .unwrap();
    assert!(matches!(outcome, WakeOutcome::Failed { .. }));
    assert_eq!(task.state, TaskState::WakeFailed);
    let entries = app.task_activity(&task.id, 0).unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| entry.kind == ActivityKind::State && entry.text == "wake_requested")
    );
    assert!(entries.iter().any(|entry| {
        entry.kind == ActivityKind::State && entry.text.starts_with("wake_failed: ")
    }));

    let (rewoken, outcome) = app.rewake(&task.id).await.unwrap();
    assert!(matches!(outcome, WakeOutcome::Failed { .. }));
    assert_eq!(rewoken.state, TaskState::WakeFailed);
    let entries = app.task_activity(&task.id, 0).unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry.kind == ActivityKind::State && entry.text == "wake_requested")
            .count(),
        2
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| {
                entry.kind == ActivityKind::State && entry.text.starts_with("wake_failed: ")
            })
            .count(),
        2
    );

    let stored = app
        .store()
        .create(new_task("muse", TaskKind::Review, workspace.clone()))
        .unwrap();
    let stored = app
        .store()
        .transition(&stored.id, TaskState::WakeRequested, None)
        .unwrap();
    let delivered = app
        .record_outcome_inner(stored, &WakeOutcome::Delivered { subscriptions: 1 })
        .unwrap();
    assert_eq!(delivered.state, TaskState::WakeDelivered);
    let entries = app.task_activity(&delivered.id, 0).unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| entry.kind == ActivityKind::State && entry.text == "wake_delivered")
    );

    let stored = app
        .store()
        .create(new_task("muse", TaskKind::Review, workspace))
        .unwrap();
    let stored = app
        .store()
        .transition(&stored.id, TaskState::WakeRequested, None)
        .unwrap();
    let failed = app
        .record_outcome_inner(stored, &WakeOutcome::NoSubscription)
        .unwrap();
    assert_eq!(failed.state, TaskState::WakeFailed);
    let entries = app.task_activity(&failed.id, 0).unwrap();
    assert!(entries.iter().any(|entry| {
        entry.kind == ActivityKind::State && entry.text == "wake_failed: no subscription"
    }));
}

#[tokio::test]
async fn wake_report_is_recorded_in_activity_and_history() {
    let root = TempDir::new("wake-report");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();

    let delivered_report = scv_call_wake::WakeReport {
        host: "hooks.example.com".into(),
        status: Some(204),
        error: None,
        attempts: 1,
    };
    let stored = app
        .store()
        .create(new_task("muse", TaskKind::Review, workspace.clone()))
        .unwrap();
    let stored = app
        .store()
        .transition(&stored.id, TaskState::WakeRequested, None)
        .unwrap();
    let delivered = app
        .record_outcome_inner_reported(
            stored,
            &WakeOutcome::Delivered { subscriptions: 1 },
            Some(&delivered_report),
        )
        .unwrap();
    assert_eq!(delivered.state, TaskState::WakeDelivered);
    let entries = app.task_activity(&delivered.id, 0).unwrap();
    assert!(entries.iter().any(|entry| {
        entry.kind == ActivityKind::State
            && entry.text == "wake_delivered: 204 from hooks.example.com"
    }));
    let last = delivered.history.last().unwrap();
    assert_eq!(last.note.as_deref(), Some("204 from hooks.example.com"));

    let failed_report = scv_call_wake::WakeReport {
        host: "hooks.example.com".into(),
        status: None,
        error: Some("timeout"),
        attempts: 5,
    };
    let stored = app
        .store()
        .create(new_task("muse", TaskKind::Review, workspace))
        .unwrap();
    let stored = app
        .store()
        .transition(&stored.id, TaskState::WakeRequested, None)
        .unwrap();
    let failed = app
        .record_outcome_inner_reported(
            stored,
            &WakeOutcome::Failed {
                reason: "all webhook deliveries failed".into(),
            },
            Some(&failed_report),
        )
        .unwrap();
    assert_eq!(failed.state, TaskState::WakeFailed);
    let entries = app.task_activity(&failed.id, 0).unwrap();
    assert!(entries.iter().any(|entry| {
        entry.kind == ActivityKind::State
            && entry.text
                == "wake_failed: all webhook deliveries failed (timeout from hooks.example.com)"
    }));
    let last = failed.history.last().unwrap();
    assert_eq!(
        last.note.as_deref(),
        Some("all webhook deliveries failed (timeout from hooks.example.com)")
    );
}

#[tokio::test]
async fn submit_warns_and_keeps_state_when_activity_cannot_be_recorded() {
    let root = TempDir::new("activity-warning");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();

    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();
    let activity_path = root
        .path()
        .join("state")
        .join("activity")
        .join(format!("{}.jsonl", task.id));
    fs::remove_file(&activity_path).unwrap();
    fs::create_dir(&activity_path).unwrap();
    let completed = app
        .submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    assert!(completed.result.is_some());

    let (review_task, _) = app
        .create_task(new_task("muse", TaskKind::Review, workspace))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();
    let activity_path = root
        .path()
        .join("state")
        .join("activity")
        .join(format!("{}.jsonl", review_task.id));
    fs::remove_file(&activity_path).unwrap();
    fs::create_dir(&activity_path).unwrap();
    let snapshot_path = root
        .path()
        .join("state")
        .join("snapshots")
        .join(format!("{}.json", review_task.id));
    fs::remove_file(snapshot_path).unwrap();
    let failed = app
        .submit("muse", &review_task.id, "summary".to_string(), Vec::new())
        .unwrap();
    assert_eq!(failed.state, TaskState::Failed);
    assert!(failed.result.is_some());
}

#[tokio::test]
async fn run_check_record_failure_returns_not_run_and_leaves_no_fingerprint() {
    let root = TempDir::new("check-record-failure");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("ok", "echo run >> count.txt; exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();
    fs::write(root.path().join("state").join("check-runs"), "not-a-dir").unwrap();

    let run = app
        .run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
        .unwrap();
    let report = finished_report(&run);
    assert_eq!(report.outcome, CheckOutcome::NotRun);
    let detail = report.detail.as_deref().unwrap_or_default();
    assert!(detail.contains("could not record check run"), "{detail}");
    let fingerprint = root
        .path()
        .join("state")
        .join("check-snapshots")
        .join(&task.id)
        .join("ok.json");
    assert!(!fingerprint.exists());
    assert_eq!(run_count(&workspace), 1);
}

#[tokio::test]
async fn run_check_fingerprint_failure_returns_not_run_and_records_not_run() {
    let root = TempDir::new("check-fingerprint-failure");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("ok", "echo run >> count.txt; exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();
    fs::write(
        root.path().join("state").join("check-snapshots"),
        "not-a-dir",
    )
    .unwrap();

    let run = app
        .run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
        .unwrap();
    let report = finished_report(&run);
    assert_eq!(report.outcome, CheckOutcome::NotRun);
    let detail = report.detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("could not save check fingerprint"),
        "{detail}"
    );
    let recorded = app.store().check_runs(&task.id).unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].outcome, CheckOutcome::NotRun);
    let fingerprint = root
        .path()
        .join("state")
        .join("check-snapshots")
        .join(&task.id)
        .join("ok.json");
    assert!(!fingerprint.exists());

    let completed = app
        .submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap();
    let result = completed.result.as_ref().unwrap();
    let reports: Vec<&CheckReport> = result
        .checks
        .iter()
        .filter(|check| check.name == "ok")
        .collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].outcome, CheckOutcome::NotRun);
    let submitted = reports[0].detail.as_deref().unwrap_or_default();
    assert!(
        submitted.contains("could not save check fingerprint"),
        "submit must keep the recorded reason: {submitted}"
    );
}

#[tokio::test]
async fn run_check_does_not_start_when_generation_is_unavailable() {
    let root = TempDir::new("check-generation-unavailable");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("ok", "echo run >> count.txt; exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();
    fs::write(root.path().join("state").join("write-gen"), "not-a-dir").unwrap();

    let run = app
        .run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
        .unwrap();
    let report = finished_report(&run);
    assert_eq!(report.outcome, CheckOutcome::NotRun);
    let detail = report.detail.as_deref().unwrap_or_default();
    assert!(detail.contains("write generation"), "{detail}");
    assert!(detail.contains("write-gen"), "{detail}");
    assert_eq!(run_count(&workspace), 0);
    let recorded = app.store().check_runs(&task.id).unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].outcome, CheckOutcome::NotRun);
}

#[cfg(unix)]
#[tokio::test]
async fn run_check_does_not_start_when_fingerprint_is_unavailable() {
    use std::os::unix::ffi::OsStrExt;

    let root = TempDir::new("check-fingerprint-unavailable");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(&workspace, sh_check("ok", "echo run >> count.txt; exit 0"))
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();
    fs::write(
        workspace.join(std::ffi::OsStr::from_bytes(b"bad-\xff-name")),
        "x",
    )
    .unwrap();

    let run = app
        .run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
        .unwrap();
    let report = finished_report(&run);
    assert_eq!(report.outcome, CheckOutcome::NotRun);
    let detail = report.detail.as_deref().unwrap_or_default();
    assert!(detail.contains("workspace snapshot"), "{detail}");
    assert!(detail.contains("non-UTF-8"), "{detail}");
    assert_eq!(run_count(&workspace), 0);
}

#[tokio::test]
async fn run_check_command_includes_open_and_run_error_details() {
    let root = TempDir::new("check-open-run-details");
    let missing = root.path().join("missing-workspace");
    let definition = sh_check("ok", "exit 0");
    let (open_report, _, open_end) = run_check_command(
        "ok",
        &missing,
        &definition,
        || false,
        CheckOutput::default(),
        None,
    );
    assert_eq!(open_report.outcome, CheckOutcome::NotRun);
    assert_eq!(open_end, None);
    let detail = open_report.detail.as_deref().unwrap_or_default();
    assert!(detail.contains("could not open workspace"), "{detail}");
    assert!(detail.contains("missing-workspace"), "{detail}");

    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let missing_program = CheckDef {
        name: "missing-bin".to_string(),
        argv: vec!["/nonexistent/scv-call-test-check-binary".to_string()],
        timeout_secs: 30,
        env_pass: Vec::new(),
    };
    let (run_report, _, run_end) = run_check_command(
        "missing-bin",
        &workspace,
        &missing_program,
        || false,
        CheckOutput::default(),
        None,
    );
    assert_eq!(run_report.outcome, CheckOutcome::NotRun);
    assert_eq!(run_end, None);
    let detail = run_report.detail.as_deref().unwrap_or_default();
    assert!(detail.contains("could not start check"), "{detail}");
    assert!(detail.contains("No such file or directory"), "{detail}");
}

#[tokio::test]
async fn run_check_waiter_returns_not_claimed_when_task_is_cancelled() {
    let root = TempDir::new("check-waiter-cancel");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(
            &workspace,
            sh_check(
                "wait",
                "while [ ! -f release ]; do sleep 0.05; done; exit 0",
            ),
        )
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let first = app
        .run_check("muse", &task.id, "wait", Duration::ZERO, None)
        .unwrap();
    assert!(matches!(first.progress, CheckProgress::Running));
    let waiter_app = app.clone();
    let waiter_task = task.id.clone();
    let waiter = std::thread::spawn(move || {
        waiter_app.run_check("muse", &waiter_task, "wait", Duration::from_secs(10), None)
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while waiters_for(&app, &task.id, "wait") != Some(1) {
        assert!(Instant::now() < deadline, "waiter did not attach");
        std::thread::sleep(Duration::from_millis(10));
    }
    let cancelled = app.cancel(&task.id).unwrap();
    assert_eq!(cancelled.state, TaskState::Cancelled);
    let result = waiter.join().unwrap();
    assert!(
        matches!(result, Err(AppError::NotClaimed(ref id)) if id == &task.id),
        "unexpected waiter result: {result:?}"
    );
    assert_eq!(entries_for_task(&app, &task.id), 0);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let runs = app.store().check_runs(&task.id).unwrap();
        if runs.len() == 1 && entries_for_task(&app, &task.id) == 0 {
            assert_eq!(runs[0].outcome, CheckOutcome::NotRun);
            assert_eq!(runs[0].detail.as_deref(), Some("task cancelled"));
            break;
        }
        assert!(Instant::now() < deadline, "background check did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test]
async fn run_check_waiter_counts_are_released_on_timeout_and_finish() {
    let root = TempDir::new("check-waiter-raii");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(
            &workspace,
            sh_check("slow", "echo run >> count.txt; sleep 1; exit 0"),
        )
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let first = app
        .run_check("muse", &task.id, "slow", Duration::ZERO, None)
        .unwrap();
    assert!(matches!(first.progress, CheckProgress::Running));
    assert_eq!(waiters_for(&app, &task.id, "slow"), Some(0));
    let second = app
        .run_check("muse", &task.id, "slow", Duration::from_secs(5), None)
        .unwrap();
    assert_eq!(finished_report(&second).outcome, CheckOutcome::Passed);
    assert_eq!(entries_for_task(&app, &task.id), 0);
}

#[tokio::test]
async fn run_check_waiter_guard_releases_on_early_submitting_error() {
    let root = TempDir::new("check-waiter-guard");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(
            &workspace,
            sh_check(
                "wait",
                "while [ ! -f release ]; do sleep 0.05; done; exit 0",
            ),
        )
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let first = app
        .run_check("muse", &task.id, "wait", Duration::ZERO, None)
        .unwrap();
    assert!(matches!(first.progress, CheckProgress::Running));
    let waiter_app = app.clone();
    let waiter_task = task.id.clone();
    let waiter = std::thread::spawn(move || {
        waiter_app.run_check("muse", &waiter_task, "wait", Duration::from_secs(10), None)
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while waiters_for(&app, &task.id, "wait") != Some(1) {
        assert!(Instant::now() < deadline, "waiter did not attach");
        std::thread::sleep(Duration::from_millis(10));
    }
    {
        let mut state = app.checks.lock();
        state.submitting.insert(task.id.clone());
        app.checks.ready.notify_all();
    }
    let result = waiter.join().unwrap();
    assert!(matches!(result, Err(AppError::NotClaimed(_))));
    assert_eq!(waiters_for(&app, &task.id, "wait"), Some(0));
    app.checks.lock().submitting.remove(&task.id);

    fs::write(workspace.join("release"), "go").unwrap();
    wait_for_finished_entry(&app, &task.id, "wait");
    app.cancel(&task.id).unwrap();
    assert_eq!(entries_for_task(&app, &task.id), 0);
}

#[cfg(unix)]
async fn assert_check_stops_on_terminal(finish: impl FnOnce(&App, &Path, &str)) {
    let root = TempDir::new("check-cancel-process");
    let (app, task) = claimed_check_task(&root).await;
    app.store()
        .set_check(
            &task.workspace,
            sh_check("ok", "echo $$ > check.pid; exec sleep 30"),
        )
        .unwrap();
    let run = app
        .run_check("muse", &task.id, "ok", Duration::ZERO, None)
        .unwrap();
    assert!(matches!(run.progress, CheckProgress::Running));
    let deadline = Instant::now() + Duration::from_secs(5);
    let pid = loop {
        if let Some(pid) = fs::read_to_string(task.workspace.join("check.pid"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            break pid.to_string();
        }
        assert!(Instant::now() < deadline, "check did not start");
        std::thread::sleep(Duration::from_millis(10));
    };
    let alive = || {
        Command::new("kill")
            .args(["-0", &pid])
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(alive());
    finish(&app, root.path(), &task.id);
    let deadline = Instant::now() + Duration::from_secs(3);
    while alive() {
        assert!(
            Instant::now() < deadline,
            "check {pid} survived task termination"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    loop {
        let runs = app.store().check_runs(&task.id).unwrap();
        if let Some(report) = runs.first() {
            assert_eq!(report.outcome, CheckOutcome::NotRun);
            assert_eq!(report.detail.as_deref(), Some("task cancelled"));
            assert!(read_check_fingerprint(app.store().state_dir(), &task.id, "ok").is_none());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "cancelled check was not recorded"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cancel_stops_running_check() {
    assert_check_stops_on_terminal(|app, _, id| {
        app.cancel(id).unwrap();
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn external_cancel_stops_running_check() {
    assert_check_stops_on_terminal(|_, root, id| {
        app_at(root).cancel(id).unwrap();
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn external_submit_stops_running_check() {
    assert_check_stops_on_terminal(|_, root, id| {
        app_at(root)
            .submit("muse", id, "done".into(), vec![])
            .unwrap();
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn run_command_runs_on_review_task_and_workspace_check_catches_write() {
    let root = TempDir::new("command-review");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Review, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let out = app
        .run_command(
            "muse",
            &task.id,
            "printf changed > changed.txt",
            None,
            Duration::from_secs(10),
            Duration::from_secs(40),
        )
        .unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert!(!out.timed_out);
    assert_eq!(out.stdout, "");
    assert_eq!(out.stderr, "");
    assert!(
        !root
            .path()
            .join("state")
            .join("write-gen")
            .join(&task.id)
            .exists(),
        "review run_command must not bump write generation"
    );
    assert_eq!(
        fs::read_to_string(workspace.join("changed.txt")).unwrap(),
        "changed"
    );

    let completed = app
        .submit("muse", &task.id, "reviewed".to_string(), Vec::new())
        .unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let check = completed
        .result
        .as_ref()
        .unwrap()
        .checks
        .iter()
        .find(|check| check.name == WORKSPACE_CHECK)
        .expect("workspace_unchanged check");
    assert_eq!(check.outcome, CheckOutcome::Failed);
    assert!(
        check
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("changed.txt"),
        "unexpected detail: {:?}",
        check.detail
    );
}

#[cfg(unix)]
#[tokio::test]
async fn run_command_refuses_to_spawn_when_assistants_json_is_corrupt() {
    let root = TempDir::new("command-corrupt-assistants");
    let (app, task) = claimed_check_task(&root).await;
    fs::write(app.store().state_dir().join("assistants.json"), "{not json").unwrap();

    let result = app.run_command(
        "muse",
        &task.id,
        "printf ran > marker",
        None,
        Duration::from_secs(10),
        Duration::from_secs(40),
    );
    assert!(matches!(
        result,
        Err(AppError::Store(StoreError::Corrupt(_)))
    ));
    assert!(!task.workspace.join("marker").try_exists().unwrap());
}

#[cfg(unix)]
#[tokio::test]
async fn run_command_rejects_unclaimed_task_and_other_assistant() {
    let root = TempDir::new("command-unclaimed");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();

    let error = app
        .run_command(
            "muse",
            &task.id,
            "touch before-claim.txt",
            None,
            Duration::from_secs(5),
            Duration::from_secs(40),
        )
        .unwrap_err();
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &task.id));
    assert!(!workspace.join("before-claim.txt").exists());

    app.claim("muse").unwrap().unwrap();
    let error = app
        .run_command(
            "dots",
            &task.id,
            "touch other-assistant.txt",
            None,
            Duration::from_secs(5),
            Duration::from_secs(40),
        )
        .unwrap_err();
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &task.id));
    assert!(!workspace.join("other-assistant.txt").exists());

    let error = app
        .run_command(
            "muse",
            "t_missing",
            "touch missing.txt",
            None,
            Duration::from_secs(5),
            Duration::from_secs(40),
        )
        .unwrap_err();
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == "t_missing"));
    assert!(!workspace.join("missing.txt").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn cancel_stops_running_command_and_kills_its_process_group() {
    let root = TempDir::new("command-cancel");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let runner = {
        let app = app.clone();
        let task_id = task.id.clone();
        std::thread::spawn(move || {
            app.run_command(
                "muse",
                &task_id,
                "sleep 30 & echo $! > command.pid; wait",
                None,
                Duration::from_secs(30),
                Duration::from_secs(40),
            )
        })
    };
    let pid_file = workspace.join("command.pid");
    let deadline = Instant::now() + Duration::from_secs(5);
    let pid = loop {
        if let Some(pid) = fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
        {
            break pid.to_string();
        }
        assert!(Instant::now() < deadline, "command did not start");
        std::thread::sleep(Duration::from_millis(10));
    };
    let alive = || {
        Command::new("kill")
            .args(["-0", &pid])
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(alive());

    let started = Instant::now();
    let cancelled = app.cancel(&task.id).unwrap();
    assert_eq!(cancelled.state, TaskState::Cancelled);
    let result = runner.join().unwrap();
    assert!(
        matches!(result, Err(AppError::NotClaimed(ref id)) if id == &task.id),
        "unexpected run_command result: {result:?}"
    );
    assert!(
        read_write_generation(app.store.state_dir(), &task.id).unwrap() >= 2,
        "cancelled edit command must bump write generation before and after spawn"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "cancelled command did not stop promptly"
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    while alive() {
        assert!(
            Instant::now() < deadline,
            "command child {pid} survived task cancellation"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn submit_invalidates_passed_check_after_run_command_writes_ignored_file() {
    let root = TempDir::new("command-ignored-write");
    let (app, task) = claimed_check_task(&root).await;
    let run = app
        .run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
        .unwrap();
    assert_eq!(finished_report(&run).outcome, CheckOutcome::Passed);

    let out = app
        .run_command(
            "muse",
            &task.id,
            "printf changed > ignored.bin",
            None,
            Duration::from_secs(10),
            Duration::from_secs(40),
        )
        .unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(
        fs::read_to_string(task.workspace.join("ignored.bin")).unwrap(),
        "changed"
    );

    let completed = app
        .submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let result = completed.result.as_ref().unwrap();
    let reports: Vec<&CheckReport> = result
        .checks
        .iter()
        .filter(|check| check.name == "ok")
        .collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].outcome, CheckOutcome::NotRun);
    assert!(
        reports[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("workspace changed after the run")),
        "{:?}",
        reports[0].detail
    );
}

#[cfg(unix)]
#[tokio::test]
async fn run_check_marks_run_command_overlap_as_workspace_changed_during_run() {
    let root = TempDir::new("command-check-overlap");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .set_check(
            &workspace,
            sh_check(
                "wait",
                "touch started; while [ ! -f release ]; do sleep 0.05; done; exit 0",
            ),
        )
        .unwrap();
    let (task, _) = app
        .create_task(new_task("muse", TaskKind::Edit, workspace.clone()))
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let first = app
        .run_check("muse", &task.id, "wait", Duration::ZERO, None)
        .unwrap();
    assert!(matches!(first.progress, CheckProgress::Running));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !workspace.join("started").exists() {
        assert!(Instant::now() < deadline, "check did not start");
        std::thread::sleep(Duration::from_millis(10));
    }

    let out = app
        .run_command(
            "muse",
            &task.id,
            "printf overlap > ignored.bin",
            None,
            Duration::from_secs(10),
            Duration::from_secs(40),
        )
        .unwrap();
    assert_eq!(out.exit_code, Some(0));
    fs::write(workspace.join("release"), "go").unwrap();
    wait_for_finished_entry(&app, &task.id, "wait");

    let finished = app
        .run_check("muse", &task.id, "wait", Duration::from_secs(5), None)
        .unwrap();
    let report = finished_report(&finished);
    assert_eq!(report.outcome, CheckOutcome::NotRun);
    assert!(
        report
            .detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("workspace changed during the run")),
        "{:?}",
        report.detail
    );
}

#[cfg(unix)]
#[tokio::test]
async fn background_process_is_reaped_when_peer_resumes_between_polls() {
    let root = TempDir::new("process-next-attempt");
    let (app, task) = claimed_check_task(&root).await;
    let peer = app_at(root.path());
    let (id, _) = app
        .start_background("muse", &task.id, "exec sleep 30", None)
        .unwrap();
    let handle = app.process("muse", &task.id, &id).unwrap();
    assert!(handle.lock().unwrap().running().unwrap());
    {
        let _registry = app.processes.lock().unwrap();
        peer.submit("muse", &task.id, "done".into(), vec![])
            .unwrap();
        resume_completed(&peer, &task);
        let next = peer.claim("muse").unwrap().unwrap();
        assert_eq!(next.task.epoch, task.epoch + 1);
    }

    let deadline = Instant::now() + Duration::from_secs(4);
    while handle.lock().unwrap().running().unwrap() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let survived = handle.lock().unwrap().running().unwrap();
    if survived {
        handle.lock().unwrap().terminate().unwrap();
    }
    assert!(!survived, "previous attempt's process is still running");
}

#[cfg(unix)]
#[tokio::test]
async fn task_end_reaps_background_commands_without_another_tool_call() {
    for cancel in [false, true] {
        let root = TempDir::new("background-reaper");
        let (app, task) = claimed_check_task(&root).await;
        let start = || app.start_background("muse", &task.id, "exec sleep 300", None);
        let mut handles = Vec::new();
        for i in 1..=4 {
            let (id, pid) = start().unwrap();
            assert_eq!(id, format!("p{i}"));
            let handle = app.process("muse", &task.id, &id).unwrap();
            handles.push((pid, std::sync::Arc::downgrade(&handle)));
        }
        assert!(start().is_err());
        if cancel {
            app.cancel(&task.id).unwrap();
        } else {
            app.submit("muse", &task.id, "done".into(), Vec::new())
                .unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.processes.lock().unwrap().contains_key(&task.id) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        for (pid, handle) in handles {
            while handle.upgrade().is_some() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(20));
            }
            let status = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(!status.success(), "pid {pid} survived task end");
        }
    }
}

/// Polls a process without waiting until its ring holds `len` bytes.
#[cfg(unix)]
fn read_until(app: &App, task_id: &str, process_id: &str, len: u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while app
        .process_read("muse", task_id, process_id, 0, Duration::ZERO)
        .unwrap()
        .next
        < len
    {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn process_read_wait_returns_as_soon_as_output_arrives() {
    let root = TempDir::new("process-read-wait-output");
    let (app, task) = claimed_check_task(&root).await;
    let (id, _) = app
        .start_background(
            "muse",
            &task.id,
            "sleep 0.5; printf hi; exec sleep 300",
            None,
        )
        .unwrap();
    let started = Instant::now();
    let read = app
        .process_read("muse", &task.id, &id, 0, Duration::from_secs(20))
        .unwrap();
    assert_eq!(read.output, "hi");
    assert_eq!(read.next, 2);
    assert!(read.running);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn process_read_wait_returns_at_once_when_output_is_already_there() {
    let root = TempDir::new("process-read-wait-ready");
    let (app, task) = claimed_check_task(&root).await;
    let (id, _) = app
        .start_background("muse", &task.id, "printf ready; exec sleep 300", None)
        .unwrap();
    read_until(&app, &task.id, &id, 5);
    let started = Instant::now();
    let read = app
        .process_read("muse", &task.id, &id, 0, Duration::from_secs(20))
        .unwrap();
    assert_eq!(read.output, "ready");
    // Leave room for a loaded CI runner, but reject waiting the full 20 s.
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn process_read_wait_returns_empty_at_wait_when_nothing_happens() {
    let root = TempDir::new("process-read-wait-idle");
    let (app, task) = claimed_check_task(&root).await;
    let (id, _) = app
        .start_background("muse", &task.id, "printf a; exec sleep 300", None)
        .unwrap();
    read_until(&app, &task.id, &id, 1);
    let started = Instant::now();
    let read = app
        .process_read("muse", &task.id, &id, 1, Duration::from_secs(1))
        .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(read.output, "");
    assert_eq!(read.next, 1);
    assert!(read.running);
    assert!(elapsed >= Duration::from_secs(1), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn process_read_wait_returns_when_the_process_exits() {
    let root = TempDir::new("process-read-wait-exit");
    let (app, task) = claimed_check_task(&root).await;
    let (id, _) = app
        .start_background("muse", &task.id, "sleep 0.5; exit 3", None)
        .unwrap();
    let started = Instant::now();
    let read = app
        .process_read("muse", &task.id, &id, 0, Duration::from_secs(20))
        .unwrap();
    assert!(!read.running);
    assert_eq!(read.exit_code, Some(3));
    assert_eq!(read.output, "");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    // An ended process replies at once even with a wait.
    let started = Instant::now();
    let again = app
        .process_read("muse", &task.id, &id, 0, Duration::from_secs(20))
        .unwrap();
    assert!(!again.running);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn process_read_wait_returns_not_claimed_soon_after_claim_is_lost() {
    let root = TempDir::new("process-read-wait-claim-lost");
    let (app, task) = claimed_check_task(&root).await;
    // Silent and ignoring SIGTERM, so it outlives the claim through the
    // reaper's 2 s grace instead of ending the wait by exiting.
    let (id, _) = app
        .start_background("muse", &task.id, "trap '' TERM; exec sleep 300", None)
        .unwrap();
    std::thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            let result = app.process_read("muse", &task.id, &id, 0, Duration::from_secs(20));
            (result.err(), Instant::now())
        });
        std::thread::sleep(Duration::from_millis(300));
        assert!(!waiter.is_finished());
        let lost = Instant::now();
        app.cancel(&task.id).unwrap();
        let (error, returned) = waiter.join().unwrap();
        assert!(
            matches!(error, Some(AppError::NotClaimed(ref got)) if got == &task.id),
            "expected not_claimed"
        );
        let after_loss = returned.saturating_duration_since(lost);
        assert!(after_loss < Duration::from_secs(5), "{after_loss:?}");
    });
}

#[cfg(unix)]
#[tokio::test]
async fn process_read_wait_does_not_block_other_tools_on_the_task() {
    let root = TempDir::new("process-read-wait-concurrent");
    let (app, task) = claimed_check_task(&root).await;
    let (waited, _) = app
        .start_background("muse", &task.id, "exec sleep 300", None)
        .unwrap();
    std::thread::scope(|scope| {
        let started = Instant::now();
        let waiter = scope.spawn(|| {
            app.process_read("muse", &task.id, &waited, 0, Duration::from_secs(20))
                .unwrap()
        });
        std::thread::sleep(Duration::from_millis(300));
        assert!(!waiter.is_finished());
        // Starting, reading and killing other processes of the same task,
        // and running a command, all proceed during the wait.
        let quick = Instant::now();
        let (other, _) = app
            .start_background("muse", &task.id, "printf other; exec sleep 300", None)
            .unwrap();
        read_until(&app, &task.id, &other, 5);
        assert!(app.process_kill("muse", &task.id, &other).unwrap().0);
        let out = app
            .run_command(
                "muse",
                &task.id,
                "printf ok",
                None,
                Duration::from_secs(10),
                Duration::from_secs(10),
            )
            .unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert!(
            quick.elapsed() < Duration::from_secs(5),
            "{:?}",
            quick.elapsed()
        );
        assert!(!waiter.is_finished());
        // Killing the waited process itself ends the wait.
        assert!(app.process_kill("muse", &task.id, &waited).unwrap().0);
        let read = waiter.join().unwrap();
        assert!(!read.running);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    });
}

#[cfg(unix)]
#[tokio::test]
async fn run_command_timeout_bumps_write_generation() {
    let root = TempDir::new("command-timeout-generation");
    let (app, task) = claimed_check_task(&root).await;
    let out = app
        .run_command(
            "muse",
            &task.id,
            "sleep 5",
            None,
            Duration::from_millis(200),
            Duration::from_secs(40),
        )
        .unwrap();
    assert!(out.timed_out);
    assert!(
        read_write_generation(app.store.state_dir(), &task.id).unwrap() >= 2,
        "timed out edit command must bump write generation before and after spawn"
    );
}

/// A command spawned after submit has read the write generation would change
/// the workspace behind the freshness evaluation, so it must be refused.
#[cfg(unix)]
#[tokio::test]
async fn run_command_and_background_are_refused_while_submitting() {
    let root = TempDir::new("command-submitting");
    let (app, task) = claimed_check_task(&root).await;
    let before = read_write_generation(app.store.state_dir(), &task.id).unwrap();
    app.checks.lock().submitting.insert(task.id.clone());
    let error = app
        .run_command(
            "muse",
            &task.id,
            "touch during-submit.txt",
            None,
            Duration::from_secs(10),
            Duration::from_secs(10),
        )
        .unwrap_err();
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &task.id));
    let error = app
        .start_background("muse", &task.id, "touch during-submit-bg.txt", None)
        .unwrap_err();
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &task.id));
    app.checks.lock().submitting.remove(&task.id);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!task.workspace.join("during-submit.txt").exists());
    assert!(!task.workspace.join("during-submit-bg.txt").exists());
    assert_eq!(
        read_write_generation(app.store.state_dir(), &task.id).unwrap(),
        before
    );
}

/// A foreground command that reaches its yield point after submit began must
/// not register as a background process: it would keep changing the workspace
/// after submit judged check freshness. Refusing the yield keeps it in the
/// foreground, like the four-process limit being full.
#[cfg(unix)]
#[tokio::test]
async fn yield_is_refused_while_submitting() {
    let root = TempDir::new("yield-submitting");
    let (app, task) = claimed_check_task(&root).await;
    let worker_app = app.clone();
    let worker_task = task.id.clone();
    let handle = std::thread::spawn(move || {
        worker_app.run_command(
            "muse",
            &worker_task,
            "touch started; sleep 2; printf done",
            None,
            Duration::from_secs(10),
            Duration::from_secs(1),
        )
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !task.workspace.join("started").exists() {
        assert!(Instant::now() < deadline, "command did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    app.checks.lock().submitting.insert(task.id.clone());
    let out = handle.join().unwrap().unwrap();
    app.checks.lock().submitting.remove(&task.id);
    assert!(!out.yielded, "command yielded while submitting");
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(out.stdout, "done");
    assert_eq!(out.process_id, None);
    // The run stays listed from spawn, but only as a finished foreground
    // entry: it never became a yielded background process.
    let list = app.process_list("muse", &task.id).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(
        list[0].origin,
        ProcessOrigin::Foreground,
        "yielded process was registered while submitting"
    );
    assert!(!list[0].running);
}

#[cfg(unix)]
#[tokio::test]
async fn process_list_is_empty_before_any_process() {
    let root = TempDir::new("process-list-empty");
    let (app, task) = claimed_check_task(&root).await;
    assert!(app.process_list("muse", &task.id).unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn process_list_shows_background_yielded_and_finished_entries() {
    let root = TempDir::new("process-list-entries");
    let (app, task) = claimed_check_task(&root).await;
    let (background, background_pid) = app
        .start_background("muse", &task.id, "exec sleep 300", None)
        .unwrap();
    let yielded = app
        .run_command(
            "muse",
            &task.id,
            "printf y; exec sleep 300",
            None,
            Duration::from_secs(60),
            Duration::from_secs(1),
        )
        .unwrap();
    assert!(yielded.yielded);
    let yielded_id = yielded.process_id.clone().unwrap();
    let finished = app
        .run_command(
            "muse",
            &task.id,
            "printf done",
            None,
            Duration::from_secs(10),
            Duration::from_secs(10),
        )
        .unwrap();
    assert!(!finished.yielded);
    assert_eq!(finished.process_id, None);
    assert_eq!(finished.stdout, "done");

    let list = app.process_list("muse", &task.id).unwrap();
    let ids: Vec<_> = list.iter().map(|entry| entry.process_id.as_str()).collect();
    assert_eq!(ids, [background.as_str(), yielded_id.as_str(), "p3"]);

    assert_eq!(list[0].origin, ProcessOrigin::Background);
    assert_eq!(list[0].pid, background_pid);
    assert_eq!(list[0].command, "exec sleep 300");
    assert!(list[0].running);
    assert_eq!(list[0].exit_code, None);

    assert_eq!(list[1].origin, ProcessOrigin::Yielded);
    assert_eq!(Some(list[1].pid), yielded.pid);
    assert!(list[1].running);
    assert!(list[1].duration_ms >= 1_000, "{}", list[1].duration_ms);

    assert_eq!(list[2].origin, ProcessOrigin::Foreground);
    assert_eq!(list[2].command, "printf done");
    assert!(!list[2].running);
    assert_eq!(list[2].exit_code, Some(0));
    assert_eq!(list[2].signal, None);
    assert!(!list[2].timed_out);
    assert_eq!(list[2].output_bytes, 4);
    for entry in &list {
        assert!(
            entry.started_at.contains('T') && entry.started_at.ends_with('Z'),
            "{}",
            entry.started_at
        );
    }
    // The finished foreground run stays readable through process_read.
    let read = app
        .process_read("muse", &task.id, "p3", 0, Duration::ZERO)
        .unwrap();
    assert_eq!(read.output, "done");
    assert_eq!(read.exit_code, Some(0));

    for id in [&background, &yielded_id] {
        app.process_kill("muse", &task.id, id).unwrap();
    }
    let list = app.process_list("muse", &task.id).unwrap();
    assert!(list.iter().all(|entry| !entry.running));
    assert_eq!(list[0].signal, Some(15));
}

/// A foreground run is in the process table from spawn: a second thread
/// sees it running in process_list and reads its output while the first
/// still waits, it does not count toward the four-process limit, and the
/// waiting call's reply is unchanged.
#[cfg(unix)]
#[tokio::test]
async fn foreground_run_is_listed_while_running_and_its_reply_is_unchanged() {
    let root = TempDir::new("process-list-foreground");
    let (app, task) = claimed_check_task(&root).await;
    let worker_app = app.clone();
    let worker_task = task.id.clone();
    let handle = std::thread::spawn(move || {
        worker_app.run_command(
            "muse",
            &worker_task,
            "printf before; touch started; sleep 1; printf after",
            None,
            Duration::from_secs(10),
            Duration::from_secs(30),
        )
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !task.workspace.join("started").exists() {
        assert!(Instant::now() < deadline, "command did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    let list = app.process_list("muse", &task.id).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].process_id, "p1");
    assert_eq!(list[0].origin, ProcessOrigin::Foreground);
    assert_eq!(
        list[0].command,
        "printf before; touch started; sleep 1; printf after"
    );
    assert!(list[0].running);
    assert_eq!(list[0].exit_code, None);
    read_until(&app, &task.id, "p1", 6);
    let read = app
        .process_read("muse", &task.id, "p1", 0, Duration::ZERO)
        .unwrap();
    assert!(read.output.starts_with("before"), "{:?}", read.output);
    // Not counted toward the limit: four background starts still fit.
    let mut background = Vec::new();
    for _ in 0..4 {
        let (id, _) = app
            .start_background("muse", &task.id, "exec sleep 300", None)
            .unwrap();
        background.push(id);
    }
    assert!(matches!(
        app.start_background("muse", &task.id, "exec sleep 300", None),
        Err(AppError::ProcessLimitExceeded)
    ));

    let out = handle.join().unwrap().unwrap();
    assert!(!out.yielded);
    assert_eq!(out.process_id, None);
    assert_eq!(out.pid, None);
    assert_eq!(out.exit_code, Some(0));
    assert!(!out.timed_out);
    assert_eq!(out.stdout, "beforeafter");
    assert_eq!(out.stderr, "");
    assert!(out.duration_ms >= 1_000, "{}", out.duration_ms);

    let list = app.process_list("muse", &task.id).unwrap();
    assert_eq!(list[0].origin, ProcessOrigin::Foreground);
    assert!(!list[0].running);
    assert_eq!(list[0].exit_code, Some(0));
    assert_eq!(list[0].output_bytes, 11);
    assert!(list[0].duration_ms >= 1_000, "{}", list[0].duration_ms);
    for id in &background {
        app.process_kill("muse", &task.id, id).unwrap();
    }
}

/// process_kill reaches a foreground run that is still waited on; the
/// waiting call then returns the killed exit.
#[cfg(unix)]
#[tokio::test]
async fn foreground_run_can_be_killed_while_waited_on() {
    let root = TempDir::new("process-kill-foreground");
    let (app, task) = claimed_check_task(&root).await;
    let worker_app = app.clone();
    let worker_task = task.id.clone();
    let handle = std::thread::spawn(move || {
        worker_app.run_command(
            "muse",
            &worker_task,
            "touch started; exec sleep 300",
            None,
            Duration::from_secs(600),
            Duration::from_secs(600),
        )
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !task.workspace.join("started").exists() {
        assert!(Instant::now() < deadline, "command did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    let (killed, read) = app.process_kill("muse", &task.id, "p1").unwrap();
    assert!(killed);
    assert!(!read.running);
    assert_eq!(read.signal, Some(15));
    let out = handle.join().unwrap().unwrap();
    assert!(!out.yielded);
    assert_eq!(out.exit_code, None);
    assert!(!out.timed_out);
}

#[cfg(unix)]
#[tokio::test]
async fn process_list_drops_oldest_finished_entries_beyond_the_cap() {
    let root = TempDir::new("process-list-cap");
    let (app, task) = claimed_check_task(&root).await;
    let (running, _) = app
        .start_background("muse", &task.id, "exec sleep 300", None)
        .unwrap();
    for _ in 0..MAX_FINISHED_PROCESSES + 3 {
        let out = app
            .run_command(
                "muse",
                &task.id,
                "true",
                None,
                Duration::from_secs(10),
                Duration::from_secs(10),
            )
            .unwrap();
        assert_eq!(out.exit_code, Some(0));
    }
    let list = app.process_list("muse", &task.id).unwrap();
    assert_eq!(list.len(), MAX_FINISHED_PROCESSES + 1);
    // The running entry is the oldest but is never dropped.
    assert_eq!(list[0].process_id, running);
    assert!(list[0].running);
    // Runs were p2..; the three oldest finished (p2, p3, p4) were dropped.
    let ids: Vec<_> = list[1..]
        .iter()
        .map(|entry| entry.process_id.clone())
        .collect();
    let expected: Vec<_> = (5..=MAX_FINISHED_PROCESSES + 4)
        .map(|n| format!("p{n}"))
        .collect();
    assert_eq!(ids, expected);
    assert!(
        app.process_read("muse", &task.id, "p2", 0, Duration::ZERO)
            .is_err()
    );
    app.process_kill("muse", &task.id, &running).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn process_list_after_claim_loss_is_not_claimed() {
    let root = TempDir::new("process-list-claim-lost");
    let (app, task) = claimed_check_task(&root).await;
    app.run_command(
        "muse",
        &task.id,
        "true",
        None,
        Duration::from_secs(10),
        Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(app.process_list("muse", &task.id).unwrap().len(), 1);
    app.cancel(&task.id).unwrap();
    let error = app.process_list("muse", &task.id).unwrap_err();
    assert!(matches!(error, AppError::NotClaimed(ref id) if id == &task.id));
}

fn git_snapshot(status: &[&str], dirty: &[&str]) -> TreeSnapshot {
    TreeSnapshot {
        head: Some("abc".to_string()),
        status: status.join("\n"),
        dirty_hashes: dirty
            .iter()
            .map(|path| ((*path).to_string(), format!("hash-{path}")))
            .collect(),
        tree: None,
    }
}

#[test]
fn workspace_change_detail_lists_at_most_five_paths() {
    let before = git_snapshot(&[], &[]);
    let names: Vec<String> = (0..7).map(|i| format!("f{i}.rs")).collect();
    let status: Vec<String> = names.iter().map(|name| format!("?? {name}")).collect();
    let status: Vec<&str> = status.iter().map(String::as_str).collect();
    let dirty: Vec<&str> = names.iter().map(String::as_str).collect();
    let after = git_snapshot(&status, &dirty);
    assert_eq!(
        workspace_change_detail(
            WORKSPACE_CHANGED_AFTER,
            (Some(1), Some(1)),
            None,
            DigestChange::Changed(Some((&before, &after))),
        ),
        "workspace changed after the run: tree digest changed: f0.rs, f1.rs, f2.rs, f3.rs, f4.rs (+2 more)"
    );
}

#[test]
fn workspace_change_detail_stays_under_the_cap() {
    let long = "dir/".repeat(500);
    let before = git_snapshot(&[], &[]);
    let paths: Vec<String> = (0..9).map(|i| format!("{long}f{i}.rs")).collect();
    let status: Vec<String> = paths.iter().map(|path| format!(" M {path}")).collect();
    let status: Vec<&str> = status.iter().map(String::as_str).collect();
    let dirty: Vec<&str> = paths.iter().map(String::as_str).collect();
    let after = git_snapshot(&status, &dirty);
    let bump = format!("write_file {long} at 09:31:02");
    let detail = workspace_change_detail(
        WORKSPACE_CHANGED_DURING,
        (Some(3), Some(5)),
        Some(&bump),
        DigestChange::Changed(Some((&before, &after))),
    );
    assert!(
        detail.chars().count() <= MAX_CHANGE_DETAIL_CHARS,
        "{} chars",
        detail.chars().count()
    );
    assert!(
        detail.starts_with(
            "workspace changed during the run: write generation 3 -> 5, last by write_file dir/"
        ),
        "{detail}"
    );
    assert!(detail.contains("; tree digest changed: dir/"), "{detail}");
    assert!(detail.ends_with(" (+4 more)"), "{detail}");
}

#[test]
fn stale_check_detail_names_paths_from_the_stored_snapshot() {
    let run = git_snapshot(&[], &[]);
    let now = git_snapshot(&[" M src/x.rs"], &["src/x.rs"]);
    let stored = StoredFingerprint {
        def_sha256: "def".to_string(),
        sha256: snapshot_fingerprint(&run).unwrap(),
        generation: 4,
        snapshot: fingerprint_snapshot(&run),
    };
    let current = snapshot_fingerprint(&now).unwrap();
    assert_eq!(
        stale_check_detail(
            Some(&stored),
            Some(&now),
            Some(&current),
            Some(6),
            Some("run_command at 09:31:02"),
        ),
        "workspace changed after the run: write generation 4 -> 6, last by run_command at 09:31:02; tree digest changed: src/x.rs"
    );
    // A fingerprint saved without a snapshot still says the digest changed.
    let bare = StoredFingerprint {
        snapshot: None,
        ..stored
    };
    assert_eq!(
        stale_check_detail(Some(&bare), Some(&now), Some(&current), Some(4), None),
        "workspace changed after the run: tree digest changed"
    );
    assert_eq!(
        stale_check_detail(None, Some(&now), Some(&current), Some(4), None),
        "workspace changed after the run: no fingerprint saved for the run"
    );
}

#[test]
fn write_generation_note_is_one_bounded_line_and_old_files_still_read() {
    assert_eq!(
        bump_note("write_file a\nb.rs", "2026-12-16T09:31:02.123456789Z"),
        "write_file a b.rs at 09:31:02"
    );
    let long = "x".repeat(1000);
    assert!(bump_note(&long, "2026-12-16T09:31:02Z").chars().count() <= MAX_BUMP_NOTE_CHARS);

    let root = TempDir::new("write-gen-note");
    let state = root.path().join("state");
    let task_id = "t_0123456789abcdef0123";
    let path = write_generation_path(&state, task_id).unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Pre-note format: just the counter.
    fs::write(&path, "7\n").unwrap();
    assert_eq!(read_write_generation(&state, task_id).unwrap(), 7);
    assert_eq!(read_write_generation_note(&state, task_id), None);
    assert_eq!(
        bump_write_generation_file(&state, task_id, "edit_file patch").unwrap(),
        8
    );
    assert_eq!(read_write_generation(&state, task_id).unwrap(), 8);
    let note = read_write_generation_note(&state, task_id).unwrap();
    assert!(note.starts_with("edit_file patch at "), "{note}");
}

type GenerationEvents = std::sync::mpsc::Sender<&'static str>;
static GENERATION_EVENTS: Mutex<Vec<(String, GenerationEvents)>> = Mutex::new(Vec::new());

pub(super) fn generation_event(id: &str, event: &'static str) {
    GENERATION_EVENTS
        .lock()
        .unwrap()
        .retain(|(key, tx)| key != id || tx.send(event).is_ok());
}

#[cfg(unix)]
fn delayed_exit(
    app: &App,
    task: &Task,
) -> (
    fs::File,
    std::sync::mpsc::Receiver<&'static str>,
    ProcessHandle,
) {
    let (id, _) = app
        .start_background(
            "muse",
            &task.id,
            "while [ ! -f release ]; do sleep 0.01; done; printf changed > ignored.bin",
            None,
        )
        .unwrap();
    let handle = app.process("muse", &task.id, &id).unwrap();
    let run = app
        .run_check("muse", &task.id, "ok", CHECK_WAIT, None)
        .unwrap();
    assert_eq!(finished_report(&run).outcome, CheckOutcome::Passed);
    let dir = app.store.state_dir().join("write-gen");
    let lock = acquire_write_generation_lock(&dir, &task.id).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    GENERATION_EVENTS
        .lock()
        .unwrap()
        .push((task.id.clone(), tx));
    fs::write(task.workspace.join("release"), "").unwrap();
    // Wait for the watcher to reach the locked file, not a polling interval.
    assert_eq!(rx.recv_timeout(CHECK_WAIT).unwrap(), "lock");
    (lock, rx, handle)
}

#[cfg(unix)]
#[tokio::test]
async fn process_exit_previous_epoch_does_not_invalidate_resumed_check() {
    let root = TempDir::new("exit-epoch");
    let (app, task) = claimed_check_task(&root).await;
    let (id, _) = app
        .start_background(
            "muse",
            &task.id,
            "while [ ! -f release ]; do sleep 0.01; done; exit 0",
            None,
        )
        .unwrap();
    let handle = app.process("muse", &task.id, &id).unwrap();
    let registry = app.processes.lock().unwrap();
    fs::write(task.workspace.join("release"), "").unwrap();
    let deadline = Instant::now() + CHECK_WAIT;
    while handle.lock().unwrap().running().unwrap() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let peer = app_at(root.path());
    peer.submit("muse", &task.id, "first".into(), vec![])
        .unwrap();
    resume_completed(&peer, &task);
    peer.claim("muse").unwrap().unwrap();
    let run = peer
        .run_check("muse", &task.id, "ok", CHECK_WAIT, None)
        .unwrap();
    assert_eq!(finished_report(&run).outcome, CheckOutcome::Passed);
    drop(registry);
    // The old watcher releases its last handle after retiring the attempt.
    let deadline = Instant::now() + CHECK_WAIT;
    while Arc::strong_count(&handle) > 1 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let done = peer
        .submit("muse", &task.id, "done".into(), vec![])
        .unwrap();
    assert_eq!(done.result.unwrap().checks[0].outcome, CheckOutcome::Passed);
}

#[cfg(unix)]
#[tokio::test]
async fn process_exit_while_submit_waits_for_generation_lock_invalidates_check() {
    let root = TempDir::new("exit-while-submit-waits");
    let (app, task) = claimed_check_task(&root).await;
    let (id, _) = app
        .start_background(
            "muse",
            &task.id,
            "while [ ! -f release ]; do sleep 0.01; done; printf changed > ignored.bin",
            None,
        )
        .unwrap();
    let handle = app.process("muse", &task.id, &id).unwrap();
    let run = app
        .run_check("muse", &task.id, "ok", CHECK_WAIT, None)
        .unwrap();
    assert_eq!(finished_report(&run).outcome, CheckOutcome::Passed);
    let dir = app.store.state_dir().join("write-gen");
    let lock = acquire_write_generation_lock(&dir, &task.id).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    GENERATION_EVENTS
        .lock()
        .unwrap()
        .push((task.id.clone(), tx));
    std::thread::scope(|scope| {
        let submit = scope.spawn(|| app.submit("muse", &task.id, "done".into(), vec![]));
        // The submitter reaches the locked generation file while the
        // background process is still running.
        assert_eq!(rx.recv_timeout(CHECK_WAIT).unwrap(), "lock");
        fs::write(task.workspace.join("release"), "").unwrap();
        let deadline = Instant::now() + CHECK_WAIT;
        while handle.lock().unwrap().running().unwrap() {
            assert!(Instant::now() < deadline, "background process did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(lock);
        let done = submit.join().unwrap().unwrap();
        assert_eq!(
            done.result.unwrap().checks[0].outcome,
            CheckOutcome::NotRun,
            "an exit while submit waits for the generation lock must invalidate the check"
        );
    });
}

#[cfg(unix)]
#[tokio::test]
async fn process_exit_submit_waits_for_pending_generation() {
    let root = TempDir::new("exit-submit");
    let (app, task) = claimed_check_task(&root).await;
    let (lock, events, _handle) = delayed_exit(&app, &task);
    std::thread::scope(|scope| {
        let submit = scope.spawn(|| app.submit("muse", &task.id, "done".into(), vec![]));
        // A freshness read before joining the pending write is stale.
        let next = events.recv_timeout(CHECK_WAIT);
        drop(lock);
        let done = submit.join().unwrap().unwrap();
        assert_eq!(next.unwrap(), "lock");
        assert_eq!(done.result.unwrap().checks[0].outcome, CheckOutcome::NotRun);
    });
}

#[cfg(unix)]
#[tokio::test]
async fn process_exit_before_check_keeps_passed() {
    for foreground in [false, true] {
        let root = TempDir::new("exit-before");
        let (app, task) = claimed_check_task(&root).await;
        if foreground {
            let out = app
                .run_command("muse", &task.id, "exit 0", None, CHECK_WAIT, CHECK_WAIT)
                .unwrap();
            assert_eq!(out.exit_code, Some(0));
        }
        let run = app
            .run_check("muse", &task.id, "ok", CHECK_WAIT, None)
            .unwrap();
        assert_eq!(finished_report(&run).outcome, CheckOutcome::Passed);
        let done = app.submit("muse", &task.id, "done".into(), vec![]).unwrap();
        assert_eq!(done.result.unwrap().checks[0].outcome, CheckOutcome::Passed);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn submit_invalidates_passed_check_after_background_ignored_write() {
    let root = TempDir::new("background-ignored-write");
    let (app, task) = claimed_check_task(&root).await;
    let (process_id, _) = app
        .start_background(
            "muse",
            &task.id,
            "while [ ! -f release ]; do sleep 0.01; done; printf changed > ignored.bin",
            None,
        )
        .unwrap();
    let run = app
        .run_check("muse", &task.id, "ok", Duration::from_secs(10), None)
        .unwrap();
    assert_eq!(finished_report(&run).outcome, CheckOutcome::Passed);

    fs::write(task.workspace.join("release"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let list = app.process_list("muse", &task.id).unwrap();
        if list
            .iter()
            .find(|entry| entry.process_id == process_id)
            .is_some_and(|entry| !entry.running)
        {
            break;
        }
        assert!(Instant::now() < deadline, "background process did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        fs::read_to_string(task.workspace.join("ignored.bin")).unwrap(),
        "changed"
    );

    let completed = app
        .submit("muse", &task.id, "done".to_string(), Vec::new())
        .unwrap();
    let result = completed.result.as_ref().unwrap();
    let report = result
        .checks
        .iter()
        .find(|check| check.name == "ok")
        .unwrap();
    assert_eq!(
        report.outcome,
        CheckOutcome::NotRun,
        "a background write after the check must invalidate it: {report:?}"
    );
}
