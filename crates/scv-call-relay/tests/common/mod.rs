//! Shared harness for the scv-call-relay integration tests.
//!
//! A fake relay (axum WebSocket server on 127.0.0.1:0) speaks the scv.email
//! tunnel frame protocol, and a fake local target
//! (axum HTTP server) stands in for `scv-call serve`. The tests drive
//! [`scv_call_relay::tunnel::run_tunnel`] against these fakes and assert on the
//! wire frames, the tunnel events and the session-source calls.
//!
//! Frame contract (streaming protocol and tunnel auth):
//! gateway -> peer `request`/`credit`/`cancel`, peer -> gateway
//! `head`/`chunk` (base64, decoded at most 32 KiB) / `end` / `error`,
//! gateway -> peer application `close` (`{"type":"close","code","reason"}`)
//! before the transport close, and peer -> gateway `auth` then gateway
//! `ready` (`{"type":"ready","tunnelId","url"}`).

#![allow(dead_code)]

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::IntoResponse;
use axum::routing::any;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use scv_call_relay::auth::{DeviceKey, SessionSource};
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Lowercase UUID used as the fake `userId` in every test.
pub const USER_ID: &str = "123e4567-e89b-12d3-a456-426614174000";
/// 32 lowercase hex chars used as the fake `channelId` in every test.
pub const CHANNEL_ID: &str = "0123456789abcdef0123456789abcdef";
/// First fake session token handed out by [`FakeSessions`].
pub const TOKEN_ONE: &str = concat!(
    "scv_sess_",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
);
/// Second fake session token, used after an invalidate + reconnect.
pub const TOKEN_TWO: &str = concat!(
    "scv_sess_",
    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
);
/// Generous wait for things that must happen (slow CI, reconnect backoff).
pub const PATIENT: Duration = Duration::from_secs(10);
/// Short wait for things that must *not* happen (credit gating, cancel).
pub const QUIET: Duration = Duration::from_secs(1);
/// Shorter "must not happen" wait for credit gating: the next frame's data is already
/// buffered in the client, so a gating bug would send it within milliseconds.
pub const CREDIT_QUIET: Duration = Duration::from_millis(300);

static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Deterministic 100_000-byte body served by `GET /mcp?mode=big`.
/// Shared with the tests so they can check chunk splits end to end.
pub fn big_body() -> Vec<u8> {
    (0..100_000u32).map(|i| b'a' + (i % 26) as u8).collect()
}

/// Create a fresh [`DeviceKey`] in a unique temp dir.
pub fn test_key() -> Arc<DeviceKey> {
    let n = TEST_SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("scv-call-relay-test-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir for device key");
    Arc::new(
        DeviceKey::load_or_create(&dir.join("device.json")).expect("load_or_create device key"),
    )
}

/// [`SessionSource`] fake: hands out the queued tokens in order (the last one
/// repeats), records how often a token was requested and invalidated.
pub struct FakeSessions {
    tokens: Mutex<Vec<String>>,
    calls: AtomicUsize,
    invalidations: AtomicUsize,
}

impl FakeSessions {
    pub fn new(tokens: Vec<String>) -> Arc<Self> {
        assert!(!tokens.is_empty(), "need at least one session token");
        Arc::new(Self {
            tokens: Mutex::new(tokens),
            calls: AtomicUsize::new(0),
            invalidations: AtomicUsize::new(0),
        })
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    pub fn invalidations(&self) -> usize {
        self.invalidations.load(Ordering::SeqCst)
    }
}

impl SessionSource for FakeSessions {
    fn session_token(&self) -> impl Future<Output = anyhow::Result<String>> + Send {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        let token = {
            let tokens = self.tokens.lock().unwrap();
            tokens[idx.min(tokens.len() - 1)].clone()
        };
        async move { Ok(token) }
    }

    fn invalidate(&self) {
        self.invalidations.fetch_add(1, Ordering::SeqCst);
    }
}

/// What the fake relay saw on the HTTP upgrade.
#[derive(Debug, Clone)]
pub struct UpgradeInfo {
    pub path: String,
    pub query: String,
    pub tunnel_id: Option<String>,
    pub has_origin: bool,
}

/// Everything the fake relay observed, shared with the test body.
#[derive(Debug, Default)]
pub struct RelayProbe {
    pub upgrades: Mutex<Vec<UpgradeInfo>>,
    pub auth_frames: Mutex<Vec<serde_json::Value>>,
    pub peer_frames: Mutex<Vec<serde_json::Value>>,
    pub transport_closes: AtomicUsize,
}

/// Commands the test sends to the currently connected relay socket.
#[derive(Debug)]
pub enum RelayCmd {
    Request {
        id: String,
        method: String,
        path: String,
        query: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    },
    Credit {
        id: String,
    },
    Cancel {
        id: String,
    },
    /// Application `{"type":"close",...}` frame, then the transport close.
    /// This mirrors the real gateway (`TunnelObject.cut`).
    AppClose {
        code: u16,
        reason: String,
    },
    TransportClose {
        code: u16,
        reason: String,
    },
}

#[derive(Clone)]
struct RelayShared {
    probe: Arc<RelayProbe>,
    current: Arc<Mutex<Option<mpsc::UnboundedSender<RelayCmd>>>>,
}

pub struct RelayHandle {
    pub addr: SocketAddr,
    pub probe: Arc<RelayProbe>,
    shared: RelayShared,
}

impl RelayHandle {
    pub fn send(&self, cmd: RelayCmd) {
        if let Some(tx) = self.shared.current.lock().unwrap().clone() {
            let _ = tx.send(cmd);
        }
    }
}

/// Start the fake relay on 127.0.0.1:0 and return its address + probe.
pub async fn spawn_relay() -> RelayHandle {
    let probe = Arc::new(RelayProbe::default());
    let shared = RelayShared {
        probe: probe.clone(),
        current: Arc::new(Mutex::new(None)),
    };
    let app = Router::new()
        .route("/auth/app/tunnel", any(relay_upgrade))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake relay");
    let addr = listener.local_addr().expect("fake relay addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve fake relay");
    });
    RelayHandle {
        addr,
        probe,
        shared,
    }
}

async fn relay_upgrade(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    uri: Uri,
    State(shared): State<RelayShared>,
) -> impl IntoResponse {
    shared.probe.upgrades.lock().unwrap().push(UpgradeInfo {
        path: uri.path().to_owned(),
        query: uri.query().unwrap_or("").to_owned(),
        tunnel_id: headers
            .get("x-scv-tunnel-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        has_origin: headers.contains_key("origin"),
    });
    ws.on_upgrade(move |socket| relay_connection(socket, shared))
}

async fn relay_connection(mut socket: WebSocket, shared: RelayShared) {
    // The first text message must be the auth frame (the client sends it
    // within 5 s; the harness allows 10 s).
    let auth = match timeout(PATIENT, socket.recv()).await {
        Ok(Some(Ok(Message::Text(text)))) => text.as_str().to_owned(),
        _ => return,
    };
    shared.probe.auth_frames.lock().unwrap().push(
        serde_json::from_str::<serde_json::Value>(&auth).unwrap_or(serde_json::Value::String(auth)),
    );
    let tunnel_id = shared
        .probe
        .upgrades
        .lock()
        .unwrap()
        .last()
        .and_then(|u| u.tunnel_id.clone())
        .unwrap_or_default();
    let ready = serde_json::json!({
        "type": "ready",
        "tunnelId": tunnel_id,
        "url": format!("https://{tunnel_id}.scv.email/"),
    });
    if socket.send(Message::text(ready.to_string())).await.is_err() {
        return;
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<RelayCmd>();
    *shared.current.lock().unwrap() = Some(tx);
    loop {
        tokio::select! {
            msg = socket.recv() => match msg {
                None | Some(Err(_)) => break,
                Some(Ok(Message::Close(_))) => {
                    shared.probe.transport_closes.fetch_add(1, Ordering::SeqCst);
                    break;
                }
                Some(Ok(Message::Text(text))) => {
                    let raw = text.as_str();
                    if raw == "ping" {
                        if socket.send(Message::text("pong")).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    let value = serde_json::from_str::<serde_json::Value>(raw)
                        .unwrap_or_else(|_| serde_json::Value::String(raw.to_owned()));
                    shared.probe.peer_frames.lock().unwrap().push(value);
                }
                Some(Ok(_)) => {}
            },
            cmd = rx.recv() => match cmd {
                None => break,
                Some(cmd) => {
                    if relay_cmd(&mut socket, cmd).await.is_err() {
                        break;
                    }
                }
            },
        }
    }
}

async fn relay_cmd(socket: &mut WebSocket, cmd: RelayCmd) -> Result<(), axum::Error> {
    match cmd {
        RelayCmd::Request {
            id,
            method,
            path,
            query,
            headers,
            body,
        } => {
            let frame = serde_json::json!({
                "type": "request",
                "id": id,
                "method": method,
                "path": path,
                "query": query,
                "headers": headers,
                "body": B64.encode(body),
            });
            socket.send(Message::text(frame.to_string())).await
        }
        RelayCmd::Credit { id } => {
            let frame = serde_json::json!({"type": "credit", "id": id});
            socket.send(Message::text(frame.to_string())).await
        }
        RelayCmd::Cancel { id } => {
            let frame = serde_json::json!({"type": "cancel", "id": id});
            socket.send(Message::text(frame.to_string())).await
        }
        RelayCmd::AppClose { code, reason } => {
            let frame = serde_json::json!({"type": "close", "code": code, "reason": reason});
            socket.send(Message::text(frame.to_string())).await?;
            socket
                .send(Message::Close(Some(CloseFrame {
                    code,
                    reason: reason.into(),
                })))
                .await
        }
        RelayCmd::TransportClose { code, reason } => {
            socket
                .send(Message::Close(Some(CloseFrame {
                    code,
                    reason: reason.into(),
                })))
                .await
        }
    }
}

/// One HTTP request the fake local target received.
#[derive(Debug, Clone)]
pub struct TargetRequest {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct TargetProbe {
    pub requests: Mutex<Vec<TargetRequest>>,
}

#[derive(Clone)]
struct TargetShared {
    probe: Arc<TargetProbe>,
    big: Vec<u8>,
}

pub struct TargetHandle {
    pub addr: SocketAddr,
    pub probe: Arc<TargetProbe>,
}

/// Start the fake local target (`POST /mcp` echoes, `GET /mcp?mode=big`
/// returns 100 KiB, `GET /mcp?mode=slow` answers after 30 s).
pub async fn spawn_target() -> TargetHandle {
    let probe = Arc::new(TargetProbe::default());
    let shared = TargetShared {
        probe: probe.clone(),
        big: big_body(),
    };
    let app = Router::new()
        .route("/mcp", any(target_handler))
        .with_state(shared);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake target");
    let addr = listener.local_addr().expect("fake target addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve fake target");
    });
    TargetHandle { addr, probe }
}

async fn target_handler(
    State(shared): State<TargetShared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let mut recorded = HashMap::new();
    for (name, value) in headers.iter() {
        recorded.insert(
            name.as_str().to_owned(),
            value.to_str().unwrap_or("").to_owned(),
        );
    }
    let query = uri.query().unwrap_or("").to_owned();
    let bytes = body.to_vec();
    shared.probe.requests.lock().unwrap().push(TargetRequest {
        method: method.to_string(),
        path: uri.path().to_owned(),
        query: query.clone(),
        headers: recorded,
        body: bytes.clone(),
    });
    if method == Method::POST {
        let mut out = HeaderMap::new();
        out.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        return (StatusCode::OK, out, Bytes::from(bytes)).into_response();
    }
    if query.contains("mode=big") {
        let mut out = HeaderMap::new();
        out.insert(
            header::CONTENT_TYPE,
            "application/octet-stream".parse().unwrap(),
        );
        return (StatusCode::OK, out, Bytes::from(shared.big.clone())).into_response();
    }
    if query.contains("mode=slow") {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let mut out = HeaderMap::new();
        out.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
        return (StatusCode::OK, out, Bytes::from("slow-ok")).into_response();
    }
    (StatusCode::OK, HeaderMap::new(), Bytes::from("ok")).into_response()
}

/// Spawn `run_tunnel` against the fakes. Returns the task handle plus the
/// receiver for [`scv_call_relay::tunnel::TunnelEvent`].
#[allow(dead_code)]
pub fn spawn_client(
    relay: &RelayHandle,
    target: &TargetHandle,
    sessions: Arc<FakeSessions>,
    key: Arc<DeviceKey>,
) -> (
    tokio::task::JoinHandle<anyhow::Result<()>>,
    mpsc::Receiver<scv_call_relay::tunnel::TunnelEvent>,
) {
    spawn_client_for_port(relay, target.addr.port(), sessions, key)
}

/// Spawn `run_tunnel` forwarding to an arbitrary local port on `127.0.0.1`.
#[allow(dead_code)]
pub fn spawn_client_for_port(
    relay: &RelayHandle,
    local_port: u16,
    sessions: Arc<FakeSessions>,
    key: Arc<DeviceKey>,
) -> (
    tokio::task::JoinHandle<anyhow::Result<()>>,
    mpsc::Receiver<scv_call_relay::tunnel::TunnelEvent>,
) {
    let cfg = scv_call_relay::tunnel::TunnelConfig {
        origin: format!("http://{}", relay.addr),
        user_id: USER_ID.to_owned(),
        channel_id: CHANNEL_ID.to_owned(),
        local_port,
    };
    let (tx, rx) = mpsc::channel(32);
    let handle = tokio::spawn(scv_call_relay::tunnel::run_tunnel(cfg, key, sessions, tx));
    (handle, rx)
}

/// Receive the next `Ready` or `Stopped` event, skipping informational
/// `Disconnected` events the client may emit in between.
pub async fn next_significant(
    rx: &mut mpsc::Receiver<scv_call_relay::tunnel::TunnelEvent>,
    wait: Duration,
) -> scv_call_relay::tunnel::TunnelEvent {
    timeout(wait, async {
        loop {
            match rx.recv().await {
                Some(
                    e @ scv_call_relay::tunnel::TunnelEvent::Ready { .. }
                    | e @ scv_call_relay::tunnel::TunnelEvent::Stopped { .. },
                ) => return e,
                Some(_) => continue,
                None => panic!("tunnel event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for a Ready/Stopped tunnel event")
}

/// Block until `cond` holds (polls every 20 ms).
pub async fn wait_for(wait: Duration, what: &str, mut cond: impl FnMut() -> bool) {
    timeout(wait, async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// Snapshot of the frames the peer (client under test) has sent so far.
pub fn peer_frames(probe: &RelayProbe) -> Vec<serde_json::Value> {
    probe.peer_frames.lock().unwrap().clone()
}

/// Keep only frames with `"type" == t` for one request `id`.
pub fn frames_for(
    frames: &[serde_json::Value],
    frame_type: &str,
    id: &str,
) -> Vec<serde_json::Value> {
    frames
        .iter()
        .filter(|v| {
            v.get("type").and_then(|t| t.as_str()) == Some(frame_type)
                && v.get("id").and_then(|i| i.as_str()) == Some(id)
        })
        .cloned()
        .collect()
}

/// Decode standard-base64 frame data (what the real gateway requires).
pub fn decode_data(data: &str) -> Vec<u8> {
    B64.decode(data).expect("frame data is standard base64")
}
