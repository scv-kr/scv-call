use scv_call_core::{FileStore, Task, WakeMode};
use std::sync::Arc;

mod github_comment;
pub mod mcp_events;
mod routine_webhook;
mod webhook;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum WakeOutcome {
    Delivered { subscriptions: usize },
    NoSubscription,
    Failed { reason: String },
    Pending { reason: String },
}

impl WakeOutcome {
    pub fn reached_assistant(&self) -> bool {
        matches!(self, Self::Delivered { .. })
    }
}

/// What the webhook answered on the attempt that decided an event: the
/// delivering attempt for a delivery, the last attempt for a failure. Holds
/// only the host, never the full URL, a secret or a signature.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WakeReport {
    pub host: String,
    /// HTTP status, when a response arrived.
    pub status: Option<u16>,
    /// Error kind (`timeout`, `connect_error`, `dns_error`, `transport_error`,
    /// `destination_rejected`) when no response arrived.
    pub error: Option<&'static str>,
    pub attempts: u32,
}

impl WakeReport {
    /// `204 from example.com` or `timeout from example.com`.
    pub fn summary(&self) -> String {
        let what = match self.status {
            Some(status) => status.to_string(),
            None => self.error.unwrap_or("transport_error").to_string(),
        };
        format!("{what} from {}", mcp_events::escape_control(&self.host))
    }
}

/// The host part of a callback URL for logs and activity; never the path or query.
pub(crate) fn log_host(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .map(|host| mcp_events::escape_control(&host))
        .unwrap_or_else(|| "invalid-url".to_string())
}

/// One stderr line per webhook delivery attempt.
#[allow(clippy::too_many_arguments)]
pub(crate) fn attempt_log_line(
    mode: &str,
    assistant: &str,
    task_id: &str,
    event_id: &str,
    attempt: u32,
    host: &str,
    status: Option<u16>,
    error: Option<&str>,
    elapsed_ms: u128,
) -> String {
    let result = match status {
        Some(status) => format!("status={status}"),
        None => format!("error={}", error.unwrap_or("transport_error")),
    };
    format!(
        "scv-call-wake: {mode} attempt assistant={} task={} event={} attempt={attempt} host={} {result} elapsed_ms={elapsed_ms}",
        mcp_events::escape_control(assistant),
        mcp_events::escape_control(task_id),
        mcp_events::escape_control(event_id),
        mcp_events::escape_control(host),
    )
}

pub async fn wake(
    store: &Arc<FileStore>,
    mode: WakeMode,
    task: &Task,
) -> anyhow::Result<WakeOutcome> {
    Ok(wake_reported(store, mode, task).await?.0)
}

/// Like [`wake`], plus what the webhook answered when a webhook was called.
pub async fn wake_reported(
    store: &Arc<FileStore>,
    mode: WakeMode,
    task: &Task,
) -> anyhow::Result<(WakeOutcome, Option<WakeReport>)> {
    match mode {
        WakeMode::McpEvents => mcp_events::dispatch_reported(store, task).await,
        WakeMode::RoutineWebhook => routine_webhook::dispatch_reported(store, task).await,
        WakeMode::GithubComment => github_comment::dispatch_reported(store, task).await,
        other => Ok((wake_other(store, other, task), None)),
    }
}

fn wake_other(store: &Arc<FileStore>, mode: WakeMode, task: &Task) -> WakeOutcome {
    match mode {
        WakeMode::McpEvents | WakeMode::RoutineWebhook | WakeMode::GithubComment => {
            WakeOutcome::Failed {
                reason: "internal: webhook mode reached wake_other".into(),
            }
        }
        WakeMode::Poll => WakeOutcome::Pending {
            reason: "assistant checks get_assignment".into(),
        },
        WakeMode::PresenceHook => match store.active_presence_binding(&task.assistant) {
            Ok(Some(binding)) => WakeOutcome::Pending {
                reason: format!(
                    "presence link active; the assistant's hook checks every {}s (hook installation is not verified by scv-call)",
                    binding.config.check_interval_secs
                ),
            },
            Ok(None) => WakeOutcome::Failed {
                reason: format!(
                    "no active presence link; run scv-call assistant connect-link {}",
                    task.assistant
                ),
            },
            Err(_) => WakeOutcome::Failed {
                reason: "presence link lookup failed".into(),
            },
        },
        // Unknown modes come from a newer scv-call; this binary cannot deliver
        // through them, so fail loudly with a readable reason instead of
        // pretending the wake went out.
        WakeMode::Unknown(name) => WakeOutcome::Failed {
            reason: format!(
                "unsupported wake mode {}; upgrade scv-call",
                scv_call_core::escape_for_log(&name)
            ),
        },
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<serde_json::Value>,
}

#[cfg(test)]
mod routine_webhook_tests;
#[cfg(test)]
mod tests;
