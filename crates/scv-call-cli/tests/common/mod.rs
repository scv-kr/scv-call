// Shared by every integration-test binary; each binary uses only a subset of
// these helpers, so items unused by one binary are not dead code.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

pub const PKCE_VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
pub const PKCE_CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
pub const REDIRECT_URI: &str = "https://client.example.test/callback";
pub const PUBLIC_BASE_URL: &str = "https://example.com";
pub const RESOURCE: &str = "https://example.com/mcp";

const SERVER_START_ATTEMPTS: usize = 3;
const SERVER_READY_TIMEOUT: Duration = Duration::from_secs(15);
const HEALTH_POLL_TIMEOUT: Duration = Duration::from_secs(2);
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(label: &str) -> Self {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "scv-call-cli-e2e-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    pub head: String,
    pub refs: String,
    pub local_config: String,
    pub stash: String,
    pub status: String,
    pub dirs: BTreeSet<PathBuf>,
    pub files: BTreeMap<PathBuf, Vec<u8>>,
}

pub fn git_init_with_commit(workspace: &Path) {
    std::fs::create_dir_all(workspace).expect("create workspace dir");
    run_git(workspace, &["init", "--quiet"]);
    run_git(workspace, &["config", "user.name", "scv-call-test"]);
    run_git(
        workspace,
        &["config", "user.email", "scv-call@example.test"],
    );
    std::fs::write(workspace.join("README.md"), "hello scv-call\n").expect("write README.md");
    run_git(workspace, &["add", "README.md"]);
    run_git(workspace, &["commit", "--quiet", "-m", "initial"]);
}

pub fn workspace_snapshot(workspace: &Path) -> WorkspaceSnapshot {
    let head = run_git_stdout(workspace, &["rev-parse", "HEAD"]);
    let refs = run_git_stdout(workspace, &["for-each-ref"]);
    let local_config = run_git_stdout(workspace, &["config", "--local", "--list"]);
    let stash = run_git_stdout(workspace, &["stash", "list"]);
    let status = run_git_stdout(workspace, &["status", "--porcelain"]);
    let mut dirs = BTreeSet::new();
    let mut files = BTreeMap::new();
    collect_entries(workspace, workspace, &mut dirs, &mut files);
    WorkspaceSnapshot {
        head,
        refs,
        local_config,
        stash,
        status,
        dirs,
        files,
    }
}

fn collect_entries(
    root: &Path,
    dir: &Path,
    dirs: &mut BTreeSet<PathBuf>,
    files: &mut BTreeMap<PathBuf, Vec<u8>>,
) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read workspace dir")
        .map(|entry| entry.expect("dir entry"))
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if dir == root && entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .expect("relative path")
            .to_path_buf();
        if path.is_dir() {
            dirs.insert(rel);
            collect_entries(root, &path, dirs, files);
        } else {
            let bytes = std::fs::read(&path).expect("read workspace file");
            files.insert(rel, bytes);
        }
    }
}

fn run_git(workspace: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(workspace)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

pub fn run_git_stdout(workspace: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(workspace)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("git stdout utf8")
}

pub fn scv_call_cmd(state_dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(state_dir)
        .args(args)
        .output()
        .expect("run scv-call binary")
}

pub fn scv_call_json(state_dir: &Path, args: &[&str]) -> (i32, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(state_dir)
        .arg("--json")
        .args(args)
        .output()
        .expect("run scv-call binary");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let value: Value = serde_json::from_str(&stdout).unwrap_or_else(|err| {
        panic!(
            "scv-call {args:?} (exit {code}) invalid json: {err}\nstdout: {stdout}\nstderr: {stderr}"
        )
    });
    (code, value)
}

pub struct ServerProcess {
    child: Child,
    base_url: String,
}

impl ServerProcess {
    pub async fn start(state_dir: &Path, client: &reqwest::Client) -> Self {
        let mut last_error = String::new();
        for attempt in 1..=SERVER_START_ATTEMPTS {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
            let addr = listener.local_addr().expect("ephemeral addr");
            drop(listener);

            let bind = addr.to_string();
            let child = Command::new(env!("CARGO_BIN_EXE_scv-call"))
                .arg("--state-dir")
                .arg(state_dir)
                .args([
                    "serve",
                    "--bind",
                    &bind,
                    "--public-base-url",
                    PUBLIC_BASE_URL,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn scv-call serve");

            let mut server = Self {
                child,
                base_url: format!("http://{addr}"),
            };

            let health_url = format!("{}/health", server.base_url);
            let deadline = Instant::now() + SERVER_READY_TIMEOUT;
            loop {
                if let Some(status) = server.child.try_wait().expect("poll scv-call serve") {
                    last_error = format!(
                        "attempt {attempt}/{SERVER_START_ATTEMPTS}: scv-call serve exited early on {addr} ({status})"
                    );
                    break;
                }
                if let Ok(resp) = client
                    .get(&health_url)
                    .timeout(HEALTH_POLL_TIMEOUT)
                    .send()
                    .await
                    && resp.status().is_success()
                {
                    return server;
                }
                if Instant::now() >= deadline {
                    last_error = format!(
                        "attempt {attempt}/{SERVER_START_ATTEMPTS}: scv-call serve did not become healthy at {health_url} within {}s",
                        SERVER_READY_TIMEOUT.as_secs()
                    );
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        panic!(
            "failed to start scv-call serve after {SERVER_START_ATTEMPTS} attempts: {last_error}"
        );
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HTTP_REQUEST_TIMEOUT)
        .build()
        .expect("build http client")
}

pub async fn fetch_token(
    client: &reqwest::Client,
    base_url: &str,
    approval_secret: &str,
) -> String {
    let registration: Value = client
        .post(format!("{base_url}/oauth/register"))
        .json(&json!({
            "redirect_uris": [REDIRECT_URI],
            "client_name": "scv-call-cli-phase1-e2e",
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
            ("state", "phase1-state"),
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
            ("state", "phase1-state"),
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
        Some("phase1-state")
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

pub async fn tool(
    client: &reqwest::Client,
    base_url: &str,
    bearer: &str,
    id: i64,
    name: &str,
    args: Value,
) -> (bool, Value) {
    let reply: Value = client
        .post(format!("{base_url}/mcp"))
        .bearer_auth(bearer)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": name, "arguments": args},
        }))
        .send()
        .await
        .expect("mcp request")
        .json()
        .await
        .expect("mcp reply");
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

/// One `scv-call mcp` process speaking newline-delimited JSON-RPC on stdio.
pub struct McpStdio {
    child: Child,
    stdin: ChildStdin,
    lines: std::io::Lines<BufReader<std::process::ChildStdout>>,
}

impl McpStdio {
    pub fn spawn(state_dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_scv-call"))
            .arg("--state-dir")
            .arg(state_dir)
            .args(["mcp", "--admin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn scv-call mcp");
        let stdin = child.stdin.take().expect("mcp stdin");
        let stdout = child.stdout.take().expect("mcp stdout");
        Self {
            child,
            stdin,
            lines: BufReader::new(stdout).lines(),
        }
    }

    pub fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{request}").expect("write mcp request");
        self.stdin.flush().expect("flush mcp request");
        let line = self
            .lines
            .next()
            .expect("scv-call mcp closed stdout")
            .expect("read mcp response");
        serde_json::from_str(&line)
            .unwrap_or_else(|err| panic!("mcp response is not json: {err}: {line}"))
    }

    pub fn call_tool(&mut self, id: i64, name: &str, arguments: Value) -> Value {
        let reply = self.request(
            id,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        );
        let result = &reply["result"];
        assert_eq!(result["isError"], false, "{name} must succeed: {result}");
        result["structuredContent"].clone()
    }
}

impl Drop for McpStdio {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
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

/// Assert the command succeeds without warnings, then compare raw stdout bytes.
pub fn assert_cli_stdout(state_dir: &Path, args: &[&str], expected: &str) {
    let output = scv_call_cmd(state_dir, args);
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{args:?}: {output:?}"
    );
    assert_eq!(
        output.stdout,
        expected.as_bytes(),
        "{args:?}: stdout was {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}
