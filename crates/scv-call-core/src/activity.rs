use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{StoreError, now_rfc3339, valid_task_id};

pub const MAX_TOOL_SUMMARY_CHARS: usize = 200;
pub const MAX_MESSAGE_CHARS: usize = 4000;
/// Display bound for the submitted result recorded in the activity log.
/// The full summary stays in the task result; only the activity copy is cut.
pub const MAX_RESULT_ACTIVITY_CHARS: usize = 500;
pub const MAX_STATE_ACTIVITY_CHARS: usize = 500;
/// Hard cap for one task's activity log. Once appending the next entry would
/// exceed this, the new entry is refused (old entries are kept) and the
/// caller reports the refusal.
pub const MAX_ACTIVITY_FILE_BYTES: u64 = 1024 * 1024;
/// Space kept for Result/State entries after Tool/Message entries stop. A
/// worst-case Result/State line (500 chars, each escaped to at most six bytes,
/// plus the JSON envelope) is about 3.2 KiB, so 64 KiB leaves room for at
/// least twenty of them, including submit/failure notifications.
pub const ACTIVITY_RESERVED_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    Tool,
    Message,
    State,
    Result,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityEntry {
    pub at: String,
    pub assistant: String,
    pub kind: ActivityKind,
    pub text: String,
}

pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        collected
    } else {
        text.to_string()
    }
}

fn activity_path(state_dir: &Path, task_id: &str) -> Result<PathBuf, StoreError> {
    if !valid_task_id(task_id) {
        return Err(StoreError::NotFound(task_id.to_string()));
    }
    Ok(state_dir.join("activity").join(format!("{task_id}.jsonl")))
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

fn bounded_text(kind: ActivityKind, text: &str) -> String {
    match kind {
        ActivityKind::Tool => truncate_chars(text.trim(), MAX_TOOL_SUMMARY_CHARS),
        ActivityKind::Message => truncate_chars(text, MAX_MESSAGE_CHARS),
        ActivityKind::State => truncate_chars(text, MAX_STATE_ACTIVITY_CHARS),
        ActivityKind::Result => truncate_chars(text, MAX_RESULT_ACTIVITY_CHARS),
    }
}

fn activity_file_limit(kind: ActivityKind) -> u64 {
    match kind {
        ActivityKind::Tool | ActivityKind::Message => {
            MAX_ACTIVITY_FILE_BYTES.saturating_sub(ACTIVITY_RESERVED_BYTES)
        }
        ActivityKind::State | ActivityKind::Result => MAX_ACTIVITY_FILE_BYTES,
    }
}

/// Append one activity entry. Bounds each kind's text, then refuses the entry
/// when the file would pass the kind's limit. Tool/Message stop early to keep
/// ACTIVITY_RESERVED_BYTES available for Result/State entries.
pub fn record_activity(
    state_dir: &Path,
    task_id: &str,
    assistant: &str,
    kind: ActivityKind,
    text: &str,
) -> Result<(), StoreError> {
    let path = activity_path(state_dir, task_id)?;
    let dir = path
        .parent()
        .ok_or_else(|| StoreError::Invalid("activity path has no parent".into()))?;
    ensure_private_dir(dir).map_err(StoreError::Io)?;
    let entry = ActivityEntry {
        at: now_rfc3339(),
        assistant: assistant.to_string(),
        kind,
        text: bounded_text(kind, text),
    };
    let mut line = serde_json::to_string(&entry)
        .map_err(|err| StoreError::Corrupt(format!("serialize activity: {err}")))?;
    line.push('\n');

    let mut options = OpenOptions::new();
    options.read(true).create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).map_err(StoreError::Io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(StoreError::Io)?;
    }
    // Concurrent writers (the app, the approver, several sessions) append
    // to the same file. Hold an exclusive advisory lock across the size
    // check, separator probe and append so the cap and the reserved
    // Result/State space hold. Released when `file` drops.
    file.lock().map_err(StoreError::Io)?;
    let len = file.metadata().map_err(StoreError::Io)?.len();
    let needs_separator = if len > 0 {
        file.seek(SeekFrom::End(-1)).map_err(StoreError::Io)?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last).map_err(StoreError::Io)?;
        last[0] != b'\n'
    } else {
        false
    };
    let separator_bytes = u64::from(needs_separator);
    let limit = activity_file_limit(kind);
    if len
        .saturating_add(separator_bytes)
        .saturating_add(line.len() as u64)
        > limit
    {
        return Err(StoreError::Invalid(format!(
            "activity log for {task_id} reached the {limit}-byte limit; refusing new record"
        )));
    }
    if needs_separator {
        file.write_all(b"\n").map_err(StoreError::Io)?;
    }
    file.write_all(line.as_bytes()).map_err(StoreError::Io)?;
    file.flush().map_err(StoreError::Io)?;
    Ok(())
}

/// Read complete (newline-terminated) entries starting at byte offset.
/// Returns the entries and the offset to pass on the next call. A trailing
/// partial line is left unread for the next call; an unreadable complete line
/// is reported on stderr and skipped.
pub fn read_activity_since(
    state_dir: &Path,
    task_id: &str,
    offset: usize,
) -> Result<(Vec<ActivityEntry>, usize), StoreError> {
    let path = activity_path(state_dir, task_id)?;
    let mut file = match File::open(&path) {
        Ok(file) => file,
        // A missing file invalidates the cursor even if the replacement
        // grows to the previous offset before the next read.
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(err) => return Err(StoreError::Io(err)),
    };
    let len = file.metadata().map_err(StoreError::Io)?.len() as usize;
    // A cursor past EOF means the file was truncated or recreated; restart
    // from the beginning instead of silently dropping the new contents.
    let start = if offset > len { 0 } else { offset };
    let mut data = Vec::new();
    if start < len {
        file.seek(SeekFrom::Start(start as u64))
            .map_err(StoreError::Io)?;
        file.read_to_end(&mut data).map_err(StoreError::Io)?;
    }
    let mut entries = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = data[pos..].iter().position(|&byte| byte == b'\n') {
        let end = pos + rel;
        let raw = String::from_utf8_lossy(&data[pos..end]);
        let line = raw.trim();
        if !line.is_empty() {
            match serde_json::from_str::<ActivityEntry>(line) {
                Ok(entry) => entries.push(entry),
                Err(err) => eprintln!(
                    "scv-call activity: skipping unreadable line at byte {} in {}: {}",
                    start + pos,
                    super::escape_for_log(&path.display().to_string()),
                    super::escape_for_log(&err.to_string())
                ),
            }
        }
        pos = end + 1;
    }
    Ok((entries, start + pos))
}

/// Compatibility read: all complete entries, skipping the first after
/// parsed entries.
pub fn read_activity_all(
    state_dir: &Path,
    task_id: &str,
    after: usize,
) -> Result<Vec<ActivityEntry>, StoreError> {
    let (entries, _) = read_activity_since(state_dir, task_id, 0)?;
    Ok(entries.into_iter().skip(after).collect())
}

#[cfg(test)]
#[path = "activity_tests.rs"]
mod tests;
