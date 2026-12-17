mod integration_common {
    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
    use axum::http::{HeaderMap, Uri};
    use axum::routing::any;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde_json::Value;
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::mpsc;

    pub const USER_ID: &str = "123e4567-e89b-12d3-a456-426614174000";
    pub const CHANNEL_ID: &str = "0123456789abcdef0123456789abcdef";
    pub const PATIENT: Duration = Duration::from_secs(10);

    #[derive(Debug, Default)]
    pub struct RelayProbe {
        pub peer_frames: Mutex<Vec<Value>>,
        pub transport_closes: AtomicUsize,
        pub upgrades: AtomicUsize,
        pub silent: std::sync::atomic::AtomicBool,
    }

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
        AppClose {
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

    pub async fn spawn_relay() -> RelayHandle {
        let probe = Arc::new(RelayProbe::default());
        let shared = RelayShared {
            probe: probe.clone(),
            current: Arc::new(Mutex::new(None)),
        };
        let app = Router::new()
            .route("/auth/app/tunnel", any(relay_upgrade))
            .with_state(shared.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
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
        State(shared): State<RelayShared>,
    ) -> impl axum::response::IntoResponse {
        shared.probe.upgrades.fetch_add(1, Ordering::SeqCst);
        let tunnel_id = headers
            .get("x-scv-tunnel-id")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        ws.on_upgrade(move |socket| relay_connection(socket, shared, tunnel_id))
    }

    async fn relay_connection(mut socket: WebSocket, shared: RelayShared, tunnel_id: String) {
        let Some(Ok(Message::Text(_))) = socket.recv().await else {
            return;
        };
        let ready = serde_json::json!({
            "type":"ready","tunnelId":tunnel_id,
            "url":format!("https://{tunnel_id}.scv.email/")
        });
        if socket.send(Message::text(ready.to_string())).await.is_err() {
            return;
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<RelayCmd>();
        *shared.current.lock().unwrap() = Some(tx);
        loop {
            tokio::select! {
                message = socket.recv() => match message {
                    None | Some(Err(_)) => break,
                    Some(Ok(Message::Close(_))) => {
                        shared.probe.transport_closes.fetch_add(1, Ordering::SeqCst);
                        break;
                    }
                    Some(Ok(Message::Text(text))) => {
                        if text == "ping" {
                            if shared.probe.silent.load(Ordering::SeqCst) {
                                continue;
                            }
                            if socket.send(Message::text("pong")).await.is_err() {
                                break;
                            }
                        } else if let Ok(value) = serde_json::from_str::<Value>(&text) {
                            shared.probe.peer_frames.lock().unwrap().push(value);
                        }
                    }
                    Some(Ok(_)) => {}
                },
                cmd = rx.recv() => match cmd {
                    None => break,
                    Some(RelayCmd::Credit { id }) => {
                        if socket.send(Message::text(serde_json::json!({"type":"credit","id":id}).to_string())).await.is_err() {
                            break;
                        }
                    }
                    Some(RelayCmd::Request { id, method, path, query, headers, body }) => {
                        let frame = serde_json::json!({
                            "type":"request","id":id,"method":method,"path":path,
                            "query":query,"headers":headers,"body":STANDARD.encode(body)
                        });
                        if socket.send(Message::text(frame.to_string())).await.is_err() {
                            break;
                        }
                    }
                    Some(RelayCmd::AppClose { code, reason }) => {
                        let frame = serde_json::json!({"type":"close","code":code,"reason":reason});
                        let _ = socket.send(Message::text(frame.to_string())).await;
                        let _ = socket.send(Message::Close(Some(axum::extract::ws::CloseFrame {
                            code,
                            reason: reason.into(),
                        }))).await;
                        break;
                    }
                }
            }
        }
    }

    pub struct TargetHandle {
        pub addr: SocketAddr,
    }

    pub async fn spawn_target() -> TargetHandle {
        let app = Router::new().route("/mcp", any(target_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        TargetHandle { addr }
    }

    async fn target_handler(uri: Uri) -> Bytes {
        if uri.query() == Some("mode=big") {
            Bytes::from(big_body())
        } else {
            Bytes::from_static(b"ok")
        }
    }

    pub fn big_body() -> Vec<u8> {
        (0..100_000u32).map(|i| b'a' + (i % 26) as u8).collect()
    }

    pub fn test_key() -> Arc<crate::auth::DeviceKey> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("scv-call-relay-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Arc::new(crate::auth::DeviceKey::load_or_create(&dir.join("device.json")).unwrap())
    }

    pub fn peer_frames(probe: &RelayProbe) -> Vec<Value> {
        probe.peer_frames.lock().unwrap().clone()
    }

    pub fn frames_for(frames: &[Value], frame_type: &str, id: &str) -> Vec<Value> {
        frames
            .iter()
            .filter(|value| value["type"] == frame_type && value["id"] == id)
            .cloned()
            .collect()
    }

    pub fn decode_data(data: &str) -> Vec<u8> {
        STANDARD.decode(data).unwrap()
    }

    pub async fn next_significant(
        rx: &mut mpsc::Receiver<crate::tunnel::TunnelEvent>,
        wait: Duration,
    ) -> crate::tunnel::TunnelEvent {
        tokio::time::timeout(wait, async {
            loop {
                match rx.recv().await {
                    Some(event @ crate::tunnel::TunnelEvent::Ready { .. })
                    | Some(event @ crate::tunnel::TunnelEvent::Stopped { .. }) => return event,
                    Some(_) => continue,
                    None => panic!("tunnel event channel closed"),
                }
            }
        })
        .await
        .unwrap()
    }

    pub async fn wait_for(wait: Duration, what: &str, mut cond: impl FnMut() -> bool) {
        tokio::time::timeout(wait, async {
            while !cond() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }
}

use super::{
    CreditWait, FlightControl, MAX_WEBSOCKET_MESSAGE, STABLE_CONNECTION, backoff_base_ms,
    drain_connection, enqueue_ping, filter_request_headers, filter_response_headers,
    forward_request, next_backoff_attempt, open_websocket, reject_flight, run_writer,
    send_outbound, session_rotation_delay, spawn_flight, try_send_outbound, tunnel_id_for,
    valid_path, valid_query, validate_ready, wait_credit, websocket_config,
};
use crate::frames::{
    AuthFrame, CancelFrame, ChunkFrame, CloseFrame, CreditFrame, EndFrame, ErrorFrame, Frame,
    HeadFrame, ReadyFrame, RequestFrame,
};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[test]
fn auth_frame_debug_redacts_the_session_token() {
    let auth = AuthFrame {
        version: 1,
        user_id: "user".into(),
        token: "scv_sess_secret".into(),
        kid: "kid".into(),
        ts: "1700000000".into(),
        nonce: "nonce".into(),
        signature: "signature".into(),
        channel_id: "channel".into(),
    };
    let rendered = format!("{auth:?}");
    assert!(!rendered.contains("scv_sess_secret"));
    assert!(rendered.contains("<redacted>"));
}

#[test]
fn ready_must_match_the_computed_id_and_public_origin() {
    let origin = url::Url::parse("wss://scv.email/auth/app/tunnel").unwrap();
    let id = "e354101fdd9f1b341cce68eac63f7207";
    let ready = ReadyFrame {
        tunnel_id: id.into(),
        url: format!("https://{id}.scv.email/"),
    };
    validate_ready(&origin, id, &ready).unwrap();
    let wrong_id = ReadyFrame {
        tunnel_id: "other".into(),
        ..ready.clone()
    };
    assert!(validate_ready(&origin, id, &wrong_id).is_err());
    let wrong_url = ReadyFrame {
        url: "https://attacker.example/".into(),
        ..ready
    };
    assert!(validate_ready(&origin, id, &wrong_url).is_err());

    let loopback = url::Url::parse("ws://127.0.0.1:8787/auth/app/tunnel").unwrap();
    let fixture = ReadyFrame {
        tunnel_id: id.into(),
        url: format!("https://{id}.scv.email/"),
    };
    validate_ready(&loopback, id, &fixture).unwrap();
}

#[test]
fn session_rotation_is_due_a_quarter_of_the_lifetime_before_expiry() {
    use std::time::Duration;

    // Regression (2026-12-16 19:19:54 KST 4401 drop): a 900 s session used
    // to start replacing only 60 s before expiry, too little for a
    // replacement that needs 40+ s. It now starts with 225 s left.
    assert_eq!(session_rotation_delay(900, 0), Duration::from_secs(675));
    assert_eq!(session_rotation_delay(900, 100), Duration::from_secs(600));
    // Short lifetimes keep the 60 s floor.
    assert_eq!(session_rotation_delay(65, 0), Duration::from_secs(5));
    assert_eq!(session_rotation_delay(240, 0), Duration::from_secs(180));
    assert_eq!(session_rotation_delay(30, 0), Duration::from_secs(30));
    assert_eq!(session_rotation_delay(0, 0), Duration::from_secs(0));
}

#[test]
fn tunnel_id_matches_fixed_vector_and_independent_sha2() {
    let user_id = "0f8fad5b-d9cb-469f-a165-70867728950e";
    let channel_id = "00112233445566778899aabbccddeeff";
    assert_eq!(
        tunnel_id_for(user_id, channel_id),
        "e354101fdd9f1b341cce68eac63f7207"
    );
    assert_eq!(tunnel_id_for(user_id, channel_id).len(), 32);

    let digest = Sha256::digest(format!("scv-review-tunnel-v1:{user_id}:{channel_id}").as_bytes());
    let independent: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(tunnel_id_for(user_id, channel_id), independent);
}

#[test]
fn frames_serialize_with_the_pinned_wire_shape() {
    let auth = Frame::Auth(AuthFrame {
        version: 1,
        user_id: "0f8fad5b-d9cb-469f-a165-70867728950e".into(),
        token: "scv_sess_example".into(),
        kid: "ZG1r5J2fAEj5T2d0".into(),
        ts: "1700000000".into(),
        nonce: "abcdefghijklmnop".into(),
        signature: "c2lnbmF0dXJl".into(),
        channel_id: "00112233445566778899aabbccddeeff".into(),
    });
    let auth_value = serde_json::to_value(&auth).unwrap();
    assert_eq!(
        auth_value,
        json!({
            "type": "auth",
            "version": 1,
            "userId": "0f8fad5b-d9cb-469f-a165-70867728950e",
            "token": "scv_sess_example",
            "kid": "ZG1r5J2fAEj5T2d0",
            "ts": "1700000000",
            "nonce": "abcdefghijklmnop",
            "signature": "c2lnbmF0dXJl",
            "channelId": "00112233445566778899aabbccddeeff"
        })
    );
    assert!(auth_value.get("takeover").is_none());

    let headers = BTreeMap::from([
        ("content-type".to_string(), "application/json".to_string()),
        ("mcp-session-id".to_string(), "session-1".to_string()),
    ]);
    let request = Frame::Request(RequestFrame {
        id: "req-1".into(),
        method: "POST".into(),
        path: "/mcp".into(),
        query: "?x=1".into(),
        headers: headers.clone(),
        body: "e30=".into(),
    });
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        json!({
            "type": "request",
            "id": "req-1",
            "method": "POST",
            "path": "/mcp",
            "query": "?x=1",
            "headers": {
                "content-type": "application/json",
                "mcp-session-id": "session-1"
            },
            "body": "e30="
        })
    );

    let ready = Frame::Ready(ReadyFrame {
        tunnel_id: "e354101fdd9f1b341cce68eac63f7207".into(),
        url: "https://e354101fdd9f1b341cce68eac63f7207.scv.email/".into(),
    });
    assert_eq!(
        serde_json::to_value(&ready).unwrap(),
        json!({
            "type": "ready",
            "tunnelId": "e354101fdd9f1b341cce68eac63f7207",
            "url": "https://e354101fdd9f1b341cce68eac63f7207.scv.email/"
        })
    );

    let close = Frame::Close(CloseFrame {
        code: 4410,
        reason: "tunnel_replaced".into(),
    });
    assert_eq!(
        serde_json::to_value(&close).unwrap(),
        json!({"type": "close", "code": 4410, "reason": "tunnel_replaced"})
    );

    let head = Frame::Head(HeadFrame {
        id: "req-1".into(),
        status: 200,
        headers: headers.clone(),
    });
    assert_eq!(
        serde_json::to_value(&head).unwrap(),
        json!({
            "type": "head",
            "id": "req-1",
            "status": 200,
            "headers": {
                "content-type": "application/json",
                "mcp-session-id": "session-1"
            }
        })
    );

    let chunk = Frame::Chunk(ChunkFrame {
        id: "req-1".into(),
        data: "aGVsbG8=".into(),
    });
    assert_eq!(
        serde_json::to_value(&chunk).unwrap(),
        json!({"type": "chunk", "id": "req-1", "data": "aGVsbG8="})
    );

    let frames = vec![
        auth,
        ready,
        close,
        request,
        head,
        chunk,
        Frame::End(EndFrame { id: "req-1".into() }),
        Frame::Error(ErrorFrame { id: "req-1".into() }),
        Frame::Credit(CreditFrame { id: "req-1".into() }),
        Frame::Cancel(CancelFrame { id: "req-1".into() }),
    ];
    for frame in &frames {
        let text = serde_json::to_string(frame).unwrap();
        assert_eq!(serde_json::from_str::<Frame>(&text).unwrap(), *frame);
    }
}

#[test]
fn request_headers_reject_ambiguous_case_variants() {
    let mut input = BTreeMap::from([("Content-Type".into(), "application/json".into())]);
    assert!(super::valid_request_headers(&input));
    input.insert("content-type".into(), "text/plain".into());
    assert!(
        !super::valid_request_headers(&input),
        "filtered to {:?}",
        filter_request_headers(&input)
    );
}

#[test]
fn request_header_filter_passes_only_the_allowlist() {
    let input = BTreeMap::from([
        ("Authorization".to_string(), "Bearer token".to_string()),
        ("accept-language".to_string(), "ko".to_string()),
        ("last-event-id".to_string(), "bad\r\nvalue".to_string()),
        ("cookie".to_string(), "sid=1".to_string()),
        ("host".to_string(), "127.0.0.1".to_string()),
        ("content-length".to_string(), "5".to_string()),
        ("x-scv-edge-meta".to_string(), "{}".to_string()),
    ]);
    let filtered = filter_request_headers(&input);
    assert_eq!(filtered.len(), 2);
    assert_eq!(
        filtered.get("authorization").unwrap().to_str().unwrap(),
        "Bearer token"
    );
    assert_eq!(
        filtered.get("accept-language").unwrap().to_str().unwrap(),
        "ko"
    );
    assert!(filtered.get("cookie").is_none());
    assert!(filtered.get("host").is_none());
    assert!(filtered.get("content-length").is_none());
    assert!(filtered.get("x-scv-edge-meta").is_none());
    assert!(filtered.get("last-event-id").is_none());

    let overlong = BTreeMap::from([("accept".to_string(), "a".repeat(8193))]);
    assert!(filter_request_headers(&overlong).is_empty());
}

#[test]
fn response_header_filter_passes_only_the_allowlist() {
    let mut raw = HeaderMap::new();
    raw.insert(
        HeaderName::from_static("content-type"),
        HeaderValue::from_static("text/event-stream"),
    );
    raw.insert(
        HeaderName::from_static("mcp-session-id"),
        HeaderValue::from_static("session-1"),
    );
    raw.insert(
        HeaderName::from_static("www-authenticate"),
        HeaderValue::from_static("Bearer realm=\"x\""),
    );
    raw.insert(
        HeaderName::from_static("set-cookie"),
        HeaderValue::from_static("sid=1"),
    );
    raw.insert(
        HeaderName::from_static("strict-transport-security"),
        HeaderValue::from_static("max-age=31536000"),
    );
    raw.insert(
        HeaderName::from_static("cache-control"),
        HeaderValue::from_static("no-store"),
    );
    raw.insert(
        HeaderName::from_static("content-length"),
        HeaderValue::from_static("12"),
    );
    let long = "a".repeat(8193);
    raw.insert(
        HeaderName::from_static("location"),
        HeaderValue::from_str(&long).unwrap(),
    );

    let filtered = filter_response_headers(&raw);
    assert_eq!(filtered.len(), 4);
    assert_eq!(
        filtered.get("content-type").map(String::as_str),
        Some("text/event-stream")
    );
    assert_eq!(
        filtered.get("mcp-session-id").map(String::as_str),
        Some("session-1")
    );
    assert_eq!(
        filtered.get("www-authenticate").map(String::as_str),
        Some("Bearer realm=\"x\"")
    );
    assert!(!filtered.contains_key("set-cookie"));
    assert!(!filtered.contains_key("strict-transport-security"));
    assert_eq!(
        filtered.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert!(!filtered.contains_key("content-length"));
    assert!(!filtered.contains_key("location"));
}

#[test]
fn path_and_query_validation_follows_the_gateway_contract() {
    assert!(valid_path("/mcp"));
    assert!(valid_path("/api/me"));
    assert!(valid_path("/api/bot/telegram"));
    assert!(valid_path("/oauth/authorize"));
    assert!(valid_path("/.well-known/oauth-protected-resource"));
    assert!(valid_path("/connect/x"));
    assert!(!valid_path("/"));
    assert!(!valid_path("/api/bot/"));
    assert!(!valid_path("/oauth/../x"));
    assert!(!valid_path("/mcp//x"));
    assert!(!valid_path("/mcp%2Fx"));
    assert!(!valid_path("/mcp?x"));
    assert!(!valid_path("/api/me "));
    assert!(!valid_path("/mcp/\u{d55c}"));

    assert!(valid_query(""));
    assert!(valid_query("?a=1&b=%20"));
    assert!(!valid_query("a=1"));
    assert!(!valid_query("?a=1#frag"));
    assert!(!valid_query("?a=1 "));
    assert!(!valid_query(&format!("?{}", "a".repeat(8192))));
}

#[test]
fn path_length_is_bounded() {
    let exact = format!("/oauth/{}", "a".repeat(2048 - "/oauth/".len()));
    assert_eq!(exact.len(), 2048);
    assert!(valid_path(&exact));
    let too_long = format!("/oauth/{}", "a".repeat(2048 - "/oauth/".len() + 1));
    assert_eq!(too_long.len(), 2049);
    assert!(!valid_path(&too_long));
}

struct StalledSink;

impl futures_util::Sink<tokio_tungstenite::tungstenite::Message> for StalledSink {
    type Error = std::io::Error;

    fn poll_ready(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Pending
    }

    fn start_send(
        self: std::pin::Pin<&mut Self>,
        _item: tokio_tungstenite::tungstenite::Message,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Pending
    }

    fn poll_close(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn stalled_writer_allows_cancel_and_times_out() {
    use std::time::Duration;
    use tokio::sync::{mpsc, watch};

    let (out_tx, out_rx) = mpsc::channel(1);
    let (closed_tx, mut closed_rx) = watch::channel(false);
    let writer = tokio::spawn(run_writer(
        StalledSink,
        out_rx,
        closed_tx,
        Duration::from_millis(80),
    ));

    // First message is pulled by the writer and stalls inside sink.send;
    // second message fills the bounded queue (capacity 1).
    assert!(
        out_tx
            .try_send(tokio_tungstenite::tungstenite::Message::Text(
                "first".into()
            ))
            .is_ok()
    );
    tokio::task::yield_now().await;
    assert!(
        out_tx
            .try_send(tokio_tungstenite::tungstenite::Message::Text(
                "second".into()
            ))
            .is_ok()
    );
    assert!(!try_send_outbound(
        &out_tx,
        &Frame::Error(ErrorFrame { id: "dup-1".into() })
    ));

    // A flight blocked trying to enqueue on the full queue unblocks immediately on cancel.
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let blocked_tx = out_tx.clone();
    let flight = tokio::spawn(async move {
        send_outbound(
            &blocked_tx,
            &mut cancel_rx,
            &Frame::End(EndFrame { id: "req-1".into() }),
        )
        .await
    });
    tokio::task::yield_now().await;
    cancel_tx.send(true).unwrap();
    let sent = tokio::time::timeout(Duration::from_millis(200), flight)
        .await
        .expect("cancel must unblock send_outbound while writer is stalled")
        .unwrap();
    assert!(!sent);

    // Writer hits write_timeout and signals closed_rx.
    tokio::time::timeout(Duration::from_secs(1), closed_rx.changed())
        .await
        .expect("stalled writer must time out")
        .unwrap();
    assert!(*closed_rx.borrow());
    writer.await.unwrap();
}

#[tokio::test]
async fn connect_times_out_when_the_gateway_never_answers() {
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    // Accepts TCP but never answers the WebSocket upgrade.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hold = tokio::spawn(async move {
        let (_socket, _) = listener.accept().await.unwrap();
        // Never close the accepted connection before the client times out.
        std::future::pending::<()>().await;
    });
    let request = format!("ws://{addr}/auth/app/tunnel")
        .into_client_request()
        .unwrap();
    let end = tokio::time::timeout(
        Duration::from_secs(10),
        open_websocket(request, Duration::from_millis(200)),
    )
    .await
    .expect("connect must give up on its own")
    .expect_err("a silent gateway is an error");
    assert!(end.reason.contains("timed out"), "{}", end.reason);
    hold.abort();
}

#[tokio::test]
async fn ping_is_skipped_on_a_full_queue_and_fails_only_when_closed() {
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;

    let (out_tx, mut out_rx) = mpsc::channel(1);
    assert!(enqueue_ping(&out_tx));
    // Queue full: the ping is skipped and the tunnel stays up.
    assert!(enqueue_ping(&out_tx));
    assert_eq!(out_rx.recv().await, Some(Message::Text("ping".into())));
    assert!(out_rx.try_recv().is_err());
    drop(out_rx);
    assert!(!enqueue_ping(&out_tx));
}

#[tokio::test]
async fn rejected_flight_error_waits_for_room_instead_of_disconnecting() {
    use std::time::Duration;
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;

    let pending = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (out_tx, mut out_rx) = mpsc::channel(1);
    out_tx.try_send(Message::Text("busy".into())).unwrap();
    assert!(reject_flight(&out_tx, "dup-1".into(), &pending));
    assert_eq!(out_rx.recv().await, Some(Message::Text("busy".into())));
    let queued = tokio::time::timeout(Duration::from_secs(1), out_rx.recv())
        .await
        .expect("error frame is delivered once there is room")
        .unwrap();
    let Message::Text(text) = queued else {
        panic!("text frame expected");
    };
    assert!(text.contains("dup-1") && text.contains("error"), "{text}");
    drop(out_rx);
    assert!(!reject_flight(&out_tx, "dup-2".into(), &pending));

    // A flood of rejections on a stuck queue spawns at most a bounded set of
    // waiters; the rest are dropped without ending the tunnel.
    let (stuck_tx, _stuck_rx) = mpsc::channel(1);
    stuck_tx.try_send(Message::Text("busy".into())).unwrap();
    let stuck_pending = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for i in 0..1000 {
        assert!(reject_flight(
            &stuck_tx,
            format!("flood-{i}"),
            &stuck_pending
        ));
    }
    assert!(stuck_pending.load(std::sync::atomic::Ordering::SeqCst) <= super::MAX_PENDING_REJECTS);
    // Waiters stuck on one connection must not consume another
    // connection's rejection budget.
    let fresh_pending = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (fresh_tx, mut fresh_rx) = mpsc::channel(1);
    fresh_tx.try_send(Message::Text("busy".into())).unwrap();
    assert!(reject_flight(&fresh_tx, "fresh-1".into(), &fresh_pending));
    assert_eq!(
        fresh_pending.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a fresh connection still gets its own waiting rejections"
    );
    assert_eq!(fresh_rx.recv().await, Some(Message::Text("busy".into())));
    let queued = tokio::time::timeout(Duration::from_secs(1), fresh_rx.recv())
        .await
        .expect("fresh rejection is delivered once there is room")
        .unwrap();
    let Message::Text(text) = queued else {
        panic!("text frame expected");
    };
    assert!(text.contains("fresh-1"), "{text}");
}

#[test]
fn backoff_grows_on_short_ready_disconnects_and_resets_after_stable_connection() {
    use std::time::Duration;

    let mut attempt = 0u32;
    let mut bases = Vec::new();
    for short in [
        Duration::from_secs(0),
        Duration::from_secs(1),
        Duration::from_secs(29),
    ] {
        attempt = next_backoff_attempt(attempt, Some(short), STABLE_CONNECTION);
        bases.push(backoff_base_ms(attempt));
        attempt = attempt.saturating_add(1);
    }
    assert_eq!(bases, vec![500, 1000, 2000]);
    assert_eq!(attempt, 3);

    // After staying Ready for at least STABLE_CONNECTION, backoff resets to 0.
    attempt = next_backoff_attempt(attempt, Some(STABLE_CONNECTION), STABLE_CONNECTION);
    assert_eq!(attempt, 0);
    assert_eq!(backoff_base_ms(attempt), 500);
}

#[tokio::test]
async fn excessive_request_headers_return_an_error_frame_without_forwarding() {
    use std::time::Duration;
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;

    let too_many = (0..65)
        .map(|index| (format!("x-header-{index}"), "value".to_string()))
        .collect::<BTreeMap<_, _>>();
    let overlong = BTreeMap::from([("accept".to_string(), "a".repeat(8193))]);
    for headers in [too_many, overlong] {
        let request = RequestFrame {
            id: "req-limits".into(),
            method: "GET".into(),
            path: "/mcp".into(),
            query: String::new(),
            headers,
            body: String::new(),
        };
        let (out_tx, mut out_rx) = mpsc::channel(1);
        let control = FlightControl::new();
        forward_request(
            "req-limits",
            request,
            &reqwest::Client::new(),
            "http://127.0.0.1:1",
            &out_tx,
            &control,
        )
        .await;
        let message = tokio::time::timeout(Duration::from_secs(1), out_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let Message::Text(text) = message else {
            panic!("expected text error frame")
        };
        assert!(matches!(
            serde_json::from_str::<Frame>(&text),
            Ok(Frame::Error(ErrorFrame { id })) if id == "req-limits"
        ));
    }
}

#[tokio::test]
async fn credit_wait_times_out_when_no_credit_arrives() {
    use std::time::Duration;
    use tokio::sync::watch;

    let (_credit_tx, mut credit_rx) = watch::channel(0u64);
    let (_cancel_tx, mut cancel_rx) = watch::channel(false);
    let result = {
        let mut seen = 0;
        wait_credit(
            &mut credit_rx,
            &mut cancel_rx,
            &mut seen,
            Duration::from_millis(50),
        )
        .await
    };
    assert_eq!(result, CreditWait::TimedOut);
}

#[tokio::test]
async fn credit_wait_consumes_one_surplus_credit_at_a_time() {
    use std::time::Duration;
    use tokio::sync::watch;

    // Two credits arrive in a burst before any wait (e.g. while the
    // flight task was still starting). Each wait must consume exactly
    // one; coalescing both into the first wait would stall the next
    // chunk until the credit timeout.
    let (credit_tx, mut credit_rx) = watch::channel(0u64);
    let (_cancel_tx, mut cancel_rx) = watch::channel(false);
    credit_tx.send_modify(|count| *count += 2);
    let mut seen = 0;
    for expected_seen in [1, 2] {
        let result = wait_credit(
            &mut credit_rx,
            &mut cancel_rx,
            &mut seen,
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(result, CreditWait::Credited);
        assert_eq!(seen, expected_seen);
    }
    let result = wait_credit(
        &mut credit_rx,
        &mut cancel_rx,
        &mut seen,
        Duration::from_millis(50),
    )
    .await;
    assert_eq!(result, CreditWait::TimedOut);
}

#[tokio::test]
async fn websocket_rejects_messages_above_the_configured_limit() {
    use futures_util::{SinkExt, StreamExt};
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let _ = socket
            .send(Message::Text("x".repeat(MAX_WEBSOCKET_MESSAGE + 1)))
            .await;
    });
    let request = format!("ws://{address}").into_client_request().unwrap();
    let (mut socket, _) =
        tokio_tungstenite::connect_async_with_config(request, Some(websocket_config()), false)
            .await
            .unwrap();
    let received = tokio::time::timeout(Duration::from_secs(2), socket.next())
        .await
        .expect("oversized WebSocket message must be rejected")
        .unwrap();
    assert!(received.is_err());
    server.abort();
}

struct RotationSessions {
    initial_ttl: u64,
    fail_calls: usize,
    permanent: Option<crate::auth::PermanentRelayError>,
    calls: std::sync::atomic::AtomicUsize,
    expiries: std::sync::Mutex<Vec<u64>>,
}

impl RotationSessions {
    fn new(initial_ttl: u64, fail_calls: usize) -> Self {
        Self {
            initial_ttl,
            fail_calls,
            permanent: None,
            calls: std::sync::atomic::AtomicUsize::new(0),
            expiries: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn permanent_error(mut self, error: crate::auth::PermanentRelayError) -> Self {
        self.permanent = Some(error);
        self
    }

    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl crate::auth::SessionSource for RotationSessions {
    fn session_token(&self) -> impl Future<Output = anyhow::Result<String>> + Send {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let expiry = if call == 0 {
            crate::auth::now_secs() + self.initial_ttl
        } else {
            crate::auth::now_secs() + 900
        };
        self.expiries.lock().unwrap().push(expiry);
        let fail = call > 0 && call <= self.fail_calls;
        let permanent = self.permanent;
        async move {
            if fail {
                match permanent {
                    Some(error) => Err(error.into()),
                    None => Err(anyhow::anyhow!("planned replacement failure")),
                }
            } else {
                Ok(format!("session-{call}"))
            }
        }
    }

    fn session_expires_at(&self) -> Option<u64> {
        self.expiries.lock().unwrap().last().copied()
    }

    fn invalidate(&self) {}
}

fn spawn_rotation_client(
    relay: &integration_common::RelayHandle,
    target: &integration_common::TargetHandle,
    sessions: std::sync::Arc<RotationSessions>,
) -> (
    tokio::task::JoinHandle<anyhow::Result<()>>,
    tokio::sync::mpsc::Receiver<crate::tunnel::TunnelEvent>,
) {
    let cfg = crate::tunnel::TunnelConfig {
        origin: format!("http://{}", relay.addr),
        user_id: integration_common::USER_ID.into(),
        channel_id: integration_common::CHANNEL_ID.into(),
        local_port: target.addr.port(),
    };
    let (tx, rx) = tokio::sync::mpsc::channel(32);
    let handle = tokio::spawn(crate::tunnel::run_tunnel(
        cfg,
        integration_common::test_key(),
        sessions,
        tx,
    ));
    (handle, rx)
}

fn spawn_outcome_client<S: crate::auth::SessionSource>(
    relay: &integration_common::RelayHandle,
    target: &integration_common::TargetHandle,
    sessions: std::sync::Arc<S>,
) -> (
    tokio::task::JoinHandle<anyhow::Result<crate::tunnel::TunnelOutcome>>,
    tokio::sync::mpsc::Receiver<crate::tunnel::TunnelEvent>,
) {
    let cfg = crate::tunnel::TunnelConfig {
        origin: format!("http://{}", relay.addr),
        user_id: integration_common::USER_ID.into(),
        channel_id: integration_common::CHANNEL_ID.into(),
        local_port: target.addr.port(),
    };
    let (tx, rx) = tokio::sync::mpsc::channel(32);
    let handle = tokio::spawn(crate::tunnel::run_tunnel_with_outcome(
        cfg,
        integration_common::test_key(),
        sessions,
        tx,
    ));
    (handle, rx)
}

async fn complete_small_request(relay: &integration_common::RelayHandle, id: &str) {
    relay.send(integration_common::RelayCmd::Request {
        id: id.into(),
        method: "GET".into(),
        path: "/mcp".into(),
        query: String::new(),
        headers: std::collections::HashMap::new(),
        body: Vec::new(),
    });
    integration_common::wait_for(integration_common::PATIENT, "head", || {
        !integration_common::frames_for(&integration_common::peer_frames(&relay.probe), "head", id)
            .is_empty()
    })
    .await;
    integration_common::wait_for(integration_common::PATIENT, "chunk", || {
        !integration_common::frames_for(&integration_common::peer_frames(&relay.probe), "chunk", id)
            .is_empty()
    })
    .await;
    relay.send(integration_common::RelayCmd::Credit { id: id.into() });
    integration_common::wait_for(integration_common::PATIENT, "end", || {
        !integration_common::frames_for(&integration_common::peer_frames(&relay.probe), "end", id)
            .is_empty()
    })
    .await;
}

#[tokio::test]
async fn silent_gateway_triggers_receive_timeout_and_reconnect() {
    use crate::tunnel::TunnelEvent;
    use integration_common::{PATIENT, next_significant};
    use std::time::Duration;

    let relay = integration_common::spawn_relay().await;
    relay
        .probe
        .silent
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let target = integration_common::spawn_target().await;
    let sessions = std::sync::Arc::new(RotationSessions::new(900, 0));
    // Same code path as production (RECEIVE_TIMEOUT = 3 x PING_INTERVAL =
    // 90 s), shortened for this current-thread test only.
    let receive_timeout = Duration::from_secs(3);
    crate::tunnel::RECEIVE_TIMEOUT_OVERRIDE.with(|cell| cell.set(Some(receive_timeout)));
    let (handle, mut events) = spawn_rotation_client(&relay, &target, sessions);
    assert!(matches!(
        next_significant(&mut events, PATIENT).await,
        TunnelEvent::Ready { .. }
    ));
    let start = tokio::time::Instant::now();
    let event = tokio::time::timeout(receive_timeout + Duration::from_secs(2), events.recv())
        .await
        .unwrap();
    assert!(matches!(
        event,
        Some(TunnelEvent::Disconnected { code: None, reason }) if reason == "receive timeout"
    ));
    assert!(start.elapsed() >= receive_timeout - Duration::from_millis(500));
    assert!(matches!(
        next_significant(&mut events, PATIENT).await,
        TunnelEvent::Ready { .. }
    ));
    handle.abort();
}

#[tokio::test]
async fn drain_bounds_close_and_join_when_writer_is_stuck() {
    use futures_util::StreamExt;
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(stream).await.unwrap()
    });
    let (client, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
        .await
        .unwrap();
    let _server = server.await.unwrap();
    let (_sink, stream) = client.split();
    let (out_tx, _out_rx) = tokio::sync::mpsc::channel(1);
    out_tx.try_send(Message::Text("ping".into())).unwrap();
    let writer = tokio::spawn(std::future::pending::<()>());
    let abort = writer.abort_handle();
    let drain = drain_connection(stream, writer, Default::default(), out_tx);
    tokio::time::timeout(Duration::from_millis(5500), async {
        drain.await;
        while !abort.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn drain_keeps_credit_flow_and_rejects_new_heads() {
    use futures_util::{SinkExt, StreamExt};
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let target = integration_common::spawn_target().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(stream).await.unwrap()
    });
    let request = format!("ws://{address}").into_client_request().unwrap();
    let (client, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let server = server.await.unwrap();
    let (sink, stream) = futures_util::StreamExt::split(client);
    let (mut server_sink, mut server_stream) = futures_util::StreamExt::split(server);
    let flights = Arc::new(Mutex::new(HashMap::new()));
    let (out_tx, out_rx) = mpsc::channel(64);
    let (closed_tx, _closed_rx) = tokio::sync::watch::channel(false);
    let writer = tokio::spawn(run_writer(
        sink,
        out_rx,
        closed_tx,
        std::time::Duration::from_secs(1),
    ));
    let request_frame = RequestFrame {
        id: "big-drain".into(),
        method: "GET".into(),
        path: "/mcp".into(),
        query: "?mode=big".into(),
        headers: BTreeMap::new(),
        body: String::new(),
    };
    assert!(
        spawn_flight(
            request_frame,
            reqwest::Client::new(),
            format!("http://{}", target.addr),
            out_tx.clone(),
            flights.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
        .await
    );
    let drain = tokio::spawn(drain_connection(stream, writer, flights, out_tx));
    let mut received = Vec::new();
    let mut saw_end = false;
    let mut rejected_new_head = false;
    tokio::time::timeout(integration_common::PATIENT, async {
        while let Some(message) = server_stream.next().await {
            let Ok(Message::Text(text)) = message else {
                continue;
            };
            let Ok(frame) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            match frame["type"].as_str().unwrap_or_default() {
                "chunk" => {
                    received.extend(integration_common::decode_data(
                        frame["data"].as_str().unwrap(),
                    ));
                    if !rejected_new_head {
                        server_sink
                            .send(Message::Text(
                                serde_json::json!({
                                    "type":"request","id":"new-during-drain","method":"GET",
                                    "path":"/mcp","query":"","headers":{},"body":""
                                })
                                .to_string(),
                            ))
                            .await
                            .unwrap();
                    }
                    server_sink
                        .send(Message::Text(
                            serde_json::json!({"type":"credit","id":"big-drain"}).to_string(),
                        ))
                        .await
                        .unwrap();
                }
                "error" if frame["id"] == "new-during-drain" => {
                    rejected_new_head = true;
                }
                "end" => {
                    saw_end = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("drain must finish the multi-chunk response");
    assert_eq!(received, integration_common::big_body());
    assert!(saw_end);
    assert!(rejected_new_head);
    tokio::time::timeout(integration_common::PATIENT, drain)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn handoff_switches_new_requests_after_replacement_ready() {
    let relay = integration_common::spawn_relay().await;
    let target = integration_common::spawn_target().await;
    let sessions = std::sync::Arc::new(RotationSessions::new(3, 0));
    let (handle, mut events) = spawn_rotation_client(&relay, &target, sessions);
    assert!(matches!(
        integration_common::next_significant(&mut events, integration_common::PATIENT).await,
        crate::tunnel::TunnelEvent::Ready { .. }
    ));
    complete_small_request(&relay, "before-handoff").await;
    assert!(matches!(
        integration_common::next_significant(&mut events, integration_common::PATIENT).await,
        crate::tunnel::TunnelEvent::Ready { .. }
    ));
    complete_small_request(&relay, "after-handoff").await;
    relay.send(integration_common::RelayCmd::AppClose {
        code: 4410,
        reason: "tunnel_replaced".into(),
    });
    tokio::time::timeout(integration_common::PATIENT, handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn failed_replacement_keeps_old_connection_serving_until_retry() {
    let relay = integration_common::spawn_relay().await;
    let target = integration_common::spawn_target().await;
    let sessions = std::sync::Arc::new(RotationSessions::new(65, 1));
    let (handle, mut events) = spawn_rotation_client(&relay, &target, sessions.clone());
    assert!(matches!(
        integration_common::next_significant(&mut events, integration_common::PATIENT).await,
        crate::tunnel::TunnelEvent::Ready { .. }
    ));
    integration_common::wait_for(integration_common::PATIENT, "failed replacement", || {
        sessions.calls() >= 2
    })
    .await;
    complete_small_request(&relay, "during-replacement-retry").await;
    assert!(matches!(
        integration_common::next_significant(&mut events, integration_common::PATIENT).await,
        crate::tunnel::TunnelEvent::Ready { .. }
    ));
    relay.send(integration_common::RelayCmd::AppClose {
        code: 4410,
        reason: "tunnel_replaced".into(),
    });
    tokio::time::timeout(integration_common::PATIENT, handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn replacement_close_4409_stops_instead_of_retrying_until_expiry() {
    use axum::Router;
    use axum::extract::State;
    use axum::extract::ws::{Message, WebSocketUpgrade};
    use axum::http::HeaderMap;
    use axum::routing::any;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let upgrades = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/auth/app/tunnel",
            any(
                |ws: WebSocketUpgrade,
                 headers: HeaderMap,
                 State(upgrades): State<Arc<AtomicUsize>>| async move {
                    let attempt = upgrades.fetch_add(1, Ordering::SeqCst);
                    let tunnel_id = headers
                        .get("x-scv-tunnel-id")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    ws.on_upgrade(move |mut socket| async move {
                        let Some(Ok(Message::Text(_))) = socket.recv().await else {
                            return;
                        };
                        if attempt == 0 {
                            let ready = serde_json::json!({
                                "type": "ready",
                                "tunnelId": tunnel_id,
                                "url": format!("https://{tunnel_id}.scv.email/")
                            });
                            if socket.send(Message::text(ready.to_string())).await.is_err() {
                                return;
                            }
                            loop {
                                match socket.recv().await {
                                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                                    Some(Ok(_)) => {}
                                }
                            }
                        } else {
                            let close = serde_json::json!({
                                "type": "close",
                                "code": 4409,
                                "reason": "tunnel_active"
                            });
                            let _ = socket.send(Message::text(close.to_string())).await;
                            let _ = socket
                                .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                                    code: 4409,
                                    reason: "tunnel_active".into(),
                                })))
                                .await;
                        }
                    })
                },
            ),
        )
        .with_state(upgrades.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let target = integration_common::spawn_target().await;
    let sessions = Arc::new(RotationSessions::new(61, 0));
    let cfg = crate::tunnel::TunnelConfig {
        origin: format!("http://{addr}"),
        user_id: integration_common::USER_ID.into(),
        channel_id: integration_common::CHANNEL_ID.into(),
        local_port: target.addr.port(),
    };
    let (tx, mut events) = tokio::sync::mpsc::channel(32);
    let handle = tokio::spawn(crate::tunnel::run_tunnel_with_outcome(
        cfg,
        integration_common::test_key(),
        sessions,
        tx,
    ));
    assert!(matches!(
        integration_common::next_significant(&mut events, integration_common::PATIENT).await,
        crate::tunnel::TunnelEvent::Ready { .. }
    ));
    let event =
        integration_common::next_significant(&mut events, integration_common::PATIENT).await;
    match event {
        crate::tunnel::TunnelEvent::Stopped { reason } => {
            assert_eq!(reason, "tunnel_active");
        }
        other => panic!("expected Stopped, got {other:?}"),
    }
    let outcome = tokio::time::timeout(integration_common::PATIENT, handle)
        .await
        .expect("replacement 4409 must stop the tunnel")
        .expect("join")
        .expect("run_tunnel_with_outcome returns Ok");
    assert_eq!(outcome, crate::tunnel::TunnelOutcome::Stopped);
    assert_eq!(upgrades.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn old_4410_during_replacement_retry_gap_waits_for_retry() {
    let relay = integration_common::spawn_relay().await;
    let target = integration_common::spawn_target().await;
    // First session expires in 65s, so replacement starts after 5s and
    // its first session acquisition fails, entering the 1s retry gap.
    let sessions = std::sync::Arc::new(RotationSessions::new(65, 1));
    let (handle, mut events) = spawn_rotation_client(&relay, &target, sessions.clone());
    assert!(matches!(
        integration_common::next_significant(&mut events, integration_common::PATIENT).await,
        crate::tunnel::TunnelEvent::Ready { .. }
    ));
    integration_common::wait_for(integration_common::PATIENT, "failed replacement", || {
        sessions.calls() >= 2
    })
    .await;
    // Let the failed replacement settle into the retry gap, then close
    // the old connection with 4410 before the retry fires.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    relay.send(integration_common::RelayCmd::AppClose {
        code: 4410,
        reason: "tunnel_replaced".into(),
    });
    // The retry must still run and produce a second Ready instead of
    // the tunnel stopping on the old connection's 4410.
    assert!(matches!(
        integration_common::next_significant(&mut events, integration_common::PATIENT).await,
        crate::tunnel::TunnelEvent::Ready { .. }
    ));
    relay.send(integration_common::RelayCmd::AppClose {
        code: 4410,
        reason: "tunnel_replaced".into(),
    });
    tokio::time::timeout(integration_common::PATIENT, handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// Regression (2026-12-16 19:19:54 KST): replacement attempts that failed
/// before the session expired left no trace in the service log; only the
/// final `4401` drop was visible. Each failed attempt is now reported as
/// `TunnelEvent::ReplacementFailed` while the old connection keeps serving,
/// and the retry still produces the replacement.
#[tokio::test]
async fn failed_replacement_attempt_is_reported_and_retried() {
    let relay = integration_common::spawn_relay().await;
    let target = integration_common::spawn_target().await;
    // First session expires in 65 s: replacement starts after 5 s and its
    // first session acquisition fails.
    let sessions = std::sync::Arc::new(RotationSessions::new(65, 1));
    let (handle, mut events) = spawn_rotation_client(&relay, &target, sessions.clone());
    assert!(matches!(
        integration_common::next_significant(&mut events, integration_common::PATIENT).await,
        crate::tunnel::TunnelEvent::Ready { .. }
    ));
    let mut saw_failure = false;
    loop {
        let event = tokio::time::timeout(integration_common::PATIENT, events.recv())
            .await
            .expect("event before timeout")
            .expect("event channel open");
        match event {
            crate::tunnel::TunnelEvent::ReplacementFailed { reason, .. } => {
                assert!(reason.contains("session token"), "reason: {reason}");
                saw_failure = true;
            }
            crate::tunnel::TunnelEvent::Ready { .. } => break,
            other => panic!("expected ReplacementFailed then Ready, got {other:?}"),
        }
    }
    assert!(
        saw_failure,
        "failed replacement must be reported before the retry's Ready"
    );
    handle.abort();
}

#[tokio::test]
async fn drain_ignores_pong_text_and_finishes_flights() {
    use futures_util::{SinkExt, StreamExt};
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let target = integration_common::spawn_target().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(stream).await.unwrap()
    });
    let request = format!("ws://{address}").into_client_request().unwrap();
    let (client, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let server = server.await.unwrap();
    let (sink, stream) = futures_util::StreamExt::split(client);
    let (mut server_sink, mut server_stream) = futures_util::StreamExt::split(server);
    let flights = Arc::new(Mutex::new(HashMap::new()));
    let (out_tx, out_rx) = mpsc::channel(64);
    let (closed_tx, _closed_rx) = tokio::sync::watch::channel(false);
    let writer = tokio::spawn(run_writer(
        sink,
        out_rx,
        closed_tx,
        std::time::Duration::from_secs(1),
    ));
    let request_frame = RequestFrame {
        id: "pong-drain".into(),
        method: "GET".into(),
        path: "/mcp".into(),
        query: String::new(),
        headers: BTreeMap::new(),
        body: String::new(),
    };
    assert!(
        spawn_flight(
            request_frame,
            reqwest::Client::new(),
            format!("http://{}", target.addr),
            out_tx.clone(),
            flights.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
        .await
    );
    let drain = tokio::spawn(drain_connection(stream, writer, flights, out_tx));
    let mut saw_end = false;
    tokio::time::timeout(integration_common::PATIENT, async {
        while let Some(message) = server_stream.next().await {
            let Ok(Message::Text(text)) = message else {
                continue;
            };
            let Ok(frame) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            match frame["type"].as_str().unwrap_or_default() {
                "chunk" => {
                    server_sink
                        .send(Message::Text("pong".to_string()))
                        .await
                        .unwrap();
                    server_sink
                        .send(Message::Text(
                            serde_json::json!({"type":"credit","id":"pong-drain"}).to_string(),
                        ))
                        .await
                        .unwrap();
                }
                "end" => {
                    saw_end = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("pong during drain must not abort in-flight flights");
    assert!(saw_end);
    tokio::time::timeout(integration_common::PATIENT, drain)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn terminal_close_still_stops_when_event_receiver_is_dropped() {
    let relay = integration_common::spawn_relay().await;
    let target = integration_common::spawn_target().await;
    let sessions = std::sync::Arc::new(RotationSessions::new(900, 0));
    let (handle, mut events) = spawn_outcome_client(&relay, &target, sessions);
    assert!(matches!(
        integration_common::next_significant(&mut events, integration_common::PATIENT).await,
        crate::tunnel::TunnelEvent::Ready { .. }
    ));
    drop(events);
    relay.send(integration_common::RelayCmd::AppClose {
        code: 4410,
        reason: "tunnel_replaced".into(),
    });
    let outcome = tokio::time::timeout(integration_common::PATIENT, handle)
        .await
        .expect("terminal close must finish the tunnel")
        .expect("join")
        .expect("tunnel outcome");
    assert_eq!(outcome, crate::tunnel::TunnelOutcome::Stopped);
}

#[tokio::test]
async fn short_ready_unauthorized_renewal_stops_after_one_renewal() {
    let relay = integration_common::spawn_relay().await;
    let target = integration_common::spawn_target().await;
    let sessions = std::sync::Arc::new(RotationSessions::new(900, 0));
    let (handle, mut events) = spawn_outcome_client(&relay, &target, sessions.clone());

    assert!(matches!(
        integration_common::next_significant(&mut events, integration_common::PATIENT).await,
        crate::tunnel::TunnelEvent::Ready { .. }
    ));
    relay.send(integration_common::RelayCmd::AppClose {
        code: 1008,
        reason: "Unauthorized".into(),
    });
    assert!(matches!(
        integration_common::next_significant(&mut events, integration_common::PATIENT).await,
        crate::tunnel::TunnelEvent::Ready { .. }
    ));
    relay.send(integration_common::RelayCmd::AppClose {
        code: 1008,
        reason: "Unauthorized".into(),
    });
    let event =
        integration_common::next_significant(&mut events, integration_common::PATIENT).await;
    match event {
        crate::tunnel::TunnelEvent::Stopped { reason } => {
            assert_eq!(reason, "1008 Unauthorized after session renewal");
        }
        other => panic!("expected Stopped, got {other:?}"),
    }
    let outcome = tokio::time::timeout(integration_common::PATIENT, handle)
        .await
        .expect("repeated Unauthorized after Ready must stop")
        .expect("join")
        .expect("run_tunnel_with_outcome returns Ok");
    assert_eq!(outcome, crate::tunnel::TunnelOutcome::Stopped);
    assert_eq!(
        relay
            .probe
            .upgrades
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
}

struct PermanentSessions {
    calls: std::sync::atomic::AtomicUsize,
    error: crate::auth::PermanentRelayError,
}

impl crate::auth::SessionSource for PermanentSessions {
    fn session_token(&self) -> impl Future<Output = anyhow::Result<String>> + Send {
        let _ = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let error = self.error;
        async move { Err(error.into()) }
    }

    fn invalidate(&self) {}
}

#[tokio::test]
async fn permanent_session_error_stops_without_retrying() {
    let relay = integration_common::spawn_relay().await;
    let target = integration_common::spawn_target().await;
    let sessions = std::sync::Arc::new(PermanentSessions {
        calls: std::sync::atomic::AtomicUsize::new(0),
        error: crate::auth::PermanentRelayError::DeviceRevoked,
    });
    let (handle, mut events) = spawn_outcome_client(&relay, &target, sessions.clone());
    let event =
        integration_common::next_significant(&mut events, integration_common::PATIENT).await;
    match event {
        crate::tunnel::TunnelEvent::Stopped { reason } => {
            assert_eq!(
                reason,
                "device revoked; run `scv-call relay login --new-key`"
            );
        }
        other => panic!("expected Stopped, got {other:?}"),
    }
    let outcome = tokio::time::timeout(integration_common::PATIENT, handle)
        .await
        .expect("permanent session error must stop the tunnel")
        .expect("join")
        .expect("run_tunnel_with_outcome returns Ok");
    assert_eq!(outcome, crate::tunnel::TunnelOutcome::Stopped);
    assert_eq!(sessions.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        relay
            .probe
            .upgrades
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn permanent_session_error_during_rotation_stops() {
    let relay = integration_common::spawn_relay().await;
    let target = integration_common::spawn_target().await;
    let sessions = std::sync::Arc::new(
        RotationSessions::new(1, 1).permanent_error(crate::auth::PermanentRelayError::Forbidden),
    );
    let (handle, mut events) = spawn_outcome_client(&relay, &target, sessions.clone());
    assert!(matches!(
        integration_common::next_significant(&mut events, integration_common::PATIENT).await,
        crate::tunnel::TunnelEvent::Ready { .. }
    ));
    let event =
        integration_common::next_significant(&mut events, integration_common::PATIENT).await;
    match event {
        crate::tunnel::TunnelEvent::Stopped { reason } => {
            assert_eq!(reason, "relay access forbidden");
        }
        other => panic!("expected Stopped, got {other:?}"),
    }
    let outcome = tokio::time::timeout(integration_common::PATIENT, handle)
        .await
        .expect("permanent error during rotation must stop the tunnel")
        .expect("join")
        .expect("run_tunnel_with_outcome returns Ok");
    assert_eq!(outcome, crate::tunnel::TunnelOutcome::Stopped);
    assert!(sessions.calls() >= 2);
}

#[tokio::test]
async fn rotation_chain_preserves_cumulative_ready_duration_after_replacement() {
    use crate::auth::SessionSource as _;
    use crate::tunnel::{
        TunnelConfig, TunnelEvent, connect_ready, serve_connection, tunnel_ws_url,
    };
    use std::time::Duration;

    let relay = integration_common::spawn_relay().await;
    let target = integration_common::spawn_target().await;
    let sessions = std::sync::Arc::new(RotationSessions::new(1, 0));
    let key = std::sync::Arc::new(integration_common::test_key());
    let cfg = TunnelConfig {
        origin: format!("http://{}", relay.addr),
        user_id: integration_common::USER_ID.to_string(),
        channel_id: integration_common::CHANNEL_ID.to_string(),
        local_port: target.addr.port(),
    };
    let ws_url = tunnel_ws_url(&cfg.origin).unwrap();
    let tunnel_id = tunnel_id_for(&cfg.user_id, &cfg.channel_id);
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let local_base = format!("http://127.0.0.1:{}", cfg.local_port);
    let (tx, mut events) = tokio::sync::mpsc::channel(32);

    let token = sessions.session_token().await.unwrap();
    let expires = sessions.session_expires_at().unwrap();
    let mut conn = match connect_ready(&cfg, &key, &ws_url, &tunnel_id, token, expires, &tx).await {
        Ok(conn) => conn,
        Err(end) => panic!("initial connection failed: {} ({:?})", end.reason, end.code),
    };
    assert!(matches!(
        integration_common::next_significant(&mut events, integration_common::PATIENT).await,
        TunnelEvent::Ready { .. }
    ));

    // Backdate the initial connection's ready_at so the chain has been ready
    // longer than STABLE_CONNECTION before rotating to a brand-new replacement.
    conn.ready_at = tokio::time::Instant::now()
        .checked_sub(STABLE_CONNECTION + Duration::from_secs(5))
        .expect("monotonic clock past STABLE_CONNECTION");

    let serve_handle = tokio::spawn(async move {
        serve_connection(
            &cfg,
            &key,
            &ws_url,
            &tunnel_id,
            &sessions,
            &client,
            &local_base,
            &tx,
            conn,
        )
        .await
    });

    // Wait for the replacement connection to become Ready (second Ready event).
    assert!(matches!(
        integration_common::next_significant(&mut events, integration_common::PATIENT).await,
        TunnelEvent::Ready { .. }
    ));
    // Immediately close the brand-new replacement connection with 1008 Unauthorized.
    relay.send(integration_common::RelayCmd::AppClose {
        code: 1008,
        reason: "Unauthorized".into(),
    });

    let end = tokio::time::timeout(integration_common::PATIENT, serve_handle)
        .await
        .expect("serve_connection must finish")
        .expect("join");
    assert_eq!(end.code, Some(1008));
    assert_eq!(end.reason, "Unauthorized");
    let ready_for = end.ready_for.expect("ready_for must be set");
    assert!(
        ready_for >= STABLE_CONNECTION,
        "cumulative chain duration must be >= STABLE_CONNECTION, got {ready_for:?}"
    );
}

#[tokio::test]
async fn permanent_origin_forbidden_not_found_and_invalid_input_stop_tunnel() {
    for error in [
        crate::auth::PermanentRelayError::OriginForbidden,
        crate::auth::PermanentRelayError::NotFound,
        crate::auth::PermanentRelayError::InvalidInput,
        crate::auth::PermanentRelayError::InvalidGrant,
    ] {
        let relay = integration_common::spawn_relay().await;
        let target = integration_common::spawn_target().await;
        let sessions = std::sync::Arc::new(PermanentSessions {
            calls: std::sync::atomic::AtomicUsize::new(0),
            error,
        });
        let (handle, mut events) = spawn_outcome_client(&relay, &target, sessions.clone());
        let event =
            integration_common::next_significant(&mut events, integration_common::PATIENT).await;
        match event {
            crate::tunnel::TunnelEvent::Stopped { reason } => {
                assert_eq!(reason, error.to_string());
            }
            other => panic!("expected Stopped for {error:?}, got {other:?}"),
        }
        let outcome = tokio::time::timeout(integration_common::PATIENT, handle)
            .await
            .expect("permanent error must stop tunnel")
            .expect("join")
            .expect("run_tunnel_with_outcome returns Ok");
        assert_eq!(outcome, crate::tunnel::TunnelOutcome::Stopped);
        assert_eq!(sessions.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
