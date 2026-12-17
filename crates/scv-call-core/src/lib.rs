use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(unix)]
use std::{collections::HashMap, os::unix::fs::MetadataExt, sync::Mutex};

use base64::Engine as _;
use rand::RngCore as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

pub mod activity;
pub mod presence;
pub use presence::{
    DEFAULT_CHECK_INTERVAL_SECS, DEFAULT_REWAKE_SECS, PRESENCE_BINDING_HEX_LEN, PresenceBinding,
    PresenceConfig, PresenceSignal, valid_binding_id,
};

pub mod collab;
pub use collab::{
    Action, Extras, Finding, Intent, Item, Key, Listing, Message, OwnerCmd, Page, Reads, Receipt,
    Stamp,
};

pub type TaskId = String;
pub type AssistantId = String;

pub mod routine;
pub mod rules;
pub mod wake_pr;

const SETTINGS_FILE: &str = "settings.json";

/// Owner switches that change what the remote MCP offers.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Settings {
    /// Expose the delegate_* tools and delegate_agents. Off by default.
    #[serde(default)]
    delegation: bool,
}
pub use routine::{RoutineConfig, ValidatedRoutineUrl};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Review,
    Edit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Created,
    WakeRequested,
    WakeDelivered,
    WakeFailed,
    Accepted,
    WaitingOwner,
    Completed,
    Failed,
    Cancelled,
}

impl TaskState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TaskState::Completed | TaskState::Failed | TaskState::Cancelled
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    Passed,
    Failed,
    NotRun,
}

pub const DEFAULT_CHECK_TIMEOUT_SECS: u64 = 600;
pub const BASE_ENV_PASS: &[&str] = &["PATH", "HOME", "USER", "LANG", "LC_ALL", "TMPDIR"];

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckDef {
    pub name: String,
    pub argv: Vec<String>,
    pub timeout_secs: u64,
    #[serde(default)]
    pub env_pass: Vec<String>,
}

type Checks = BTreeMap<String, Vec<CheckDef>>;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDef {
    pub agent: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub env_pass: Vec<String>,
}

type Agents = BTreeMap<String, Vec<AgentDef>>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckReport {
    pub name: String,
    pub outcome: CheckOutcome,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskResult {
    pub summary: String,
    pub checks: Vec<CheckReport>,
    pub submitted_at: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub delegations: Vec<DelegationSummary>,
    #[serde(flatten, default)]
    pub extras: Extras,
}

/// One delegated agent session attached to a submitted task result.
/// Plain serde data only: this crate must not depend on scv-call-delegate.
/// `agent` is the adapter name (`claude`/`codex`); `turns` holds the final
/// turn states spelled as the tools report them (`running`, `cancelling`,
/// `completed`, `failed`, `cancelled`, `lost`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DelegationSummary {
    pub session_id: String,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub turns: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateChange {
    pub from: TaskState,
    pub to: TaskState,
    pub at: String,
    pub note: Option<String>,
}

/// The canonical task record. Serialization is the public wire view: the
/// pre-collaboration fields plus the additive collaboration fields
/// (`epoch`, `needs_reply`, `open_question_id`). Attempt internals
/// (messages, read map, receipts, archived attempts, wake queues, cursors,
/// schema version) never leave the store through this impl; see
/// [`storage_bytes`] for persistence.
#[derive(Debug, Clone, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub assistant: AssistantId,
    pub kind: TaskKind,
    pub workspace: PathBuf,
    pub instructions: String,
    pub state: TaskState,
    pub created_at: String,
    pub updated_at: String,
    pub result: Option<TaskResult>,
    pub history: Vec<StateChange>,
    #[serde(default = "default_epoch")]
    pub epoch: u64,
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_question_id: Option<u64>,
    #[serde(default)]
    pub delivered_seq: u64,
    #[serde(default)]
    pub read_map: BTreeMap<String, StoredRead>,
    #[serde(default)]
    pub reads_incomplete: bool,
    #[serde(default)]
    pub archived: Vec<ArchivedAttempt>,
    #[serde(default)]
    pub receipts: BTreeMap<String, StoredReceipt>,
    #[serde(default)]
    pub wake_pending: Vec<u64>,
    #[serde(default)]
    pub wake_leased: Vec<LeasedWake>,
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
}

impl Serialize for Task {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        // Additive collaboration fields: task-level needs_reply is true
        // exactly when an assistant question is open (open_question_id),
        // distinct from result.extras.needs_reply on a completed result.
        let mut view = serializer.serialize_struct("Task", 13)?;
        view.serialize_field("id", &self.id)?;
        view.serialize_field("assistant", &self.assistant)?;
        view.serialize_field("kind", &self.kind)?;
        view.serialize_field("workspace", &self.workspace)?;
        view.serialize_field("instructions", &self.instructions)?;
        view.serialize_field("state", &self.state)?;
        view.serialize_field("created_at", &self.created_at)?;
        view.serialize_field("updated_at", &self.updated_at)?;
        view.serialize_field("result", &self.result)?;
        view.serialize_field("history", &self.history)?;
        view.serialize_field("epoch", &self.epoch)?;
        view.serialize_field("needs_reply", &self.open_question_id.is_some())?;
        view.serialize_field("open_question_id", &self.open_question_id)?;
        view.end()
    }
}

/// Full storage representation: every field, including the ones hidden
/// from the wire view. Built through an exhaustive destructure so a newly
/// added [`Task`] field fails to compile here instead of silently dropping
/// from storage.
#[derive(Serialize)]
struct StoredTask<'a> {
    id: &'a TaskId,
    assistant: &'a AssistantId,
    kind: &'a TaskKind,
    workspace: &'a PathBuf,
    instructions: &'a String,
    state: &'a TaskState,
    created_at: &'a String,
    updated_at: &'a String,
    result: &'a Option<TaskResult>,
    history: &'a Vec<StateChange>,
    epoch: u64,
    seq: u64,
    messages: &'a Vec<Message>,
    open_question_id: Option<u64>,
    delivered_seq: u64,
    read_map: &'a BTreeMap<String, StoredRead>,
    reads_incomplete: bool,
    archived: &'a Vec<ArchivedAttempt>,
    receipts: &'a BTreeMap<String, StoredReceipt>,
    wake_pending: &'a Vec<u64>,
    wake_leased: &'a Vec<LeasedWake>,
    schema_version: u32,
}

impl<'a> From<&'a Task> for StoredTask<'a> {
    fn from(task: &'a Task) -> Self {
        let Task {
            id,
            assistant,
            kind,
            workspace,
            instructions,
            state,
            created_at,
            updated_at,
            result,
            history,
            epoch,
            seq,
            messages,
            open_question_id,
            delivered_seq,
            read_map,
            reads_incomplete,
            archived,
            receipts,
            wake_pending,
            wake_leased,
            schema_version,
        } = task;
        StoredTask {
            id,
            assistant,
            kind,
            workspace,
            instructions,
            state,
            created_at,
            updated_at,
            result,
            history,
            epoch: *epoch,
            seq: *seq,
            messages,
            open_question_id: *open_question_id,
            delivered_seq: *delivered_seq,
            read_map,
            reads_incomplete: *reads_incomplete,
            archived,
            receipts,
            wake_pending,
            wake_leased,
            schema_version: *schema_version,
        }
    }
}

/// The exact bytes `write_task_unlocked` persists (pretty JSON). The 8 MiB
/// record cap is enforced against these bytes, not the compact form.
fn storage_bytes(task: &Task) -> Result<Vec<u8>, StoreError> {
    serde_json::to_vec_pretty(&StoredTask::from(task))
        .map_err(|err| StoreError::Corrupt(format!("task {}: {err}", task.id)))
}

fn default_epoch() -> u64 {
    1
}

fn default_schema_version() -> u32 {
    1
}

/// One archived attempt kept across an owner resume.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchivedAttempt {
    pub epoch: u64,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<TaskResult>,
}

/// Latest read stamp per workspace-relative path in the current attempt.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredRead {
    pub source: String,
    #[serde(default)]
    pub digest: Option<String>,
    #[serde(default)]
    pub varied: bool,
}

/// Idempotency record for a request_id-scoped mutation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredReceipt {
    pub actor: String,
    pub tool: String,
    pub epoch: u64,
    pub digest: String,
    pub receipt: Receipt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_receipt_task"
    )]
    pub task: Option<Task>,
}

/// Keep the StoredTask shape without nesting receipts or duplicating large
/// payloads. Replay restores result, reads, messages and history from the
/// parent record after checking the epoch.
fn serialize_receipt_task<S>(task: &Option<Task>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match task {
        None => serializer.serialize_none(),
        Some(task) => {
            let mut snapshot = task.clone();
            snapshot.receipts.clear();
            snapshot.archived.clear();
            snapshot.messages.clear();
            snapshot.history.clear();
            snapshot.result = None;
            snapshot.read_map.clear();
            StoredTask::from(&snapshot).serialize(serializer)
        }
    }
}

/// A wake intent leased to an async dispatcher.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeasedWake {
    pub seq: u64,
    pub at: u64,
}

#[derive(Debug, Clone)]
pub struct NewTask {
    pub assistant: AssistantId,
    pub kind: TaskKind,
    pub workspace: PathBuf,
    pub instructions: String,
}

#[derive(Debug, Clone)]
pub struct Claim {
    pub task: Task,
    pub resumed: bool,
}

/// How an assistant learns that work is waiting. This is a mechanism, not an
/// assistant: several assistants may share one mode.
///
/// `Unknown` preserves a wake string this binary does not know (for example
/// written by a newer scv-call). It round-trips through storage unchanged and
/// never blocks other assistants' authentication. `Copy` was dropped for the
/// payload; clone explicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeMode {
    /// The assistant subscribes with MCP Events and receives a signed webhook.
    McpEvents,
    /// Nothing is pushed; the assistant checks `get_assignment` on its own schedule.
    Poll,
    /// A scheduled hook on the assistant's platform checks a public presence
    /// signal (pending flag and opaque cursor only) and starts a worker turn
    /// when work is pending.
    PresenceHook,
    /// scv-call POSTs to the assistant platform's routine webhook to start a run,
    /// with a minimum gap between signals.
    RoutineWebhook,
    /// Notify an assistant through a GitHub pull request comment.
    GithubComment,
    /// Unrecognized wake string, preserved verbatim.
    Unknown(String),
}

impl WakeMode {
    fn as_str(&self) -> &str {
        match self {
            WakeMode::McpEvents => "mcp_events",
            WakeMode::Poll => "poll",
            WakeMode::PresenceHook => "presence_hook",
            WakeMode::RoutineWebhook => "routine_webhook",
            WakeMode::GithubComment => "github_comment",
            WakeMode::Unknown(value) => value,
        }
    }
}

impl Serialize for WakeMode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for WakeMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(match value.as_str() {
            "mcp_events" => WakeMode::McpEvents,
            "poll" => WakeMode::Poll,
            "presence_hook" => WakeMode::PresenceHook,
            "routine_webhook" => WakeMode::RoutineWebhook,
            "github_comment" => WakeMode::GithubComment,
            _ => WakeMode::Unknown(value),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellMode {
    On,
    Sandboxed,
    Off,
}

impl ShellMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ShellMode::On => "on",
            ShellMode::Sandboxed => "sandboxed",
            ShellMode::Off => "off",
        }
    }

    pub fn parse_str(value: &str) -> Option<Self> {
        match value {
            "on" => Some(ShellMode::On),
            "sandboxed" => Some(ShellMode::Sandboxed),
            "off" => Some(ShellMode::Off),
            _ => None,
        }
    }
}

impl Serialize for ShellMode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ShellMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ShellModeVisitor;
        impl<'de> serde::de::Visitor<'de> for ShellModeVisitor {
            type Value = ShellMode;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("on, sandboxed, off or a boolean")
            }

            fn visit_bool<E>(self, value: bool) -> Result<ShellMode, E> {
                Ok(if value { ShellMode::On } else { ShellMode::Off })
            }

            fn visit_str<E>(self, value: &str) -> Result<ShellMode, E>
            where
                E: serde::de::Error,
            {
                ShellMode::parse_str(value).ok_or_else(|| {
                    E::invalid_value(serde::de::Unexpected::Str(value), &"on, sandboxed or off")
                })
            }
        }
        deserializer.deserialize_any(ShellModeVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantConfig {
    pub id: AssistantId,
    pub wake: WakeMode,
    #[serde(default = "default_assistant_shell")]
    pub shell: ShellMode,
}

fn default_assistant_shell() -> ShellMode {
    ShellMode::On
}

/// Unknown records may carry a recognized old or new shell value; anything
/// else is treated as Off so a broken record can never widen shell access.
fn conservative_shell_mode(value: Option<&serde_json::Value>) -> ShellMode {
    match value {
        Some(serde_json::Value::Bool(true)) => ShellMode::On,
        Some(serde_json::Value::Bool(false)) => ShellMode::Off,
        Some(serde_json::Value::String(mode)) => {
            ShellMode::parse_str(mode).unwrap_or(ShellMode::Off)
        }
        _ => ShellMode::Off,
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct AssistantRecord {
    secret_sha256: String,
    wake: WakeMode,
    #[serde(default)]
    secret_generation: u64,
    #[serde(default = "default_assistant_shell")]
    shell: ShellMode,
}

/// Assistant records split by parse result. `unknown` entries round-trip
/// verbatim so a newer or malformed record never vanishes on rewrite.
#[derive(Clone, Default)]
struct AssistantMaps {
    known: BTreeMap<AssistantId, AssistantRecord>,
    unknown: BTreeMap<AssistantId, serde_json::Value>,
}

/// Escape a string for logs and human output: control characters and
/// non-printables become `?` so hostile stored data cannot inject terminal
/// sequences or split lines.
pub fn escape_for_log(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_control() || ch == '\u{7f}' {
                '?'
            } else {
                ch
            }
        })
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("assistant not found: {0}")]
    UnknownAssistant(String),
    #[error("task not found: {0}")]
    NotFound(String),
    #[error("invalid transition {from:?} -> {to:?}")]
    InvalidTransition { from: TaskState, to: TaskState },
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("invalid input: {0}")]
    Invalid(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("corrupt state: {0}")]
    Corrupt(String),
}

pub fn now_rfc3339() -> String {
    rfc3339_at(SystemTime::now())
}

/// Format `at` like [`now_rfc3339`]; equal-length UTC strings compare in
/// time order.
pub fn rfc3339_at(at: SystemTime) -> String {
    let elapsed = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = elapsed.as_secs();
    let nanos = elapsed.subsec_nanos();
    let days = (seconds / 86_400) as i64;
    let seconds_of_day = seconds % 86_400;
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{nanos:09}Z")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = (z - era * 146_097) as u64;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

/// The default state directory: `SCV_CALL_STATE_DIR`, else `$HOME/.scv-call`.
pub fn default_state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SCV_CALL_STATE_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join(".scv-call")
    } else {
        PathBuf::from(".scv-call")
    }
}

#[derive(Debug)]
pub struct FileStore {
    state_dir: PathBuf,
    #[cfg(unix)]
    cache: Mutex<TaskScanCache>,
}

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
struct TaskFileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[cfg(unix)]
impl TaskFileStamp {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

#[cfg(unix)]
#[derive(Debug)]
struct CachedTask {
    stamp: TaskFileStamp,
    task: Arc<Task>,
    seen: u64,
}

#[cfg(unix)]
#[derive(Debug, Default)]
struct TaskScanCache {
    entries: HashMap<PathBuf, CachedTask>,
    scan: u64,
    bytes: u64,
}

#[cfg(unix)]
impl TaskScanCache {
    const MAX_ENTRIES: usize = 4096;
    const MAX_SOURCE_BYTES: u64 = 16 * 1024 * 1024;

    fn begin(&mut self) {
        self.scan = self.scan.wrapping_add(1);
        if self.scan == 0 {
            *self = Self::default();
        }
    }

    fn get(&mut self, path: &Path, stamp: &TaskFileStamp) -> Option<Arc<Task>> {
        if let Some(entry) = self.entries.get_mut(path)
            && &entry.stamp == stamp
        {
            entry.seen = self.scan;
            return Some(Arc::clone(&entry.task));
        }
        if let Some(old) = self.entries.remove(path) {
            self.bytes -= old.stamp.len;
        }
        None
    }

    fn insert(&mut self, path: PathBuf, stamp: TaskFileStamp, task: Arc<Task>) {
        if self.entries.len() < Self::MAX_ENTRIES
            && stamp.len <= Self::MAX_SOURCE_BYTES - self.bytes
        {
            self.bytes += stamp.len;
            self.entries.insert(
                path,
                CachedTask {
                    stamp,
                    task,
                    seen: self.scan,
                },
            );
        }
    }

    fn finish(&mut self) {
        self.entries.retain(|_, item| {
            if item.seen == self.scan {
                true
            } else {
                self.bytes -= item.stamp.len;
                false
            }
        });
    }
}

fn task_order(left: &Task, right: &Task) -> std::cmp::Ordering {
    // Keep the deterministic (created_at, id) order even if the wall clock regresses.
    left.created_at
        .cmp(&right.created_at)
        .then_with(|| left.id.cmp(&right.id))
}

struct StoreLock {
    _file: File,
}

impl FileStore {
    pub fn open(state_dir: &Path) -> Result<FileStore, StoreError> {
        ensure_private_dir(state_dir)?;
        let store = FileStore {
            state_dir: state_dir.to_path_buf(),
            #[cfg(unix)]
            cache: Mutex::default(),
        };
        ensure_private_dir(&state_dir.join("tasks"))?;
        drop(open_private_lock_file(&state_dir.join("lock"))?);
        Ok(store)
    }

    pub fn state_dir(&self) -> &std::path::Path {
        &self.state_dir
    }

    fn origins_path(&self, id: &str) -> Result<PathBuf, StoreError> {
        if !valid_assistant_id(id) {
            return Err(StoreError::Invalid("invalid assistant id".into()));
        }
        Ok(self.state_dir.join("assistants").join(id).join("origin"))
    }

    pub fn record_clone_origin(
        &self,
        id: &str,
        workspace: &Path,
        url: &str,
    ) -> Result<(), StoreError> {
        let path = self.origins_path(id)?;
        let _guard = self.acquire_lock()?;
        ensure_private_dir(path.parent().unwrap())?;
        let mut origins: BTreeMap<String, String> = read_checks_unlocked(&path)?;
        origins.insert(workspace_key(workspace)?, url.to_owned());
        write_checks_unlocked(&path, &origins)
    }

    pub fn clone_origin(&self, id: &str, workspace: &Path) -> Result<String, StoreError> {
        let path = self.origins_path(id)?;
        let origins: BTreeMap<String, String> = read_checks_unlocked(&path)?;
        origins
            .get(&workspace_key(workspace)?)
            .filter(|url| !url.is_empty() && !url.starts_with('-'))
            .cloned()
            .ok_or_else(|| {
                StoreError::Invalid("no trusted origin recorded for this workspace".into())
            })
    }

    pub fn create(&self, new: NewTask) -> Result<Task, StoreError> {
        self.create_in_state(new, TaskState::Created, None)
    }

    /// Atomically creates a task that is already requesting a wake
    /// (`Created` -> `WakeRequested`) in one lock hold and one write. A
    /// polling assistant can never observe the intermediate `Created` state,
    /// closing the race where a claim slips in between separate `create` and
    /// `transition` calls. scv-call-app records activity and dispatches the wake
    /// only after this atomic record exists.
    pub fn create_requesting_wake(&self, new: NewTask) -> Result<Task, StoreError> {
        if !transition_allowed(TaskState::Created, TaskState::WakeRequested) {
            return Err(StoreError::InvalidTransition {
                from: TaskState::Created,
                to: TaskState::WakeRequested,
            });
        }
        self.create_in_state(new, TaskState::WakeRequested, Some(TaskState::Created))
    }

    fn create_in_state(
        &self,
        new: NewTask,
        state: TaskState,
        from: Option<TaskState>,
    ) -> Result<Task, StoreError> {
        if !valid_assistant_id(&new.assistant) {
            return Err(StoreError::Invalid(format!(
                "invalid assistant id: {}",
                new.assistant
            )));
        }
        let workspace = canonical_workspace(&new.workspace)?;

        let _guard = self.acquire_lock()?;
        let tasks_dir = self.state_dir.join("tasks");
        ensure_private_dir(&tasks_dir)?;
        let id = loop {
            let candidate = format!("t_{}", random_hex(10));
            if !tasks_dir.join(format!("{candidate}.json")).exists() {
                break candidate;
            }
        };
        let now = now_rfc3339();
        let history = match from {
            Some(from) => vec![StateChange {
                from,
                to: state,
                at: now.clone(),
                note: None,
            }],
            None => Vec::new(),
        };
        let task = Task {
            id,
            assistant: new.assistant,
            kind: new.kind,
            workspace,
            instructions: new.instructions,
            state,
            created_at: now.clone(),
            updated_at: now,
            result: None,
            history,
            epoch: 1,
            seq: 0,
            messages: Vec::new(),
            open_question_id: None,
            delivered_seq: 0,
            read_map: BTreeMap::new(),
            reads_incomplete: false,
            archived: Vec::new(),
            receipts: BTreeMap::new(),
            wake_pending: Vec::new(),
            wake_leased: Vec::new(),
            schema_version: collab::SCHEMA_VERSION,
        };
        self.write_task_unlocked(&task)?;
        Ok(task)
    }

    pub fn get(&self, id: &str) -> Result<Task, StoreError> {
        let _guard = self.acquire_lock()?;
        self.read_task_unlocked(id)
    }

    pub fn list(&self, assistant: Option<&str>) -> Result<Vec<Task>, StoreError> {
        let _guard = self.acquire_lock()?;
        self.read_matching_tasks_unlocked(assistant)
    }

    fn read_all_tasks_unlocked(&self) -> Result<Vec<Task>, StoreError> {
        self.read_matching_tasks_unlocked(None)
    }

    fn read_matching_tasks_unlocked(
        &self,
        assistant: Option<&str>,
    ) -> Result<Vec<Task>, StoreError> {
        let mut tasks = Vec::new();
        self.scan_tasks_unlocked(|task| {
            if assistant.is_none_or(|assistant| task.assistant == assistant) {
                tasks.push(task);
            }
        })?;
        tasks.sort_by(|left, right| task_order(left, right));
        Ok(tasks.into_iter().map(Arc::unwrap_or_clone).collect())
    }

    pub fn transition(
        &self,
        id: &str,
        to: TaskState,
        note: Option<String>,
    ) -> Result<Task, StoreError> {
        let _guard = self.acquire_lock()?;
        let mut task = self.read_task_unlocked(id)?;
        let from = task.state;
        if !transition_allowed(from, to) {
            return Err(StoreError::InvalidTransition { from, to });
        }
        let now = now_rfc3339();
        task.state = to;
        task.updated_at = now.clone();
        if matches!(to, TaskState::Failed | TaskState::Cancelled) {
            // Terminal by force: no question stays open. finish() already
            // clears it on the completed path.
            task.open_question_id = None;
        }
        task.history.push(StateChange {
            from,
            to,
            at: now,
            note,
        });
        if to.is_terminal() {
            // Cancel/fail must always land, even on legacy records already
            // past the cap: the state flip and one history entry add bytes
            // but never remove the excess, so gating them would strand the
            // task instead of protecting the cap.
            self.write_terminal_unlocked(&task)?;
        } else {
            self.write_task_unlocked(&task)?;
        }
        Ok(task)
    }

    pub fn claim_next(&self, assistant: &str) -> Result<Option<Claim>, StoreError> {
        let _guard = self.acquire_lock()?;
        let mut accepted: Option<Arc<Task>> = None;
        let mut pending: Option<Arc<Task>> = None;
        let mut waiting_owner = 0;
        self.scan_tasks_unlocked(|task| {
            if task.assistant != assistant {
                return;
            }
            if task.state == TaskState::WaitingOwner {
                waiting_owner += 1;
                return;
            }
            let slot = if task.state == TaskState::Accepted {
                &mut accepted
            } else if claimable(task.state) {
                &mut pending
            } else {
                return;
            };
            if slot
                .as_ref()
                .is_none_or(|oldest| task_order(&task, oldest).is_lt())
            {
                *slot = Some(task);
            }
        })?;
        if let Some(task) = accepted {
            return Ok(Some(Claim {
                task: Arc::unwrap_or_clone(task),
                resumed: true,
            }));
        }
        // WaitingOwner holds a slot. A poll at capacity has no runnable new
        // assignment; keep the same null response as an empty pending queue.
        if waiting_owner >= usize::from(collab::MAX_SLOTS_PER_ASSISTANT) {
            return Ok(None);
        }
        let Some(task) = pending else {
            return Ok(None);
        };
        let mut task = Arc::unwrap_or_clone(task);
        let from = task.state;
        let to = TaskState::Accepted;
        if !transition_allowed(from, to) {
            return Err(StoreError::InvalidTransition { from, to });
        }
        let now = now_rfc3339();
        task.state = to;
        task.updated_at = now.clone();
        task.history.push(StateChange {
            from,
            to,
            at: now,
            note: None,
        });
        self.write_task_unlocked(&task)?;
        Ok(Some(Claim {
            task,
            resumed: false,
        }))
    }

    pub fn submit_result(
        &self,
        assistant: &str,
        id: &str,
        result: TaskResult,
    ) -> Result<Task, StoreError> {
        self.submit_result_with_state(assistant, id, result, TaskState::Completed, None)
    }

    pub fn submit_result_with_state(
        &self,
        assistant: &str,
        id: &str,
        result: TaskResult,
        state: TaskState,
        note: Option<String>,
    ) -> Result<Task, StoreError> {
        let _guard = self.acquire_lock()?;
        let mut task = self.read_task_unlocked(id)?;
        if task.assistant.as_str() != assistant {
            return Err(StoreError::Forbidden(format!(
                "assistant {assistant} does not own task {id}"
            )));
        }
        if task.state != TaskState::Accepted
            || !matches!(state, TaskState::Completed | TaskState::Failed)
        {
            return Err(StoreError::InvalidTransition {
                from: task.state,
                to: state,
            });
        }
        let now = now_rfc3339();
        task.state = state;
        task.updated_at = now.clone();
        task.result = Some(result);
        task.history.push(StateChange {
            from: TaskState::Accepted,
            to: state,
            at: now,
            note,
        });
        self.write_task_unlocked(&task)?;
        Ok(task)
    }

    /// Registers the assistant or updates its wake mode, and issues a new approval
    /// secret. The previous secret stops working.
    ///
    /// Presence cleanup runs before the new secret is stored: a cleanup
    /// failure returns without changing anything, so the caller never loses
    /// a secret it never received and a retry starts from unchanged state.
    pub fn register_assistant(&self, id: &str, wake: WakeMode) -> Result<String, StoreError> {
        if !valid_assistant_id(id) {
            return Err(StoreError::Invalid(format!("invalid assistant id: {id}")));
        }
        let secret = generate_secret();
        let secret_sha256 = sha256_hex(secret.as_bytes());
        let _guard = self.acquire_lock()?;
        self.revoke_presence_bindings_unlocked(id)?;
        let mut maps = self.read_assistant_maps_unlocked()?;
        // An entry that no longer parses still carries its generation:
        // continue from it so tokens minted at earlier generations stay
        // revoked instead of matching a reset generation 1.
        let previous = maps
            .known
            .get(id)
            .map(|record| record.secret_generation)
            .or_else(|| {
                maps.unknown
                    .get(id)
                    .and_then(|value| value.get("secret_generation"))
                    .and_then(serde_json::Value::as_u64)
            });
        let secret_generation = previous.map_or(1, |generation| generation.saturating_add(1));
        // Rotating an approval key must not relax an existing restriction.
        let shell = if let Some(record) = maps.known.get(id) {
            record.shell
        } else if let Some(record) = maps.unknown.get(id) {
            conservative_shell_mode(record.get("shell"))
        } else {
            default_assistant_shell()
        };
        maps.known.insert(
            id.to_string(),
            AssistantRecord {
                secret_sha256,
                wake,
                secret_generation,
                shell,
            },
        );
        self.write_assistant_maps_unlocked(&maps)?;
        Ok(secret)
    }

    /// Changes only the wake mode, keeping the approval secret and its
    /// generation untouched (re-registering would rotate them and drop
    /// existing OAuth tokens).
    ///
    /// Like [`FileStore::register_assistant`], presence cleanup runs before
    /// the wake change is stored, so a cleanup failure leaves the previous
    /// mode untouched and the call can be retried safely.
    pub fn set_assistant_wake(&self, id: &str, wake: WakeMode) -> Result<(), StoreError> {
        let _guard = self.acquire_lock()?;
        let mut assistants = self.read_assistants_unlocked()?;
        let record = assistants
            .get(id)
            .ok_or_else(|| StoreError::UnknownAssistant(id.to_string()))?;
        let left_presence = record.wake == WakeMode::PresenceHook && wake != WakeMode::PresenceHook;
        if left_presence {
            self.revoke_presence_bindings_unlocked(id)?;
        }
        let record = assistants
            .get_mut(id)
            .ok_or_else(|| StoreError::UnknownAssistant(id.to_string()))?;
        record.wake = wake;
        self.write_assistants_unlocked(&assistants)?;
        Ok(())
    }

    /// Updates the owner shell mode without rotating approval credentials.
    pub fn set_assistant_shell(&self, id: &str, mode: ShellMode) -> Result<(), StoreError> {
        let _guard = self.acquire_lock()?;
        let mut maps = self.read_assistant_maps_unlocked()?;
        let record = maps
            .known
            .get_mut(id)
            .ok_or_else(|| StoreError::UnknownAssistant(id.to_string()))?;
        if record.shell != mode {
            record.shell = mode;
            self.write_assistant_maps_unlocked(&maps)?;
        }
        Ok(())
    }

    pub fn assistant_secret_generation(&self, id: &str) -> Result<u64, StoreError> {
        let _guard = self.acquire_lock()?;
        let assistants = self.read_assistants_unlocked()?;
        let record = assistants
            .get(id)
            .ok_or_else(|| StoreError::UnknownAssistant(id.to_string()))?;
        Ok(record.secret_generation)
    }

    pub fn get_assistant(&self, id: &str) -> Result<AssistantConfig, StoreError> {
        let _guard = self.acquire_lock()?;
        let assistants = self.read_assistants_unlocked()?;
        let record = assistants
            .get(id)
            .ok_or_else(|| StoreError::UnknownAssistant(id.to_string()))?;
        Ok(AssistantConfig {
            id: id.to_string(),
            wake: record.wake.clone(),
            shell: record.shell,
        })
    }

    pub fn resolve_assistant_secret(
        &self,
        secret: &str,
    ) -> Result<Option<AssistantId>, StoreError> {
        let _guard = self.acquire_lock()?;
        let assistants = self.read_assistants_unlocked()?;
        let digest = sha256_hex(secret.as_bytes());
        let mut matched = None;
        for (id, record) in &assistants {
            if constant_time_eq(digest.as_bytes(), record.secret_sha256.as_bytes()) {
                matched = Some(id.clone());
            }
        }
        Ok(matched)
    }

    pub fn list_assistants(&self) -> Result<Vec<AssistantConfig>, StoreError> {
        let _guard = self.acquire_lock()?;
        let assistants = self.read_assistants_unlocked()?;
        Ok(assistants
            .into_iter()
            .map(|(id, record)| AssistantConfig {
                id,
                wake: record.wake,
                shell: record.shell,
            })
            .collect())
    }

    pub fn set_check(&self, workspace: &Path, def: CheckDef) -> Result<(), StoreError> {
        let name = def.name.as_bytes();
        if !(1..=32).contains(&name.len())
            || !name[0].is_ascii_alphanumeric()
            || !name
                .iter()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
            || def.name == "workspace_unchanged"
        {
            return Err(StoreError::Invalid("invalid check name".into()));
        }
        if def.argv.first().is_none_or(String::is_empty) {
            return Err(StoreError::Invalid("missing check command".into()));
        }
        if !(1..=3600).contains(&def.timeout_secs) {
            return Err(StoreError::Invalid("invalid check timeout".into()));
        }
        validate_env_pass(&def.env_pass)?;
        let key = workspace_key(workspace)?;
        let _guard = self.acquire_lock()?;
        let path = self.state_dir.join("checks.json");
        let mut checks: Checks = read_checks_unlocked(&path)?;
        let defs = checks.entry(key).or_default();
        defs.retain(|entry| entry.name != def.name);
        defs.push(def);
        write_checks_unlocked(&path, &checks)
    }

    pub fn remove_check(&self, workspace: &Path, name: &str) -> Result<bool, StoreError> {
        let key = workspace_key(workspace)?;
        let _guard = self.acquire_lock()?;
        let path = self.state_dir.join("checks.json");
        let mut checks: Checks = read_checks_unlocked(&path)?;
        let Some(defs) = checks.get_mut(&key) else {
            return Ok(false);
        };
        let Some(index) = defs.iter().position(|def| def.name == name) else {
            return Ok(false);
        };
        defs.remove(index);
        if defs.is_empty() {
            checks.remove(&key);
        }
        write_checks_unlocked(&path, &checks)?;
        Ok(true)
    }

    pub fn list_checks(&self, workspace: &Path) -> Result<Vec<CheckDef>, StoreError> {
        let key = workspace_key(workspace)?;
        let _guard = self.acquire_lock()?;
        let mut checks: Checks = read_checks_unlocked(&self.state_dir.join("checks.json"))?;
        let mut defs = checks.remove(&key).unwrap_or_default();
        defs.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(defs)
    }

    fn check_runs_path(&self, task_id: &str) -> Result<PathBuf, StoreError> {
        self.task_path(task_id)?;
        Ok(self
            .state_dir
            .join("check-runs")
            .join(format!("{task_id}.json")))
    }

    pub fn record_check_run(&self, task_id: &str, report: CheckReport) -> Result<(), StoreError> {
        let path = self.check_runs_path(task_id)?;
        let _guard = self.acquire_lock()?;
        ensure_private_dir(&self.state_dir.join("check-runs"))?;
        let mut runs: Vec<CheckReport> = read_checks_unlocked(&path)?;
        runs.retain(|run| run.name != report.name);
        runs.push(report);
        write_checks_unlocked(&path, &runs)
    }

    pub fn check_runs(&self, task_id: &str) -> Result<Vec<CheckReport>, StoreError> {
        let path = self.check_runs_path(task_id)?;
        let _guard = self.acquire_lock()?;
        read_checks_unlocked(&path)
    }

    pub fn enable_agent(&self, workspace: &Path, def: AgentDef) -> Result<(), StoreError> {
        validate_agent_def(&def)?;
        let key = workspace_key(workspace)?;
        let _guard = self.acquire_lock()?;
        let path = self.state_dir.join("agents.json");
        let mut agents: Agents = read_checks_unlocked(&path)?;
        let defs = agents.entry(key).or_default();
        defs.retain(|entry| entry.agent != def.agent);
        defs.push(def);
        write_checks_unlocked(&path, &agents)
    }

    pub fn disable_agent(&self, workspace: &Path, agent: &str) -> Result<bool, StoreError> {
        validate_agent_name(agent)?;
        let key = workspace_key(workspace)?;
        let _guard = self.acquire_lock()?;
        let path = self.state_dir.join("agents.json");
        let mut agents: Agents = read_checks_unlocked(&path)?;
        let Some(defs) = agents.get_mut(&key) else {
            return Ok(false);
        };
        let Some(index) = defs.iter().position(|def| def.agent == agent) else {
            return Ok(false);
        };
        defs.remove(index);
        if defs.is_empty() {
            agents.remove(&key);
        }
        write_checks_unlocked(&path, &agents)?;
        Ok(true)
    }

    /// The owner's delegation switch (`scv-call delegation on|off`),
    /// stored in settings.json; off when never set.
    pub fn delegation_enabled(&self) -> Result<bool, StoreError> {
        let _guard = self.acquire_lock()?;
        let settings: Settings = read_checks_unlocked(&self.state_dir.join(SETTINGS_FILE))?;
        Ok(settings.delegation)
    }

    pub fn set_delegation(&self, enabled: bool) -> Result<(), StoreError> {
        let _guard = self.acquire_lock()?;
        let path = self.state_dir.join(SETTINGS_FILE);
        let mut settings: Settings = read_checks_unlocked(&path)?;
        settings.delegation = enabled;
        write_checks_unlocked(&path, &settings)
    }

    pub fn list_agents(&self, workspace: &Path) -> Result<Vec<AgentDef>, StoreError> {
        let key = workspace_key(workspace)?;
        let _guard = self.acquire_lock()?;
        let mut agents: Agents = read_checks_unlocked(&self.state_dir.join("agents.json"))?;
        let mut defs = agents.remove(&key).unwrap_or_default();
        // A hand-edited agents.json must not enable an unknown agent or pass
        // an invalid environment name; such entries are an error, not skipped.
        for def in &defs {
            validate_agent_def(def)?;
        }
        defs.sort_by(|a, b| a.agent.cmp(&b.agent));
        Ok(defs)
    }

    fn acquire_lock(&self) -> Result<StoreLock, StoreError> {
        let file = open_private_lock_file(&self.state_dir.join("lock"))?;
        file.lock()?;
        Ok(StoreLock { _file: file })
    }

    fn task_path(&self, id: &str) -> Result<PathBuf, StoreError> {
        if !valid_task_id(id) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        Ok(self.state_dir.join("tasks").join(format!("{id}.json")))
    }

    fn read_task_unlocked(&self, id: &str) -> Result<Task, StoreError> {
        let path = self.task_path(id)?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::NotFound(id.to_string()));
            }
            Err(err) => return Err(err.into()),
        };
        let task: Task = serde_json::from_slice(&bytes)
            .map_err(|err| StoreError::Corrupt(format!("{}: {err}", path.display())))?;
        if task.schema_version > collab::SCHEMA_VERSION {
            return Err(StoreError::Corrupt(format!(
                "{}: unsupported schema version {}",
                path.display(),
                task.schema_version
            )));
        }
        Ok(task)
    }

    fn write_task_unlocked(&self, task: &Task) -> Result<(), StoreError> {
        let path = self.task_path(&task.id)?;
        // Lazy upgrade: every write persists the current schema version.
        let mut upgraded = task.clone();
        upgraded.schema_version = collab::SCHEMA_VERSION;
        // The 8 MiB cap applies to the exact stored bytes on every write
        // path, legacy ones included.
        let bytes = storage_bytes(&upgraded)?;
        if bytes.len() > collab::MAX_RECORD_BYTES {
            return Err(StoreError::Invalid(format!(
                "limit_exceeded: task {} record too large",
                task.id
            )));
        }
        atomic_write(&path, &bytes)?;
        Ok(())
    }

    /// Size-ungated write for terminal transitions; see `transition`.
    /// Keeps the lazy schema upgrade so the landed record stays current.
    fn write_terminal_unlocked(&self, task: &Task) -> Result<(), StoreError> {
        let path = self.task_path(&task.id)?;
        let mut upgraded = task.clone();
        upgraded.schema_version = collab::SCHEMA_VERSION;
        let bytes = storage_bytes(&upgraded)?;
        atomic_write(&path, &bytes)?;
        Ok(())
    }

    /// Size-ungated write for wake-queue maintenance (`lease_wakes` /
    /// `settle_wake`): those mutations only move seqs between the pending
    /// and leased queues, so an oversize legacy record must not block
    /// leasing for every other task or strand its own lease forever.
    /// Content admissions stay gated by `write_task_unlocked`.
    fn write_queue_unlocked(&self, task: &Task) -> Result<(), StoreError> {
        self.write_terminal_unlocked(task)
    }

    fn clear_check_runs_unlocked(&self, task_id: &str) -> Result<(), StoreError> {
        let path = self.check_runs_path(task_id)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    /// Task files that fail to parse are skipped with an escaped stderr
    /// warning instead of failing the whole listing: one corrupt file must
    /// not hide every other task from `list` and `claim_next`. Unknown
    /// schema versions are skipped the same way and the file is preserved.
    /// Use [`FileStore::corrupt_task_files`] to count them.
    fn scan_tasks_unlocked(&self, mut visit: impl FnMut(Arc<Task>)) -> Result<(), StoreError> {
        #[cfg(unix)]
        let mut cache = self.cache.lock().unwrap_or_else(|err| err.into_inner());
        #[cfg(unix)]
        cache.begin();
        let dir = self.state_dir.join("tasks");
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                #[cfg(unix)]
                cache.finish();
                return Ok(());
            }
            Err(err) => return Err(err.into()),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            // All cooperating writers hold the same store lock and replace JSON
            // atomically. Re-stat every directory entry: neither new filenames
            // nor another process's replacement can be hidden by a warm cache.
            // A non-regular entry (directory, FIFO, device) named
            // `*.json` must not be read: a directory fails the whole
            // scan and a FIFO blocks it forever under the store lock.
            // Skip it like a corrupt file; corrupt_task_files reports it.
            match fs::metadata(&path) {
                Ok(meta) if meta.is_file() => {}
                Ok(_) => {
                    eprintln!(
                        "scv-call core: skipping non-regular task file {}",
                        escape_for_log(&path.display().to_string())
                    );
                    continue;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            }
            #[cfg(unix)]
            let stamp = match fs::metadata(&path) {
                Ok(meta) => Some(TaskFileStamp::from_metadata(&meta)),
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            #[cfg(unix)]
            if let Some(stamp) = &stamp
                && let Some(task) = cache.get(&path, stamp)
            {
                visit(task);
                continue;
            }
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            let task: Task = match serde_json::from_slice(&bytes) {
                Ok(task) => task,
                Err(err) => {
                    eprintln!(
                        "scv-call core: skipping corrupt task file {}: {}",
                        escape_for_log(&path.display().to_string()),
                        escape_for_log(&err.to_string())
                    );
                    continue;
                }
            };
            if task.schema_version > collab::SCHEMA_VERSION {
                eprintln!(
                    "scv-call core: skipping task file {} with unsupported schema version {}",
                    escape_for_log(&path.display().to_string()),
                    task.schema_version
                );
                continue;
            }
            let task = Arc::new(task);
            #[cfg(unix)]
            if let Some(stamp) = stamp
                && stamp.len == bytes.len() as u64
            {
                cache.insert(path, stamp, Arc::clone(&task));
            }
            visit(task);
        }
        #[cfg(unix)]
        cache.finish();
        Ok(())
    }

    /// Escaped display paths of task files that currently fail to parse or
    /// carry an unsupported schema version. Files are preserved; this only
    /// reports what [`FileStore::list`] and claim paths skip. Lock or
    /// directory failures are returned as errors, never as an empty list,
    /// so callers cannot mistake "could not look" for "all clean".
    pub fn corrupt_task_files(&self) -> Result<Vec<String>, StoreError> {
        let _guard = self.acquire_lock()?;
        let dir = self.state_dir.join("tasks");
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };
        let mut corrupt = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            // Never read a non-regular entry: a FIFO would block this
            // report (and the store lock) forever. It is present but
            // not a task file, so report it as corrupt.
            match fs::metadata(&path) {
                Ok(meta) if meta.is_file() => {}
                Ok(_) => {
                    corrupt.push(escape_for_log(&path.display().to_string()));
                    continue;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => {
                    corrupt.push(escape_for_log(&path.display().to_string()));
                    continue;
                }
            }
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => {
                    // Present but unreadable: report it rather than
                    // silently treating it as clean.
                    corrupt.push(escape_for_log(&path.display().to_string()));
                    continue;
                }
            };
            let bad = match serde_json::from_slice::<Task>(&bytes) {
                Ok(task) => task.schema_version > collab::SCHEMA_VERSION,
                Err(_) => true,
            };
            if bad {
                corrupt.push(escape_for_log(&path.display().to_string()));
            }
        }
        drop(_guard);
        corrupt.sort();
        Ok(corrupt)
    }

    fn assistants_path(&self) -> PathBuf {
        self.state_dir.join("assistants.json")
    }

    /// Known assistant records plus raw entries that failed to parse.
    /// Unknown entries are preserved verbatim across writes so one bad
    /// record (for example an unrecognized wake mode, which now parses as
    /// `WakeMode::Unknown` instead) never deletes another assistant.
    fn read_assistant_maps_unlocked(&self) -> Result<AssistantMaps, StoreError> {
        let path = self.assistants_path();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(AssistantMaps::default());
            }
            Err(err) => return Err(err.into()),
        };
        let raw: BTreeMap<AssistantId, serde_json::Value> = serde_json::from_slice(&bytes)
            .map_err(|err| {
                eprintln!(
                    "scv-call core: cannot parse {}: {}",
                    escape_for_log(&path.display().to_string()),
                    escape_for_log(&err.to_string())
                );
                StoreError::Corrupt(format!("{}: {err}", path.display()))
            })?;
        let mut maps = AssistantMaps::default();
        for (id, value) in raw {
            match serde_json::from_value::<AssistantRecord>(value.clone()) {
                Ok(record) => {
                    maps.known.insert(id, record);
                }
                Err(err) => {
                    eprintln!(
                        "scv-call core: skipping assistant entry {} in {}: {}",
                        escape_for_log(&id),
                        escape_for_log(&path.display().to_string()),
                        escape_for_log(&err.to_string())
                    );
                    maps.unknown.insert(id, value);
                }
            }
        }
        Ok(maps)
    }

    fn write_assistant_maps_unlocked(&self, maps: &AssistantMaps) -> Result<(), StoreError> {
        let mut merged = BTreeMap::new();
        for (id, record) in &maps.known {
            merged.insert(
                id.clone(),
                serde_json::to_value(record)
                    .map_err(|err| StoreError::Corrupt(format!("assistants: {err}")))?,
            );
        }
        for (id, value) in &maps.unknown {
            // A known record always wins over a stale unknown entry with
            // the same id: re-registering a broken id must store the new
            // secret instead of resurrecting the broken entry and losing it.
            if maps.known.contains_key(id) {
                continue;
            }
            merged.insert(id.clone(), value.clone());
        }
        let bytes = serde_json::to_vec_pretty(&merged)
            .map_err(|err| StoreError::Corrupt(format!("assistants: {err}")))?;
        atomic_write(&self.assistants_path(), &bytes)?;
        Ok(())
    }

    fn read_assistants_unlocked(
        &self,
    ) -> Result<BTreeMap<AssistantId, AssistantRecord>, StoreError> {
        Ok(self.read_assistant_maps_unlocked()?.known)
    }

    fn write_assistants_unlocked(
        &self,
        assistants: &BTreeMap<AssistantId, AssistantRecord>,
    ) -> Result<(), StoreError> {
        let maps = AssistantMaps {
            known: assistants.clone(),
            unknown: self.read_assistant_maps_unlocked()?.unknown,
        };
        self.write_assistant_maps_unlocked(&maps)
    }
}

fn validate_env_pass(env_pass: &[String]) -> Result<(), StoreError> {
    if env_pass.len() > 32 {
        return Err(StoreError::Invalid("too many env names".into()));
    }
    let mut seen_env = BTreeSet::new();
    for env_name in env_pass {
        let bytes = env_name.as_bytes();
        if !(1..=64).contains(&bytes.len())
            || !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
            || !bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            return Err(StoreError::Invalid("invalid env name".into()));
        }
        if !seen_env.insert(env_name.as_str()) {
            return Err(StoreError::Invalid("duplicate env name".into()));
        }
    }
    Ok(())
}

fn canonical_workspace(workspace: &Path) -> Result<PathBuf, StoreError> {
    if !workspace.is_dir() {
        return Err(StoreError::Invalid(format!(
            "workspace is not a directory: {}",
            workspace.display()
        )));
    }
    fs::canonicalize(workspace)
        .map_err(|err| StoreError::Invalid(format!("workspace cannot be canonicalized: {err}")))
}

fn workspace_key(workspace: &Path) -> Result<String, StoreError> {
    canonical_workspace(workspace)?
        .into_os_string()
        .into_string()
        .map_err(|_| StoreError::Invalid("workspace path is not UTF-8".into()))
}

fn read_checks_unlocked<T: serde::de::DeserializeOwned + Default>(
    path: &Path,
) -> Result<T, StoreError> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|err| StoreError::Corrupt(format!("{}: {err}", path.display()))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(err) => Err(err.into()),
    }
}

fn write_checks_unlocked(path: &Path, value: &impl Serialize) -> Result<(), StoreError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| StoreError::Corrupt(format!("{}: {err}", path.display())))?;
    atomic_write(path, &bytes)?;
    Ok(())
}

fn transition_allowed(from: TaskState, to: TaskState) -> bool {
    use TaskState::*;
    match (from, to) {
        (Created, WakeRequested) => true,
        (WakeRequested, WakeDelivered | WakeFailed) => true,
        (WakeFailed, WakeRequested) => true,
        (Created | WakeRequested | WakeDelivered | WakeFailed, Accepted) => true,
        // Accepted <-> WaitingOwner never goes through the generic
        // transition: entering waiting_owner appends the question and sets
        // open_question_id (post), leaving it appends the answer and
        // schedules a wake (owner reply). A bare state flip would drop that
        // bookkeeping.
        (Accepted | WaitingOwner, Failed) => true,
        (from, Cancelled) => !from.is_terminal(),
        _ => false,
    }
}

fn claimable(state: TaskState) -> bool {
    matches!(
        state,
        TaskState::Created
            | TaskState::WakeRequested
            | TaskState::WakeDelivered
            | TaskState::WakeFailed
    )
}

fn valid_task_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 22
        && bytes.starts_with(b"t_")
        && bytes[2..]
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_assistant_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes
            .iter()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

fn random_hex(byte_count: usize) -> String {
    let mut bytes = vec![0u8; byte_count];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(byte_count * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn generate_secret() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for &byte in digest.iter() {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left_byte, right_byte) in left.iter().zip(right.iter()) {
        difference |= *left_byte ^ *right_byte;
    }
    difference == 0
}

fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("target path has no parent"))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("target path has no file name"))?;
    for _ in 0..8 {
        let temp_path = parent.join(format!(".{name}.{}.tmp", random_hex(8)));
        match create_private_new_file(&temp_path) {
            Ok(mut file) => {
                let write_result = file.write_all(data).and_then(|()| file.sync_all());
                drop(file);
                if let Err(err) = write_result {
                    let _ = fs::remove_file(&temp_path);
                    return Err(err);
                }
                if let Err(err) = fs::rename(&temp_path, path) {
                    let _ = fs::remove_file(&temp_path);
                    return Err(err);
                }
                // Best effort: fsync the parent directory so the rename
                // itself is durable across a crash. Platform errors are
                // ignored; non-Unix targets skip this entirely.
                #[cfg(unix)]
                {
                    let _ = fs::File::open(parent).and_then(|dir| dir.sync_all());
                }
                return Ok(());
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique temporary file",
    ))
}

#[cfg(unix)]
fn ensure_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn ensure_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

#[cfg(unix)]
fn open_private_lock_file(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

#[cfg(not(unix))]
fn open_private_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)
}

#[cfg(unix)]
fn create_private_new_file(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private_new_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

#[cfg(test)]
mod assistant_tests;
#[cfg(test)]
mod collab_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod agent_tests;
#[cfg(test)]
mod check_tests;
#[cfg(test)]
mod presence_tests;
#[cfg(test)]
mod routine_tests;
#[cfg(test)]
mod rules_tests;
#[cfg(test)]
mod settings_tests;

/// Local coding agents a workspace can enable for delegation, in listing
/// order.
pub const DELEGATE_AGENTS: [&str; 2] = ["claude", "codex"];

fn validate_agent_name(agent: &str) -> Result<(), StoreError> {
    if DELEGATE_AGENTS.contains(&agent) {
        Ok(())
    } else {
        Err(StoreError::Invalid("invalid agent name".into()))
    }
}

fn validate_agent_def(def: &AgentDef) -> Result<(), StoreError> {
    validate_agent_name(&def.agent)?;
    if let Some(model) = &def.model
        && (model.is_empty()
            || model.starts_with('-')
            || model.chars().count() > 128
            || model.chars().any(char::is_control))
    {
        return Err(StoreError::Invalid("invalid agent model".into()));
    }
    validate_env_pass(&def.env_pass)
}
