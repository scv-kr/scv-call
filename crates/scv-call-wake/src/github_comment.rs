use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use scv_call_core::{
    FileStore, Task,
    wake_pr::{WakePrConfig, WakePrDeliveryLock},
};
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    sync::oneshot,
    time::{sleep, timeout},
};

use crate::{WakeOutcome, WakeReport};

const INTERVAL_MS: u64 = 15_000;
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const COMMENT_TIMEOUT: Duration = Duration::from_secs(20);
const MESSAGE: &[u8] = b"scv-call: new work is waiting. Call get_assignment.\n";
const LIMIT: usize = 100;
type Waiters = BTreeMap<String, Vec<oneshot::Sender<WakeOutcome>>>;
type Key = (PathBuf, String);

#[derive(Default)]
struct Queue {
    pending: Waiters,
    sending: Waiters,
    running: bool,
}

#[derive(Clone, Copy)]
struct Doorbell {
    interval_ms: u64,
    debounce: Duration,
}

const DOORBELL: Doorbell = Doorbell {
    interval_ms: INTERVAL_MS,
    debounce: Duration::from_millis(35),
};

fn failed(reason: &str) -> WakeOutcome {
    WakeOutcome::Failed {
        reason: reason.into(),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn queues() -> &'static Mutex<HashMap<Key, Arc<Mutex<Queue>>>> {
    static QUEUES: OnceLock<Mutex<HashMap<Key, Arc<Mutex<Queue>>>>> = OnceLock::new();
    QUEUES.get_or_init(Mutex::default)
}

// A worker owns its registry entry, even if its future is never polled.
struct WorkerGuard(Key, Arc<Mutex<Queue>>, bool);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if !self.2 {
            return;
        }
        let mut queues = queues().lock().unwrap_or_else(|e| e.into_inner());
        queues.remove(&self.0);
        let mut state = self.1.lock().unwrap_or_else(|e| e.into_inner());
        state.pending.clear();
        state.sending.clear();
    }
}

pub(crate) async fn dispatch_reported(
    store: &Arc<FileStore>,
    task: &Task,
) -> anyhow::Result<(WakeOutcome, Option<WakeReport>)> {
    Ok((
        DOORBELL.dispatch(store, &task.assistant, &task.id).await,
        None,
    ))
}

impl Doorbell {
    async fn dispatch(self, store: &Arc<FileStore>, assistant: &str, task: &str) -> WakeOutcome {
        let key = (store.state_dir().to_path_buf(), assistant.to_string());
        let (sender, receiver) = oneshot::channel();
        {
            let mut queues = queues().lock().unwrap_or_else(|e| e.into_inner());
            let queue = queues.entry(key.clone()).or_default().clone();
            let mut state = queue.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(waiters) = state.sending.get_mut(task) {
                waiters.push(sender);
            } else {
                if state.pending.len() >= LIMIT && !state.pending.contains_key(task) {
                    return failed("GitHub wake pending limit reached");
                }
                state
                    .pending
                    .entry(task.to_string())
                    .or_default()
                    .push(sender);
            }
            if !state.running {
                state.running = true;
                let guard = WorkerGuard(key.clone(), queue.clone(), true);
                tokio::spawn(self.run(store.clone(), key, queue.clone(), guard));
            }
        }
        match timeout(Duration::from_secs(50), receiver).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => failed("GitHub wake worker stopped"),
            Err(_) => WakeOutcome::Pending {
                reason: "GitHub wake still queued".into(),
            },
        }
    }

    async fn run(
        self,
        store: Arc<FileStore>,
        key: Key,
        queue: Arc<Mutex<Queue>>,
        mut guard: WorkerGuard,
    ) {
        let assistant = &key.1;
        loop {
            {
                let mut queues = queues().lock().unwrap_or_else(|e| e.into_inner());
                let state = queue.lock().unwrap_or_else(|e| e.into_inner());
                if state.pending.is_empty() {
                    queues.remove(&key);
                    guard.2 = false;
                    return;
                }
            }

            sleep(self.debounce).await;
            let batch_started_ms = now_ms();
            let ready = self.ready(&store, assistant).await;
            let ids: Vec<_> = {
                let mut state = queue.lock().unwrap_or_else(|e| e.into_inner());
                state.sending = std::mem::take(&mut state.pending);
                state.sending.keys().cloned().collect()
            };
            let outcome = match ready {
                Ok((lock, config)) => {
                    let result = self
                        .send(&store, assistant, &lock, &config, &ids, batch_started_ms)
                        .await;
                    eprintln!(
                        "scv-call-wake: github_comment {} {}",
                        config.target(),
                        if matches!(result, WakeOutcome::Delivered { .. }) {
                            "delivered"
                        } else {
                            "failed"
                        }
                    );
                    result
                }
                Err(reason) => failed(reason),
            };
            let mut state = queue.lock().unwrap_or_else(|e| e.into_inner());
            for (_, waiters) in std::mem::take(&mut state.sending) {
                for waiter in waiters {
                    let _ = waiter.send(outcome.clone());
                }
            }
        }
    }

    async fn ready(
        self,
        store: &FileStore,
        assistant: &str,
    ) -> Result<(WakePrDeliveryLock, WakePrConfig), &'static str> {
        let config = store
            .get_wake_pr(assistant)
            .map_err(|_| "GitHub wake PR configuration unavailable")?
            .ok_or("GitHub wake PR not configured; run scv-call assistant wake-pr set")?;
        let lock = timeout(Duration::from_secs(35), async {
            loop {
                match store.try_wake_pr_delivery(assistant) {
                    Ok(Some(lock)) => break Ok(lock),
                    Ok(None) => sleep(Duration::from_millis(50)).await,
                    Err(_) => break Err("GitHub wake delivery state unavailable"),
                }
            }
        })
        .await
        .map_err(|_| "GitHub wake already in flight")??;
        let state = lock
            .read()
            .map_err(|_| "GitHub wake delivery state unavailable")?;
        // A backwards clock adjustment must not stall the worker unboundedly.
        if let Some(last) = state.last_attempt_ms {
            let elapsed = now_ms().saturating_sub(last);
            sleep(Duration::from_millis(
                self.interval_ms.saturating_sub(elapsed),
            ))
            .await;
        }
        Ok((lock, config))
    }

    async fn send(
        self,
        store: &FileStore,
        assistant: &str,
        lock: &WakePrDeliveryLock,
        config: &WakePrConfig,
        ids: &[String],
        batch_started_ms: u64,
    ) -> WakeOutcome {
        let Ok(mut state) = lock.read() else {
            return failed("GitHub wake delivery state unavailable");
        };
        // Skip only when a competing sender's comment attempt started after
        // this batch began, so it was posted after these wakes were
        // requested. An earlier comment does not cover a later rewake of the
        // same task; the persisted timestamp only spaces attempts.
        if state.target.as_deref() == Some(config.target().to_string().as_str())
            && state
                .last_attempt_ms
                .is_some_and(|last| last >= batch_started_ms)
            && ids.iter().all(|id| state.delivered.contains(id))
        {
            return WakeOutcome::Delivered { subscriptions: 1 };
        }
        if !config.gh().is_file() {
            return failed(
                "gh not found at the configured path; rerun scv-call assistant wake-pr set",
            );
        }
        let mut auth = gh(config);
        auth.args(["auth", "status", "--hostname", "github.com"])
            .stdin(Stdio::null());
        let authenticated = match timeout(AUTH_TIMEOUT, auth.status()).await {
            Ok(Ok(status)) => status.success(),
            Ok(Err(err)) => {
                // Not an authentication problem: gh itself could not start.
                return failed(&format!(
                    "gh could not be started ({err}); check the configured gh path with scv-call assistant wake-pr set"
                ));
            }
            Err(_) => false,
        };
        if !authenticated {
            return failed(
                "gh authentication unavailable; run gh auth status --hostname github.com and gh auth login as the service user",
            );
        }
        // Retry only an explicit GitHub rate-limit rejection. After a timeout or
        // other ambiguous failure the comment may exist, so do not post again.
        state.delivered.clear();
        for attempt in 0..2 {
            if attempt != 0 {
                sleep(Duration::from_millis(self.interval_ms)).await;
            }
            if store.get_wake_pr(assistant).ok().flatten().as_ref() != Some(config)
                || !store
                    .get_assistant(assistant)
                    .is_ok_and(|a| a.wake == scv_call_core::WakeMode::GithubComment)
            {
                return failed("GitHub wake PR configuration changed");
            }
            state.last_attempt_ms = Some(now_ms());
            if lock.write(&state).is_err() {
                return failed("GitHub wake delivery state unavailable");
            }
            match post(config).await {
                Ok(()) => {
                    state.target = Some(config.target().to_string());
                    state.delivered = ids.to_vec();
                    // Sending already succeeded; never report failure just to
                    // retry an otherwise successful external side effect.
                    let _ = lock.write(&state);
                    return WakeOutcome::Delivered { subscriptions: 1 };
                }
                Err(PostError::RateLimited) if attempt == 0 => continue,
                Err(PostError::RateLimited) => {
                    return failed(
                        "gh pr comment was rate limited by GitHub twice; wait for the limit to reset before retrying",
                    );
                }
                Err(PostError::TimedOut) => {
                    return failed("gh pr comment timed out; check the PR before retrying");
                }
                Err(_) => {
                    return failed(
                        "gh pr comment failed; check authentication and PR write access before retrying",
                    );
                }
            }
        }
        unreachable!("bounded retry returns on its last attempt")
    }
}

fn gh(config: &WakePrConfig) -> Command {
    let mut command = Command::new(config.gh());
    command
        .env("GH_HOST", "github.com")
        .env("GH_PROMPT_DISABLED", "1")
        .kill_on_drop(true)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

enum PostError {
    Failed,
    RateLimited,
    TimedOut,
}

async fn post(config: &WakePrConfig) -> Result<(), PostError> {
    timeout(COMMENT_TIMEOUT, async {
        let mut command = gh(config);
        command
            .args([
                "pr",
                "comment",
                &config.target().number().to_string(),
                "--repo",
                config.target().repo(),
                "--body-file",
                "-",
            ])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|_| PostError::Failed)?;
        let write_ok = match child.stdin.take() {
            Some(mut stdin) => stdin.write_all(MESSAGE).await.is_ok(),
            None => false,
        };
        let result = child
            .wait_with_output()
            .await
            .map_err(|_| PostError::Failed)?;
        if result.status.success() && write_ok {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&result.stderr);
            if rate_limited(&stderr) {
                Err(PostError::RateLimited)
            } else {
                Err(PostError::Failed)
            }
        }
    })
    .await
    .map_err(|_| PostError::TimedOut)?
}

/// Whether gh rejected the comment for a rate limit, so nothing was posted and
/// one spaced retry is safe. gh reports an API error line as `HTTP <status>:`
/// or `GraphQL:`, optionally after a `gh: ` prefix. A REST limit is HTTP 429;
/// a GraphQL limit comes back as a `GraphQL:` error (HTTP 200) and a secondary
/// limit as HTTP 403 or a `GraphQL:` error, each naming the limit. Only such an
/// error line counts: a warning or other text that merely mentions a rate
/// limit is an ambiguous failure and is not retried.
fn rate_limited(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let line = line.trim();
        let line = line.strip_prefix("gh: ").unwrap_or(line);
        if line.starts_with("HTTP 429:") {
            return true;
        }
        (line.starts_with("HTTP 403:") || line.starts_with("GraphQL:"))
            && (line.contains("API rate limit exceeded") || line.contains("secondary rate limit"))
    })
}

#[cfg(all(test, unix))]
#[path = "github_comment_tests.rs"]
mod tests;
