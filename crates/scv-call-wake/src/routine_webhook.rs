use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::{Client, Method, Url, redirect::Policy};
use scv_call_core::routine::{
    RoutineSendClaim, parse_routine_url, routine_host_allowed, validate_routine_addresses,
};
use scv_call_core::{FileStore, RoutineConfig, StoreError, Task, ValidatedRoutineUrl};
use serde::Serialize;
use tokio::sync::oneshot;

use crate::{WakeOutcome, WakeReport};

type Reported = (WakeOutcome, Option<WakeReport>);

pub(crate) const ROUTINE_INTERVAL_MS: u64 = 15_000;
pub(crate) const PENDING_LIMIT: usize = 100;
pub(crate) const MAX_ATTEMPTS: usize = 5;
pub(crate) const BACKOFF_BASE_MS: u64 = 200;
pub(crate) const ROUTINE_WAKE_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const DNS_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Clone)]
pub(crate) struct RoutineRequest {
    pub method: &'static str,
    pub url: String,
    pub host: String,
    pub port: u16,
    pub addresses: Vec<IpAddr>,
    pub content_type: &'static str,
    pub authorization: String,
    pub body: String,
}

impl fmt::Debug for RoutineRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoutineRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("content_type", &self.content_type)
            .field("authorization", &"<redacted>")
            .field("body", &self.body)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RoutineResponse {
    pub status: Option<u16>,
}

pub(crate) trait RoutineSender: Send + Sync {
    fn send<'a>(
        &'a self,
        request: RoutineRequest,
    ) -> Pin<Box<dyn Future<Output = RoutineResponse> + Send + 'a>>;
}

pub(crate) trait RoutineTime: Send + Sync {
    fn now_ms(&self) -> u64;
    fn sleep<'a>(&'a self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

struct HttpRoutineSender;

impl RoutineSender for HttpRoutineSender {
    fn send<'a>(
        &'a self,
        request: RoutineRequest,
    ) -> Pin<Box<dyn Future<Output = RoutineResponse> + Send + 'a>> {
        Box::pin(async move {
            let RoutineRequest {
                method,
                url,
                host,
                port,
                addresses,
                content_type,
                authorization,
                body,
            } = request;
            let Ok(url) = Url::parse(&url) else {
                return RoutineResponse { status: None };
            };
            let Ok(method) = Method::from_bytes(method.as_bytes()) else {
                return RoutineResponse { status: None };
            };
            let socket_addresses: Vec<SocketAddr> = addresses
                .iter()
                .map(|ip| SocketAddr::new(*ip, port))
                .collect();
            let mut builder = Client::builder()
                .no_proxy()
                .https_only(true)
                .redirect(Policy::none())
                .timeout(REQUEST_TIMEOUT);
            if host.parse::<IpAddr>().is_err() {
                builder = builder.resolve_to_addrs(&host, &socket_addresses);
            }
            let Ok(client) = builder.build() else {
                return RoutineResponse { status: None };
            };
            match client
                .request(method, url)
                .header("content-type", content_type)
                .header("authorization", authorization)
                .body(body)
                .send()
                .await
            {
                Ok(response) => RoutineResponse {
                    status: Some(response.status().as_u16()),
                },
                Err(_) => RoutineResponse { status: None },
            }
        })
    }
}

struct SystemRoutineTime;

impl RoutineTime for SystemRoutineTime {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    fn sleep<'a>(&'a self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(tokio::time::sleep(duration))
    }
}

struct PendingSlot {
    event_id: String,
    waiters: Vec<oneshot::Sender<Reported>>,
}

#[derive(Default)]
struct StateInner {
    pending: VecDeque<PendingSlot>,
    in_flight: VecDeque<PendingSlot>,
    running: bool,
}

struct AssistantState {
    inner: Mutex<StateInner>,
}

impl AssistantState {
    fn new() -> Self {
        Self {
            inner: Mutex::new(StateInner::default()),
        }
    }
}

fn lock_state(state: &AssistantState) -> std::sync::MutexGuard<'_, StateInner> {
    state.inner.lock().unwrap_or_else(|err| err.into_inner())
}

pub(crate) struct RoutineDispatcher {
    sender: Arc<dyn RoutineSender>,
    time: Arc<dyn RoutineTime>,
    logger: Arc<dyn Fn(&str) + Send + Sync>,
    wake_timeout: Duration,
    states: Mutex<HashMap<(PathBuf, String), Arc<AssistantState>>>,
}

impl RoutineDispatcher {
    pub(crate) fn new(
        sender: Arc<dyn RoutineSender>,
        time: Arc<dyn RoutineTime>,
        logger: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Self {
        Self {
            sender,
            time,
            logger,
            wake_timeout: ROUTINE_WAKE_TIMEOUT,
            states: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_wake_timeout(mut self, timeout: Duration) -> Self {
        self.wake_timeout = timeout;
        self
    }

    fn state_for(&self, store: &FileStore, assistant: &str) -> Arc<AssistantState> {
        let mut states = self.states.lock().unwrap_or_else(|err| err.into_inner());
        Arc::clone(
            states
                .entry((store.state_dir().to_path_buf(), assistant.to_string()))
                .or_insert_with(|| Arc::new(AssistantState::new())),
        )
    }

    #[cfg(test)]
    pub(crate) async fn wake_task(
        &self,
        store: &Arc<FileStore>,
        task: &Task,
    ) -> anyhow::Result<WakeOutcome> {
        Ok(self.wake_task_reported(store, task).await?.0)
    }

    pub(crate) async fn wake_task_reported(
        &self,
        store: &Arc<FileStore>,
        task: &Task,
    ) -> anyhow::Result<Reported> {
        if store.get_routine(&task.assistant)?.is_none() {
            return Ok((
                WakeOutcome::Failed {
                    reason: "routine webhook not configured".into(),
                },
                None,
            ));
        }
        let state = self.state_for(store.as_ref(), &task.assistant);
        let (reply, result) = oneshot::channel();
        let spawn = {
            let mut inner = lock_state(&state);
            let StateInner {
                pending, in_flight, ..
            } = &mut *inner;
            if let Some(slot) = pending
                .iter_mut()
                .chain(in_flight.iter_mut())
                .find(|slot| slot.event_id == task.id)
            {
                slot.waiters.push(reply);
            } else {
                if pending.len() >= PENDING_LIMIT {
                    return Ok((
                        WakeOutcome::Failed {
                            reason: "routine wake pending limit reached".into(),
                        },
                        None,
                    ));
                }
                pending.push_back(PendingSlot {
                    event_id: task.id.clone(),
                    waiters: vec![reply],
                });
            }
            if inner.running {
                false
            } else {
                inner.running = true;
                true
            }
        };
        if spawn {
            // The guard exists before the task is first polled, so a worker
            // dropped unpolled (its runtime shut down) still clears `running`.
            let guard = WorkerGuard {
                state: Arc::clone(&state),
                finished: false,
            };
            tokio::spawn(run_routine(
                guard,
                Arc::clone(store),
                task.assistant.clone(),
                Arc::clone(&state),
                Arc::clone(&self.sender),
                Arc::clone(&self.time),
                Arc::clone(&self.logger),
            ));
        }
        match tokio::time::timeout(self.wake_timeout, result).await {
            Ok(Ok(reported)) => Ok(reported),
            Ok(Err(_)) => Ok((
                WakeOutcome::Failed {
                    reason: "routine wake worker stopped".into(),
                },
                None,
            )),
            // The batch stays queued and its retries (spaced by the routine
            // interval) may still deliver it, so this is not a failure.
            Err(_) => Ok((
                WakeOutcome::Pending {
                    reason: "routine wake still queued".into(),
                },
                None,
            )),
        }
    }
}

pub(crate) async fn dispatch_reported(
    store: &Arc<FileStore>,
    task: &Task,
) -> anyhow::Result<Reported> {
    default_dispatcher().wake_task_reported(store, task).await
}

fn default_dispatcher() -> &'static RoutineDispatcher {
    static DISPATCHER: OnceLock<RoutineDispatcher> = OnceLock::new();
    DISPATCHER.get_or_init(|| {
        RoutineDispatcher::new(
            Arc::new(HttpRoutineSender),
            Arc::new(SystemRoutineTime),
            Arc::new(default_logger),
        )
    })
}

async fn resolve_destination(raw: &str) -> Result<ValidatedRoutineUrl, StoreError> {
    let parsed = parse_routine_url(raw)?;
    let addresses = if let Some(ip) = parsed.literal_ip {
        vec![ip]
    } else {
        let lookup = tokio::time::timeout(
            DNS_TIMEOUT,
            tokio::net::lookup_host((parsed.host.as_str(), parsed.port)),
        )
        .await
        .map_err(|_| StoreError::Invalid("bad_webhook_url: Callback must use public HTTPS".into()))?
        .map_err(|_| {
            StoreError::Invalid("bad_webhook_url: Callback must use public HTTPS".into())
        })?;
        lookup.map(|address| address.ip()).collect()
    };
    validate_routine_addresses(&addresses)?;
    Ok(ValidatedRoutineUrl {
        url: parsed.url,
        host: parsed.host,
        port: parsed.port,
        addresses,
    })
}

fn log(logger: &Arc<dyn Fn(&str) + Send + Sync>, message: &str) {
    logger.as_ref()(message);
}

pub(crate) fn routine_log_line(message: &str) -> String {
    format!(
        "scv-call-wake: {}",
        crate::mcp_events::escape_control(message)
    )
}

fn default_logger(message: &str) {
    eprintln!("{}", routine_log_line(message));
}

fn disabled_reason(status: u16) -> String {
    format!("routine disabled after HTTP {status}; update it with scv-call assistant routine set")
}

fn fail_pending(state: &AssistantState, reason: &str) {
    let slots = {
        let mut inner = lock_state(state);
        inner.running = false;
        let mut slots = std::mem::take(&mut inner.pending);
        slots.append(&mut inner.in_flight);
        slots
    };
    let outcome = WakeOutcome::Failed {
        reason: reason.to_string(),
    };
    for slot in slots {
        for waiter in slot.waiters {
            let _ = waiter.send((outcome.clone(), None));
        }
    }
}

fn routine_body(agent_id: &str, pending: usize) -> String {
    #[derive(Serialize)]
    struct Body<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        #[serde(rename = "agentId")]
        agent_id: &'a str,
        pending: usize,
        #[serde(rename = "roomIds")]
        room_ids: [&'static str; 0],
        hint: &'static str,
    }
    serde_json::to_string(&Body {
        kind: "scv-call-relay.wake",
        agent_id,
        pending,
        // Keep the wire field; task wake batches have no room IDs.
        room_ids: [],
        hint: "call get_assignment",
    })
    .expect("routine body serializes")
}

/// Resets the worker flag if the worker future is dropped (runtime shutdown,
/// cancellation) or panics before it finishes normally. Without this the
/// assistant's state keeps `running = true` with no worker, so every later wake
/// only queues behind a worker that no longer exists and times out as Pending.
struct WorkerGuard {
    state: Arc<AssistantState>,
    finished: bool,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if !self.finished {
            fail_pending(&self.state, "routine wake worker stopped");
        }
    }
}

async fn run_routine(
    mut guard: WorkerGuard,
    store: Arc<FileStore>,
    assistant: String,
    state: Arc<AssistantState>,
    sender: Arc<dyn RoutineSender>,
    time: Arc<dyn RoutineTime>,
    logger: Arc<dyn Fn(&str) + Send + Sync>,
) {
    run_routine_loop(store, assistant, state, sender, time, logger).await;
    // Every return from the loop has already cleared `running` under the lock.
    guard.finished = true;
}

async fn run_routine_loop(
    store: Arc<FileStore>,
    assistant: String,
    state: Arc<AssistantState>,
    sender: Arc<dyn RoutineSender>,
    time: Arc<dyn RoutineTime>,
    logger: Arc<dyn Fn(&str) + Send + Sync>,
) {
    loop {
        let empty = {
            let mut inner = lock_state(&state);
            if inner.pending.is_empty() {
                inner.running = false;
                true
            } else {
                false
            }
        };
        if empty {
            return;
        }
        let config = match store.get_routine(&assistant) {
            Ok(Some(config)) => config,
            Ok(None) => {
                fail_pending(&state, "routine webhook not configured");
                return;
            }
            Err(_) => {
                fail_pending(&state, "routine webhook configuration unavailable");
                return;
            }
        };
        match store.routine_disabled_status(&assistant, &config) {
            Ok(Some(status)) => {
                fail_pending(&state, &disabled_reason(status));
                return;
            }
            Ok(None) => {}
            Err(_) => {
                fail_pending(&state, "routine wake state unavailable");
                return;
            }
        }
        let destination = match resolve_destination(&config.url).await {
            Ok(destination) => destination,
            Err(_) => {
                log(&logger, "routine wake destination_rejected");
                fail_pending(&state, "routine wake destination_rejected");
                return;
            }
        };
        if !routine_host_allowed(&destination.host) {
            log(&logger, "routine wake destination_rejected");
            fail_pending(&state, "routine wake destination_rejected");
            return;
        }
        let (pending, task_ids) = {
            let mut inner = lock_state(&state);
            if inner.pending.is_empty() {
                inner.running = false;
                return;
            }
            inner.in_flight = std::mem::take(&mut inner.pending);
            let ids = inner
                .in_flight
                .iter()
                .map(|slot| slot.event_id.as_str())
                .collect::<Vec<_>>()
                .join(",");
            (inner.in_flight.len(), ids)
        };
        let body = routine_body(&assistant, pending);
        let mut report = None;
        let outcome = match deliver_batch(
            &store,
            &assistant,
            &task_ids,
            &config,
            &body,
            &sender,
            &time,
            &logger,
            &mut report,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(_) => WakeOutcome::Failed {
                reason: "routine wake state unavailable".into(),
            },
        };
        let delivered_slots = std::mem::take(&mut lock_state(&state).in_flight);
        for slot in delivered_slots {
            for waiter in slot.waiters {
                let _ = waiter.send((outcome.clone(), report.clone()));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn deliver_batch(
    store: &Arc<FileStore>,
    assistant: &str,
    task_ids: &str,
    config: &RoutineConfig,
    body: &str,
    sender: &Arc<dyn RoutineSender>,
    time: &Arc<dyn RoutineTime>,
    logger: &Arc<dyn Fn(&str) + Send + Sync>,
    report: &mut Option<WakeReport>,
) -> anyhow::Result<WakeOutcome> {
    for attempt in 1..=MAX_ATTEMPTS {
        if attempt > 1 {
            let backoff_ms = BACKOFF_BASE_MS << (attempt - 2);
            time.sleep(Duration::from_millis(backoff_ms)).await;
        }
        let destination = loop {
            let destination = match resolve_destination(&config.url).await {
                Ok(destination) => destination,
                Err(_) => {
                    log(logger, "routine wake destination_rejected");
                    return Ok(WakeOutcome::Failed {
                        reason: "routine wake destination_rejected".into(),
                    });
                }
            };
            match store.claim_routine_send(assistant, config, time.now_ms(), ROUTINE_INTERVAL_MS)? {
                RoutineSendClaim::Allowed => break destination,
                RoutineSendClaim::Wait { remaining_ms } => {
                    time.sleep(Duration::from_millis(remaining_ms)).await;
                }
                RoutineSendClaim::Disabled { status } => {
                    return Ok(WakeOutcome::Failed {
                        reason: disabled_reason(status),
                    });
                }
                RoutineSendClaim::ConfigChanged => {
                    return Ok(WakeOutcome::Failed {
                        reason: "routine wake configuration changed".into(),
                    });
                }
            }
        };
        let host = crate::mcp_events::escape_control(&destination.host);
        let request = RoutineRequest {
            method: "POST",
            url: destination.url,
            host: destination.host,
            port: destination.port,
            addresses: destination.addresses,
            content_type: "application/json",
            authorization: format!("Bearer {}", config.key),
            body: body.to_string(),
        };
        let started = std::time::Instant::now();
        let response = sender.send(request).await;
        let error = response.status.is_none().then_some("transport_error");
        eprintln!(
            "{}",
            crate::attempt_log_line(
                "routine",
                assistant,
                task_ids,
                "-",
                attempt as u32,
                &host,
                response.status,
                error,
                started.elapsed().as_millis(),
            )
        );
        *report = Some(WakeReport {
            host,
            status: response.status,
            error,
            attempts: attempt as u32,
        });
        if response
            .status
            .is_some_and(|status| (200..=299).contains(&status))
        {
            return Ok(WakeOutcome::Delivered { subscriptions: 1 });
        }
        let terminal = response
            .status
            .is_some_and(|status| status != 429 && status != 503);
        if terminal || attempt == MAX_ATTEMPTS {
            let reason = match response.status {
                // Any received status is reported as one: HTTP clients
                // accept codes up to 999, and it is not a transport error.
                Some(status) => format!("routine wake status={status}"),
                _ => "routine wake transport_error".to_string(),
            };
            log(logger, &reason);
            if matches!(response.status, Some(400 | 401 | 403 | 404)) {
                store.disable_routine(assistant, config, response.status.unwrap())?;
            }
            return Ok(WakeOutcome::Failed { reason });
        }
    }
    Ok(WakeOutcome::Failed {
        reason: "routine wake transport_error".into(),
    })
}
