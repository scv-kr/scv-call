//! Regression tests for #72: a fresh claim after an owner resume must not
//! reuse the previous attempt's claim-time snapshot.

use super::*;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use scv_call_core::collab::{Action, OwnerCmd};
use scv_call_core::{CheckOutcome, FileStore, NewTask, TaskKind, TaskState, WakeMode};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "scv-call-app-resume-{}-{}-{name}",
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

fn workspace_check(task: &Task) -> CheckReport {
    task.result
        .as_ref()
        .expect("result must be recorded")
        .checks
        .iter()
        .find(|check| check.name == WORKSPACE_CHECK)
        .cloned()
        .expect("workspace_unchanged check")
}

#[tokio::test]
async fn resumed_review_does_not_reuse_previous_claim_snapshot() {
    let root = TempDir::new("stale-snapshot");
    let workspace = root.path().join("workspace");
    let parked = root.path().join("parked");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let store = FileStore::open(&root.path().join("state")).unwrap();
    let app = App::new(Arc::new(store));
    app.store()
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(NewTask {
            assistant: "dots".to_string(),
            kind: TaskKind::Review,
            workspace: workspace.clone(),
            instructions: "check the change".to_string(),
        })
        .await
        .unwrap();

    // First attempt: snapshot captured, workspace unchanged, task completes.
    let first = app.claim("dots").unwrap().unwrap();
    assert_eq!(first.task.id, task.id);
    let completed = app
        .submit("dots", &task.id, "first pass".to_string(), Vec::new())
        .unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    assert_eq!(workspace_check(&completed).outcome, CheckOutcome::Passed);

    app.store()
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: None,
            action: Action::Resume("Look again.".to_string()),
        })
        .unwrap();

    // Second attempt: the workspace is unavailable while the claim captures
    // its snapshot, so the new attempt has no valid baseline.
    fs::rename(&workspace, &parked).unwrap();
    let second = app.claim("dots").unwrap().unwrap();
    assert_eq!(second.task.id, task.id);
    assert!(!second.resumed, "owner resume must lead to a fresh claim");
    fs::rename(&parked, &workspace).unwrap();

    let state = root.path().join("state");
    assert!(
        !state
            .join("snapshots")
            .join(format!("{}.json", task.id))
            .exists(),
        "the previous attempt's snapshot must not survive a fresh claim"
    );

    let submitted = app
        .submit("dots", &task.id, "second pass".to_string(), Vec::new())
        .unwrap();
    let check = workspace_check(&submitted);
    assert_eq!(
        check.outcome,
        CheckOutcome::NotRun,
        "workspace_unchanged compared against a stale snapshot: {check:?}"
    );
    assert_eq!(submitted.state, TaskState::Failed);
    let note = submitted
        .history
        .last()
        .and_then(|change| change.note.as_deref())
        .unwrap_or_default();
    assert!(
        note.contains("claim-time snapshot failed"),
        "note must name the new attempt's snapshot failure: {note}"
    );
}
