//! Regression tests for issue #76 item 2: consent CSRF tokens are
//! memory-only, so unauthenticated authorize requests and failed consent
//! POSTs must not rewrite (and fsync) `oauth.json`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use scv_call_core::FileStore;

use crate::{OAuthConfig, OAuthState, random_token};

const RFC_CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
const REDIRECT: &str = "https://client.example.test/callback";

fn setup(tag: &str) -> (Arc<OAuthState>, PathBuf, String) {
    let dir = std::env::temp_dir().join(format!(
        "scv-call-oauth-csrf-{tag}-{}-{}",
        std::process::id(),
        random_token("", 6)
    ));
    let store = Arc::new(FileStore::open(&dir).expect("open file store"));
    store
        .register_assistant("dots", scv_call_core::WakeMode::McpEvents)
        .expect("register assistant");
    let state = OAuthState::open(OAuthConfig {
        public_base_url: "https://scv-call.example.test/".to_string(),
        store,
    })
    .expect("open oauth state");
    let client = state
        .register_client(
            "Test Client".into(),
            vec![REDIRECT.into()],
            vec!["authorization_code".into()],
            vec!["code".into()],
        )
        .expect("register client");
    (state, dir, client.client_id)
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

fn persisted(dir: &Path) -> (Vec<u8>, Vec<u8>) {
    (
        std::fs::read(dir.join("oauth.json")).unwrap(),
        std::fs::read(dir.join("oauth_client_secrets.json")).unwrap_or_default(),
    )
}

fn csrf_value(html: &str) -> String {
    let marker = "name=\"csrf\" value=\"";
    let start = html.find(marker).expect("csrf input") + marker.len();
    let end = html[start..].find('"').expect("csrf value end") + start;
    html[start..end].to_string()
}

#[tokio::test]
async fn authorize_and_failed_consent_do_not_write_oauth_state() {
    use axum::body::{Bytes, to_bytes};
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};

    let (state, dir, client_id) = setup("no-write");
    let before = persisted(&dir);
    let params: HashMap<String, String> = [
        ("client_id", client_id.as_str()),
        ("redirect_uri", REDIRECT),
        ("response_type", "code"),
        ("code_challenge", RFC_CHALLENGE),
        ("code_challenge_method", "S256"),
        ("scope", "mcp"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();

    // Unauthenticated GET issues a consent CSRF token.
    let raw = params
        .iter()
        .map(|(key, value)| format!("{key}={}", urlencode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let page = crate::routes::authorize_get(
        State(state.clone()),
        HeaderMap::new(),
        None,
        axum::extract::RawQuery(Some(raw)),
    )
    .await;
    assert_eq!(page.status(), StatusCode::OK);
    let html =
        String::from_utf8(to_bytes(page.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap();
    let csrf = csrf_value(&html);
    assert_eq!(persisted(&dir), before, "authorize GET wrote oauth state");

    let form = |csrf: &str, key: &str| {
        Bytes::from(format!(
            "csrf={csrf}&client_id={client_id}&redirect_uri={REDIRECT}&response_type=code&code_challenge={RFC_CHALLENGE}&code_challenge_method=S256&scope=mcp&decision=approve&password={key}"
        ))
    };

    // Failed consent (wrong approval key) consumes and reissues a token.
    let rejected = crate::routes::authorize_post(
        State(state.clone()),
        HeaderMap::new(),
        None,
        form(&csrf, "not-the-secret"),
    )
    .await;
    assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        persisted(&dir),
        before,
        "failed consent POST wrote oauth state"
    );

    // Stale CSRF token also reissues a fresh one.
    let stale = crate::routes::authorize_post(
        State(state.clone()),
        HeaderMap::new(),
        None,
        form("stale-csrf", "not-the-secret"),
    )
    .await;
    assert_eq!(stale.status(), StatusCode::BAD_REQUEST);
    assert_eq!(persisted(&dir), before, "stale CSRF POST wrote oauth state");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn legacy_persisted_csrf_field_is_dropped_on_rewrite() {
    let (state, dir, _client_id) = setup("legacy");
    std::fs::write(
        dir.join("oauth.json"),
        br#"{"version":1,"csrf":{"deadbeef":{"expires_at":9999999999}}}"#,
    )
    .unwrap();
    state.file.update(|_| Ok(())).unwrap();
    let text = std::fs::read_to_string(dir.join("oauth.json")).unwrap();
    assert!(
        !text.contains("\"csrf\""),
        "legacy csrf field survived rewrite: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
