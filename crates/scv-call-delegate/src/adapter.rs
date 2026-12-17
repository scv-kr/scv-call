use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_EVENT_TEXT: usize = 4 * 1024;
const MAX_FINAL_MESSAGE: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum AgentKind {
    #[default]
    Claude,
    Codex,
}

impl AgentKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

pub struct TurnSpec<'a> {
    pub workspace: &'a Path,
    pub model: Option<&'a str>,
    pub native_id: Option<&'a str>,
    pub new_session_id: &'a str,
}

pub fn argv(kind: AgentKind, spec: &TurnSpec) -> Vec<String> {
    match kind {
        AgentKind::Claude => {
            let mut args = vec![
                "claude".into(),
                "-p".into(),
                "--output-format".into(),
                "stream-json".into(),
                "--verbose".into(),
                "--permission-mode".into(),
                "acceptEdits".into(),
                "--permission-prompts".into(),
                "none".into(),
            ];
            if let Some(native_id) = spec.native_id {
                args.extend(["--resume".into(), native_id.into()]);
            } else {
                args.extend(["--session-id".into(), spec.new_session_id.into()]);
            }
            if let Some(model) = spec.model {
                args.extend(["--model".into(), model.into()]);
            }
            args
        }
        AgentKind::Codex => {
            // `--sandbox` belongs to `exec`, not to `exec resume`.
            let mut args = vec![
                "codex".into(),
                "exec".into(),
                "--sandbox".into(),
                "workspace-write".into(),
            ];
            if spec.native_id.is_some() {
                args.push("resume".into());
            }
            args.extend(["--json".into(), "--skip-git-repo-check".into()]);
            if spec.native_id.is_none() {
                args.extend(["-C".into(), spec.workspace.display().to_string()]);
            }
            if let Some(model) = spec.model {
                args.extend(["-m".into(), model.into()]);
            }
            if let Some(native_id) = spec.native_id {
                args.push(native_id.into());
            }
            args.push("-".into());
            args
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct AgentEvent {
    pub kind: String,
    pub text: String,
}

impl AgentEvent {
    fn new(kind: &str, text: impl AsRef<str>) -> Self {
        Self {
            kind: kind.into(),
            text: truncate(text.as_ref(), MAX_EVENT_TEXT),
        }
    }
}

#[derive(Default)]
pub struct StreamState {
    kind: AgentKind,
    native_id: Option<String>,
    final_message: Option<String>,
    success: bool,
    error: Option<String>,
}

impl StreamState {
    pub fn new(kind: AgentKind) -> Self {
        Self {
            kind,
            ..Self::default()
        }
    }

    pub fn feed_line(&mut self, line: &str) -> Vec<AgentEvent> {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return vec![AgentEvent::new("info", line)];
        };
        match self.kind {
            AgentKind::Claude => self.feed_claude(event),
            AgentKind::Codex => self.feed_codex(event),
        }
    }

    pub fn native_id(&self) -> Option<&str> {
        self.native_id.as_deref()
    }

    pub fn final_message(&self) -> Option<&str> {
        self.final_message.as_deref()
    }

    pub fn outcome(&self, exit_ok: bool) -> Result<(), String> {
        if self.success && exit_ok && self.error.is_none() {
            return Ok(());
        }
        if let Some(error) = &self.error {
            return Err(truncate(
                &format!("agent reported error: {error}"),
                MAX_EVENT_TEXT,
            ));
        }
        if !exit_ok {
            return Err("exit status non-zero".into());
        }
        Err("no success event".into())
    }

    fn feed_claude(&mut self, event: Value) -> Vec<AgentEvent> {
        match event["type"].as_str().unwrap_or_default() {
            "system" if event["subtype"] == "init" => {
                self.set_native_id(&event);
                Vec::new()
            }
            "assistant" => event["message"]["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|block| match block["type"].as_str().unwrap_or_default() {
                    "text" => Some(AgentEvent::new(
                        "message",
                        block["text"].as_str().unwrap_or_default(),
                    )),
                    "tool_use" => Some(AgentEvent::new(
                        "tool",
                        block["name"].as_str().unwrap_or("tool"),
                    )),
                    _ => None,
                })
                .collect(),
            "result" => {
                self.set_native_id(&event);
                let text = claude_result_text(&event);
                let is_error = event["is_error"].as_bool().unwrap_or(true);
                self.success = !is_error && event["subtype"] == "success";
                if self.success {
                    // An empty or missing `result` carries no message: leave
                    // the previous `final_message` alone instead of recording
                    // the "success" subtype fallback text. The fallback
                    // stays for error results, where it becomes the reason.
                    let has_text = event["result"]
                        .as_str()
                        .is_some_and(|result| !result.is_empty());
                    if has_text {
                        self.final_message = Some(truncate(&text, MAX_FINAL_MESSAGE));
                    }
                    Vec::new()
                } else {
                    self.error = Some(truncate(&text, MAX_EVENT_TEXT));
                    vec![AgentEvent::new("error", text)]
                }
            }
            _ => Vec::new(),
        }
    }

    fn feed_codex(&mut self, event: Value) -> Vec<AgentEvent> {
        match event["type"].as_str().unwrap_or_default() {
            "thread.started" => {
                // First id wins for the turn: a later frame naming another
                // thread must not hijack the resume id (and alternating
                // ids would otherwise force a disk persist per line).
                if self.native_id.is_none()
                    && let Some(id) = event["thread_id"].as_str().filter(|id| valid_native_id(id))
                {
                    self.native_id = Some(id.into());
                }
                Vec::new()
            }
            "item.completed" => self.codex_item(&event["item"]).into_iter().collect(),
            "turn.completed" => {
                self.success = true;
                Vec::new()
            }
            "turn.failed" => {
                let text = event["error"]["message"].as_str().unwrap_or("turn failed");
                self.error = Some(truncate(text, MAX_EVENT_TEXT));
                vec![AgentEvent::new("error", text)]
            }
            "error" => {
                let text = event["message"].as_str().unwrap_or("unknown error");
                self.error = Some(truncate(text, MAX_EVENT_TEXT));
                vec![AgentEvent::new("error", text)]
            }
            _ => Vec::new(),
        }
    }

    fn codex_item(&mut self, item: &Value) -> Option<AgentEvent> {
        let item_type = item["type"].as_str().unwrap_or_default();
        match item_type {
            "agent_message" => {
                let text = item["text"].as_str().unwrap_or_default();
                if !text.is_empty() {
                    self.final_message = Some(truncate(text, MAX_FINAL_MESSAGE));
                }
                Some(AgentEvent::new("message", text))
            }
            "reasoning" => None,
            // An error item is not a failed turn: codex emits them and still
            // completes with `turn.completed` and exit 0. Only `turn.failed`
            // and a top-level `error` fail the turn.
            "error" => Some(AgentEvent::new(
                "error",
                item["message"].as_str().unwrap_or("unknown error"),
            )),
            "command_execution" => Some(AgentEvent::new(
                "tool",
                item["command"].as_str().unwrap_or(item_type),
            )),
            _ => Some(AgentEvent::new("tool", item_type)),
        }
    }

    fn set_native_id(&mut self, event: &Value) {
        // First id wins for the turn; see `thread.started`.
        if self.native_id.is_none()
            && let Some(id) = event["session_id"]
                .as_str()
                .filter(|id| valid_native_id(id))
        {
            self.native_id = Some(id.into());
        }
    }
}

fn claude_result_text(event: &Value) -> String {
    if let Some(text) = event["result"].as_str()
        && !text.is_empty()
    {
        return text.into();
    }
    let errors = event["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|error| !error.is_empty())
        .collect::<Vec<_>>();
    if !errors.is_empty() {
        return errors.join("; ");
    }
    event["subtype"].as_str().unwrap_or("no result").into()
}

fn truncate(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.into();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].into()
}

#[cfg(test)]
#[path = "adapter_tests.rs"]
mod tests;

/// A native session id is placed in argv on the next turn; anything that could
/// be read as a flag or is otherwise unexpected is not kept.
pub fn valid_native_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
