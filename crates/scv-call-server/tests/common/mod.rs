//! Shared helpers for the scv-call-server HTTP integration tests.
//!
//! Every test boots a real server with `scv_call_server::router` on a
//! `127.0.0.1:0` listener and drives it with an HTTP client, following the
//! same OAuth 2.0 flow as external clients: dynamic client registration,
//! approval-secret authorize, and PKCE token exchange.

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use scv_call_app::App;
use scv_call_core::{CheckDef, FileStore, NewTask, Task, TaskKind, WakeMode};
use scv_call_oauth::{OAuthConfig, OAuthState};
use serde_json::{Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// RFC 7636 appendix B verifier; its S256 challenge is [`PKCE_CHALLENGE`].
pub const PKCE_VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
/// S256 challenge for [`PKCE_VERIFIER`].
pub const PKCE_CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
/// Redirect URI registered for every test client (https is accepted).
pub const REDIRECT_URI: &str = "https://client.example.test/callback";
/// Protected resource implied by the test `public_base_url` below.
pub const RESOURCE: &str = "https://example.com/mcp";

/// A running test server plus the handles tests need to set up fixtures.
pub struct TestServer {
    pub store: Arc<FileStore>,
    pub app: App,
    pub base_url: String,
    pub state_dir: PathBuf,
}

impl TestServer {
    /// Open a fresh store, mount `scv_call_server::router`, and serve it on a
    /// loopback listener inside a background tokio task.
    pub async fn start() -> Self {
        Self::start_with_public_base_url("https://example.com").await
    }

    /// Same as [`Self::start`], with a caller-chosen `public_base_url`.
    #[allow(dead_code)]
    pub async fn start_with_public_base_url(public_base_url: &str) -> Self {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("scv-call-server-it-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create state dir");
        let store = Arc::new(FileStore::open(&dir).expect("open file store"));
        let oauth = OAuthState::open(OAuthConfig {
            public_base_url: public_base_url.into(),
            store: store.clone(),
        })
        .expect("open oauth state");
        let app = App::new(store.clone());
        // Serve this same App so test hooks set on `server.app` reach the
        // server (otherwise e.g. a program override silently runs the real
        // agent binary).
        let router = scv_call_server::router_with_app(store.clone(), oauth, app.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve test app");
        });
        Self {
            store,
            app,
            base_url: format!("http://{addr}"),
            state_dir: dir,
        }
    }

    /// HTTP client that surfaces authorize redirects instead of following them.
    pub fn http_client() -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build http client")
    }

    /// Register a Poll-mode assistant; returns its approval secret.
    pub fn register(&self, id: &str) -> String {
        self.store
            .register_assistant(id, WakeMode::Poll)
            .expect("register assistant")
    }

    /// Create a `git init` workspace directory owned by this server's state dir.
    pub fn workspace(&self, label: &str) -> PathBuf {
        let ws = self.state_dir.join(format!("ws-{label}"));
        std::fs::create_dir_all(&ws).expect("create workspace");
        let status = std::process::Command::new("git")
            .arg("init")
            .arg("--quiet")
            .arg(&ws)
            .status()
            .expect("run git init");
        assert!(status.success(), "git init failed");
        ws
    }

    /// Create a task through the public `App` API (Poll mode wakes without
    /// side effects, so the task stays claimable).
    pub async fn create_task(&self, assistant: &str, kind: TaskKind, workspace: PathBuf) -> Task {
        let (task, _) = self
            .app
            .create_task(NewTask {
                assistant: assistant.to_string(),
                kind,
                workspace,
                instructions: "do the thing".into(),
            })
            .await
            .expect("create task");
        task
    }

    /// Create an Edit task.
    #[allow(dead_code)]
    pub async fn create_edit_task(&self, assistant: &str, workspace: PathBuf) -> Task {
        self.create_task(assistant, TaskKind::Edit, workspace).await
    }

    /// Register a named check for a workspace via `FileStore::set_check`.
    #[allow(dead_code)]
    pub fn set_check(&self, workspace: &std::path::Path, name: &str, argv: &[&str]) {
        self.store
            .set_check(
                workspace,
                CheckDef {
                    name: name.to_string(),
                    argv: argv.iter().map(|arg| arg.to_string()).collect(),
                    timeout_secs: 60,
                    env_pass: Vec::new(),
                },
            )
            .expect("set check");
    }

    pub fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.state_dir);
    }
}

/// Run the real HTTP OAuth flow and return a bearer access token:
/// `POST /oauth/register`, `GET /oauth/authorize` (scrape the `csrf` field),
/// `POST /oauth/authorize` with the approval secret and `decision=approve`,
/// then the PKCE `authorization_code` grant at `POST /oauth/token`.
pub async fn fetch_token(
    client: &reqwest::Client,
    base_url: &str,
    approval_secret: &str,
) -> String {
    let registration: Value = client
        .post(format!("{base_url}/oauth/register"))
        .json(&json!({
            "redirect_uris": [REDIRECT_URI],
            "client_name": "scv-call-server-tests",
            "token_endpoint_auth_method": "none",
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
        }))
        .send()
        .await
        .expect("register client")
        .json()
        .await
        .expect("registration body");
    let client_id = registration["client_id"]
        .as_str()
        .expect("registration client_id")
        .to_string();

    let authorize_url = format!("{base_url}/oauth/authorize");
    let page = client
        .get(&authorize_url)
        .query(&[
            ("client_id", client_id.as_str()),
            ("redirect_uri", REDIRECT_URI),
            ("response_type", "code"),
            ("code_challenge", PKCE_CHALLENGE),
            ("code_challenge_method", "S256"),
            ("resource", RESOURCE),
            ("state", "test-state"),
        ])
        .send()
        .await
        .expect("authorize page")
        .text()
        .await
        .expect("authorize body");
    let csrf = csrf_token(&page);

    let approval = client
        .post(&authorize_url)
        .form(&[
            ("csrf", csrf.as_str()),
            ("client_id", client_id.as_str()),
            ("redirect_uri", REDIRECT_URI),
            ("response_type", "code"),
            ("code_challenge", PKCE_CHALLENGE),
            ("code_challenge_method", "S256"),
            ("resource", RESOURCE),
            ("scope", "mcp"),
            ("state", "test-state"),
            ("password", approval_secret),
            ("decision", "approve"),
        ])
        .send()
        .await
        .expect("authorize approval");
    assert_eq!(
        approval.status(),
        reqwest::StatusCode::FOUND,
        "approval must redirect"
    );
    let location = approval.headers()[reqwest::header::LOCATION]
        .to_str()
        .expect("redirect location")
        .to_string();
    assert_eq!(
        query_param(&location, "state").as_deref(),
        Some("test-state"),
        "redirect keeps state"
    );
    let code = query_param(&location, "code").expect("redirect code");

    let token: Value = client
        .post(format!("{base_url}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id.as_str()),
            ("code", code.as_str()),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", PKCE_VERIFIER),
            ("resource", RESOURCE),
        ])
        .send()
        .await
        .expect("token exchange")
        .json()
        .await
        .expect("token body");
    token["access_token"]
        .as_str()
        .expect("access token")
        .to_string()
}

/// Send one JSON-RPC message to `/mcp` and return the decoded reply.
pub async fn mcp(
    client: &reqwest::Client,
    base_url: &str,
    bearer: &str,
    id: i64,
    method: &str,
    params: Value,
) -> Value {
    client
        .post(format!("{base_url}/mcp"))
        .bearer_auth(bearer)
        .json(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
        .send()
        .await
        .expect("mcp request")
        .json()
        .await
        .expect("mcp reply")
}

/// Call one MCP tool and split the tool envelope into
/// `(is_error, text payload)`.
pub async fn tool(
    client: &reqwest::Client,
    base_url: &str,
    bearer: &str,
    id: i64,
    name: &str,
    args: Value,
) -> (bool, Value) {
    let reply = mcp(
        client,
        base_url,
        bearer,
        id,
        "tools/call",
        json!({"name": name, "arguments": args}),
    )
    .await;
    let is_error = reply["result"]["isError"]
        .as_bool()
        .unwrap_or_else(|| panic!("missing isError in {reply}"));
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("missing text in {reply}"))
        .to_string();
    let payload: Value = serde_json::from_str(&text).expect("tool text is json");
    (is_error, payload)
}

fn csrf_token(page: &str) -> String {
    let marker = "name=\"csrf\" value=\"";
    let start = page.find(marker).expect("csrf input") + marker.len();
    let end = page[start..].find('"').expect("csrf value end") + start;
    page[start..end].to_string()
}

fn query_param(location: &str, key: &str) -> Option<String> {
    let query = location.split_once('?')?.1;
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=')?;
        if name == key {
            return Some(value.to_string());
        }
    }
    None
}
