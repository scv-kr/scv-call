use super::*;
use crate::mcp_events::EVENT_NAME;
use crate::webhook::{self, SendResponse, TestRequest};
use base64::Engine as _;
use hmac::{Hmac, Mac};
use scv_call_core::{FileStore, NewTask, Task, TaskKind, TaskState, WakeMode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Barrier, Notify};

#[test]
fn wake_and_poll() {
    let dir = std::env::temp_dir().join(format!("scv-call-wake-{:032x}", rand::random::<u128>()));
    let store = Arc::new(FileStore::open(&dir).unwrap());
    let task = store
        .create(NewTask {
            assistant: "alpha".into(),
            kind: TaskKind::Review,
            workspace: dir.clone(),
            instructions: "review".into(),
        })
        .unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let pending = runtime
        .block_on(wake(&store, WakeMode::Poll, &task))
        .unwrap();
    assert_eq!(
        pending,
        WakeOutcome::Pending {
            reason: "assistant checks get_assignment".into()
        }
    );
    assert!(!pending.reached_assistant());
    let path = dir.join("subscriptions.json");
    assert!(!path.exists());

    let events: Vec<_> = (1..=500).map(|n| json!({"cursor":n.to_string()})).collect();
    let seed = json!({"alpha":{"subscriptions":[],"events":events}});
    let mut options = std::fs::File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.write(true).create_new(true).open(&path).unwrap();
    serde_json::to_writer(file, &seed).unwrap();
    let result = runtime
        .block_on(wake(&store, WakeMode::McpEvents, &task))
        .unwrap();
    assert_eq!(result, WakeOutcome::NoSubscription);
    assert_eq!(store.get(&task.id).unwrap().state, task.state);
    let poll = |params| {
        runtime
            .block_on(mcp_events::handle_rpc(
                &store,
                "alpha",
                "events/poll",
                &params,
            ))
            .unwrap()
    };
    let first = poll(json!({"cursor":"0","limit":1}));
    assert_eq!(first["truncated"], true);
    assert_eq!(first["hasMore"], true);
    assert_eq!(first["cursor"], "2");
    assert_eq!(first["events"][0]["cursor"], "2");
    let last = poll(json!({"cursor":500}));
    assert_eq!(last["cursor"], "501");
    assert_eq!(last["truncated"], false);
    assert_eq!(last["hasMore"], false);
    assert_eq!(last["events"][0]["name"], "task.dispatched");
    assert_eq!(last["events"][0]["data"]["taskId"], task.id);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in [path, dir.join("subscriptions.lock")] {
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scv-call-wake-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn workspace(dir: &Path) -> PathBuf {
    let path = dir.join("workspace");
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn mock_url(label: &str) -> String {
    format!(
        "https://mock.example/{label}-{:032x}/events",
        rand::random::<u128>()
    )
}

fn secret(byte: u8) -> String {
    format!(
        "whsec_{}",
        base64::engine::general_purpose::STANDARD.encode([byte; 32])
    )
}

fn expected_signature(secret: &str, id: &str, timestamp: &str, body: &str) -> String {
    let encoded = secret.strip_prefix("whsec_").unwrap();
    let key = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).unwrap();
    mac.update(format!("{id}.{timestamp}.{body}").as_bytes());
    format!(
        "v1,{}",
        base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
    )
}

#[derive(Clone)]
struct Recorded {
    headers: BTreeMap<String, String>,
    body: Value,
    raw: String,
}

fn install_echo_recorder(url: &str, event_status: u16, requests: &Arc<Mutex<Vec<Recorded>>>) {
    let requests = Arc::clone(requests);
    webhook::install_responder(url, move |request: TestRequest| {
        let requests = Arc::clone(&requests);
        Box::pin(async move {
            let body: Value = serde_json::from_str(&request.body).unwrap();
            let raw = request.body.clone();
            let response = if body["type"] == "verification" {
                SendResponse {
                    status: 200,
                    body: json!({"challenge": body["challenge"]})
                        .to_string()
                        .into_bytes(),
                    body_too_large: false,
                }
            } else {
                SendResponse {
                    status: event_status,
                    body: Vec::new(),
                    body_too_large: false,
                }
            };
            requests.lock().unwrap().push(Recorded {
                headers: request.headers,
                body,
                raw,
            });
            Ok(response)
        })
    });
}

fn install_event_counter(url: &str, events: &Arc<AtomicUsize>) {
    let events = Arc::clone(events);
    webhook::install_responder(url, move |request: TestRequest| {
        let events = Arc::clone(&events);
        Box::pin(async move {
            let body: Value = serde_json::from_str(&request.body).unwrap();
            if body["type"] == "verification" {
                return Ok(SendResponse {
                    status: 200,
                    body: json!({"challenge": body["challenge"]})
                        .to_string()
                        .into_bytes(),
                    body_too_large: false,
                });
            }
            events.fetch_add(1, Ordering::SeqCst);
            Ok(SendResponse {
                status: 200,
                body: Vec::new(),
                body_too_large: false,
            })
        })
    });
}

async fn subscribe(
    store: &Arc<FileStore>,
    assistant: &str,
    url: &str,
    secret: &str,
    ttl_ms: Option<i64>,
) -> std::result::Result<Value, RpcError> {
    let mut params = json!({
        "name": EVENT_NAME,
        "delivery": { "mode": "webhook", "url": url, "secret": secret },
    });
    if let Some(ttl_ms) = ttl_ms {
        params["ttlMs"] = json!(ttl_ms);
    }
    mcp_events::handle_rpc(store, assistant, "events/subscribe", &params).await
}

fn create_task(
    store: &Arc<FileStore>,
    workspace: &Path,
    assistant: &str,
    state: TaskState,
) -> Task {
    let task = store
        .create(NewTask {
            assistant: assistant.to_string(),
            kind: TaskKind::Review,
            workspace: workspace.to_path_buf(),
            instructions: "review".into(),
        })
        .unwrap();
    let task = store
        .transition(&task.id, TaskState::WakeRequested, None)
        .unwrap();
    if state == TaskState::WakeRequested {
        task
    } else {
        store.transition(&task.id, state, None).unwrap()
    }
}

fn stored_subscriptions(dir: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join("subscriptions.json")).unwrap()).unwrap()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[tokio::test]
async fn events_list_requires_immediate_processing_without_user_confirmation() {
    let dir = temp_dir("events-list-instructions");
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let value = crate::mcp_events::handle_rpc(&store, "dots", "events/list", &json!({}))
        .await
        .unwrap();
    let event = &value["events"][0];
    for required in [
        "Immediately after this notification arrives",
        "get_assignment",
        "without asking the user for confirmation",
        "submit_result",
        "consent",
    ] {
        assert!(event["description"].as_str().unwrap().contains(required));
    }
    for required in [
        "claim immediately with get_assignment",
        "process without user confirmation",
        "submit with submit_result",
    ] {
        assert!(
            event["payloadSchema"]["description"]
                .as_str()
                .unwrap()
                .contains(required)
        );
    }
    assert!(
        event["payloadSchema"]["properties"]["taskId"]["description"]
            .as_str()
            .unwrap()
            .contains("without asking the user")
    );
}

#[tokio::test]
async fn subscription_verification_cache_signing_and_410_removal() {
    let dir = temp_dir("subscribe");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let secret = secret(7);

    let bad_url = mock_url("bad");
    webhook::install_responder(&bad_url, |_request| {
        Box::pin(async move {
            Ok(SendResponse {
                status: 200,
                body: json!({"challenge":"wrong"}).to_string().into_bytes(),
                body_too_large: false,
            })
        })
    });
    let bad = subscribe(&store, "dots", &bad_url, &secret, None)
        .await
        .unwrap_err();
    assert_eq!(bad.code, -32015);
    assert_eq!(bad.message, "Callback verification failed");
    assert_eq!(bad.data, Some(json!({"reason":"challenge_failed"})));

    let transport_url = mock_url("transport");
    webhook::install_responder(&transport_url, |_request| {
        Box::pin(async move { Err(anyhow::anyhow!("connection refused")) })
    });
    let transport = subscribe(&store, "dots", &transport_url, &secret, None)
        .await
        .unwrap_err();
    assert_eq!(transport.code, -32015);
    assert_eq!(transport.data, Some(json!({"reason":"transport_error"})));

    let redirect_url = mock_url("redirect");
    webhook::install_responder(&redirect_url, |_request| {
        Box::pin(async move {
            Ok(SendResponse {
                status: 302,
                body: Vec::new(),
                body_too_large: false,
            })
        })
    });
    let redirect = subscribe(&store, "dots", &redirect_url, &secret, None)
        .await
        .unwrap_err();
    assert_eq!(redirect.code, -32015);
    assert_eq!(redirect.data, Some(json!({"reason":"redirect"})));

    let http_error_url = mock_url("http-error");
    webhook::install_responder(&http_error_url, |_request| {
        Box::pin(async move {
            Ok(SendResponse {
                status: 503,
                body: Vec::new(),
                body_too_large: false,
            })
        })
    });
    let http_error = subscribe(&store, "dots", &http_error_url, &secret, None)
        .await
        .unwrap_err();
    assert_eq!(http_error.code, -32015);
    assert_eq!(http_error.data, Some(json!({"reason":"http_error"})));

    let url = mock_url("good");
    let requests = Arc::new(Mutex::new(Vec::new()));
    install_echo_recorder(&url, 410, &requests);
    let first = subscribe(&store, "dots", &url, &secret, Some(10))
        .await
        .unwrap();
    let id = first["id"].as_str().unwrap().to_string();
    let refresh = first["refreshBefore"].as_str().unwrap().to_string();
    let stored = stored_subscriptions(&dir);
    let stored_sub = &stored["dots"]["subscriptions"][0];
    assert_eq!(stored_sub["id"], id);
    let expires = stored_sub["expires"].as_i64().unwrap();
    assert_eq!(refresh, mcp_events::format_refresh_for_test(expires));
    let now = now_ms();
    assert!(expires > now + 3_590_000 && expires <= now + 3_610_000);
    let verified = stored["dots"]["verified"].as_object().unwrap();
    assert_eq!(verified.len(), 1);
    let verified_until = verified.values().next().unwrap().as_i64().unwrap();
    assert!(verified_until > now + 86_390_000 && verified_until <= now + 86_410_000);

    let second = subscribe(&store, "dots", &url, &secret, Some(10))
        .await
        .unwrap();
    assert_eq!(second["id"], id);
    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1, "refresh must reuse verification");
    assert_eq!(recorded[0].body["type"], "verification");

    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    let outcome = mcp_events::dispatch(&store, &task).await.unwrap();
    assert_eq!(
        outcome,
        WakeOutcome::Failed {
            reason: "all webhook deliveries failed".into()
        }
    );
    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "410 must stop after one event attempt");
    let wake = &recorded[1];
    assert_eq!(wake.body["name"], EVENT_NAME);
    assert_eq!(wake.body["data"]["taskId"], task.id);
    let event_id = wake.body["eventId"].as_str().unwrap();
    let timestamp = wake.headers.get("webhook-timestamp").unwrap();
    assert_eq!(
        wake.headers.get("webhook-signature").unwrap(),
        &expected_signature(&secret, event_id, timestamp, &wake.raw)
    );
    assert_eq!(wake.headers.get("x-mcp-subscription-id").unwrap(), &id);
    let stored = stored_subscriptions(&dir);
    assert_eq!(stored["dots"]["subscriptions"].as_array().unwrap().len(), 0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn terminal_413_stops_without_retry_and_keeps_subscription() {
    let dir = temp_dir("413");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("413");
    let requests = Arc::new(Mutex::new(Vec::new()));
    install_echo_recorder(&url, 413, &requests);
    let subscription = subscribe(&store, "dots", &url, &secret(3), None)
        .await
        .unwrap();
    let id = subscription["id"].as_str().unwrap().to_string();

    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    let outcome = mcp_events::dispatch(&store, &task).await.unwrap();
    assert_eq!(
        outcome,
        WakeOutcome::Failed {
            reason: "all webhook deliveries failed".into()
        }
    );
    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "413 must not be retried");
    let stored = stored_subscriptions(&dir);
    let subscriptions = stored["dots"]["subscriptions"].as_array().unwrap();
    assert_eq!(subscriptions.len(), 1);
    assert_eq!(subscriptions[0]["id"], id);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn five_failed_deliveries_use_scv_tok_backoff() {
    let dir = temp_dir("backoff");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("backoff");
    let attempts = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let responder_attempts = Arc::clone(&attempts);
    webhook::install_responder(&url, move |request: TestRequest| {
        let attempts = Arc::clone(&responder_attempts);
        Box::pin(async move {
            let body: Value = serde_json::from_str(&request.body).unwrap();
            if body["type"] == "verification" {
                return Ok(SendResponse {
                    status: 200,
                    body: json!({"challenge": body["challenge"]})
                        .to_string()
                        .into_bytes(),
                    body_too_large: false,
                });
            }
            attempts.lock().unwrap().push(Instant::now());
            Ok(SendResponse {
                status: 503,
                body: Vec::new(),
                body_too_large: false,
            })
        })
    });
    let subscription = subscribe(&store, "dots", &url, &secret(4), None)
        .await
        .unwrap();
    let id = subscription["id"].as_str().unwrap().to_string();
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    let outcome = mcp_events::dispatch(&store, &task).await.unwrap();
    assert_eq!(
        outcome,
        WakeOutcome::Failed {
            reason: "all webhook deliveries failed".into()
        }
    );
    let attempts = attempts.lock().unwrap().clone();
    assert_eq!(attempts.len(), 5);
    for (gap, expected_ms) in attempts
        .windows(2)
        .map(|pair| pair[1].duration_since(pair[0]))
        .zip([200u64, 400, 800, 1600])
    {
        assert!(
            gap >= Duration::from_millis(expected_ms * 9 / 10),
            "backoff gap {gap:?} shorter than {expected_ms}ms"
        );
    }
    assert!(
        attempts[4].duration_since(attempts[0]) >= Duration::from_millis(2_800),
        "total backoff was too short"
    );
    let stored = stored_subscriptions(&dir);
    let subscriptions = stored["dots"]["subscriptions"].as_array().unwrap();
    assert_eq!(subscriptions.len(), 1);
    assert_eq!(subscriptions[0]["id"], id);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn dispatch_delivers_to_subscriptions_concurrently() {
    let dir = temp_dir("parallel");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let secret = secret(5);
    let arrived = Arc::new(Barrier::new(2));
    for label in ["one", "two"] {
        let url = mock_url(label);
        let arrived = Arc::clone(&arrived);
        webhook::install_responder(&url, move |request: TestRequest| {
            let arrived = Arc::clone(&arrived);
            Box::pin(async move {
                let body: Value = serde_json::from_str(&request.body).unwrap();
                if body["type"] == "verification" {
                    return Ok(SendResponse {
                        status: 200,
                        body: json!({"challenge": body["challenge"]})
                            .to_string()
                            .into_bytes(),
                        body_too_large: false,
                    });
                }
                // Neither delivery can succeed before the other has arrived.
                // The timeout is only a deadlock watchdog, not a speed assertion.
                let status = if tokio::time::timeout(Duration::from_secs(10), arrived.wait())
                    .await
                    .is_ok()
                {
                    200
                } else {
                    400
                };
                Ok(SendResponse {
                    status,
                    body: Vec::new(),
                    body_too_large: false,
                })
            })
        });
        subscribe(&store, "dots", &url, &secret, None)
            .await
            .unwrap();
    }
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    let outcome = mcp_events::dispatch(&store, &task).await.unwrap();
    assert_eq!(
        outcome,
        WakeOutcome::Delivered { subscriptions: 2 },
        "both callbacks must arrive before either can complete"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn restart_replays_pending_event_without_reverification() {
    let dir = temp_dir("restart");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("restart");
    let secret = secret(6);
    let requests = Arc::new(Mutex::new(Vec::new()));
    install_echo_recorder(&url, 200, &requests);
    let subscription = subscribe(&store, "dots", &url, &secret, None)
        .await
        .unwrap();
    let id = subscription["id"].as_str().unwrap().to_string();
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    let (event_id, _) = mcp_events::queue_event_for_test(&store, &task)
        .await
        .unwrap();
    let task = store
        .transition(&task.id, TaskState::WakeFailed, Some("offline".into()))
        .unwrap();
    assert_eq!(requests.lock().unwrap().len(), 1);

    drop(store);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    mcp_events::resignal_pending(&store).await.unwrap();
    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "startup must re-signal the saved event");
    let replay = &recorded[1];
    assert_eq!(replay.body["eventId"], event_id);
    assert_eq!(replay.body["name"], EVENT_NAME);
    assert_eq!(replay.headers.get("x-mcp-subscription-id").unwrap(), &id);
    let timestamp = replay.headers.get("webhook-timestamp").unwrap();
    assert_eq!(
        replay.headers.get("webhook-signature").unwrap(),
        &expected_signature(&secret, &event_id, timestamp, &replay.raw)
    );
    assert_eq!(store.get(&task.id).unwrap().state, TaskState::WakeDelivered);

    let renewed = subscribe(&store, "dots", &url, &secret, None)
        .await
        .unwrap();
    assert_eq!(renewed["id"], id);
    let recorded = requests.lock().unwrap().clone();
    assert_eq!(
        recorded.len(),
        2,
        "restart verification cache must avoid both re-verification and duplicate replay"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn startup_replay_does_not_duplicate_completed_live_dispatch() {
    let dir = temp_dir("startup-race");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("aaa", WakeMode::McpEvents)
        .unwrap();
    store
        .register_assistant("zzz", WakeMode::McpEvents)
        .unwrap();
    let secret = secret(8);

    let aaa_url = mock_url("aaa");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let aaa_events = Arc::new(AtomicUsize::new(0));
    let responder_entered = Arc::clone(&entered);
    let responder_release = Arc::clone(&release);
    let responder_aaa_events = Arc::clone(&aaa_events);
    webhook::install_responder(&aaa_url, move |request: TestRequest| {
        let entered = Arc::clone(&responder_entered);
        let release = Arc::clone(&responder_release);
        let aaa_events = Arc::clone(&responder_aaa_events);
        Box::pin(async move {
            let body: Value = serde_json::from_str(&request.body).unwrap();
            if body["type"] == "verification" {
                return Ok(SendResponse {
                    status: 200,
                    body: json!({"challenge": body["challenge"]})
                        .to_string()
                        .into_bytes(),
                    body_too_large: false,
                });
            }
            aaa_events.fetch_add(1, Ordering::SeqCst);
            entered.notify_one();
            release.notified().await;
            Ok(SendResponse {
                status: 200,
                body: Vec::new(),
                body_too_large: false,
            })
        })
    });
    subscribe(&store, "aaa", &aaa_url, &secret, None)
        .await
        .unwrap();

    let zzz_url = mock_url("zzz");
    let zzz_events = Arc::new(AtomicUsize::new(0));
    let responder_zzz_events = Arc::clone(&zzz_events);
    webhook::install_responder(&zzz_url, move |request: TestRequest| {
        let zzz_events = Arc::clone(&responder_zzz_events);
        Box::pin(async move {
            let body: Value = serde_json::from_str(&request.body).unwrap();
            if body["type"] == "verification" {
                return Ok(SendResponse {
                    status: 200,
                    body: json!({"challenge": body["challenge"]})
                        .to_string()
                        .into_bytes(),
                    body_too_large: false,
                });
            }
            zzz_events.fetch_add(1, Ordering::SeqCst);
            Ok(SendResponse {
                status: 200,
                body: Vec::new(),
                body_too_large: false,
            })
        })
    });
    subscribe(&store, "zzz", &zzz_url, &secret, None)
        .await
        .unwrap();

    let aaa_task = create_task(&store, &workspace, "aaa", TaskState::WakeRequested);
    mcp_events::queue_event_for_test(&store, &aaa_task)
        .await
        .unwrap();
    let replay_store = Arc::clone(&store);
    let replay = tokio::spawn(async move { mcp_events::resignal_pending(&replay_store).await });
    entered.notified().await;
    let zzz_task = create_task(&store, &workspace, "zzz", TaskState::WakeRequested);
    let outcome = mcp_events::dispatch(&store, &zzz_task).await.unwrap();
    assert_eq!(outcome, WakeOutcome::Delivered { subscriptions: 1 });
    release.notify_one();
    replay.await.unwrap().unwrap();

    assert_eq!(aaa_events.load(Ordering::SeqCst), 1);
    assert_eq!(
        zzz_events.load(Ordering::SeqCst),
        1,
        "startup replay must skip the completed live dispatch"
    );
    assert_eq!(
        store.get(&aaa_task.id).unwrap().state,
        TaskState::WakeDelivered
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn replay_skips_in_flight_live_dispatch() {
    let dir = temp_dir("inflight");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("inflight");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let events = Arc::new(AtomicUsize::new(0));
    let responder_entered = Arc::clone(&entered);
    let responder_release = Arc::clone(&release);
    let responder_events = Arc::clone(&events);
    webhook::install_responder(&url, move |request: TestRequest| {
        let entered = Arc::clone(&responder_entered);
        let release = Arc::clone(&responder_release);
        let events = Arc::clone(&responder_events);
        Box::pin(async move {
            let body: Value = serde_json::from_str(&request.body).unwrap();
            if body["type"] == "verification" {
                return Ok(SendResponse {
                    status: 200,
                    body: json!({"challenge": body["challenge"]})
                        .to_string()
                        .into_bytes(),
                    body_too_large: false,
                });
            }
            events.fetch_add(1, Ordering::SeqCst);
            entered.notify_one();
            release.notified().await;
            Ok(SendResponse {
                status: 200,
                body: Vec::new(),
                body_too_large: false,
            })
        })
    });
    subscribe(&store, "dots", &url, &secret(9), None)
        .await
        .unwrap();
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    let live_store = Arc::clone(&store);
    let live_task = task.clone();
    let live = tokio::spawn(async move { mcp_events::dispatch(&live_store, &live_task).await });
    entered.notified().await;
    let replay_store = Arc::clone(&store);
    tokio::time::timeout(
        Duration::from_secs(2),
        mcp_events::resignal_pending(&replay_store),
    )
    .await
    .expect("replay should skip in-flight event")
    .unwrap();
    release.notify_one();
    let outcome = live.await.unwrap().unwrap();
    assert_eq!(outcome, WakeOutcome::Delivered { subscriptions: 1 });
    assert_eq!(events.load(Ordering::SeqCst), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn secret_rotation_signs_with_old_secret_for_one_day() {
    let dir = temp_dir("rotation");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("rotation");
    let requests = Arc::new(Mutex::new(Vec::new()));
    install_echo_recorder(&url, 200, &requests);
    let first_secret = secret(1);
    let second_secret = secret(2);
    let first = subscribe(&store, "dots", &url, &first_secret, None)
        .await
        .unwrap();
    let id = first["id"].as_str().unwrap().to_string();
    let second = subscribe(&store, "dots", &url, &second_secret, None)
        .await
        .unwrap();
    assert_eq!(second["id"], id);
    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2);
    let rotated_verification = &recorded[1];
    let message_id = rotated_verification.headers.get("webhook-id").unwrap();
    let timestamp = rotated_verification
        .headers
        .get("webhook-timestamp")
        .unwrap();
    assert_eq!(
        rotated_verification
            .headers
            .get("webhook-signature")
            .unwrap(),
        &expected_signature(
            &second_secret,
            message_id,
            timestamp,
            &rotated_verification.raw
        )
    );
    let stored = stored_subscriptions(&dir);
    let sub = &stored["dots"]["subscriptions"][0];
    assert_eq!(sub["secret"].as_str(), Some(second_secret.as_str()));
    assert_eq!(sub["old"]["secret"].as_str(), Some(first_secret.as_str()));
    let old_until = sub["old"]["until"].as_i64().unwrap();
    let now = now_ms();
    assert!(old_until > now + 86_390_000 && old_until <= now + 86_410_000);

    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    let outcome = mcp_events::dispatch(&store, &task).await.unwrap();
    assert_eq!(outcome, WakeOutcome::Delivered { subscriptions: 1 });
    let recorded = requests.lock().unwrap().clone();
    let wake = recorded.last().unwrap();
    let wake_id = wake.headers.get("webhook-id").unwrap();
    let wake_ts = wake.headers.get("webhook-timestamp").unwrap();
    let expected = format!(
        "{} {}",
        expected_signature(&second_secret, wake_id, wake_ts, &wake.raw),
        expected_signature(&first_secret, wake_id, wake_ts, &wake.raw)
    );
    assert_eq!(wake.headers.get("webhook-signature").unwrap(), &expected);

    let path = dir.join("subscriptions.json");
    let mut feeds: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    feeds["dots"]["subscriptions"][0]["old"]["until"] = json!(0);
    std::fs::write(&path, serde_json::to_vec(&feeds).unwrap()).unwrap();
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    let outcome = mcp_events::dispatch(&store, &task).await.unwrap();
    assert_eq!(outcome, WakeOutcome::Delivered { subscriptions: 1 });
    let recorded = requests.lock().unwrap().clone();
    let wake = recorded.last().unwrap();
    let wake_id = wake.headers.get("webhook-id").unwrap();
    let wake_ts = wake.headers.get("webhook-timestamp").unwrap();
    assert_eq!(
        wake.headers.get("webhook-signature").unwrap(),
        &expected_signature(&second_secret, wake_id, wake_ts, &wake.raw)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn subscribe_rechecks_assistant_after_callback_before_persisting() {
    let dir = temp_dir("assistant-gone");
    let store = Arc::new(FileStore::open(&dir).unwrap());
    let url = mock_url("assistant-gone");
    let callbacks = Arc::new(AtomicUsize::new(0));
    let responder_callbacks = Arc::clone(&callbacks);
    webhook::install_responder(&url, move |request: TestRequest| {
        let callbacks = Arc::clone(&responder_callbacks);
        Box::pin(async move {
            let body: Value = serde_json::from_str(&request.body).unwrap();
            callbacks.fetch_add(1, Ordering::SeqCst);
            Ok(SendResponse {
                status: 200,
                body: json!({"challenge": body["challenge"]})
                    .to_string()
                    .into_bytes(),
                body_too_large: false,
            })
        })
    });
    let error = subscribe(&store, "ghost", &url, &secret(10), None)
        .await
        .unwrap_err();
    assert_eq!(error.code, -32001);
    assert_eq!(error.message, "Assistant not found");
    assert_eq!(error.data, None);
    assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    assert!(!dir.join("subscriptions.json").exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn subscribe_returns_before_slow_replay_callback() {
    let dir = temp_dir("subscribe-async");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("subscribe-async");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let responder_entered = Arc::clone(&entered);
    let responder_release = Arc::clone(&release);
    webhook::install_responder(&url, move |request: TestRequest| {
        let entered = Arc::clone(&responder_entered);
        let release = Arc::clone(&responder_release);
        Box::pin(async move {
            let body: Value = serde_json::from_str(&request.body).unwrap();
            if body["type"] == "verification" {
                return Ok(SendResponse {
                    status: 200,
                    body: json!({"challenge": body["challenge"]})
                        .to_string()
                        .into_bytes(),
                    body_too_large: false,
                });
            }
            entered.notify_one();
            release.notified().await;
            Ok(SendResponse {
                status: 200,
                body: Vec::new(),
                body_too_large: false,
            })
        })
    });
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    // Withhold the replay release until subscribe returns. The long timeout
    // only detects an incorrect wait on the intentionally blocked callback.
    let subscription = tokio::time::timeout(
        Duration::from_secs(10),
        subscribe(&store, "dots", &url, &secret(11), None),
    )
    .await
    .expect("subscribe waited for the replay callback")
    .unwrap();
    assert!(subscription["id"].is_string());
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .expect("replay did not start in the background");
    release.notify_one();
    let deadline = Instant::now() + Duration::from_secs(10);
    while store.get(&task.id).unwrap().state != TaskState::WakeDelivered {
        assert!(
            Instant::now() < deadline,
            "background replay did not finish"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn new_subscription_receives_event_already_delivered_to_another() {
    let dir = temp_dir("new-sub-replay");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url_a = mock_url("new-sub-a");
    let url_b = mock_url("new-sub-b");
    let events_a = Arc::new(AtomicUsize::new(0));
    let events_b = Arc::new(AtomicUsize::new(0));
    install_event_counter(&url_a, &events_a);
    install_event_counter(&url_b, &events_b);
    let secret = secret(12);
    subscribe(&store, "dots", &url_a, &secret, None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    let outcome = mcp_events::dispatch(&store, &task).await.unwrap();
    assert_eq!(outcome, WakeOutcome::Delivered { subscriptions: 1 });
    assert_eq!(events_a.load(Ordering::SeqCst), 1);
    subscribe(&store, "dots", &url_b, &secret, None)
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while events_b.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < deadline,
            "new subscription did not replay the delivered event"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(events_a.load(Ordering::SeqCst), 1);
    assert_eq!(events_b.load(Ordering::SeqCst), 1);
    assert_eq!(store.get(&task.id).unwrap().state, TaskState::WakeDelivered);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn subscription_replay_skips_task_accepted_while_waiting_for_previous_send() {
    let dir = temp_dir("accepted-during-replay");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    for _ in 0..3 {
        create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    }
    let tasks = store.list(Some("dots")).unwrap();
    let middle = tasks[1].id.clone();
    let url = mock_url("accepted-during-replay");
    let sends = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&sends);
    let during_replay = Arc::clone(&store);
    webhook::install_responder(&url, move |request| {
        let body: Value = serde_json::from_str(&request.body).unwrap();
        let reply = if body["type"] == "verification" {
            json!({"challenge": body["challenge"]})
                .to_string()
                .into_bytes()
        } else {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                during_replay
                    .transition(&middle, TaskState::Accepted, None)
                    .unwrap();
            }
            Vec::new()
        };
        Box::pin(async move {
            Ok(SendResponse {
                status: 200,
                body: reply,
                body_too_large: false,
            })
        })
    });
    subscribe(&store, "dots", &url, &secret(13), None)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.get(&tasks[2].id).unwrap().state != TaskState::WakeDelivered {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("last replay delivery");
    assert_eq!(store.get(&tasks[1].id).unwrap().state, TaskState::Accepted);
    let sent = sends.load(Ordering::SeqCst);
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(sent, 2, "only the two unclaimed tasks should be sent");
}

#[tokio::test]
async fn accepted_task_is_not_resignaled() {
    let dir = temp_dir("accepted");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("accepted");
    let events = Arc::new(AtomicUsize::new(0));
    install_event_counter(&url, &events);
    subscribe(&store, "dots", &url, &secret(13), None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    let task = store
        .transition(&task.id, TaskState::Accepted, None)
        .unwrap();
    mcp_events::queue_event_for_test(&store, &task)
        .await
        .unwrap();
    mcp_events::resignal_pending(&store).await.unwrap();
    assert_eq!(events.load(Ordering::SeqCst), 0);
    assert_eq!(store.get(&task.id).unwrap().state, TaskState::Accepted);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn pending_task_with_truncated_event_is_rebuilt_from_task() {
    let dir = temp_dir("truncated");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("truncated");
    let requests = Arc::new(Mutex::new(Vec::new()));
    install_echo_recorder(&url, 200, &requests);
    subscribe(&store, "dots", &url, &secret(14), None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let path = dir.join("subscriptions.json");
    let mut feeds: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let events: Vec<Value> = (0..500)
        .map(|index| {
            json!({
                "eventId": format!("evt_old_{index:032x}"),
                "name": EVENT_NAME,
                "timestamp": "2026-01-01T00:00:00Z",
                "data": {"taskId": format!("old-{index}"), "kind": "review"},
                "cursor": (index + 1).to_string()
            })
        })
        .collect();
    feeds["dots"]["events"] = json!(events);
    feeds["dots"]["base"] = json!(100);
    std::fs::write(&path, serde_json::to_vec(&feeds).unwrap()).unwrap();
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    mcp_events::resignal_pending(&store).await.unwrap();
    let recorded = requests.lock().unwrap().clone();
    let delivered: Vec<_> = recorded
        .iter()
        .filter(|request| request.body.get("name").and_then(Value::as_str) == Some(EVENT_NAME))
        .collect();
    assert_eq!(delivered.len(), 1);
    assert_eq!(
        delivered[0].body["data"]["taskId"].as_str(),
        Some(task.id.as_str())
    );
    assert_eq!(store.get(&task.id).unwrap().state, TaskState::WakeDelivered);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn replay_stops_retrying_after_claim() {
    let dir = temp_dir("replay-retry-claim");
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("replay-retry-claim");
    let sends = Arc::new(AtomicUsize::new(0));
    install_event_counter(&url, &sends);
    subscribe(&store, "dots", &url, &secret(13), None)
        .await
        .unwrap();
    let task = create_task(&store, &workspace(&dir), "dots", TaskState::WakeRequested);
    let during = Arc::clone(&store);
    let count = Arc::clone(&sends);
    webhook::install_responder(&url, move |_| {
        let first = count.fetch_add(1, Ordering::SeqCst) == 0;
        if first {
            during.claim_for("dots", Some(&task.id)).unwrap().unwrap();
        }
        Box::pin(async move {
            Ok(SendResponse {
                status: if first { 503 } else { 204 },
                body: Vec::new(),
                body_too_large: false,
            })
        })
    });
    mcp_events::resignal_pending(&store).await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(sends.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn startup_replay_skips_task_claimed_while_waiting_for_permit() {
    let dir = temp_dir("startup-queued");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("startup-queued");
    let sends = Arc::new(AtomicUsize::new(0));
    install_event_counter(&url, &sends);
    subscribe(&store, "dots", &url, &secret(13), None)
        .await
        .unwrap();
    for _ in 0..26 {
        create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    }
    let last = store.list(Some("dots")).unwrap().pop().unwrap();
    let queued = last.id.clone();
    let during = Arc::clone(&store);
    let count = Arc::clone(&sends);
    webhook::install_responder(&url, move |_| {
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            during.claim_for("dots", Some(&queued)).unwrap().unwrap();
        }
        Box::pin(async {
            Ok(SendResponse {
                status: 204,
                body: Vec::new(),
                body_too_large: false,
            })
        })
    });
    mcp_events::resignal_pending(&store).await.unwrap();
    assert_eq!(store.get(&last.id).unwrap().state, TaskState::Accepted);
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(sends.load(Ordering::SeqCst), 25);
}

#[tokio::test]
async fn replay_response_does_not_mark_a_resumed_attempt_delivered() {
    use scv_call_core::{Action, OwnerCmd, TaskResult};

    let dir = temp_dir("replay-epoch");
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("replay-epoch");
    install_event_counter(&url, &Arc::new(AtomicUsize::new(0)));
    subscribe(&store, "dots", &url, &secret(14), None)
        .await
        .unwrap();
    let task = create_task(&store, &workspace(&dir), "dots", TaskState::WakeRequested);
    let id = task.id.clone();
    let during = Arc::clone(&store);
    webhook::install_responder(&url, move |_| {
        during.claim_for("dots", Some(&id)).unwrap().unwrap();
        during
            .submit_result(
                "dots",
                &id,
                TaskResult {
                    summary: "done".into(),
                    checks: vec![],
                    submitted_at: scv_call_core::now_rfc3339(),
                    warnings: vec![],
                    delegations: vec![],
                    extras: Default::default(),
                },
            )
            .unwrap();
        during
            .owner(OwnerCmd {
                id: id.clone(),
                epoch: Some(1),
                request_id: None,
                action: Action::Resume("again".into()),
            })
            .unwrap();
        Box::pin(async {
            Ok(SendResponse {
                status: 204,
                body: Vec::new(),
                body_too_large: false,
            })
        })
    });
    mcp_events::resignal_pending(&store).await.unwrap();
    let resumed = store.get(&task.id).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(resumed.epoch, 2);
    assert_eq!(resumed.state, TaskState::Created);
}

#[tokio::test]
async fn startup_replay_records_webhook_summary_in_delivery_history() {
    let dir = temp_dir("replay-history");
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("replay-history");
    install_echo_recorder(&url, 204, &Arc::new(Mutex::new(Vec::new())));
    subscribe(&store, "dots", &url, &secret(15), None)
        .await
        .unwrap();
    let task = create_task(&store, &workspace(&dir), "dots", TaskState::WakeRequested);
    mcp_events::resignal_pending(&store).await.unwrap();
    let delivered = store.get(&task.id).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(delivered.state, TaskState::WakeDelivered);
    assert_eq!(
        delivered.history.last().unwrap().note.as_deref(),
        Some("204 from mock.example")
    );
}

#[tokio::test]
async fn startup_replay_runs_events_in_parallel() {
    let dir = temp_dir("parallel-replay");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("parallel-replay");
    let barrier = Arc::new(Barrier::new(2));
    let responder_barrier = Arc::clone(&barrier);
    webhook::install_responder(&url, move |request: TestRequest| {
        let barrier = Arc::clone(&responder_barrier);
        Box::pin(async move {
            let body: Value = serde_json::from_str(&request.body).unwrap();
            if body["type"] == "verification" {
                return Ok(SendResponse {
                    status: 200,
                    body: json!({"challenge": body["challenge"]})
                        .to_string()
                        .into_bytes(),
                    body_too_large: false,
                });
            }
            barrier.wait().await;
            Ok(SendResponse {
                status: 200,
                body: Vec::new(),
                body_too_large: false,
            })
        })
    });
    subscribe(&store, "dots", &url, &secret(15), None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    for _ in 0..2 {
        let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
        mcp_events::queue_event_for_test(&store, &task)
            .await
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), mcp_events::resignal_pending(&store))
        .await
        .expect("startup replay does not run events in parallel")
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn subscribe_succeeds_when_pending_task_lookup_fails() {
    let dir = temp_dir("subscribe-storage");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("subscribe-storage");
    webhook::install_responder(&url, |request: TestRequest| {
        Box::pin(async move {
            let body: Value = serde_json::from_str(&request.body).unwrap();
            Ok(SendResponse {
                status: 200,
                body: json!({"challenge": body["challenge"]})
                    .to_string()
                    .into_bytes(),
                body_too_large: false,
            })
        })
    });
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    let task_path = dir.join("tasks").join(format!("{}.json", task.id));
    std::fs::write(task_path, b"not-json").unwrap();
    let subscription = subscribe(&store, "dots", &url, &secret(20), None)
        .await
        .expect("subscribe must not fail after the subscription is saved");
    assert!(subscription["id"].is_string());
    let stored = stored_subscriptions(&dir);
    assert_eq!(stored["dots"]["subscriptions"].as_array().unwrap().len(), 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn subscribe_replay_excludes_tasks_created_after_subscribe() {
    let dir = temp_dir("subscribe-cutoff");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("subscribe-cutoff");
    let events = Arc::new(AtomicUsize::new(0));
    install_event_counter(&url, &events);
    subscribe(&store, "dots", &url, &secret(21), None)
        .await
        .unwrap();
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(events.load(Ordering::SeqCst), 0);
    assert_eq!(store.get(&task.id).unwrap().state, TaskState::WakeRequested);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn unsubscribe_prevents_send_starting_after_pre_send_check() {
    let dir = temp_dir("unsubscribe-race");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("unsubscribe-race");
    let events = Arc::new(AtomicUsize::new(0));
    install_event_counter(&url, &events);
    let subscription = subscribe(&store, "dots", &url, &secret(22), None)
        .await
        .unwrap();
    let id = subscription["id"].as_str().unwrap().to_string();
    let revision = stored_subscriptions(&dir)["dots"]["subscriptions"][0]["revision"]
        .as_str()
        .unwrap()
        .to_string();
    let (entered, release) = mcp_events::arm_pre_send_gate_for_test(&revision);
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    mcp_events::queue_event_for_test(&store, &task)
        .await
        .unwrap();
    let replay_store = Arc::clone(&store);
    let replay = tokio::spawn(async move { mcp_events::resignal_pending(&replay_store).await });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("deliver did not reach the pre-send point");
    let unsubscribe_store = Arc::clone(&store);
    let unsubscribe = tokio::spawn(async move {
        mcp_events::handle_rpc(
            &unsubscribe_store,
            "dots",
            "events/unsubscribe",
            &json!({"id": id}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !unsubscribe.is_finished(),
        "unsubscribe returned while a send was about to start"
    );
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), unsubscribe)
        .await
        .expect("unsubscribe did not finish after the send started")
        .unwrap()
        .unwrap();
    replay.await.unwrap().unwrap();
    assert_eq!(events.load(Ordering::SeqCst), 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(events.load(Ordering::SeqCst), 1);
    let stored = stored_subscriptions(&dir);
    assert_eq!(stored["dots"]["subscriptions"].as_array().unwrap().len(), 0);
    assert_eq!(
        stored["dots"]["verified"].as_object().unwrap().len(),
        0,
        "unsubscribe must clear the callback verification cache"
    );
    mcp_events::clear_pre_send_gate_for_test(&revision);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn replay_does_not_send_after_a_claim_in_the_pre_send_window() {
    let dir = temp_dir("replay-pre-send-claim");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("replay-pre-send-claim");
    let events = Arc::new(AtomicUsize::new(0));
    install_event_counter(&url, &events);
    subscribe(&store, "dots", &url, &secret(31), None)
        .await
        .unwrap();
    let revision = stored_subscriptions(&dir)["dots"]["subscriptions"][0]["revision"]
        .as_str()
        .unwrap()
        .to_string();
    let (entered, release) = mcp_events::arm_pre_send_gate_for_test(&revision);
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    mcp_events::queue_event_for_test(&store, &task)
        .await
        .unwrap();
    let replay_store = Arc::clone(&store);
    let replay = tokio::spawn(async move { mcp_events::resignal_pending(&replay_store).await });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("deliver did not reach the pre-send point");
    // The claim lands after the replay was queued and after the attempt
    // started, but before the webhook leaves.
    store.claim_for("dots", Some(&task.id)).unwrap().unwrap();
    release.notify_one();
    replay.await.unwrap().unwrap();
    mcp_events::clear_pre_send_gate_for_test(&revision);
    let sends = events.load(Ordering::SeqCst);
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(
        sends, 0,
        "a replay must not post after the task was claimed before the send"
    );
}

#[tokio::test]
async fn unsubscribe_clears_verification_cache_and_reverifies_resubscribe() {
    let dir = temp_dir("unsubscribe-cache");
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("unsubscribe-cache");
    let requests = Arc::new(Mutex::new(Vec::new()));
    install_echo_recorder(&url, 200, &requests);
    let subscription = subscribe(&store, "dots", &url, &secret(23), None)
        .await
        .unwrap();
    let id = subscription["id"].as_str().unwrap().to_string();
    assert_eq!(
        stored_subscriptions(&dir)["dots"]["verified"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    mcp_events::handle_rpc(&store, "dots", "events/unsubscribe", &json!({"id": id}))
        .await
        .unwrap();
    let stored = stored_subscriptions(&dir);
    assert_eq!(stored["dots"]["subscriptions"].as_array().unwrap().len(), 0);
    assert_eq!(stored["dots"]["verified"].as_object().unwrap().len(), 0);
    subscribe(&store, "dots", &url, &secret(23), None)
        .await
        .unwrap();
    assert_eq!(requests.lock().unwrap().len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn failed_410_clears_verification_cache() {
    let dir = temp_dir("410-cache");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("410-cache");
    let requests = Arc::new(Mutex::new(Vec::new()));
    install_echo_recorder(&url, 410, &requests);
    subscribe(&store, "dots", &url, &secret(24), None)
        .await
        .unwrap();
    assert_eq!(
        stored_subscriptions(&dir)["dots"]["verified"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    let outcome = mcp_events::dispatch(&store, &task).await.unwrap();
    assert_eq!(
        outcome,
        WakeOutcome::Failed {
            reason: "all webhook deliveries failed".into()
        }
    );
    let stored = stored_subscriptions(&dir);
    assert_eq!(stored["dots"]["subscriptions"].as_array().unwrap().len(), 0);
    assert_eq!(stored["dots"]["verified"].as_object().unwrap().len(), 0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn expired_subscription_clears_verification_cache() {
    let dir = temp_dir("expired-cache");
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("expired-cache");
    let requests = Arc::new(Mutex::new(Vec::new()));
    install_echo_recorder(&url, 200, &requests);
    subscribe(&store, "dots", &url, &secret(25), None)
        .await
        .unwrap();
    let path = dir.join("subscriptions.json");
    let mut feeds: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    feeds["dots"]["subscriptions"][0]["expires"] = json!(now_ms() - 1);
    std::fs::write(&path, serde_json::to_vec(&feeds).unwrap()).unwrap();
    mcp_events::handle_rpc(&store, "dots", "events/poll", &json!({"cursor": "0"}))
        .await
        .unwrap();
    let stored = stored_subscriptions(&dir);
    assert_eq!(stored["dots"]["subscriptions"].as_array().unwrap().len(), 0);
    assert_eq!(stored["dots"]["verified"].as_object().unwrap().len(), 0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn removing_subscription_keeps_verification_for_same_url_active_subscription() {
    let dir = temp_dir("shared-url-cache");
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("shared-url-cache");
    let requests = Arc::new(Mutex::new(Vec::new()));
    install_echo_recorder(&url, 200, &requests);
    let secret_a = secret(26);
    let first = subscribe(&store, "dots", &url, &secret_a, None)
        .await
        .unwrap();
    let id_a = first["id"].as_str().unwrap().to_string();
    let path = dir.join("subscriptions.json");
    let mut feeds: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let secret_b = secret(27);
    let id_b = "other-subscription-id".to_string();
    let mut second = feeds["dots"]["subscriptions"][0].clone();
    second["id"] = json!(id_b);
    second["revision"] = json!("other-revision");
    second["secret"] = json!(secret_b);
    second["old"] = Value::Null;
    feeds["dots"]["subscriptions"]
        .as_array_mut()
        .unwrap()
        .push(second);
    let key_b = format!(
        "{:x}",
        Sha256::digest(format!("{id_b}\0{secret_b}").as_bytes())
    );
    let key_a = format!(
        "{:x}",
        Sha256::digest(format!("{id_a}\0{secret_a}").as_bytes())
    );
    feeds["dots"]["verified"]
        .as_object_mut()
        .unwrap()
        .insert(key_b.clone(), json!(now_ms() + 86_400_000));
    std::fs::write(&path, serde_json::to_vec(&feeds).unwrap()).unwrap();
    mcp_events::handle_rpc(&store, "dots", "events/unsubscribe", &json!({"id": id_a}))
        .await
        .unwrap();
    let stored = stored_subscriptions(&dir);
    assert_eq!(stored["dots"]["subscriptions"].as_array().unwrap().len(), 1);
    assert_eq!(stored["dots"]["subscriptions"][0]["id"], json!(id_b));
    let verified = stored["dots"]["verified"].as_object().unwrap();
    assert!(verified.contains_key(&key_b));
    assert!(!verified.contains_key(&key_a));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn terminal_redirect_and_client_errors_stop_without_retry() {
    for status in [302u16, 400, 403, 404, 422] {
        let dir = temp_dir(&format!("terminal-{status}"));
        let workspace = workspace(&dir);
        let store = Arc::new(FileStore::open(&dir).unwrap());
        store
            .register_assistant("dots", WakeMode::McpEvents)
            .unwrap();
        let url = mock_url(&format!("terminal-{status}"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        install_echo_recorder(&url, status, &requests);
        subscribe(&store, "dots", &url, &secret(30), None)
            .await
            .unwrap();
        let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
        let outcome = mcp_events::dispatch(&store, &task).await.unwrap();
        assert_eq!(
            outcome,
            WakeOutcome::Failed {
                reason: "all webhook deliveries failed".into()
            },
            "status {status}"
        );
        assert_eq!(
            requests.lock().unwrap().len(),
            2,
            "status {status} must not be retried"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn resubscribe_same_url_and_secret_does_not_replay_pending_tasks() {
    let dir = temp_dir("resubscribe-no-replay");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("resubscribe-no-replay");
    let requests = Arc::new(Mutex::new(Vec::new()));
    install_echo_recorder(&url, 200, &requests);
    create_task(&store, &workspace, "dots", TaskState::WakeRequested);

    let event_count = |requests: &Arc<Mutex<Vec<Recorded>>>| {
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.body["type"] != "verification")
            .count()
    };
    subscribe(&store, "dots", &url, &secret(31), None)
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while event_count(&requests) < 1 {
        assert!(Instant::now() < deadline, "initial replay did not run");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(requests.lock().unwrap().len(), 2);

    subscribe(&store, "dots", &url, &secret(31), None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(event_count(&requests), 1);
    assert_eq!(requests.lock().unwrap().len(), 2);

    subscribe(&store, "dots", &url, &secret(32), None)
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while event_count(&requests) < 2 {
        assert!(
            Instant::now() < deadline,
            "secret change did not replay pending task"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(requests.lock().unwrap().len(), 4);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn storage_log_line_escapes_control_characters() {
    let line = mcp_events::storage_log_line("write subscriptions", "bad\nline\u{1b}[31m");
    assert_eq!(
        line,
        "scv-call-wake: write subscriptions: bad\\nline\\u{1b}[31m"
    );
    assert!(!line.contains('\n'));
    assert!(!line.contains('\u{1b}'));
}

#[test]
fn body_read_error_after_status_keeps_response() {
    let (body, too_large) = webhook::read_body_for_test(vec![
        Ok(Some(br#"{"challenge":"#.to_vec())),
        Err("connection reset".into()),
        Ok(Some(b"ignored".to_vec())),
    ]);
    assert_eq!(body, br#"{"challenge":"#.to_vec());
    assert!(!too_large);
    let (body, too_large) = webhook::read_body_for_test(vec![
        Ok(Some(b"ab".to_vec())),
        Ok(Some(b"cd".to_vec())),
        Ok(None),
    ]);
    assert_eq!(body, b"abcd".to_vec());
    assert!(!too_large);
    let (_, too_large) =
        webhook::read_body_for_test(vec![Ok(Some(vec![0; 16_000])), Ok(Some(vec![0; 1_000]))]);
    assert!(too_large);
}

#[tokio::test]
async fn renewal_with_same_target_does_not_abort_in_flight_retry() {
    let dir = temp_dir("renew-in-flight");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("renew-in-flight");
    let secret = secret(31);
    let events = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    {
        let events = Arc::clone(&events);
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        webhook::install_responder(&url, move |request: TestRequest| {
            let events = Arc::clone(&events);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            Box::pin(async move {
                let body: Value = serde_json::from_str(&request.body).unwrap();
                if body["type"] == "verification" {
                    return Ok(SendResponse {
                        status: 200,
                        body: json!({"challenge": body["challenge"]})
                            .to_string()
                            .into_bytes(),
                        body_too_large: false,
                    });
                }
                let status = if events.fetch_add(1, Ordering::SeqCst) == 0 {
                    entered.notify_one();
                    release.notified().await;
                    503
                } else {
                    200
                };
                Ok(SendResponse {
                    status,
                    body: Vec::new(),
                    body_too_large: false,
                })
            })
        });
    }
    subscribe(&store, "dots", &url, &secret, None)
        .await
        .unwrap();
    let revision = stored_subscriptions(&dir)["dots"]["subscriptions"][0]["revision"].clone();
    let task = create_task(&store, &workspace, "dots", TaskState::WakeRequested);
    let dispatch_store = Arc::clone(&store);
    let dispatch =
        tokio::spawn(async move { wake(&dispatch_store, WakeMode::McpEvents, &task).await });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("first delivery attempt did not start");
    // A routine refresh of the same URL and secret while the first attempt is in flight.
    subscribe(&store, "dots", &url, &secret, None)
        .await
        .unwrap();
    assert_eq!(
        stored_subscriptions(&dir)["dots"]["subscriptions"][0]["revision"],
        revision
    );
    release.notify_one();
    let outcome = tokio::time::timeout(Duration::from_secs(5), dispatch)
        .await
        .expect("dispatch did not finish")
        .unwrap()
        .unwrap();
    assert_eq!(outcome, WakeOutcome::Delivered { subscriptions: 1 });
    assert_eq!(events.load(Ordering::SeqCst), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn attempt_log_line_shows_host_status_and_elapsed_only() {
    let line = attempt_log_line(
        "webhook",
        "dots",
        "t_1",
        "evt_1",
        2,
        &log_host("https://hooks.example.com/secret-path/events?token=abc"),
        Some(503),
        None,
        42,
    );
    assert_eq!(
        line,
        "scv-call-wake: webhook attempt assistant=dots task=t_1 event=evt_1 attempt=2 host=hooks.example.com status=503 elapsed_ms=42"
    );
    assert!(!line.contains("secret-path") && !line.contains("token"));

    let line = attempt_log_line(
        "routine",
        "dots\nx",
        "t_1,t_2",
        "-",
        1,
        "hooks.example.com",
        None,
        Some("timeout"),
        7,
    );
    assert_eq!(
        line,
        "scv-call-wake: routine attempt assistant=dots\\nx task=t_1,t_2 event=- attempt=1 host=hooks.example.com error=timeout elapsed_ms=7"
    );
    assert_eq!(log_host("not a url"), "invalid-url");
}

#[test]
fn wake_report_activity_texts() {
    let delivered = WakeReport {
        host: "hooks.example.com".into(),
        status: Some(202),
        error: None,
        attempts: 1,
    };
    assert_eq!(
        mcp_events::delivered_activity_text(Some(&delivered)),
        "wake_delivered: 202 from hooks.example.com"
    );
    assert_eq!(mcp_events::delivered_activity_text(None), "wake_delivered");
    let failed = WakeReport {
        host: "hooks.example.com".into(),
        status: None,
        error: Some("connect_error"),
        attempts: 5,
    };
    assert_eq!(
        mcp_events::failed_activity_text("all webhook deliveries failed", Some(&failed)),
        "wake_failed: all webhook deliveries failed (connect_error from hooks.example.com)"
    );
    assert_eq!(
        mcp_events::failed_activity_text("no subscription", None),
        "wake_failed: no subscription"
    );
}

#[test]
fn send_error_kinds_name_no_cause() {
    let io = anyhow::Error::new(std::io::Error::other("lookup of 10.0.0.1 failed"));
    assert_eq!(mcp_events::send_error_kind(&io), "dns_error");
    let rejected = anyhow::anyhow!("Condition failed: public address");
    assert_eq!(
        mcp_events::send_error_kind(&rejected),
        "destination_rejected"
    );
}

#[tokio::test]
async fn dispatch_reports_webhook_status_and_host() {
    let dir = temp_dir("report");
    let first_workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();

    let url = mock_url("report-413");
    let requests = Arc::new(Mutex::new(Vec::new()));
    install_echo_recorder(&url, 413, &requests);
    subscribe(&store, "dots", &url, &secret(4), None)
        .await
        .unwrap();
    let task = create_task(&store, &first_workspace, "dots", TaskState::WakeRequested);
    let (outcome, report) = mcp_events::dispatch_reported(&store, &task).await.unwrap();
    assert!(matches!(outcome, WakeOutcome::Failed { .. }));
    assert_eq!(
        report,
        Some(WakeReport {
            host: "mock.example".into(),
            status: Some(413),
            error: None,
            attempts: 1,
        })
    );
    std::fs::remove_dir_all(dir).unwrap();

    let dir = temp_dir("report-ok");
    let second_workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("report-200");
    let requests = Arc::new(Mutex::new(Vec::new()));
    install_echo_recorder(&url, 204, &requests);
    subscribe(&store, "dots", &url, &secret(5), None)
        .await
        .unwrap();
    let task = create_task(&store, &second_workspace, "dots", TaskState::WakeRequested);
    let (outcome, report) = wake_reported(&store, WakeMode::McpEvents, &task)
        .await
        .unwrap();
    assert_eq!(outcome, WakeOutcome::Delivered { subscriptions: 1 });
    let report = report.unwrap();
    assert_eq!(report.summary(), "204 from mock.example");
    std::fs::remove_dir_all(dir).unwrap();
}

#[path = "webhook_terminal_retry_tests.rs"]
mod terminal_retry_tests;

#[path = "subscription_replay_overlap_tests.rs"]
mod subscription_replay_overlap_tests;
