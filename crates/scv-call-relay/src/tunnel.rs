//! Client for the scv.email relay tunnel protocol.
//!
//! Connects to `/auth/app/tunnel`, authenticates with a device-signed auth
//! frame, forwards `request` frames to the local `scv-call serve` listener, and
//! streams responses back under the gateway's credit flow control.

use crate::auth::{DeviceKey, PermanentRelayError, SessionSource, fresh_nonce, now_secs};
use crate::frames::{
    AuthFrame, ChunkFrame, EndFrame, ErrorFrame, Frame, HeadFrame, ReadyFrame, RequestFrame,
};
use anyhow::{Context, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::stream::SplitStream;
use futures_util::{SinkExt, StreamExt};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};
use url::{Host, Url};

const REQUEST_HEADERS: [&str; 9] = [
    "authorization",
    "accept",
    "accept-language",
    "content-type",
    "mcp-session-id",
    "mcp-protocol-version",
    "last-event-id",
    "origin",
    "sec-fetch-site",
];

const RESPONSE_HEADERS: [&str; 16] = [
    "content-type",
    "content-encoding",
    "cache-control",
    "pragma",
    "content-security-policy",
    "x-frame-options",
    "referrer-policy",
    "x-content-type-options",
    "allow",
    "location",
    "www-authenticate",
    "retry-after",
    "mcp-session-id",
    "mcp-protocol-version",
    "x-scvrelay-pending",
    "x-scv-call-relay-pending",
];

const TUNNEL_PATH: &str = "/auth/app/tunnel";
const CHUNK_LIMIT: usize = 32 * 1024;
const BODY_LIMIT: usize = 1024 * 1024;
const MAX_ENCODED_BODY: usize = BODY_LIMIT.div_ceil(3) * 4;
const MAX_PATH_BYTES: usize = 2048;
const HEADER_VALUE_LIMIT: usize = 8192;
const MAX_REQUEST_HEADERS: usize = 64;
const MAX_FLIGHTS: usize = 32;
const OUTBOUND_QUEUE: usize = 64;
const MAX_WEBSOCKET_MESSAGE: usize = 2 * 1024 * 1024;
// Bound the wait for response headers and each idle wait for body bytes,
// not the lifetime of an active stream.
const FLIGHT_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a timed-out flight waits for room in the outbound queue to tell
/// the relay it failed, instead of dropping the `error` frame when full.
const FLIGHT_ERROR_WAIT: Duration = Duration::from_secs(5);
const CREDIT_TIMEOUT: Duration = Duration::from_secs(75);
const DEFAULT_SESSION_TTL: u64 = 900;
const SESSION_ROTATION_MARGIN: u64 = 60;
const ROTATION_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const ROTATION_RETRY: Duration = Duration::from_secs(1);
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const STABLE_CONNECTION: Duration = Duration::from_secs(30);
const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// TCP connect, TLS and the WebSocket upgrade together. Without a bound an
/// unresponsive gateway would hold the tunnel attempt forever.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const PING_INTERVAL: Duration = Duration::from_secs(30);
const RECEIVE_TIMEOUT: Duration = PING_INTERVAL.saturating_mul(3);

#[cfg(test)]
thread_local! {
    /// Test-only override of [`RECEIVE_TIMEOUT`] for tunnels served on the
    /// current thread (a `#[tokio::test]` current-thread runtime), so the
    /// silent-gateway test proves the timeout in seconds instead of 90 s
    /// without changing timing for any other test.
    pub(crate) static RECEIVE_TIMEOUT_OVERRIDE: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// Test-only override of [`FLIGHT_TIMEOUT`] for flights run on the
    /// current thread, so the timed-out-flight test runs in milliseconds.
    pub(crate) static FLIGHT_TIMEOUT_OVERRIDE: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

fn flight_timeout() -> Duration {
    #[cfg(test)]
    {
        if let Some(timeout) = FLIGHT_TIMEOUT_OVERRIDE.with(std::cell::Cell::get) {
            return timeout;
        }
    }
    FLIGHT_TIMEOUT
}

fn receive_timeout() -> Duration {
    #[cfg(test)]
    {
        if let Some(timeout) = RECEIVE_TIMEOUT_OVERRIDE.with(std::cell::Cell::get) {
            return timeout;
        }
    }
    RECEIVE_TIMEOUT
}
const MAX_FRAMING_FAILURES: u32 = 3;

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Tunnel id: first 16 bytes of SHA-256 over
/// `scv-review-tunnel-v1:<user_id>:<channel_id>`, as 32 lowercase hex digits.
pub fn tunnel_id_for(user_id: &str, channel_id: &str) -> String {
    let input = format!("scv-review-tunnel-v1:{user_id}:{channel_id}");
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Settings for one relay tunnel connection loop.
#[derive(Debug, Clone)]
pub struct TunnelConfig {
    /// Relay origin, e.g. `https://scv.email`; loopback `http://127.0.0.1:N` is
    /// accepted for tests and connects with `ws://`.
    pub origin: String,
    pub user_id: String,
    pub channel_id: String,
    pub local_port: u16,
}

/// Observable lifecycle events of `run_tunnel`.
#[derive(Debug, Clone)]
pub enum TunnelEvent {
    Ready {
        tunnel_id: String,
        url: String,
    },
    Disconnected {
        code: Option<u16>,
        reason: String,
    },
    Stopped {
        reason: String,
    },
    /// A make-before-break session replacement attempt failed while the old
    /// connection still served requests. Informational only: the tunnel
    /// keeps running and retries (or disconnects with its own event).
    /// Without it a replacement that keeps failing until the session expires
    /// was invisible until the resulting `4401` drop.
    ReplacementFailed {
        code: Option<u16>,
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunnelOutcome {
    Finished,
    Stopped,
}

struct AttemptEnd {
    code: Option<u16>,
    reason: String,
    ready_for: Option<Duration>,
    permanent: bool,
}

impl AttemptEnd {
    fn disconnected(
        code: Option<u16>,
        reason: impl Into<String>,
        ready_for: Option<Duration>,
    ) -> Self {
        let mut reason = reason.into();
        if reason.is_empty() {
            reason = close_reason_name(code);
        }
        Self {
            code,
            reason,
            ready_for,
            permanent: false,
        }
    }

    fn permanent(reason: impl Into<String>) -> Self {
        Self {
            code: None,
            reason: reason.into(),
            ready_for: None,
            permanent: true,
        }
    }
}

fn permanent_error_reason(error: &anyhow::Error) -> Option<String> {
    error
        .downcast_ref::<PermanentRelayError>()
        .map(ToString::to_string)
}

struct FlightControl {
    cancel: watch::Sender<bool>,
    credit: watch::Sender<u64>,
}

impl FlightControl {
    fn new() -> Self {
        Self {
            cancel: watch::channel(false).0,
            credit: watch::channel(0u64).0,
        }
    }
}

struct Flight {
    control: Arc<FlightControl>,
    task: Option<JoinHandle<()>>,
}

impl Drop for Flight {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            let _ = self.control.cancel.send(true);
            task.abort();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CreditWait {
    Credited,
    Cancelled,
    TimedOut,
}

/// Connects to the relay and forwards requests until the tunnel is stopped.
///
/// Reconnects with bounded exponential backoff and jitter on transient
/// failures. Close codes `4409` and `4410` stop the loop with
/// `TunnelEvent::Stopped` and `Ok(())`; `4401` invalidates the session and
/// reconnects; `1008 Unauthorized` renews the session once; other `1008`
/// closes stop after a small bounded number of attempts.
pub async fn run_tunnel<S: SessionSource>(
    cfg: TunnelConfig,
    key: Arc<DeviceKey>,
    sessions: Arc<S>,
    events: tokio::sync::mpsc::Sender<TunnelEvent>,
) -> anyhow::Result<()> {
    run_tunnel_with_outcome(cfg, key, sessions, events)
        .await
        .map(|_| ())
}

/// Runs the tunnel and reports permanent stops independently of event queue
/// consumption, so supervisors cannot mistake a queued `Stopped` for success.
pub async fn run_tunnel_with_outcome<S: SessionSource>(
    cfg: TunnelConfig,
    key: Arc<DeviceKey>,
    sessions: Arc<S>,
    events: tokio::sync::mpsc::Sender<TunnelEvent>,
) -> anyhow::Result<TunnelOutcome> {
    let ws_url = tunnel_ws_url(&cfg.origin)?;
    let tunnel_id = tunnel_id_for(&cfg.user_id, &cfg.channel_id);
    let local_base = format!("http://127.0.0.1:{}", cfg.local_port);
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .build()
        .context("build local HTTP client")?;

    let mut backoff_attempt: u32 = 0;
    let mut unauthorized_renewals: u32 = 0;
    let mut framing_failures: u32 = 0;

    loop {
        let token = match sessions.session_token().await {
            Ok(token) => token,
            Err(error) => {
                if let Some(reason) = permanent_error_reason(&error) {
                    let _ = emit(&events, TunnelEvent::Stopped { reason }).await;
                    return Ok(TunnelOutcome::Stopped);
                }
                let reason = format!("session token: {error:#}");
                if !emit(&events, TunnelEvent::Disconnected { code: None, reason }).await {
                    return Ok(TunnelOutcome::Finished);
                }
                sleep_backoff(backoff_attempt).await;
                backoff_attempt = backoff_attempt.saturating_add(1);
                continue;
            }
        };
        let session_expires_at = sessions
            .session_expires_at()
            .unwrap_or_else(|| now_secs() + DEFAULT_SESSION_TTL);

        let end = connect_and_serve(
            &cfg,
            &key,
            &ws_url,
            &tunnel_id,
            &sessions,
            token,
            session_expires_at,
            &client,
            &local_base,
            &events,
        )
        .await;
        let AttemptEnd {
            code,
            reason,
            ready_for,
            permanent,
        } = end;
        if permanent {
            let _ = emit(&events, TunnelEvent::Stopped { reason }).await;
            return Ok(TunnelOutcome::Stopped);
        }
        let delivered = emit(
            &events,
            TunnelEvent::Disconnected {
                code,
                reason: reason.clone(),
            },
        )
        .await;

        backoff_attempt = next_backoff_attempt(backoff_attempt, ready_for, STABLE_CONNECTION);
        if ready_for.is_some_and(|elapsed| elapsed >= STABLE_CONNECTION) {
            unauthorized_renewals = 0;
        }
        if code != Some(1008) {
            framing_failures = 0;
        }

        let invalidate = match code {
            Some(4409) | Some(4410) => {
                let stop_reason = if reason.is_empty() {
                    close_reason_name(code)
                } else {
                    reason
                };
                let _ = emit(
                    &events,
                    TunnelEvent::Stopped {
                        reason: stop_reason,
                    },
                )
                .await;
                return Ok(TunnelOutcome::Stopped);
            }
            Some(4401) => true,
            Some(1008) if reason == "Unauthorized" => {
                if unauthorized_renewals >= 1 {
                    let _ = emit(
                        &events,
                        TunnelEvent::Stopped {
                            reason: "1008 Unauthorized after session renewal".to_string(),
                        },
                    )
                    .await;
                    return Ok(TunnelOutcome::Stopped);
                }
                unauthorized_renewals += 1;
                true
            }
            Some(1008) => {
                framing_failures += 1;
                if framing_failures >= MAX_FRAMING_FAILURES {
                    let label = if reason.is_empty() { "policy" } else { &reason };
                    let _ = emit(
                        &events,
                        TunnelEvent::Stopped {
                            reason: format!("1008 {label} after {framing_failures} attempts"),
                        },
                    )
                    .await;
                    return Ok(TunnelOutcome::Stopped);
                }
                false
            }
            _ => false,
        };
        if !delivered {
            return Ok(TunnelOutcome::Finished);
        }
        if invalidate {
            sessions.invalidate();
        }
        sleep_backoff(backoff_attempt).await;
        backoff_attempt = backoff_attempt.saturating_add(1);
    }
}

async fn emit(events: &tokio::sync::mpsc::Sender<TunnelEvent>, event: TunnelEvent) -> bool {
    events.send(event).await.is_ok()
}

fn close_reason_name(code: Option<u16>) -> String {
    match code {
        Some(4401) => "session_revoked_or_expired".to_string(),
        Some(4409) => "tunnel_active".to_string(),
        Some(4410) => "tunnel_replaced".to_string(),
        Some(1008) => "policy".to_string(),
        Some(other) => format!("close {other}"),
        None => "disconnected".to_string(),
    }
}

fn next_backoff_attempt(
    current: u32,
    ready_for: Option<Duration>,
    stable_threshold: Duration,
) -> u32 {
    if ready_for.is_some_and(|elapsed| elapsed >= stable_threshold) {
        0
    } else {
        current
    }
}

fn backoff_base_ms(attempt: u32) -> u64 {
    let factor = 1u64 << attempt.min(16);
    let cap_ms = MAX_BACKOFF.as_millis() as u64;
    (INITIAL_BACKOFF.as_millis() as u64)
        .saturating_mul(factor)
        .min(cap_ms)
}

async fn sleep_backoff(attempt: u32) {
    let base_ms = backoff_base_ms(attempt);
    let jitter = 0.5 + 0.5 * rand::random::<f64>();
    let delay_ms = (base_ms as f64 * jitter).round() as u64;
    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
}

fn tunnel_ws_url(origin: &str) -> anyhow::Result<Url> {
    let mut url = Url::parse(origin).with_context(|| format!("invalid relay origin {origin:?}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!("relay origin must not include credentials");
    }
    if url.query().is_some() || url.fragment().is_some() || !matches!(url.path(), "" | "/") {
        bail!("relay origin must be a bare origin");
    }
    if url.host().is_none() {
        bail!("relay origin has no host");
    }
    let scheme = match url.scheme() {
        "https" => "wss",
        "http" => {
            if !is_loopback(&url) {
                bail!("plain http relay origin is only allowed on loopback");
            }
            "ws"
        }
        other => bail!("unsupported relay origin scheme {other:?}"),
    };
    url.set_scheme(scheme)
        .map_err(|_| anyhow!("cannot use {scheme} for relay origin"))?;
    url.set_path(TUNNEL_PATH);
    Ok(url)
}

fn websocket_config() -> WebSocketConfig {
    WebSocketConfig {
        max_message_size: Some(MAX_WEBSOCKET_MESSAGE),
        max_frame_size: Some(MAX_WEBSOCKET_MESSAGE),
        ..WebSocketConfig::default()
    }
}

/// Replacement starts when a quarter of the remaining lifetime (at least
/// `SESSION_ROTATION_MARGIN`) is left, so a 900 s session rotates with 225 s
/// to spare. A fixed 60 s margin was too tight in production: successful
/// replacements landed 41-47 s after they started, and ones that needed a
/// little longer ran into expiry and dropped the tunnel (in-flight requests
/// included) with `4401`.
fn session_rotation_delay(expires_at: u64, now: u64) -> Duration {
    let remaining = expires_at.saturating_sub(now);
    let margin = SESSION_ROTATION_MARGIN.max(remaining / 4);
    let delay = if remaining > margin {
        remaining - margin
    } else {
        remaining
    };
    Duration::from_secs(delay)
}

fn validate_ready(origin: &Url, tunnel_id: &str, ready: &ReadyFrame) -> anyhow::Result<()> {
    if ready.tunnel_id != tunnel_id {
        bail!("Ready tunnel id mismatch");
    }
    let loopback = is_loopback(origin);
    let host = if loopback {
        "scv.email"
    } else {
        match origin.host() {
            Some(Host::Domain(host)) => host,
            _ => bail!("relay origin host cannot form a public URL"),
        }
    };
    let scheme = if loopback {
        "https"
    } else {
        match origin.scheme() {
            "wss" => "https",
            "ws" => "http",
            _ => bail!("unsupported relay websocket scheme"),
        }
    };
    let port = if loopback { None } else { origin.port() };
    let expected = format!(
        "{scheme}://{tunnel_id}.{host}{}/",
        port.map(|port| format!(":{port}")).unwrap_or_default()
    );
    let actual = Url::parse(&ready.url).context("invalid Ready URL")?;
    if !actual.username().is_empty()
        || actual.password().is_some()
        || actual.query().is_some()
        || actual.fragment().is_some()
        || actual.path() != "/"
        || actual.as_str().trim_end_matches('/') != expected.trim_end_matches('/')
    {
        bail!("Ready URL mismatch");
    }
    Ok(())
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

struct ActiveConnection {
    sink: futures_util::stream::SplitSink<WsStream, Message>,
    stream: SplitStream<WsStream>,
    ready_at: Instant,
    session_expires_at: u64,
}

type ReplacementFuture<'a> =
    std::pin::Pin<Box<dyn Future<Output = Result<ActiveConnection, AttemptEnd>> + Send + 'a>>;

async fn open_websocket(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
    limit: Duration,
) -> Result<WsStream, AttemptEnd> {
    match timeout(
        limit,
        connect_async_with_config(request, Some(websocket_config()), false),
    )
    .await
    {
        Ok(Ok((ws, _response))) => Ok(ws),
        Ok(Err(error)) => Err(AttemptEnd::disconnected(
            None,
            format!("connect: {error}"),
            None,
        )),
        Err(_) => Err(AttemptEnd::disconnected(
            None,
            format!("connect: timed out after {}s", limit.as_secs()),
            None,
        )),
    }
}

async fn connect_ready(
    cfg: &TunnelConfig,
    key: &Arc<DeviceKey>,
    ws_url: &Url,
    tunnel_id: &str,
    token: String,
    session_expires_at: u64,
    events: &tokio::sync::mpsc::Sender<TunnelEvent>,
) -> Result<ActiveConnection, AttemptEnd> {
    let mut request = match ws_url.as_str().into_client_request() {
        Ok(request) => request,
        Err(error) => {
            return Err(AttemptEnd::disconnected(
                None,
                format!("tunnel request: {error}"),
                None,
            ));
        }
    };
    let tunnel_id_header =
        match tokio_tungstenite::tungstenite::http::HeaderValue::from_str(tunnel_id) {
            Ok(value) => value,
            Err(error) => {
                return Err(AttemptEnd::disconnected(
                    None,
                    format!("tunnel id header: {error}"),
                    None,
                ));
            }
        };
    request.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::HeaderName::from_static("x-scv-tunnel-id"),
        tunnel_id_header,
    );

    let ws = open_websocket(request, CONNECT_TIMEOUT).await?;
    let (mut sink, mut stream) = ws.split();

    let ts = now_secs();
    let nonce = fresh_nonce();
    let signed_body = format!("{token}\nchannel:{}", cfg.channel_id);
    let signature = key.sign_request("GET", TUNNEL_PATH, signed_body.as_bytes(), ts, &nonce);
    let auth = Frame::Auth(AuthFrame {
        version: 1,
        user_id: cfg.user_id.clone(),
        token,
        kid: key.kid(),
        ts: ts.to_string(),
        nonce,
        signature,
        channel_id: cfg.channel_id.clone(),
    });
    let auth_json = match serde_json::to_string(&auth) {
        Ok(json) => json,
        Err(error) => {
            return Err(AttemptEnd::disconnected(
                None,
                format!("auth frame: {error}"),
                None,
            ));
        }
    };
    match timeout(Duration::from_secs(5), sink.send(Message::Text(auth_json))).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return Err(AttemptEnd::disconnected(
                None,
                format!("auth frame: {error}"),
                None,
            ));
        }
        Err(_) => {
            return Err(AttemptEnd::disconnected(None, "auth frame timeout", None));
        }
    }

    let ready = match timeout(READY_TIMEOUT, wait_for_ready(&mut stream)).await {
        Ok(Ok(ready)) => ready,
        Ok(Err(end)) => return Err(end),
        Err(_) => {
            return Err(AttemptEnd::disconnected(None, "ready timeout", None));
        }
    };
    if let Err(error) = validate_ready(ws_url, tunnel_id, &ready) {
        return Err(AttemptEnd::disconnected(
            Some(1008),
            error.to_string(),
            None,
        ));
    }
    let ready_at = Instant::now();
    if !emit(
        events,
        TunnelEvent::Ready {
            tunnel_id: ready.tunnel_id.clone(),
            url: ready.url.clone(),
        },
    )
    .await
    {
        return Err(AttemptEnd::disconnected(
            None,
            "event receiver closed",
            Some(ready_at.elapsed()),
        ));
    }
    Ok(ActiveConnection {
        sink,
        stream,
        ready_at,
        session_expires_at,
    })
}

async fn connect_with_new_session<S: SessionSource>(
    cfg: &TunnelConfig,
    key: &Arc<DeviceKey>,
    ws_url: &Url,
    tunnel_id: &str,
    sessions: &Arc<S>,
    events: &tokio::sync::mpsc::Sender<TunnelEvent>,
) -> Result<ActiveConnection, AttemptEnd> {
    let token = sessions.session_token().await.map_err(|error| {
        if let Some(reason) = permanent_error_reason(&error) {
            AttemptEnd::permanent(reason)
        } else {
            AttemptEnd::disconnected(None, format!("session token: {error:#}"), None)
        }
    })?;
    let session_expires_at = sessions
        .session_expires_at()
        .unwrap_or_else(|| now_secs() + DEFAULT_SESSION_TTL);
    connect_ready(
        cfg,
        key,
        ws_url,
        tunnel_id,
        token,
        session_expires_at,
        events,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn connect_and_serve<S: SessionSource>(
    cfg: &TunnelConfig,
    key: &Arc<DeviceKey>,
    ws_url: &Url,
    tunnel_id: &str,
    sessions: &Arc<S>,
    token: String,
    session_expires_at: u64,
    client: &reqwest::Client,
    local_base: &str,
    events: &tokio::sync::mpsc::Sender<TunnelEvent>,
) -> AttemptEnd {
    let connection = match connect_ready(
        cfg,
        key,
        ws_url,
        tunnel_id,
        token,
        session_expires_at,
        events,
    )
    .await
    {
        Ok(connection) => connection,
        Err(end) => return end,
    };
    serve_connection(
        cfg, key, ws_url, tunnel_id, sessions, client, local_base, events, connection,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve_connection<S: SessionSource>(
    cfg: &TunnelConfig,
    key: &Arc<DeviceKey>,
    ws_url: &Url,
    tunnel_id: &str,
    sessions: &Arc<S>,
    client: &reqwest::Client,
    local_base: &str,
    events: &tokio::sync::mpsc::Sender<TunnelEvent>,
    mut current: ActiveConnection,
) -> AttemptEnd {
    let chain_ready_at = current.ready_at;
    'connections: loop {
        let ActiveConnection {
            sink,
            mut stream,
            ready_at,
            session_expires_at,
        } = current;
        let mut last_received = ready_at;
        let pending_rejects = Arc::new(AtomicUsize::new(0));
        let (out_tx, out_rx) = tokio::sync::mpsc::channel::<Message>(OUTBOUND_QUEUE);
        let (closed_tx, mut closed_rx) = watch::channel(false);
        let writer_task = tokio::spawn(run_writer(sink, out_rx, closed_tx, WRITE_TIMEOUT));
        let flights: Arc<Mutex<HashMap<String, Flight>>> = Arc::new(Mutex::new(HashMap::new()));
        let mut ping = interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut rotate = Some(Box::pin(tokio::time::sleep(session_rotation_delay(
            session_expires_at,
            now_secs(),
        ))));
        let mut replacement: Option<ReplacementFuture<'_>> = None;
        let mut retry: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
        let mut old_replaced = false;

        let end = 'conn: loop {
            tokio::select! {
                biased;
                result = async { replacement.as_mut().unwrap().await }, if replacement.is_some() => {
                    replacement = None;
                    match result {
                        Ok(new_connection) => {
                            tokio::spawn(drain_connection(stream, writer_task, flights, out_tx));
                            current = new_connection;
                            continue 'connections;
                        }
                        Err(end) => {
                            if end.permanent {
                                break 'conn end;
                            }
                            // Never block the serving loop on a slow event
                            // consumer: this event is informational.
                            let _ = events.try_send(TunnelEvent::ReplacementFailed {
                                code: end.code,
                                reason: end.reason.clone(),
                            });
                            // Close codes with an outer-loop decision
                            // (stop, renew once, count framing failures,
                            // 4401 backoff) must not be retried every
                            // second as transient replacement failures
                            // until the old session expires.
                            if matches!(end.code, Some(4401 | 4409 | 4410 | 1008)) {
                                break 'conn AttemptEnd::disconnected(
                                    end.code,
                                    end.reason,
                                    Some(chain_ready_at.elapsed()),
                                );
                            }
                            if old_replaced {
                                break 'conn AttemptEnd::disconnected(
                                    None,
                                    "replacement failed after old connection closed",
                                    Some(chain_ready_at.elapsed()),
                                );
                            }
                            if now_secs() >= session_expires_at {
                                break 'conn AttemptEnd::disconnected(
                                    Some(4401),
                                    "session_revoked_or_expired",
                                    Some(chain_ready_at.elapsed()),
                                );
                            }
                            let _ = end;
                            retry = Some(Box::pin(tokio::time::sleep(ROTATION_RETRY)));
                        }
                    }
                }
                _ = async { retry.as_mut().unwrap().await }, if retry.is_some() => {
                    retry = None;
                    sessions.invalidate();
                    replacement = Some(Box::pin(connect_with_new_session(
                        cfg,
                        key,
                        ws_url,
                        tunnel_id,
                        sessions,
                        events,
                    )));
                }
                _ = async { rotate.as_mut().unwrap().await }, if rotate.is_some() => {
                    rotate = None;
                    sessions.invalidate();
                    replacement = Some(Box::pin(connect_with_new_session(
                        cfg,
                        key,
                        ws_url,
                        tunnel_id,
                        sessions,
                        events,
                    )));
                }
                message = stream.next(), if !old_replaced => {
                    last_received = Instant::now();
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            if text.trim() == "pong" {
                                continue;
                            }
                            let frame = match serde_json::from_str::<Frame>(&text) {
                                Ok(frame) => frame,
                                Err(_) => {
                                    break 'conn AttemptEnd::disconnected(
                                        Some(1008),
                                        "Invalid frame",
                                        Some(chain_ready_at.elapsed()),
                                    );
                                }
                            };
                            match frame {
                                Frame::Request(request) => {
                                    if !spawn_flight(
                                        request,
                                        client.clone(),
                                        local_base.to_string(),
                                        out_tx.clone(),
                                        flights.clone(),
                                        pending_rejects.clone(),
                                    )
                                    .await
                                    {
                                        break 'conn AttemptEnd::disconnected(
                                            None,
                                            "outbound queue full or closed",
                                            Some(chain_ready_at.elapsed()),
                                        );
                                    }
                                }
                                Frame::Cancel(cancel) => cancel_flight(&flights, &cancel.id).await,
                                Frame::Credit(credit) => credit_flight(&flights, &credit.id).await,
                                Frame::Close(close) => {
                                    if (replacement.is_some() || retry.is_some()) && close.code == 4410 {
                                        old_replaced = true;
                                        continue 'conn;
                                    }
                                    break 'conn AttemptEnd::disconnected(
                                        Some(close.code),
                                        close.reason,
                                        Some(chain_ready_at.elapsed()),
                                    );
                                }
                                _ => {
                                    break 'conn AttemptEnd::disconnected(
                                        Some(1008),
                                        "Invalid frame",
                                        Some(chain_ready_at.elapsed()),
                                    );
                                }
                            }
                        }
                        Some(Ok(Message::Close(frame))) => {
                            let (code, reason) = match frame {
                                Some(frame) => {
                                    (Some(u16::from(frame.code)), frame.reason.into_owned())
                                }
                                None => (None, String::new()),
                            };
                            if (replacement.is_some() || retry.is_some()) && code == Some(4410) {
                                old_replaced = true;
                                continue 'conn;
                            }
                            break 'conn AttemptEnd::disconnected(
                                code,
                                reason,
                                Some(chain_ready_at.elapsed()),
                            );
                        }
                        Some(Ok(Message::Binary(_))) => {
                            break 'conn AttemptEnd::disconnected(
                                Some(1008),
                                "Invalid frame",
                                Some(chain_ready_at.elapsed()),
                            );
                        }
                        Some(Ok(Message::Ping(_)))
                        | Some(Ok(Message::Pong(_)))
                        | Some(Ok(Message::Frame(_))) => {}
                        Some(Err(error)) => {
                            break 'conn AttemptEnd::disconnected(
                                None,
                                format!("websocket: {error}"),
                                Some(chain_ready_at.elapsed()),
                            );
                        }
                        None => {
                            break 'conn AttemptEnd::disconnected(
                                None,
                                "connection closed",
                                Some(chain_ready_at.elapsed()),
                            );
                        }
                    }
                }
                _ = tokio::time::sleep_until(last_received + receive_timeout()), if !old_replaced => {
                    break 'conn AttemptEnd::disconnected(
                        None,
                        "receive timeout",
                        Some(chain_ready_at.elapsed()),
                    );
                }
                _ = closed_rx.changed(), if !old_replaced => {
                    break 'conn AttemptEnd::disconnected(
                        None,
                        "websocket write failed",
                        Some(chain_ready_at.elapsed()),
                    );
                }
                _ = ping.tick(), if !old_replaced => {
                    if !enqueue_ping(&out_tx) {
                        break 'conn AttemptEnd::disconnected(
                            None,
                            "outbound queue closed",
                            Some(chain_ready_at.elapsed()),
                        );
                    }
                }
            }
        };
        flights.lock().await.clear();
        drop(out_tx);
        writer_task.abort();
        return end;
    }
}

async fn run_writer<S, E>(
    mut sink: S,
    mut rx: tokio::sync::mpsc::Receiver<Message>,
    closed_tx: watch::Sender<bool>,
    write_timeout: Duration,
) where
    S: futures_util::Sink<Message, Error = E> + Unpin,
{
    while let Some(message) = rx.recv().await {
        match timeout(write_timeout, sink.send(message)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) | Err(_) => {
                let _ = closed_tx.send(true);
                return;
            }
        }
    }
}

async fn drain_connection(
    mut stream: SplitStream<WsStream>,
    mut writer_task: JoinHandle<()>,
    flights: Arc<Mutex<HashMap<String, Flight>>>,
    out_tx: tokio::sync::mpsc::Sender<Message>,
) {
    let deadline = Instant::now() + ROTATION_DRAIN_TIMEOUT;
    let drain_timer = tokio::time::sleep_until(deadline);
    tokio::pin!(drain_timer);
    let mut check = tokio::time::interval(Duration::from_millis(20));
    loop {
        tokio::select! {
            message = stream.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if text.trim() == "pong" {
                            continue;
                        }
                        let Ok(frame) = serde_json::from_str::<Frame>(&text) else {
                            break;
                        };
                        match frame {
                            Frame::Credit(credit) => credit_flight(&flights, &credit.id).await,
                            Frame::Cancel(cancel) => cancel_flight(&flights, &cancel.id).await,
                            Frame::Request(request) => {
                                let _ = try_send_outbound(
                                    &out_tx,
                                    &Frame::Error(ErrorFrame { id: request.id }),
                                );
                            }
                            Frame::Close(_) => break,
                            _ => break,
                        }
                    }
                    Some(Ok(Message::Ping(_)))
                    | Some(Ok(Message::Pong(_)))
                    | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(_)))
                    | Some(Ok(Message::Binary(_)))
                    | Some(Err(_))
                    | None => break,
                }
            }
            _ = check.tick() => {
                if flights.lock().await.is_empty() || writer_task.is_finished() {
                    break;
                }
            }
            _ = &mut drain_timer => break,
        }
    }
    flights.lock().await.clear();
    let _ = tokio::time::timeout_at(deadline, out_tx.send(Message::Close(None))).await;
    drop(out_tx);
    if tokio::time::timeout_at(deadline, &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
    }
}

async fn wait_for_ready(stream: &mut SplitStream<WsStream>) -> Result<ReadyFrame, AttemptEnd> {
    loop {
        match stream.next().await {
            Some(Ok(Message::Text(text))) => {
                if text.trim() == "pong" {
                    continue;
                }
                return match serde_json::from_str::<Frame>(&text) {
                    Ok(Frame::Ready(ready)) => Ok(ready),
                    Ok(Frame::Close(close)) => Err(AttemptEnd::disconnected(
                        Some(close.code),
                        close.reason,
                        None,
                    )),
                    Ok(_) => Err(AttemptEnd::disconnected(Some(1008), "Invalid frame", None)),
                    Err(_) => Err(AttemptEnd::disconnected(Some(1008), "Invalid frame", None)),
                };
            }
            Some(Ok(Message::Close(frame))) => {
                let (code, reason) = match frame {
                    Some(frame) => (Some(u16::from(frame.code)), frame.reason.into_owned()),
                    None => (None, String::new()),
                };
                return Err(AttemptEnd::disconnected(code, reason, None));
            }
            Some(Ok(Message::Binary(_))) => {
                return Err(AttemptEnd::disconnected(Some(1008), "Invalid frame", None));
            }
            Some(Ok(Message::Ping(_)))
            | Some(Ok(Message::Pong(_)))
            | Some(Ok(Message::Frame(_))) => {}
            Some(Err(error)) => {
                return Err(AttemptEnd::disconnected(
                    None,
                    format!("websocket: {error}"),
                    None,
                ));
            }
            None => {
                return Err(AttemptEnd::disconnected(
                    None,
                    "connection closed before ready",
                    None,
                ));
            }
        }
    }
}

async fn spawn_flight(
    request: RequestFrame,
    client: reqwest::Client,
    local_base: String,
    out_tx: tokio::sync::mpsc::Sender<Message>,
    flights: Arc<Mutex<HashMap<String, Flight>>>,
    pending_rejects: Arc<AtomicUsize>,
) -> bool {
    let id = request.id.clone();
    let mut map = flights.lock().await;
    if map.contains_key(&id) || map.len() >= MAX_FLIGHTS {
        drop(map);
        return reject_flight(&out_tx, id, &pending_rejects);
    }
    let control = Arc::new(FlightControl::new());
    let task = tokio::spawn(run_flight(
        id.clone(),
        request,
        client,
        local_base,
        out_tx,
        control.clone(),
        flights.clone(),
    ));
    map.insert(
        id,
        Flight {
            control,
            task: Some(task),
        },
    );
    true
}

async fn cancel_flight(flights: &Arc<Mutex<HashMap<String, Flight>>>, id: &str) {
    flights.lock().await.remove(id);
}

async fn credit_flight(flights: &Arc<Mutex<HashMap<String, Flight>>>, id: &str) {
    let map = flights.lock().await;
    if let Some(flight) = map.get(id) {
        flight
            .control
            .credit
            .send_modify(|count| *count = count.wrapping_add(1));
    }
}

fn run_flight(
    id: String,
    request: RequestFrame,
    client: reqwest::Client,
    local_base: String,
    out_tx: tokio::sync::mpsc::Sender<Message>,
    control: Arc<FlightControl>,
    flights: Arc<Mutex<HashMap<String, Flight>>>,
) -> impl Future<Output = ()> {
    let flights = Arc::downgrade(&flights);
    async move {
        forward_request(&id, request, &client, &local_base, &out_tx, &control).await;
        let Some(flights) = flights.upgrade() else {
            return;
        };
        let mut map = flights.lock().await;
        if let Some(flight) = map.get_mut(&id)
            && Arc::ptr_eq(&flight.control, &control)
        {
            flight.task = None;
            map.remove(&id);
        }
    }
}

async fn forward_request(
    id: &str,
    request: RequestFrame,
    client: &reqwest::Client,
    local_base: &str,
    out_tx: &tokio::sync::mpsc::Sender<Message>,
    control: &FlightControl,
) {
    let mut cancel_rx = control.cancel.subscribe();
    let mut credit_rx = control.credit.subscribe();
    // The credit counter starts at 0 and only grows, so start from 0:
    // a credit that arrived before this task first ran still counts.
    let mut seen_credit = 0;
    let RequestFrame {
        method,
        path,
        query,
        headers: request_headers,
        body: encoded_body,
        ..
    } = request;

    if !valid_request_headers(&request_headers) {
        send_error(id, out_tx, &mut cancel_rx).await;
        return;
    }
    let method = match method.as_str() {
        "GET" => reqwest::Method::GET,
        "HEAD" => reqwest::Method::HEAD,
        "POST" => reqwest::Method::POST,
        "DELETE" => reqwest::Method::DELETE,
        "PUT" => reqwest::Method::PUT,
        "PATCH" => reqwest::Method::PATCH,
        "OPTIONS" => reqwest::Method::OPTIONS,
        _ => {
            send_error(id, out_tx, &mut cancel_rx).await;
            return;
        }
    };
    if !valid_path(&path) || !valid_query(&query) {
        send_error(id, out_tx, &mut cancel_rx).await;
        return;
    }
    if encoded_body.len() > MAX_ENCODED_BODY {
        send_error(id, out_tx, &mut cancel_rx).await;
        return;
    }
    let body = {
        let decoded = match STANDARD.decode(encoded_body.as_bytes()) {
            Ok(body) if body.len() <= BODY_LIMIT => body,
            _ => {
                send_error(id, out_tx, &mut cancel_rx).await;
                return;
            }
        };
        drop(encoded_body);
        decoded
    };

    let headers = filter_request_headers(&request_headers);
    drop(request_headers);
    let url = format!("{local_base}{path}{query}");
    let is_head = method == reqwest::Method::HEAD;
    let mut builder = client.request(method, url).headers(headers);
    if !body.is_empty() {
        builder = builder.body(body);
    }

    if *cancel_rx.borrow_and_update() {
        return;
    }
    let mut response = tokio::select! {
        biased;
        _ = wait_cancelled(&mut cancel_rx) => return,
        result = timeout(flight_timeout(), builder.send()) => match result {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => {
                send_error(id, out_tx, &mut cancel_rx).await;
                return;
            }
            Err(_) => {
                send_flight_error(out_tx, id).await;
                return;
            }
        },
    };

    let status = response.status().as_u16();
    let head = Frame::Head(HeadFrame {
        id: id.to_string(),
        status,
        headers: filter_response_headers(response.headers()),
    });
    if !send_outbound(out_tx, &mut cancel_rx, &head).await {
        return;
    }
    if is_head || matches!(status, 204 | 205 | 304) {
        let _ = send_outbound(
            out_tx,
            &mut cancel_rx,
            &Frame::End(EndFrame { id: id.to_string() }),
        )
        .await;
        return;
    }

    loop {
        let chunk = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancel_rx) => return,
            chunk = timeout(flight_timeout(), response.chunk()) => chunk,
        };
        let chunk = match chunk {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) => break,
            Ok(Err(_)) => {
                send_error(id, out_tx, &mut cancel_rx).await;
                return;
            }
            Err(_) => {
                send_flight_error(out_tx, id).await;
                return;
            }
        };
        for part in chunk.chunks(CHUNK_LIMIT) {
            let frame = Frame::Chunk(ChunkFrame {
                id: id.to_string(),
                data: STANDARD.encode(part),
            });
            if !send_outbound(out_tx, &mut cancel_rx, &frame).await {
                return;
            }
            match wait_credit(
                &mut credit_rx,
                &mut cancel_rx,
                &mut seen_credit,
                CREDIT_TIMEOUT,
            )
            .await
            {
                CreditWait::Credited => {}
                CreditWait::Cancelled => return,
                CreditWait::TimedOut => {
                    send_error(id, out_tx, &mut cancel_rx).await;
                    return;
                }
            }
        }
    }
    let _ = send_outbound(
        out_tx,
        &mut cancel_rx,
        &Frame::End(EndFrame { id: id.to_string() }),
    )
    .await;
}

async fn send_error(
    id: &str,
    out_tx: &tokio::sync::mpsc::Sender<Message>,
    cancel_rx: &mut watch::Receiver<bool>,
) {
    let _ = send_outbound(
        out_tx,
        cancel_rx,
        &Frame::Error(ErrorFrame { id: id.to_string() }),
    )
    .await;
}

/// Queue a keepalive ping. A full queue means frames are already flowing
/// (the writer's own timeout catches a stalled socket), so the ping is
/// skipped. Returns false only when the writer is gone.
fn enqueue_ping(out_tx: &tokio::sync::mpsc::Sender<Message>) -> bool {
    use tokio::sync::mpsc::error::TrySendError;
    !matches!(
        out_tx.try_send(Message::Text("ping".to_string())),
        Err(TrySendError::Closed(_))
    )
}

const MAX_PENDING_REJECTS: usize = 16;

/// Refuse a request (duplicate id or too many flights) with an error frame.
/// A full queue must not cost the whole tunnel: the frame is then sent from
/// a task that waits for room, bounded by the write timeout and by
/// `MAX_PENDING_REJECTS` concurrent waits. Returns false
/// only when the writer is gone.
fn reject_flight(
    out_tx: &tokio::sync::mpsc::Sender<Message>,
    id: String,
    pending_rejects: &Arc<AtomicUsize>,
) -> bool {
    use tokio::sync::mpsc::error::TrySendError;
    let Ok(json) = serde_json::to_string(&Frame::Error(ErrorFrame { id })) else {
        return false;
    };
    match out_tx.try_send(Message::Text(json)) {
        Ok(()) => true,
        Err(TrySendError::Closed(_)) => false,
        Err(TrySendError::Full(message)) => {
            // At most MAX_PENDING_REJECTS waiting senders per connection.
            // Beyond that the rejection is dropped; the gateway's own
            // deadline ends the refused flight, and memory stays bounded.
            // The counter is per connection so waiters stuck on a dead
            // connection cannot starve rejections on its replacement.
            if pending_rejects.fetch_add(1, Ordering::SeqCst) >= MAX_PENDING_REJECTS {
                pending_rejects.fetch_sub(1, Ordering::SeqCst);
                return true;
            }
            let out_tx = out_tx.clone();
            let pending_rejects = pending_rejects.clone();
            tokio::spawn(async move {
                let _ = timeout(WRITE_TIMEOUT, out_tx.send(message)).await;
                pending_rejects.fetch_sub(1, Ordering::SeqCst);
            });
            true
        }
    }
}

/// Tells the relay a timed-out flight failed. Waits up to
/// [`FLIGHT_ERROR_WAIT`] for room in the outbound queue rather than dropping
/// the frame when the queue is full.
async fn send_flight_error(out_tx: &tokio::sync::mpsc::Sender<Message>, id: &str) -> bool {
    let frame = Frame::Error(ErrorFrame { id: id.to_owned() });
    let Ok(json) = serde_json::to_string(&frame) else {
        return false;
    };
    matches!(
        timeout(FLIGHT_ERROR_WAIT, out_tx.send(Message::Text(json))).await,
        Ok(Ok(()))
    )
}

fn try_send_outbound(out_tx: &tokio::sync::mpsc::Sender<Message>, frame: &Frame) -> bool {
    let Ok(json) = serde_json::to_string(frame) else {
        return false;
    };
    out_tx.try_send(Message::Text(json)).is_ok()
}

async fn send_outbound(
    out_tx: &tokio::sync::mpsc::Sender<Message>,
    cancel_rx: &mut watch::Receiver<bool>,
    frame: &Frame,
) -> bool {
    let json = match serde_json::to_string(frame) {
        Ok(json) => json,
        Err(_) => return false,
    };
    tokio::select! {
        biased;
        _ = wait_cancelled(cancel_rx) => false,
        result = out_tx.send(Message::Text(json)) => result.is_ok(),
    }
}

async fn wait_cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    loop {
        if *cancel_rx.borrow_and_update() {
            return;
        }
        if cancel_rx.changed().await.is_err() {
            return;
        }
    }
}

async fn wait_credit(
    credit_rx: &mut watch::Receiver<u64>,
    cancel_rx: &mut watch::Receiver<bool>,
    seen: &mut u64,
    wait_timeout: Duration,
) -> CreditWait {
    match timeout(wait_timeout, wait_credit_inner(credit_rx, cancel_rx, seen)).await {
        Ok(result) => result,
        Err(_) => CreditWait::TimedOut,
    }
}

async fn wait_credit_inner(
    credit_rx: &mut watch::Receiver<u64>,
    cancel_rx: &mut watch::Receiver<bool>,
    seen: &mut u64,
) -> CreditWait {
    loop {
        if *cancel_rx.borrow_and_update() {
            return CreditWait::Cancelled;
        }
        let current = *credit_rx.borrow_and_update();
        if current != *seen {
            // Consume exactly one credit. Credits that arrived in a
            // burst (or before the flight started) stay available for
            // later chunks instead of being coalesced away, which
            // would stall the flight until the credit timeout.
            *seen = seen.wrapping_add(1);
            return CreditWait::Credited;
        }
        tokio::select! {
            biased;
            result = cancel_rx.changed() => {
                if result.is_err() || *cancel_rx.borrow_and_update() {
                    return CreditWait::Cancelled;
                }
            }
            result = credit_rx.changed() => {
                if result.is_err() {
                    return CreditWait::Cancelled;
                }
            }
        }
    }
}

fn valid_path(path: &str) -> bool {
    if path.len() > MAX_PATH_BYTES {
        return false;
    }
    let allowed = path == "/api/me"
        || path == "/mcp"
        || path
            .strip_prefix("/api/bot/")
            .is_some_and(|rest| !rest.is_empty())
        || path
            .strip_prefix("/oauth/")
            .is_some_and(|rest| !rest.is_empty())
        || path
            .strip_prefix("/.well-known/")
            .is_some_and(|rest| !rest.is_empty())
        || path
            .strip_prefix("/connect/")
            .is_some_and(|rest| !rest.is_empty());
    if !allowed {
        return false;
    }
    if path
        .bytes()
        .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'\\' | b'%' | b'?' | b'#'))
    {
        return false;
    }
    if path.contains("//") {
        return false;
    }
    if path.split('/').any(|part| part == "." || part == "..") {
        return false;
    }
    true
}

fn valid_query(query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    if !query.starts_with('?') || query.len() > 8192 {
        return false;
    }
    !query.bytes().any(|b| b == b'#' || b <= 0x20 || b >= 0x7f)
}

fn valid_header_value(value: &str) -> bool {
    value.len() <= HEADER_VALUE_LIMIT
        && !value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f)
}

fn valid_request_headers(input: &BTreeMap<String, String>) -> bool {
    let mut seen = std::collections::HashSet::new();
    input.len() <= MAX_REQUEST_HEADERS
        && input.iter().all(|(name, value)| {
            let lower = name.to_ascii_lowercase();
            value.len() <= HEADER_VALUE_LIMIT
                && (!REQUEST_HEADERS.contains(&lower.as_str()) || seen.insert(lower))
        })
}

fn filter_request_headers(input: &BTreeMap<String, String>) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in input {
        let lower = name.to_ascii_lowercase();
        if !REQUEST_HEADERS.contains(&lower.as_str()) || !valid_header_value(value) {
            continue;
        }
        let Ok(name) = HeaderName::from_bytes(lower.as_bytes()) else {
            continue;
        };
        let Ok(value) = HeaderValue::from_str(value) else {
            continue;
        };
        out.insert(name, value);
    }
    out
}

fn filter_response_headers(input: &HeaderMap) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for &name in &RESPONSE_HEADERS {
        let Some(value) = input.get(name) else {
            continue;
        };
        let Ok(value) = value.to_str() else {
            continue;
        };
        if !valid_header_value(value) {
            continue;
        }
        out.insert(name.to_string(), value.to_string());
    }
    out
}

#[cfg(test)]
#[path = "tunnel_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tunnel_flight_timeout_tests.rs"]
mod flight_timeout_tests;

#[cfg(test)]
#[path = "tunnel_stream_deadline_tests.rs"]
mod stream_deadline_tests;

#[cfg(test)]
#[path = "tunnel_response_header_tests.rs"]
mod response_header_tests;
