//! `Ready` event + request forwarding under credit flow.
//!
//! Streaming protocol: the peer answers a `request` with `head`,
//! then zero or more `chunk` frames (base64, decoded at most 32 KiB) and
//! `end`; after each chunk it waits for `credit` before sending another
//! chunk **or** ending. Headers crossing the tunnel use the allowlists
//! (cookies never cross).

mod common;

use std::collections::HashMap;
use std::time::Duration;

use common::{
    CHANNEL_ID, CREDIT_QUIET, PATIENT, TOKEN_ONE, USER_ID, big_body, decode_data, frames_for,
    next_significant, peer_frames, spawn_client, spawn_relay, spawn_target, test_key, wait_for,
};
use scv_call_relay::tunnel::{TunnelEvent, tunnel_id_for};

use common::FakeSessions;
use common::RelayCmd;

/// The client emits `Ready` with the tunnel id and the public URL.
#[tokio::test]
async fn ready_event() {
    let relay = spawn_relay().await;
    let target = spawn_target().await;
    let sessions = FakeSessions::new(vec![TOKEN_ONE.to_owned()]);
    let (handle, mut events) = spawn_client(&relay, &target, sessions, test_key());

    let event = next_significant(&mut events, PATIENT).await;
    let expected = tunnel_id_for(USER_ID, CHANNEL_ID);
    match event {
        TunnelEvent::Ready { tunnel_id, url } => {
            assert_eq!(tunnel_id, expected);
            assert_eq!(url, format!("https://{expected}.scv.email/"));
        }
        other => panic!("expected Ready, got {other:?}"),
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

/// A small echo round trip: `head`, one `chunk` (no credit needed first),
/// then `end` only after `credit`. The local target sees the method, path,
/// query and body; the allowlist keeps `cookie` out.
#[tokio::test]
async fn forwards_request_and_respects_credit() {
    let relay = spawn_relay().await;
    let target = spawn_target().await;
    let sessions = FakeSessions::new(vec![TOKEN_ONE.to_owned()]);
    let (handle, mut events) = spawn_client(&relay, &target, sessions, test_key());
    assert!(matches!(
        next_significant(&mut events, PATIENT).await,
        TunnelEvent::Ready { .. }
    ));

    let body = br#"{"hello":"world"}"#.to_vec();
    let mut headers = HashMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    headers.insert("authorization".to_owned(), "Bearer owner-proof".to_owned());
    headers.insert("cookie".to_owned(), "secret=1".to_owned());
    relay.send(RelayCmd::Request {
        id: "echo-1".to_owned(),
        method: "POST".to_owned(),
        path: "/mcp".to_owned(),
        query: "?a=1&b=2".to_owned(),
        headers,
        body: body.clone(),
    });

    // `head` arrives without any credit.
    wait_for(PATIENT, "head for echo-1", || {
        !frames_for(&peer_frames(&relay.probe), "head", "echo-1").is_empty()
    })
    .await;
    let head = frames_for(&peer_frames(&relay.probe), "head", "echo-1")[0].clone();
    assert_eq!(head.get("status").and_then(|s| s.as_u64()), Some(200));

    // The first chunk needs no credit either.
    wait_for(PATIENT, "first chunk for echo-1", || {
        !frames_for(&peer_frames(&relay.probe), "chunk", "echo-1").is_empty()
    })
    .await;
    // ... but `end` must wait for the credit after that chunk.
    let before = peer_frames(&relay.probe).len();
    tokio::time::sleep(CREDIT_QUIET).await;
    assert_eq!(
        peer_frames(&relay.probe).len(),
        before,
        "no further chunk/end before credit"
    );
    relay.send(RelayCmd::Credit {
        id: "echo-1".to_owned(),
    });
    wait_for(PATIENT, "end for echo-1", || {
        !frames_for(&peer_frames(&relay.probe), "end", "echo-1").is_empty()
    })
    .await;

    let chunks = frames_for(&peer_frames(&relay.probe), "chunk", "echo-1");
    let echoed: Vec<u8> = chunks
        .iter()
        .flat_map(|c| decode_data(c["data"].as_str().unwrap()))
        .collect();
    assert_eq!(echoed, body);

    // The local target saw the forwarded request minus the cookie.
    wait_for(PATIENT, "target request", || {
        !target.probe.requests.lock().unwrap().is_empty()
    })
    .await;
    let seen = target.probe.requests.lock().unwrap()[0].clone();
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, "/mcp");
    assert_eq!(seen.query, "a=1&b=2");
    assert_eq!(seen.body, body);
    assert_eq!(
        seen.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert!(
        !seen.headers.contains_key("cookie"),
        "cookies must not cross the tunnel: {:?}",
        seen.headers
    );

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

/// A 100 KiB response is split into `<= 32 KiB` chunks and every chunk after
/// the first — plus the final `end` — waits for its own `credit`.
#[tokio::test]
async fn large_response_split_and_credit_gated() {
    let relay = spawn_relay().await;
    let target = spawn_target().await;
    let sessions = FakeSessions::new(vec![TOKEN_ONE.to_owned()]);
    let (handle, mut events) = spawn_client(&relay, &target, sessions, test_key());
    assert!(matches!(
        next_significant(&mut events, PATIENT).await,
        TunnelEvent::Ready { .. }
    ));

    relay.send(RelayCmd::Request {
        id: "big-1".to_owned(),
        method: "GET".to_owned(),
        path: "/mcp".to_owned(),
        query: "?mode=big".to_owned(),
        headers: HashMap::new(),
        body: Vec::new(),
    });

    wait_for(PATIENT, "head for big-1", || {
        !frames_for(&peer_frames(&relay.probe), "head", "big-1").is_empty()
    })
    .await;

    let want = big_body();
    let mut got: Vec<u8> = Vec::new();
    loop {
        // Each chunk (including the first) arrives, then silence until credit.
        wait_for(PATIENT, "next chunk for big-1", || {
            let chunks = frames_for(&peer_frames(&relay.probe), "chunk", "big-1");
            chunks
                .iter()
                .map(|c| decode_data(c["data"].as_str().unwrap()).len())
                .sum::<usize>()
                > got.len()
        })
        .await;
        let chunks = frames_for(&peer_frames(&relay.probe), "chunk", "big-1");
        got = chunks
            .iter()
            .flat_map(|c| decode_data(c["data"].as_str().unwrap()))
            .collect();
        for chunk in &chunks {
            assert!(
                decode_data(chunk["data"].as_str().unwrap()).len() <= 32 * 1024,
                "chunk over 32 KiB"
            );
        }
        assert!(
            got.len() <= want.len(),
            "peer sent more than the target body"
        );
        if got.len() == want.len() {
            break;
        }
        let before = peer_frames(&relay.probe).len();
        tokio::time::sleep(CREDIT_QUIET).await;
        assert_eq!(
            peer_frames(&relay.probe).len(),
            before,
            "no next chunk before credit"
        );
        relay.send(RelayCmd::Credit {
            id: "big-1".to_owned(),
        });
    }
    assert!(frames_for(&peer_frames(&relay.probe), "chunk", "big-1").len() >= 2);
    assert_eq!(got, want);

    // The final `end` also waits for the credit after the last chunk.
    let before = peer_frames(&relay.probe).len();
    tokio::time::sleep(CREDIT_QUIET).await;
    assert_eq!(
        peer_frames(&relay.probe).len(),
        before,
        "no end before the final credit"
    );
    relay.send(RelayCmd::Credit {
        id: "big-1".to_owned(),
    });
    wait_for(PATIENT, "end for big-1", || {
        !frames_for(&peer_frames(&relay.probe), "end", "big-1").is_empty()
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
