mod common;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use common::TempDir;
use scv_call_relay::auth::RelayAuth;
use scv_call_relay::frames::{CloseFrame, Frame, ReadyFrame};
use scv_call_relay::tunnel::tunnel_id_for;
use serde_json::{Value, json};

const USER_ID: &str = "user-relay-run-test";
const CHANNEL_ID: &str = "0123456789abcdef0123456789abcdef";
const STOP_REASON: &str = "tunnel_active";
const RUNS_PER_MODE: usize = 20;
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    let bit_len = (data.len() as u64) * 8;
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, h) in [h0, h1, h2, h3, h4].iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&h.to_be_bytes());
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn ws_accept_key(client_key: &str) -> String {
    let mut combined = client_key.trim().as_bytes().to_vec();
    combined.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64_encode(&sha1(&combined))
}

fn read_ws_frame(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut head = [0u8; 2];
    stream.read_exact(&mut head)?;
    let masked = (head[1] & 0x80) != 0;
    let mut len = (head[1] & 0x7f) as usize;
    if len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext)?;
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext)?;
        len = u64::from_be_bytes(ext) as usize;
    }
    let mask = if masked {
        let mut m = [0u8; 4];
        stream.read_exact(&mut m)?;
        Some(m)
    } else {
        None
    };
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload)?;
    if let Some(m) = mask {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= m[i % 4];
        }
    }
    Ok(payload)
}

fn write_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(payload.len() + 10);
    frame.push(0x80 | opcode);
    if payload.len() < 126 {
        frame.push(payload.len() as u8);
    } else {
        frame.push(126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    stream.write_all(&frame)?;
    stream.flush()
}

fn write_ws_text(stream: &mut TcpStream, text: &str) -> std::io::Result<()> {
    write_ws_frame(stream, 0x1, text.as_bytes())
}

fn write_ws_close(stream: &mut TcpStream, code: u16, reason: &str) -> std::io::Result<()> {
    let mut payload = Vec::with_capacity(2 + reason.len());
    payload.extend_from_slice(&code.to_be_bytes());
    payload.extend_from_slice(reason.as_bytes());
    write_ws_frame(stream, 0x8, &payload)
}

struct FakeRelayServer {
    origin: String,
    stop: Arc<AtomicBool>,
    addr: std::net::SocketAddr,
    handle: Option<thread::JoinHandle<()>>,
}

impl FakeRelayServer {
    fn start(tunnel_id: String) -> Self {
        Self::start_with_revoked(tunnel_id, false)
    }

    fn start_revoked(tunnel_id: String) -> Self {
        Self::start_with_revoked(tunnel_id, true)
    }

    fn start_with_revoked(tunnel_id: String, revoked: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake relay");
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let tid = tunnel_id.clone();
                thread::spawn(move || {
                    let _ = handle_connection(stream, &tid, revoked);
                });
            }
        });
        Self {
            origin,
            stop,
            addr,
            handle: Some(handle),
        }
    }
}

impl Drop for FakeRelayServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(mut stream: TcpStream, tunnel_id: &str, revoked: bool) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_string();
    let mut content_length = 0usize;
    let mut ws_key: Option<String> = None;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("sec-websocket-key") {
                ws_key = Some(value.trim().to_string());
            }
        }
    }
    if content_length > 0 {
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body)?;
    }

    match path.as_str() {
        "/auth/app/refresh" if revoked => {
            let body = json!({"error": "SCV_DEVICE_REVOKED"}).to_string();
            write!(
                stream,
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )?;
            stream.flush()?;
        }
        "/auth/app/refresh" => {
            let body = json!({"identity_token": "id-tok"}).to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )?;
            stream.flush()?;
        }
        "/auth/app/session/issue" => {
            let body = json!({
                "session_token": "sess-tok",
                "refresh_token": "ref-tok",
                "expires_in": 900,
            })
            .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )?;
            stream.flush()?;
        }
        p if p.starts_with("/auth/app/tunnel") => {
            let Some(key) = ws_key else {
                return Ok(());
            };
            let accept = ws_accept_key(&key);
            write!(
                stream,
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            )?;
            stream.flush()?;
            // Read the client auth frame, then send Ready and close 4409 in the
            // same order as the scv-call-relay test harness.
            let auth = read_ws_frame(&mut stream)?;
            let auth_text = String::from_utf8_lossy(&auth);
            let auth_frame: Frame = serde_json::from_str(&auth_text)
                .unwrap_or_else(|err| panic!("expected auth frame, got {auth_text:?}: {err}"));
            assert!(
                matches!(auth_frame, Frame::Auth(_)),
                "expected auth frame, got {auth_frame:?}"
            );
            let ready = Frame::Ready(ReadyFrame {
                tunnel_id: tunnel_id.to_string(),
                url: format!("https://{tunnel_id}.scv.email/"),
            });
            write_ws_text(&mut stream, &serde_json::to_string(&ready).unwrap())?;
            let close = Frame::Close(CloseFrame {
                code: 4409,
                reason: STOP_REASON.to_string(),
            });
            write_ws_text(&mut stream, &serde_json::to_string(&close).unwrap())?;
            write_ws_close(&mut stream, 4409, STOP_REASON)?;
        }
        _ => {
            write!(
                stream,
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
            stream.flush()?;
        }
    }
    Ok(())
}

fn seed_relay_state(state: &Path, origin: &str) {
    use std::os::unix::fs::PermissionsExt as _;

    let relay = state.join("relay");
    std::fs::create_dir_all(&relay).unwrap();
    std::fs::set_permissions(&relay, std::fs::Permissions::from_mode(0o700)).unwrap();
    let account = relay.join("account.json");
    std::fs::write(
        &account,
        serde_json::to_vec(&json!({
            "origin": origin,
            "user_id": USER_ID,
            "channel_id": CHANNEL_ID,
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::set_permissions(&account, std::fs::Permissions::from_mode(0o600)).unwrap();
    let _ = RelayAuth::open(state, origin).unwrap();
}

fn run_relay_with_deadline(state: &Path, origin: &str, machine: bool, deadline: Instant) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_scv-call"));
    command.arg("--state-dir").arg(state);
    if machine {
        command.arg("--json");
    }
    command
        .args(["relay", "run", "--origin", origin])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn scv-call relay run");
    loop {
        if child.try_wait().expect("poll scv-call relay run").is_some() {
            return child.wait_with_output().expect("collect scv-call output");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("scv-call relay run did not finish within the 10s test budget");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn relay_run_always_emits_stopped_event_and_exits_4_on_4409() {
    let temp = TempDir::new("relay-run-stopped-drain");
    let state = temp.path().join("state");
    let tunnel_id = tunnel_id_for(USER_ID, CHANNEL_ID);
    let relay = FakeRelayServer::start(tunnel_id);
    seed_relay_state(&state, &relay.origin);
    let deadline = Instant::now() + TEST_TIMEOUT;

    // Repeat enough times so tokio::select! race between tunnel completion and
    // rx.recv() would drop TunnelEvent::Stopped without draining rx.
    for run in 0..RUNS_PER_MODE {
        let output = run_relay_with_deadline(&state, &relay.origin, false, deadline);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(4),
            "human run #{run}: expected exit 4, stdout={stdout:?}, stderr={stderr:?}"
        );
        assert!(
            stderr.contains(&format!("Relay stopped: {STOP_REASON}")),
            "human run #{run}: missing stopped line on stderr: {stderr:?}"
        );
    }

    for run in 0..RUNS_PER_MODE {
        let output = run_relay_with_deadline(&state, &relay.origin, true, deadline);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(4),
            "json run #{run}: expected exit 4, stdout={stdout:?}, stderr={stderr:?}"
        );
        let has_stopped = stdout.lines().any(|line| {
            serde_json::from_str::<Value>(line)
                .is_ok_and(|value| value["event"] == "stopped" && value["reason"] == STOP_REASON)
        });
        assert!(
            has_stopped,
            "json run #{run}: missing stopped JSON event on stdout: {stdout:?}"
        );
    }
}

#[test]
fn relay_run_records_permanent_error_and_status_reports_it() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = TempDir::new("relay-run-revoked");
    let state = temp.path().join("state");
    let tunnel_id = tunnel_id_for(USER_ID, CHANNEL_ID);
    let relay = FakeRelayServer::start_revoked(tunnel_id);
    seed_relay_state(&state, &relay.origin);
    let deadline = Instant::now() + TEST_TIMEOUT;
    let output = run_relay_with_deadline(&state, &relay.origin, true, deadline);
    assert_eq!(output.status.code(), Some(4));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|value| {
                value["event"] == "stopped"
                    && value["reason"]
                        .as_str()
                        .is_some_and(|reason| reason.contains("device revoked"))
            })
        }),
        "missing permanent stop event: {stdout}"
    );

    let runtime: Value =
        serde_json::from_slice(&std::fs::read(state.join("service.json")).unwrap()).unwrap();
    assert_eq!(runtime["relay_connected"], false, "{runtime}");
    assert_eq!(runtime["relay_error_permanent"], true, "{runtime}");
    assert_eq!(runtime["relay_error_kind"], "device_revoked", "{runtime}");
    assert!(
        runtime["relay_error"]
            .as_str()
            .is_some_and(|reason| reason.contains("device revoked")),
        "{runtime}"
    );

    let relay_status = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--json")
        .args(["relay", "status"])
        .output()
        .expect("run relay status");
    assert!(relay_status.status.success());
    let value: Value = serde_json::from_slice(&relay_status.stdout).unwrap();
    assert_eq!(value["logged_in"], false, "{value}");
    assert!(
        value["relay_error"]
            .as_str()
            .is_some_and(|reason| reason.contains("device revoked")),
        "{value}"
    );
    assert!(
        value["next_step"]
            .as_str()
            .is_some_and(|step| step.contains("relay login --new-key")),
        "{value}"
    );

    let systemctl = temp.path().join("fake-systemctl");
    std::fs::write(
        &systemctl,
        "#!/bin/sh\nif [ \"$2\" = is-active ]; then exit 3; fi\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let service_status = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--json")
        .args(["service", "status"])
        .env("HOME", &home)
        .env("SCV_CALL_SYSTEMCTL", &systemctl)
        .output()
        .expect("run service status");
    assert!(
        service_status.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&service_status.stderr)
    );
    let value: Value = serde_json::from_slice(&service_status.stdout).unwrap();
    assert_eq!(value["relay_connected"], false, "{value}");
    assert_eq!(value["relay_device_revoked"], true, "{value}");
    assert!(
        value["relay_error"]
            .as_str()
            .is_some_and(|reason| reason.contains("device revoked")),
        "{value}"
    );
    assert!(
        value["next_step"]
            .as_str()
            .is_some_and(|step| step.contains("relay login --new-key")),
        "{value}"
    );
    let auth = RelayAuth::open(&state, &relay.origin).unwrap();
    assert_eq!(runtime["relay_error_kid"], auth.key().kid());
    let mut stale = runtime;
    stale["relay_error_kid"] = Value::from("previous-device");
    std::fs::write(state.join("service.json"), stale.to_string()).unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(&state)
        .args(["--json", "relay", "status"])
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["logged_in"], true, "{status}");
    assert!(status["relay_error"].is_null());
    assert!(status["next_step"].is_null());
}

#[test]
fn relay_warning_on_status_failure_is_json() {
    let temp = TempDir::new("relay-run-warning");
    let state = temp.path().join("state");
    let relay = FakeRelayServer::start(tunnel_id_for(USER_ID, CHANNEL_ID));
    seed_relay_state(&state, &relay.origin);
    std::fs::create_dir(state.join("service.json")).unwrap();
    let output =
        run_relay_with_deadline(&state, &relay.origin, true, Instant::now() + TEST_TIMEOUT);
    assert_eq!(output.status.code(), Some(4));
    let stderr = String::from_utf8(output.stderr).unwrap();
    let warning: Value = serde_json::from_str(&stderr).unwrap_or_else(|_| panic!("{stderr}"));
    assert!(
        warning["warning"]
            .as_str()
            .unwrap()
            .contains("Failed to record relay status")
    );
}
