pub use scv_call_core::activity::{
    ActivityEntry, ActivityKind, MAX_ACTIVITY_FILE_BYTES, MAX_MESSAGE_CHARS,
    MAX_RESULT_ACTIVITY_CHARS, MAX_STATE_ACTIVITY_CHARS, MAX_TOOL_SUMMARY_CHARS, truncate_chars,
};

use scv_call_core::StoreError;
use scv_call_core::collab::{Action, Key, OwnerCmd, Page, Receipt};

use crate::{App, AppError};

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' | '\u{200E}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

fn message_excerpt(text: &str) -> String {
    truncate_chars(&escape_log_value(text, 160), 160)
}

fn escape_log_value(raw: &str, output_limit: usize) -> String {
    let mut escaped = String::new();
    let mut remaining = output_limit;
    for (index, ch) in raw.chars().enumerate() {
        let escape =
            ch.is_control() || is_bidi_control(ch) || matches!(ch, '\u{2028}' | '\u{2029}');
        let width = if escape {
            ch.escape_unicode().count()
        } else {
            1
        };
        if index >= 512 || width > remaining {
            escaped.push_str("...");
            break;
        }
        remaining -= width;
        if escape {
            escaped.extend(ch.escape_unicode());
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

/// One escaped, width-bounded stderr warning line, following the server's
/// `internal_log_line` shape.
pub(crate) fn format_warning(context: &str, detail: &str) -> String {
    const MAX_LINE_CHARS: usize = 512;
    let prefix = format!("scv-call-app: {context}: ");
    let budget = MAX_LINE_CHARS.saturating_sub(prefix.len() + "...".len());
    format!("{prefix}{}", escape_log_value(detail, budget))
}

impl App {
    pub fn record_activity(
        &self,
        task_id: &str,
        assistant: &str,
        kind: ActivityKind,
        text: &str,
    ) -> Result<(), AppError> {
        scv_call_core::activity::record_activity(
            self.store.state_dir(),
            task_id,
            assistant,
            kind,
            text,
        )
        .map_err(AppError::from)
    }

    /// Record an activity entry and warn on stderr instead of discarding a
    /// failure (limit reached, I/O error). The state transition that produced
    /// the entry is not reverted.
    pub(crate) fn record_activity_warning(
        &self,
        task_id: &str,
        assistant: &str,
        kind: ActivityKind,
        text: &str,
    ) {
        if let Err(err) = self.record_activity(task_id, assistant, kind, text) {
            eprintln!(
                "{}",
                format_warning("cannot record activity", &format!("task {task_id}: {err}"),)
            );
        }
    }

    pub fn send_message(&self, id: &str, text: String) -> Result<Receipt, AppError> {
        if text.trim().is_empty() {
            return Err(StoreError::Invalid("message text must not be empty".into()).into());
        }
        let excerpt = message_excerpt(&text);
        let receipt = self.store.owner(OwnerCmd {
            id: id.into(),
            epoch: None,
            request_id: None,
            action: Action::Send(text),
        })?;
        self.record_activity_warning(id, "@owner", ActivityKind::Message, &excerpt);
        Ok(receipt)
    }

    pub fn messages(&self, id: &str, after: u64) -> Result<Page, AppError> {
        let task = self.store.get(id)?;
        let key = Key {
            id: task.id,
            epoch: task.epoch,
        };
        Ok(self.store.messages(&key, after)?)
    }

    pub fn post_message(&self, assistant: &str, task_id: &str, text: &str) -> Result<(), AppError> {
        let task = self.claimed_task(assistant, task_id)?;
        if text.trim().is_empty() {
            return Err(StoreError::Invalid("message text must not be empty".into()).into());
        }
        if text.chars().count() > MAX_MESSAGE_CHARS {
            return Err(StoreError::Invalid(format!(
                "message text exceeds {MAX_MESSAGE_CHARS} characters"
            ))
            .into());
        }
        let key = Key {
            id: task.id,
            epoch: task.epoch,
        };
        self.store.post(&key, text, false, None)?;
        self.record_activity_warning(
            &key.id,
            assistant,
            ActivityKind::Message,
            &message_excerpt(text),
        );
        Ok(())
    }

    /// Compatibility read: entries after the first after parsed entries.
    pub fn task_activity(
        &self,
        task_id: &str,
        after: usize,
    ) -> Result<Vec<ActivityEntry>, AppError> {
        Ok(scv_call_core::activity::read_activity_all(
            self.store.state_dir(),
            task_id,
            after,
        )?)
    }

    /// Incremental read: complete entries starting at byte offset, plus the
    /// next byte offset. A trailing partial line is left for the next call.
    pub fn task_activity_since(
        &self,
        task_id: &str,
        offset: usize,
    ) -> Result<(Vec<ActivityEntry>, usize), AppError> {
        Ok(scv_call_core::activity::read_activity_since(
            self.store.state_dir(),
            task_id,
            offset,
        )?)
    }
}

#[cfg(test)]
#[path = "activity_tests.rs"]
mod tests;
