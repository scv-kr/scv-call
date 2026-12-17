//! Auth frame + `tunnel_id_for` tests: auth frame fields, the `v1` device
//! signature over `GET /auth/app/tunnel` with body
//! `token + "\nchannel:" + channelId`, and the gateway WebSocket endpoint
//! (upgrade validation, no `Origin`, ready).

mod common;

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64U;
use common::{
    CHANNEL_ID, PATIENT, TOKEN_ONE, USER_ID, next_significant, spawn_client, spawn_relay,
    spawn_target, test_key, wait_for,
};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use scv_call_relay::auth::{fresh_nonce, now_secs};
use scv_call_relay::tunnel::tunnel_id_for;
use sha2::{Digest, Sha256};

use common::FakeSessions;
use common::RelayCmd;

/// The auth frame carries every required field and a signature that verifies
/// with the device key the test created.
#[tokio::test]
async fn auth_frame_fields_and_signature() {
    let relay = spawn_relay().await;
    let target = spawn_target().await;
    let key = test_key();
    let sessions = FakeSessions::new(vec![TOKEN_ONE.to_owned()]);
    let (handle, mut events) = spawn_client(&relay, &target, sessions, key.clone());

    wait_for(PATIENT, "auth frame", || {
        !relay.probe.auth_frames.lock().unwrap().is_empty()
    })
    .await;
    let frame = relay.probe.auth_frames.lock().unwrap()[0].clone();

    // All required fields, no `takeover` (the gateway forbids it).
    assert_eq!(frame.get("type").and_then(|v| v.as_str()), Some("auth"));
    assert_eq!(
        frame.get("version").and_then(|v| v.as_u64()),
        Some(1),
        "auth frame: {frame}"
    );
    for field in [
        "userId",
        "channelId",
        "token",
        "kid",
        "ts",
        "nonce",
        "signature",
    ] {
        assert!(
            frame
                .get(field)
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty()),
            "auth frame misses {field}: {frame}"
        );
    }
    assert!(
        frame.get("takeover").is_none(),
        "auth frame must not carry takeover: {frame}"
    );
    assert_eq!(frame["userId"].as_str().unwrap(), USER_ID);
    assert_eq!(frame["channelId"].as_str().unwrap(), CHANNEL_ID);
    assert_eq!(frame["token"].as_str().unwrap(), TOKEN_ONE);
    assert_eq!(frame["kid"].as_str().unwrap(), key.kid());

    // Freshness / shape of ts + nonce (nonce `[A-Za-z0-9_-]{16,128}`).
    let ts: u64 = frame["ts"]
        .as_str()
        .unwrap()
        .parse()
        .expect("ts is decimal");
    let now = now_secs();
    assert!(
        ts.abs_diff(now) <= 300,
        "ts {ts} too far from now {now} (±300 s clock skew)"
    );
    let nonce = frame["nonce"].as_str().unwrap();
    assert_eq!(nonce.len(), 32, "nonce: {nonce}");
    assert!(
        nonce
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "nonce charset: {nonce}"
    );

    // The signature verifies with the device public key over the exact v1
    // input for `GET /auth/app/tunnel` with body `token + "\nchannel:" + id`.
    let jwk = key.public_jwk();
    assert_eq!(jwk.get("kty").and_then(|v| v.as_str()), Some("OKP"));
    assert_eq!(jwk.get("crv").and_then(|v| v.as_str()), Some("Ed25519"));
    let raw_key = B64U
        .decode(jwk.get("x").and_then(|v| v.as_str()).unwrap())
        .expect("jwk x is base64url");
    let verifying = VerifyingKey::from_bytes(&raw_key[..].try_into().expect("32-byte key"))
        .expect("valid ed25519 point");
    let body = format!("{TOKEN_ONE}\nchannel:{CHANNEL_ID}");
    let input = format!(
        "v1\n{ts}\n{nonce}\nGET\n/auth/app/tunnel\n{:x}",
        Sha256::digest(body.as_bytes())
    );
    let raw_sig = B64U
        .decode(frame["signature"].as_str().unwrap())
        .expect("signature is base64url");
    verifying
        .verify(
            input.as_bytes(),
            &Signature::from_bytes(&raw_sig[..].try_into().expect("64-byte signature")),
        )
        .expect("auth signature verifies");

    // `kid` is independently derived: base64url(SHA-256(SPKI DER))[0:16].
    let mut spki = vec![
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    spki.extend_from_slice(&raw_key);
    let kid = B64U.encode(Sha256::digest(&spki));
    assert_eq!(&kid[..16], key.kid());
    assert_eq!(&kid[..16], frame["kid"].as_str().unwrap());

    // The upgrade itself: exact path, tunnel hint header, no Origin.
    let upgrade = relay.probe.upgrades.lock().unwrap()[0].clone();
    assert_eq!(upgrade.path, "/auth/app/tunnel");
    assert_eq!(upgrade.query, "");
    assert_eq!(
        upgrade.tunnel_id.as_deref(),
        Some(tunnel_id_for(USER_ID, CHANNEL_ID).as_str())
    );
    assert!(!upgrade.has_origin, "tunnel upgrade must not send Origin");

    // Ready arrives; shut the client down cleanly with 4410.
    let event = next_significant(&mut events, PATIENT).await;
    assert!(
        matches!(event, scv_call_relay::tunnel::TunnelEvent::Ready { .. }),
        "expected Ready, got {event:?}"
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

/// `tunnel_id_for` matches the gateway: first 16 bytes of
/// SHA-256(`scv-review-tunnel-v1:{user}:{channel}`) as 32 lowercase hex.
#[test]
fn tunnel_id_for_known_vector() {
    let preimage = format!("scv-review-tunnel-v1:{USER_ID}:{CHANNEL_ID}");
    let digest = Sha256::digest(preimage.as_bytes());
    let expected: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(expected.len(), 32);
    assert!(
        expected
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    assert_eq!(tunnel_id_for(USER_ID, CHANNEL_ID), expected);
    // A different channel must give a different address (no account-wide id).
    assert_ne!(
        tunnel_id_for(USER_ID, "ffffffffffffffffffffffffffffffff"),
        expected
    );
}

/// `fresh_nonce` keeps its pinned shape: 32 chars of `[A-Za-z0-9_-]`.
#[test]
fn fresh_nonce_shape() {
    for _ in 0..16 {
        let nonce = fresh_nonce();
        assert_eq!(nonce.len(), 32, "nonce: {nonce}");
        assert!(
            nonce
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "nonce charset: {nonce}"
        );
    }
}
