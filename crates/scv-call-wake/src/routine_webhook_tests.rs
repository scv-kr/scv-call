use crate::WakeOutcome;
use crate::routine_webhook::{
    RoutineDispatcher, RoutineRequest, RoutineResponse, RoutineSender, RoutineTime,
    routine_log_line,
};
use scv_call_core::{FileStore, NewTask, Task, TaskKind, WakeMode};
use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let id = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "scv-call-wake-routine-test-{}-{nanos}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct AllowlistGuard {
    previous: Option<String>,
}

impl AllowlistGuard {
    fn new(value: &str) -> Self {
        let previous = std::env::var("SCV_CALL_ROUTINE_HOST_ALLOWLIST").ok();
        unsafe {
            std::env::set_var("SCV_CALL_ROUTINE_HOST_ALLOWLIST", value);
        }
        Self { previous }
    }
}

impl Drop for AllowlistGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => unsafe {
                std::env::set_var("SCV_CALL_ROUTINE_HOST_ALLOWLIST", value);
            },
            None => unsafe {
                std::env::remove_var("SCV_CALL_ROUTINE_HOST_ALLOWLIST");
            },
        }
    }
}

struct FakeTime {
    now: AtomicU64,
    sleeps: Mutex<Vec<u64>>,
}

impl FakeTime {
    fn new() -> Self {
        Self {
            now: AtomicU64::new(1_700_000_000_000),
            sleeps: Mutex::new(Vec::new()),
        }
    }

    fn now(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
}

impl RoutineTime for FakeTime {
    fn now_ms(&self) -> u64 {
        self.now()
    }

    fn sleep<'a>(&'a self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            self.sleeps
                .lock()
                .unwrap()
                .push(duration.as_millis() as u64);
            self.now
                .fetch_add(duration.as_millis() as u64, Ordering::SeqCst);
            tokio::task::yield_now().await;
        })
    }
}

struct FakeSender {
    time: Arc<FakeTime>,
    responses: Mutex<VecDeque<RoutineResponse>>,
    requests: Mutex<Vec<(RoutineRequest, u64)>>,
    gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    active: AtomicUsize,
    max_active: AtomicUsize,
}

impl FakeSender {
    fn new(time: Arc<FakeTime>, responses: &[Option<u16>]) -> Self {
        Self {
            time,
            responses: Mutex::new(
                responses
                    .iter()
                    .map(|status| RoutineResponse { status: *status })
                    .collect(),
            ),
            requests: Mutex::new(Vec::new()),
            gate: Mutex::new(None),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
        }
    }

    fn requests(&self) -> Vec<(RoutineRequest, u64)> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|(request, at)| (request.clone(), *at))
            .collect()
    }
}

impl RoutineSender for FakeSender {
    fn send<'a>(
        &'a self,
        request: RoutineRequest,
    ) -> Pin<Box<dyn Future<Output = RoutineResponse> + Send + 'a>> {
        Box::pin(async move {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            self.requests
                .lock()
                .unwrap()
                .push((request, self.time.now()));
            let gate = self.gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.notified().await;
            }
            tokio::task::yield_now().await;
            let response = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(RoutineResponse { status: Some(200) });
            self.active.fetch_sub(1, Ordering::SeqCst);
            response
        })
    }
}

type Setup = (
    TempDir,
    Arc<FileStore>,
    Arc<FakeTime>,
    Arc<FakeSender>,
    Arc<Mutex<Vec<String>>>,
);

fn setup() -> Setup {
    let tmp = TempDir::new();
    let state = tmp.path.join("state");
    let workspace = tmp.path.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let store = Arc::new(FileStore::open(&state).unwrap());
    store
        .set_routine("grok", "https://8.8.8.8/hook", "secret-key")
        .unwrap();
    let time = Arc::new(FakeTime::new());
    let sender = Arc::new(FakeSender::new(Arc::clone(&time), &[]));
    let logs = Arc::new(Mutex::new(Vec::new()));
    (tmp, store, time, sender, logs)
}

fn dispatcher_for(
    sender: &Arc<FakeSender>,
    time: &Arc<FakeTime>,
    logs: &Arc<Mutex<Vec<String>>>,
) -> RoutineDispatcher {
    let logs = Arc::clone(logs);
    RoutineDispatcher::new(
        Arc::clone(sender) as Arc<dyn RoutineSender>,
        Arc::clone(time) as Arc<dyn RoutineTime>,
        Arc::new(move |message: &str| {
            logs.lock().unwrap().push(message.to_string());
        }),
    )
}

fn make_task(store: &FileStore, workspace: &Path, assistant: &str) -> Task {
    store
        .create(NewTask {
            assistant: assistant.to_string(),
            kind: TaskKind::Review,
            workspace: workspace.to_path_buf(),
            instructions: "review".into(),
        })
        .unwrap()
}

#[test]
fn routine_request_format_is_delivered_and_key_is_redacted() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _env = AllowlistGuard::new("8.8.8.8");
    let (tmp, store, time, sender, logs) = setup();
    let dispatcher = dispatcher_for(&sender, &time, &logs);
    let task = make_task(&store, &tmp.path.join("workspace"), "grok");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let outcome = runtime
        .block_on(dispatcher.wake_task(&store, &task))
        .unwrap();
    assert_eq!(outcome, WakeOutcome::Delivered { subscriptions: 1 });
    let requests = sender.requests();
    assert_eq!(requests.len(), 1);
    let (request, _) = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.url, "https://8.8.8.8/hook");
    assert_eq!(request.content_type, "application/json");
    assert_eq!(request.authorization, "Bearer secret-key");
    assert_eq!(
        request.body,
        r#"{"type":"scv-call-relay.wake","agentId":"grok","pending":1,"roomIds":[],"hint":"call get_assignment"}"#
    );
    assert!(!format!("{request:?}").contains("secret-key"));
    assert!(logs.lock().unwrap().is_empty());
}

#[test]
fn routine_serializes_and_spaces_requests_by_fifteen_seconds() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _env = AllowlistGuard::new("8.8.8.8");
    let (tmp, store, time, sender, logs) = setup();
    let dispatcher = dispatcher_for(&sender, &time, &logs);
    let workspace = tmp.path.join("workspace");
    let first = make_task(&store, &workspace, "grok");
    let second = make_task(&store, &workspace, "grok");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    assert_eq!(
        runtime
            .block_on(dispatcher.wake_task(&store, &first))
            .unwrap(),
        WakeOutcome::Delivered { subscriptions: 1 }
    );
    assert_eq!(
        runtime
            .block_on(dispatcher.wake_task(&store, &second))
            .unwrap(),
        WakeOutcome::Delivered { subscriptions: 1 }
    );
    let requests = sender.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].1 - requests[0].1 >= 15_000);
    assert_eq!(sender.max_active.load(Ordering::SeqCst), 1);
}

#[test]
fn routine_spacing_is_persisted_across_file_stores() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _env = AllowlistGuard::new("8.8.8.8");
    let (tmp, store, time, sender, logs) = setup();
    let store_two = Arc::new(FileStore::open(&tmp.path.join("state")).unwrap());
    let dispatcher_one = dispatcher_for(&sender, &time, &logs);
    let dispatcher_two = dispatcher_for(&sender, &time, &logs);
    let workspace = tmp.path.join("workspace");
    let first = make_task(&store, &workspace, "grok");
    let second = make_task(&store_two, &workspace, "grok");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    assert_eq!(
        runtime
            .block_on(dispatcher_one.wake_task(&store, &first))
            .unwrap(),
        WakeOutcome::Delivered { subscriptions: 1 }
    );
    assert_eq!(
        runtime
            .block_on(dispatcher_two.wake_task(&store_two, &second))
            .unwrap(),
        WakeOutcome::Delivered { subscriptions: 1 }
    );
    let requests = sender.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].1 - requests[0].1, 15_000);
    assert!(time.sleeps.lock().unwrap().contains(&15_000));
    let state = std::fs::read_to_string(store.state_dir().join("routine_state.json")).unwrap();
    assert!(!state.contains("secret-key"));
}

#[test]
fn routine_memory_state_is_scoped_by_state_dir() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _env = AllowlistGuard::new("8.8.8.8");
    let tmp_a = TempDir::new();
    let tmp_b = TempDir::new();
    let workspace_a = tmp_a.path.join("workspace");
    let workspace_b = tmp_b.path.join("workspace");
    std::fs::create_dir_all(&workspace_a).unwrap();
    std::fs::create_dir_all(&workspace_b).unwrap();
    let store_a = Arc::new(FileStore::open(&tmp_a.path.join("state")).unwrap());
    let store_b = Arc::new(FileStore::open(&tmp_b.path.join("state")).unwrap());
    for store in [&store_a, &store_b] {
        store
            .set_routine("grok", "https://8.8.8.8/hook", "secret-key")
            .unwrap();
    }
    let time = Arc::new(FakeTime::new());
    let sender = Arc::new(FakeSender::new(Arc::clone(&time), &[]));
    let logs = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = dispatcher_for(&sender, &time, &logs);
    let task_a = make_task(&store_a, &workspace_a, "grok");
    let task_b = make_task(&store_b, &workspace_b, "grok");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    assert_eq!(
        runtime
            .block_on(dispatcher.wake_task(&store_a, &task_a))
            .unwrap(),
        WakeOutcome::Delivered { subscriptions: 1 }
    );
    assert_eq!(
        runtime
            .block_on(dispatcher.wake_task(&store_b, &task_b))
            .unwrap(),
        WakeOutcome::Delivered { subscriptions: 1 }
    );
    let requests = sender.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].1, requests[1].1);
    assert!(time.sleeps.lock().unwrap().is_empty());
}

#[test]
fn routine_503_retries_five_times_then_fails_once_without_leaking_key() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _env = AllowlistGuard::new("8.8.8.8");
    let (tmp, store, time, sender, logs) = setup();
    *sender.responses.lock().unwrap() =
        VecDeque::from(vec![RoutineResponse { status: Some(503) }; 5]);
    let dispatcher = dispatcher_for(&sender, &time, &logs);
    let task = make_task(&store, &tmp.path.join("workspace"), "grok");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let outcome = runtime
        .block_on(dispatcher.wake_task(&store, &task))
        .unwrap();
    assert_eq!(
        outcome,
        WakeOutcome::Failed {
            reason: "routine wake status=503".into()
        }
    );
    let requests = sender.requests();
    assert_eq!(requests.len(), 5);
    for pair in requests.windows(2) {
        assert!(pair[1].1 - pair[0].1 >= 15_000);
    }
    let logs = logs.lock().unwrap();
    assert_eq!(*logs, vec!["routine wake status=503".to_string()]);
    let joined = logs.join("\n");
    assert!(!joined.contains("secret-key"));
    assert!(!joined.contains("8.8.8.8"));
}

#[test]
fn routine_terminal_failures_do_not_retry_and_401_disables_same_config() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _env = AllowlistGuard::new("8.8.8.8");
    let (tmp, store, time, sender, logs) = setup();
    *sender.responses.lock().unwrap() = VecDeque::from(vec![
        RoutineResponse { status: Some(401) },
        RoutineResponse { status: Some(500) },
        RoutineResponse { status: Some(204) },
    ]);
    let dispatcher = dispatcher_for(&sender, &time, &logs);
    let store_two = Arc::new(FileStore::open(&tmp.path.join("state")).unwrap());
    let dispatcher_two = dispatcher_for(&sender, &time, &logs);
    let workspace = tmp.path.join("workspace");
    let first = make_task(&store, &workspace, "grok");
    let second = make_task(&store, &workspace, "grok");
    let third = make_task(&store, &workspace, "grok");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    assert_eq!(
        runtime
            .block_on(dispatcher.wake_task(&store, &first))
            .unwrap(),
        WakeOutcome::Failed {
            reason: "routine wake status=401".into()
        }
    );
    assert_eq!(sender.requests().len(), 1);
    assert_eq!(
        runtime
            .block_on(dispatcher_two.wake_task(&store_two, &second))
            .unwrap(),
        WakeOutcome::Failed {
            reason:
                "routine disabled after HTTP 401; update it with scv-call assistant routine set"
                    .into()
        }
    );
    assert_eq!(sender.requests().len(), 1);
    store
        .set_routine("grok", "https://8.8.8.8/hook", "replacement-key")
        .unwrap();
    let store_three = Arc::new(FileStore::open(&tmp.path.join("state")).unwrap());
    let dispatcher_three = dispatcher_for(&sender, &time, &logs);
    assert_eq!(
        runtime
            .block_on(dispatcher_three.wake_task(&store_three, &third))
            .unwrap(),
        WakeOutcome::Failed {
            reason: "routine wake status=500".into()
        }
    );
    assert_eq!(sender.requests().len(), 2);
    let fourth = make_task(&store, &workspace, "grok");
    assert_eq!(
        runtime
            .block_on(dispatcher_three.wake_task(&store_three, &fourth))
            .unwrap(),
        WakeOutcome::Delivered { subscriptions: 1 }
    );
    let requests = sender.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].0.authorization, "Bearer replacement-key");
    let logs = logs.lock().unwrap();
    assert_eq!(
        *logs,
        vec![
            "routine wake status=401".to_string(),
            "routine wake status=500".to_string()
        ]
    );
}

#[test]
fn routine_missing_response_is_a_failure() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _env = AllowlistGuard::new("8.8.8.8");
    let (tmp, store, time, sender, logs) = setup();
    *sender.responses.lock().unwrap() = VecDeque::from(vec![RoutineResponse { status: None }; 5]);
    let dispatcher = dispatcher_for(&sender, &time, &logs);
    let task = make_task(&store, &tmp.path.join("workspace"), "grok");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let outcome = runtime
        .block_on(dispatcher.wake_task(&store, &task))
        .unwrap();
    assert_eq!(
        outcome,
        WakeOutcome::Failed {
            reason: "routine wake transport_error".into()
        }
    );
    assert_eq!(sender.requests().len(), 5);
    assert_eq!(
        *logs.lock().unwrap(),
        vec!["routine wake transport_error".to_string()]
    );
}

#[test]
fn routine_without_configuration_fails_with_reason() {
    let tmp = TempDir::new();
    let workspace = tmp.path.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let store = Arc::new(FileStore::open(&tmp.path.join("state")).unwrap());
    let task = make_task(&store, &workspace, "grok");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let outcome = runtime
        .block_on(crate::wake(&store, WakeMode::RoutineWebhook, &task))
        .unwrap();
    assert_eq!(
        outcome,
        WakeOutcome::Failed {
            reason: "routine webhook not configured".into()
        }
    );
}

#[test]
fn routine_set_same_config_and_clear_reset_persisted_state() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _env = AllowlistGuard::new("8.8.8.8");
    let (_tmp, store, time, _sender, _logs) = setup();
    let config = store.get_routine("grok").unwrap().unwrap();
    assert_eq!(
        store
            .claim_routine_send("grok", &config, time.now(), 15_000)
            .unwrap(),
        scv_call_core::routine::RoutineSendClaim::Allowed
    );
    store.disable_routine("grok", &config, 401).unwrap();
    assert_eq!(
        store.routine_disabled_status("grok", &config).unwrap(),
        Some(401)
    );

    store
        .set_routine("grok", "https://8.8.8.8/hook", "secret-key")
        .unwrap();
    assert_eq!(
        store.routine_disabled_status("grok", &config).unwrap(),
        None
    );
    assert_eq!(
        store
            .claim_routine_send("grok", &config, time.now(), 15_000)
            .unwrap(),
        scv_call_core::routine::RoutineSendClaim::Allowed
    );

    store.disable_routine("grok", &config, 403).unwrap();
    assert!(store.clear_routine("grok").unwrap());
    let state_path = store
        .state_dir()
        .join(scv_call_core::routine::ROUTINE_STATE_FILE);
    let state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state_path).unwrap()).unwrap();
    assert!(state.get("grok").is_none());
}

#[test]
fn routine_clock_rollback_resets_spacing_and_persists_it() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _env = AllowlistGuard::new("8.8.8.8");
    let (_tmp, store, _time, _sender, _logs) = setup();
    let config = store.get_routine("grok").unwrap().unwrap();
    assert_eq!(
        store
            .claim_routine_send("grok", &config, 1_700_000_000_000, 15_000)
            .unwrap(),
        scv_call_core::routine::RoutineSendClaim::Allowed
    );
    assert_eq!(
        store
            .claim_routine_send("grok", &config, 1_000, 15_000)
            .unwrap(),
        scv_call_core::routine::RoutineSendClaim::Wait {
            remaining_ms: 15_000
        }
    );
    let state_path = store
        .state_dir()
        .join(scv_call_core::routine::ROUTINE_STATE_FILE);
    let state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(state["grok"]["last_sent_ms"], 1_000);
    assert_eq!(
        store
            .claim_routine_send("grok", &config, 1_000, 15_000)
            .unwrap(),
        scv_call_core::routine::RoutineSendClaim::Wait {
            remaining_ms: 15_000
        }
    );
    assert_eq!(
        store
            .claim_routine_send("grok", &config, 16_000, 15_000)
            .unwrap(),
        scv_call_core::routine::RoutineSendClaim::Allowed
    );
}

#[test]
fn routine_wake_times_out_when_sender_never_returns() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _env = AllowlistGuard::new("8.8.8.8");
    let (tmp, store, time, sender, logs) = setup();
    *sender.gate.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
    let dispatcher =
        dispatcher_for(&sender, &time, &logs).with_wake_timeout(Duration::from_millis(50));
    let task = make_task(&store, &tmp.path.join("workspace"), "grok");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // The sender gate is never released. Assert the configured timeout's
    // outcome; the outer timeout only guards against a deadlock.
    let outcome = runtime
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(10), dispatcher.wake_task(&store, &task)).await
        })
        .expect("wake_task must be bounded")
        .unwrap();
    assert_eq!(
        outcome,
        WakeOutcome::Pending {
            reason: "routine wake still queued".into()
        }
    );
}

#[test]
fn routine_log_line_escapes_control_characters() {
    let line = routine_log_line("routine wake bad\nnext\u{1b}[31m");
    assert!(line.starts_with("scv-call-wake: routine wake bad\\nnext"));
    assert!(!line.contains('\n'));
    assert!(!line.contains('\u{1b}'));
}

#[test]
fn routine_worker_dropped_before_first_poll_does_not_stall_later_wakes() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _env = AllowlistGuard::new("8.8.8.8");
    let (tmp, store, time, sender, logs) = setup();
    let dispatcher =
        dispatcher_for(&sender, &time, &logs).with_wake_timeout(Duration::from_millis(300));
    let workspace = tmp.path.join("workspace");
    let first = make_task(&store, &workspace, "grok");
    {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let mut wake = std::pin::pin!(dispatcher.wake_task(&store, &first));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(wake.as_mut().poll(&mut cx).is_pending());
    }
    assert!(sender.requests().is_empty());
    let second = make_task(&store, &workspace, "grok");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let outcome = runtime
        .block_on(dispatcher.wake_task(&store, &second))
        .unwrap();
    assert_eq!(outcome, WakeOutcome::Delivered { subscriptions: 1 });
}

#[test]
fn routine_worker_dropped_with_runtime_does_not_stall_later_wakes() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _env = AllowlistGuard::new("8.8.8.8");
    let (tmp, store, time, sender, logs) = setup();
    *sender.gate.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
    let dispatcher =
        dispatcher_for(&sender, &time, &logs).with_wake_timeout(Duration::from_millis(300));
    let workspace = tmp.path.join("workspace");
    let first = make_task(&store, &workspace, "grok");
    let second = make_task(&store, &workspace, "grok");
    {
        // The worker blocks inside send; a second wake queues behind it. Then the
        // runtime goes away and cancels the worker mid-flight.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for task in [&first, &second] {
            let outcome = runtime
                .block_on(dispatcher.wake_task(&store, task))
                .unwrap();
            assert_eq!(
                outcome,
                WakeOutcome::Pending {
                    reason: "routine wake still queued".into()
                }
            );
        }
        drop(runtime);
    }
    *sender.gate.lock().unwrap() = None;
    let third = make_task(&store, &workspace, "grok");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let outcome = runtime
        .block_on(dispatcher.wake_task(&store, &third))
        .unwrap();
    assert_eq!(
        outcome,
        WakeOutcome::Delivered { subscriptions: 1 },
        "a cancelled worker must not leave the assistant marked running"
    );
}

#[path = "routine_in_flight_tests.rs"]
mod in_flight_tests;

#[test]
fn routine_status_outside_the_standard_range_is_reported_as_a_status() {
    // HTTP clients accept status codes up to 999. A received status is not
    // a transport error, and the reason must not say so.
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _env = AllowlistGuard::new("8.8.8.8");
    let (tmp, store, time, sender, logs) = setup();
    *sender.responses.lock().unwrap() = VecDeque::from(vec![RoutineResponse { status: Some(600) }]);
    let dispatcher = dispatcher_for(&sender, &time, &logs);
    let task = make_task(&store, &tmp.path.join("workspace"), "grok");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let outcome = runtime
        .block_on(dispatcher.wake_task(&store, &task))
        .unwrap();
    assert_eq!(
        outcome,
        WakeOutcome::Failed {
            reason: "routine wake status=600".into()
        }
    );
    assert_eq!(sender.requests().len(), 1);
    assert_eq!(
        *logs.lock().unwrap(),
        vec!["routine wake status=600".to_string()]
    );
}
