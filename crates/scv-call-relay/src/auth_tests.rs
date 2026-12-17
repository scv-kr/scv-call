use super::*;
use ed25519_dalek::{Signature, Verifier};

fn vector_key() -> DeviceKey {
    DeviceKey(SigningKey::from_bytes(&std::array::from_fn(|i| {
        (i + 1) as u8
    })))
}

#[test]
fn device_identity_matches_spec_005() {
    let key = vector_key();
    assert_eq!(key.kid(), "ZG1r5J2fAEj5T2d0");
    assert_eq!(
        key.public_jwk()["x"],
        "ebVWLo_mVPlAeLES6KmLp5AfhTrmlb7X4OORC60ElmQ"
    );
}

#[test]
fn signature_matches_exact_wire_input() {
    let key = vector_key();
    let sig = key.sign_request(
        "post",
        "/auth/app/refresh?ignored",
        b"{}",
        1700000000,
        "abcdefghijklmnop",
    );
    assert_eq!(
        sig,
        "vitLPvIuzYJwNrMpOiEER2ORmoIKq-Nrv9OEXMvi8qbjpBelKzKptklUGgz5LlpqeODiLNfxQ3EHPhA8Pbe0BA"
    );
    let input = b"v1\n1700000000\nabcdefghijklmnop\nPOST\n/auth/app/refresh\n44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
    let signature = Signature::from_slice(&URL_SAFE_NO_PAD.decode(sig).unwrap()).unwrap();
    key.0.verifying_key().verify(input, &signature).unwrap();
}

#[test]
fn nonce_is_unpadded_and_fresh() {
    let nonce = fresh_nonce();
    assert_eq!(nonce.len(), 32);
    assert_eq!(URL_SAFE_NO_PAD.decode(&nonce).unwrap().len(), 24);
    assert_ne!(nonce, fresh_nonce());
}

#[test]
fn private_files_survive_atomic_replacement() {
    let dir = std::env::temp_dir().join(fresh_nonce());
    fs::create_dir(&dir).unwrap();
    let path = dir.join("device.json");
    let kid = DeviceKey::load_or_create(&path).unwrap().kid();
    assert_eq!(DeviceKey::load_or_create(&path).unwrap().kid(), kid);
    let session = dir.join("session.json");
    write_private(&session, &1, false).unwrap();
    write_private(&session, &2, false).unwrap();
    assert_eq!(read_private::<u64>(&session).unwrap(), Some(2));
    for file in [path, session] {
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn slow_down_backoff_doubles_with_a_cap() {
    let interval = Duration::from_secs(2);
    let first = slow_down_delay(interval, interval);
    assert_eq!(first, Duration::from_secs(4));
    assert_eq!(slow_down_delay(first, interval), Duration::from_secs(8));
    assert_eq!(
        slow_down_delay(Duration::from_secs(16), interval),
        Duration::from_secs(30)
    );
    assert_eq!(
        slow_down_delay(Duration::from_secs(30), interval),
        Duration::from_secs(30)
    );
    assert_eq!(
        slow_down_delay(Duration::from_secs(5), Duration::from_secs(40)),
        Duration::from_secs(40)
    );
}

#[test]
fn session_rotation_decision_respects_margin_and_short_rotation() {
    assert_eq!(
        choose_session_action(1839, 1900, false, false),
        SessionAction::Use
    );
    assert_eq!(
        choose_session_action(1840, 1900, false, false),
        SessionAction::Rotate
    );
    assert_eq!(
        choose_session_action(1901, 1900, false, false),
        SessionAction::Rotate
    );
    assert_eq!(
        choose_session_action(1850, 1900, true, false),
        SessionAction::Use
    );
    assert_eq!(
        choose_session_action(1899, 1900, true, false),
        SessionAction::Use
    );
    assert_eq!(
        choose_session_action(1900, 1900, true, false),
        SessionAction::Issue
    );
    assert_eq!(
        choose_session_action(1901, 1900, true, false),
        SessionAction::Issue
    );
    assert_eq!(
        choose_session_action(1839, 1900, false, true),
        SessionAction::Rotate
    );
    assert_eq!(
        choose_session_action(1850, 1900, true, true),
        SessionAction::Rotate
    );
    assert_eq!(
        choose_session_action(1900, 1900, true, true),
        SessionAction::Issue
    );
}

#[test]
fn relay_file_owner_must_match_the_state_directory() {
    assert!(owner_matches(1000, 1000));
    assert!(!owner_matches(1000, 1001));
    assert!(owner_matches(0, 0));
}

#[test]
fn device_approval_hint_shows_the_first_eight_kid_characters() {
    assert_eq!(
        approve_device_hint("ZG1r5J2fAEj5T2d0"),
        "approve device ZG1r5J2f"
    );
}

#[tokio::test]
async fn revoked_and_forbidden_devices_are_permanent_session_errors() {
    use axum::Router;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::any;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn reject(
        State((status, code, hits)): State<(StatusCode, &'static str, Arc<AtomicUsize>)>,
    ) -> impl IntoResponse {
        hits.fetch_add(1, Ordering::SeqCst);
        (status, axum::Json(json!({"error": code})))
    }

    for (status, code, expected) in [
        (
            StatusCode::UNAUTHORIZED,
            "SCV_DEVICE_REVOKED",
            PermanentRelayError::DeviceRevoked,
        ),
        (
            StatusCode::FORBIDDEN,
            "SCV_FORBIDDEN",
            PermanentRelayError::Forbidden,
        ),
        (
            StatusCode::FORBIDDEN,
            "SCV_ORIGIN_FORBIDDEN",
            PermanentRelayError::OriginForbidden,
        ),
        (
            StatusCode::NOT_FOUND,
            "SCV_NOT_FOUND",
            PermanentRelayError::NotFound,
        ),
        (
            StatusCode::BAD_REQUEST,
            "SCV_INVALID_INPUT",
            PermanentRelayError::InvalidInput,
        ),
        (
            StatusCode::BAD_REQUEST,
            "SCV_INVALID_GRANT",
            PermanentRelayError::InvalidGrant,
        ),
    ] {
        let hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/auth/app/refresh", any(reject))
            .route("/auth/app/session/issue", any(reject))
            .with_state((status, code, hits.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let state_dir = std::env::temp_dir().join(fresh_nonce());
        let relay_dir = state_dir.join("relay");
        fs::create_dir_all(&relay_dir).unwrap();
        fs::set_permissions(&relay_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let origin = format!("http://{addr}");
        write_private(
            &relay_dir.join("account.json"),
            &RelayAccount {
                origin: origin.clone(),
                user_id: "user-1".into(),
                channel_id: "0123456789abcdef0123456789abcdef".into(),
            },
            false,
        )
        .unwrap();
        let auth = RelayAuth::open(&state_dir, &origin).unwrap();

        for _ in 0..2 {
            let error = auth.session_token().await.unwrap_err();
            assert!(matches!(
                error.downcast_ref::<PermanentRelayError>(),
                Some(permanent) if *permanent == expected
            ));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.abort();
        fs::remove_dir_all(state_dir).unwrap();
    }
}

#[tokio::test]
async fn transient_relay_errors_remain_retryable() {
    use axum::Router;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::any;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn respond(
        State((status, body, is_json, hits)): State<(
            StatusCode,
            &'static str,
            bool,
            Arc<AtomicUsize>,
        )>,
    ) -> impl IntoResponse {
        hits.fetch_add(1, Ordering::SeqCst);
        if is_json {
            (
                status,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                body,
            )
        } else {
            (
                status,
                [(axum::http::header::CONTENT_TYPE, "text/plain")],
                body,
            )
        }
    }

    for (status, body, is_json) in [
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":"SCV_INTERNAL"}"#,
            true,
        ),
        (
            StatusCode::UNAUTHORIZED,
            r#"{"error":"SCV_UNAUTHORIZED"}"#,
            true,
        ),
        (StatusCode::BAD_GATEWAY, "<html>bad gateway</html>", false),
    ] {
        let hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/auth/app/refresh", any(respond))
            .route("/auth/app/session/issue", any(respond))
            .with_state((status, body, is_json, hits.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let state_dir = std::env::temp_dir().join(fresh_nonce());
        let relay_dir = state_dir.join("relay");
        fs::create_dir_all(&relay_dir).unwrap();
        fs::set_permissions(&relay_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let origin = format!("http://{addr}");
        write_private(
            &relay_dir.join("account.json"),
            &RelayAccount {
                origin: origin.clone(),
                user_id: "user-1".into(),
                channel_id: "0123456789abcdef0123456789abcdef".into(),
            },
            false,
        )
        .unwrap();
        let auth = RelayAuth::open(&state_dir, &origin).unwrap();

        for _ in 0..2 {
            let error = auth.session_token().await.unwrap_err();
            assert!(
                error.downcast_ref::<PermanentRelayError>().is_none(),
                "transient error {status} misclassified as permanent: {error:#}"
            );
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.abort();
        fs::remove_dir_all(state_dir).unwrap();
    }
}

#[test]
fn forget_removes_leftover_temp_files_and_keeps_other_files() {
    let state_dir = std::env::temp_dir().join(fresh_nonce());
    let relay_dir = state_dir.join("relay");
    fs::create_dir_all(&relay_dir).unwrap();
    let temps = [
        relay_dir.join(format!("device.{}", fresh_nonce())),
        relay_dir.join(format!("session.{}", fresh_nonce())),
        relay_dir.join(format!("account.{}", fresh_nonce())),
    ];
    for path in &temps {
        fs::write(path, b"secret").unwrap();
    }
    let kept = [
        relay_dir.join("device.keep"),
        relay_dir.join("session.notes"),
        relay_dir.join(format!("device.{}", "a".repeat(31))),
        relay_dir.join(format!("device.{}", "a".repeat(33))),
        relay_dir.join(format!("device.{}", "!".repeat(32))),
        relay_dir.join(format!("other.{}", fresh_nonce())),
    ];
    for path in &kept {
        fs::write(path, b"keep").unwrap();
    }
    RelayAuth::forget(&state_dir).unwrap();
    for path in &temps {
        assert!(!path.exists(), "leftover temp file survived: {path:?}");
    }
    for path in &kept {
        assert!(path.exists(), "unrelated file was removed: {path:?}");
    }
    fs::remove_dir_all(state_dir).unwrap();
}

#[tokio::test]
async fn enrollment_expiry_includes_time_before_polling() {
    use axum::Router;
    use axum::routing::any;

    async fn login() -> axum::Json<Value> {
        axum::Json(json!({
            "login_id": "login",
            "user_code": "code",
            "verification_uri": "https://example.test/",
            "interval": 2,
            "expires_in": 1
        }))
    }
    let app = Router::new().route("/auth/app/login", any(login));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let state_dir = std::env::temp_dir().join(fresh_nonce());
    let auth = RelayAuth::open(&state_dir, &format!("http://{addr}")).unwrap();
    let enrollment = auth.start_enrollment().await.unwrap();
    sleep(Duration::from_secs(1)).await;
    let err = tokio::time::timeout(Duration::from_millis(500), auth.wait_enrollment(enrollment))
        .await
        .expect("polling must not restart the enrollment lifetime")
        .unwrap_err();
    assert_eq!(err.to_string(), "relay enrollment expired");
    server.abort();
    fs::remove_dir_all(state_dir).unwrap();
}

#[tokio::test]
async fn session_expiry_starts_when_the_response_arrives() {
    use axum::Router;
    use axum::extract::State;
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;
    use axum::routing::any;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn refresh(State(hits): State<Arc<AtomicUsize>>) -> impl IntoResponse {
        if hits.fetch_add(1, Ordering::SeqCst) == 0 {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, "5")],
                "{}",
            )
                .into_response()
        } else {
            axum::Json(json!({"identity_token": "identity"})).into_response()
        }
    }

    async fn issue() -> impl IntoResponse {
        axum::Json(json!({
            "session_token": "session",
            "refresh_token": "refresh",
            "expires_in": 5
        }))
    }

    let hits = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/auth/app/refresh", any(refresh))
        .route("/auth/app/session/issue", any(issue))
        .with_state(hits);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let state_dir = std::env::temp_dir().join(fresh_nonce());
    let relay_dir = state_dir.join("relay");
    fs::create_dir_all(&relay_dir).unwrap();
    fs::set_permissions(&relay_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let origin = format!("http://{addr}");
    write_private(
        &relay_dir.join("account.json"),
        &RelayAccount {
            origin: origin.clone(),
            user_id: "user-1".into(),
            channel_id: "0123456789abcdef0123456789abcdef".into(),
        },
        false,
    )
    .unwrap();
    let auth = RelayAuth::open(&state_dir, &origin).unwrap();

    let before = now_secs();
    let token = auth.session_token().await.unwrap();
    let after = now_secs();
    assert_eq!(token, "session");
    assert!(
        after >= before + 5,
        "retry delay was not applied ({before} -> {after})"
    );
    let expires_at = auth.session_expires_at().unwrap();
    assert!(
        expires_at > after,
        "expires_at {expires_at} predates the response time (before {before}, after {after})"
    );
    server.abort();
    fs::remove_dir_all(state_dir).unwrap();
}

#[tokio::test]
async fn oversized_relay_response_is_rejected() {
    use axum::Router;
    use axum::extract::State;
    use axum::routing::any;
    use std::os::unix::fs::PermissionsExt as _;

    async fn refresh(State(body): State<String>) -> String {
        body
    }

    let body = format!(
        r#"{{"identity_token":"{}"}}"#,
        "a".repeat(MAX_RESPONSE_BYTES)
    );
    let app = Router::new()
        .route("/auth/app/refresh", any(refresh))
        .with_state(body);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let state_dir = std::env::temp_dir().join(fresh_nonce());
    let relay_dir = state_dir.join("relay");
    fs::create_dir_all(&relay_dir).unwrap();
    fs::set_permissions(&relay_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let origin = format!("http://{addr}");
    write_private(
        &relay_dir.join("account.json"),
        &RelayAccount {
            origin: origin.clone(),
            user_id: "user-1".into(),
            channel_id: "0123456789abcdef0123456789abcdef".into(),
        },
        false,
    )
    .unwrap();
    let auth = RelayAuth::open(&state_dir, &origin).unwrap();

    let error = auth.session_token().await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("invalid relay response (HTTP 200)"),
        "unexpected error: {error:#}"
    );
    server.abort();
    fs::remove_dir_all(state_dir).unwrap();
}

#[tokio::test]
async fn corrupt_saved_session_is_replaced_by_a_fresh_issue() {
    use axum::Router;
    use axum::routing::any;
    use std::os::unix::fs::PermissionsExt as _;

    async fn refresh() -> axum::Json<Value> {
        axum::Json(json!({"identity_token": "identity"}))
    }
    async fn issue() -> axum::Json<Value> {
        axum::Json(json!({
            "session_token": "session",
            "refresh_token": "refresh",
            "expires_in": 900
        }))
    }
    let app = Router::new()
        .route("/auth/app/refresh", any(refresh))
        .route("/auth/app/session/issue", any(issue));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let state_dir = std::env::temp_dir().join(fresh_nonce());
    let relay_dir = state_dir.join("relay");
    fs::create_dir_all(&relay_dir).unwrap();
    fs::set_permissions(&relay_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let origin = format!("http://{addr}");
    write_private(
        &relay_dir.join("account.json"),
        &RelayAccount {
            origin: origin.clone(),
            user_id: "user-1".into(),
            channel_id: "0123456789abcdef0123456789abcdef".into(),
        },
        false,
    )
    .unwrap();
    // Truncated/corrupt session file with otherwise secure permissions.
    let session_path = relay_dir.join("session.json");
    fs::write(&session_path, b"{\"session_token\":").unwrap();
    fs::set_permissions(&session_path, fs::Permissions::from_mode(0o600)).unwrap();

    let auth = RelayAuth::open(&state_dir, &origin).unwrap();
    let token = auth
        .session_token()
        .await
        .expect("corrupt saved session must not block acquisition forever");
    assert_eq!(token, "session");
    // The corrupt file was overwritten with the fresh session.
    let saved: Option<Session> = read_private(&session_path).unwrap();
    let mut saved = saved.unwrap();
    assert_eq!(saved.session_token, "session");
    for (token, refresh) in [("", "refresh"), ("stale", "")] {
        saved.session_token = token.into();
        saved.refresh_token = refresh.into();
        write_private(&session_path, &saved, false).unwrap();
        assert_eq!(auth.session_token().await.unwrap(), "session");
        let repaired: Session = read_private(&session_path).unwrap().unwrap();
        assert_eq!(repaired.session_token, "session");
        assert_eq!(repaired.refresh_token, "refresh");
    }
    server.abort();
    fs::remove_dir_all(state_dir).unwrap();
}
