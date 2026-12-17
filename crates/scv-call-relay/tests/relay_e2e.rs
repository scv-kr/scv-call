//! Local end-to-end rehearsal of remote `/mcp` traffic flowing through
//! `scv-call-relay`'s tunnel into a live `scv-call-server` router.

mod common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use common::{
    CHANNEL_ID, FakeSessions, PATIENT, RelayCmd, RelayHandle, TOKEN_ONE, USER_ID, decode_data,
    frames_for, next_significant, peer_frames, spawn_client_for_port, spawn_relay, test_key,
    wait_for,
};
use scv_call_core::{FileStore, WakeMode};
use scv_call_oauth::{OAuthConfig, OAuthState};
use scv_call_relay::tunnel::{TunnelEvent, tunnel_id_for};
use serde_json::{Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

const PKCE_VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const PKCE_CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
const REDIRECT_URI: &str = "https://client.example.test/callback";

struct RelayResponse {
    status: u64,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn relay_round_trip(
    relay: &RelayHandle,
    id: &str,
    method: &str,
    path: &str,
    headers: HashMap<String, String>,
    body: Vec<u8>,
) -> RelayResponse {
    relay.send(RelayCmd::Request {
        id: id.to_owned(),
        method: method.to_owned(),
        path: path.to_owned(),
        query: String::new(),
        headers,
        body,
    });

    wait_for(PATIENT, &format!("head for {id}"), || {
        !frames_for(&peer_frames(&relay.probe), "head", id).is_empty()
    })
    .await;

    let head = frames_for(&peer_frames(&relay.probe), "head", id)[0].clone();
    let status = head["status"].as_u64().expect("head status");
    let mut resp_headers = HashMap::new();
    if let Some(map) = head["headers"].as_object() {
        for (k, v) in map {
            if let Some(s) = v.as_str() {
                resp_headers.insert(k.to_ascii_lowercase(), s.to_owned());
            }
        }
    }

    let mut credited = 0usize;
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + PATIENT;
    loop {
        let frames = peer_frames(&relay.probe);
        assert!(
            frames_for(&frames, "error", id).is_empty(),
            "unexpected error frame for {id}"
        );
        let chunks = frames_for(&frames, "chunk", id);
        while credited < chunks.len() {
            let data = chunks[credited]["data"].as_str().expect("chunk data");
            out.extend_from_slice(&decode_data(data));
            credited += 1;
            relay.send(RelayCmd::Credit { id: id.to_owned() });
        }
        if !frames_for(&frames, "end", id).is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for end for {id}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    RelayResponse {
        status,
        headers: resp_headers,
        body: out,
    }
}

async fn fetch_token(
    client: &reqwest::Client,
    local_base: &str,
    resource: &str,
    approval_secret: &str,
) -> String {
    let registration: Value = client
        .post(format!("{local_base}/oauth/register"))
        .json(&json!({
            "redirect_uris": [REDIRECT_URI],
            "client_name": "relay-e2e-test",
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
        .expect("client_id")
        .to_owned();

    let authorize_url = format!("{local_base}/oauth/authorize");
    let page = client
        .get(&authorize_url)
        .query(&[
            ("client_id", client_id.as_str()),
            ("redirect_uri", REDIRECT_URI),
            ("response_type", "code"),
            ("code_challenge", PKCE_CHALLENGE),
            ("code_challenge_method", "S256"),
            ("resource", resource),
            ("state", "relay-e2e"),
        ])
        .send()
        .await
        .expect("authorize page")
        .text()
        .await
        .expect("authorize body");
    let marker = "name=\"csrf\" value=\"";
    let start = page.find(marker).expect("csrf input") + marker.len();
    let end = page[start..].find('"').expect("csrf end") + start;
    let csrf = &page[start..end];

    let approval = client
        .post(&authorize_url)
        .form(&[
            ("csrf", csrf),
            ("client_id", client_id.as_str()),
            ("redirect_uri", REDIRECT_URI),
            ("response_type", "code"),
            ("code_challenge", PKCE_CHALLENGE),
            ("code_challenge_method", "S256"),
            ("resource", resource),
            ("scope", "mcp"),
            ("state", "relay-e2e"),
            ("password", approval_secret),
            ("decision", "approve"),
        ])
        .send()
        .await
        .expect("authorize approval");
    assert_eq!(approval.status(), reqwest::StatusCode::FOUND);
    let location = approval.headers()[reqwest::header::LOCATION]
        .to_str()
        .expect("redirect location");
    let code = location
        .split_once('?')
        .expect("query")
        .1
        .split('&')
        .find_map(|pair| pair.split_once('=').filter(|(k, _)| *k == "code"))
        .map(|(_, v)| v.to_owned())
        .expect("authorization code");

    let token: Value = client
        .post(format!("{local_base}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id.as_str()),
            ("code", code.as_str()),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", PKCE_VERIFIER),
            ("resource", resource),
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
        .to_owned()
}

#[tokio::test]
async fn relay_forwards_mcp_round_trip_to_live_scv_call_server() {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let state_dir =
        std::env::temp_dir().join(format!("scv-call-relay-e2e-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&state_dir);
    std::fs::create_dir_all(&state_dir).expect("create state dir");

    let tunnel_id = tunnel_id_for(USER_ID, CHANNEL_ID);
    let public_base_url = format!("https://{tunnel_id}.scv.email");
    let resource = format!("{public_base_url}/mcp");

    let store = Arc::new(FileStore::open(&state_dir).expect("open store"));
    let approval_secret = store
        .register_assistant("muse", WakeMode::Poll)
        .expect("register assistant");
    let oauth = OAuthState::open(OAuthConfig {
        public_base_url: public_base_url.clone(),
        store: store.clone(),
    })
    .expect("open oauth");

    let router = scv_call_server::router(store, oauth);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind scv-call-server");
    let server_addr = listener.local_addr().expect("server addr");
    let server_task = tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("serve scv-call-server");
    });

    let relay = spawn_relay().await;
    let sessions = FakeSessions::new(vec![TOKEN_ONE.to_owned()]);
    let (tunnel_handle, mut events) =
        spawn_client_for_port(&relay, server_addr.port(), sessions, test_key());
    assert!(matches!(
        next_significant(&mut events, PATIENT).await,
        TunnelEvent::Ready { .. }
    ));

    // (1) Unauthenticated /mcp -> 401 with www-authenticate preserved through response allowlist.
    let unauth =
        relay_round_trip(&relay, "mcp-unauth", "POST", "/mcp", HashMap::new(), vec![]).await;
    assert_eq!(unauth.status, 401);
    let www_auth = unauth
        .headers
        .get("www-authenticate")
        .expect("www-authenticate header must cross tunnel allowlist");
    assert!(
        www_auth.contains(&format!(
            "{public_base_url}/.well-known/oauth-protected-resource"
        )),
        "unexpected www-authenticate: {www_auth}"
    );

    // Obtain a real bearer token via OAuth 2.1 against the live server.
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build http client");
    let local_base = format!("http://{server_addr}");
    let bearer = fetch_token(&http, &local_base, &resource, &approval_secret).await;

    let mut auth_headers = HashMap::new();
    auth_headers.insert("authorization".to_owned(), format!("Bearer {bearer}"));
    auth_headers.insert("content-type".to_owned(), "application/json".to_owned());

    // (2) Authenticated /mcp initialize -> 200 and instructions contain scv-call-contract/2.
    let init_req = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "relay-e2e", "version": "0"}
        }
    }))
    .unwrap();
    let init = relay_round_trip(
        &relay,
        "mcp-init",
        "POST",
        "/mcp",
        auth_headers.clone(),
        init_req,
    )
    .await;
    assert_eq!(init.status, 200);
    let init_json: Value = serde_json::from_slice(&init.body).expect("init json");
    let instructions = init_json["result"]["instructions"]
        .as_str()
        .expect("initialize instructions");
    assert!(
        instructions.contains("scv-call-contract/2"),
        "missing contract version in instructions: {instructions}"
    );

    // (3) tools/list -> tool names match crates/scv-call-server/tests/contract/tools_list.json.
    let list_req = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    }))
    .unwrap();
    let list = relay_round_trip(
        &relay,
        "mcp-list",
        "POST",
        "/mcp",
        auth_headers.clone(),
        list_req,
    )
    .await;
    assert_eq!(list.status, 200);
    let list_json: Value = serde_json::from_slice(&list.body).expect("tools/list json");
    let actual_names: Vec<&str> = list_json["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();

    let snapshot_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../scv-call-server/tests/contract/tools_list.json");
    let snapshot: Value = serde_json::from_str(
        &std::fs::read_to_string(&snapshot_path).expect("read tools_list.json snapshot"),
    )
    .expect("parse tools_list.json");
    let expected_names: Vec<&str> = snapshot["tools"]
        .as_array()
        .expect("snapshot tools array")
        .iter()
        .map(|tool| tool["name"].as_str().expect("snapshot tool name"))
        .collect();
    assert_eq!(actual_names, expected_names);

    // (4) Body over 1 MiB:
    // - Over the tunnel, scv-call-relay itself enforces the 1 MiB BODY_LIMIT and rejects with an error frame.
    // - Directly against scv-call-server, /mcp returns 413 Payload Too Large.
    let oversized = vec![b'a'; (1 << 20) + 1];
    relay.send(RelayCmd::Request {
        id: "mcp-big".to_owned(),
        method: "POST".to_owned(),
        path: "/mcp".to_owned(),
        query: String::new(),
        headers: auth_headers,
        body: oversized.clone(),
    });
    wait_for(PATIENT, "error for oversized mcp-big", || {
        !frames_for(&peer_frames(&relay.probe), "error", "mcp-big").is_empty()
    })
    .await;
    assert!(frames_for(&peer_frames(&relay.probe), "head", "mcp-big").is_empty());

    let direct_413 = http
        .post(format!("{local_base}/mcp"))
        .bearer_auth(&bearer)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(oversized)
        .send()
        .await
        .expect("direct oversized /mcp");
    assert_eq!(direct_413.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

    relay.send(RelayCmd::AppClose {
        code: 4410,
        reason: "tunnel_replaced".to_owned(),
    });
    tokio::time::timeout(Duration::from_secs(10), tunnel_handle)
        .await
        .expect("run_tunnel stops on 4410")
        .expect("join")
        .expect("run_tunnel Ok");
    server_task.abort();
    let _ = std::fs::remove_dir_all(&state_dir);
}
