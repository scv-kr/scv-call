//! `App` delegation wiring: enablement gating, edit-kind refusal, the
//! submit gate, and one full fake-agent round trip. The fake agent is a
//! shell script run through `App::with_program_override`; no real agent
//! binary is needed.

use super::*;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use scv_call_core::{AgentDef, CheckDef, CheckOutcome, NewTask, TaskKind, TaskState, WakeMode};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::TurnState;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "scv-call-app-delegate-{}-{}-{name}",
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

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    path
}

const RECORD_PREAMBLE: &str = r#"DIR=$(dirname "$0")
{
echo "---"
printf '%s\n' "$@"
} >> "$DIR/args.log"
cat > "$DIR/stdin-$$.txt"
"#;

fn claude_ok_script() -> String {
    format!(
        r#"{RECORD_PREAMBLE}echo '{{"type":"system","subtype":"init","session_id":"123e4567-e89b-12d3-a456-426614174000"}}'
echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"working"}}]}}}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"delegated work done"}}'
"#
    )
}

fn sleep_script() -> String {
    format!("{RECORD_PREAMBLE}/bin/sleep 120\n")
}

async fn edit_task(app: &App, workspace: PathBuf) -> String {
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(NewTask {
            assistant: "muse".to_string(),
            kind: TaskKind::Edit,
            workspace,
            instructions: "do the edit".to_string(),
        })
        .await
        .unwrap();
    let assignment = app.claim("muse").unwrap().unwrap();
    assert_eq!(assignment.task.id, task.id);
    task.id
}

async fn wait_state(
    app: &App,
    task_id: &str,
    session_id: &str,
    want: TurnState,
) -> scv_call_delegate::runner::ReadResult {
    let start = std::time::Instant::now();
    loop {
        let read = app
            .delegate_read("muse", task_id, session_id, None)
            .unwrap();
        if read.state == want {
            return read;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "turn did not reach {want:?} in time (still {:?})",
            read.state
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn delegate_start_completes_and_submit_records_session() {
    let root = TempDir::new("roundtrip");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let scripts = root.path().join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    let script = write_script(&scripts, "fake-claude.sh", &claude_ok_script());

    let app = app_at(root.path()).with_program_override(
        AgentKind::Claude,
        vec!["sh".to_string(), script.to_string_lossy().into_owned()],
    );
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    app.store()
        .enable_agent(
            &workspace,
            AgentDef {
                agent: "claude".to_string(),
                model: None,
                env_pass: Vec::new(),
            },
        )
        .unwrap();
    let (task, _) = app
        .create_task(NewTask {
            assistant: "muse".to_string(),
            kind: TaskKind::Edit,
            workspace: workspace.clone(),
            instructions: "do the edit".to_string(),
        })
        .await
        .unwrap();
    assert!(
        app.claim("muse")
            .unwrap()
            .unwrap()
            .delegate_agents
            .is_empty(),
        "no delegate agents while the owner's delegation switch is off"
    );
    app.store().set_delegation(true).unwrap();
    let assignment = app.claim("muse").unwrap().unwrap();
    assert_eq!(assignment.task.id, task.id);
    assert_eq!(
        assignment.agents,
        vec!["claude".to_string()],
        "enabled agents are listed on edit tasks"
    );
    assert_eq!(
        assignment.delegate_agents,
        vec![
            DelegateAgent {
                name: "claude".to_string(),
                enabled: true,
            },
            DelegateAgent {
                name: "codex".to_string(),
                enabled: false,
            },
        ],
        "every known agent is listed with whether it is enabled"
    );
    let task_id = task.id;

    let record = app
        .delegate_start("muse", &task_id, "claude", "implement it")
        .unwrap();
    let session = record.id.clone();
    let read = wait_state(&app, &task_id, &session, TurnState::Completed).await;
    assert_eq!(read.final_message.as_deref(), Some("delegated work done"));

    let stored: Vec<_> = app
        .delegate_state
        .get(app.store().state_dir())
        .unwrap()
        .sessions(&task_id)
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(
        stored[0].native_id.as_deref(),
        Some("123e4567-e89b-12d3-a456-426614174000")
    );

    let completed = app
        .submit("muse", &task_id, "done".to_string(), Vec::new())
        .unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let result = completed.result.as_ref().unwrap();
    assert_eq!(result.delegations.len(), 1);
    assert_eq!(result.delegations[0].session_id, session);
    assert_eq!(result.delegations[0].agent, "claude");
    assert_eq!(result.delegations[0].turns, vec!["completed".to_string()]);
}

#[tokio::test]
async fn review_task_refuses_delegation() {
    let root = TempDir::new("review");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    let (task, _) = app
        .create_task(NewTask {
            assistant: "muse".to_string(),
            kind: TaskKind::Review,
            workspace,
            instructions: "review".to_string(),
        })
        .await
        .unwrap();
    app.claim("muse").unwrap().unwrap();

    let start = app.delegate_start("muse", &task.id, "claude", "go");
    assert!(matches!(start, Err(AppError::DelegationNeedsEdit)));
    let send = app.delegate_send("muse", &task.id, "s", "go");
    assert!(matches!(send, Err(AppError::DelegationNeedsEdit)));
    let read = app.delegate_read("muse", &task.id, "s", None);
    assert!(matches!(read, Err(AppError::DelegationNeedsEdit)));
    let cancel = app.delegate_cancel("muse", &task.id, "s");
    assert!(matches!(cancel, Err(AppError::DelegationNeedsEdit)));
}

#[tokio::test]
async fn unenabled_agent_is_rejected() {
    let root = TempDir::new("gated");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let app = app_at(root.path());
    let task_id = edit_task(&app, workspace).await;

    let err = app
        .delegate_start("muse", &task_id, "codex", "go")
        .unwrap_err();
    assert!(
        matches!(err, AppError::AgentNotEnabled(ref name) if name == "codex"),
        "unexpected error: {err:?}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandboxed_delegate_start_and_send_cannot_read_outside_workspace() {
    if !super::tests::supports_landlock_v2() {
        return;
    }
    let root = TempDir::new("sandbox-turns");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(root.path().join("outside"), "outside-content").unwrap();
    let script = write_script(
        &workspace,
        "fake-claude.sh",
        &format!(
            "LC_ALL=C cat ../outside >> reads 2>&1\n{}",
            claude_ok_script()
        ),
    );
    let app = app_at(root.path()).with_program_override(
        AgentKind::Claude,
        vec!["sh".to_string(), script.to_string_lossy().into_owned()],
    );
    let task_id = edit_task(&app, workspace.clone()).await;
    app.store()
        .enable_agent(
            &workspace,
            AgentDef {
                agent: "claude".to_string(),
                model: None,
                env_pass: Vec::new(),
            },
        )
        .unwrap();
    let app = app.with_sandbox(Some(SandboxPolicy {
        temp_dir: workspace.join(".scv-call-tmp").join(&task_id),
        cache_dir: workspace.join(".scv-call-cache"),
    }));
    let record = app
        .delegate_start("muse", &task_id, "claude", "start")
        .unwrap();
    wait_state(&app, &task_id, &record.id, TurnState::Completed).await;
    app.delegate_send("muse", &task_id, &record.id, "again")
        .unwrap();
    wait_state(&app, &task_id, &record.id, TurnState::Completed).await;
    let reads = fs::read_to_string(workspace.join("reads")).unwrap();
    assert_eq!(reads.matches("Permission denied").count(), 2, "{reads}");
    assert!(!reads.contains("outside-content"));
}

#[tokio::test]
async fn delegated_turn_invalidates_prior_check_runs() {
    let root = TempDir::new("generation");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let scripts = root.path().join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    let script = write_script(&scripts, "fake-claude.sh", &claude_ok_script());

    let app = app_at(root.path()).with_program_override(
        AgentKind::Claude,
        vec!["sh".to_string(), script.to_string_lossy().into_owned()],
    );
    let task_id = edit_task(&app, workspace.clone()).await;
    app.store()
        .enable_agent(
            &workspace,
            AgentDef {
                agent: "claude".to_string(),
                model: None,
                env_pass: Vec::new(),
            },
        )
        .unwrap();
    app.store()
        .set_check(
            &workspace,
            CheckDef {
                name: "ok".to_string(),
                argv: vec!["sh".to_string(), "-c".to_string(), "exit 0".to_string()],
                timeout_secs: 30,
                env_pass: Vec::new(),
            },
        )
        .unwrap();

    let run = app
        .run_check(
            "muse",
            &task_id,
            "ok",
            std::time::Duration::from_secs(10),
            None,
        )
        .unwrap();
    assert!(
        matches!(run.progress, CheckProgress::Finished(_)),
        "check passes before delegation"
    );

    // The fake agent writes nothing to the workspace, so only the turn's
    // write-generation bump invalidates the recorded run.
    let record = app
        .delegate_start("muse", &task_id, "claude", "take your time")
        .unwrap();
    wait_state(&app, &task_id, &record.id, TurnState::Completed).await;

    let completed = app
        .submit("muse", &task_id, "done".to_string(), Vec::new())
        .unwrap();
    let result = completed.result.as_ref().unwrap();
    assert_eq!(result.checks.len(), 1);
    assert!(
        matches!(result.checks[0].outcome, CheckOutcome::NotRun),
        "prior run must be not_run, got {:?}",
        result.checks[0].outcome
    );
    assert!(
        result.checks[0]
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("workspace changed"),
        "unexpected detail: {:?}",
        result.checks[0].detail
    );
}

#[tokio::test]
async fn start_admission_rejects_reclaimed_attempt() {
    check_reclaimed_admission(false).await;
}

#[tokio::test]
async fn send_admission_rejects_reclaimed_attempt() {
    check_reclaimed_admission(true).await;
}

async fn check_reclaimed_admission(send: bool) {
    use scv_call_core::collab::{Action, OwnerCmd};

    let root = TempDir::new("reclaimed-admission");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let script = write_script(root.path(), "fake-claude.sh", &claude_ok_script());
    let log = root.path().join("args.log");
    fs::write(&log, "").unwrap();
    let open = || {
        app_at(root.path()).with_program_override(
            AgentKind::Claude,
            vec!["sh".to_string(), script.to_string_lossy().into_owned()],
        )
    };
    let peer = open();
    let id = edit_task(&peer, workspace.clone()).await;
    let old = peer.store().get(&id).unwrap();
    peer.store()
        .enable_agent(
            &workspace,
            AgentDef {
                agent: "claude".to_string(),
                model: None,
                env_pass: Vec::new(),
            },
        )
        .unwrap();

    let dir = peer.store().state_dir().join("delegations");
    let session = if send {
        let record = peer.delegate_start("muse", &id, "claude", "first").unwrap();
        wait_state(&peer, &id, &record.id, TurnState::Completed).await;
        fs::File::open(dir.join(&id).join(format!("{}.lock", record.id)))
            .unwrap()
            .lock()
            .unwrap();
        Some(record.id)
    } else {
        fs::create_dir_all(&dir).unwrap();
        None
    };

    let app = open();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    let (held, result) = std::thread::scope(|scope| {
        let checks = app.checks.lock();
        let admission = scope.spawn(|| match &session {
            Some(session) => app.delegate_send("muse", &id, session, "late"),
            None => app.delegate_start("muse", &id, "claude", "late"),
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while dir.metadata().unwrap().permissions().readonly() {
            assert!(
                !admission.is_finished() && Instant::now() < deadline,
                "admission did not open Delegations after reading the claim"
            );
            std::thread::yield_now();
        }
        let lock = app.task_lock(&id);
        let held = matches!(
            lock.lock.as_ref().unwrap().try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        );
        peer.submit("muse", &id, "done".into(), Vec::new()).unwrap();
        peer.store()
            .owner(OwnerCmd {
                id: id.clone(),
                epoch: Some(old.epoch),
                request_id: None,
                action: Action::Resume("again".into()),
            })
            .unwrap();
        let next = peer.claim("muse").unwrap().unwrap().task;
        assert_eq!(next.id, id);
        assert_eq!(next.epoch, old.epoch + 1);
        assert_eq!(next.state, TaskState::Accepted);
        drop(checks);
        (held, admission.join().unwrap())
    });

    if let Ok(record) = &result {
        wait_state(&app, &id, &record.id, TurnState::Completed).await;
    }
    let refused = matches!(result, Err(AppError::NotClaimed(ref task)) if task == &id);
    let launches = fs::read_to_string(log)
        .unwrap()
        .lines()
        .filter(|line| *line == "---")
        .count();
    assert_eq!((held, refused, launches), (true, true, usize::from(send)));
}

#[tokio::test]
async fn start_and_send_refused_while_submit_armed() {
    let root = TempDir::new("armed");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let scripts = root.path().join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    let script = write_script(&scripts, "fake-claude.sh", &claude_ok_script());

    let app = app_at(root.path()).with_program_override(
        AgentKind::Claude,
        vec!["sh".to_string(), script.to_string_lossy().into_owned()],
    );
    let task_id = edit_task(&app, workspace.clone()).await;
    app.store()
        .enable_agent(
            &workspace,
            AgentDef {
                agent: "claude".to_string(),
                model: None,
                env_pass: Vec::new(),
            },
        )
        .unwrap();

    let record = app
        .delegate_start("muse", &task_id, "claude", "first")
        .unwrap();
    wait_state(&app, &task_id, &record.id, TurnState::Completed).await;

    // Arm a submit: from here on the task counts as mid-submit.
    let _guard = app.begin_submit(&task_id).unwrap();
    let start_err = app
        .delegate_start("muse", &task_id, "claude", "late")
        .unwrap_err();
    assert!(
        matches!(start_err, AppError::NotClaimed(_)),
        "unexpected error: {start_err:?}"
    );
    let send_err = app
        .delegate_send("muse", &task_id, &record.id, "late")
        .unwrap_err();
    assert!(
        matches!(send_err, AppError::NotClaimed(_)),
        "unexpected error: {send_err:?}"
    );
    drop(_guard);

    // The gate lifts again once the submit guard drops.
    wait_state(&app, &task_id, &record.id, TurnState::Completed).await;
    app.delegate_send("muse", &task_id, &record.id, "after")
        .unwrap();
}

#[tokio::test]
async fn bump_failure_refuses_start() {
    let root = TempDir::new("bump-fail");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let scripts = root.path().join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    let script = write_script(&scripts, "fake-claude.sh", &claude_ok_script());

    let app = app_at(root.path()).with_program_override(
        AgentKind::Claude,
        vec!["sh".to_string(), script.to_string_lossy().into_owned()],
    );
    let task_id = edit_task(&app, workspace.clone()).await;
    app.store()
        .enable_agent(
            &workspace,
            AgentDef {
                agent: "claude".to_string(),
                model: None,
                env_pass: Vec::new(),
            },
        )
        .unwrap();
    // Open the registry while the state dir is still writable.
    let _ = app.delegate_state.get(app.store().state_dir()).unwrap();

    let state_dir = app.store().state_dir().to_path_buf();
    let prev = fs::metadata(&state_dir).unwrap().permissions();
    fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let result = app.delegate_start("muse", &task_id, "claude", "go");
    fs::set_permissions(&state_dir, prev).unwrap();
    let err = result.unwrap_err();
    assert!(
        matches!(err, AppError::Other(_)),
        "bump failure must surface, got {err:?}"
    );

    // No turn was registered.
    let sessions = app
        .delegate_state
        .get(app.store().state_dir())
        .unwrap()
        .sessions(&task_id)
        .unwrap();
    assert!(sessions.is_empty(), "failed start left {sessions:?}");
}

#[tokio::test]
async fn submit_refused_while_turn_runs() {
    let root = TempDir::new("running");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let scripts = root.path().join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    let script = write_script(&scripts, "fake-sleep.sh", &sleep_script());

    let app = app_at(root.path()).with_program_override(
        AgentKind::Claude,
        vec!["sh".to_string(), script.to_string_lossy().into_owned()],
    );
    let task_id = edit_task(&app, workspace.clone()).await;
    app.store()
        .enable_agent(
            &workspace,
            AgentDef {
                agent: "claude".to_string(),
                model: None,
                env_pass: Vec::new(),
            },
        )
        .unwrap();

    let record = app
        .delegate_start("muse", &task_id, "claude", "take your time")
        .unwrap();
    let err = app
        .submit("muse", &task_id, "done".to_string(), Vec::new())
        .unwrap_err();
    assert!(
        matches!(err, AppError::DelegationRunning),
        "unexpected error: {err:?}"
    );

    app.store()
        .set_check(
            &workspace,
            CheckDef {
                name: "ok".into(),
                argv: vec!["sh".into(), "-c".into(), "exit 0".into()],
                timeout_secs: 30,
                env_pass: vec![],
            },
        )
        .unwrap();
    let run = app
        .run_check(
            "muse",
            &task_id,
            "ok",
            std::time::Duration::from_secs(10),
            None,
        )
        .unwrap();
    assert!(
        matches!(run.progress, CheckProgress::Finished(report) if report.outcome == CheckOutcome::Passed)
    );
    let busy = app
        .delegate_send("muse", &task_id, &record.id, "again")
        .unwrap_err();
    assert_eq!(busy.delegate_failure(), Some(DelegateFailure::TurnRunning));
    app.delegate_cancel("muse", &task_id, &record.id).unwrap();
    wait_state(&app, &task_id, &record.id, TurnState::Cancelled).await;
    let completed = app
        .submit("muse", &task_id, "done".to_string(), Vec::new())
        .unwrap();
    assert_eq!(
        completed.result.unwrap().checks[0].outcome,
        CheckOutcome::Passed
    );
    assert_eq!(completed.state, TaskState::Completed);
}

/// Cancelling an already-cancelled task succeeds and re-runs turn cleanup
/// instead of failing the terminal state transition.
#[tokio::test]
async fn recancel_of_cancelled_task_reruns_turn_cleanup() {
    let root = TempDir::new("recancel");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    init_git_repo(&workspace);
    let scripts = root.path().join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    let script = write_script(&scripts, "fake-sleep.sh", &sleep_script());

    let app = app_at(root.path()).with_program_override(
        AgentKind::Claude,
        vec!["sh".to_string(), script.to_string_lossy().into_owned()],
    );
    let task_id = edit_task(&app, workspace.clone()).await;
    app.store()
        .enable_agent(
            &workspace,
            AgentDef {
                agent: "claude".to_string(),
                model: None,
                env_pass: Vec::new(),
            },
        )
        .unwrap();
    let _record = app
        .delegate_start("muse", &task_id, "claude", "take your time")
        .unwrap();

    let first = app.cancel(&task_id).unwrap();
    assert_eq!(first.task.state, TaskState::Cancelled);
    assert_eq!(
        first.stopped_turns + first.unverified_turns,
        1,
        "the running turn is accounted for exactly once: {first:?}"
    );

    let second = app.cancel(&task_id).unwrap();
    assert_eq!(second.task.state, TaskState::Cancelled);
    assert_eq!(second.stopped_turns, 0, "no live turn remains: {second:?}");
    assert_eq!(
        second.unverified_turns, 0,
        "no live turn remains: {second:?}"
    );
}
