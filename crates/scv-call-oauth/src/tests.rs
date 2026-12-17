use std::path::PathBuf;
use std::sync::Arc;

use scv_call_core::FileStore;

use crate::store::{AccessTokenRecord, OAuthData};
use crate::{
    ACCESS_TOKEN_TTL_SECS, DEFAULT_SCOPE, NewCode, OAuthConfig, OAuthError, OAuthState, ct_eq,
    is_valid_pkce_verifier, is_valid_redirect_uri, is_valid_s256_challenge, now_unix, parse_bearer,
    pkce_s256, random_token, sha256_hex,
};

const RFC_VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const RFC_CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

fn temp_dir(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "scv-call-oauth-test-{tag}-{}-{}",
        std::process::id(),
        random_token("", 6)
    ))
}

fn test_state(tag: &str) -> (Arc<OAuthState>, Arc<FileStore>, PathBuf, String) {
    let dir = temp_dir(tag);
    let store = Arc::new(FileStore::open(&dir).expect("open file store"));
    let secret = store
        .register_assistant("dots", scv_call_core::WakeMode::McpEvents)
        .expect("register assistant");
    let state = OAuthState::open(OAuthConfig {
        public_base_url: "https://scv-call.example.test/".to_string(),
        store: store.clone(),
    })
    .expect("open oauth state");
    (state, store, dir, secret)
}

fn seed_client_and_code(
    state: &OAuthState,
    redirect_uri: &str,
    verifier: &str,
) -> (String, String) {
    let client = state
        .register_client(
            "Test Client".to_string(),
            vec![redirect_uri.to_string()],
            vec![
                "authorization_code".to_string(),
                "refresh_token".to_string(),
            ],
            vec!["code".to_string()],
        )
        .expect("register client");
    let code = seed_code_for_client(state, &client.client_id, redirect_uri, verifier);
    (client.client_id, code)
}

fn seed_code_for_client(
    state: &OAuthState,
    client_id: &str,
    redirect_uri: &str,
    verifier: &str,
) -> String {
    let challenge = pkce_s256(verifier);
    state
        .issue_code(NewCode {
            assistant: "dots",
            secret_generation: state.store.assistant_secret_generation("dots").unwrap(),
            client_id,
            redirect_uri,
            code_challenge: &challenge,
            scope: DEFAULT_SCOPE,
            resource: &state.resource,
        })
        .expect("issue code")
}

#[test]
fn pkce_s256_matches_rfc7636_vector() {
    assert_eq!(pkce_s256(RFC_VERIFIER), RFC_CHALLENGE);
    assert!(is_valid_pkce_verifier(RFC_VERIFIER));
    assert!(is_valid_s256_challenge(RFC_CHALLENGE));
    assert_ne!(
        pkce_s256("wrong-verifier-wrong-verifier-wrong-verifier"),
        RFC_CHALLENGE
    );
    assert!(!is_valid_s256_challenge("too-short"));
}

#[test]
fn pkce_mismatch_is_rejected() {
    let (state, _store, dir, _secret) = test_state("pkce-mismatch");
    let redirect = "https://client.example.test/callback";
    let (client_id, code) = seed_client_and_code(&state, redirect, RFC_VERIFIER);
    let error = state
        .exchange_authorization_code(
            &client_id,
            &code,
            redirect,
            "wrong-verifier-wrong-verifier-wrong-verifier",
            None,
        )
        .unwrap_err();
    assert_eq!(error, OAuthError::InvalidGrant);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn authorization_code_is_single_use_and_redirect_bound() {
    let (state, _store, dir, _secret) = test_state("code");
    let redirect = "https://client.example.test/callback";
    let (client_id, code) = seed_client_and_code(&state, redirect, RFC_VERIFIER);

    let error = state
        .exchange_authorization_code(
            &client_id,
            &code,
            "https://client.example.test/other",
            RFC_VERIFIER,
            None,
        )
        .unwrap_err();
    assert_eq!(error, OAuthError::InvalidGrant);

    let error = state
        .exchange_authorization_code(&client_id, &code, redirect, RFC_VERIFIER, None)
        .unwrap_err();
    assert_eq!(error, OAuthError::InvalidGrant);

    let challenge = pkce_s256(RFC_VERIFIER);
    let code = state
        .issue_code(NewCode {
            assistant: "dots",
            secret_generation: state.store.assistant_secret_generation("dots").unwrap(),
            client_id: &client_id,
            redirect_uri: redirect,
            code_challenge: &challenge,
            scope: DEFAULT_SCOPE,
            resource: &state.resource,
        })
        .expect("issue second code");
    let pair = state
        .exchange_authorization_code(&client_id, &code, redirect, RFC_VERIFIER, None)
        .expect("exchange code");
    assert_eq!(pair.token_type, "Bearer");
    assert_eq!(pair.expires_in, ACCESS_TOKEN_TTL_SECS);
    let bearer_header = format!("Bearer {}", pair.access_token);
    let principal = state
        .validate_bearer(Some(bearer_header.as_str()))
        .expect("read token")
        .expect("bearer token validates");
    assert_eq!(principal.assistant, "dots");
    assert_eq!(principal.client_id, client_id);
    assert!(
        state
            .exchange_authorization_code(&client_id, &code, redirect, RFC_VERIFIER, None)
            .is_err()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn refresh_rejects_changed_server_resource_without_consuming_token() {
    let (state, store, dir, _) = test_state("resource-change");
    let redirect = "https://client.example.test/callback";
    let (id, code) = seed_client_and_code(&state, redirect, RFC_VERIFIER);
    let pair = state
        .exchange_authorization_code(&id, &code, redirect, RFC_VERIFIER, None)
        .unwrap();
    let changed = OAuthState::open(OAuthConfig {
        public_base_url: "https://new.example.test".into(),
        store,
    })
    .unwrap();
    for resource in [
        None,
        Some(state.resource.as_str()),
        Some(changed.resource.as_str()),
    ] {
        assert!(matches!(
            changed.exchange_refresh_token(&id, &pair.refresh_token, resource),
            Err(OAuthError::InvalidGrant)
        ));
    }
    state
        .exchange_refresh_token(&id, &pair.refresh_token, None)
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pending_code_is_invalid_after_assistant_reregistration() {
    let (state, store, dir, _) = test_state("pending-code");
    let redirect = "https://client.example.test/callback";
    let (id, code) = seed_client_and_code(&state, redirect, RFC_VERIFIER);
    store
        .register_assistant("dots", scv_call_core::WakeMode::McpEvents)
        .unwrap();
    assert!(matches!(
        state.exchange_authorization_code(&id, &code, redirect, RFC_VERIFIER, None),
        Err(OAuthError::InvalidGrant)
    ));
    state
        .file
        .read(|data| {
            assert!(data.access_tokens.is_empty() && data.refresh_tokens.is_empty());
            Ok(())
        })
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn generation_store_error_does_not_consume_code() {
    let (state, _, dir, _) = test_state("generation-error");
    let redirect = "https://client.example.test/callback";
    let (id, code) = seed_client_and_code(&state, redirect, RFC_VERIFIER);
    let assistants = dir.join("assistants.json");
    let saved = dir.join("saved");
    std::fs::rename(&assistants, &saved).unwrap();
    std::fs::create_dir(&assistants).unwrap();
    assert!(matches!(
        state.exchange_authorization_code(&id, &code, redirect, RFC_VERIFIER, None),
        Err(OAuthError::ServerError)
    ));
    std::fs::remove_dir(&assistants).unwrap();
    std::fs::rename(saved, assistants).unwrap();
    state
        .exchange_authorization_code(&id, &code, redirect, RFC_VERIFIER, None)
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn registration_reclaims_only_old_unused_clients_then_refuses_without_rewriting() {
    use crate::store::{ClientRecord, MAX_CLIENTS};
    use axum::{body::Bytes, extract::State, http::StatusCode};
    use std::os::unix::fs::MetadataExt;

    let (state, _, dir, _) = test_state("registration-cap");
    let redirect = "https://client.example.test/callback";
    let (used, code) = seed_client_and_code(&state, redirect, RFC_VERIFIER);
    state
        .exchange_authorization_code(&used, &code, redirect, RFC_VERIFIER, None)
        .unwrap();
    let (pending, _) = seed_client_and_code(&state, redirect, RFC_VERIFIER);
    state
        .file
        .update(|data| {
            data.access_tokens.clear();
            data.refresh_tokens.clear();
            data.clients.get_mut(&used).unwrap().issued_at = 0;
            let template = data.clients[&pending].clone();
            data.clients.get_mut(&pending).unwrap().issued_at = 0;
            let mut old = serde_json::to_value(&template).unwrap();
            old.as_object_mut().unwrap().remove("ever_issued_tokens");
            old["client_id"] = "legacy".into();
            old["issued_at"] = 0.into();
            let legacy: ClientRecord = serde_json::from_value(old).unwrap();
            data.clients.insert(legacy.client_id.clone(), legacy);
            for i in 0..MAX_CLIENTS - 3 {
                let mut client = template.clone();
                client.client_id = format!("unused-{i}");
                if i < 2 {
                    client.issued_at = 2 - i as u64;
                }
                data.clients.insert(client.client_id.clone(), client);
            }
            Ok(())
        })
        .unwrap();
    let register = || {
        crate::routes::register_client(
            State(state.clone()),
            Bytes::from_static(br#"{"redirect_uris":["https://client.example.test/callback"]}"#),
        )
    };
    assert_eq!(register().await.status(), StatusCode::CREATED);
    state
        .file
        .read(|data| {
            assert_eq!(data.clients.len(), MAX_CLIENTS);
            assert!(!data.clients.contains_key("unused-1"));
            assert!(data.clients.contains_key("unused-0"));
            Ok(())
        })
        .unwrap();
    assert_eq!(register().await.status(), StatusCode::CREATED);
    let inode = || {
        std::fs::metadata(dir.join(crate::store::OAUTH_FILE))
            .unwrap()
            .ino()
    };
    let before = inode();
    let response = register().await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = axum::body::to_bytes(response.into_body(), 1024)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], "temporarily_unavailable");
    assert_eq!(inode(), before);
    state
        .file
        .read(|data| {
            assert_eq!(data.clients.len(), MAX_CLIENTS);
            assert!(data.clients[&used].ever_issued_tokens);
            assert!(data.clients["legacy"].ever_issued_tokens);
            assert!(data.clients.contains_key(&pending));
            assert!(!data.clients.contains_key("unused-0"));
            Ok(())
        })
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn refresh_token_rotates_and_rejects_reuse() {
    let (state, _store, dir, _secret) = test_state("refresh");
    let redirect = "https://client.example.test/callback";
    let (client_id, code) = seed_client_and_code(&state, redirect, RFC_VERIFIER);
    let first = state
        .exchange_authorization_code(&client_id, &code, redirect, RFC_VERIFIER, None)
        .expect("exchange code");
    let second = state
        .exchange_refresh_token(&client_id, &first.refresh_token, None)
        .expect("refresh");
    assert_ne!(first.refresh_token, second.refresh_token);
    assert!(
        state
            .exchange_refresh_token(&client_id, &first.refresh_token, None)
            .is_err()
    );
    assert!(
        state
            .exchange_refresh_token(&client_id, &second.refresh_token, None)
            .is_err()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reregistering_assistant_invalidates_both_tokens() {
    let (state, store, dir, _secret) = test_state("reregister");
    let redirect = "https://client.example.test/callback";
    let (client_id, code) = seed_client_and_code(&state, redirect, RFC_VERIFIER);
    let pair = state
        .exchange_authorization_code(&client_id, &code, redirect, RFC_VERIFIER, None)
        .expect("exchange code");
    let header = format!("Bearer {}", pair.access_token);
    assert!(state.validate_bearer(Some(&header)).unwrap().is_some());

    store
        .register_assistant("dots", scv_call_core::WakeMode::McpEvents)
        .expect("replace secret");
    assert!(state.validate_bearer(Some(&header)).unwrap().is_none());
    assert_eq!(
        state
            .exchange_refresh_token(&client_id, &pair.refresh_token, None)
            .unwrap_err(),
        OAuthError::InvalidGrant
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn expired_access_token_is_rejected() {
    let (state, _store, dir, _secret) = test_state("expired");
    let raw = random_token("scv_call_at_", 32);
    let now = now_unix();
    let wrong_resource_raw = random_token("scv_call_at_", 32);
    let mut data = OAuthData {
        version: 1,
        ..OAuthData::default()
    };
    data.access_tokens.insert(
        sha256_hex(&raw),
        AccessTokenRecord {
            assistant: "dots".to_string(),
            secret_generation: state.store.assistant_secret_generation("dots").unwrap(),
            client_id: "dcr_test".to_string(),
            scope: DEFAULT_SCOPE.to_string(),
            family: "fam_test".to_string(),
            resource: state.resource.clone(),
            expires_at: now.saturating_sub(1),
        },
    );
    data.access_tokens.insert(
        sha256_hex(&wrong_resource_raw),
        AccessTokenRecord {
            assistant: "dots".to_string(),
            secret_generation: state.store.assistant_secret_generation("dots").unwrap(),
            client_id: "dcr_test".to_string(),
            scope: DEFAULT_SCOPE.to_string(),
            family: "fam_other".to_string(),
            resource: "https://other.example.test/mcp".to_string(),
            expires_at: now + 600,
        },
    );
    let state_path = dir.join("oauth.json");
    std::fs::write(
        &state_path,
        serde_json::to_vec(&data).expect("serialize state"),
    )
    .expect("write state file");
    let expired_header = format!("Bearer {raw}");
    assert!(
        state
            .validate_bearer(Some(expired_header.as_str()))
            .expect("read token")
            .is_none()
    );
    let wrong_resource_header = format!("Bearer {wrong_resource_raw}");
    assert!(
        state
            .validate_bearer(Some(wrong_resource_header.as_str()))
            .expect("read token")
            .is_none()
    );
    assert!(state.validate_bearer(Some("Basic abc")).unwrap().is_none());
    assert!(state.validate_bearer(None).unwrap().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn wrong_approval_secret_does_not_lock_out_subsequent_valid_approval() {
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode, header};

    let (state, _store, dir, secret) = test_state("secret");
    assert_eq!(
        state.resolve_approval(&secret).expect("resolve"),
        Some(("dots".to_string(), 1))
    );
    assert!(
        state
            .resolve_approval("not-the-secret")
            .expect("resolve")
            .is_none()
    );
    let redirect_uri = "https://chatgpt.com/connector_platform_oauth_redirect";
    let client = state
        .register_client(
            "Test Client".into(),
            vec![redirect_uri.into()],
            vec!["authorization_code".into()],
            vec!["code".into()],
        )
        .expect("register client");
    let form = |csrf: &str, password: &str| {
        format!(
            "csrf={csrf}&client_id={}&redirect_uri={redirect_uri}&response_type=code&code_challenge={RFC_CHALLENGE}&code_challenge_method=S256&decision=approve&password={password}",
            client.client_id
        )
    };
    for _ in 0..2 {
        let csrf = state.issue_csrf();
        let response = crate::routes::authorize_post(
            State(state.clone()),
            HeaderMap::new(),
            None,
            Bytes::from(form(&csrf, "not-the-secret")),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    let csrf = state.issue_csrf();
    let response = crate::routes::authorize_post(
        State(state.clone()),
        HeaderMap::new(),
        None,
        Bytes::from(form(&csrf, &secret)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .expect("redirect location");
    assert!(location.contains("code="));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn redirect_uri_and_bearer_helpers() {
    assert!(is_valid_redirect_uri(
        "https://chatgpt.com/connector_platform_oauth_redirect"
    ));
    assert!(is_valid_redirect_uri("http://localhost:8080/callback"));
    assert!(is_valid_redirect_uri("http://127.0.0.1/callback"));
    assert!(!is_valid_redirect_uri("http://example.com/callback"));
    assert!(!is_valid_redirect_uri("https://user@example.com/callback"));
    assert!(!is_valid_redirect_uri("https://example.com/callback#frag"));
    assert!(!is_valid_redirect_uri("javascript:alert(1)"));
    assert!(!is_valid_redirect_uri("https://a..b/callback"));
    assert!(!is_valid_redirect_uri("https://.example.com/callback"));
    assert!(!is_valid_redirect_uri("https://example.com../callback"));
    assert!(is_valid_redirect_uri("https://example.com./callback"));
    assert!(is_valid_redirect_uri("https://example.com:8443/callback"));
    assert_eq!(parse_bearer(Some("Bearer abc123")), Some("abc123"));
    assert_eq!(parse_bearer(Some("Basic abc")), None);
    assert_eq!(parse_bearer(None), None);
    assert!(ct_eq(b"same", b"same"));
    assert!(!ct_eq(b"same", b"diff"));
}

#[test]
fn www_authenticate_names_resource_metadata() {
    let (state, _store, dir, _secret) = test_state("challenge");
    assert_eq!(
        state.www_authenticate(),
        "Bearer resource_metadata=\"https://scv-call.example.test/.well-known/oauth-protected-resource\""
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The consent form must carry every parameter the POST handler validates:
/// submit exactly the fields the rendered page contains, plus the password.
#[tokio::test]
async fn consent_form_round_trips_its_own_hidden_fields() {
    use std::collections::HashMap;

    use axum::body::{Bytes, to_bytes};
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode, header};

    let (state, _store, dir, secret) = test_state("form-round-trip");
    let redirect_uri = "https://agent.example.com/oauth/callback";
    let client = state
        .register_client(
            "Form Client".into(),
            vec![redirect_uri.into()],
            vec!["authorization_code".into()],
            vec!["code".into()],
        )
        .expect("register client");
    let params: HashMap<String, String> = [
        ("client_id", client.client_id.as_str()),
        ("redirect_uri", redirect_uri),
        ("response_type", "code"),
        ("code_challenge", RFC_CHALLENGE),
        ("code_challenge_method", "S256"),
        ("state", "xyz"),
        ("scope", "mcp"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let page = crate::routes::authorize_get(
        State(state.clone()),
        HeaderMap::new(),
        None,
        query_arg(&params),
    )
    .await;
    assert_eq!(page.status(), StatusCode::OK);
    let html =
        String::from_utf8(to_bytes(page.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap();

    let mut form = Vec::new();
    for input in html.split("<input type=\"hidden\" ").skip(1) {
        let name = input
            .split("name=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let value = input
            .split("value=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let value = value.replace("&amp;", "&").replace("&quot;", "\"");
        form.push(format!("{name}={}", urlencode(&value)));
    }
    form.push("decision=approve".into());
    form.push(format!("password={}", urlencode(&secret)));

    let response = crate::routes::authorize_post(
        State(state.clone()),
        HeaderMap::new(),
        None,
        Bytes::from(form.join("&")),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "form fields: {form:?}"
    );
    let location = response
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        location.starts_with(redirect_uri)
            && location.contains("code=")
            && location.contains("state=xyz")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn urlencode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The authorize handler takes the raw query so it can refuse a repeated
/// parameter; tests build one from the parameter map.
fn query_arg(params: &std::collections::HashMap<String, String>) -> axum::extract::RawQuery {
    let mut pairs: Vec<String> = params
        .iter()
        .map(|(key, value)| format!("{}={}", urlencode(key), urlencode(value)))
        .collect();
    pairs.sort();
    axum::extract::RawQuery(Some(pairs.join("&")))
}

#[tokio::test]
async fn consent_page_has_one_key_input_and_korean_rejections_without_echoing_key() {
    use std::collections::HashMap;

    use axum::body::{Bytes, to_bytes};
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};

    let (state, _store, dir, secret) = test_state("consent-copy");
    let redirect_uri = "https://agent.example.com/oauth/callback";
    let client = state
        .register_client(
            "Form Client".into(),
            vec![redirect_uri.into()],
            vec!["authorization_code".into()],
            vec!["code".into()],
        )
        .expect("register client");
    let params: HashMap<String, String> = [
        ("client_id", client.client_id.as_str()),
        ("redirect_uri", redirect_uri),
        ("response_type", "code"),
        ("code_challenge", RFC_CHALLENGE),
        ("code_challenge_method", "S256"),
        ("state", "xyz"),
        ("scope", "mcp"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let page = crate::routes::authorize_get(
        State(state.clone()),
        HeaderMap::new(),
        None,
        query_arg(&params),
    )
    .await;
    assert_eq!(page.status(), StatusCode::OK);
    let html =
        String::from_utf8(to_bytes(page.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap();
    assert_eq!(html.matches(r#"type="password""#).count(), 1, "{html}");
    assert!(
        html.contains(" is requesting a connection to scv-call"),
        "{html}"
    );
    assert!(html.contains("Redirect destination: "), "{html}");
    assert!(html.contains(r#"<html lang="en">"#), "{html}");
    assert!(html.contains(">Approval key</label>"), "{html}");
    assert!(html.contains(">Approve</button>"), "{html}");
    assert!(html.contains(">Deny</button>"), "{html}");
    assert!(html.contains(r#"value="deny" formnovalidate"#), "{html}");
    assert_eq!(html.matches("formnovalidate").count(), 1, "{html}");
    let csrf = csrf_value(&html);

    let wrong_key = "wrong-key-value-should-not-be-echoed";
    let form = |csrf: &str, key: &str| {
        Bytes::from(format!(
            "csrf={csrf}&client_id={}&redirect_uri={redirect_uri}&response_type=code&code_challenge={RFC_CHALLENGE}&code_challenge_method=S256&scope=mcp&state=xyz&decision=approve&password={key}",
            client.client_id
        ))
    };
    let rejected = crate::routes::authorize_post(
        State(state.clone()),
        HeaderMap::new(),
        None,
        form(&csrf, wrong_key),
    )
    .await;
    assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
    let body = String::from_utf8(
        to_bytes(rejected.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("The approval key does not match."), "{body}");
    assert!(
        !body.contains(wrong_key),
        "response echoed the submitted key"
    );
    assert_eq!(body.matches(r#"type="password""#).count(), 1, "{body}");

    let expired = crate::routes::authorize_post(
        State(state.clone()),
        HeaderMap::new(),
        None,
        form("stale-csrf", &secret),
    )
    .await;
    assert_eq!(expired.status(), StatusCode::BAD_REQUEST);
    let body = String::from_utf8(
        to_bytes(expired.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        body.contains("The request expired. Restart the connection from your MCP client."),
        "{body}"
    );
    assert!(!body.contains(&secret), "response echoed the approval key");

    let mut unknown: HashMap<String, String> = params.clone();
    unknown.insert("client_id".into(), "dcr_unknown_client".into());
    let rejected = crate::routes::authorize_get(
        State(state.clone()),
        HeaderMap::new(),
        None,
        query_arg(&unknown),
    )
    .await;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let body = String::from_utf8(
        to_bytes(rejected.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        body.contains(
            "The client must register again. Restart the connection from your MCP client."
        ),
        "{body}"
    );

    let mut wrong_redirect: HashMap<String, String> = params;
    wrong_redirect.insert(
        "redirect_uri".into(),
        "https://other.example.com/callback".into(),
    );
    let rejected = crate::routes::authorize_get(
        State(state.clone()),
        HeaderMap::new(),
        None,
        query_arg(&wrong_redirect),
    )
    .await;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let body = String::from_utf8(
        to_bytes(rejected.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        body.contains(
            "The client must register again. Restart the connection from your MCP client."
        ),
        "{body}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn csrf_value(html: &str) -> String {
    let marker = "name=\"csrf\" value=\"";
    let start = html.find(marker).expect("csrf input") + marker.len();
    let end = html[start..].find('"').expect("csrf value end") + start;
    html[start..end].to_string()
}

#[test]
fn consent_page_redirect_authority_strips_scheme_path_and_userinfo() {
    use crate::routes::redirect_authority;
    assert_eq!(
        redirect_authority("https://chatgpt.com/connector/oauth/cb?x=1"),
        "chatgpt.com"
    );
    assert_eq!(
        redirect_authority("http://127.0.0.1:33418/callback"),
        "127.0.0.1:33418"
    );
    assert_eq!(
        redirect_authority("https://user@evil.example/cb"),
        "evil.example"
    );
}

/// A browser re-checks `form-action` on the redirect the consent POST answers
/// with, so `'self'` alone refuses the client callback (a different origin)
/// and the code never leaves the consent page. The consent page must allow the
/// registered redirect origin.
#[tokio::test]
async fn consent_page_form_action_allows_the_client_redirect_origin() {
    use std::collections::HashMap;

    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode, header};

    let (state, _store, dir, _secret) = test_state("consent-csp");
    let redirect_uri = "http://127.0.0.1:33418/callback";
    let client = state
        .register_client(
            "CSP Client".into(),
            vec![redirect_uri.into()],
            vec!["authorization_code".into()],
            vec!["code".into()],
        )
        .expect("register client");
    let params: HashMap<String, String> = [
        ("client_id", client.client_id.as_str()),
        ("redirect_uri", redirect_uri),
        ("response_type", "code"),
        ("code_challenge", RFC_CHALLENGE),
        ("code_challenge_method", "S256"),
        ("scope", "mcp"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect();

    let page = crate::routes::authorize_get(
        State(state.clone()),
        HeaderMap::new(),
        None,
        query_arg(&params),
    )
    .await;
    assert_eq!(page.status(), StatusCode::OK);
    let csp = page
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .expect("consent page CSP")
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        csp.contains("form-action 'self' http://127.0.0.1:33418;"),
        "the redirect origin must be allowed by form-action: {csp}"
    );
    assert!(
        csp.starts_with("default-src 'none'; style-src 'unsafe-inline'; "),
        "{csp}"
    );
    assert!(
        !csp.contains("/callback"),
        "form-action takes an origin, not the redirect path: {csp}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

async fn register_json_response(state: &Arc<OAuthState>, body: String) -> axum::response::Response {
    use axum::body::Bytes;
    use axum::extract::State;
    crate::routes::register_client(State(state.clone()), Bytes::from(body)).await
}

async fn response_json(response: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn token_request(
    state: &Arc<OAuthState>,
    headers: axum::http::HeaderMap,
    body: String,
) -> axum::response::Response {
    use axum::body::Bytes;
    use axum::extract::State;
    crate::routes::token(State(state.clone()), headers, Bytes::from(body)).await
}

fn basic_auth_header(client_id: &str, client_secret: &str) -> axum::http::HeaderMap {
    use axum::http::{HeaderMap, HeaderValue, header};
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    let credentials = format!("{}:{}", urlencode(client_id), urlencode(client_secret));
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Basic {}", STANDARD.encode(credentials))).unwrap(),
    );
    headers
}

fn code_exchange_form(
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
    client_secret: Option<&str>,
) -> String {
    let mut form = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&code_verifier={}&client_id={}",
        urlencode(code),
        urlencode(redirect_uri),
        urlencode(verifier),
        urlencode(client_id),
    );
    if let Some(secret) = client_secret {
        form.push_str(&format!("&client_secret={}", urlencode(secret)));
    }
    form
}

#[tokio::test]
async fn token_distinguishes_missing_and_unsupported_grant_types() {
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};

    let (state, _store, dir, _secret) = test_state("token-grant-errors");
    let client = state
        .register_client(
            "Test Client".to_string(),
            vec!["https://client.example.test/callback".to_string()],
            vec!["authorization_code".to_string()],
            vec!["code".to_string()],
        )
        .unwrap();

    for (suffix, expected) in [
        ("", "invalid_request"),
        ("&grant_type=", "invalid_request"),
        ("&grant_type=client_credentials", "unsupported_grant_type"),
    ] {
        let body = Bytes::from(format!("client_id={}{suffix}", client.client_id));
        let response = crate::routes::token(State(state.clone()), HeaderMap::new(), body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response_json(response).await["error"], expected);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn registration_rejects_raw_unicode_redirect_but_accepts_percent_encoding() {
    use axum::http::StatusCode;

    let (state, _store, dir, _secret) = test_state("unicode-callback");
    let register = |redirect: &str| {
        register_json_response(
            &state,
            serde_json::json!({"redirect_uris": [redirect]}).to_string(),
        )
    };

    let raw = register("https://client.example.test/완료").await;
    let encoded = register("https://client.example.test/%EC%99%84%EB%A3%8C").await;
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(raw.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response_json(raw).await["error"], "invalid_redirect_uri");
    assert_eq!(encoded.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn registration_rejects_duplicate_and_oversized_string_lists() {
    let (state, _store, dir, _secret) = test_state("register-lists");
    let redirect = "https://client.example.test/callback";
    let cases = [
        serde_json::json!({
            "redirect_uris": [redirect],
            "grant_types": ["authorization_code", "authorization_code"]
        }),
        serde_json::json!({
            "redirect_uris": [redirect],
            "grant_types": ["authorization_code", "refresh_token", "authorization_code"]
        }),
        serde_json::json!({
            "redirect_uris": [redirect],
            "response_types": ["code", "code"]
        }),
    ];
    for case in cases {
        let response = register_json_response(&state, case.to_string()).await;
        assert_eq!(
            response.status(),
            axum::http::StatusCode::BAD_REQUEST,
            "{case}"
        );
        let value = response_json(response).await;
        assert_eq!(value["error"], "invalid_client_metadata", "{case}");
    }
    let response = register_json_response(
        &state,
        serde_json::json!({
            "redirect_uris": [redirect],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"]
        })
        .to_string(),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::CREATED);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn registration_bounds_redirect_uris_and_total_metadata() {
    let (state, _store, dir, _secret) = test_state("register-redirects");
    let eleven: Vec<String> = (0..11)
        .map(|i| format!("https://client.example.test/cb{i}"))
        .collect();
    let response = register_json_response(
        &state,
        serde_json::json!({"redirect_uris": eleven}).to_string(),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await["error"],
        "invalid_client_metadata"
    );

    let long_uri = format!("https://client.example.test/{}", "a".repeat(2048));
    let response = register_json_response(
        &state,
        serde_json::json!({"redirect_uris": [long_uri]}).to_string(),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await["error"],
        "invalid_client_metadata"
    );

    let total: Vec<String> = (0..5)
        .map(|i| format!("https://client.example.test/{i}/{}", "b".repeat(2000)))
        .collect();
    let response = register_json_response(
        &state,
        serde_json::json!({"redirect_uris": total}).to_string(),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await["error"],
        "invalid_client_metadata"
    );

    let five: Vec<String> = (0..5)
        .map(|i| format!("https://client.example.test/cb{i}"))
        .collect();
    let response = register_json_response(
        &state,
        serde_json::json!({"redirect_uris": five}).to_string(),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::CREATED);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn registration_rejects_body_over_64_kib() {
    let (state, _store, dir, _secret) = test_state("register-body");
    let body = serde_json::json!({
        "redirect_uris": ["https://client.example.test/callback"],
        "padding": "x".repeat(70 * 1024)
    })
    .to_string();
    assert!(body.len() > 64 * 1024);
    let response = register_json_response(&state, body).await;
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await["error"],
        "invalid_client_metadata"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn oauth_register_route_enforces_64_kib_body_limit() {
    let (state, _store, dir, _secret) = test_state("register-route-body");
    let body = serde_json::json!({
        "redirect_uris": ["https://client.example.test/callback"],
        "padding": "x".repeat(70 * 1024)
    })
    .to_string();
    let request = format!(
        "POST /oauth/register HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = crate::router(state);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let raw = tokio::task::spawn_blocking(move || {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        stream
            .set_write_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let _ = stream.write_all(request.as_bytes());
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response);
        response
    })
    .await
    .unwrap();
    server.abort();
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").expect("http response");
    assert!(head.starts_with("HTTP/1.1 400"), "{head}");
    let value: serde_json::Value = serde_json::from_str(body.trim()).unwrap();
    assert_eq!(value["error"], "invalid_client_metadata");
    let _ = std::fs::remove_dir_all(&dir);
}

// RFC 6749 3.1: request parameters must not appear more than once. The
// consent POST refuses a repeated form field, but the authorize GET used to
// keep only the last value of a repeated query parameter.
#[tokio::test]
async fn oauth_authorize_route_rejects_repeated_query_parameters() {
    async fn raw_get(addr: std::net::SocketAddr, path: String) -> String {
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Write};
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            stream
                .set_write_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let request =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(request.as_bytes());
            let mut response = Vec::new();
            let _ = stream.read_to_end(&mut response);
            String::from_utf8_lossy(&response).into_owned()
        })
        .await
        .unwrap()
    }

    let (state, _store, dir, _secret) = test_state("authorize-duplicate-query");
    let redirect = "https://client.example.test/callback";
    let client = state
        .register_client(
            "Test Client".into(),
            vec![redirect.into()],
            vec!["authorization_code".into()],
            vec!["code".into()],
        )
        .expect("register client");
    let query = format!(
        "client_id={}&redirect_uri={}&response_type=code&code_challenge={RFC_CHALLENGE}&code_challenge_method=S256&scope=mcp",
        urlencode(&client.client_id),
        urlencode(redirect),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = crate::router(state);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let single = raw_get(addr, format!("/oauth/authorize?{query}")).await;
    assert!(single.starts_with("HTTP/1.1 200"), "{single}");

    let repeated = raw_get(
        addr,
        format!(
            "/oauth/authorize?{query}&client_id={}",
            urlencode(&client.client_id)
        ),
    )
    .await;
    assert!(
        repeated.starts_with("HTTP/1.1 400"),
        "a repeated query parameter must be refused, got: {repeated}"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn csrf_tokens_are_capped_and_expired_are_pruned() {
    let (state, _store, dir, _secret) = test_state("csrf-cap");
    let now = now_unix();
    {
        let mut csrf = state.csrf.lock().unwrap();
        csrf.insert("expired".to_string(), now.saturating_sub(1));
        for i in 0..1024u64 {
            csrf.insert(format!("seed-{i:04}"), now + 10 + i);
        }
    }
    state.issue_csrf();
    let csrf = state.csrf.lock().unwrap();
    assert_eq!(csrf.len(), 1024, "unconsumed CSRF tokens must be capped");
    assert!(
        !csrf.contains_key("expired"),
        "expired CSRF token survived prune"
    );
    assert!(
        !csrf.contains_key("seed-0000"),
        "oldest CSRF token must be evicted"
    );
    assert!(csrf.contains_key("seed-0001"));
    drop(csrf);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn wrong_approval_secret_returns_without_sleep_and_reissues_csrf() {
    use axum::body::{Bytes, to_bytes};
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};

    let (state, _store, dir, _secret) = test_state("no-sleep");
    let redirect = "https://client.example.test/callback";
    let client = state
        .register_client(
            "Test Client".into(),
            vec![redirect.into()],
            vec!["authorization_code".into()],
            vec!["code".into()],
        )
        .expect("register client");
    let csrf = state.issue_csrf();
    let form = format!(
        "csrf={csrf}&client_id={}&redirect_uri={redirect}&response_type=code&code_challenge={RFC_CHALLENGE}&code_challenge_method=S256&decision=approve&password=wrong",
        client.client_id
    );
    let started = std::time::Instant::now();
    let response = crate::routes::authorize_post(
        State(state.clone()),
        HeaderMap::new(),
        None,
        Bytes::from(form),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(
        elapsed < std::time::Duration::from_millis(900),
        "wrong approval slept for {elapsed:?}"
    );
    let html = String::from_utf8(
        to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let fresh = csrf_value(&html);
    assert_ne!(fresh, csrf);
    assert!(state.consume_csrf(&fresh));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn registration_rejects_control_and_bidi_client_names() {
    let (state, _store, dir, _secret) = test_state("client-name");
    let redirect = "https://client.example.test/callback";
    for bad in [
        "bad\nname",
        "bad\u{202e}name",
        "bad\u{200e}name",
        "bad\u{2066}name",
    ] {
        let body = serde_json::json!({
            "redirect_uris": [redirect],
            "client_name": bad
        })
        .to_string();
        let response = register_json_response(&state, body).await;
        assert_eq!(
            response.status(),
            axum::http::StatusCode::BAD_REQUEST,
            "{bad:?}"
        );
        let value = response_json(response).await;
        assert_eq!(value["error"], "invalid_client_metadata", "{bad:?}");
    }
    let response = register_json_response(
        &state,
        serde_json::json!({
            "redirect_uris": [redirect],
            "client_name": "정상 클라이언트"
        })
        .to_string(),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::CREATED);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn consent_page_sanitizes_bidi_in_stored_client_name() {
    use std::collections::HashMap;

    use axum::body::to_bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};

    let (state, _store, dir, _secret) = test_state("client-name-display");
    let redirect = "https://client.example.test/callback";
    let client = state
        .register_client(
            "Evil\u{202e}Name".into(),
            vec![redirect.into()],
            vec!["authorization_code".into()],
            vec!["code".into()],
        )
        .expect("register client");
    let params: HashMap<String, String> = [
        ("client_id", client.client_id.as_str()),
        ("redirect_uri", redirect),
        ("response_type", "code"),
        ("code_challenge", RFC_CHALLENGE),
        ("code_challenge_method", "S256"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let page = crate::routes::authorize_get(
        State(state.clone()),
        HeaderMap::new(),
        None,
        query_arg(&params),
    )
    .await;
    assert_eq!(page.status(), StatusCode::OK);
    let html =
        String::from_utf8(to_bytes(page.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap();
    assert!(!html.contains('\u{202e}'), "bidi char survived: {html}");
    assert!(html.contains('\u{fffd}'), "expected replacement: {html}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn registration_issues_secret_only_for_confidential_clients() {
    use axum::http::StatusCode;

    let (state, _store, dir, _secret) = test_state("register-confidential");
    let redirect = "https://client.example.test/callback";
    for method in ["client_secret_post", "client_secret_basic"] {
        let response = register_json_response(
            &state,
            serde_json::json!({
                "redirect_uris": [redirect],
                "token_endpoint_auth_method": method,
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"]
            })
            .to_string(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED, "{method}");
        let body = response_json(response).await;
        assert_eq!(body["token_endpoint_auth_method"], method);
        assert_eq!(body["client_secret_expires_at"], 0);
        let client_id = body["client_id"].as_str().expect("client_id");
        let client_secret = body["client_secret"].as_str().expect("client_secret");
        assert!(!client_secret.is_empty());
        let stored = state.get_client(client_id).unwrap().unwrap();
        assert_eq!(stored.token_endpoint_auth_method, method);
        let expected_hash = sha256_hex(client_secret);
        assert_eq!(
            stored.client_secret_hash.as_deref(),
            Some(expected_hash.as_str())
        );
    }
    let response = register_json_response(
        &state,
        serde_json::json!({ "redirect_uris": [redirect] }).to_string(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = response_json(response).await;
    assert_eq!(body["token_endpoint_auth_method"], "none");
    assert!(body.get("client_secret").is_none());
    assert!(body.get("client_secret_expires_at").is_none());
    for method in ["private_key_jwt", "client_secret_jwt", ""] {
        let response = register_json_response(
            &state,
            serde_json::json!({
                "redirect_uris": [redirect],
                "token_endpoint_auth_method": method
            })
            .to_string(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{method:?}");
        let body = response_json(response).await;
        assert_eq!(body["error"], "invalid_client_metadata", "{method:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn confidential_clients_exchange_codes_with_post_and_basic_secrets() {
    use axum::http::{HeaderMap, StatusCode};

    let (state, _store, dir, _secret) = test_state("confidential-exchange");
    let redirect = "https://client.example.test/callback";
    for method in ["client_secret_post", "client_secret_basic"] {
        let response = register_json_response(
            &state,
            serde_json::json!({
                "redirect_uris": [redirect],
                "token_endpoint_auth_method": method
            })
            .to_string(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED, "{method}");
        let body = response_json(response).await;
        let client_id = body["client_id"].as_str().unwrap().to_string();
        let client_secret = body["client_secret"].as_str().unwrap().to_string();
        for use_basic in [false, true] {
            let code = seed_code_for_client(&state, &client_id, redirect, RFC_VERIFIER);
            let form = if use_basic {
                code_exchange_form(&client_id, &code, redirect, RFC_VERIFIER, None)
            } else {
                code_exchange_form(
                    &client_id,
                    &code,
                    redirect,
                    RFC_VERIFIER,
                    Some(&client_secret),
                )
            };
            let headers = if use_basic {
                basic_auth_header(&client_id, &client_secret)
            } else {
                HeaderMap::new()
            };
            let response = token_request(&state, headers, form).await;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{method} use_basic={use_basic}"
            );
            let token = response_json(response).await;
            assert!(token["access_token"].as_str().is_some());
            assert_eq!(token["token_type"], "Bearer");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn confidential_clients_reject_missing_wrong_or_mismatched_secrets() {
    use axum::http::{HeaderMap, StatusCode, header};

    let (state, _store, dir, _secret) = test_state("confidential-reject");
    let redirect = "https://client.example.test/callback";
    let registration = serde_json::json!({
        "redirect_uris": [redirect],
        "token_endpoint_auth_method": "client_secret_post"
    })
    .to_string();
    let response = register_json_response(&state, registration.clone()).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = response_json(response).await;
    let client_id = body["client_id"].as_str().unwrap().to_string();
    let client_secret = body["client_secret"].as_str().unwrap().to_string();
    let response = register_json_response(&state, registration).await;
    let other_id = response_json(response).await["client_id"]
        .as_str()
        .unwrap()
        .to_string();

    let code = seed_code_for_client(&state, &client_id, redirect, RFC_VERIFIER);
    let wrong = code_exchange_form(
        &client_id,
        &code,
        redirect,
        RFC_VERIFIER,
        Some("wrong-secret"),
    );
    let response = token_request(&state, HeaderMap::new(), wrong).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response_json(response).await["error"], "invalid_client");

    let missing = code_exchange_form(&client_id, &code, redirect, RFC_VERIFIER, None);
    let response = token_request(&state, HeaderMap::new(), missing).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response_json(response).await["error"], "invalid_client");

    let code = seed_code_for_client(&state, &client_id, redirect, RFC_VERIFIER);
    let basic_wrong = code_exchange_form(&client_id, &code, redirect, RFC_VERIFIER, None);
    let response = token_request(
        &state,
        basic_auth_header(&client_id, "wrong-secret"),
        basic_wrong,
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok()),
        Some("Basic")
    );
    assert_eq!(response_json(response).await["error"], "invalid_client");

    let code = seed_code_for_client(&state, &other_id, redirect, RFC_VERIFIER);
    let mismatched = code_exchange_form(&other_id, &code, redirect, RFC_VERIFIER, None);
    let response = token_request(
        &state,
        basic_auth_header(&client_id, &client_secret),
        mismatched,
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response_json(response).await["error"], "invalid_client");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn public_client_token_flow_stays_unchanged() {
    use axum::http::{HeaderMap, StatusCode};

    let (state, _store, dir, _secret) = test_state("public-token");
    let redirect = "https://client.example.test/callback";
    let response = register_json_response(
        &state,
        serde_json::json!({ "redirect_uris": [redirect] }).to_string(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = response_json(response).await;
    let client_id = body["client_id"].as_str().unwrap().to_string();

    let code = seed_code_for_client(&state, &client_id, redirect, RFC_VERIFIER);
    let with_secret = code_exchange_form(
        &client_id,
        &code,
        redirect,
        RFC_VERIFIER,
        Some("not-supported"),
    );
    let response = token_request(&state, HeaderMap::new(), with_secret).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response_json(response).await["error"], "invalid_request");

    let with_header = code_exchange_form(&client_id, &code, redirect, RFC_VERIFIER, None);
    let response = token_request(
        &state,
        basic_auth_header(&client_id, "not-supported"),
        with_header,
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response_json(response).await["error"], "invalid_request");

    let plain = code_exchange_form(&client_id, &code, redirect, RFC_VERIFIER, None);
    let response = token_request(&state, HeaderMap::new(), plain).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response_json(response).await["access_token"]
            .as_str()
            .is_some()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn legacy_client_record_without_secret_hash_loads() {
    use crate::store::ClientRecord;

    let old = serde_json::json!({
        "client_id": "legacy",
        "client_name": "Legacy Client",
        "redirect_uris": ["https://client.example.test/callback"],
        "grant_types": ["authorization_code"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
        "issued_at": 1,
        "ever_issued_tokens": false
    });
    let record: ClientRecord = serde_json::from_value(old).unwrap();
    assert_eq!(record.token_endpoint_auth_method, "none");
    assert!(record.client_secret_hash.is_none());
}

#[tokio::test]
async fn unknown_client_via_basic_header_gets_401_with_challenge() {
    use axum::http::{HeaderMap, StatusCode, header};

    let (state, _store, dir, _secret) = test_state("basic-unknown-client");
    let form = "grant_type=authorization_code&code=x&redirect_uri=https%3A%2F%2Fclient.example.test%2Fcallback&code_verifier=y".to_string();
    let response = token_request(
        &state,
        basic_auth_header("dcr_unknown", "secret"),
        form.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok()),
        Some("Basic")
    );
    assert_eq!(response_json(response).await["error"], "invalid_client");

    let with_form_id = format!("{form}&client_id=dcr_unknown");
    let response = token_request(
        &state,
        basic_auth_header("dcr_unknown", "secret"),
        with_form_id.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response_json(response).await["error"], "invalid_client");

    // Without a header an unknown client stays 400.
    let response = token_request(&state, HeaderMap::new(), with_form_id).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response_json(response).await["error"], "invalid_client");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn confidential_basic_only_exchange_and_refresh_require_secret() {
    use axum::http::{HeaderMap, StatusCode};

    let (state, _store, dir, _secret) = test_state("confidential-basic-refresh");
    let redirect = "https://client.example.test/callback";
    let response = register_json_response(
        &state,
        serde_json::json!({
            "redirect_uris": [redirect],
            "token_endpoint_auth_method": "client_secret_basic"
        })
        .to_string(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = response_json(response).await;
    let client_id = body["client_id"].as_str().unwrap().to_string();
    let client_secret = body["client_secret"].as_str().unwrap().to_string();

    let code = seed_code_for_client(&state, &client_id, redirect, RFC_VERIFIER);
    let form = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&code_verifier={}",
        urlencode(&code),
        urlencode(redirect),
        urlencode(RFC_VERIFIER),
    );
    let response = token_request(&state, basic_auth_header(&client_id, &client_secret), form).await;
    assert_eq!(response.status(), StatusCode::OK);
    let tokens = response_json(response).await;
    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();
    let refresh_form = format!(
        "grant_type=refresh_token&refresh_token={}",
        urlencode(&refresh)
    );

    let response = token_request(
        &state,
        HeaderMap::new(),
        format!("{refresh_form}&client_id={}", urlencode(&client_id)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = token_request(
        &state,
        basic_auth_header(&client_id, "wrong"),
        refresh_form.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = token_request(
        &state,
        basic_auth_header(&client_id, &client_secret),
        refresh_form,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response_json(response).await["access_token"]
            .as_str()
            .is_some()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn confidential_client_secret_survives_old_binary_oauth_rewrite() {
    use std::os::unix::fs::PermissionsExt;

    use axum::http::{HeaderMap, StatusCode};

    let (state, store, dir, _secret) = test_state("secret-downgrade");
    let redirect = "https://client.example.test/callback";
    let response = register_json_response(
        &state,
        serde_json::json!({
            "redirect_uris": [redirect],
            "token_endpoint_auth_method": "client_secret_post"
        })
        .to_string(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = response_json(response).await;
    let client_id = body["client_id"].as_str().unwrap().to_string();
    let client_secret = body["client_secret"].as_str().unwrap().to_string();

    let oauth_path = dir.join(crate::store::OAUTH_FILE);
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&oauth_path).unwrap()).unwrap();
    let client_object = value
        .get_mut("clients")
        .and_then(serde_json::Value::as_object_mut)
        .unwrap()
        .get_mut(&client_id)
        .unwrap()
        .as_object_mut()
        .unwrap();
    assert!(
        client_object.remove("client_secret_hash").is_none(),
        "hash must not be stored in oauth.json"
    );
    std::fs::write(&oauth_path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

    let state = OAuthState::open(OAuthConfig {
        public_base_url: "https://scv-call.example.test/".to_string(),
        store,
    })
    .unwrap();
    let code = seed_code_for_client(&state, &client_id, redirect, RFC_VERIFIER);
    let missing = code_exchange_form(&client_id, &code, redirect, RFC_VERIFIER, None);
    let response = token_request(&state, HeaderMap::new(), missing).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response_json(response).await["error"], "invalid_client");

    let with_secret = code_exchange_form(
        &client_id,
        &code,
        redirect,
        RFC_VERIFIER,
        Some(&client_secret),
    );
    let response = token_request(&state, HeaderMap::new(), with_secret).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response_json(response).await["access_token"]
            .as_str()
            .is_some()
    );
    let secrets_path = dir.join(crate::store::CLIENT_SECRETS_FILE);
    let mode = std::fs::metadata(&secrets_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn legacy_in_record_secret_hash_authenticates_and_migrates() {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    use axum::http::{HeaderMap, StatusCode};

    let (state, store, dir, _secret) = test_state("secret-migrate");
    let redirect = "https://client.example.test/callback";
    let client_id = "dcr_legacy_confidential";
    let client_secret = "legacy-client-secret-value";
    let expected_hash = sha256_hex(client_secret);

    let challenge = pkce_s256(RFC_VERIFIER);
    let code = state
        .issue_code(NewCode {
            assistant: "dots",
            secret_generation: state.store.assistant_secret_generation("dots").unwrap(),
            client_id,
            redirect_uri: redirect,
            code_challenge: &challenge,
            scope: DEFAULT_SCOPE,
            resource: &state.resource,
        })
        .unwrap();

    let oauth_path = dir.join(crate::store::OAUTH_FILE);
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&oauth_path).unwrap()).unwrap();
    value
        .get_mut("clients")
        .and_then(serde_json::Value::as_object_mut)
        .unwrap()
        .insert(
            client_id.to_string(),
            serde_json::json!({
                "client_id": client_id,
                "client_name": "Legacy Confidential",
                "redirect_uris": [redirect],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "client_secret_post",
                "client_secret_hash": expected_hash.clone(),
                "issued_at": 1,
                "ever_issued_tokens": false
            }),
        );
    std::fs::write(&oauth_path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
    let secrets_path = dir.join(crate::store::CLIENT_SECRETS_FILE);
    let _ = std::fs::remove_file(&secrets_path);

    let state = OAuthState::open(OAuthConfig {
        public_base_url: "https://scv-call.example.test/".to_string(),
        store,
    })
    .unwrap();
    assert_eq!(
        state
            .get_client(client_id)
            .unwrap()
            .unwrap()
            .client_secret_hash
            .as_deref(),
        Some(expected_hash.as_str())
    );

    let wrong = code_exchange_form(client_id, &code, redirect, RFC_VERIFIER, Some("wrong"));
    let response = token_request(&state, HeaderMap::new(), wrong).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let ok = code_exchange_form(
        client_id,
        &code,
        redirect,
        RFC_VERIFIER,
        Some(client_secret),
    );
    let response = token_request(&state, HeaderMap::new(), ok).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response_json(response).await["access_token"]
            .as_str()
            .is_some()
    );

    let value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&oauth_path).unwrap()).unwrap();
    let migrated = value
        .get("clients")
        .and_then(serde_json::Value::as_object)
        .and_then(|clients| clients.get(client_id))
        .unwrap();
    assert!(migrated.get("client_secret_hash").is_none());
    let secrets: BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(&secrets_path).unwrap()).unwrap();
    assert_eq!(
        secrets.get(client_id).map(String::as_str),
        Some(expected_hash.as_str())
    );
    let mode = std::fs::metadata(&secrets_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    let code = seed_code_for_client(&state, client_id, redirect, RFC_VERIFIER);
    let missing = code_exchange_form(client_id, &code, redirect, RFC_VERIFIER, None);
    let response = token_request(&state, HeaderMap::new(), missing).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let code = seed_code_for_client(&state, client_id, redirect, RFC_VERIFIER);
    let ok = code_exchange_form(
        client_id,
        &code,
        redirect,
        RFC_VERIFIER,
        Some(client_secret),
    );
    let response = token_request(&state, HeaderMap::new(), ok).await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn higher_oauth_state_version_is_not_overwritten() {
    use axum::http::StatusCode;

    let (_state, store, dir, _secret) = test_state("version-gate");
    let oauth_path = dir.join(crate::store::OAUTH_FILE);
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&oauth_path).unwrap()).unwrap();
    let object = value.as_object_mut().unwrap();
    object.insert("version".to_string(), serde_json::json!(2));
    object.insert(
        "future_field".to_string(),
        serde_json::json!({ "kept": true }),
    );
    std::fs::write(&oauth_path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
    let before = std::fs::read(&oauth_path).unwrap();

    let state = OAuthState::open(OAuthConfig {
        public_base_url: "https://scv-call.example.test/".to_string(),
        store,
    })
    .unwrap();
    let response = register_json_response(
        &state,
        serde_json::json!({ "redirect_uris": ["https://client.example.test/callback"] })
            .to_string(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response_json(response).await["error"], "server_error");
    assert!(state.file.update(|_| Ok(())).is_err());
    // CSRF tokens are memory-only, so issuing one must not touch the
    // newer-version file either.
    let _ = state.issue_csrf();
    assert_eq!(std::fs::read(&oauth_path).unwrap(), before);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn removed_client_and_orphan_secret_entries_are_dropped() {
    use std::collections::BTreeMap;

    let (state, _store, dir, _secret) = test_state("secret-prune");
    let (client, client_secret) = state
        .register_client_with_auth_method(
            "Confidential".to_string(),
            vec!["https://client.example.test/callback".to_string()],
            vec!["authorization_code".to_string()],
            vec!["code".to_string()],
            "client_secret_post".to_string(),
        )
        .unwrap();
    let client_id = client.client_id.clone();
    let expected_hash = sha256_hex(client_secret.as_deref().unwrap());
    let secrets_path = dir.join(crate::store::CLIENT_SECRETS_FILE);
    let mut secrets: BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(&secrets_path).unwrap()).unwrap();
    assert_eq!(
        secrets.get(&client_id).map(String::as_str),
        Some(expected_hash.as_str())
    );
    secrets.insert("orphan".to_string(), "deadbeef".to_string());
    std::fs::write(&secrets_path, serde_json::to_vec(&secrets).unwrap()).unwrap();
    assert!(state.get_client("orphan").unwrap().is_none());
    state
        .file
        .update(|data| {
            data.clients.remove(&client_id);
            Ok(())
        })
        .unwrap();
    let secrets: BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(&secrets_path).unwrap()).unwrap();
    assert!(!secrets.contains_key(&client_id));
    assert!(!secrets.contains_key("orphan"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn registered_grant_types_are_enforced_at_exchange() {
    let (state, _store, dir, _secret) = test_state("grant-enforcement");
    let redirect = "https://client.example.test/callback";
    // Refresh-only client must not exchange an authorization code.
    let refresh_only = state
        .register_client(
            "Refresh Only".to_string(),
            vec![redirect.to_string()],
            vec!["refresh_token".to_string()],
            vec!["code".to_string()],
        )
        .unwrap();
    let code = seed_code_for_client(&state, &refresh_only.client_id, redirect, RFC_VERIFIER);
    assert_eq!(
        state
            .exchange_authorization_code(
                &refresh_only.client_id,
                &code,
                redirect,
                RFC_VERIFIER,
                None
            )
            .unwrap_err(),
        OAuthError::UnauthorizedClient
    );
    // Code-only client exchanges, but its refresh token must not rotate,
    // and the refused attempt must not burn or revoke the family.
    let code_only = state
        .register_client(
            "Code Only".to_string(),
            vec![redirect.to_string()],
            vec!["authorization_code".to_string()],
            vec!["code".to_string()],
        )
        .unwrap();
    let code = seed_code_for_client(&state, &code_only.client_id, redirect, RFC_VERIFIER);
    let pair = state
        .exchange_authorization_code(&code_only.client_id, &code, redirect, RFC_VERIFIER, None)
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            state
                .exchange_refresh_token(&code_only.client_id, &pair.refresh_token, None)
                .unwrap_err(),
            OAuthError::UnauthorizedClient
        );
    }
    let header = format!("Bearer {}", pair.access_token);
    assert!(state.validate_bearer(Some(&header)).unwrap().is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn authorize_get_reports_client_store_read_failure_as_server_error() {
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use std::collections::HashMap;

    let (state, _store, dir, _) = test_state("authorize-store-error");
    let redirect = "https://client.example.test/callback";
    let (client_id, _) = seed_client_and_code(&state, redirect, RFC_VERIFIER);
    let params = HashMap::from([
        ("client_id".to_string(), client_id),
        ("redirect_uri".to_string(), redirect.to_string()),
        ("response_type".to_string(), "code".to_string()),
        ("code_challenge".to_string(), RFC_CHALLENGE.to_string()),
        ("code_challenge_method".to_string(), "S256".to_string()),
    ]);
    let get = || {
        crate::routes::authorize_get(
            State(state.clone()),
            HeaderMap::new(),
            None,
            query_arg(&params),
        )
    };
    assert_eq!(get().await.status(), StatusCode::OK);
    std::fs::write(dir.join(crate::store::OAUTH_FILE), "{not json").unwrap();
    let status = get().await.status();
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn authorize_rejects_unregistered_grant_scope_and_oversized_state() {
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use std::collections::HashMap;

    let (state, _store, dir, _secret) = test_state("authorize-validation");
    let redirect = "https://client.example.test/callback";
    let (client_id, _code) = seed_client_and_code(&state, redirect, RFC_VERIFIER);
    let params = |client_id: &str, scope: &str, oauth_state: &str| {
        query_arg(&HashMap::from([
            ("client_id".to_string(), client_id.to_string()),
            ("redirect_uri".to_string(), redirect.to_string()),
            ("response_type".to_string(), "code".to_string()),
            ("code_challenge".to_string(), RFC_CHALLENGE.to_string()),
            ("code_challenge_method".to_string(), "S256".to_string()),
            ("scope".to_string(), scope.to_string()),
            ("state".to_string(), oauth_state.to_string()),
        ]))
    };
    let get =
        |query| crate::routes::authorize_get(State(state.clone()), HeaderMap::new(), None, query);
    assert_eq!(
        get(params(&client_id, "mcp", "ok")).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        get(params(&client_id, "admin", "ok")).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get(params(&client_id, "mcp", &"s".repeat(2049)))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let refresh_only = state
        .register_client(
            "Refresh Only".to_string(),
            vec![redirect.to_string()],
            vec!["refresh_token".to_string()],
            vec!["code".to_string()],
        )
        .unwrap();
    assert_eq!(
        get(params(&refresh_only.client_id, "mcp", "ok"))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bearer_without_mcp_scope_is_rejected() {
    let (state, _store, dir, _secret) = test_state("bearer-scope");
    let mut data = OAuthData {
        version: 1,
        ..OAuthData::default()
    };
    for (raw, scope) in [("scoped-out", "other"), ("scoped-in", "other mcp")] {
        data.access_tokens.insert(
            sha256_hex(raw),
            AccessTokenRecord {
                assistant: "dots".to_string(),
                secret_generation: state.store.assistant_secret_generation("dots").unwrap(),
                client_id: "dcr_test".to_string(),
                scope: scope.to_string(),
                family: "fam_test".to_string(),
                resource: state.resource.clone(),
                expires_at: now_unix() + 600,
            },
        );
    }
    std::fs::write(
        dir.join("oauth.json"),
        serde_json::to_vec(&data).expect("serialize state"),
    )
    .expect("write state file");
    assert!(
        state
            .validate_bearer(Some("Bearer scoped-out"))
            .unwrap()
            .is_none()
    );
    assert!(
        state
            .validate_bearer(Some("Bearer scoped-in"))
            .unwrap()
            .is_some()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn refresh_reuse_revokes_family_even_for_wrong_client() {
    let (state, _store, dir, _secret) = test_state("refresh-reuse-wrong-client");
    let redirect = "https://client.example.test/callback";
    let (client_id, code) = seed_client_and_code(&state, redirect, RFC_VERIFIER);
    let first = state
        .exchange_authorization_code(&client_id, &code, redirect, RFC_VERIFIER, None)
        .unwrap();
    let second = state
        .exchange_refresh_token(&client_id, &first.refresh_token, None)
        .unwrap();
    // Replay of the spent token under a wrong client_id still revokes.
    assert!(
        state
            .exchange_refresh_token("someone-else", &first.refresh_token, None)
            .is_err()
    );
    assert!(
        state
            .exchange_refresh_token(&client_id, &second.refresh_token, None)
            .is_err()
    );
    let header = format!("Bearer {}", second.access_token);
    assert!(state.validate_bearer(Some(&header)).unwrap().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn csrf_eviction_never_drops_the_just_issued_token() {
    use std::collections::BTreeMap;

    use crate::{MAX_CSRF_TOKENS, insert_csrf};

    let mut csrf = BTreeMap::new();
    for i in 0..MAX_CSRF_TOKENS {
        csrf.insert(format!("z{i:05}"), 1000);
    }
    // Hash sorts before every existing entry and shares their expiry:
    // evict-after-insert by earliest expiry would drop this token itself.
    insert_csrf(&mut csrf, "a-new".to_string(), 1000);
    assert_eq!(csrf.len(), MAX_CSRF_TOKENS);
    assert!(csrf.contains_key("a-new"));
}

#[test]
fn refresh_rotation_bounds_family_token_records() {
    use crate::{MAX_ACCESS_TOKENS_PER_FAMILY, MAX_USED_REFRESH_TOKENS_PER_FAMILY};

    let (state, _store, dir, _secret) = test_state("family-cap");
    let redirect = "https://client.example.test/callback";
    let (client_id, code) = seed_client_and_code(&state, redirect, RFC_VERIFIER);
    let mut pair = state
        .exchange_authorization_code(&client_id, &code, redirect, RFC_VERIFIER, None)
        .unwrap();
    for _ in 0..(MAX_USED_REFRESH_TOKENS_PER_FAMILY + 16) {
        pair = state
            .exchange_refresh_token(&client_id, &pair.refresh_token, None)
            .unwrap();
    }
    state
        .file
        .read(|data| {
            assert!(data.access_tokens.len() <= MAX_ACCESS_TOKENS_PER_FAMILY);
            assert!(data.refresh_tokens.len() <= MAX_USED_REFRESH_TOKENS_PER_FAMILY + 1);
            Ok(())
        })
        .unwrap();
    let header = format!("Bearer {}", pair.access_token);
    assert!(state.validate_bearer(Some(&header)).unwrap().is_some());
    state
        .exchange_refresh_token(&client_id, &pair.refresh_token, None)
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn issue_code_bounds_pending_codes() {
    use crate::MAX_AUTHORIZATION_CODES;
    use crate::store::CodeRecord;

    let (state, _store, dir, _secret) = test_state("code-cap");
    let redirect = "https://client.example.test/callback";
    let (client_id, _code) = seed_client_and_code(&state, redirect, RFC_VERIFIER);
    let challenge = pkce_s256(RFC_VERIFIER);
    state
        .file
        .update(|data| {
            for i in 0..MAX_AUTHORIZATION_CODES {
                data.codes.insert(
                    format!("dummy-{i}"),
                    CodeRecord {
                        assistant: "dots".to_string(),
                        secret_generation: 0,
                        client_id: client_id.clone(),
                        redirect_uri: redirect.to_string(),
                        code_challenge: challenge.clone(),
                        scope: DEFAULT_SCOPE.to_string(),
                        resource: state.resource.clone(),
                        expires_at: now_unix() + 600,
                    },
                );
            }
            Ok(())
        })
        .unwrap();
    let code = seed_code_for_client(&state, &client_id, redirect, RFC_VERIFIER);
    state
        .file
        .read(|data| {
            assert!(data.codes.len() <= MAX_AUTHORIZATION_CODES);
            Ok(())
        })
        .unwrap();
    state
        .exchange_authorization_code(&client_id, &code, redirect, RFC_VERIFIER, None)
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn loopback_redirect_uris_cover_ipv6_and_127_range() {
    assert!(is_valid_redirect_uri("http://[::1]:8080/callback"));
    assert!(is_valid_redirect_uri("http://127.0.0.2:8080/callback"));
    assert!(!is_valid_redirect_uri("http://[::2]/callback"));
    assert!(!is_valid_redirect_uri("https://[:::]/callback"));
    assert!(!is_valid_redirect_uri("https://[12345::]/callback"));
}

#[test]
fn update_stamps_current_oauth_data_version() {
    let (state, _store, dir, _secret) = test_state("version-stamp");
    std::fs::write(dir.join("oauth.json"), br#"{"version":0}"#).unwrap();
    state.file.update(|_| Ok(())).unwrap();
    let data: OAuthData =
        serde_json::from_slice(&std::fs::read(dir.join("oauth.json")).unwrap()).unwrap();
    assert_eq!(data.version, crate::store::OAUTH_DATA_VERSION);
    let _ = std::fs::remove_dir_all(&dir);
}
