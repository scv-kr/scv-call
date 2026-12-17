//! `cancel`, `4410` and `4401` handling
//! (multi-device and reconnection semantics):
//! `cancel` stops the flight but keeps the tunnel; `4410` displaced stops
//! without reconnecting; `4401` session revoked/invalid drops the cached
//! session and reconnects with backoff.

mod common;

use std::collections::HashMap;
use std::time::Duration;

use common::{
    CHANNEL_ID, PATIENT, QUIET, TOKEN_ONE, TOKEN_TWO, USER_ID, frames_for, next_significant,
    peer_frames, spawn_client, spawn_relay, spawn_target, test_key, wait_for,
};
use scv_call_relay::tunnel::{TunnelEvent, tunnel_id_for};

use common::FakeSessions;
use common::RelayCmd;

/// `cancel` stops the slow flight (no `head`/`chunk`/`end` for it) while the
/// tunnel keeps serving the next request.
#[tokio::test]
async fn cancel_stops_flight_but_keeps_tunnel() {
    let relay = spawn_relay().await;
    let target = spawn_target().await;
    let sessions = FakeSessions::new(vec![TOKEN_ONE.to_owned()]);
    let (handle, mut events) = spawn_client(&relay, &target, sessions, test_key());
    assert!(matches!(
        next_significant(&mut events, PATIENT).await,
        TunnelEvent::Ready { .. }
    ));

    relay.send(RelayCmd::Request {
        id: "slow-1".to_owned(),
        method: "GET".to_owned(),
        path: "/mcp".to_owned(),
        query: "?mode=slow".to_owned(),
        headers: HashMap::new(),
        body: Vec::new(),
    });
    // Wait until the forward reached the upstream (which holds the reply for 30 s), then
    // cancel the flight.
    wait_for(PATIENT, "slow-1 reached the target", || {
        target
            .probe
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.query.contains("mode=slow"))
    })
    .await;
    relay.send(RelayCmd::Cancel {
        id: "slow-1".to_owned(),
    });
    // A mishandled cancel would surface as an immediate error/end frame; a head would only
    // come when the upstream replies at 30 s, well after this window either way.
    tokio::time::sleep(QUIET).await;
    for frame_type in ["head", "chunk", "end", "error"] {
        assert!(
            frames_for(&peer_frames(&relay.probe), frame_type, "slow-1").is_empty(),
            "canceled flight must not emit {frame_type}"
        );
    }

    // The tunnel itself is still alive: the next request completes under credit flow.
    let body = b"still-here".to_vec();
    relay.send(RelayCmd::Request {
        id: "fast-1".to_owned(),
        method: "POST".to_owned(),
        path: "/mcp".to_owned(),
        query: String::new(),
        headers: HashMap::new(),
        body: body.clone(),
    });
    wait_for(PATIENT, "chunk for fast-1", || {
        !frames_for(&peer_frames(&relay.probe), "chunk", "fast-1").is_empty()
    })
    .await;
    relay.send(RelayCmd::Credit {
        id: "fast-1".to_owned(),
    });
    wait_for(PATIENT, "end for fast-1", || {
        !frames_for(&peer_frames(&relay.probe), "end", "fast-1").is_empty()
    })
    .await;

    relay.send(RelayCmd::AppClose {
        code: 4410,
        reason: "tunnel_replaced".to_owned(),
    });
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("run_tunnel stops on 4410")
        .expect("join")
        .expect("run_tunnel returns Ok");
}

#[tokio::test]
async fn aborting_tunnel_closes_in_flight_local_request() {
    use tokio::io::AsyncReadExt;
    use tokio::time::timeout;

    let relay = spawn_relay().await;
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sessions = FakeSessions::new(vec![TOKEN_ONE.to_owned()]);
    let (handle, mut events) = common::spawn_client_for_port(
        &relay,
        target.local_addr().unwrap().port(),
        sessions,
        test_key(),
    );
    assert!(matches!(
        next_significant(&mut events, PATIENT).await,
        TunnelEvent::Ready { .. }
    ));
    relay.send(RelayCmd::Request {
        id: "pending".into(),
        method: "GET".into(),
        path: "/mcp".into(),
        query: String::new(),
        headers: HashMap::new(),
        body: Vec::new(),
    });
    let (mut socket, _) = timeout(PATIENT, target.accept()).await.unwrap().unwrap();
    let mut prefix = [0; 9];
    timeout(PATIENT, socket.read_exact(&mut prefix))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&prefix, b"GET /mcp ");

    handle.abort();
    assert!(handle.await.unwrap_err().is_cancelled());
    timeout(QUIET, socket.read_to_end(&mut Vec::new()))
        .await
        .expect("local request still open after tunnel cancellation")
        .unwrap();
}

/// `4410` displaced: the client reports `Stopped`, returns `Ok`, and never
/// reconnects (no new upgrade, no new auth, no new session call).
#[tokio::test]
async fn close_4410_stops_without_reconnect() {
    let relay = spawn_relay().await;
    let target = spawn_target().await;
    let sessions = FakeSessions::new(vec![TOKEN_ONE.to_owned()]);
    let (handle, mut events) = spawn_client(&relay, &target, sessions.clone(), test_key());
    assert!(matches!(
        next_significant(&mut events, PATIENT).await,
        TunnelEvent::Ready { .. }
    ));
    let calls_before = sessions.calls();
    assert!(calls_before >= 1, "connecting needs a session");

    relay.send(RelayCmd::AppClose {
        code: 4410,
        reason: "tunnel_replaced".to_owned(),
    });
    let event = next_significant(&mut events, PATIENT).await;
    assert!(
        matches!(event, TunnelEvent::Stopped { .. }),
        "expected Stopped on 4410, got {event:?}"
    );
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("run_tunnel returns after 4410")
        .expect("join")
        .expect("run_tunnel returns Ok on 4410");

    // run_tunnel already returned; a stray reconnect would come after the first backoff
    // (at most INITIAL_BACKOFF = 500 ms), so one QUIET (1 s) still covers it twice over.
    tokio::time::sleep(QUIET).await;
    assert_eq!(
        relay.probe.upgrades.lock().unwrap().len(),
        1,
        "4410 must not reconnect"
    );
    assert_eq!(relay.probe.auth_frames.lock().unwrap().len(), 1);
    assert_eq!(sessions.calls(), calls_before);
}

/// `4401` revoked: the client invalidates the cached session, reconnects
/// with the fresh token, and reports `Ready` again for the same tunnel id.
#[tokio::test]
async fn close_4401_invalidates_and_reconnects() {
    let relay = spawn_relay().await;
    let target = spawn_target().await;
    let sessions = FakeSessions::new(vec![TOKEN_ONE.to_owned(), TOKEN_TWO.to_owned()]);
    let (handle, mut events) = spawn_client(&relay, &target, sessions.clone(), test_key());

    let expected = tunnel_id_for(USER_ID, CHANNEL_ID);
    assert!(matches!(
        next_significant(&mut events, PATIENT).await,
        TunnelEvent::Ready { .. }
    ));

    relay.send(RelayCmd::AppClose {
        code: 4401,
        reason: "session_revoked_or_expired".to_owned(),
    });

    wait_for(PATIENT, "session invalidate", || {
        sessions.invalidations() >= 1
    })
    .await;
    wait_for(Duration::from_secs(20), "reconnect upgrade", || {
        relay.probe.upgrades.lock().unwrap().len() >= 2
    })
    .await;
    wait_for(Duration::from_secs(20), "second auth frame", || {
        relay.probe.auth_frames.lock().unwrap().len() >= 2
    })
    .await;
    let second = relay.probe.auth_frames.lock().unwrap()[1].clone();
    assert_eq!(
        second.get("token").and_then(|v| v.as_str()),
        Some(TOKEN_TWO),
        "reconnect uses the rotated session: {second}"
    );
    assert_eq!(
        relay.probe.upgrades.lock().unwrap()[1].tunnel_id.as_deref(),
        Some(expected.as_str()),
        "reconnect keeps the same tunnel id"
    );

    let event = next_significant(&mut events, Duration::from_secs(20)).await;
    match event {
        TunnelEvent::Ready { tunnel_id, .. } => assert_eq!(tunnel_id, expected),
        other => panic!("expected second Ready after 4401, got {other:?}"),
    }

    relay.send(RelayCmd::AppClose {
        code: 4410,
        reason: "tunnel_replaced".to_owned(),
    });
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("run_tunnel stops on 4410")
        .expect("join")
        .expect("run_tunnel returns Ok");
}
