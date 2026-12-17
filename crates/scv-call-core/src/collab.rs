//! Asynchronous collaboration: task attempts, messages, read admissions and
//! wake intents. Store methods use the existing [`StoreError`] variants.

use std::collections::BTreeSet;
use std::path::Component;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::{
    ArchivedAttempt, FileStore, LeasedWake, StoredRead, StoredReceipt, Task, TaskResult, TaskState,
    now_rfc3339, sha256_hex,
};

/// Convenience alias from the frozen interface: `S<T> = Result<T, StoreError>`.
pub type S<T> = Result<T, super::StoreError>;

pub const SCHEMA_VERSION: u32 = 2;
pub const MAX_ATTEMPTS: usize = 16;
pub const MAX_MESSAGES_PER_ATTEMPT: usize = 256;
/// Work admissions stop one short of the cap so a reply always fits.
pub const MAX_WORK_ADMISSIONS: usize = MAX_MESSAGES_PER_ATTEMPT - 1;
pub const MAX_PATHS_PER_ATTEMPT: usize = 4096;
pub const MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;
/// Admission ceiling: work stops here so the terminal write always fits.
///
/// A finish stores the result once in the parent record and keeps only a
/// lightweight snapshot for replay. Stopping admissions at half the cap
/// leaves room for pretty-printing, history and the receipt envelope, so
/// the remote worker's result is never lost to a full record: a refused
/// post/read/owner note is retryable, a refused finish is not. Cancel/fail
/// go through the ungated terminal write in `transition`, so they always
/// fit, even on legacy records already past the cap.
pub const MAX_ADMISSION_BYTES: usize = (MAX_RECORD_BYTES - MAX_SUBMISSION_BYTES - 65536) / 2;
pub const MAX_MESSAGE_BYTES: usize = 4096;
pub const MAX_SUMMARY_BYTES: usize = 16 * 1024;
pub const MAX_FINDINGS: usize = 64;
pub const MAX_ARRAY_ITEMS: usize = 32;
pub const MAX_NESTED_BYTES: usize = 2048;
pub const MAX_KIND_BYTES: usize = 64;
pub const MAX_PATH_BYTES: usize = 1024;
pub const MAX_SUBMISSION_BYTES: usize = 128 * 1024;
pub const MAX_REQUEST_ID_BYTES: usize = 64;
pub const MAX_PAGE_MESSAGES: usize = 32;
pub const MAX_LISTING_PAGE: usize = 20;
pub const MAX_SLOTS_PER_ASSISTANT: u8 = 2;
pub const WAKE_LEASE_EXPIRY_SECS: u64 = 120;

// ---- frozen domain types ----

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    pub id: String,
    pub epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Message {
    pub seq: u64,
    pub epoch: u64,
    pub actor: String,
    pub kind: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<u64>,
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub messages: Vec<Message>,
    pub next_seq: u64,
    pub more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub task_id: String,
    pub state: TaskState,
    pub claimable: bool,
    pub has_owner_update: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    pub items: Vec<Item>,
    pub next_cursor: Option<String>,
    pub capacity: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    pub file: String,
    pub line: u32,
    pub kind: String,
    pub expected: String,
    pub observed: String,
    pub evidence: String,
    pub confidence: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Extras {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings: Option<Vec<Finding>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_actions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncertainties: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub needs_reply: bool,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Send(String),
    Reply(u64, String),
    Resume(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerCmd {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub action: Action,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub id: String,
    pub epoch: u64,
    pub state: TaskState,
    pub seq: u64,
    pub wake: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    pub path: String,
    pub source: String,
    #[serde(default)]
    pub digest: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub varied: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reads {
    pub stamps: Vec<Stamp>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    pub key: Key,
    pub seq: u64,
    pub assistant: String,
}

// ---- validation helpers ----

fn invalid(reason: impl Into<String>) -> super::StoreError {
    super::StoreError::Invalid(reason.into())
}

fn forbidden(reason: impl Into<String>) -> super::StoreError {
    super::StoreError::Forbidden(reason.into())
}

fn valid_request_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=MAX_REQUEST_ID_BYTES).contains(&bytes.len())
        && bytes.iter().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'~')
        })
}

fn check_request_id(request_id: Option<&str>) -> Result<(), super::StoreError> {
    if let Some(id) = request_id
        && !valid_request_id(id)
    {
        return Err(invalid("invalid request_id: 1-64 ASCII identifier bytes"));
    }
    Ok(())
}

fn valid_relative_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if path.is_empty() || bytes.len() > MAX_PATH_BYTES {
        return false;
    }
    let mut has_normal = false;
    for component in std::path::Path::new(path).components() {
        match component {
            Component::Normal(_) => has_normal = true,
            _ => return false,
        }
    }
    has_normal
}

fn check_message_text(text: &str) -> Result<(), super::StoreError> {
    if text.len() > MAX_MESSAGE_BYTES {
        return Err(invalid("limit_exceeded: message too large"));
    }
    Ok(())
}

fn check_nested_text(text: &str, what: &str) -> Result<(), super::StoreError> {
    if text.len() > MAX_NESTED_BYTES {
        return Err(invalid(format!("limit_exceeded: {what} too large")));
    }
    Ok(())
}

fn check_digest(digest: &Option<String>) -> Result<(), super::StoreError> {
    if let Some(digest) = digest {
        let bytes = digest.as_bytes();
        if bytes.len() != 64
            || !bytes
                .iter()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(invalid("invalid digest: lowercase SHA-256 hex or null"));
        }
    }
    Ok(())
}

fn check_source(source: &str) -> Result<(), super::StoreError> {
    if !matches!(source, "file" | "staged" | "unstaged") {
        return Err(invalid("invalid source: file|staged|unstaged"));
    }
    Ok(())
}

fn receipt_key(actor: &str, tool: &str, request_id: &str) -> String {
    format!("{actor}\0{tool}\0{request_id}")
}

fn encode_cursor(created_at: &str, id: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(format!("{created_at}\n{id}"))
}

fn decode_cursor(cursor: &str) -> Option<(String, String)> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cursor)
        .ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let (created_at, id) = text.split_once('\n')?;
    if created_at.is_empty() || id.is_empty() {
        return None;
    }
    Some((created_at.to_string(), id.to_string()))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn check_record_size(task: &Task) -> Result<(), super::StoreError> {
    // Enforced against the exact stored bytes (pretty JSON), not the
    // compact form: a record that fits compactly can still exceed the cap
    // once pretty-printed to disk.
    let bytes = super::storage_bytes(task)?;
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(invalid("limit_exceeded: record too large"));
    }
    Ok(())
}

/// Admission gate for post/record/owner: the change must leave room for
/// the largest terminal write (see MAX_ADMISSION_BYTES). Terminal
/// transitions themselves stay ungated so cancel/fail always land.
fn check_admission_size(task: &Task) -> Result<(), super::StoreError> {
    let bytes = super::storage_bytes(task)?;
    if bytes.len() > MAX_ADMISSION_BYTES {
        return Err(invalid(
            "limit_exceeded: record nearly full, terminal space reserved",
        ));
    }
    Ok(())
}

// Progress borrows owner capacity only until a fact needs it. Keep the
// newest entry and the reply slot, and measure the final stored envelope.
fn admit_message(task: &mut Task) -> S<()> {
    loop {
        let full = task.messages.len() > MAX_WORK_ADMISSIONS;
        if !full && super::storage_bytes(task)?.len() <= MAX_ADMISSION_BYTES {
            return Ok(());
        }
        let oldest = task
            .messages
            .iter()
            .position(|m| m.actor == "assistant" && m.kind == "progress" && m.seq < task.seq);
        let Some(index) = oldest else {
            return if full {
                Err(invalid("limit_exceeded: too many messages"))
            } else {
                check_admission_size(task)
            };
        };
        task.messages.remove(index);
    }
}

/// User-input projection of a submission for the finish idempotency
/// digest. Canonical field order makes the digest stable.
#[derive(Serialize)]
struct FinishDigest<'a> {
    summary: &'a str,
    extras: &'a Extras,
}

fn check_epoch(task: &Task, key: &Key) -> Result<(), super::StoreError> {
    if task.epoch != key.epoch {
        return Err(invalid(format!(
            "stale_epoch: task {} is at epoch {}",
            task.id, task.epoch
        )));
    }
    Ok(())
}

fn active_slots(tasks: &[Task], assistant: &str) -> usize {
    tasks
        .iter()
        .filter(|task| {
            task.assistant.as_str() == assistant
                && matches!(task.state, TaskState::Accepted | TaskState::WaitingOwner)
        })
        .count()
}

pub(crate) fn unread_owner_seq(task: &Task) -> Option<u64> {
    task.messages
        .iter()
        .rev()
        .find(|message| message.actor == "owner" && message.seq > task.delivered_seq)
        .map(|message| message.seq)
}

fn validate_result(result: &TaskResult) -> Result<(), super::StoreError> {
    if result.summary.is_empty() {
        return Err(invalid("invalid result: summary is required"));
    }
    if result.summary.len() > MAX_SUMMARY_BYTES {
        return Err(invalid("limit_exceeded: summary too large"));
    }
    let extras = &result.extras;
    if let Some(outcome) = &extras.outcome
        && !matches!(
            outcome.as_str(),
            "success" | "partial" | "blocked" | "failure"
        )
    {
        return Err(invalid("invalid outcome: success|partial|blocked|failure"));
    }
    if let Some(findings) = &extras.findings {
        if findings.len() > MAX_FINDINGS {
            return Err(invalid("limit_exceeded: too many findings"));
        }
        for finding in findings {
            if !valid_relative_path(&finding.file) {
                return Err(invalid("invalid finding file: workspace-relative path"));
            }
            if finding.line < 1 {
                return Err(invalid("invalid finding line: 1-based"));
            }
            if finding.kind.len() > MAX_KIND_BYTES || finding.kind.is_empty() {
                return Err(invalid("invalid finding kind"));
            }
            check_nested_text(&finding.expected, "finding expected")?;
            check_nested_text(&finding.observed, "finding observed")?;
            check_nested_text(&finding.evidence, "finding evidence")?;
            if !finding.confidence.is_finite() || !(0.0..=1.0).contains(&finding.confidence) {
                return Err(invalid("invalid finding confidence: finite [0,1]"));
            }
        }
    }
    for (items, what) in [
        (&extras.suggested_actions, "suggested_actions"),
        (&extras.artifacts, "artifacts"),
        (&extras.uncertainties, "uncertainties"),
    ] {
        if let Some(items) = items {
            if items.len() > MAX_ARRAY_ITEMS {
                return Err(invalid(format!("limit_exceeded: too many {what}")));
            }
            for item in items {
                check_nested_text(item, what)?;
                if what == "artifacts" && !valid_relative_path(item) {
                    return Err(invalid(
                        "invalid artifact: workspace-relative reference only",
                    ));
                }
            }
        }
    }
    let bytes = serde_json::to_vec(result)
        .map_err(|err| super::StoreError::Corrupt(format!("result: {err}")))?;
    if bytes.len() > MAX_SUBMISSION_BYTES {
        return Err(invalid("limit_exceeded: submission too large"));
    }
    Ok(())
}

// ---- FileStore collaboration methods (frozen signatures) ----

impl FileStore {
    pub fn assignments(&self, a: &str, after: Option<&str>, limit: usize) -> S<Listing> {
        let _guard = self.acquire_lock()?;
        let tasks = self.read_all_tasks_unlocked()?;
        let mut items = Vec::new();
        let mut keys: Vec<(String, String)> = Vec::new();
        for task in tasks
            .iter()
            .filter(|task| task.assistant.as_str() == a)
            .filter(|task| {
                matches!(
                    task.state,
                    TaskState::Created
                        | TaskState::WakeRequested
                        | TaskState::WakeDelivered
                        | TaskState::WakeFailed
                        | TaskState::Accepted
                        | TaskState::WaitingOwner
                )
            })
        {
            keys.push((task.created_at.clone(), task.id.clone()));
            items.push(Item {
                task_id: task.id.clone(),
                state: task.state,
                claimable: super::claimable(task.state),
                has_owner_update: unread_owner_seq(task).is_some(),
            });
        }
        // Cursors carry the (created_at, task_id) sort key, base64-encoded
        // and opaque to callers. A cursor whose task vanished (deleted or
        // skipped as corrupt) resumes after its sort key instead of ending
        // the listing silently. A bare task id (old clients) or garbage
        // falls back to the exact id, then to the beginning.
        let start = match after {
            None => 0,
            Some(cursor) => match decode_cursor(cursor) {
                Some(key) => keys
                    .iter()
                    .position(|candidate| *candidate > key)
                    .unwrap_or(keys.len()),
                None => items
                    .iter()
                    .position(|item| item.task_id == cursor)
                    .map_or(0, |index| index + 1),
            },
        };
        // A zero limit would underflow the cursor math below (`end - 1`
        // with an empty page); clamp so every listing returns 1..=20 items.
        let page = limit.clamp(1, MAX_LISTING_PAGE);
        let end = (start + page).min(items.len());
        let page_items = items[start.min(items.len())..end].to_vec();
        let next_cursor = if end < items.len() {
            keys.get(end - 1)
                .map(|(created_at, id)| encode_cursor(created_at, id))
        } else {
            None
        };
        Ok(Listing {
            items: page_items,
            next_cursor,
            capacity: MAX_SLOTS_PER_ASSISTANT,
        })
    }

    pub fn claim_for(&self, a: &str, id: Option<&str>) -> S<Option<super::Claim>> {
        let _guard = self.acquire_lock()?;
        let mut tasks = self.read_all_tasks_unlocked()?;
        let position_of = |tasks: &[Task], id: &str| tasks.iter().position(|t| t.id == id);
        if let Some(wanted) = id {
            let Some(index) = position_of(&tasks, wanted) else {
                // The bulk listing skips corrupt files: probe the record
                // directly so a corrupt task reports Corrupt, not NotFound.
                // Under the held lock the file cannot change between the
                // two reads, so reaching NotFound here means truly absent.
                self.read_task_unlocked(wanted)?;
                return Err(super::StoreError::NotFound(wanted.to_string()));
            };
            if tasks[index].assistant.as_str() != a {
                return Err(forbidden("unavailable"));
            }
            match tasks[index].state {
                TaskState::Accepted => {
                    let task = tasks[index].clone();
                    return Ok(Some(super::Claim {
                        task,
                        resumed: true,
                    }));
                }
                TaskState::WaitingOwner => {
                    // A waiting task is not runnable: the owner still owes
                    // an answer. Return waiting_owner instead of
                    // substituting another task.
                    return Err(invalid("waiting_owner"));
                }
                state if super::claimable(state) => {
                    if active_slots(&tasks, a) >= MAX_SLOTS_PER_ASSISTANT as usize {
                        return Err(forbidden("capacity_exceeded"));
                    }
                    let from = tasks[index].state;
                    let at = now_rfc3339();
                    tasks[index].state = TaskState::Accepted;
                    tasks[index].updated_at = at.clone();
                    tasks[index].history.push(super::StateChange {
                        from,
                        to: TaskState::Accepted,
                        at,
                        note: None,
                    });
                    let task = tasks[index].clone();
                    check_record_size(&task)?;
                    self.write_task_unlocked(&task)?;
                    return Ok(Some(super::Claim {
                        task,
                        resumed: false,
                    }));
                }
                state => {
                    return Err(super::StoreError::InvalidTransition {
                        from: state,
                        to: TaskState::Accepted,
                    });
                }
            }
        }
        if let Some(task) = tasks
            .iter()
            .find(|task| task.assistant.as_str() == a && task.state == TaskState::Accepted)
            .cloned()
        {
            return Ok(Some(super::Claim {
                task,
                resumed: true,
            }));
        }
        let Some(index) = tasks
            .iter()
            .position(|task| task.assistant.as_str() == a && super::claimable(task.state))
        else {
            return Ok(None);
        };
        if active_slots(&tasks, a) >= MAX_SLOTS_PER_ASSISTANT as usize {
            return Err(forbidden("capacity_exceeded"));
        }
        let from = tasks[index].state;
        let at = now_rfc3339();
        tasks[index].state = TaskState::Accepted;
        tasks[index].updated_at = at.clone();
        tasks[index].history.push(super::StateChange {
            from,
            to: TaskState::Accepted,
            at,
            note: None,
        });
        let task = tasks[index].clone();
        check_record_size(&task)?;
        self.write_task_unlocked(&task)?;
        Ok(Some(super::Claim {
            task,
            resumed: false,
        }))
    }

    pub fn accepted_key(&self, a: &str, id: &str) -> S<Key> {
        let _guard = self.acquire_lock()?;
        let task = self.read_task_unlocked(id)?;
        if task.assistant.as_str() != a {
            return Err(forbidden("unavailable"));
        }
        if task.state != TaskState::Accepted {
            if task.state == TaskState::WaitingOwner {
                return Err(invalid("waiting_owner"));
            }
            return Err(invalid(format!("not_accepted: {:?}", task.state)));
        }
        Ok(Key {
            id: task.id.clone(),
            epoch: task.epoch,
        })
    }

    pub fn owner(&self, cmd: OwnerCmd) -> S<Receipt> {
        check_request_id(cmd.request_id.as_deref())?;
        let (tool, digest) = match &cmd.action {
            Action::Send(text) => {
                check_message_text(text)?;
                (
                    "owner:send",
                    sha256_hex(format!("owner:send\0{text}").as_bytes()),
                )
            }
            Action::Reply(question_id, text) => {
                check_message_text(text)?;
                (
                    "owner:reply",
                    sha256_hex(format!("owner:reply\0{question_id}\0{text}").as_bytes()),
                )
            }
            Action::Resume(text) => {
                check_message_text(text)?;
                (
                    "owner:resume",
                    sha256_hex(format!("owner:resume\0{text}").as_bytes()),
                )
            }
        };
        let _guard = self.acquire_lock()?;
        let mut task = self.read_task_unlocked(&cmd.id)?;
        let is_resume = matches!(cmd.action, Action::Resume(_));
        // Receipts resolve before the epoch check: a retry returns the
        // recorded receipt even when the attempt moved on, and the updates
        // envelope is recomputed for the current epoch by the caller.
        if let Some(request_id) = &cmd.request_id {
            let key = receipt_key("owner", tool, request_id);
            if let Some(stored) = task.receipts.get(&key) {
                if stored.digest == digest {
                    // A caller explicitly targeting the current epoch is
                    // not retrying an earlier attempt's request: replaying
                    // that receipt would silently drop the new message.
                    // Retries carry the old epoch (or none) and still
                    // resolve here, as the comment above requires.
                    if is_resume {
                        if let Some(epoch) = cmd.epoch
                            && stored.epoch.checked_sub(1) != Some(epoch)
                        {
                            return Err(invalid("conflict: request_id reuse with different input"));
                        }
                        if stored.epoch == task.epoch && super::claimable(task.state) {
                            self.clear_check_runs_unlocked(&task.id)?;
                        }
                    } else if stored.epoch != task.epoch && cmd.epoch == Some(task.epoch) {
                        return Err(invalid("conflict: request_id reuse with different input"));
                    }
                    return Ok(stored.receipt.clone());
                }
                return Err(invalid("conflict: request_id reuse with different input"));
            }
        }
        if let Some(epoch) = cmd.epoch
            && epoch != task.epoch
        {
            return Err(invalid(format!(
                "stale_epoch: task {} is at epoch {}",
                task.id, task.epoch
            )));
        }
        let is_reply = matches!(cmd.action, Action::Reply(_, _));
        let receipt = match cmd.action {
            Action::Send(text) => self.apply_owner_fact(&mut task, text)?,
            Action::Reply(question_id, text) => {
                self.apply_owner_reply(&mut task, question_id, text)?
            }
            Action::Resume(text) => self.apply_owner_resume(&mut task, text)?,
        };
        if let Some(request_id) = cmd.request_id {
            let key = receipt_key("owner", tool, &request_id);
            task.receipts.insert(
                key,
                StoredReceipt {
                    actor: "owner".to_string(),
                    tool: tool.to_string(),
                    epoch: task.epoch,
                    digest,
                    receipt: receipt.clone(),
                    message: None,
                    task: None,
                },
            );
        }
        if is_reply {
            check_record_size(&task)?;
        } else if is_resume {
            check_admission_size(&task)?;
        } else {
            admit_message(&mut task)?;
        }
        self.write_task_unlocked(&task)?;
        if is_resume {
            // The check-run comparison baseline belongs to the old attempt:
            // clear it only after the resumed record is durable, never
            // before, so a failed write keeps the old baseline intact.
            self.clear_check_runs_unlocked(&task.id)?;
        }
        Ok(receipt)
    }

    fn apply_owner_fact(&self, task: &mut Task, text: String) -> S<Receipt> {
        if !matches!(task.state, TaskState::Accepted | TaskState::WaitingOwner) {
            return Err(invalid(format!("not_accepted: {:?}", task.state)));
        }
        let waiting = task.state == TaskState::WaitingOwner;
        task.seq += 1;
        let seq = task.seq;
        task.messages.push(Message {
            seq,
            epoch: task.epoch,
            actor: "owner".to_string(),
            kind: "fact".to_string(),
            text,
            reply_to: None,
            at: now_rfc3339(),
        });
        let wake = if waiting {
            "deferred".to_string()
        } else {
            task.wake_pending.push(seq);
            "queued".to_string()
        };
        Ok(Receipt {
            id: task.id.clone(),
            epoch: task.epoch,
            state: task.state,
            seq,
            wake,
        })
    }

    fn apply_owner_reply(&self, task: &mut Task, question_id: u64, text: String) -> S<Receipt> {
        if task.state != TaskState::WaitingOwner {
            return Err(invalid(format!("not_accepted: {:?}", task.state)));
        }
        if task.open_question_id != Some(question_id) {
            return Err(invalid("conflict: no matching open question"));
        }
        if task.messages.len() >= MAX_MESSAGES_PER_ATTEMPT {
            return Err(invalid("limit_exceeded: too many messages"));
        }
        task.seq += 1;
        let seq = task.seq;
        task.messages.push(Message {
            seq,
            epoch: task.epoch,
            actor: "owner".to_string(),
            kind: "reply".to_string(),
            text,
            reply_to: Some(question_id),
            at: now_rfc3339(),
        });
        task.open_question_id = None;
        let from = task.state;
        task.state = TaskState::Accepted;
        task.updated_at = now_rfc3339();
        task.history.push(super::StateChange {
            from,
            to: TaskState::Accepted,
            at: task.updated_at.clone(),
            note: Some("owner reply".to_string()),
        });
        task.wake_pending.push(seq);
        Ok(Receipt {
            id: task.id.clone(),
            epoch: task.epoch,
            state: task.state,
            seq,
            wake: "queued".to_string(),
        })
    }

    fn apply_owner_resume(&self, task: &mut Task, text: String) -> S<Receipt> {
        if task.state != TaskState::Completed {
            return Err(super::StoreError::InvalidTransition {
                from: task.state,
                to: TaskState::Created,
            });
        }
        // Total attempts (archived plus the new one) are capped: resuming
        // past the cap is rejected instead of evicting history.
        if task.archived.len() + 1 >= MAX_ATTEMPTS {
            return Err(invalid("limit_exceeded: too many attempts"));
        }
        task.archived.push(ArchivedAttempt {
            epoch: task.epoch,
            messages: std::mem::take(&mut task.messages),
            result: task.result.take(),
        });
        task.epoch += 1;
        task.seq += 1;
        let seq = task.seq;
        task.messages.push(Message {
            seq,
            epoch: task.epoch,
            actor: "owner".to_string(),
            kind: "resume".to_string(),
            text,
            reply_to: None,
            at: now_rfc3339(),
        });
        task.open_question_id = None;
        task.delivered_seq = 0;
        task.read_map.clear();
        task.reads_incomplete = false;
        task.wake_pending.clear();
        task.wake_leased.clear();
        let from = TaskState::Completed;
        task.state = TaskState::Created;
        task.updated_at = now_rfc3339();
        task.history.push(super::StateChange {
            from,
            to: TaskState::Created,
            at: task.updated_at.clone(),
            note: Some("owner resume".to_string()),
        });
        task.wake_pending.push(seq);
        Ok(Receipt {
            id: task.id.clone(),
            epoch: task.epoch,
            state: task.state,
            seq,
            wake: "queued".to_string(),
        })
    }

    pub fn messages(&self, key: &Key, after: u64) -> S<Page> {
        let _guard = self.acquire_lock()?;
        let task = self.read_task_unlocked(&key.id)?;
        check_epoch(&task, key)?;
        let rest: Vec<Message> = task
            .messages
            .iter()
            .filter(|message| message.seq > after)
            .cloned()
            .collect();
        let more = rest.len() > MAX_PAGE_MESSAGES;
        let page_messages = rest.into_iter().take(MAX_PAGE_MESSAGES).collect::<Vec<_>>();
        let next_seq = page_messages.last().map_or(after, |message| message.seq);
        Ok(Page {
            messages: page_messages,
            next_seq,
            more,
        })
    }

    pub fn updates(&self, key: &Key, replay_after: Option<u64>) -> S<Vec<Message>> {
        let _guard = self.acquire_lock()?;
        let task = self.read_task_unlocked(&key.id)?;
        check_epoch(&task, key)?;
        // An explicit replay cursor replays everything after it, even
        // entries already marked delivered. Without one, only unseen
        // entries (past delivered_seq) are returned.
        let threshold = replay_after.unwrap_or(task.delivered_seq);
        Ok(task
            .messages
            .iter()
            .filter(|message| message.actor == "owner" && message.seq > threshold)
            .cloned()
            .collect())
    }

    pub fn delivered(&self, key: &Key, through: u64) -> S<()> {
        let _guard = self.acquire_lock()?;
        let mut task = self.read_task_unlocked(&key.id)?;
        check_epoch(&task, key)?;
        task.delivered_seq = task.delivered_seq.max(through).min(task.seq);
        check_record_size(&task)?;
        self.write_task_unlocked(&task)?;
        Ok(())
    }

    pub fn post(&self, key: &Key, text: &str, ask: bool, req: Option<&str>) -> S<Message> {
        check_request_id(req)?;
        // Existing remote progress notes allow 4,000 Unicode characters.
        if ask || req.is_some() || text.chars().count() > crate::activity::MAX_MESSAGE_CHARS {
            check_message_text(text)?;
        }
        let digest = sha256_hex(format!("post\0ask={ask}\0{text}").as_bytes());
        let _guard = self.acquire_lock()?;
        let mut task = self.read_task_unlocked(&key.id)?;
        check_epoch(&task, key)?;
        // Idempotent replay precedes state checks: a retried request must
        // return the recorded effect instead of the new state's rejection.
        if let Some(request_id) = req {
            let map_key = receipt_key(&task.assistant, "post", request_id);
            if let Some(stored) = task.receipts.get(&map_key) {
                if stored.epoch == task.epoch && stored.digest == digest {
                    let message = stored.message.clone().ok_or_else(|| {
                        super::StoreError::Corrupt(format!("task {}: bad receipt", task.id))
                    })?;
                    return Ok(message);
                }
                return Err(invalid("conflict: request_id reuse with different input"));
            }
        }
        if task.state != TaskState::Accepted {
            if task.state == TaskState::WaitingOwner {
                return Err(invalid("waiting_owner"));
            }
            return Err(invalid(format!("not_accepted: {:?}", task.state)));
        }
        task.seq += 1;
        let seq = task.seq;
        let message = Message {
            seq,
            epoch: task.epoch,
            actor: "assistant".to_string(),
            kind: if ask {
                "question".to_string()
            } else {
                "progress".to_string()
            },
            text: text.to_string(),
            reply_to: None,
            at: now_rfc3339(),
        };
        task.messages.push(message.clone());
        if ask {
            let from = task.state;
            task.state = TaskState::WaitingOwner;
            task.open_question_id = Some(seq);
            task.updated_at = now_rfc3339();
            task.history.push(super::StateChange {
                from,
                to: TaskState::WaitingOwner,
                at: task.updated_at.clone(),
                note: Some("assistant question".to_string()),
            });
        }
        if let Some(request_id) = req {
            let map_key = receipt_key(&task.assistant, "post", request_id);
            task.receipts.insert(
                map_key,
                StoredReceipt {
                    actor: task.assistant.clone(),
                    tool: "post".to_string(),
                    epoch: task.epoch,
                    digest,
                    receipt: Receipt {
                        id: task.id.clone(),
                        epoch: task.epoch,
                        state: task.state,
                        seq,
                        wake: "deferred".to_string(),
                    },
                    message: Some(message.clone()),
                    task: None,
                },
            );
        }
        admit_message(&mut task)?;
        self.write_task_unlocked(&task)?;
        Ok(message)
    }

    pub fn finish(&self, key: &Key, result: TaskResult, req: Option<&str>) -> S<Task> {
        check_request_id(req)?;
        validate_result(&result)?;
        // The idempotency digest covers user input only (summary and
        // evidence). Server-owned fields (submitted_at, check outcomes,
        // delegations) must not make an identical submission look new.
        let digest = serde_json::to_vec(&FinishDigest {
            summary: &result.summary,
            extras: &result.extras,
        })
        .map(|bytes| sha256_hex(&bytes))
        .map_err(|err| super::StoreError::Corrupt(format!("result: {err}")))?;
        let _guard = self.acquire_lock()?;
        let mut task = self.read_task_unlocked(&key.id)?;
        check_epoch(&task, key)?;
        // Idempotent replay precedes state checks: a retried request must
        // return the recorded effect instead of the new state's rejection.
        if let Some(request_id) = req {
            let map_key = receipt_key(&task.assistant, "finish", request_id);
            if let Some(stored) = task.receipts.get(&map_key) {
                if stored.epoch == task.epoch && stored.digest == digest {
                    let mut replay = stored.task.clone().ok_or_else(|| {
                        super::StoreError::Corrupt(format!("task {}: bad receipt", task.id))
                    })?;
                    replay.result = task.result.clone();
                    replay.read_map = task.read_map.clone();
                    // Completed freezes both logs. Only resume can change
                    // them, and it advances the epoch checked above.
                    replay.messages = task.messages;
                    replay.history = task.history;
                    return Ok(replay);
                }
                return Err(invalid("conflict: request_id reuse with different input"));
            }
        }
        if task.state != TaskState::Accepted {
            if task.state == TaskState::WaitingOwner {
                return Err(invalid("waiting_owner"));
            }
            return Err(invalid(format!("not_accepted: {:?}", task.state)));
        }
        let mut result = result;
        if result.submitted_at.is_empty() {
            result.submitted_at = now_rfc3339();
        }
        let from = task.state;
        task.state = TaskState::Completed;
        task.updated_at = now_rfc3339();
        task.result = Some(result);
        task.open_question_id = None;
        task.wake_pending.clear();
        task.wake_leased.clear();
        task.history.push(super::StateChange {
            from,
            to: TaskState::Completed,
            at: task.updated_at.clone(),
            note: None,
        });
        let completed = task.clone();
        if let Some(request_id) = req {
            let map_key = receipt_key(&task.assistant, "finish", request_id);
            // serialize_receipt_task strips payloads shared with the parent.
            task.receipts.insert(
                map_key,
                StoredReceipt {
                    actor: task.assistant.clone(),
                    tool: "finish".to_string(),
                    epoch: task.epoch,
                    digest,
                    receipt: Receipt {
                        id: task.id.clone(),
                        epoch: task.epoch,
                        state: task.state,
                        seq: task.seq,
                        wake: "deferred".to_string(),
                    },
                    message: None,
                    task: Some(completed.clone()),
                },
            );
        }
        check_record_size(&task)?;
        self.write_task_unlocked(&task)?;
        Ok(completed)
    }

    pub fn record(&self, key: &Key, batch: Reads) -> S<()> {
        for stamp in &batch.stamps {
            if !valid_relative_path(&stamp.path) {
                return Err(invalid("invalid stamp path: workspace-relative path"));
            }
            check_source(&stamp.source)?;
            check_digest(&stamp.digest)?;
        }
        let _guard = self.acquire_lock()?;
        let mut task = self.read_task_unlocked(&key.id)?;
        check_epoch(&task, key)?;
        if !matches!(task.state, TaskState::Accepted | TaskState::WaitingOwner) {
            return Err(invalid(format!("not_accepted: {:?}", task.state)));
        }
        let fresh = batch
            .stamps
            .iter()
            .map(|stamp| stamp.path.as_str())
            .filter(|path| !task.read_map.contains_key(*path))
            .collect::<BTreeSet<_>>();
        if task.read_map.len() + fresh.len() > MAX_PATHS_PER_ATTEMPT {
            return Err(invalid("limit_exceeded: too many read paths"));
        }
        for stamp in batch.stamps {
            let entry = task
                .read_map
                .entry(stamp.path.clone())
                .or_insert(StoredRead {
                    source: stamp.source.clone(),
                    digest: stamp.digest.clone(),
                    varied: false,
                });
            if entry.digest != stamp.digest {
                entry.varied = true;
            }
            entry.source = stamp.source;
            entry.digest = stamp.digest;
            entry.varied = entry.varied || stamp.varied;
        }
        task.reads_incomplete = task.reads_incomplete || batch.incomplete;
        check_admission_size(&task)?;
        self.write_task_unlocked(&task)?;
        Ok(())
    }

    pub fn reads(&self, key: &Key) -> S<Reads> {
        let _guard = self.acquire_lock()?;
        let task = self.read_task_unlocked(&key.id)?;
        check_epoch(&task, key)?;
        let mut stamps: Vec<Stamp> = task
            .read_map
            .iter()
            .map(|(path, stored)| Stamp {
                path: path.clone(),
                source: stored.source.clone(),
                digest: stored.digest.clone(),
                varied: stored.varied,
            })
            .collect();
        stamps.sort_by(|left, right| left.path.cmp(&right.path));
        stamps.dedup_by(|right, left| right.path == left.path);
        Ok(Reads {
            stamps,
            incomplete: task.reads_incomplete,
        })
    }

    pub fn lease_wakes(&self, limit: usize) -> S<Vec<Intent>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let _guard = self.acquire_lock()?;
        let mut tasks = self.read_all_tasks_unlocked()?;
        let now = now_secs();
        let mut changed = vec![false; tasks.len()];
        for (index, task) in tasks.iter_mut().enumerate() {
            if task.wake_leased.is_empty() && task.wake_pending.is_empty() {
                continue;
            }
            if matches!(
                task.state,
                TaskState::Completed | TaskState::Failed | TaskState::Cancelled
            ) {
                task.wake_pending.clear();
                task.wake_leased.clear();
                changed[index] = true;
                continue;
            }
            let mut expired: Vec<u64> = task
                .wake_leased
                .iter()
                // abs_diff, not saturating_sub: a lease stamped before the
                // clock stepped backward would otherwise look fresh until
                // the clock caught up again, stranding the wake.
                .filter(|leased| now.abs_diff(leased.at) >= WAKE_LEASE_EXPIRY_SECS)
                .map(|leased| leased.seq)
                .collect();
            expired.sort_unstable();
            expired.dedup();
            if !expired.is_empty() {
                for seq in expired {
                    task.wake_leased.retain(|leased| leased.seq != seq);
                    if !task.wake_pending.contains(&seq) {
                        task.wake_pending.push(seq);
                    }
                }
                task.wake_pending.sort_unstable();
                task.wake_pending.dedup();
                changed[index] = true;
            }
        }
        let mut intents = Vec::new();
        for (index, task) in tasks.iter_mut().enumerate() {
            if intents.len() >= limit {
                break;
            }
            // WaitingOwner tasks are not leased: the owner still owes an
            // answer, and a wake would page a worker that must stop until
            // the reply arrives. The reply puts the task back to Accepted
            // and queues the answer, making it leasable again.
            if !matches!(task.state, TaskState::Accepted | TaskState::Created) {
                continue;
            }
            // One intent per attempt: the highest pending seq supersedes
            // older ones, so leasing it drops everything at or below it.
            // The worker reads every message past its cursor anyway; the
            // lower seqs carry no extra information. A failed delivery
            // re-queues the leased seq (see settle_wake), so retry still
            // wakes exactly once.
            if let Some(seq) = task.wake_pending.iter().copied().max() {
                task.wake_pending.retain(|&pending| pending > seq);
                task.wake_leased.push(LeasedWake { seq, at: now });
                intents.push(Intent {
                    key: Key {
                        id: task.id.clone(),
                        epoch: task.epoch,
                    },
                    seq,
                    assistant: task.assistant.clone(),
                });
                changed[index] = true;
            }
        }
        // Persist only tasks that actually changed; untouched records keep
        // their existing bytes (lazy upgrade: no rewrite means no version
        // bump for tasks this call never touched).
        for (index, task) in tasks.iter_mut().enumerate() {
            if changed[index] {
                // Queue-only mutation: one oversize legacy record must
                // not fail leasing for every other task (and intents
                // already persisted above would be lost to the caller).
                self.write_queue_unlocked(task)?;
            }
        }
        Ok(intents)
    }

    pub fn settle_wake(&self, intent: &Intent, delivered: bool) -> S<()> {
        let _guard = self.acquire_lock()?;
        let mut task = match self.read_task_unlocked(&intent.key.id) {
            Ok(task) => task,
            Err(super::StoreError::NotFound(_)) => return Ok(()),
            Err(err) => return Err(err),
        };
        if task.epoch != intent.key.epoch {
            task.wake_leased
                .retain(|leased| !(leased.seq <= intent.seq));
            self.write_queue_unlocked(&task)?;
            return Ok(());
        }
        let mut cleared: Vec<u64> = task
            .wake_leased
            .iter()
            .filter(|leased| leased.seq <= intent.seq)
            .map(|leased| leased.seq)
            .collect();
        cleared.sort_unstable();
        cleared.dedup();
        task.wake_leased.retain(|leased| leased.seq > intent.seq);
        if delivered {
            // A delivered wake covers everything at or below its seq:
            // drop superseded pending entries so one wake stays one wake,
            // even for queues written before lease-time collapsing.
            // Newer seqs (queued after the lease) are untouched.
            task.wake_pending.retain(|&pending| pending > intent.seq);
        }
        if !delivered
            && !matches!(
                task.state,
                TaskState::Completed | TaskState::Failed | TaskState::Cancelled
            )
        {
            for seq in cleared {
                if !task.wake_pending.contains(&seq) {
                    task.wake_pending.push(seq);
                }
            }
            task.wake_pending.sort_unstable();
            task.wake_pending.dedup();
        }
        // Queue-only mutation: settling must land even on an oversize
        // legacy record, or its lease is never cleared.
        self.write_queue_unlocked(&task)?;
        Ok(())
    }
}

#[cfg(test)]
mod update_tests {
    use crate::*;

    fn accepted() -> (FileStore, Key) {
        let root = std::env::temp_dir().join(format!("scv-call-update-{}", random_hex(12)));
        let store = FileStore::open(&root).unwrap();
        store
            .register_assistant("muse", WakeMode::PresenceHook)
            .unwrap();
        let task = store
            .create(NewTask {
                assistant: "muse".into(),
                kind: TaskKind::Review,
                workspace: root,
                instructions: "review".into(),
            })
            .unwrap();
        store.claim_for("muse", Some(&task.id)).unwrap();
        let key = store.accepted_key("muse", &task.id).unwrap();
        (store, key)
    }

    fn send(store: &FileStore, key: &Key) {
        store
            .owner(OwnerCmd {
                id: key.id.clone(),
                epoch: Some(key.epoch),
                request_id: None,
                action: Action::Send("update".into()),
            })
            .unwrap();
    }

    #[test]
    fn unread_updates_change_presence() {
        let (store, key) = accepted();
        let binding = store.ensure_presence_binding("muse").unwrap();
        let signal = || store.presence_signal(&binding).unwrap();
        let initial = signal();
        send(&store, &key);
        let first = signal();
        assert!(first.pending);
        assert_ne!(first.cursor, initial.cursor);
        send(&store, &key);
        assert_ne!(signal().cursor, first.cursor);
        store.delivered(&key, 2).unwrap();
        assert_eq!(signal().cursor, initial.cursor);
        fs::remove_dir_all(store.state_dir()).unwrap();
    }

    #[test]
    fn progress_rolls_over_without_blocking_owner() {
        let (store, key) = accepted();
        send(&store, &key);
        for i in 0..300 {
            store.post(&key, &i.to_string(), false, None).unwrap();
        }
        send(&store, &key);
        let messages = store.get(&key.id).unwrap().messages;
        assert_eq!(messages.first().unwrap().actor, "owner");
        assert_eq!(messages.last().unwrap().actor, "owner");
        assert_eq!(messages[messages.len() - 2].text, "299");
        assert!(messages.len() <= collab::MAX_WORK_ADMISSIONS);
        fs::remove_dir_all(store.state_dir()).unwrap();
    }
}
