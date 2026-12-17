//! Turn runner and session registry for local coding agents.

use crate::adapter::{AgentEvent, AgentKind, StreamState, TurnSpec, argv, valid_native_id};
use anyhow::Context as _;
use scv_call_workspace::{AccessMode, SandboxPolicy, Workspace, sandbox_command};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const INPUT_LIMIT: usize = 256 * 1024;
const STDERR_LIMIT: usize = 4 * 1024;
const REASON_LIMIT: usize = 4 * 1024;
const FINAL_LIMIT: usize = 32 * 1024;
const LINE_LIMIT: usize = 1024 * 1024;
const OVERSIZED_LINE_INFO: &str = "line exceeds line limit; discarded";
pub(crate) const EVENT_LIMIT: usize = 2000;
const TURN_LIMIT: Duration = Duration::from_secs(30 * 60);
/// How often `wait_child` polls for externally decided cancellation while
/// the child is still alive. Slow enough to keep disk reads cheap, fast
/// enough to stop a runaway child within a second of the marker.
const MARKER_INTERVAL: Duration = Duration::from_millis(500);
const CANCEL_GRACE: Duration = Duration::from_secs(5);
/// How long the output readers may sit idle (blocked in `read` with no
/// line being handled) after the child exited before they are abandoned:
/// a descendant that escaped the process group can hold a pipe open.
/// Time a reader spends handling lines it already read does not count;
/// a slow persist must not cut off a frame the child already wrote.
const DRAIN_LIMIT: Duration = Duration::from_secs(2);
/// Hard cap on draining, however busy the readers stay.
const DRAIN_HARD_LIMIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(10);
static RECORD_LOCK: Mutex<()> = Mutex::new(());
#[cfg(test)]
static FAIL_THREAD_SPAWN: AtomicBool = AtomicBool::new(false);

fn spawn_worker(name: &str, f: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    #[cfg(test)]
    if FAIL_THREAD_SPAWN.load(Ordering::Acquire) {
        return Err(io::Error::other("forced thread spawn failure"));
    }
    std::thread::Builder::new().name(name.into()).spawn(f)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnState {
    Running,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
    Lost,
}

impl TurnState {
    fn is_active(self) -> bool {
        matches!(self, TurnState::Running | TurnState::Cancelling)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnRecord {
    pub index: u32,
    pub state: TurnState,
    pub reason: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pgid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pgid_start_time: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub task_id: String,
    pub agent: AgentKind,
    pub model: Option<String>,
    pub native_id: Option<String>,
    pub turns: Vec<TurnRecord>,
}

#[derive(Debug)]
pub struct ReadResult {
    pub events: Vec<(u64, AgentEvent)>,
    pub next_cursor: u64,
    pub gap: bool,
    pub state: TurnState,
    pub final_message: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum DelegateError {
    #[error("unknown session")]
    UnknownSession,
    #[error("turn still running")]
    Busy,
    #[error("input too large")]
    TooLarge,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

type BeforeTurn = dyn Fn(&str) -> anyhow::Result<()> + Send + Sync;

#[derive(Clone)]
pub struct Delegations {
    before_turn: Option<Arc<BeforeTurn>>,
    sandbox: Option<SandboxPolicy>,
    inner: Arc<Inner>,
}

struct Inner {
    dir: PathBuf,
    sessions: Mutex<HashMap<(String, String), LiveSession>>,
    io: Mutex<()>,
    overrides: Mutex<Vec<(AgentKind, Vec<String>)>>,
}

struct LiveSession {
    record: SessionRecord,
    events: EventLog,
    final_message: Option<String>,
    control: Option<Arc<Control>>,
}

struct Control {
    cancel: AtomicBool,
    pid: AtomicU32,
    recorded: AtomicBool,
    signalled_at: Mutex<Option<Instant>>,
    signal_error: Mutex<Option<String>>,
    kill_attempted: AtomicBool,
}

impl Control {
    fn new() -> Self {
        Self {
            cancel: AtomicBool::new(false),
            pid: AtomicU32::new(0),
            recorded: AtomicBool::new(false),
            signalled_at: Mutex::new(None),
            signal_error: Mutex::new(None),
            kill_attempted: AtomicBool::new(false),
        }
    }

    fn record_signal_error(&self, signal: TermSignal, detail: String) {
        let message = format!("{} failed: {detail}", signal.name());
        let mut slot = self
            .signal_error
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        match slot.as_mut() {
            Some(existing) if *existing != message => {
                existing.push_str("; ");
                existing.push_str(&message);
            }
            Some(_) => {}
            None => *slot = Some(message),
        }
    }

    fn signal_error(&self) -> Option<String> {
        self.signal_error
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    fn signal_group(&self, pid: u32, signal: TermSignal) {
        if let Err(err) = signal_group_checked(pid, signal) {
            self.record_signal_error(signal, err.to_string());
        }
    }

    fn request_term(&self) {
        let pid = self.pid.load(Ordering::Acquire);
        if pid == 0 {
            return;
        }
        let mut at = self
            .signalled_at
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if at.is_none() {
            self.signal_group(pid, TermSignal::Term);
            *at = Some(Instant::now());
        }
    }

    fn kill_if_grace_elapsed(&self) -> bool {
        let pid = self.pid.load(Ordering::Acquire);
        if pid == 0 {
            return false;
        }
        let at = self
            .signalled_at
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let elapsed = at.is_some_and(|at| at.elapsed() >= CANCEL_GRACE);
        drop(at);
        if !elapsed {
            return false;
        }
        if !self.kill_attempted.swap(true, Ordering::AcqRel) {
            self.signal_group(pid, TermSignal::Kill);
        }
        true
    }
}

#[derive(Clone, Debug)]
pub(crate) struct EventLog {
    events: VecDeque<(u64, AgentEvent)>,
    next_seq: u64,
}

impl EventLog {
    pub(crate) fn new() -> Self {
        Self {
            events: VecDeque::new(),
            next_seq: 1,
        }
    }

    pub(crate) fn push(&mut self, event: AgentEvent) {
        let id = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.events.push_back((id, event));
        while self.events.len() > EVENT_LIMIT {
            self.events.pop_front();
        }
    }

    /// Events after `cursor`. `None` starts at the oldest held event.
    /// `gap` is set when a requested event was already dropped, or when
    /// the cursor named no real position at all (see below).
    pub(crate) fn read(&self, cursor: Option<u64>) -> (Vec<(u64, AgentEvent)>, u64, bool) {
        let oldest = self
            .events
            .front()
            .map(|(id, _)| *id)
            .unwrap_or(self.next_seq);
        let (after, gap) = match cursor {
            None => (oldest.saturating_sub(1), oldest > 1),
            // A future cursor (beyond anything ever issued, e.g. reused
            // from another session) would otherwise pin `after` past all
            // future events and skip them silently forever. Clamp to the
            // real position and report the desync as a gap so the caller
            // re-reads from the returned cursor.
            Some(seq) if seq >= self.next_seq => (self.next_seq.saturating_sub(1), true),
            Some(seq) if seq.saturating_add(1) < oldest => (oldest.saturating_sub(1), true),
            Some(seq) => (seq, false),
        };
        let events: Vec<_> = self
            .events
            .iter()
            .filter(|(id, _)| *id > after)
            .cloned()
            .collect();
        let next_cursor = events.last().map(|(id, _)| *id).unwrap_or(after);
        (events, next_cursor, gap)
    }
}

impl Delegations {
    pub fn open(state_dir: &Path) -> anyhow::Result<Self> {
        let dir = state_dir.join("delegations");
        ensure_private_dir(&dir)?;
        let mut sessions = HashMap::new();
        for task_dir in read_dir_optional(&dir)? {
            let task_name = task_dir.file_name();
            let Some(task_id) = task_name.and_then(|name| name.to_str()) else {
                continue;
            };
            if !valid_id(task_id) || !task_dir.is_dir() {
                continue;
            }
            for entry in read_dir_optional(&task_dir)? {
                let name = entry.file_name();
                let Some(file_name) = name.and_then(|name| name.to_str()) else {
                    continue;
                };
                let Some(session_id) = file_name.strip_suffix(".json") else {
                    continue;
                };
                if !valid_id(session_id) || !entry.is_file() {
                    continue;
                }
                // One corrupt session must not take down every other task:
                // skip it with a warning and keep loading. The session is
                // simply absent from memory afterwards (`send` reports
                // unknown session, a fresh `start` heals the file).
                let bytes = match fs::read(&entry) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        eprintln!(
                            "scv-call-delegate: skipping unreadable session {}: {err}",
                            entry.display()
                        );
                        continue;
                    }
                };
                let mut record: SessionRecord = match serde_json::from_slice(&bytes) {
                    Ok(record) => record,
                    Err(err) => {
                        eprintln!(
                            "scv-call-delegate: skipping corrupt session {}: {err}",
                            entry.display()
                        );
                        continue;
                    }
                };
                let ids_differ = record.task_id != task_id || record.id != session_id;
                record.task_id = task_id.to_string();
                record.id = session_id.to_string();
                let invalid_native_id = discard_invalid_native_id(&mut record);
                if record.turns.iter().any(|turn| turn.state.is_active()) {
                    terminate_orphan_groups(&record);
                }
                let lost = mark_lost(&mut record);
                if ids_differ || lost {
                    save_record(&dir, &record)?;
                    if invalid_native_id {
                        eprintln!(
                            "scv-call-delegate: discarded invalid stored native session id ({task_id}/{session_id})"
                        );
                    }
                } else if invalid_native_id {
                    // Normalize the on-disk copy so later opens do not warn
                    // again. Re-read under the session lock before rewriting.
                    match clear_stored_native_id(&dir, task_id, session_id) {
                        Ok(true) => eprintln!(
                            "scv-call-delegate: discarded invalid stored native session id ({task_id}/{session_id})"
                        ),
                        Ok(false) => {} // Already cleaned or replaced by another process.
                        Err(_) => eprintln!(
                            "scv-call-delegate: ignored invalid stored native session id; could not update session record ({task_id}/{session_id})"
                        ),
                    }
                }
                let key = (record.task_id.clone(), record.id.clone());
                sessions.insert(
                    key,
                    LiveSession {
                        record,
                        events: EventLog::new(),
                        final_message: None,
                        control: None,
                    },
                );
            }
        }
        Ok(Self {
            before_turn: None,
            sandbox: None,
            inner: Arc::new(Inner {
                dir,
                sessions: Mutex::new(sessions),
                io: Mutex::new(()),
                overrides: Mutex::new(Vec::new()),
            }),
        })
    }

    pub fn with_sandbox(mut self, sandbox: Option<SandboxPolicy>) -> Self {
        self.sandbox = sandbox;
        self
    }

    pub fn with_before_turn(
        mut self,
        callback: impl Fn(&str) -> anyhow::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.before_turn = Some(Arc::new(callback));
        self
    }

    pub fn start(
        &self,
        task_id: &str,
        workspace: &Path,
        agent: AgentKind,
        model: Option<String>,
        env_pass: &[String],
        instructions: &str,
    ) -> Result<SessionRecord, DelegateError> {
        check_id(task_id)?;
        check_input(instructions)?;
        let id = uuid::Uuid::new_v4().to_string();
        let record = SessionRecord {
            id,
            task_id: task_id.to_string(),
            agent,
            model,
            native_id: None,
            turns: Vec::new(),
        };
        self.begin_turn(record, workspace, env_pass, instructions, true)
    }

    pub fn send(
        &self,
        task_id: &str,
        session_id: &str,
        workspace: &Path,
        env_pass: &[String],
        message: &str,
    ) -> Result<SessionRecord, DelegateError> {
        check_id(task_id)?;
        check_session_id(session_id)?;
        check_input(message)?;
        let record = {
            let sessions = self.lock();
            let live = sessions
                .get(&(task_id.to_string(), session_id.to_string()))
                .ok_or(DelegateError::UnknownSession)?;
            if live
                .record
                .turns
                .last()
                .is_some_and(|turn| turn.state.is_active())
            {
                return Err(DelegateError::Busy);
            }
            live.record.clone()
        };
        self.begin_turn(record, workspace, env_pass, message, false)
    }

    pub fn read(
        &self,
        task_id: &str,
        session_id: &str,
        cursor: Option<u64>,
    ) -> Result<ReadResult, DelegateError> {
        check_id(task_id)?;
        check_session_id(session_id)?;
        self.sync_external_cancellation(task_id, Some(session_id));
        let key = (task_id.to_string(), session_id.to_string());
        let (events, next_cursor, gap, memory, final_message) = {
            let sessions = self.lock();
            let live = sessions.get(&key).ok_or(DelegateError::UnknownSession)?;
            let (events, next_cursor, gap) = live.events.read(cursor);
            (
                events,
                next_cursor,
                gap,
                live.record
                    .turns
                    .last()
                    .map(|turn| (turn.index, turn.state)),
                live.final_message.clone(),
            )
        };
        // Another handle records its turns on disk only, so its turn is the
        // latest state even though this handle holds no events or final
        // message for it. Memory stays the truth for this handle's own turns.
        let (state, own) = match self.newer_disk_turn(&key, memory) {
            Some(state) => (state, false),
            None => (memory.map_or(TurnState::Lost, |(_, state)| state), true),
        };
        let final_message = if own && state == TurnState::Completed {
            final_message
        } else {
            None
        };
        Ok(ReadResult {
            events,
            next_cursor,
            gap,
            state,
            final_message,
        })
    }

    /// The state of a turn another handle started after this handle's last
    /// known turn, from the stored session record. `None` means memory holds
    /// the latest turn.
    fn newer_disk_turn(
        &self,
        key: &(String, String),
        memory: Option<(u32, TurnState)>,
    ) -> Option<TurnState> {
        let disk = load_record(&self.inner.dir, &key.0, &key.1)
            .ok()
            .flatten()?;
        let last = disk.turns.last()?;
        match memory {
            Some((index, _)) if last.index <= index => None,
            _ => Some(last.state),
        }
    }

    pub fn cancel(&self, task_id: &str, session_id: &str) -> Result<TurnState, DelegateError> {
        check_id(task_id)?;
        check_session_id(session_id)?;
        self.sync_external_cancellation(task_id, Some(session_id));
        let key = (task_id.to_string(), session_id.to_string());
        let _file_lock = acquire_session_lock(&self.inner.dir, task_id, session_id)?;
        // A turn another handle started after this handle's last known turn
        // runs in that handle's process, which this handle cannot signal.
        // Report it honestly instead of claiming the older turn's state.
        let memory = {
            let sessions = self.lock();
            let live = sessions.get(&key).ok_or(DelegateError::UnknownSession)?;
            live.record
                .turns
                .last()
                .map(|turn| (turn.index, turn.state))
        };
        if let Some(state) = self.newer_disk_turn(&key, memory) {
            if state.is_active() {
                return Err(DelegateError::Busy);
            }
            return Ok(state);
        }
        let (state, control) = {
            let mut sessions = self.lock();
            let live = sessions
                .get_mut(&key)
                .ok_or(DelegateError::UnknownSession)?;
            let Some(turn) = live.record.turns.last_mut() else {
                return Err(DelegateError::UnknownSession);
            };
            if !turn.state.is_active() {
                return Ok(turn.state);
            }
            turn.state = TurnState::Cancelling;
            let control = live.control.clone();
            (TurnState::Cancelling, control)
        };
        if let Some(control) = control {
            control.cancel.store(true, Ordering::Release);
            control.request_term();
        }
        persist_key_locked(&self.inner, &key)?;
        Ok(state)
    }

    pub fn sessions(&self, task_id: &str) -> anyhow::Result<Vec<SessionRecord>> {
        check_id(task_id)?;
        self.sync_external_cancellation(task_id, None);
        let sessions = self.lock();
        let mut records: Vec<_> = sessions
            .values()
            .filter(|live| live.record.task_id == task_id)
            .map(|live| live.record.clone())
            .collect();
        records.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(records)
    }

    pub fn any_running(&self, task_id: &str) -> bool {
        self.sync_external_cancellation(task_id, None);
        // Sessions this handle knows: memory is ahead of the disk for turns it
        // finished or cancelled, whose disk copy can still say running until it
        // is persisted. A turn another handle started afterwards has a higher
        // index and still counts as running.
        let (in_memory, own): (bool, HashMap<String, u32>) = {
            let sessions = self.lock();
            let own = sessions
                .iter()
                .filter(|((task, _), _)| task == task_id)
                .filter_map(|((_, session), live)| {
                    live.record
                        .turns
                        .last()
                        .map(|turn| (session.clone(), turn.index))
                })
                .collect();
            let running = sessions.values().any(|live| {
                live.record.task_id == task_id
                    && live
                        .record
                        .turns
                        .last()
                        .is_some_and(|turn| turn.state.is_active())
            });
            (running, own)
        };
        // Another handle (another process) records its turns on disk only.
        // A turn of this handle's own sessions that memory already holds is
        // judged by memory; one memory does not hold yet is still running.
        in_memory || any_running_on_disk(&self.inner.dir, task_id, &own)
    }

    #[doc(hidden)]
    pub fn with_program_override(self, kind: AgentKind, argv_prefix: Vec<String>) -> Self {
        let mut overrides = self
            .inner
            .overrides
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(slot) = overrides.iter_mut().find(|(agent, _)| *agent == kind) {
            slot.1 = argv_prefix;
        } else {
            overrides.push((kind, argv_prefix));
        }
        drop(overrides);
        self
    }

    fn begin_turn(
        &self,
        mut record: SessionRecord,
        workspace: &Path,
        env_pass: &[String],
        prompt: &str,
        creating: bool,
    ) -> Result<SessionRecord, DelegateError> {
        if is_task_cancelled(&self.inner.dir, &record.task_id) {
            return Err(DelegateError::Other(anyhow::anyhow!("task is cancelled")));
        }
        let mut index = u32::try_from(record.turns.len()).unwrap_or(u32::MAX);
        record.turns.push(TurnRecord {
            index,
            state: TurnState::Running,
            reason: None,
            started_at: now_rfc3339(),
            finished_at: None,
            pgid: None,
            pgid_start_time: None,
        });
        let key = (record.task_id.clone(), record.id.clone());
        let control = Arc::new(Control::new());
        let _file_lock = acquire_session_lock(&self.inner.dir, &key.0, &key.1)?;
        if is_task_cancelled(&self.inner.dir, &key.0) {
            return Err(DelegateError::Other(anyhow::anyhow!("task is cancelled")));
        }
        // Another handle (another process) may have started a turn since this
        // handle last saw the session; the record on disk is the truth.
        if !creating && let Some(disk) = load_record(&self.inner.dir, &key.0, &key.1).ok().flatten()
        {
            if disk.turns.last().is_some_and(|turn| turn.state.is_active()) {
                return Err(DelegateError::Busy);
            }
            // Turns another handle ran meanwhile come first; reusing their
            // index would overwrite one of them.
            if disk.turns.len() >= record.turns.len()
                && let Some(mut turn) = record.turns.pop()
            {
                record = merge_record_for_persist(&record, Some(&disk));
                // Those later turns may have reported a new agent session;
                // resume that one, not the id this handle loaded earlier.
                if let Some(native) = disk.native_id.as_deref().filter(|id| valid_native_id(id)) {
                    record.native_id = Some(native.to_owned());
                }
                index = u32::try_from(record.turns.len()).unwrap_or(u32::MAX);
                turn.index = index;
                record.turns.push(turn);
            }
        }
        {
            let mut sessions = self.lock();
            if creating && sessions.contains_key(&key) {
                return Err(DelegateError::Other(anyhow::anyhow!(
                    "session id collision"
                )));
            }
            if !creating {
                let live = sessions
                    .get_mut(&key)
                    .ok_or(DelegateError::UnknownSession)?;
                if live
                    .record
                    .turns
                    .last()
                    .is_some_and(|turn| turn.state.is_active())
                {
                    return Err(DelegateError::Busy);
                }
            }
            if let Some(before_turn) = &self.before_turn {
                before_turn(&key.0)?;
            }
            let events = if creating {
                EventLog::new()
            } else {
                sessions
                    .get(&key)
                    .map(|live| live.events.clone())
                    .unwrap_or_else(EventLog::new)
            };
            // The in-progress turn replaces the live session and clears
            // the previous final message. Keep it aside: if the persist
            // below fails, the rollback must restore exactly what was
            // there, not a bare `None`.
            let prev_message = if creating {
                None
            } else {
                sessions
                    .get(&key)
                    .and_then(|live| live.final_message.clone())
            };
            sessions.insert(
                key.clone(),
                LiveSession {
                    record: record.clone(),
                    events,
                    final_message: None,
                    control: Some(Arc::clone(&control)),
                },
            );
            drop(sessions);
            let persisted = persist_key_locked(&self.inner, &key);
            let mut sessions = self.lock();
            if let Err(err) = persisted {
                if creating {
                    sessions.remove(&key);
                } else if let Some(live) = sessions.get_mut(&key) {
                    live.record.turns.pop();
                    live.control = None;
                    live.final_message = prev_message;
                }
                return Err(err);
            }
        }
        drop(_file_lock);
        let wait_control = Arc::clone(&control);
        let args = TurnLaunch {
            inner: Arc::clone(&self.inner),
            key: key.clone(),
            turn_index: index,
            workspace: workspace.to_path_buf(),
            env_pass: env_pass.to_vec(),
            prompt: prompt.to_string(),
            control,
            started: Instant::now(),
        };
        let sandbox = self.sandbox.clone();
        match std::thread::Builder::new()
            .name("scv-call-delegate".into())
            .spawn(move || args.run(sandbox.as_ref()))
        {
            Ok(_) => {
                self.wait_for_turn_recorded(&key, &wait_control);
                let latest = self.lock().get(&key).map(|live| live.record.clone());
                Ok(latest.unwrap_or(record))
            }
            Err(err) => {
                self.fail_unstarted(&key, "could not start turn thread");
                Err(DelegateError::Other(
                    anyhow::Error::from(err).context("could not start turn thread"),
                ))
            }
        }
    }

    fn fail_unstarted(&self, key: &(String, String), reason: &str) {
        {
            let mut sessions = self.lock();
            if let Some(live) = sessions.get_mut(key) {
                if let Some(turn) = live.record.turns.last_mut()
                    && turn.state.is_active()
                {
                    turn.state = TurnState::Failed;
                    turn.reason = Some(reason.to_string());
                    turn.finished_at = Some(now_rfc3339());
                }
                live.control = None;
            }
        }
        self.persist(key);
    }

    fn wait_for_turn_recorded(&self, key: &(String, String), control: &Control) {
        loop {
            if control.recorded.load(Ordering::Acquire) {
                break;
            }
            let finished = {
                let sessions = self.lock();
                match sessions.get(key).and_then(|live| live.record.turns.last()) {
                    Some(turn) => !turn.state.is_active(),
                    None => true,
                }
            };
            if finished {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn sync_external_cancellation(&self, task_id: &str, session_id: Option<&str>) {
        let keys: Vec<(String, String)> = {
            let sessions = self.lock();
            sessions
                .iter()
                .filter(|((task, session), live)| {
                    task == task_id
                        && session_id.is_none_or(|id| session == id)
                        && live
                            .record
                            .turns
                            .last()
                            .is_some_and(|turn| turn.state.is_active())
                })
                .map(|(key, _)| key.clone())
                .collect()
        };
        for key in keys {
            let Some(disk) = load_record(&self.inner.dir, &key.0, &key.1).ok().flatten() else {
                continue;
            };
            let Some(disk_turn) = disk.turns.last() else {
                continue;
            };
            if !matches!(disk_turn.state, TurnState::Cancelled | TurnState::Lost) {
                continue;
            }
            let mut sessions = self.lock();
            let Some(live) = sessions.get_mut(&key) else {
                continue;
            };
            let Some(turn) = live.record.turns.last_mut() else {
                continue;
            };
            if turn.index == disk_turn.index && turn.state.is_active() {
                turn.state = disk_turn.state;
                turn.reason = disk_turn.reason.clone();
                turn.finished_at = disk_turn
                    .finished_at
                    .clone()
                    .or_else(|| Some(now_rfc3339()));
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), LiveSession>> {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn persist(&self, key: &(String, String)) {
        let _ = self.persist_result(key);
    }

    fn persist_result(&self, key: &(String, String)) -> Result<(), DelegateError> {
        let _file_lock = acquire_session_lock(&self.inner.dir, &key.0, &key.1)?;
        persist_key_locked(&self.inner, key)
    }
}

struct TurnLaunch {
    inner: Arc<Inner>,
    key: (String, String),
    turn_index: u32,
    workspace: PathBuf,
    env_pass: Vec<String>,
    prompt: String,
    control: Arc<Control>,
    started: Instant,
}

impl TurnLaunch {
    fn run(self, sandbox: Option<&SandboxPolicy>) {
        let mut guard = FinishGuard {
            launch: &self,
            done: false,
        };
        if self.control.cancel.load(Ordering::Acquire)
            || is_task_cancelled(&self.inner.dir, &self.key.0)
        {
            self.finish(TurnState::Cancelled, None, None, true);
            guard.done = true;
            return;
        }
        let outcome = self.execute(sandbox);
        match outcome {
            Ok(()) => {}
            Err(err) => {
                self.finish(
                    TurnState::Failed,
                    Some(truncate_text(&err.to_string(), REASON_LIMIT)),
                    None,
                    true,
                );
            }
        }
        guard.done = true;
    }

    fn execute(&self, sandbox: Option<&SandboxPolicy>) -> anyhow::Result<()> {
        let (agent, model, native_id, new_session_id) = {
            let sessions = self.sessions();
            let live = sessions
                .get(&self.key)
                .context("session disappeared before the turn started")?;
            (
                live.record.agent,
                live.record.model.clone(),
                live.record.native_id.clone(),
                live.record.id.clone(),
            )
        };
        let spec = TurnSpec {
            workspace: &self.workspace,
            model: model.as_deref(),
            native_id: native_id.as_deref(),
            new_session_id: &new_session_id,
        };
        let argv = command_argv(&self.inner, agent, &spec);
        let Some((program, args)) = argv.split_first() else {
            anyhow::bail!("empty command");
        };
        let mut command = Command::new(program);
        command.env_clear();
        for name in &self.env_pass {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .args(args)
            .current_dir(&self.workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        if self.control.cancel.load(Ordering::Acquire)
            || is_task_cancelled(&self.inner.dir, &self.key.0)
        {
            self.finish(TurnState::Cancelled, None, None, true);
            return Ok(());
        }
        if let Some(policy) = sandbox {
            let workspace = Workspace::open(&self.workspace, AccessMode::ReadWrite)?;
            sandbox_command(&workspace, policy, &mut command)?;
        }
        let mut child = command.spawn().context("failed to start agent")?;
        let pid = child.id();
        let start_time = proc_start_time(pid);
        self.control.pid.store(pid, Ordering::Release);
        match self.record_process(pid, start_time) {
            Ok(true) => {
                self.control.signal_group(pid, TermSignal::Kill);
                let _ = child.kill();
                let _ = child.wait();
                self.finish(
                    TurnState::Cancelled,
                    self.control.signal_error(),
                    None,
                    true,
                );
                return Ok(());
            }
            Ok(false) => {}
            Err(err) => {
                self.control.signal_group(pid, TermSignal::Kill);
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        }
        if self.control.cancel.load(Ordering::Acquire)
            || is_task_cancelled(&self.inner.dir, &self.key.0)
        {
            self.control.cancel.store(true, Ordering::Release);
            self.control.request_term();
        }

        let stderr_tail = Arc::new(Mutex::new(Tail::new()));
        let stream = Arc::new(Mutex::new(StreamState::new(agent)));
        let mut readers = Vec::new();
        let stderr_pipe = child.stderr.take();
        if let Some(pipe) = stderr_pipe {
            let tail = Arc::clone(&stderr_tail);
            match spawn_worker("scv-call-delegate-stderr", move || read_stderr(pipe, &tail)) {
                Ok(handle) => readers.push(handle),
                Err(err) => {
                    return self.abort_spawn_failure(
                        &mut child,
                        anyhow::anyhow!("could not start stderr reader: {err}"),
                    );
                }
            }
        }
        let stdout_activity = Arc::new(ReaderActivity::default());
        let stdout_pipe = child.stdout.take();
        if let Some(pipe) = stdout_pipe {
            let stream = Arc::clone(&stream);
            let inner = Arc::clone(&self.inner);
            let key = self.key.clone();
            let turn_index = self.turn_index;
            let activity = Arc::clone(&stdout_activity);
            match spawn_worker("scv-call-delegate-stdout", move || {
                read_stdout(pipe, |line| {
                    activity.track(|| feed_line(&inner, &key, turn_index, &stream, line))
                })
            }) {
                Ok(handle) => readers.push(handle),
                Err(err) => {
                    return self.abort_spawn_failure(
                        &mut child,
                        anyhow::anyhow!("could not start stdout reader: {err}"),
                    );
                }
            }
        }
        let stdin_pipe = child.stdin.take();
        if let Some(mut stdin) = stdin_pipe {
            let prompt = self.prompt.clone();
            let spawned = spawn_worker("scv-call-delegate-stdin", move || {
                let _ = stdin.write_all(prompt.as_bytes());
            });
            if let Err(err) = spawned {
                return self.abort_spawn_failure(
                    &mut child,
                    anyhow::anyhow!("could not start stdin writer: {err}"),
                );
            }
        }

        let (status, timed_out) = self.wait_child(&mut child, pid)?;
        self.control.signal_group(pid, TermSignal::Kill);
        wait_readers(
            readers,
            &stdout_activity,
            DRAIN_LIMIT,
            DRAIN_HARD_LIMIT,
            || {
                self.control.cancel.load(Ordering::Acquire)
                    || self
                        .control
                        .signalled_at
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .is_some()
            },
        );
        let signalled = self
            .control
            .signalled_at
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_some();
        let (native_id, final_message, outcome) = {
            let stream = stream.lock().unwrap_or_else(|err| err.into_inner());
            (
                stream.native_id().map(str::to_string),
                stream.final_message().map(str::to_string),
                stream.outcome(status.success()),
            )
        };
        let stderr = {
            let tail = stderr_tail.lock().unwrap_or_else(|err| err.into_inner());
            String::from_utf8_lossy(&tail.bytes).into_owned()
        };
        let signal_error = self.control.signal_error();
        let (state, reason) = classify(
            timed_out,
            signalled,
            outcome,
            &stderr,
            signal_error.as_deref(),
        );
        if let Some(native_id) = native_id {
            self.note_native_id(&native_id);
        }
        self.finish(state, reason, final_message, true);
        Ok(())
    }

    fn abort_spawn_failure(&self, child: &mut Child, err: anyhow::Error) -> anyhow::Result<()> {
        self.control.signal_group(child.id(), TermSignal::Kill);
        let _ = child.kill();
        let _ = child.wait();
        match self.control.signal_error() {
            Some(signal_error) => Err(anyhow::anyhow!("{err}; {signal_error}")),
            None => Err(err),
        }
    }

    fn record_process(&self, pgid: u32, start_time: Option<u64>) -> anyhow::Result<bool> {
        let _file_lock = acquire_session_lock(&self.inner.dir, &self.key.0, &self.key.1)?;
        let disk = load_record(&self.inner.dir, &self.key.0, &self.key.1)?;
        let disk_cancelled = disk
            .as_ref()
            .and_then(|record| {
                record
                    .turns
                    .iter()
                    .find(|turn| turn.index == self.turn_index)
            })
            .is_some_and(|turn| {
                matches!(
                    turn.state,
                    TurnState::Cancelling | TurnState::Cancelled | TurnState::Lost
                )
            });
        if disk_cancelled
            || self.control.cancel.load(Ordering::Acquire)
            || is_task_cancelled(&self.inner.dir, &self.key.0)
        {
            self.control.recorded.store(true, Ordering::Release);
            return Ok(true);
        }
        {
            let mut sessions = self.sessions();
            if let Some(live) = sessions.get_mut(&self.key)
                && let Some(turn) = live
                    .record
                    .turns
                    .iter_mut()
                    .find(|turn| turn.index == self.turn_index)
            {
                turn.pgid = Some(pgid);
                turn.pgid_start_time = start_time;
            }
        }
        persist_key_locked(&self.inner, &self.key)?;
        self.control.recorded.store(true, Ordering::Release);
        Ok(false)
    }

    fn wait_child(
        &self,
        child: &mut Child,
        pid: u32,
    ) -> io::Result<(std::process::ExitStatus, bool)> {
        // Cancellation markers are polled at a slower cadence than the
        // child itself: the disk read and marker check must not run every
        // 10 ms, but they must run while the child is still alive.
        let mut marker_checked_at = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok((status, false));
            }
            if self.started.elapsed() >= TURN_LIMIT {
                self.control.signal_group(pid, TermSignal::Kill);
                let _ = child.kill();
                return Ok((child.wait()?, true));
            }
            if self.control.cancel.load(Ordering::Acquire) {
                self.control.request_term();
                if self.control.kill_if_grace_elapsed() {
                    let _ = child.kill();
                }
            } else if marker_checked_at.elapsed() >= MARKER_INTERVAL
                && self.external_cancel_observed()
            {
                // Another process cancelled the turn (disk Cancelled/Lost,
                // e.g. after an unverifiable group was given up on) or the
                // task marker appeared, without this owner's control flag.
                // Join the cancellation: TERM now, direct kill after the
                // usual grace. On platforms without process groups this is
                // the only path that still stops the child, since group
                // signals are no-ops there.
                marker_checked_at = Instant::now();
                self.control.cancel.store(true, Ordering::Release);
                self.control.request_term();
            } else if marker_checked_at.elapsed() >= MARKER_INTERVAL {
                marker_checked_at = Instant::now();
            }
            std::thread::sleep(POLL);
        }
    }

    /// Cancellation decided without this owner: the task marker file, or a
    /// disk `Cancelled`/`Lost` on this turn index written by an external
    /// `cancel_task_turns`. A torn or unreadable record reads as no news.
    fn external_cancel_observed(&self) -> bool {
        if is_task_cancelled(&self.inner.dir, &self.key.0) {
            return true;
        }
        match load_record(&self.inner.dir, &self.key.0, &self.key.1) {
            Ok(Some(record)) => record.turns.iter().any(|turn| {
                turn.index == self.turn_index
                    && matches!(turn.state, TurnState::Cancelled | TurnState::Lost)
            }),
            _ => false,
        }
    }

    fn note_native_id(&self, native_id: &str) {
        let changed = {
            let mut sessions = self.sessions();
            let Some(live) = sessions.get_mut(&self.key) else {
                return;
            };
            if live.record.native_id.as_deref() == Some(native_id) {
                false
            } else {
                live.record.native_id = Some(native_id.to_string());
                true
            }
        };
        if changed {
            let _ = persist_key(&self.inner, &self.key);
        }
    }

    fn finish(
        &self,
        state: TurnState,
        reason: Option<String>,
        final_message: Option<String>,
        clear_control: bool,
    ) {
        // Without the session file lock another process may own the disk
        // record, so neither read it nor write it: update only the
        // in-memory state, drop the control handle, and return.
        let _file_lock = match acquire_session_lock(&self.inner.dir, &self.key.0, &self.key.1) {
            Ok(lock) => Some(lock),
            Err(err) => {
                eprintln!(
                    "scv-call-delegate: failed to lock session {}/{}: {err}",
                    self.key.0, self.key.1
                );
                None
            }
        };
        // A read error is kept distinct from "no record yet": a corrupt or
        // otherwise unreadable session file must not be mistaken for a
        // fresh session and overwritten below.
        let (disk, writable) = match &_file_lock {
            Some(_) => match load_record(&self.inner.dir, &self.key.0, &self.key.1) {
                Ok(record) => (record, true),
                Err(err) => {
                    eprintln!(
                        "scv-call-delegate: failed to read session {}/{}: {err}",
                        self.key.0, self.key.1
                    );
                    (None, false)
                }
            },
            None => (None, false),
        };
        let mut state = state;
        let mut reason = reason;
        let mut sync_only = false;
        {
            let mut sessions = self.sessions();
            let Some(live) = sessions.get_mut(&self.key) else {
                return;
            };
            let disk_turn = disk.as_ref().and_then(|record| {
                record
                    .turns
                    .iter()
                    .find(|turn| turn.index == self.turn_index)
                    .cloned()
            });
            if let Some(disk_turn) = disk_turn {
                if matches!(disk_turn.state, TurnState::Cancelled | TurnState::Lost) {
                    if state == TurnState::Completed {
                        // The owner watched this child exit successfully.
                        // A `Cancelled`/`Lost` written while the process
                        // was already gone (signal never delivered) must
                        // not discard the observed success and its final
                        // message: force the memory turn (possibly already
                        // synced to the disk verdict by a concurrent read)
                        // back to `Completed` and persist it below.
                        if let Some(turn) = live
                            .record
                            .turns
                            .iter_mut()
                            .find(|turn| turn.index == self.turn_index)
                        {
                            turn.state = TurnState::Completed;
                            turn.reason = None;
                            turn.finished_at = Some(now_rfc3339());
                        }
                    } else {
                        if let Some(turn) = live
                            .record
                            .turns
                            .iter_mut()
                            .find(|turn| turn.index == self.turn_index)
                        {
                            turn.state = disk_turn.state;
                            turn.reason = disk_turn.reason;
                            turn.finished_at =
                                disk_turn.finished_at.or_else(|| Some(now_rfc3339()));
                        }
                        sync_only = true;
                    }
                } else if disk_turn.state == TurnState::Cancelling && state != TurnState::Completed
                {
                    state = TurnState::Cancelled;
                    reason = self.control.signal_error();
                }
            }
            if !sync_only {
                if let Some(turn) = live
                    .record
                    .turns
                    .iter_mut()
                    .find(|turn| turn.index == self.turn_index)
                    && (turn.state.is_active() || state == TurnState::Lost)
                {
                    turn.state = state;
                    turn.reason = reason;
                    turn.finished_at = Some(now_rfc3339());
                }
                if state == TurnState::Completed
                    && let Some(message) = final_message
                    && live
                        .record
                        .turns
                        .last()
                        .is_some_and(|turn| turn.index == self.turn_index)
                {
                    live.final_message = Some(truncate_text(&message, FINAL_LIMIT));
                }
            }
            if clear_control
                && live
                    .control
                    .as_ref()
                    .is_some_and(|control| Arc::ptr_eq(control, &self.control))
            {
                live.control = None;
            }
        }
        if writable
            && !sync_only
            && let Err(err) = persist_key_locked(&self.inner, &self.key)
        {
            eprintln!(
                "scv-call-delegate: failed to persist session {}/{}: {err}",
                self.key.0, self.key.1
            );
        }
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), LiveSession>> {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }
}

struct FinishGuard<'a> {
    launch: &'a TurnLaunch,
    done: bool,
}

impl Drop for FinishGuard<'_> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let pid = self.launch.control.pid.load(Ordering::Acquire);
        if pid != 0 {
            signal_group(pid, TermSignal::Kill);
        }
        self.launch.finish(
            TurnState::Failed,
            Some("turn thread stopped".into()),
            None,
            true,
        );
    }
}

fn feed_line(
    inner: &Inner,
    key: &(String, String),
    turn_index: u32,
    stream: &Mutex<StreamState>,
    line: &str,
) {
    let active = {
        let sessions = inner.sessions.lock().unwrap_or_else(|err| err.into_inner());
        sessions.get(key).is_some_and(|live| {
            live.record
                .turns
                .iter()
                .find(|turn| turn.index == turn_index)
                .is_some_and(|turn| turn.state.is_active())
        })
    };
    if !active {
        return;
    }
    let produced = {
        let mut stream = stream.lock().unwrap_or_else(|err| err.into_inner());
        let produced = stream.feed_line(line);
        let native_id = stream.native_id().map(str::to_string);
        (produced, native_id)
    };
    let (produced, native_id) = produced;
    let persist = {
        let mut sessions = inner.sessions.lock().unwrap_or_else(|err| err.into_inner());
        let Some(live) = sessions.get_mut(key) else {
            return;
        };
        if !live
            .record
            .turns
            .iter()
            .find(|turn| turn.index == turn_index)
            .is_some_and(|turn| turn.state.is_active())
        {
            return;
        }
        for event in produced {
            live.events.push(event);
        }
        match native_id {
            Some(id) if live.record.native_id.as_deref() != Some(id.as_str()) => {
                live.record.native_id = Some(id);
                true
            }
            _ => false,
        }
    };
    if persist {
        let _ = persist_key(inner, key);
    }
}

fn classify(
    timed_out: bool,
    signalled: bool,
    outcome: Result<(), String>,
    stderr: &str,
    signal_error: Option<&str>,
) -> (TurnState, Option<String>) {
    if timed_out {
        let reason = match signal_error {
            Some(error) => format!("time limit; {error}"),
            None => "time limit".into(),
        };
        return (
            TurnState::Failed,
            Some(truncate_text(&reason, REASON_LIMIT)),
        );
    }
    match outcome {
        Ok(()) => (TurnState::Completed, None),
        Err(_) if signalled => (TurnState::Cancelled, signal_error.map(str::to_string)),
        Err(reason) => {
            let reason = match signal_error {
                Some(error) => format!("{}; {error}", failure_reason(&reason, stderr)),
                None => failure_reason(&reason, stderr),
            };
            (
                TurnState::Failed,
                Some(truncate_text(&reason, REASON_LIMIT)),
            )
        }
    }
}

fn failure_reason(outcome: &str, stderr: &str) -> String {
    let reason = match (outcome.is_empty(), stderr.is_empty()) {
        (true, true) => "agent failed".to_string(),
        (false, true) => outcome.to_string(),
        (true, false) => stderr.to_string(),
        (false, false) => format!("{outcome}\n{stderr}"),
    };
    truncate_text(&reason, REASON_LIMIT)
}

fn command_argv(inner: &Inner, kind: AgentKind, spec: &TurnSpec) -> Vec<String> {
    let mut argv = argv(kind, spec);
    let overrides = inner
        .overrides
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let Some(prefix) = overrides.iter().find(|(agent, _)| *agent == kind) else {
        return argv;
    };
    let rest = if argv.is_empty() {
        Vec::new()
    } else {
        argv.split_off(1)
    };
    let mut command = prefix.1.clone();
    command.extend(rest);
    command
}

struct SessionFileLock {
    _file: fs::File,
    _process: std::sync::MutexGuard<'static, ()>,
}

fn acquire_session_lock(
    dir: &Path,
    task_id: &str,
    session_id: &str,
) -> Result<SessionFileLock, DelegateError> {
    check_id(task_id)?;
    check_id(session_id)?;
    let process = RECORD_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let task_dir = dir.join(task_id);
    ensure_private_dir(&task_dir).context("create task delegations directory")?;
    let lock_path = task_dir.join(format!("{session_id}.lock"));
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(&lock_path)
        .with_context(|| format!("open session lock {}", lock_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod session lock {}", lock_path.display()))?;
    }
    file.lock()
        .with_context(|| format!("lock session {}", lock_path.display()))?;
    Ok(SessionFileLock {
        _file: file,
        _process: process,
    })
}

fn task_cancelled_path(dir: &Path, task_id: &str) -> PathBuf {
    dir.join(task_id).join("cancelled")
}

fn is_task_cancelled(dir: &Path, task_id: &str) -> bool {
    valid_id(task_id) && task_cancelled_path(dir, task_id).exists()
}

fn write_task_cancelled_marker(dir: &Path, task_id: &str) -> anyhow::Result<()> {
    let task_dir = dir.join(task_id);
    ensure_private_dir(&task_dir).context("create task delegations directory")?;
    let target = task_cancelled_path(dir, task_id);
    if target.exists() {
        return Ok(());
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    let temp = task_dir.join(format!(".cancelled.{}.{serial}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .with_context(|| format!("create cancel marker {}", temp.display()))?;
    let result = (|| -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(format!("{}\n", now_rfc3339()).as_bytes())?;
        file.sync_all()
    })();
    drop(file);
    if let Err(err) = result {
        let _ = fs::remove_file(&temp);
        return Err(err.into());
    }
    if let Err(err) = fs::rename(&temp, &target) {
        let _ = fs::remove_file(&temp);
        return Err(err.into());
    }
    Ok(())
}

fn persist_key(inner: &Inner, key: &(String, String)) -> Result<(), DelegateError> {
    let _file_lock = acquire_session_lock(&inner.dir, &key.0, &key.1)?;
    persist_key_locked(inner, key)
}

/// Merges an in-memory session record over the disk record before saving.
///
/// Another process (an external [`cancel_task_turns`]) may have advanced a
/// turn since this process loaded the session. A disk terminal turn state
/// (completed, failed, cancelled, lost) wins over an in-memory active
/// state, and a disk `Cancelling` wins over in-memory `Running`. One
/// exception, mirroring `TurnLaunch::finish`: an owner-observed
/// `Completed` beats a disk `Cancelled`/`Lost`, because cancellation only
/// overwrites success when it actually signalled a live process.
/// Everything else — normal progress made by this process, the learned
/// native id — comes from memory. Turns the disk knows but memory does not
/// are preserved, never dropped.
fn merge_record_for_persist(memory: &SessionRecord, disk: Option<&SessionRecord>) -> SessionRecord {
    let Some(disk) = disk else {
        return memory.clone();
    };
    let mut merged = memory.clone();
    if merged.native_id.is_none() {
        merged.native_id = disk
            .native_id
            .as_deref()
            .filter(|id| valid_native_id(id))
            .map(str::to_owned);
    }
    for disk_turn in &disk.turns {
        match merged
            .turns
            .iter_mut()
            .find(|turn| turn.index == disk_turn.index)
        {
            Some(turn) => {
                let memory_completed_wins = turn.state == TurnState::Completed
                    && matches!(disk_turn.state, TurnState::Cancelled | TurnState::Lost);
                let disk_wins = !memory_completed_wins
                    && (!disk_turn.state.is_active()
                        || (disk_turn.state == TurnState::Cancelling
                            && turn.state == TurnState::Running));
                if disk_wins && disk_turn.state != turn.state {
                    turn.state = disk_turn.state;
                    turn.reason = disk_turn.reason.clone();
                    turn.finished_at = disk_turn.finished_at.clone();
                }
            }
            None => {
                merged.turns.push(disk_turn.clone());
            }
        }
    }
    merged.turns.sort_by_key(|turn| turn.index);
    merged
}

fn persist_key_locked(inner: &Inner, key: &(String, String)) -> Result<(), DelegateError> {
    let _io = inner.io.lock().unwrap_or_else(|err| err.into_inner());
    let Some(memory) = inner
        .sessions
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .get(key)
        .map(|live| live.record.clone())
    else {
        return Ok(());
    };
    // Callers usually hold the session file lock (persist_key and
    // persist_result do); without it this read-modify-write still races,
    // but merging keeps a stale in-memory record from silently reverting
    // another process's terminal turn state. A read error is propagated,
    // never swallowed: `begin_turn` rolls the unrecorded turn back on it,
    // and an unreadable disk record must not be overwritten blindly.
    // Only the fire-and-forget `persist` wrapper ignores the result.
    let disk = match load_record(&inner.dir, &key.0, &key.1) {
        Ok(record) => record,
        Err(err) => {
            return Err(DelegateError::Other(anyhow::anyhow!(
                "failed to read session {}/{} before persist: {err}",
                key.0,
                key.1
            )));
        }
    };
    let merged = merge_record_for_persist(&memory, disk.as_ref());
    save_record(&inner.dir, &merged)?;
    Ok(())
}

fn discard_invalid_native_id(record: &mut SessionRecord) -> bool {
    if record
        .native_id
        .as_deref()
        .is_some_and(|id| !valid_native_id(id))
    {
        record.native_id = None;
        true
    } else {
        false
    }
}

fn clear_stored_native_id(
    dir: &Path,
    task_id: &str,
    session_id: &str,
) -> Result<bool, DelegateError> {
    let _lock = acquire_session_lock(dir, task_id, session_id)?;
    let Some(mut record) = load_record(dir, task_id, session_id).context("reload session")? else {
        return Ok(false);
    };
    if !discard_invalid_native_id(&mut record) {
        return Ok(false);
    }
    record.task_id = task_id.to_owned();
    record.id = session_id.to_owned();
    save_record(dir, &record)?;
    Ok(true)
}

fn load_record(dir: &Path, task_id: &str, session_id: &str) -> io::Result<Option<SessionRecord>> {
    let path = record_path(dir, task_id, session_id);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let record = serde_json::from_slice(&bytes)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
    Ok(Some(record))
}

fn read_cancel_record(
    dir: &Path,
    task_id: &str,
    session_id: &str,
) -> anyhow::Result<SessionRecord> {
    let path = record_path(dir, task_id, session_id);
    let bytes = fs::read(&path).with_context(|| format!("read session {}", path.display()))?;
    let mut record: SessionRecord = serde_json::from_slice(&bytes)
        .with_context(|| format!("corrupt session {}", path.display()))?;
    record.task_id = task_id.to_string();
    record.id = session_id.to_string();
    Ok(record)
}

fn mark_turn_lost_on_disk(
    dir: &Path,
    task_id: &str,
    session_id: &str,
    turn_index: u32,
    reason: &str,
) -> anyhow::Result<bool> {
    let _file_lock = acquire_session_lock(dir, task_id, session_id)?;
    let mut record = read_cancel_record(dir, task_id, session_id)?;
    let Some(turn) = record
        .turns
        .iter_mut()
        .find(|turn| turn.index == turn_index && turn.state.is_active())
    else {
        return Ok(false);
    };
    turn.state = TurnState::Lost;
    turn.reason = Some(truncate_text(reason, REASON_LIMIT));
    if turn.finished_at.is_none() {
        turn.finished_at = Some(now_rfc3339());
    }
    save_record(dir, &record)?;
    Ok(true)
}

fn mark_turn_cancelling_on_disk(
    dir: &Path,
    task_id: &str,
    session_id: &str,
    turn_index: u32,
) -> anyhow::Result<bool> {
    let _file_lock = acquire_session_lock(dir, task_id, session_id)?;
    let mut record = read_cancel_record(dir, task_id, session_id)?;
    let Some(turn) = record
        .turns
        .iter_mut()
        .find(|turn| turn.index == turn_index)
    else {
        return Ok(false);
    };
    if !turn.state.is_active() {
        return Ok(false);
    }
    if turn.state != TurnState::Cancelling {
        turn.state = TurnState::Cancelling;
        save_record(dir, &record)?;
    }
    Ok(true)
}

fn mark_turn_cancelled_on_disk(
    dir: &Path,
    task_id: &str,
    session_id: &str,
    turn_index: u32,
) -> anyhow::Result<bool> {
    let _file_lock = acquire_session_lock(dir, task_id, session_id)?;
    let mut record = read_cancel_record(dir, task_id, session_id)?;
    let Some(turn) = record
        .turns
        .iter_mut()
        .find(|turn| turn.index == turn_index)
    else {
        return Ok(false);
    };
    match turn.state {
        TurnState::Cancelled => {
            if turn.finished_at.is_none() {
                turn.finished_at = Some(now_rfc3339());
                save_record(dir, &record)?;
            }
            Ok(true)
        }
        TurnState::Running | TurnState::Cancelling => {
            turn.state = TurnState::Cancelled;
            turn.reason = None;
            turn.finished_at = Some(now_rfc3339());
            save_record(dir, &record)?;
            Ok(true)
        }
        TurnState::Completed | TurnState::Failed | TurnState::Lost => Ok(false),
    }
}

/// Outcome of [`cancel_task_turns`]: turns stopped by signal vs turns
/// that could not be verified and were marked `Lost` on disk instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CancelTurnsOutcome {
    pub stopped: usize,
    pub unverified: usize,
}

fn cancel_session_turns(
    dir: &Path,
    task_id: &str,
    session_id: &str,
) -> anyhow::Result<(usize, usize, bool)> {
    let record = {
        let _file_lock = acquire_session_lock(dir, task_id, session_id)?;
        read_cancel_record(dir, task_id, session_id)?
    };
    let active: Vec<(u32, Option<u32>, Option<u64>)> = record
        .turns
        .iter()
        .filter(|turn| turn.state.is_active())
        .map(|turn| (turn.index, turn.pgid, turn.pgid_start_time))
        .collect();
    if active.is_empty() {
        return Ok((0, 0, false));
    }
    let mut stopped = 0usize;
    let mut unverified = 0usize;
    for (turn_index, mut pgid, mut start_time) in active {
        if pgid.is_none() {
            // A thread mid-spawn will observe the cancelled marker on spawn or record_process;
            // give it a brief moment before marking Lost.
            std::thread::sleep(POLL);
            let refreshed = {
                let _file_lock = acquire_session_lock(dir, task_id, session_id)?;
                read_cancel_record(dir, task_id, session_id)?
            };
            let Some(turn) = refreshed.turns.iter().find(|turn| turn.index == turn_index) else {
                continue;
            };
            if !turn.state.is_active() {
                continue;
            }
            pgid = turn.pgid;
            start_time = turn.pgid_start_time;
        }
        let verified = match (pgid, start_time) {
            (Some(pgid), Some(start_time)) if process_group_leader_matches(pgid, start_time) => {
                Some((pgid, start_time))
            }
            _ => None,
        };
        let Some((pgid, start_time)) = verified else {
            #[cfg(unix)]
            if pgid.is_some_and(process_group_gone) {
                if mark_turn_cancelled_on_disk(dir, task_id, session_id, turn_index)? {
                    stopped += 1;
                }
                continue;
            }
            if mark_turn_lost_on_disk(
                dir,
                task_id,
                session_id,
                turn_index,
                "process group could not be verified",
            )? {
                unverified += 1;
            }
            continue;
        };
        if !mark_turn_cancelling_on_disk(dir, task_id, session_id, turn_index)? {
            continue;
        }
        if !process_group_leader_matches(pgid, start_time) {
            if mark_turn_lost_on_disk(
                dir,
                task_id,
                session_id,
                turn_index,
                "process exited or recycled before signal",
            )? {
                unverified += 1;
            }
            continue;
        }
        if let Err(err) = signal_group_checked(pgid, TermSignal::Term) {
            if mark_turn_lost_on_disk(
                dir,
                task_id,
                session_id,
                turn_index,
                &format!("SIGTERM failed: {err}"),
            )? {
                unverified += 1;
            }
            continue;
        }
        let deadline = Instant::now() + CANCEL_GRACE;
        while !process_group_gone(pgid) && Instant::now() < deadline {
            let remain = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remain.min(POLL));
        }
        if !process_group_gone(pgid) {
            if let Err(err) = signal_group_checked(pgid, TermSignal::Kill) {
                if mark_turn_lost_on_disk(
                    dir,
                    task_id,
                    session_id,
                    turn_index,
                    &format!("SIGKILL failed: {err}"),
                )? {
                    unverified += 1;
                }
                continue;
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while !process_group_gone(pgid) && Instant::now() < deadline {
                std::thread::sleep(POLL);
            }
        }
        if !process_group_gone(pgid) {
            if mark_turn_lost_on_disk(
                dir,
                task_id,
                session_id,
                turn_index,
                "process group did not exit after SIGKILL",
            )? {
                unverified += 1;
            }
            continue;
        }
        if mark_turn_cancelled_on_disk(dir, task_id, session_id, turn_index)? {
            stopped += 1;
        }
    }
    Ok((stopped, unverified, true))
}

pub fn cancel_task_turns(state_dir: &Path, task_id: &str) -> anyhow::Result<CancelTurnsOutcome> {
    const MAX_CANCEL_PASSES: usize = 8;

    if !valid_id(task_id) {
        anyhow::bail!("invalid id");
    }
    let dir = state_dir.join("delegations");
    write_task_cancelled_marker(&dir, task_id)?;
    let task_dir = dir.join(task_id);
    let mut stopped = 0usize;
    let mut unverified = 0usize;
    let mut errors = Vec::new();
    let mut failed_sessions = HashSet::new();

    for _pass in 0..MAX_CANCEL_PASSES {
        let mut sessions = Vec::new();
        for path in read_dir_optional(&task_dir)
            .with_context(|| format!("read task delegations {}", task_dir.display()))?
        {
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(session_id) = name.strip_suffix(".json") else {
                continue;
            };
            if valid_id(session_id) {
                sessions.push(session_id.to_string());
            }
        }
        sessions.sort();
        let mut found_active = false;
        for session_id in sessions {
            if failed_sessions.contains(&session_id) {
                continue;
            }
            match cancel_session_turns(&dir, task_id, &session_id) {
                Ok((session_stopped, session_unverified, had_active)) => {
                    stopped += session_stopped;
                    unverified += session_unverified;
                    if had_active {
                        found_active = true;
                    }
                }
                Err(err) => {
                    errors.push(format!("session {session_id}: {err:#}"));
                    failed_sessions.insert(session_id);
                }
            }
        }
        if !found_active {
            break;
        }
    }
    if errors.is_empty() {
        Ok(CancelTurnsOutcome {
            stopped,
            unverified,
        })
    } else {
        anyhow::bail!(
            "failed to cancel some delegated sessions: {}",
            errors.join("; ")
        )
    }
}

pub(crate) fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes
            .iter()
            .all(|byte| matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

fn check_id(id: &str) -> Result<(), DelegateError> {
    if valid_id(id) {
        Ok(())
    } else {
        Err(DelegateError::Other(anyhow::anyhow!("invalid id")))
    }
}

/// Every stored session id passed `valid_id`, so a malformed one names no
/// session: report `UnknownSession` (a caller error), not an internal error.
fn check_session_id(id: &str) -> Result<(), DelegateError> {
    if valid_id(id) {
        Ok(())
    } else {
        Err(DelegateError::UnknownSession)
    }
}

fn check_input(text: &str) -> Result<(), DelegateError> {
    if text.len() > INPUT_LIMIT {
        Err(DelegateError::TooLarge)
    } else {
        Ok(())
    }
}

/// Best-effort cleanup of orphaned agent groups at startup. A turn left
/// active by a dead server keeps its recorded pgid/start_time; when that
/// group still matches, terminate it before the turn is marked `Lost` so
/// it cannot keep mutating the workspace unsupervised. Only verified
/// groups are touched: an unverifiable record (missing start time, or a
/// platform without leader matching) is left for `Lost` marking, never
/// signalled by pid alone, so a recycled pid is never killed.
fn terminate_orphan_groups(record: &SessionRecord) {
    let orphans: Vec<(u32, u64)> = record
        .turns
        .iter()
        .filter(|turn| turn.state.is_active())
        .filter_map(|turn| match (turn.pgid, turn.pgid_start_time) {
            (Some(pgid), Some(start_time)) => Some((pgid, start_time)),
            _ => None,
        })
        .collect();
    for (pgid, start_time) in orphans {
        if !process_group_leader_matches(pgid, start_time) {
            continue;
        }
        signal_group(pgid, TermSignal::Term);
        let deadline = Instant::now() + Duration::from_secs(1);
        while !process_group_gone(pgid) && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
        if !process_group_gone(pgid) {
            signal_group(pgid, TermSignal::Kill);
            let deadline = Instant::now() + Duration::from_secs(2);
            while !process_group_gone(pgid) && Instant::now() < deadline {
                std::thread::sleep(POLL);
            }
        }
        if !process_group_gone(pgid) {
            eprintln!("scv-call-delegate: orphan process group {pgid} would not die");
        }
    }
}

fn mark_lost(record: &mut SessionRecord) -> bool {
    let mut changed = false;
    for turn in &mut record.turns {
        if turn.state.is_active() {
            turn.state = TurnState::Lost;
            if turn.reason.is_none() {
                turn.reason = Some("lost".into());
            }
            if turn.finished_at.is_none() {
                turn.finished_at = Some(now_rfc3339());
            }
            changed = true;
        }
    }
    changed
}

pub(crate) fn save_record(dir: &Path, record: &SessionRecord) -> Result<(), DelegateError> {
    check_id(&record.task_id)?;
    check_id(&record.id)?;
    ensure_private_dir(dir).context("create delegations directory")?;
    let path = record_path(dir, &record.task_id, &record.id);
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent).context("create task delegations directory")?;
    }
    let bytes = serde_json::to_vec_pretty(record).context("serialize session")?;
    atomic_write(&path, &bytes).context("write session")?;
    Ok(())
}

fn any_running_on_disk(dir: &Path, task_id: &str, own: &HashMap<String, u32>) -> bool {
    if check_id(task_id).is_err() {
        return false;
    }
    let Ok(paths) = read_dir_optional(&dir.join(task_id)) else {
        return false;
    };
    paths.iter().any(|path| {
        let Some(session_id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|session_id| valid_id(session_id))
        else {
            return false;
        };
        let Some(record) = load_record(dir, task_id, session_id).ok().flatten() else {
            return false;
        };
        let Some(last) = record.turns.last() else {
            return false;
        };
        last.state.is_active() && own.get(session_id).is_none_or(|known| last.index > *known)
    })
}

pub(crate) fn record_path(dir: &Path, task_id: &str, session_id: &str) -> PathBuf {
    dir.join(task_id).join(format!("{session_id}.json"))
}

fn read_dir_optional(path: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::read_dir(path) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect(),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("target path has no parent"))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("target path has no file name"))?;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..8 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(".{name}.{}.{n}.tmp", std::process::id()));
        match create_private_new_file(&temp_path) {
            Ok(mut file) => {
                let write_result = file.write_all(data).and_then(|()| file.sync_all());
                drop(file);
                if let Err(err) = write_result {
                    let _ = fs::remove_file(&temp_path);
                    return Err(err);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600));
                }
                if let Err(err) = fs::rename(&temp_path, path) {
                    let _ = fs::remove_file(&temp_path);
                    return Err(err);
                }
                return Ok(());
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        "could not create a unique temporary file",
    ))
}

fn create_private_new_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

struct Tail {
    bytes: Vec<u8>,
}

impl Tail {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(STDERR_LIMIT),
        }
    }

    fn push(&mut self, data: &[u8]) {
        if data.len() >= STDERR_LIMIT {
            self.bytes.clear();
            self.bytes
                .extend_from_slice(&data[data.len() - STDERR_LIMIT..]);
            return;
        }
        let total = self.bytes.len() + data.len();
        if total > STDERR_LIMIT {
            let drop = total - STDERR_LIMIT;
            self.bytes.drain(..drop);
        }
        self.bytes.extend_from_slice(data);
    }
}

fn read_stderr(mut pipe: impl Read, tail: &Mutex<Tail>) {
    let mut buffer = [0u8; 8192];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                tail.lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .push(&buffer[..n]);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn read_stdout(mut pipe: impl Read, mut on_line: impl FnMut(&str)) {
    let mut pending = Vec::new();
    let mut discarding = false;
    let mut buffer = [0u8; 8192];
    loop {
        let count = match pipe.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let mut chunk = &buffer[..count];
        while !chunk.is_empty() {
            if discarding {
                let Some(pos) = chunk.iter().position(|byte| *byte == b'\n') else {
                    break;
                };
                discarding = false;
                chunk = &chunk[pos + 1..];
                continue;
            }
            if let Some(pos) = chunk.iter().position(|byte| *byte == b'\n') {
                if pending.len().saturating_add(pos) > LINE_LIMIT {
                    pending.clear();
                    on_line(OVERSIZED_LINE_INFO);
                    chunk = &chunk[pos + 1..];
                    continue;
                }
                pending.extend_from_slice(&chunk[..pos]);
                chunk = &chunk[pos + 1..];
                if pending.last() == Some(&b'\r') {
                    pending.pop();
                }
                emit_line(&pending, &mut on_line);
                pending.clear();
                continue;
            }
            if pending.len().saturating_add(chunk.len()) > LINE_LIMIT {
                pending.clear();
                discarding = true;
                on_line(OVERSIZED_LINE_INFO);
            } else {
                pending.extend_from_slice(chunk);
            }
            break;
        }
    }
    if !discarding && !pending.is_empty() {
        emit_line(&pending, &mut on_line);
    }
}

fn emit_line(line: &[u8], on_line: &mut impl FnMut(&str)) {
    let text = String::from_utf8_lossy(line);
    on_line(&text);
}

/// Progress of an output reader, so draining can tell a reader that is
/// still handling lines (waiting on the session lock or a slow persist)
/// from one blocked in `read` on a pipe nobody will close.
#[derive(Default)]
struct ReaderActivity {
    busy: AtomicBool,
    lines: AtomicU64,
}

impl ReaderActivity {
    fn track<T>(&self, handle: impl FnOnce() -> T) -> T {
        self.busy.store(true, Ordering::Release);
        let out = handle();
        self.lines.fetch_add(1, Ordering::AcqRel);
        self.busy.store(false, Ordering::Release);
        out
    }
}

/// Joins the readers once the child has exited. A reader is abandoned only
/// after `idle_limit` with no line handled and none in progress, or at
/// `hard_limit` overall. A fixed short deadline used to cut off a reader
/// that was merely slow to persist, dropping the final `result` frame and
/// failing a successful turn with "no success event".
///
/// Once `stopping` reports true (the turn was cancelled or timed out, so no
/// result frame can rescue it) reader activity no longer extends the wait:
/// readers are abandoned `idle_limit` after draining began, as before the
/// idle-reset change, so an escaped descendant that keeps writing lines
/// cannot hold a cancelled turn in Cancelling (and submit_result in
/// delegation_running) until `hard_limit`.
fn wait_readers(
    handles: Vec<JoinHandle<()>>,
    activity: &ReaderActivity,
    idle_limit: Duration,
    hard_limit: Duration,
    stopping: impl Fn() -> bool,
) {
    let start = Instant::now();
    let mut idle_deadline = start + idle_limit;
    let mut seen = activity.lines.load(Ordering::Acquire);
    for handle in handles {
        loop {
            if handle.is_finished() {
                let _ = handle.join();
                break;
            }
            let now = Instant::now();
            let lines = activity.lines.load(Ordering::Acquire);
            if activity.busy.load(Ordering::Acquire) || lines != seen {
                seen = lines;
                idle_deadline = now + idle_limit;
            }
            if now >= idle_deadline
                || now.duration_since(start) >= hard_limit
                || (now.duration_since(start) >= idle_limit && stopping())
            {
                break;
            }
            std::thread::sleep(POLL);
        }
    }
}

#[derive(Clone, Copy)]
enum TermSignal {
    Term,
    Kill,
}

impl TermSignal {
    fn name(self) -> &'static str {
        match self {
            TermSignal::Term => "SIGTERM",
            TermSignal::Kill => "SIGKILL",
        }
    }
}

#[cfg(unix)]
fn signal_group(pid: u32, signal: TermSignal) {
    let _ = signal_group_checked(pid, signal);
}

#[cfg(not(unix))]
fn signal_group(_pid: u32, _signal: TermSignal) {}

#[cfg(unix)]
fn signal_group_checked(pgid: u32, signal: TermSignal) -> Result<(), nix::errno::Errno> {
    use nix::{
        errno::Errno,
        sys::signal::{Signal, killpg},
        unistd::Pid,
    };
    let signal = match signal {
        TermSignal::Term => Signal::SIGTERM,
        TermSignal::Kill => Signal::SIGKILL,
    };
    match killpg(Pid::from_raw(pgid as i32), signal) {
        Ok(()) | Err(Errno::ESRCH) => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(not(unix))]
fn signal_group_checked(_pgid: u32, _signal: TermSignal) -> Result<(), String> {
    Ok(())
}

#[cfg(unix)]
fn process_group_gone(pgid: u32) -> bool {
    use nix::{errno::Errno, sys::signal::killpg, unistd::Pid};
    matches!(killpg(Pid::from_raw(pgid as i32), None), Err(Errno::ESRCH))
}

#[cfg(not(unix))]
fn process_group_gone(_pgid: u32) -> bool {
    true
}

#[cfg(target_os = "linux")]
struct ProcStat {
    state: u8,
    pgrp: u32,
    start_time: u64,
}

#[cfg(target_os = "linux")]
fn read_proc_stat(pid: u32) -> Option<ProcStat> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = text.rsplit_once(')')?.1.trim_start();
    let fields: Vec<&str> = rest.split_whitespace().collect();
    if fields.len() <= 19 {
        return None;
    }
    Some(ProcStat {
        state: *fields[0].as_bytes().first()?,
        pgrp: fields[2].parse().ok()?,
        start_time: fields[19].parse().ok()?,
    })
}

#[cfg(target_os = "linux")]
fn proc_start_time(pid: u32) -> Option<u64> {
    read_proc_stat(pid).map(|stat| stat.start_time)
}

#[cfg(not(target_os = "linux"))]
fn proc_start_time(_pid: u32) -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn process_group_leader_matches(pgid: u32, start_time: u64) -> bool {
    read_proc_stat(pgid).is_some_and(|stat| {
        stat.pgrp == pgid
            && stat.start_time == start_time
            && stat.state != b'Z'
            && stat.state != b'X'
    })
}

#[cfg(not(target_os = "linux"))]
fn process_group_leader_matches(_pgid: u32, _start_time: u64) -> bool {
    false
}

fn truncate_text(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn now_rfc3339() -> String {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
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

#[cfg(test)]
#[path = "runner_tests.rs"]
mod tests;
