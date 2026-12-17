//! Authenticated `/mcp` access, the 1 MiB body limit, and secret rotation.
//!
//! Covers: `initialize` + `tools/list` over HTTP with a bearer from the real
//! OAuth flow, unauthenticated 401, oversized bodies (413), and approval
//! secret re-registration invalidating issued tokens.

mod common;

use serde_json::json;

use common::{TestServer, fetch_token, mcp};

const MCP_BODY_LIMIT: usize = 1 << 20;

#[tokio::test]
async fn authenticated_mcp_serves_initialize_and_tools_list() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();

    let init_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "tests", "version": "0"},
        },
    });
    let bare = client
        .post(format!("{}/mcp", server.base_url))
        .json(&init_body)
        .send()
        .await
        .expect("bare request");
    assert_eq!(bare.status(), reqwest::StatusCode::UNAUTHORIZED);
    let challenge = bare.headers()[reqwest::header::WWW_AUTHENTICATE]
        .to_str()
        .expect("www-authenticate");
    assert!(
        challenge.contains(".well-known/oauth-protected-resource"),
        "challenge names metadata: {challenge}"
    );

    let secret = server.register("alpha");
    let token = fetch_token(&client, &server.base_url, &secret).await;

    let init = mcp(
        &client,
        &server.base_url,
        &token,
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "tests", "version": "0"},
        }),
    )
    .await;
    assert_eq!(init["jsonrpc"], "2.0");
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call-server");
    assert!(init["result"]["capabilities"]["tools"].is_object());

    let list = mcp(
        &client,
        &server.base_url,
        &token,
        2,
        "tools/list",
        json!({}),
    )
    .await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|entry| entry["name"].as_str().expect("tool name"))
        .collect();
    for expected in ["get_assignment", "read_files", "submit_result"] {
        assert!(names.contains(&expected), "missing {expected}: {names:?}");
    }
    server.cleanup();
}

#[tokio::test]
async fn oversized_body_is_rejected_with_413() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let token = fetch_token(&client, &server.base_url, &secret).await;

    let accepted = post_body(
        &client,
        &server.base_url,
        &token,
        padded_jsonrpc(MCP_BODY_LIMIT),
    )
    .await;
    assert_ne!(
        accepted.status(),
        reqwest::StatusCode::PAYLOAD_TOO_LARGE,
        "a {MCP_BODY_LIMIT} byte valid JSON-RPC body must not be 413"
    );
    assert_eq!(accepted.status(), reqwest::StatusCode::OK);
    let accepted_body = accepted
        .json::<serde_json::Value>()
        .await
        .expect("accepted json");
    assert!(
        accepted_body["result"]["tools"].is_array(),
        "1 MiB body must be handled as JSON-RPC: {accepted_body}"
    );

    let rejected = post_body(
        &client,
        &server.base_url,
        &token,
        padded_jsonrpc(MCP_BODY_LIMIT + 1),
    )
    .await;
    assert_eq!(rejected.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    server.cleanup();
}

#[tokio::test]
async fn rotated_secret_invalidates_issued_bearer() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let first_secret = server.register("alpha");
    let first_token = fetch_token(&client, &server.base_url, &first_secret).await;

    let before = mcp(
        &client,
        &server.base_url,
        &first_token,
        1,
        "tools/list",
        json!({}),
    )
    .await;
    assert!(before["result"]["tools"].is_array());

    let second_secret = server.register("alpha");
    assert_ne!(first_secret, second_secret, "rotation issues a new secret");

    let denied = client
        .post(format!("{}/mcp", server.base_url))
        .bearer_auth(&first_token)
        .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}))
        .send()
        .await
        .expect("request with stale bearer");
    assert_eq!(denied.status(), reqwest::StatusCode::UNAUTHORIZED);

    let second_token = fetch_token(&client, &server.base_url, &second_secret).await;
    let after = mcp(
        &client,
        &server.base_url,
        &second_token,
        3,
        "tools/list",
        json!({}),
    )
    .await;
    assert!(after["result"]["tools"].is_array());
    server.cleanup();
}

fn padded_jsonrpc(len: usize) -> Vec<u8> {
    let prefix = br#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#;
    assert!(
        prefix.len() <= len,
        "JSON-RPC prefix is {} bytes, longer than {len}",
        prefix.len()
    );
    let mut body = prefix.to_vec();
    body.resize(len, b' ');
    body
}

async fn post_body(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    body: Vec<u8>,
) -> reqwest::Response {
    client
        .post(format!("{base_url}/mcp"))
        .bearer_auth(token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .expect("mcp body")
}
