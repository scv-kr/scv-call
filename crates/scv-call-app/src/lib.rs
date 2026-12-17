use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Write as _,
    fs::{self, OpenOptions},
    io::{ErrorKind, Write as _},
    ops::Deref,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use scv_call_core::{
    CheckDef, CheckOutcome, CheckReport, FileStore, NewTask, ShellMode, StoreError, Task, TaskKind,
    TaskResult, TaskState, WakeMode, now_rfc3339, rfc3339_at,
};
use scv_call_wake::{WakeOutcome, WakeReport};
use scv_call_workspace::{
    AccessMode, CheckOutput, RunOutput, SandboxPolicy, TreeEntry, TreeSnapshot, Workspace,
    WorkspaceError,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

mod activity;
mod delegate;
mod project;

pub use activity::{
    ActivityEntry, ActivityKind, MAX_ACTIVITY_FILE_BYTES, MAX_MESSAGE_CHARS,
    MAX_RESULT_ACTIVITY_CHARS, MAX_STATE_ACTIVITY_CHARS, MAX_TOOL_SUMMARY_CHARS, truncate_chars,
};

pub use delegate::DelegateFailure;

/// Name of the server-generated review check; reserved, never accepted from an assistant.
pub const WORKSPACE_CHECK: &str = "workspace_unchanged";
/// Maximum time one run_check call waits before reporting a check as running.
pub const CHECK_WAIT: Duration = Duration::from_secs(25);
/// Detail recorded when a check observes a workspace change during its own run.
const WORKSPACE_CHANGED_DURING: &str = "workspace changed during the run";
/// Detail prefix when a recorded check no longer matches at submit.
const WORKSPACE_CHANGED_AFTER: &str = "workspace changed after the run";
/// Cap on a freshness `not_run` detail (the existing 1,000-char detail cap).
const MAX_CHANGE_DETAIL_CHARS: usize = 1000;
/// Changed paths listed in a freshness detail.
const MAX_CHANGED_PATHS: usize = 5;
/// Cap on one listed path in a freshness detail.
const MAX_CHANGED_PATH_CHARS: usize = 120;
/// Cap on a write generation's last-bump note.
const MAX_BUMP_NOTE_CHARS: usize = 200;
/// Largest snapshot (status lines plus dirty hashes) kept with a check
/// fingerprint so a later digest change can name paths; larger or
/// non-git snapshots only report that the digest changed.
const MAX_FINGERPRINT_SNAPSHOT_ENTRIES: usize = 500;
const CHECK_START_FAILED: &str = "could not start";

/// Fails closed: an assistant record that cannot be read refuses the
/// spawn instead of running it unconfined. Only `on` runs unconfined; under
/// `off` the only spawns left are registered checks, and they are confined
/// too, so files the assistant wrote cannot run outside the workspace.
fn sandbox_policy_for(store: &FileStore, task: &Task) -> Result<Option<SandboxPolicy>, StoreError> {
    let assistant = store.get_assistant(&task.assistant)?;
    Ok((assistant.shell != ShellMode::On).then(|| SandboxPolicy {
        temp_dir: task.workspace.join(".scv-call-tmp").join(&task.id),
        cache_dir: task.workspace.join(".scv-call-cache"),
    }))
}

/// Record best-effort sandbox boundary hits from a command's captured output.
/// The same tool activity entry is the owner-visible notice in task watch.
fn record_boundary_denials(store: &FileStore, task_id: &str, output: &str) {
    if output.is_empty() {
        return;
    }
    let Ok(task) = store.get(task_id) else {
        return;
    };
    let Ok(assistant) = store.get_assistant(&task.assistant) else {
        return;
    };
    if assistant.shell == ShellMode::On {
        return;
    }
    for path in scv_call_workspace::boundary_denials(output, &task.workspace) {
        let text = format!("boundary denied: {path}");
        if let Err(err) = scv_call_core::activity::record_activity(
            store.state_dir(),
            task_id,
            &task.assistant,
            ActivityKind::Tool,
            &text,
        ) {
            eprintln!(
                "{}",
                activity::format_warning(
                    "cannot record boundary denial",
                    &format!("task {task_id}: {err}")
                )
            );
        }
    }
}

#[derive(Clone)]
pub struct App {
    store: Arc<FileStore>,
    sandbox: Option<SandboxPolicy>,
    checks: Arc<CheckRegistry>,
    processes: Arc<Mutex<HashMap<String, TaskProcesses>>>,
    delegate_state: Arc<delegate::DelegateState>,
    task_locks: TaskLockMap,
    #[cfg(test)]
    fail_check_spawn: Arc<AtomicBool>,
}

type ProcessHandle = scv_call_workspace::SharedProcess;

/// Live processes a task may hold at once. A foreground `run_command`
/// entry counts only once it has yielded.
const MAX_LIVE_PROCESSES: usize = 4;
/// Finished processes kept listable per task; when more finish, the oldest
/// finished entries are dropped first. Running entries are never dropped.
pub const MAX_FINISHED_PROCESSES: usize = 16;
/// Characters of the command kept for `process_list`.
const PROCESS_COMMAND_CHARS: usize = 200;

/// How a task process came to be in the process table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessOrigin {
    /// Started with `background: true`.
    Background,
    /// A foreground `run_command` that outlived its yield point.
    Yielded,
    /// A foreground `run_command`, registered at spawn so it stays
    /// reachable (`process_list`, `process_read`, `process_kill`) when the
    /// waiting call is dropped.
    Foreground,
}

/// One row of `process_list`.
#[derive(Debug, Clone, Serialize)]
pub struct ProcessSummary {
    pub process_id: String,
    pub pid: u32,
    pub command: String,
    pub origin: ProcessOrigin,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub started_at: String,
    pub duration_ms: u64,
    pub output_bytes: u64,
}

#[derive(Clone)]
struct ProcessEntry {
    id: String,
    handle: ProcessHandle,
    origin: ProcessOrigin,
    command: String,
    started_at: SystemTime,
    // Shared by registry snapshots; published only after the generation write.
    exit_recorded: Arc<AtomicBool>,
}

/// A task's process table: ids are `p1`, `p2`, ... in registration order
/// and are never reused, so dropping finished entries keeps ids stable.
#[derive(Clone, Default)]
struct TaskProcesses {
    last_id: usize,
    entries: Vec<ProcessEntry>,
}

impl TaskProcesses {
    fn register(
        &mut self,
        handle: ProcessHandle,
        origin: ProcessOrigin,
        command: &str,
    ) -> (String, Arc<AtomicBool>) {
        let exit_recorded = Arc::new(AtomicBool::new(false));
        self.last_id += 1;
        let id = format!("p{}", self.last_id);
        self.entries.push(ProcessEntry {
            id: id.clone(),
            handle,
            origin,
            command: command.chars().take(PROCESS_COMMAND_CHARS).collect(),
            started_at: SystemTime::now(),
            exit_recorded: exit_recorded.clone(),
        });
        self.prune();
        (id, exit_recorded)
    }

    /// Running entries counting toward `MAX_LIVE_PROCESSES`; foreground
    /// entries that have not yielded do not count.
    fn live(&self) -> Result<usize, WorkspaceError> {
        let mut live = 0;
        for entry in &self.entries {
            if entry.origin != ProcessOrigin::Foreground {
                live += usize::from(entry.handle.lock().unwrap().running()?);
            }
        }
        Ok(live)
    }

    /// Drop the oldest finished entries beyond `MAX_FINISHED_PROCESSES`.
    fn prune(&mut self) {
        let running: Vec<bool> = self
            .entries
            .iter()
            .map(|entry| entry.handle.lock().unwrap().running().unwrap_or(false))
            .collect();
        let mut excess = running
            .iter()
            .filter(|running| !**running)
            .count()
            .saturating_sub(MAX_FINISHED_PROCESSES);
        let mut index = 0;
        self.entries.retain(|_| {
            let keep = running[index] || excess == 0;
            if !keep {
                excess -= 1;
            }
            index += 1;
            keep
        });
    }

    fn handles(&self) -> Vec<(ProcessHandle, Arc<AtomicBool>)> {
        self.entries
            .iter()
            .map(|entry| (entry.handle.clone(), entry.exit_recorded.clone()))
            .collect()
    }
}

pub struct TaskWorkspace {
    app: App,
    workspace: Workspace,
    task_id: String,
    assistant: String,
}

impl Deref for TaskWorkspace {
    type Target = Workspace;

    fn deref(&self) -> &Workspace {
        &self.workspace
    }
}

impl TaskWorkspace {
    pub fn write_file(&self, rel: &str, content: &str) -> Result<(), AppError> {
        self.bracketed(&format!("write_file {rel}"), || {
            self.workspace.write_file(rel, content)
        })
    }

    pub fn append_file(&self, rel: &str, content: &str) -> Result<(), AppError> {
        self.bracketed(&format!("write_file append {rel}"), || {
            self.workspace.append_file(rel, content)
        })
    }

    pub fn replace_in_file(&self, rel: &str, old: &str, new: &str) -> Result<(), AppError> {
        self.bracketed(&format!("edit_file {rel}"), || {
            self.workspace.replace_in_file(rel, old, new)
        })
    }

    pub fn edit_file(&self, rel: &str, edits: &[(String, String)]) -> Result<(), AppError> {
        self.bracketed(&format!("edit_file {rel}"), || {
            self.workspace.edit_file(rel, edits)
        })
    }

    pub fn apply_patch(&self, patch: &str) -> Result<Vec<String>, AppError> {
        self.bracketed_result("edit_file patch", || self.workspace.apply_patch(patch))
    }

    /// The trusted origin and this clone's server-owned mirror,
    /// `<state>/git-mirrors/<assistant>/<sha256(clone path)[..16]>.git`, so
    /// two clones of one assistant never share refs.
    fn git_target(&self) -> Result<(PathBuf, String), AppError> {
        let store = self.app.store();
        let origin = store.clone_origin(&self.assistant, self.root())?;
        let mirrors = store.state_dir().join("git-mirrors");
        ensure_private_dir(&mirrors).map_err(StoreError::from)?;
        let mirrors = mirrors.join(&self.assistant);
        ensure_private_dir(&mirrors).map_err(StoreError::from)?;
        let hash = Sha256::digest(self.root().as_os_str().as_encoded_bytes());
        let key: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
        Ok((mirrors.join(format!("{key}.git")), origin))
    }

    /// Clone-side git for fetch and push always runs confined, whatever
    /// the assistant's shell mode, with the same temp and cache dirs as a
    /// sandboxed command of this task.
    fn git_sandbox(&self) -> SandboxPolicy {
        SandboxPolicy {
            temp_dir: self.root().join(".scv-call-tmp").join(&self.task_id),
            cache_dir: self.root().join(".scv-call-cache"),
        }
    }

    pub fn git_fetch(&self) -> Result<String, AppError> {
        let (mirror, origin) = self.git_target()?;
        let policy = self.git_sandbox();
        let fetch = || self.workspace.git_fetch(&mirror, &origin, &policy);
        let output = match self.mode() {
            AccessMode::ReadOnly => fetch()?,
            AccessMode::ReadWrite => self.bracketed_result("git fetch", fetch)?,
        };
        self.git_activity("git fetch");
        Ok(output)
    }

    pub fn git_push(&self) -> Result<String, AppError> {
        let branch = self.git_publish_branch()?;
        let summary = format!("git push {branch}");
        let (mirror, origin) = self.git_target()?;
        let policy = self.git_sandbox();
        let output = self.bracketed_result(&summary, || {
            self.workspace.git_push(&mirror, &origin, &branch, &policy)
        })?;
        self.git_activity(&summary);
        Ok(output)
    }

    pub fn git_pr_create(&self, title: &str, body: &str) -> Result<String, AppError> {
        let lock = self.app.task_lock(&self.task_id);
        let _guard = lock.lock();
        self.app
            .ensure_task_writable(&self.assistant, &self.task_id)?;
        let branch = self.git_publish_branch()?;
        let (mirror, origin) = self.git_target()?;
        let url = self
            .workspace
            .git_pr_create(&mirror, &origin, &branch, title, body)?;
        self.git_activity(&format!("git pr_create {url}"));
        Ok(url)
    }

    fn git_publish_branch(&self) -> Result<String, AppError> {
        if self.mode() == AccessMode::ReadOnly {
            return Err(WorkspaceError::ReadOnly.into());
        }
        let branch = self
            .app
            .store
            .rules_for(&self.assistant)?
            .and_then(|rules| rules.branch)
            .ok_or_else(|| WorkspaceError::Invalid("assistant has no rules.branch".into()))?;
        scv_call_core::rules::validate_branch(&branch)?;
        Ok(branch)
    }

    fn git_activity(&self, summary: &str) {
        self.app.record_activity_warning(
            &self.task_id,
            &self.assistant,
            ActivityKind::Tool,
            summary,
        );
    }

    /// Serialize the whole write with `submit` for this task, re-check the
    /// claim inside the lock, then bump the write generation before the write
    /// so a check that overlaps it sees a change, and again after it, so a
    /// check that started between the first bump and the write also sees one.
    /// No write happens unless the first bump is persisted.
    /// `source` names the tool (and path) in the generation's last-bump note.
    fn bracketed(
        &self,
        source: &str,
        write: impl FnOnce() -> Result<(), WorkspaceError>,
    ) -> Result<(), AppError> {
        let lock = self.app.task_lock(&self.task_id);
        let _guard = lock.lock();
        self.app
            .ensure_task_writable(&self.assistant, &self.task_id)?;
        let bump = || self.app.bump_write_generation(&self.task_id, source);
        bump()?;
        let written = write();
        let bumped = bump();
        written?;
        bumped
    }

    fn bracketed_result<T>(
        &self,
        source: &str,
        write: impl FnOnce() -> Result<T, WorkspaceError>,
    ) -> Result<T, AppError> {
        let lock = self.app.task_lock(&self.task_id);
        let _guard = lock.lock();
        self.app
            .ensure_task_writable(&self.assistant, &self.task_id)?;
        let bump = || self.app.bump_write_generation(&self.task_id, source);
        bump()?;
        let written = write();
        let bumped = bump();
        let value = written?;
        bumped?;
        Ok(value)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error(transparent)]
    Store(#[from] scv_call_core::StoreError),
    #[error(transparent)]
    Workspace(#[from] scv_call_workspace::WorkspaceError),
    #[error("task {0} is not accepted by this assistant")]
    NotClaimed(String),
    #[error("unknown check: {0}")]
    UnknownCheck(String),
    #[error("check is still running: {0}")]
    CheckRunning(String),
    #[error("at most four live processes per task")]
    ProcessLimitExceeded,
    #[error("delegation needs an edit task")]
    DelegationNeedsEdit,
    #[error("agent not enabled for this workspace: {0}")]
    AgentNotEnabled(String),
    #[error("delegated turn still running")]
    DelegationRunning,
    #[error(transparent)]
    Delegate(#[from] scv_call_delegate::runner::DelegateError),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[derive(Debug, Clone, Serialize)]
pub struct Assignment {
    pub task: scv_call_core::Task,
    pub access: scv_call_workspace::AccessMode,
    pub checks: Vec<String>,
    pub check_commands: Vec<CheckCommand>,
    pub agents: Vec<String>,
    /// Every known delegate agent with whether this task can use it with
    /// `delegate_start` (enabled for the workspace and an edit task).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub delegate_agents: Vec<DelegateAgent>,
    #[serde(skip)]
    pub resumed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DelegateAgent {
    pub name: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckCommand {
    pub name: String,
    pub argv: Vec<String>,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub enum CheckProgress {
    Running,
    Finished(CheckReport),
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckRun {
    pub name: String,
    pub progress: CheckProgress,
    pub output: String,
    pub elapsed_secs: u64,
    /// Absolute byte offset into the check's combined output to pass as
    /// `since` on the next call.
    pub next: u64,
    /// Set only for a running check read with `since`: true when `since`
    /// predates the bytes still held in the live buffer.
    pub dropped: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CommandOutput {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    /// True when the command outlived `yield_after` and was registered as a
    /// task background process instead of being waited on; `process_id` and
    /// `pid` then name it, `exit_code` is null and the streams are empty
    /// (read them with `process_read`, which includes pre-yield output).
    pub yielded: bool,
    pub process_id: Option<String>,
    pub pid: Option<u32>,
}

type CheckKey = (String, String);
type CheckEntries = HashMap<CheckKey, CheckEntry>;

#[derive(Clone)]
struct LiveCheck {
    epoch: u64,
    cancel: Arc<AtomicBool>,
    output: CheckOutput,
    started: Instant,
}

enum CheckEntry {
    Running {
        live: LiveCheck,
        def_sha256: String,
        waiters: usize,
    },
    Finished {
        epoch: u64,
        def_sha256: String,
        report: CheckReport,
        output: String,
        elapsed_secs: u64,
        /// Absolute byte count of the run's combined output.
        output_end: u64,
        waiters: usize,
    },
}

impl CheckEntry {
    fn epoch(&self) -> u64 {
        match self {
            Self::Running { live, .. } => live.epoch,
            Self::Finished { epoch, .. } => *epoch,
        }
    }
}

struct CheckRegistry {
    state: Mutex<CheckState>,
    ready: Condvar,
}

struct CheckState {
    entries: CheckEntries,
    submitting: HashSet<String>,
}

struct SubmitGuard<'a> {
    registry: &'a CheckRegistry,
    task_id: &'a str,
    armed: bool,
}

impl SubmitGuard<'_> {
    fn complete(mut self) {
        let removed = {
            let mut state = self.registry.lock();
            let removed = clear_entries_locked(&mut state, self.task_id);
            state.submitting.remove(self.task_id);
            removed
        };
        if removed {
            self.registry.ready.notify_all();
        }
        self.armed = false;
    }
}

impl Drop for SubmitGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self.registry.lock();
        state.submitting.remove(self.task_id);
    }
}

fn clear_entries_locked(state: &mut CheckState, task_id: &str) -> bool {
    let before = state.entries.len();
    state.entries.retain(|(entry_task, _), entry| {
        if entry_task != task_id {
            return true;
        }
        if let CheckEntry::Running { live, .. } = entry {
            live.cancel.store(true, Ordering::Release);
        }
        false
    });
    state.entries.len() != before
}

impl Default for CheckRegistry {
    fn default() -> Self {
        Self {
            state: Mutex::new(CheckState {
                entries: HashMap::new(),
                submitting: HashSet::new(),
            }),
            ready: Condvar::new(),
        }
    }
}

impl CheckRegistry {
    fn lock(&self) -> MutexGuard<'_, CheckState> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn wait<'a>(
        &self,
        guard: MutexGuard<'a, CheckState>,
        timeout: Duration,
    ) -> MutexGuard<'a, CheckState> {
        self.ready
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|err| err.into_inner())
            .0
    }
}

/// Counts this call as a waiter while it is attached to a running check.
/// Release explicitly on normal exits; Drop is the fallback that prevents a
/// leaked waiter count if a path returns or unwinds early.
struct WaiterGuard<'a> {
    registry: &'a CheckRegistry,
    key: &'a CheckKey,
    epoch: u64,
    active: bool,
}

impl<'a> WaiterGuard<'a> {
    fn new(registry: &'a CheckRegistry, key: &'a CheckKey, epoch: u64) -> Self {
        Self {
            registry,
            key,
            epoch,
            active: false,
        }
    }

    fn attach(&mut self, state: &mut CheckState) {
        if let Some(CheckEntry::Running { waiters, .. }) = state.entries.get_mut(self.key) {
            *waiters += 1;
            self.active = true;
        }
    }

    fn release(&mut self, state: &mut CheckState) {
        if !self.active {
            return;
        }
        self.active = false;
        release_waiter(state, self.key, self.epoch);
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut state = self.registry.lock();
        release_waiter(&mut state, self.key, self.epoch);
    }
}

fn release_waiter(state: &mut CheckState, key: &CheckKey, epoch: u64) {
    let remove = match state
        .entries
        .get_mut(key)
        .filter(|entry| entry.epoch() == epoch)
    {
        Some(CheckEntry::Running { waiters, .. }) => {
            *waiters = waiters.saturating_sub(1);
            false
        }
        Some(CheckEntry::Finished { waiters, .. }) => {
            if *waiters <= 1 {
                true
            } else {
                *waiters -= 1;
                false
            }
        }
        None => false,
    };
    if remove {
        state.entries.remove(key);
    }
}

#[derive(Serialize, Deserialize)]
struct StoredSnapshot {
    head: Option<String>,
    status: String,
    dirty_hashes: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tree: Option<Vec<TreeEntry>>,
}

#[derive(Serialize, Deserialize)]
struct StoredFingerprint {
    #[serde(default)]
    def_sha256: String,
    sha256: String,
    #[serde(default)]
    generation: u64,
    /// Small git snapshot behind `sha256`, so submit can name changed paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot: Option<StoredSnapshot>,
}

impl From<TreeSnapshot> for StoredSnapshot {
    fn from(snapshot: TreeSnapshot) -> Self {
        Self {
            head: snapshot.head,
            status: snapshot.status,
            dirty_hashes: snapshot.dirty_hashes,
            tree: snapshot.tree,
        }
    }
}

impl From<StoredSnapshot> for TreeSnapshot {
    fn from(snapshot: StoredSnapshot) -> Self {
        Self {
            head: snapshot.head,
            status: snapshot.status,
            dirty_hashes: snapshot.dirty_hashes,
            tree: snapshot.tree,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CancelOutcome {
    #[serde(flatten)]
    pub task: Task,
    pub stopped_turns: usize,
    /// Turns that could not be verified and were marked `Lost` on disk.
    /// Unlike `stopped_turns`, these are reported so "no live turn was
    /// found" stays distinguishable from "a turn existed but its process
    /// could not be confirmed dead".
    pub unverified_turns: usize,
}

impl Deref for CancelOutcome {
    type Target = Task;

    fn deref(&self) -> &Task {
        &self.task
    }
}

fn requested_wake() -> WakeOutcome {
    WakeOutcome::Pending {
        reason: "requested".to_string(),
    }
}

impl App {
    pub fn new(store: Arc<FileStore>) -> App {
        App {
            store,
            sandbox: None,
            checks: Arc::new(CheckRegistry::default()),
            processes: Arc::default(),
            delegate_state: Arc::new(delegate::DelegateState::new()),
            task_locks: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(test)]
            fail_check_spawn: Arc::default(),
        }
    }

    pub fn with_sandbox(mut self, sandbox: Option<SandboxPolicy>) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// The sandbox for a task: an App-wide override (tests) or the
    /// assistant's shell mode.
    fn sandbox_for(&self, task: &Task) -> Result<Option<SandboxPolicy>, StoreError> {
        match &self.sandbox {
            Some(sandbox) => Ok(Some(sandbox.clone())),
            None => sandbox_policy_for(&self.store, task),
        }
    }

    fn open_task_workspace(&self, task: &Task, mode: AccessMode) -> Result<Workspace, AppError> {
        let mut workspace = Workspace::open(&task.workspace, mode)?;
        workspace.set_sandbox(self.sandbox_for(task)?);
        Ok(workspace)
    }

    fn open_workspace(&self, root: &Path, mode: AccessMode) -> Result<Workspace, WorkspaceError> {
        let mut workspace = Workspace::open(root, mode)?;
        workspace.set_sandbox(self.sandbox.clone());
        Ok(workspace)
    }

    /// The per-task lock that serializes workspace writes, submit and cancel.
    /// Its map entry is dropped with the last holder, so ids that callers made
    /// up (or tasks that ended) do not accumulate.
    fn task_lock(&self, task_id: &str) -> TaskLock {
        let mut locks = self
            .task_locks
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let lock = Arc::clone(locks.entry(task_id.to_string()).or_default());
        TaskLock {
            map: Arc::clone(&self.task_locks),
            task_id: task_id.to_string(),
            lock: Some(lock),
        }
    }

    fn ensure_task_writable(&self, assistant: &str, task_id: &str) -> Result<(), AppError> {
        if self.checks.lock().submitting.contains(task_id) {
            return Err(AppError::NotClaimed(task_id.to_string()));
        }
        self.claimed_task(assistant, task_id)?;
        Ok(())
    }

    pub fn store(&self) -> &Arc<FileStore> {
        &self.store
    }

    pub async fn create_task(&self, new: NewTask) -> Result<(Task, WakeOutcome), AppError> {
        let (task, mode) = self.create_task_record(new)?;
        self.wake_and_record(task, mode).await
    }

    pub async fn create_task_detached(
        &self,
        new: NewTask,
    ) -> Result<(Task, WakeOutcome, tokio::task::JoinHandle<()>), AppError> {
        let (task, mode) = self.create_task_record(new)?;
        let handle = self.spawn_wake(task.clone(), mode, true);
        Ok((task, requested_wake(), handle))
    }

    fn create_task_record(&self, new: NewTask) -> Result<(Task, WakeMode), AppError> {
        let config = self.store.get_assistant(&new.assistant)?;
        // One lock hold from Created to WakeRequested: a polling assistant
        // can never observe the intermediate Created state and claim the
        // task before the wake is requested.
        let task = self.store.create_requesting_wake(new)?;
        self.record_activity_warning(
            &task.id,
            &task.assistant,
            ActivityKind::State,
            "wake_requested",
        );
        Ok((task, config.wake))
    }

    /// Notify an already accepted attempt without changing its task state.
    pub async fn wake_message(
        &self,
        receipt: &scv_call_core::collab::Receipt,
    ) -> Result<WakeOutcome, AppError> {
        let task = self.store.get(&receipt.id)?;
        if task.epoch != receipt.epoch || task.state != TaskState::Accepted {
            return Err(AppError::NotClaimed(receipt.id.clone()));
        }
        let mode = self.store.get_assistant(&task.assistant)?.wake;
        let intent = scv_call_core::collab::Intent {
            key: scv_call_core::collab::Key {
                id: task.id.clone(),
                epoch: task.epoch,
            },
            seq: receipt.seq,
            assistant: task.assistant.clone(),
        };
        let (_, outcome) = self.run_wake(task, mode, None).await?;
        if outcome.reached_assistant() || matches!(outcome, WakeOutcome::Pending { .. }) {
            self.store.settle_wake(&intent, true)?;
        }
        Ok(outcome)
    }

    pub async fn rewake(&self, task_id: &str) -> Result<(Task, WakeOutcome), AppError> {
        let (task, mode, attempt) = self.prepare_rewake(task_id)?;
        self.run_wake(task, mode, attempt).await
    }

    pub async fn rewake_detached(
        &self,
        task_id: &str,
    ) -> Result<(Task, WakeOutcome, tokio::task::JoinHandle<()>), AppError> {
        let (task, mode, attempt) = self.prepare_rewake(task_id)?;
        let handle = self.spawn_attempt(task.clone(), mode, attempt);
        Ok((task, requested_wake(), handle))
    }

    fn prepare_rewake(
        &self,
        task_id: &str,
    ) -> Result<(Task, WakeMode, Option<WakeAttempt>), AppError> {
        let lock = self.task_lock(task_id);
        let mut guard = lock.lock();
        let mut task = self.store.get(task_id)?;
        let config = self.store.get_assistant(&task.assistant)?;
        let record_outcome = match task.state {
            TaskState::Created | TaskState::WakeFailed => {
                task = self
                    .store
                    .transition(&task.id, TaskState::WakeRequested, None)?;
                self.record_activity_warning(
                    &task.id,
                    &task.assistant,
                    ActivityKind::State,
                    "wake_requested",
                );
                true
            }
            TaskState::WakeRequested => true,
            TaskState::WakeDelivered => false,
            state => {
                return Err(StoreError::InvalidTransition {
                    from: state,
                    to: TaskState::WakeRequested,
                }
                .into());
            }
        };
        let attempt = if record_outcome {
            guard.latest += 1;
            let number = guard.latest;
            drop(guard);
            Some(WakeAttempt {
                lock,
                number,
                epoch: task.epoch,
            })
        } else {
            None
        };
        Ok((task, config.wake, attempt))
    }

    fn spawn_wake(
        &self,
        task: Task,
        mode: WakeMode,
        record_outcome: bool,
    ) -> tokio::task::JoinHandle<()> {
        let attempt = record_outcome.then(|| self.begin_task_wake(&task));
        self.spawn_attempt(task, mode, attempt)
    }

    fn spawn_attempt(
        &self,
        task: Task,
        mode: WakeMode,
        attempt: Option<WakeAttempt>,
    ) -> tokio::task::JoinHandle<()> {
        let app = self.clone();
        tokio::spawn(async move {
            if let Err(err) = app.run_wake(task, mode, attempt).await {
                eprintln!("scv-call-app: background wake failed: {err:#}");
            }
        })
    }

    pub fn cancel(&self, task_id: &str) -> Result<CancelOutcome, AppError> {
        // A first cancel may have stored `Cancelled` and then failed while
        // stopping delegation turns. Re-running cancel must still be able to
        // finish that cleanup, so an already-cancelled task skips the
        // transition (which would reject a terminal state) and goes
        // straight to turn cleanup. Other terminal states stay rejected.
        // Wait for an in-flight write or submit, so none lands after the
        // task is cancelled.
        let lock = self.task_lock(task_id);
        let guard = lock.lock();
        let current = self.store.get(task_id)?;
        let task = if current.state == TaskState::Cancelled {
            current
        } else {
            let cancelled = self.store.transition(task_id, TaskState::Cancelled, None)?;
            self.record_activity_warning(
                &cancelled.id,
                &cancelled.assistant,
                ActivityKind::State,
                "cancelled",
            );
            cancelled
        };
        drop(guard);
        self.clear_task_entries(task_id);
        let turns = scv_call_delegate::runner::cancel_task_turns(self.store.state_dir(), task_id)?;
        Ok(CancelOutcome {
            task,
            stopped_turns: turns.stopped,
            unverified_turns: turns.unverified,
        })
    }

    fn claim_gate(&self, assistant: &str) -> Result<fs::File, AppError> {
        let key = format!("{:x}", Sha256::digest(assistant.as_bytes()));
        let path = self.store.state_dir().join(format!("claim-{key}.lock"));
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .map_err(anyhow::Error::from)?;
        let deadline = Instant::now() + Duration::from_millis(100);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(AppError::Other(anyhow::anyhow!(
                        "claim snapshot is being prepared; retry"
                    )));
                }
                Err(fs::TryLockError::Error(err)) => return Err(AppError::Other(err.into())),
            }
        }
    }

    pub fn claim(&self, assistant: &str) -> Result<Option<Assignment>, AppError> {
        let gate = self.claim_gate(assistant)?;
        let Some(mut claim) = self.store.claim_next(assistant)? else {
            return Ok(None);
        };
        if claim.resumed {
            drop(gate);
        }
        let lock = self.task_lock(&claim.task.id);
        let _guard = lock.lock();
        claim.task = self.store.get(&claim.task.id)?;
        // A resumed claim returns an already-accepted task; keep its original
        // claim-time snapshot so workspace changes made during the task stay visible.
        if !claim.resumed && claim.task.state == TaskState::Accepted {
            self.record_activity_warning(
                &claim.task.id,
                assistant,
                ActivityKind::State,
                "accepted",
            );
            let key = attempt_key(&claim.task.id, claim.task.epoch);
            let previous = attempt_key(&claim.task.id, claim.task.epoch.saturating_sub(1));
            let captured = self
                .clear_claim_snapshot(&previous)
                .and_then(|()| self.capture_claim_snapshot(&claim.task, &key));
            if let Err(detail) = captured
                && let Err(err) = self.write_claim_snapshot_error(&key, &detail)
            {
                eprintln!(
                    "scv-call-app: cannot record claim-time snapshot failure for {}: {err}",
                    claim.task.id
                );
            }
        }
        claim.task = self.store.get(&claim.task.id)?;
        let check_commands = self.registered_check_commands(&claim.task);
        let checks = check_commands
            .iter()
            .map(|check| check.name.clone())
            .collect();
        let access = access_mode(claim.task.kind);
        let agents = self.enabled_agent_names(&claim.task);
        // Delegation is opt-in (`scv-call delegation on`): while the switch
        // is off the assignment does not mention delegate agents at all.
        let delegation = self.store.delegation_enabled().unwrap_or(false);
        let delegate_agents = scv_call_core::DELEGATE_AGENTS
            .iter()
            .filter(|_| delegation)
            .map(|name| DelegateAgent {
                name: (*name).to_string(),
                enabled: agents.iter().any(|enabled| enabled == name),
            })
            .collect();
        Ok(Some(Assignment {
            task: claim.task,
            access,
            checks,
            check_commands,
            agents,
            delegate_agents,
            resumed: claim.resumed,
        }))
    }

    pub fn workspace(&self, assistant: &str, task_id: &str) -> Result<TaskWorkspace, AppError> {
        let task = self.claimed_task(assistant, task_id)?;
        let workspace = self.open_task_workspace(&task, access_mode(task.kind))?;
        Ok(TaskWorkspace {
            app: self.clone(),
            workspace,
            task_id: task.id,
            assistant: assistant.to_string(),
        })
    }

    /// Bump the task's write generation, noting `source` (the tool and,
    /// for file tools, the workspace-relative path) as the last bump.
    pub fn bump_write_generation(&self, task_id: &str, source: &str) -> Result<(), AppError> {
        bump_write_generation_file(self.store.state_dir(), task_id, source)
            .map(|_| ())
            .map_err(|detail| AppError::Other(anyhow::anyhow!("{detail}")))
    }

    /// Best effort: branch inspection never changes whether a result can be submitted.
    fn submission_branch_warning(&self, task: &Task) -> Option<String> {
        let expected = self.store.rules_for(&task.assistant).ok()??.branch?;
        let workspace = self
            .open_workspace(&task.workspace, AccessMode::ReadOnly)
            .ok()?;
        match workspace.git_branch().ok()? {
            Some(actual) if actual == expected => None,
            Some(actual) => {
                let actual = truncate_chars(&format!("{actual:?}"), 150);
                Some(format!(
                    "Branch mismatch: expected {expected:?}, found {actual}."
                ))
            }
            None => Some(format!(
                "Branch mismatch: expected {expected:?}, but HEAD is detached."
            )),
        }
    }

    pub fn submit(
        &self,
        assistant: &str,
        task_id: &str,
        summary: String,
        mut checks: Vec<CheckReport>,
    ) -> Result<Task, AppError> {
        let lock = self.task_lock(task_id);
        let mut _guard = lock.lock();
        let mut task = self.claimed_task(assistant, task_id)?;
        if task.kind == TaskKind::Review && !self.claim_snapshot_ready(&task) {
            drop(_guard);
            let _gate = self.claim_gate(assistant)?;
            _guard = lock.lock();
            task = self.claimed_task(assistant, task_id)?;
        }
        let submitting = self.begin_submit(&task.id)?;
        // Server-generated checks cannot be supplied or overridden by the assistant.
        checks.retain(|check| check.name != WORKSPACE_CHECK);
        let mut unverified = None;
        if task.kind == TaskKind::Review {
            let report = self.workspace_check(&task);
            if report.outcome == CheckOutcome::NotRun {
                unverified = Some(
                    report
                        .detail
                        .clone()
                        .unwrap_or_else(|| "workspace snapshot could not be verified".to_string()),
                );
            }
            checks.insert(0, report);
        } else {
            let registered = self.store.list_checks(&task.workspace)?;
            let recorded = self.store.check_runs(&task.id)?;
            let names: BTreeSet<&str> = registered
                .iter()
                .map(|definition| definition.name.as_str())
                .collect();
            let current_snapshot = if recorded.is_empty() {
                None
            } else {
                workspace_snapshot(self, &task.workspace).ok()
            };
            let current_fingerprint = current_snapshot
                .as_ref()
                .and_then(|snapshot| snapshot_fingerprint(snapshot).ok());
            let current_generation = if recorded.is_empty() {
                None
            } else {
                self.check_generation(&task.id, task.epoch).ok()
            };
            checks.retain(|check| !names.contains(check.name.as_str()));
            for definition in registered {
                let report = match recorded
                    .iter()
                    .find(|report| report.name == definition.name)
                    .cloned()
                {
                    Some(report) => {
                        let stored = read_check_fingerprint(
                            self.store.state_dir(),
                            &task.id,
                            &definition.name,
                        );
                        let def_sha256 = check_definition_digest(&task.workspace, &definition)?;
                        let unchanged = match (&stored, &current_fingerprint, current_generation) {
                            (Some(stored), Some(current), Some(generation)) => {
                                stored.sha256.as_str() == current.as_str()
                                    && stored.generation == generation
                            }
                            _ => false,
                        };
                        if stored.as_ref().is_some_and(|stored| {
                            stored.def_sha256.is_empty() || stored.def_sha256 != def_sha256
                        }) {
                            not_run_report(
                                &definition.name,
                                "check definition changed or unavailable; rerun check",
                            )
                        } else if unchanged || report.outcome == CheckOutcome::NotRun {
                            // A recorded not_run cannot turn into a pass, so
                            // keep its own reason (fingerprint or record
                            // failure, start failure, panic) instead of
                            // replacing it with a stale-workspace guess.
                            report
                        } else {
                            not_run_report(
                                &definition.name,
                                &stale_check_detail(
                                    stored.as_ref(),
                                    current_snapshot.as_ref(),
                                    current_fingerprint.as_deref(),
                                    current_generation,
                                    read_write_generation_note(self.store.state_dir(), &task.id)
                                        .as_deref(),
                                ),
                            )
                        }
                    }
                    None => not_run_report(&definition.name, "not run during this task"),
                };
                checks.push(report);
            }
        }
        let warning = self.submission_branch_warning(&task);
        // Keep the warning at the front so it survives the activity excerpt limit.
        let activity_summary = warning
            .as_ref()
            .map(|warning| format!("{warning}\n{summary}"));
        let activity_summary = activity_summary.as_deref().unwrap_or(&summary);
        let result = TaskResult {
            summary: summary.clone(),
            checks,
            submitted_at: now_rfc3339(),
            warnings: warning.into_iter().collect(),
            delegations: self.delegation_summaries(&task.id)?,
            extras: Default::default(),
        };
        if let Some(detail) = unverified {
            // A review whose claim-time snapshot cannot be compared must not
            // be recorded as a completed verification, while preserving the
            // submitted summary and checks (including workspace_unchanged=not_run).
            let reason = format!("workspace_unchanged could not be verified: {detail}");
            let failed = self.store.submit_result_with_state(
                assistant,
                task_id,
                result,
                TaskState::Failed,
                Some(reason.clone()),
            )?;
            submitting.complete();
            self.record_activity_warning(
                &failed.id,
                assistant,
                ActivityKind::Result,
                activity_summary,
            );
            self.record_activity_warning(
                &failed.id,
                assistant,
                ActivityKind::State,
                &format!("failed: {reason}"),
            );
            return Ok(failed);
        }
        let completed = self.store.submit_result(assistant, task_id, result)?;
        submitting.complete();
        self.record_activity_warning(
            &completed.id,
            assistant,
            ActivityKind::Result,
            activity_summary,
        );
        self.record_activity_warning(&completed.id, assistant, ActivityKind::State, "completed");
        Ok(completed)
    }

    pub fn run_check(
        &self,
        assistant: &str,
        task_id: &str,
        name: &str,
        wait: Duration,
        since: Option<u64>,
    ) -> Result<CheckRun, AppError> {
        let task = self.claimed_task(assistant, task_id)?;
        if task.kind == TaskKind::Review {
            return Err(AppError::Workspace(
                scv_call_workspace::WorkspaceError::ReadOnly,
            ));
        }
        let sandbox = self.sandbox_for(&task)?;
        let definition = self
            .store
            .list_checks(&task.workspace)?
            .into_iter()
            .find(|definition| definition.name == name)
            .ok_or_else(|| AppError::UnknownCheck(name.to_string()))?;
        let def_sha256 = check_definition_digest(&task.workspace, &definition)?;
        let key = (task_id.to_string(), name.to_string());
        let deadline = Instant::now().checked_add(wait);
        let mut waiter = WaiterGuard::new(&self.checks, &key, task.epoch);
        let mut state = self.checks.lock();
        loop {
            if state.submitting.contains(task_id) {
                waiter.release(&mut state);
                return Err(AppError::NotClaimed(task_id.to_string()));
            }
            if let Some(entry) = state.entries.get(&key)
                && entry.epoch() != task.epoch
            {
                if entry.epoch() > task.epoch {
                    waiter.release(&mut state);
                    return Err(AppError::NotClaimed(task_id.to_string()));
                }
                if let CheckEntry::Running { live, .. } = entry {
                    live.cancel.store(true, Ordering::Release);
                }
                state.entries.remove(&key);
                self.checks.ready.notify_all();
            }
            match state.entries.get(&key) {
                Some(CheckEntry::Finished {
                    def_sha256: previous,
                    waiters: 0,
                    ..
                }) if previous != &def_sha256 => {
                    state.entries.remove(&key);
                }
                Some(
                    CheckEntry::Running {
                        def_sha256: previous,
                        ..
                    }
                    | CheckEntry::Finished {
                        def_sha256: previous,
                        ..
                    },
                ) if previous != &def_sha256 => {
                    waiter.release(&mut state);
                    return Err(AppError::CheckRunning(name.to_string()));
                }
                _ => {}
            }
            match state
                .entries
                .get(&key)
                .map(|entry| matches!(entry, CheckEntry::Running { .. }))
            {
                None => {
                    if waiter.active {
                        waiter.release(&mut state);
                        return Err(AppError::NotClaimed(task_id.to_string()));
                    }
                    let live = LiveCheck {
                        epoch: task.epoch,
                        cancel: Arc::new(AtomicBool::new(false)),
                        output: CheckOutput::default(),
                        started: Instant::now(),
                    };
                    state.entries.insert(
                        key.clone(),
                        CheckEntry::Running {
                            live: live.clone(),
                            waiters: 0,
                            def_sha256: def_sha256.clone(),
                        },
                    );

                    let still_accepted = match self.store.get(task_id) {
                        Ok(current) => {
                            current.epoch == task.epoch
                                && current.assistant == assistant
                                && current.state == TaskState::Accepted
                        }
                        Err(_) => false,
                    };
                    if !still_accepted {
                        let removed = state.entries.remove(&key).is_some();
                        drop(state);
                        if removed {
                            self.checks.ready.notify_all();
                        }
                        return Err(AppError::NotClaimed(task_id.to_string()));
                    }

                    let worker_app = self.clone();
                    let worker_key = key.clone();
                    let worker_workspace = task.workspace.clone();
                    let worker_definition = definition.clone();
                    let worker_digest = def_sha256.clone();
                    let worker_sandbox = sandbox.clone();
                    let spawn = move || {
                        std::thread::Builder::new()
                            .name("scv-call-check".to_string())
                            .spawn(move || {
                                execute_check(
                                    worker_app,
                                    worker_key,
                                    worker_workspace,
                                    worker_definition,
                                    worker_digest,
                                    worker_sandbox,
                                    live,
                                );
                            })
                    };
                    #[cfg(test)]
                    let spawned = if self.fail_check_spawn.swap(false, Ordering::Relaxed) {
                        Err(std::io::Error::other("injected spawn failure"))
                    } else {
                        spawn()
                    };
                    #[cfg(not(test))]
                    let spawned = spawn();
                    if spawned.is_err() {
                        let report = not_run_report(name, CHECK_START_FAILED);
                        remove_check_fingerprint(self.store.state_dir(), task_id, name);
                        if let Err(err) = self.store.record_check_run(task_id, report.clone()) {
                            eprintln!(
                                "{}",
                                activity::format_warning(
                                    "cannot record check run",
                                    &format!("task {task_id} check {name}: {err}")
                                )
                            );
                        }
                        if let Some(CheckEntry::Running { waiters, .. }) = state.entries.get(&key) {
                            let waiters = *waiters;
                            state.entries.insert(
                                key.clone(),
                                CheckEntry::Finished {
                                    epoch: task.epoch,
                                    def_sha256: def_sha256.clone(),
                                    report,
                                    output: String::new(),
                                    elapsed_secs: 0,
                                    output_end: 0,
                                    waiters,
                                },
                            );
                            self.checks.ready.notify_all();
                        }
                    }
                }
                Some(true) => {
                    if !waiter.active {
                        waiter.attach(&mut state);
                    }
                    let remaining = match deadline {
                        Some(deadline) => deadline.checked_duration_since(Instant::now()),
                        None => Some(wait),
                    };
                    let Some(remaining) = remaining else {
                        let Some(CheckEntry::Running { live, .. }) = state.entries.get(&key) else {
                            unreachable!();
                        };
                        let live = live.clone();
                        waiter.release(&mut state);
                        drop(state);
                        let (output, next, dropped) = match since {
                            Some(since) => {
                                let read = live.output.read_since(since);
                                (read.output, read.next, Some(read.dropped))
                            }
                            None => {
                                let (output, next) = live.output.preview_with_next();
                                (output, next, None)
                            }
                        };
                        return Ok(CheckRun {
                            name: name.to_string(),
                            progress: CheckProgress::Running,
                            output,
                            elapsed_secs: live.started.elapsed().as_secs(),
                            next,
                            dropped,
                        });
                    };
                    state = self.checks.wait(state, remaining);
                }
                Some(false) => {
                    let (report, output, elapsed_secs, output_end, waiters) =
                        match state.entries.get(&key) {
                            Some(CheckEntry::Finished {
                                report,
                                output,
                                elapsed_secs,
                                output_end,
                                waiters,
                                ..
                            }) => (
                                report.clone(),
                                output.clone(),
                                *elapsed_secs,
                                *output_end,
                                *waiters,
                            ),
                            _ => unreachable!(),
                        };
                    if waiter.active {
                        waiter.release(&mut state);
                    } else if waiters == 0 {
                        state.entries.remove(&key);
                    }
                    return Ok(CheckRun {
                        name: name.to_string(),
                        progress: CheckProgress::Finished(report),
                        output,
                        elapsed_secs,
                        next: output_end,
                        dropped: None,
                    });
                }
            }
        }
    }

    pub fn start_background(
        &self,
        assistant: &str,
        task_id: &str,
        command: &str,
        cwd: Option<&str>,
    ) -> Result<(String, u32), AppError> {
        let task = self.claimed_task(assistant, task_id)?;
        let workspace = self.open_task_workspace(&task, access_mode(task.kind))?;
        let env: Vec<_> = scv_call_core::BASE_ENV_PASS
            .iter()
            .map(|name| name.to_string())
            .collect();
        let mut registry = self.processes.lock().unwrap();
        if self.claimed_task(assistant, task_id)?.epoch != task.epoch {
            return Err(AppError::NotClaimed(task_id.to_string()));
        }
        let key = attempt_key(task_id, task.epoch);
        let live = match registry.get(&key) {
            Some(processes) => processes.live()?,
            None => 0,
        };
        if live >= MAX_LIVE_PROCESSES {
            return Err(AppError::ProcessLimitExceeded);
        }
        let mut bump_error = None;
        let result = workspace.start_background(command, cwd, &env, || {
            self.admit_spawn(task_id, task.kind == TaskKind::Edit)
                .map_err(|err| {
                    bump_error = Some(err);
                    WorkspaceError::Invalid("command admission failed".into())
                })
        });
        if let Some(err) = bump_error {
            return Err(err);
        }
        let process = result?;
        let pid = process.pid();
        if !registry.contains_key(&key) {
            self.watch_processes(&task)?;
        }
        let (id, _) = registry.entry(key).or_default().register(
            Arc::new(Mutex::new(process)),
            ProcessOrigin::Background,
            command,
        );
        Ok((id, pid))
    }

    fn check_generation(&self, id: &str, epoch: u64) -> Result<u64, String> {
        let handles = self
            .processes
            .lock()
            .unwrap()
            .get(&attempt_key(id, epoch))
            .map(TaskProcesses::handles)
            .unwrap_or_default();
        for (process, recorded) in &handles {
            if !recorded.load(Ordering::Acquire)
                && !process
                    .lock()
                    .unwrap()
                    .running()
                    .map_err(|e| e.to_string())?
            {
                record_process_exit(&self.store, id, epoch, recorded)?;
            }
        }
        // A previous attempt may have validated its epoch just before resume.
        // Serialize this baseline with its last write, even in another App.
        let dir = self.store.state_dir().join("write-gen");
        let _lock = if dir.is_dir() {
            Some(acquire_write_generation_lock(&dir, id)?)
        } else {
            None
        };
        if _lock.is_some() {
            // An exit that landed while waiting for the file lock was seen
            // as running above; settle it now that the baseline is
            // serialized, or submit would keep a stale Passed.
            settle_exits_locked(&self.store, id, epoch, &handles)?;
        }
        read_write_generation(self.store.state_dir(), id)
    }

    fn watch_processes(&self, task: &Task) -> Result<(), AppError> {
        let track_generation = task.kind == TaskKind::Edit;
        let id = task.id.clone();
        let assistant = task.assistant.clone();
        let epoch = task.epoch;
        let key = attempt_key(&id, epoch);
        let registry = Arc::downgrade(&self.processes);
        let store = self.store.clone();
        std::thread::Builder::new()
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(500));
                    let Some(registry) = registry.upgrade() else {
                        return;
                    };
                    let mut tasks = registry.lock().unwrap();
                    let accepted = store.get(&id).is_ok_and(|task| {
                        task.epoch == epoch
                            && task.assistant == assistant
                            && task.state == TaskState::Accepted
                    });
                    let processes = if accepted {
                        tasks[&key].handles()
                    } else {
                        tasks.remove(&key).unwrap().handles()
                    };
                    drop(tasks);
                    if !accepted {
                        for (process, _) in &processes {
                            let _ = process.lock().unwrap().terminate();
                        }
                        // Wait out the 2 s SIGTERM grace, but stop as soon as
                        // every process has exited; the loop below still
                        // SIGKILLs any group left once the grace has passed.
                        let grace_end = Instant::now() + Duration::from_secs(2);
                        while Instant::now() < grace_end
                            && processes.iter().any(|(process, _)| {
                                process.lock().unwrap().running().unwrap_or(false)
                            })
                        {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }
                    for (process, recorded) in processes {
                        let running = process.lock().unwrap().running();
                        if accepted && track_generation && matches!(running, Ok(false)) {
                            let _ = record_process_exit(&store, &id, epoch, &recorded);
                        }
                    }
                    if !accepted {
                        return;
                    }
                }
            })
            .map_err(anyhow::Error::from)?;
        Ok(())
    }

    fn process(
        &self,
        assistant: &str,
        task_id: &str,
        process_id: &str,
    ) -> Result<ProcessHandle, AppError> {
        let task = self.claimed_task(assistant, task_id)?;
        let registry = self.processes.lock().unwrap();
        registry
            .get(&attempt_key(task_id, task.epoch))
            .and_then(|processes| {
                processes
                    .entries
                    .iter()
                    .find(|entry| entry.id == process_id)
            })
            .map(|entry| entry.handle.clone())
            .ok_or_else(|| WorkspaceError::Invalid("unknown process_id".into()).into())
    }

    /// Every process of the claimed task still held: background starts,
    /// yielded and foreground `run_command` runs (registered at spawn), and
    /// finished ones up to `MAX_FINISHED_PROCESSES` (oldest finished dropped
    /// first), in registration order.
    pub fn process_list(
        &self,
        assistant: &str,
        task_id: &str,
    ) -> Result<Vec<ProcessSummary>, AppError> {
        let task = self.claimed_task(assistant, task_id)?;
        let entries = {
            let mut registry = self.processes.lock().unwrap();
            match registry.get_mut(&attempt_key(task_id, task.epoch)) {
                Some(processes) => {
                    processes.prune();
                    processes.entries.clone()
                }
                None => Vec::new(),
            }
        };
        let mut list = Vec::with_capacity(entries.len());
        for entry in entries {
            let info = entry.handle.lock().unwrap().info()?;
            list.push(ProcessSummary {
                process_id: entry.id,
                pid: info.pid,
                command: entry.command,
                origin: entry.origin,
                running: info.running,
                exit_code: info.exit_code,
                signal: info.signal,
                timed_out: info.timed_out,
                started_at: rfc3339_at(entry.started_at),
                duration_ms: info.duration_ms,
                output_bytes: info.output_bytes,
            });
        }
        Ok(list)
    }

    pub fn process_read(
        &self,
        assistant: &str,
        task_id: &str,
        process_id: &str,
        since: u64,
        wait: Duration,
    ) -> Result<scv_call_workspace::ProcessRead, AppError> {
        let process = self.process(assistant, task_id, process_id)?;
        let deadline = Instant::now() + wait;
        loop {
            // Only the process lock is taken, and only for the read itself;
            // the wait below holds no lock, so other tools for the task (and
            // the reaper) keep working. The ring end is taken before the read
            // so output arriving in between ends the wait at once.
            let (read, watch, seen) = {
                let mut guard = process.lock().unwrap();
                let watch = guard.output_watch();
                let seen = watch.end();
                (guard.read(since)?, watch, seen)
            };
            // Re-check the claim on every wake, so a wait that outlives a
            // claim loss (submit, cancel) answers not_claimed promptly instead
            // of handing output to an assistant that no longer holds the task.
            self.claimed_task(assistant, task_id)?;
            let now = Instant::now();
            if !read.output.is_empty() || !read.running || now >= deadline {
                return Ok(read);
            }
            // New output wakes the wait immediately; the 50 ms cap only
            // bounds how late an exit without new output is noticed.
            watch.wait_past(seen, (deadline - now).min(Duration::from_millis(50)));
        }
    }

    pub fn process_kill(
        &self,
        assistant: &str,
        task_id: &str,
        process_id: &str,
    ) -> Result<(bool, scv_call_workspace::ProcessRead), AppError> {
        let process = self.process(assistant, task_id, process_id)?;
        let killed = process.lock().unwrap().terminate()?;
        while process.lock().unwrap().running()? {
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok((killed, process.lock().unwrap().read(u64::MAX)?))
    }

    /// Run a shell command in a claimed task's workspace. Review tasks are
    /// allowed too; their workspace snapshot records any resulting change.
    /// Edit tasks bump write generation immediately before spawn and again
    /// after every exit path, without holding the task lock while the
    /// command runs. Review tasks skip the bump because their freshness is
    /// tracked by the claim-time snapshot, not registered checks.
    ///
    /// Every run is registered in the task's process table at spawn with
    /// origin foreground (not counting toward the four-process limit), so
    /// `process_list`, `process_read` and `process_kill` reach it even when
    /// the waiting call is dropped; a run that ends while waited on replies
    /// exactly as before and stays listed as a finished entry. A command
    /// still running after `yield_after` becomes a yielded background
    /// process (counting toward the four-process limit, ending with the
    /// task, and still killed when `timeout` expires) and is returned with
    /// `yielded: true`; if the limit is already full at that moment, waiting
    /// simply continues in the foreground.
    pub fn run_command(
        &self,
        assistant: &str,
        task_id: &str,
        command: &str,
        cwd: Option<&str>,
        timeout: Duration,
        yield_after: Duration,
    ) -> Result<CommandOutput, AppError> {
        let task = self.claimed_task(assistant, task_id)?;
        let workspace = self.open_task_workspace(&task, access_mode(task.kind))?;
        let env_pass: Vec<String> = scv_call_core::BASE_ENV_PASS
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        let store = Arc::clone(&self.store);
        let id = task.id.clone();
        let key = attempt_key(&id, task.epoch);
        let track_generation = task.kind == TaskKind::Edit;
        let mut next_poll = Instant::now();
        let cancelled = || {
            if Instant::now() < next_poll {
                return false;
            }
            next_poll = Instant::now() + Duration::from_millis(200);
            match store.get(&id) {
                Ok(current) => {
                    current.epoch != task.epoch
                        || current.assistant != assistant
                        || current.state != TaskState::Accepted
                }
                Err(_) => true,
            }
        };
        let mut registered_exit = None;
        let (result, bump_error, bumped_before_spawn, bumped_at_yield) = {
            let mut bumped_before_spawn = false;
            let mut bumped_at_yield = false;
            let mut bump_error = None;
            let spec = scv_call_workspace::CommandSpec {
                command,
                cwd,
                env_pass: &env_pass,
                timeout,
                yield_after: Some(yield_after),
            };
            let spawned = std::cell::OnceCell::new();
            let result = workspace.run_command_tracked(
                spec,
                cancelled,
                || match self.admit_spawn(&id, track_generation) {
                    Ok(()) => {
                        bumped_before_spawn = track_generation;
                        Ok(())
                    }
                    Err(err) => {
                        bump_error = Some(err);
                        Err(scv_call_workspace::WorkspaceError::Invalid(
                            "command admission failed".into(),
                        ))
                    }
                },
                |process| {
                    // Register the run at spawn with origin foreground, so a
                    // call that is dropped while waiting leaves a process the
                    // assistant can still list, read and kill. It does not
                    // count toward the live limit until it yields. Without a
                    // reaper for the task the run stays unregistered (and
                    // never yields); it still ends with this call.
                    let pid = process.lock().unwrap().pid();
                    let mut registry = self.processes.lock().unwrap();
                    if !registry.contains_key(&key) && self.watch_processes(&task).is_err() {
                        return;
                    }
                    let (process_id, recorded) = registry.entry(key.clone()).or_default().register(
                        Arc::clone(process),
                        ProcessOrigin::Foreground,
                        command,
                    );
                    registered_exit = Some(recorded);
                    let _ = spawned.set((process_id, pid));
                },
                || {
                    // Switching the entry to yielded under the registry lock
                    // makes the limit check atomic against background starts
                    // and other yields; refusing keeps the foreground wait.
                    let (process_id, pid) = spawned.get()?.clone();
                    let mut registry = self.processes.lock().unwrap();
                    if self.claimed_task(assistant, &id).ok()?.epoch != task.epoch {
                        return None;
                    }
                    let processes = registry.get_mut(&key)?;
                    if processes.live().ok()? >= MAX_LIVE_PROCESSES {
                        return None;
                    }
                    let entry = processes
                        .entries
                        .iter_mut()
                        .find(|entry| entry.id == process_id)?;
                    // Hold the checks lock from the submitting check through
                    // the switch, the same lock `begin_submit` takes to set
                    // the marker: yielding is then either refused because
                    // submit already began, or visible to submit together
                    // with the write-generation bump below. Without this a
                    // command could become a background process (and keep
                    // changing the workspace) after submit had judged check
                    // freshness, unlike a spawn, which `admit_spawn` refuses
                    // while submitting.
                    let state = self.checks.lock();
                    if state.submitting.contains(id.as_str()) {
                        return None;
                    }
                    if track_generation && self.bump_write_generation(&id, "run_command").is_err() {
                        return None;
                    }
                    entry.origin = ProcessOrigin::Yielded;
                    bumped_at_yield = track_generation;
                    drop(state);
                    Some((process_id, pid))
                },
            );
            (result, bump_error, bumped_before_spawn, bumped_at_yield)
        };
        if let Some(err) = bump_error {
            return Err(err);
        }
        // A yielded command already bumped at registration, under the checks
        // lock; bumping again here would race a submit that began right
        // after registration and read the generation in between.
        let bumped_after = if track_generation && bumped_before_spawn && !bumped_at_yield {
            Some(match registered_exit {
                Some(recorded) => record_process_exit(&self.store, &id, task.epoch, &recorded)
                    .map_err(|detail| AppError::Other(anyhow::anyhow!("{detail}"))),
                None => self.bump_write_generation(&id, "run_command"),
            })
        } else {
            None
        };
        match result {
            Ok(scv_call_workspace::CommandRun::Finished(out)) => {
                if let Some(bumped) = bumped_after {
                    bumped?;
                }
                record_boundary_denials(
                    &self.store,
                    &id,
                    &format!("{}\n{}", out.stdout, out.stderr),
                );
                Ok(CommandOutput {
                    exit_code: out.exit_code,
                    timed_out: out.timed_out,
                    duration_ms: out.duration_ms,
                    stdout: out.stdout,
                    stderr: out.stderr,
                    stdout_truncated: out.stdout_truncated,
                    stderr_truncated: out.stderr_truncated,
                    yielded: false,
                    process_id: None,
                    pid: None,
                })
            }
            Ok(scv_call_workspace::CommandRun::Yielded(yielded)) => {
                if let Some(bumped) = bumped_after {
                    bumped?;
                }
                let (process_id, pid) = yielded.value;
                Ok(CommandOutput {
                    exit_code: None,
                    timed_out: false,
                    duration_ms: yielded.duration_ms,
                    stdout: String::new(),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    yielded: true,
                    process_id: Some(process_id),
                    pid: Some(pid),
                })
            }
            Err(scv_call_workspace::WorkspaceError::Io(err))
                if err.kind() == ErrorKind::Interrupted =>
            {
                Err(AppError::NotClaimed(task.id))
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Admit a command spawn: refuse while the task is submitting and, for
    /// edit tasks, bump the write generation under the same registry lock
    /// that `begin_submit` takes. A spawn is then either visible to submit's
    /// later generation read, or refused because submit already started.
    fn admit_spawn(&self, task_id: &str, bump: bool) -> Result<(), AppError> {
        let state = self.checks.lock();
        if state.submitting.contains(task_id) {
            return Err(AppError::NotClaimed(task_id.to_string()));
        }
        if bump {
            self.bump_write_generation(task_id, "run_command")?;
        }
        drop(state);
        Ok(())
    }

    fn begin_submit<'a>(&'a self, task_id: &'a str) -> Result<SubmitGuard<'a>, AppError> {
        // Open outside the registry lock: `open` does file IO and marks
        // orphaned turns Lost.
        let delegations = self.delegate_state.get(self.store.state_dir())?;
        let mut state = self.checks.lock();
        let mut running: Vec<String> = state
            .entries
            .iter()
            .filter_map(|((entry_task, name), entry)| {
                if entry_task.as_str() == task_id && matches!(entry, CheckEntry::Running { .. }) {
                    Some(name.clone())
                } else {
                    None
                }
            })
            .collect();
        running.sort();
        if let Some(name) = running.into_iter().next() {
            return Err(AppError::CheckRunning(name));
        }
        if delegations.any_running(task_id) {
            return Err(AppError::DelegationRunning);
        }
        if !state.submitting.insert(task_id.to_string()) {
            return Err(AppError::NotClaimed(task_id.to_string()));
        }
        Ok(SubmitGuard {
            registry: self.checks.as_ref(),
            task_id,
            armed: true,
        })
    }

    fn enabled_agent_names(&self, task: &Task) -> Vec<String> {
        if task.kind != TaskKind::Edit {
            return Vec::new();
        }
        self.store
            .list_agents(&task.workspace)
            .map(|definitions| {
                definitions
                    .into_iter()
                    .map(|definition| definition.agent)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn registered_check_commands(&self, task: &Task) -> Vec<CheckCommand> {
        if task.kind != TaskKind::Edit {
            return Vec::new();
        }
        self.store
            .list_checks(&task.workspace)
            .map(|definitions| {
                definitions
                    .into_iter()
                    .map(|definition| CheckCommand {
                        name: definition.name,
                        argv: definition.argv,
                        timeout_secs: definition.timeout_secs,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn clear_task_entries(&self, task_id: &str) {
        let removed = {
            let mut state = self.checks.lock();
            clear_entries_locked(&mut state, task_id)
        };
        if removed {
            self.checks.ready.notify_all();
        }
    }

    fn claimed_task(&self, assistant: &str, task_id: &str) -> Result<Task, AppError> {
        let task = match self.store.get(task_id) {
            Ok(task) => task,
            Err(StoreError::NotFound(_)) => {
                return Err(AppError::NotClaimed(task_id.to_string()));
            }
            Err(err) => return Err(err.into()),
        };
        if task.assistant != assistant || task.state != TaskState::Accepted {
            return Err(AppError::NotClaimed(task_id.to_string()));
        }
        Ok(task)
    }

    async fn wake_and_record(
        &self,
        task: Task,
        mode: WakeMode,
    ) -> Result<(Task, WakeOutcome), AppError> {
        let attempt = self.begin_task_wake(&task);
        self.run_wake(task, mode, Some(attempt)).await
    }

    #[cfg(test)]
    fn begin_wake(&self, id: &str) -> WakeAttempt {
        self.begin_task_wake(&self.store.get(id).unwrap())
    }

    fn begin_task_wake(&self, task: &Task) -> WakeAttempt {
        let lock = self.task_lock(&task.id);
        let number = {
            let mut state = lock.lock();
            state.latest += 1;
            state.latest
        };
        WakeAttempt {
            lock,
            number,
            epoch: task.epoch,
        }
    }

    async fn run_wake(
        &self,
        task: Task,
        mode: WakeMode,
        attempt: Option<WakeAttempt>,
    ) -> Result<(Task, WakeOutcome), AppError> {
        let (outcome, report) = scv_call_wake::wake_reported(&self.store, mode, &task).await?;
        let task = match attempt {
            Some(attempt) => self.record_outcome_reported(attempt, &outcome, report.as_ref())?,
            None => self.store.get(&task.id)?,
        };
        Ok((task, outcome))
    }

    #[cfg(test)]
    fn record_outcome(
        &self,
        attempt: WakeAttempt,
        outcome: &WakeOutcome,
    ) -> Result<Task, AppError> {
        self.record_outcome_reported(attempt, outcome, None)
    }

    fn record_outcome_reported(
        &self,
        attempt: WakeAttempt,
        outcome: &WakeOutcome,
        report: Option<&WakeReport>,
    ) -> Result<Task, AppError> {
        let id = &attempt.lock.task_id;
        let state = attempt.lock.lock();
        let mut task = self.store.get(id)?;
        if task.epoch != attempt.epoch
            || (task.state != TaskState::WakeRequested && task.state != TaskState::WakeFailed)
        {
            return Ok(task);
        }
        // An older attempt's result is ignored unless it is a delivery: a delivered
        // wake reached the assistant, so it is recorded at once and any later
        // failure of a newer attempt then finds the task past WakeRequested.
        if attempt.number != state.latest && !matches!(outcome, WakeOutcome::Delivered { .. }) {
            return Ok(task);
        }
        if task.state == TaskState::WakeFailed {
            if !matches!(outcome, WakeOutcome::Delivered { .. }) {
                return Ok(task);
            }
            task = match self.store.transition(id, TaskState::WakeRequested, None) {
                Ok(task) => task,
                Err(StoreError::InvalidTransition { .. }) => return Ok(self.store.get(id)?),
                Err(err) => return Err(err.into()),
            };
            self.record_activity_warning(
                id,
                &task.assistant,
                ActivityKind::State,
                "wake_requested",
            );
        }
        match self.record_outcome_inner_reported(task, outcome, report) {
            // The assistant can claim the task as soon as the webhook lands, before the
            // wake result is recorded. The claim wins; keep the task as it now is.
            Err(AppError::Store(StoreError::InvalidTransition { from, .. }))
                if matches!(
                    from,
                    TaskState::Accepted | TaskState::WakeDelivered | TaskState::WakeFailed
                ) || from.is_terminal() =>
            {
                Ok(self.store.get(id)?)
            }
            other => other,
        }
    }

    #[cfg(test)]
    fn record_outcome_inner(&self, task: Task, outcome: &WakeOutcome) -> Result<Task, AppError> {
        self.record_outcome_inner_reported(task, outcome, None)
    }

    fn record_outcome_inner_reported(
        &self,
        task: Task,
        outcome: &WakeOutcome,
        report: Option<&WakeReport>,
    ) -> Result<Task, AppError> {
        match outcome {
            WakeOutcome::Delivered { .. } => {
                let task = self.store.transition(
                    &task.id,
                    TaskState::WakeDelivered,
                    report.map(WakeReport::summary),
                )?;
                self.record_activity_warning(
                    &task.id,
                    &task.assistant,
                    ActivityKind::State,
                    &scv_call_wake::mcp_events::delivered_activity_text(report),
                );
                Ok(task)
            }
            WakeOutcome::NoSubscription => {
                let task = self.store.transition(
                    &task.id,
                    TaskState::WakeFailed,
                    Some("no subscription".to_string()),
                )?;
                self.record_activity_warning(
                    &task.id,
                    &task.assistant,
                    ActivityKind::State,
                    "wake_failed: no subscription",
                );
                Ok(task)
            }
            WakeOutcome::Failed { reason } => {
                let note = match report {
                    Some(report) => format!("{reason} ({})", report.summary()),
                    None => reason.clone(),
                };
                let task = self
                    .store
                    .transition(&task.id, TaskState::WakeFailed, Some(note))?;
                self.record_activity_warning(
                    &task.id,
                    &task.assistant,
                    ActivityKind::State,
                    &scv_call_wake::mcp_events::failed_activity_text(reason, report),
                );
                Ok(task)
            }
            WakeOutcome::Pending { .. } => Ok(task),
        }
    }

    fn claim_snapshot_ready(&self, task: &Task) -> bool {
        let id = attempt_key(&task.id, task.epoch);
        let dir = self.store.state_dir();
        snapshots_dir(dir).join(format!("{id}.json")).is_file()
            || snapshots_dir(dir).join(format!("{id}.error")).is_file()
            || snapshot_errors_dir(dir)
                .join(format!("{id}.error"))
                .is_file()
    }

    fn clear_claim_snapshot(&self, task_id: &str) -> Result<(), String> {
        let dir = self.store.state_dir();
        for path in [
            snapshots_dir(dir).join(format!("{task_id}.json")),
            snapshots_dir(dir).join(format!("{task_id}.error")),
            snapshot_errors_dir(dir).join(format!("{task_id}.error")),
        ] {
            match fs::remove_file(&path) {
                Ok(()) => {}
                // A parent that is not a directory cannot hold the file either.
                Err(err)
                    if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
                Err(err) => {
                    return Err(format!(
                        "claim-time snapshot failed: cannot remove stale {}: {err}",
                        path.display()
                    ));
                }
            }
        }
        Ok(())
    }

    fn capture_claim_snapshot(&self, task: &Task, key: &str) -> Result<(), String> {
        let workspace = self
            .open_workspace(&task.workspace, AccessMode::ReadOnly)
            .map_err(|err| format!("claim-time snapshot failed: {err}"))?;
        let snapshot = workspace
            .snapshot()
            .map_err(|err| format!("claim-time snapshot failed: {err}"))?;
        self.write_claim_snapshot(key, &snapshot)
    }

    fn write_claim_snapshot(&self, task_id: &str, snapshot: &TreeSnapshot) -> Result<(), String> {
        let stored = StoredSnapshot::from(snapshot.clone());
        let bytes = serde_json::to_vec_pretty(&stored)
            .map_err(|err| format!("cannot serialize snapshot for {task_id}: {err}"))?;
        write_snapshot_file(
            &snapshots_dir(self.store.state_dir()),
            &format!("{task_id}.json"),
            &bytes,
        )
    }

    fn write_claim_snapshot_error(&self, task_id: &str, detail: &str) -> Result<(), String> {
        let name = format!("{task_id}.error");
        match write_snapshot_file(
            &snapshots_dir(self.store.state_dir()),
            &name,
            detail.as_bytes(),
        ) {
            Ok(()) => Ok(()),
            Err(primary) => write_snapshot_file(
                &snapshot_errors_dir(self.store.state_dir()),
                &name,
                detail.as_bytes(),
            )
            .map_err(|fallback| format!("{primary}; fallback failed: {fallback}")),
        }
    }

    fn read_claim_snapshot(&self, task_id: &str) -> Result<TreeSnapshot, String> {
        let path = snapshots_dir(self.store.state_dir()).join(format!("{task_id}.json"));
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) => {
                for error_path in [
                    snapshots_dir(self.store.state_dir()).join(format!("{task_id}.error")),
                    snapshot_errors_dir(self.store.state_dir()).join(format!("{task_id}.error")),
                ] {
                    if let Ok(detail) = fs::read_to_string(error_path) {
                        return Err(detail);
                    }
                }
                if err.kind() == ErrorKind::NotFound {
                    return Err(format!("claim-time snapshot missing: {}", path.display()));
                }
                return Err(format!(
                    "cannot read claim-time snapshot {}: {err}",
                    path.display()
                ));
            }
        };
        let stored: StoredSnapshot = serde_json::from_slice(&bytes)
            .map_err(|err| format!("invalid claim-time snapshot {}: {err}", path.display()))?;
        Ok(stored.into())
    }

    fn workspace_check(&self, task: &Task) -> CheckReport {
        let name = WORKSPACE_CHECK.to_string();
        match self.compare_workspace(task) {
            Ok(None) => CheckReport {
                name,
                outcome: CheckOutcome::Passed,
                detail: None,
            },
            Ok(Some(detail)) => CheckReport {
                name,
                outcome: CheckOutcome::Failed,
                detail: Some(detail),
            },
            Err(detail) => CheckReport {
                name,
                outcome: CheckOutcome::NotRun,
                detail: Some(detail),
            },
        }
    }

    fn compare_workspace(&self, task: &Task) -> Result<Option<String>, String> {
        let claimed = self.read_claim_snapshot(&attempt_key(&task.id, task.epoch))?;
        let workspace = self
            .open_workspace(&task.workspace, AccessMode::ReadOnly)
            .map_err(|err| format!("workspace snapshot failed: {err}"))?;
        let current = workspace
            .snapshot()
            .map_err(|err| format!("workspace snapshot failed: {err}"))?;
        if claimed.differs(&current) {
            Ok(Some(describe_difference(&claimed, &current)))
        } else {
            Ok(None)
        }
    }
}

fn execute_check(
    app: App,
    key: CheckKey,
    workspace_root: PathBuf,
    definition: CheckDef,
    def_sha256: String,
    sandbox: Option<SandboxPolicy>,
    live: LiveCheck,
) {
    let store = &app.store;
    let registry = &app.checks;
    let LiveCheck {
        epoch,
        cancel,
        output,
        started,
    } = live;
    let check_name = key.1.clone();
    let task_id = key.0.clone();
    let started_generation = app.check_generation(&task_id, epoch);
    let started_snapshot = workspace_snapshot(&app, &workspace_root);
    let started_fingerprint = started_snapshot
        .as_ref()
        .map_err(Clone::clone)
        .and_then(snapshot_fingerprint);
    let started_error = match (&started_generation, &started_fingerprint) {
        (Ok(_), Ok(_)) => None,
        (Err(gen_err), Err(fp_err)) => Some(format!(
            "could not start check: write generation unavailable: {gen_err}; workspace snapshot unavailable: {fp_err}"
        )),
        (Err(err), Ok(_)) => Some(format!(
            "could not start check: write generation unavailable: {err}"
        )),
        (Ok(_), Err(err)) => Some(format!(
            "could not start check: workspace snapshot unavailable: {err}"
        )),
    };
    let terminal = || {
        store
            .get(&task_id)
            .is_ok_and(|task| task.epoch != epoch || task.state.is_terminal())
    };
    let mut next_poll = Instant::now();
    let cancelled = || {
        if cancel.load(Ordering::Acquire) {
            return true;
        }
        if Instant::now() >= next_poll {
            next_poll = Instant::now() + Duration::from_millis(200);
            if terminal() {
                cancel.store(true, Ordering::Release);
                return true;
            }
        }
        false
    };
    let command_ran = started_error.is_none();
    let live_output = output.clone();
    let (mut report, output, rendered_end) = match started_error {
        Some(detail) => (not_run_report(&check_name, &detail), String::new(), None),
        None => run_check_command(
            &check_name,
            &workspace_root,
            &definition,
            cancelled,
            output,
            sandbox,
        ),
    };
    record_boundary_denials(store, &task_id, &output);
    // A finished run's `next` is the end of the same Tail state that
    // rendered its output, so late writes by an escaped child after the
    // drain cannot make it point past the returned bytes. Runs that
    // rendered nothing fall back to the live end.
    let output_end = rendered_end.unwrap_or_else(|| live_output.end());
    // End evidence, taken only for a run that executed and was not
    // cancelled: the snapshot first, then the generation, as before.
    let (ended_snapshot, ended_generation) = if command_ran && !cancel.load(Ordering::Acquire) {
        let snapshot = workspace_snapshot(&app, &workspace_root);
        let generation = read_write_generation(store.state_dir(), &task_id);
        (Some(snapshot), Some(generation))
    } else {
        (None, None)
    };
    let ended_fingerprint = ended_snapshot.as_ref().map(|snapshot| {
        snapshot
            .as_ref()
            .map_err(Clone::clone)
            .and_then(snapshot_fingerprint)
    });
    let unchanged = matches!(
        (
            &started_generation,
            &started_fingerprint,
            &ended_fingerprint,
            &ended_generation,
        ),
        (Ok(before_gen), Ok(before_fp), Some(Ok(after_fp)), Some(Ok(after_gen)))
            if before_gen == after_gen && before_fp == after_fp
    );
    let current = store.get(&task_id);
    if current.as_ref().is_ok_and(|task| task.epoch != epoch) {
        let mut state = registry.lock();
        if state
            .entries
            .get(&key)
            .is_some_and(|entry| entry.epoch() == epoch)
        {
            state.entries.remove(&key);
            registry.ready.notify_all();
        }
        return;
    }
    let stopped =
        cancel.load(Ordering::Acquire) || current.is_ok_and(|task| task.state.is_terminal());
    if stopped {
        remove_check_fingerprint(store.state_dir(), &task_id, &check_name);
        report = not_run_report(&check_name, "task cancelled");
    } else if command_ran && !unchanged {
        remove_check_fingerprint(store.state_dir(), &task_id, &check_name);
        let digest = match (
            &started_snapshot,
            &started_fingerprint,
            &ended_snapshot,
            &ended_fingerprint,
        ) {
            (Ok(_), Ok(before), Some(Ok(_)), Some(Ok(after))) if before == after => {
                DigestChange::Same
            }
            (Ok(before), Ok(_), Some(Ok(after)), Some(Ok(_))) => {
                DigestChange::Changed(Some((before, after)))
            }
            _ => DigestChange::Unavailable,
        };
        let generation = (
            started_generation.as_ref().ok().copied(),
            ended_generation
                .as_ref()
                .and_then(|generation| generation.as_ref().ok())
                .copied(),
        );
        let last_bump = read_write_generation_note(store.state_dir(), &task_id);
        report = not_run_report(
            &check_name,
            &workspace_change_detail(
                WORKSPACE_CHANGED_DURING,
                generation,
                last_bump.as_deref(),
                digest,
            ),
        );
    } else if !command_ran {
        remove_check_fingerprint(store.state_dir(), &task_id, &check_name);
    }
    let recorded = match store.record_check_run(&task_id, report.clone()) {
        Ok(()) => true,
        Err(err) => {
            eprintln!(
                "{}",
                activity::format_warning(
                    "cannot record check run",
                    &format!("task {task_id} check {check_name}: {err}"),
                )
            );
            remove_check_fingerprint(store.state_dir(), &task_id, &check_name);
            report = not_run_report(&check_name, &format!("could not record check run: {err}"));
            false
        }
    };
    if recorded
        && !stopped
        && command_ran
        && unchanged
        && let (Ok(generation), Ok(fingerprint)) = (&started_generation, &started_fingerprint)
        && let Err(err) = store_check_fingerprint(
            store.state_dir(),
            &task_id,
            &check_name,
            fingerprint,
            *generation,
            &def_sha256,
            started_snapshot
                .as_ref()
                .ok()
                .and_then(fingerprint_snapshot),
        )
    {
        remove_check_fingerprint(store.state_dir(), &task_id, &check_name);
        eprintln!(
            "{}",
            activity::format_warning(
                "cannot save check fingerprint",
                &format!("task {task_id} check {check_name}: {err}"),
            )
        );
        report = not_run_report(
            &check_name,
            &format!("could not save check fingerprint: {err}"),
        );
        if let Err(record_err) = store.record_check_run(&task_id, report.clone()) {
            eprintln!(
                "{}",
                activity::format_warning(
                    "cannot record check run",
                    &format!("task {task_id} check {check_name}: {record_err}"),
                )
            );
        }
    }
    let task_terminal = match store.get(&task_id) {
        Ok(task) => task.state.is_terminal(),
        Err(_) => true,
    };
    let mut state = registry.lock();
    let waiters = match state.entries.get(&key) {
        Some(CheckEntry::Running { live, waiters, .. }) if live.epoch == epoch => Some(*waiters),
        _ => None,
    };
    if let Some(waiters) = waiters {
        if task_terminal && waiters == 0 {
            state.entries.remove(&key);
        } else {
            state.entries.insert(
                key,
                CheckEntry::Finished {
                    epoch,
                    def_sha256,
                    report,
                    output,
                    elapsed_secs: started.elapsed().as_secs(),
                    output_end,
                    waiters,
                },
            );
        }
    }
    drop(state);
    registry.ready.notify_all();
}

fn run_check_command(
    check_name: &str,
    workspace_root: &Path,
    definition: &CheckDef,
    cancelled: impl FnMut() -> bool,
    output: CheckOutput,
    sandbox: Option<SandboxPolicy>,
) -> (CheckReport, String, Option<u64>) {
    let computed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let mut workspace = match Workspace::open(workspace_root, AccessMode::ReadWrite) {
            Ok(workspace) => workspace,
            Err(err) => {
                return (
                    not_run_report(check_name, &format!("could not open workspace: {err}")),
                    String::new(),
                    None,
                );
            }
        };
        workspace.set_sandbox(sandbox);
        let timeout = Duration::from_secs(definition.timeout_secs);
        let env_pass: Vec<String> = scv_call_core::BASE_ENV_PASS
            .iter()
            .map(|name| (*name).to_string())
            .chain(definition.env_pass.iter().cloned())
            .collect();
        match workspace.run_with_check_output(
            &definition.argv,
            &env_pass,
            timeout,
            cancelled,
            output,
        ) {
            Ok(run) => {
                let rendered_end = run.output_end;
                let (report, output) = map_run_output(check_name, definition.timeout_secs, run);
                (report, output, Some(rendered_end))
            }
            Err(err) => (
                not_run_report(check_name, &format!("could not start check: {err}")),
                String::new(),
                None,
            ),
        }
    }));
    match computed {
        Ok(result) => result,
        Err(payload) => {
            let detail = if let Some(text) = payload.downcast_ref::<&str>() {
                (*text).to_string()
            } else if let Some(text) = payload.downcast_ref::<String>() {
                text.clone()
            } else {
                "unknown panic".to_string()
            };
            (
                not_run_report(check_name, &format!("check panicked: {detail}")),
                String::new(),
                None,
            )
        }
    }
}

fn workspace_snapshot(app: &App, workspace_root: &Path) -> Result<TreeSnapshot, String> {
    let workspace = app
        .open_workspace(workspace_root, AccessMode::ReadOnly)
        .map_err(|err| format!("workspace snapshot failed: {err}"))?;
    workspace
        .snapshot()
        .map_err(|err| format!("workspace snapshot failed: {err}"))
}

/// How the tree digest compared for a freshness verdict.
enum DigestChange<'a> {
    Same,
    /// Changed; the two snapshots when they are at hand to name paths.
    Changed(Option<(&'a TreeSnapshot, &'a TreeSnapshot)>),
    Unavailable,
}

/// Freshness `not_run` detail: `prefix`, then which input differed. A
/// write-generation change names the last bump (tool, path, time); a tree
/// digest change lists up to [`MAX_CHANGED_PATHS`] changed paths when the
/// snapshots tell them. Bounded by [`MAX_CHANGE_DETAIL_CHARS`].
fn workspace_change_detail(
    prefix: &str,
    generation: (Option<u64>, Option<u64>),
    last_bump: Option<&str>,
    digest: DigestChange<'_>,
) -> String {
    let mut reasons = Vec::new();
    match generation {
        (Some(before), Some(after)) if before != after => {
            let mut reason = format!("write generation {before} -> {after}");
            if let Some(bump) = last_bump {
                reason.push_str(", last by ");
                reason.push_str(&truncate_chars(bump, MAX_BUMP_NOTE_CHARS));
            }
            reasons.push(reason);
        }
        (Some(_), Some(_)) => {}
        _ => reasons.push("write generation unavailable".to_string()),
    }
    match digest {
        DigestChange::Same => {}
        DigestChange::Unavailable => reasons.push("workspace snapshot unavailable".to_string()),
        DigestChange::Changed(snapshots) => {
            let mut reason = "tree digest changed".to_string();
            if let Some((before, after)) = snapshots {
                if before.head != after.head {
                    reason.push_str(" (HEAD moved)");
                }
                let paths = changed_snapshot_paths(before, after);
                if !paths.is_empty() {
                    let listed: Vec<String> = paths
                        .iter()
                        .take(MAX_CHANGED_PATHS)
                        .map(|path| truncate_chars(path, MAX_CHANGED_PATH_CHARS))
                        .collect();
                    reason.push_str(": ");
                    reason.push_str(&listed.join(", "));
                    if paths.len() > MAX_CHANGED_PATHS {
                        reason.push_str(&format!(" (+{} more)", paths.len() - MAX_CHANGED_PATHS));
                    }
                }
            }
            reasons.push(reason);
        }
    }
    let detail = if reasons.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}: {}", reasons.join("; "))
    };
    truncate_chars(&detail, MAX_CHANGE_DETAIL_CHARS)
}

/// Workspace-relative paths that differ between two snapshots, sorted,
/// from data the snapshots already hold (no extra walk): tree entries for
/// non-git workspaces, otherwise changed status lines and dirty hashes.
fn changed_snapshot_paths(before: &TreeSnapshot, after: &TreeSnapshot) -> Vec<String> {
    let mut paths = BTreeSet::new();
    if before.tree.is_some() || after.tree.is_some() {
        let before: BTreeMap<&str, &TreeEntry> = before
            .tree
            .iter()
            .flatten()
            .map(|entry| (entry.path(), entry))
            .collect();
        let after: BTreeMap<&str, &TreeEntry> = after
            .tree
            .iter()
            .flatten()
            .map(|entry| (entry.path(), entry))
            .collect();
        for path in before.keys().chain(after.keys()) {
            if before.get(path) != after.get(path) {
                paths.insert((*path).to_string());
            }
        }
    } else {
        let before_lines: BTreeSet<&str> = status_records(&before.status).collect();
        let after_lines: BTreeSet<&str> = status_records(&after.status).collect();
        for line in before_lines.symmetric_difference(&after_lines) {
            paths.extend(line.get(3..).unwrap_or(line).split('\0').map(str::to_owned));
        }
        let before_hashes: BTreeMap<&str, &str> = before
            .dirty_hashes
            .iter()
            .map(|(path, hash)| (path.as_str(), hash.as_str()))
            .collect();
        let after_hashes: BTreeMap<&str, &str> = after
            .dirty_hashes
            .iter()
            .map(|(path, hash)| (path.as_str(), hash.as_str()))
            .collect();
        for path in before_hashes.keys().chain(after_hashes.keys()) {
            if before_hashes.get(path) != after_hashes.get(path) {
                paths.insert((*path).to_string());
            }
        }
    }
    paths.retain(|path| !path.is_empty());
    paths.into_iter().collect()
}

/// Detail for a recorded check that no longer matches at submit.
fn stale_check_detail(
    stored: Option<&StoredFingerprint>,
    current_snapshot: Option<&TreeSnapshot>,
    current_fingerprint: Option<&str>,
    current_generation: Option<u64>,
    last_bump: Option<&str>,
) -> String {
    let Some(stored) = stored else {
        return format!("{WORKSPACE_CHANGED_AFTER}: no fingerprint saved for the run");
    };
    let stored_snapshot = stored.snapshot.as_ref().map(|snapshot| TreeSnapshot {
        head: snapshot.head.clone(),
        status: snapshot.status.clone(),
        dirty_hashes: snapshot.dirty_hashes.clone(),
        tree: snapshot.tree.clone(),
    });
    let digest = match current_fingerprint {
        Some(current) if current == stored.sha256 => DigestChange::Same,
        Some(_) => DigestChange::Changed(stored_snapshot.as_ref().zip(current_snapshot)),
        None => DigestChange::Unavailable,
    };
    workspace_change_detail(
        WORKSPACE_CHANGED_AFTER,
        (Some(stored.generation), current_generation),
        last_bump,
        digest,
    )
}

/// The snapshot to keep with a check fingerprint, if it is small and git-based.
fn fingerprint_snapshot(snapshot: &TreeSnapshot) -> Option<StoredSnapshot> {
    let entries = status_records(&snapshot.status).count() + snapshot.dirty_hashes.len();
    (snapshot.tree.is_none() && entries <= MAX_FINGERPRINT_SNAPSHOT_ENTRIES)
        .then(|| StoredSnapshot::from(snapshot.clone()))
}

fn snapshot_fingerprint(snapshot: &TreeSnapshot) -> Result<String, String> {
    let mut status_lines: Vec<&str> = status_records(&snapshot.status).collect();
    status_lines.sort_unstable();
    let mut dirty_hashes = snapshot.dirty_hashes.clone();
    dirty_hashes.sort();
    let canonical = StoredSnapshot {
        head: snapshot.head.clone(),
        status: if snapshot.status.contains('\0') {
            status_lines.join("\0") + "\0"
        } else {
            status_lines.join("\n")
        },
        dirty_hashes,
        tree: snapshot.tree.clone(),
    };
    let bytes = serde_json::to_vec(&canonical)
        .map_err(|err| format!("cannot serialize workspace snapshot: {err}"))?;
    Ok(sha256_hex(&bytes))
}

fn check_definition_digest(workspace: &Path, definition: &CheckDef) -> Result<String, AppError> {
    let mut canonical = definition.clone();
    canonical.env_pass.sort_unstable();
    canonical.env_pass.dedup();
    let bytes = serde_json::to_vec(&(workspace, canonical)).map_err(anyhow::Error::from)?;
    Ok(sha256_hex(&bytes))
}

fn check_fingerprint_path(
    state_dir: &Path,
    task_id: &str,
    check_name: &str,
) -> Result<PathBuf, String> {
    if !valid_task_id(task_id) {
        return Err(format!("invalid task id for check snapshot: {task_id}"));
    }
    if !valid_check_name(check_name) {
        return Err(format!(
            "invalid check name for check snapshot: {check_name}"
        ));
    }
    Ok(state_dir
        .join("check-snapshots")
        .join(task_id)
        .join(format!("{check_name}.json")))
}

fn write_generation_path(state_dir: &Path, task_id: &str) -> Result<PathBuf, String> {
    if !valid_task_id(task_id) {
        return Err(format!("invalid task id for write generation: {task_id}"));
    }
    Ok(state_dir.join("write-gen").join(task_id))
}

fn read_write_generation(state_dir: &Path, task_id: &str) -> Result<u64, String> {
    #[cfg(test)]
    tests::generation_event(task_id, "read");
    let path = write_generation_path(state_dir, task_id)?;
    read_write_generation_unlocked(&path)
}

/// The generation file holds the counter on its first line and, since
/// last-bump notes were added, a second line naming the tool that bumped it
/// last (`run_command at 09:31:02`, `write_file src/x.rs at 09:31:02`).
/// Files with only the counter still read.
fn read_write_generation_unlocked(path: &Path) -> Result<u64, String> {
    match fs::read_to_string(path) {
        Ok(text) => text
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .parse::<u64>()
            .map_err(|err| format!("invalid write generation {}: {err}", path.display())),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(0),
        Err(err) => Err(format!(
            "cannot read write generation {}: {err}",
            path.display()
        )),
    }
}

fn acquire_write_generation_lock(dir: &Path, task_id: &str) -> Result<fs::File, String> {
    #[cfg(test)]
    tests::generation_event(task_id, "lock");
    let lock_path = dir.join(format!("{task_id}.lock"));
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&lock_path).map_err(|err| {
        format!(
            "cannot open write generation lock {}: {err}",
            lock_path.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| {
                format!(
                    "cannot chmod write generation lock {}: {err}",
                    lock_path.display()
                )
            })?;
    }
    file.lock().map_err(|err| {
        format!(
            "cannot lock write generation {}: {err}",
            lock_path.display()
        )
    })?;
    Ok(file)
}

/// The last-bump note of the task's write generation, if one was recorded.
fn read_write_generation_note(state_dir: &Path, task_id: &str) -> Option<String> {
    let path = write_generation_path(state_dir, task_id).ok()?;
    let text = fs::read_to_string(path).ok()?;
    let note = text.lines().nth(1)?.trim();
    (!note.is_empty()).then(|| truncate_chars(note, MAX_BUMP_NOTE_CHARS))
}

fn bump_write_generation_file(
    state_dir: &Path,
    task_id: &str,
    source: &str,
) -> Result<u64, String> {
    let target = write_generation_path(state_dir, task_id)?;
    let dir = target
        .parent()
        .ok_or_else(|| "write generation path has no parent".to_string())?;
    ensure_private_dir(dir).map_err(|err| {
        format!(
            "cannot create write generation directory {}: {err}",
            dir.display()
        )
    })?;
    let _lock = acquire_write_generation_lock(dir, task_id)?;
    bump_generation_locked(&target, task_id, source)
}

// Settle exits that landed while waiting for the generation file lock.
// The caller already holds that lock; bump inline instead of re-acquiring
// it (which would deadlock against a queued watcher).
fn settle_exits_locked(
    store: &FileStore,
    id: &str,
    epoch: u64,
    handles: &[(ProcessHandle, Arc<AtomicBool>)],
) -> Result<(), String> {
    let target = write_generation_path(store.state_dir(), id)?;
    for (process, recorded) in handles {
        if recorded.load(Ordering::Acquire) {
            continue;
        }
        let running = process
            .lock()
            .unwrap()
            .running()
            .map_err(|e| e.to_string())?;
        if running {
            continue;
        }
        if recorded.load(Ordering::Acquire) {
            continue;
        }
        let task = store.get(id).map_err(|e| e.to_string())?;
        if task.epoch == epoch {
            bump_generation_locked(&target, id, "run_command")?;
            recorded.store(true, Ordering::Release);
        }
    }
    Ok(())
}

// Never hold registry or process locks while waiting for the file lock.
// Spawn admission already created the generation directory for edit tasks.
fn record_process_exit(
    store: &FileStore,
    id: &str,
    epoch: u64,
    recorded: &AtomicBool,
) -> Result<(), String> {
    if recorded.load(Ordering::Acquire) {
        return Ok(());
    }
    let target = write_generation_path(store.state_dir(), id)?;
    let _lock = acquire_write_generation_lock(&store.state_dir().join("write-gen"), id)?;
    if !recorded.load(Ordering::Acquire) {
        let task = store.get(id).map_err(|e| e.to_string())?;
        if task.epoch == epoch {
            bump_generation_locked(&target, id, "run_command")?;
            recorded.store(true, Ordering::Release);
        }
    }
    Ok(())
}

fn bump_generation_locked(target: &Path, task_id: &str, source: &str) -> Result<u64, String> {
    let current = read_write_generation_unlocked(target)?;
    let next = current
        .checked_add(1)
        .ok_or_else(|| format!("write generation overflow for {task_id}"))?;
    let note = bump_note(source, &now_rfc3339());
    store_write_generation_unlocked(target, task_id, next, &note)?;
    Ok(next)
}

/// One-line, bounded "<source> at HH:MM:SS" (UTC) note for a bump.
fn bump_note(source: &str, now: &str) -> String {
    let source: String = source
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let source = truncate_chars(source.trim(), MAX_BUMP_NOTE_CHARS - " at 00:00:00".len());
    match now.get(11..19) {
        Some(time) => format!("{source} at {time}"),
        None => source,
    }
}

fn store_write_generation_unlocked(
    target: &Path,
    task_id: &str,
    generation: u64,
    note: &str,
) -> Result<(), String> {
    let dir = target
        .parent()
        .ok_or_else(|| "write generation path has no parent".to_string())?;
    let bytes = format!("{generation}\n{note}\n").into_bytes();
    let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(".{task_id}.{}.{serial}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp).map_err(|err| {
        format!(
            "cannot create temporary write generation {}: {err}",
            temp.display()
        )
    })?;
    let write_result = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(&bytes)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "cannot write temporary write generation {}: {err}",
            temp.display()
        ));
    }
    if let Err(err) = fs::rename(&temp, target) {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "cannot save write generation {}: {err}",
            target.display()
        ));
    }
    Ok(())
}

fn store_check_fingerprint(
    state_dir: &Path,
    task_id: &str,
    check_name: &str,
    fingerprint: &str,
    generation: u64,
    def_sha256: &str,
    snapshot: Option<StoredSnapshot>,
) -> Result<(), String> {
    let target = check_fingerprint_path(state_dir, task_id, check_name)?;
    let dir = target
        .parent()
        .ok_or_else(|| "check snapshot path has no parent".to_string())?;
    ensure_private_dir(dir).map_err(|err| {
        format!(
            "cannot create check snapshot directory {}: {err}",
            dir.display()
        )
    })?;
    let stored = StoredFingerprint {
        sha256: fingerprint.to_string(),
        def_sha256: def_sha256.to_string(),
        generation,
        snapshot,
    };
    let bytes = serde_json::to_vec_pretty(&stored).map_err(|err| {
        format!("cannot serialize check fingerprint for {task_id}/{check_name}: {err}")
    })?;
    let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(".{check_name}.{}.{serial}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp).map_err(|err| {
        format!(
            "cannot create temporary check snapshot {}: {err}",
            temp.display()
        )
    })?;
    let write_result = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(&bytes)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "cannot write temporary check snapshot {}: {err}",
            temp.display()
        ));
    }
    if let Err(err) = fs::rename(&temp, &target) {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "cannot save check snapshot {}: {err}",
            target.display()
        ));
    }
    Ok(())
}

fn read_check_fingerprint(
    state_dir: &Path,
    task_id: &str,
    check_name: &str,
) -> Option<StoredFingerprint> {
    let path = check_fingerprint_path(state_dir, task_id, check_name).ok()?;
    let bytes = fs::read(path).ok()?;
    let stored: StoredFingerprint = serde_json::from_slice(&bytes).ok()?;
    if stored.sha256.is_empty() {
        None
    } else {
        Some(stored)
    }
}

fn remove_check_fingerprint(state_dir: &Path, task_id: &str, check_name: &str) {
    if let Ok(path) = check_fingerprint_path(state_dir, task_id, check_name) {
        let _ = fs::remove_file(path);
    }
}

fn valid_task_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 22
        && bytes.starts_with(b"t_")
        && bytes[2..]
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_check_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    let mut len = 1;
    for byte in bytes {
        if !(byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-') {
            return false;
        }
        len += 1;
    }
    len <= 32
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for &byte in digest.iter() {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn map_run_output(name: &str, timeout_secs: u64, run: RunOutput) -> (CheckReport, String) {
    if run.timed_out {
        return (
            CheckReport {
                name: name.to_string(),
                outcome: CheckOutcome::Failed,
                detail: Some(format!("timed out after {timeout_secs}s")),
            },
            run.output,
        );
    }
    let report = match run.exit_code {
        Some(0) => CheckReport {
            name: name.to_string(),
            outcome: CheckOutcome::Passed,
            detail: None,
        },
        Some(code) => CheckReport {
            name: name.to_string(),
            outcome: CheckOutcome::Failed,
            detail: Some(format!("exit code {code}")),
        },
        None => CheckReport {
            name: name.to_string(),
            outcome: CheckOutcome::Failed,
            detail: Some("terminated without an exit code".to_string()),
        },
    };
    (report, run.output)
}

fn not_run_report(name: &str, detail: &str) -> CheckReport {
    CheckReport {
        name: name.to_string(),
        outcome: CheckOutcome::NotRun,
        detail: Some(detail.to_string()),
    }
}

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

fn access_mode(kind: TaskKind) -> AccessMode {
    match kind {
        TaskKind::Review => AccessMode::ReadOnly,
        TaskKind::Edit => AccessMode::ReadWrite,
    }
}

fn attempt_key(id: &str, epoch: u64) -> String {
    if epoch <= 1 {
        id.to_owned()
    } else {
        format!("{id}.{epoch}")
    }
}

fn snapshots_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("snapshots")
}

fn snapshot_errors_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("snapshot-errors")
}

fn write_snapshot_file(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    ensure_private_dir(dir)
        .map_err(|err| format!("cannot create snapshot directory {}: {err}", dir.display()))?;
    let target = dir.join(name);
    let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(".{name}.{}.{serial}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .map_err(|err| format!("cannot create temporary snapshot {}: {err}", temp.display()))?;
    let write_result = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "cannot write temporary snapshot {}: {err}",
            temp.display()
        ));
    }
    if let Err(err) = fs::rename(&temp, &target) {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "cannot save claim-time snapshot {}: {err}",
            target.display()
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)
}

fn describe_difference(before: &TreeSnapshot, after: &TreeSnapshot) -> String {
    if before.tree.is_some() || after.tree.is_some() {
        return describe_tree_difference(
            before.tree.as_deref().unwrap_or(&[]),
            after.tree.as_deref().unwrap_or(&[]),
            before.tree.is_some() != after.tree.is_some(),
        );
    }
    let mut parts = Vec::new();
    if before.head != after.head {
        parts.push(format!(
            "HEAD {} -> {}",
            short_ref(before.head.as_deref()),
            short_ref(after.head.as_deref())
        ));
    }
    let paths = changed_snapshot_paths(before, after);
    if !paths.is_empty() {
        const MAX: usize = 10;
        let mut listed: Vec<String> = paths.iter().take(MAX).cloned().collect();
        if paths.len() > MAX {
            listed.push(format!("and {} more", paths.len() - MAX));
        }
        parts.push(format!("changed paths: {}", listed.join(", ")));
    }
    if parts.is_empty() {
        parts.push("workspace differs from claim-time snapshot".to_string());
    }
    parts.join("; ")
}

fn describe_tree_difference(
    before: &[TreeEntry],
    after: &[TreeEntry],
    kind_changed: bool,
) -> String {
    let before: BTreeMap<&str, &TreeEntry> =
        before.iter().map(|entry| (entry.path(), entry)).collect();
    let after: BTreeMap<&str, &TreeEntry> =
        after.iter().map(|entry| (entry.path(), entry)).collect();
    let mut added = Vec::new();
    let mut deleted = Vec::new();
    let mut changed = Vec::new();
    for path in before.keys().chain(after.keys()) {
        match (before.get(path), after.get(path)) {
            (None, Some(_)) if !added.contains(path) => added.push(*path),
            (Some(_), None) if !deleted.contains(path) => deleted.push(*path),
            (Some(old), Some(new)) if old != new && !changed.contains(path) => changed.push(*path),
            _ => {}
        }
    }
    added.sort_unstable();
    deleted.sort_unstable();
    changed.sort_unstable();
    let total = added.len() + deleted.len() + changed.len();
    let mut listed = Vec::new();
    for (label, paths) in [
        ("added", &added),
        ("deleted", &deleted),
        ("changed", &changed),
    ] {
        for path in paths {
            if listed.len() >= 20 {
                break;
            }
            listed.push(format!("{label} {path}"));
        }
    }
    let mut detail = if listed.is_empty() {
        "workspace differs from claim-time snapshot".to_string()
    } else {
        format!("changed paths: {}", listed.join(", "))
    };
    if total > listed.len() {
        detail.push_str(&format!("; and {} more", total - listed.len()));
    }
    if kind_changed {
        detail.push_str("; workspace snapshot kind changed");
    }
    detail
}

fn status_records(mut status: &str) -> impl Iterator<Item = &str> {
    let nul = status.contains('\0');
    std::iter::from_fn(move || {
        if status.is_empty() {
            return None;
        }
        let separator = if nul { '\0' } else { '\n' };
        let (record, mut rest) = status.split_once(separator).unwrap_or((status, ""));
        if nul && record.get(..2).is_some_and(|xy| xy.contains(['R', 'C'])) {
            rest = rest.split_once('\0').map_or("", |(_, tail)| tail);
        }
        let entry = status[..status.len() - rest.len()]
            .strip_suffix(separator)
            .unwrap_or(record);
        status = rest;
        Some(entry)
    })
}

fn short_ref(value: Option<&str>) -> &str {
    match value {
        Some(hash) => hash.get(..12).unwrap_or(hash),
        None => "none",
    }
}

#[cfg(test)]
mod delegate_tests;
#[cfg(test)]
mod snapshot_resume_tests;
#[cfg(test)]
mod tests;

#[derive(Default)]
struct WakeState {
    latest: u64,
}

struct WakeAttempt {
    epoch: u64,
    lock: TaskLock,
    number: u64,
}

type TaskLockMap = Arc<Mutex<HashMap<String, Arc<Mutex<WakeState>>>>>;

struct TaskLock {
    map: TaskLockMap,
    task_id: String,
    lock: Option<Arc<Mutex<WakeState>>>,
}

impl TaskLock {
    fn lock(&self) -> std::sync::MutexGuard<'_, WakeState> {
        self.lock
            .as_ref()
            .expect("lock is present until drop")
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }
}

impl Drop for TaskLock {
    fn drop(&mut self) {
        let mut locks = self.map.lock().unwrap_or_else(|err| err.into_inner());
        drop(self.lock.take());
        // Clones are only made under the map lock, so a count of one (the
        // map's own) means no one else holds or is about to take this lock.
        if locks
            .get(&self.task_id)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            locks.remove(&self.task_id);
        }
    }
}
