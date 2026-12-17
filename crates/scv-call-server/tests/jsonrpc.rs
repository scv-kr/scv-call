//! JSON-RPC envelope rules for `/mcp`: notifications, batches, request ids,
//! and body read error status codes.

mod common;

use std::time::Duration;

use common::{TestServer, fetch_token};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

async fn setup() -> (TestServer, reqwest::Client, String) {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let token = fetch_token(&client, &server.base_url, &secret).await;
    (server, client, token)
}

async fn post(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    body: Value,
    headers: &[(&str, &str)],
) -> reqwest::Response {
    let mut request = client.post(format!("{base_url}/mcp")).bearer_auth(token);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.json(&body).send().await.expect("mcp request")
}

#[tokio::test]
async fn notification_without_id_gets_202_and_with_id_gets_a_reply() {
    let (server, client, token) = setup().await;

    let reply = post(
        &client,
        &server.base_url,
        &token,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        &[],
    )
    .await;
    assert_eq!(reply.status(), reqwest::StatusCode::ACCEPTED);
    assert!(reply.text().await.unwrap().is_empty());

    for id in [json!(7), json!("note-1")] {
        let reply = post(
            &client,
            &server.base_url,
            &token,
            json!({"jsonrpc": "2.0", "id": id, "method": "notifications/initialized"}),
            &[],
        )
        .await;
        assert_eq!(reply.status(), reqwest::StatusCode::OK);
        let body: Value = reply.json().await.unwrap();
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["id"], id);
        assert_eq!(body["error"]["code"], -32601, "{body}");
    }

    let reply = post(
        &client,
        &server.base_url,
        &token,
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {}}),
        &[],
    )
    .await;
    assert_eq!(reply.status(), reqwest::StatusCode::ACCEPTED);

    let reply = post(
        &client,
        &server.base_url,
        &token,
        json!({"jsonrpc": "2.0", "id": 8, "method": "notifications/cancelled", "params": {}}),
        &[],
    )
    .await;
    assert_eq!(reply.status(), reqwest::StatusCode::OK);
    let body: Value = reply.json().await.unwrap();
    assert_eq!(body["id"], 8);
    assert_eq!(body["error"]["code"], -32601, "{body}");

    server.cleanup();
}

#[tokio::test]
async fn batch_is_processed_for_2025_03_26_header() {
    let (server, client, token) = setup().await;
    let reply = post(
        &client,
        &server.base_url,
        &token,
        json!([
            {"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": "p", "method": "ping", "params": {}},
        ]),
        &[("mcp-protocol-version", "2025-03-26")],
    )
    .await;
    assert_eq!(reply.status(), reqwest::StatusCode::OK);
    let replies: Vec<Value> = reply.json().await.unwrap();
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(replies[0]["jsonrpc"], "2.0");
    assert_eq!(replies[0]["id"], 1);
    assert!(replies[0]["result"]["tools"].is_array());
    assert!(replies[0]["result"].get("resultType").is_none());
    assert_eq!(replies[1]["jsonrpc"], "2.0");
    assert_eq!(replies[1]["id"], "p");
    assert_eq!(replies[1]["result"], json!({}));
    assert!(replies[1]["result"].get("resultType").is_none());

    let reply = post(
        &client,
        &server.base_url,
        &token,
        json!([
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {}},
        ]),
        &[("mcp-protocol-version", "2025-03-26")],
    )
    .await;
    assert_eq!(reply.status(), reqwest::StatusCode::ACCEPTED);
    assert!(reply.text().await.unwrap().is_empty());

    server.cleanup();
}

#[tokio::test]
async fn batch_is_processed_for_2025_03_26_session() {
    let (server, client, token) = setup().await;
    let reply = post(
        &client,
        &server.base_url,
        &token,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "capabilities": {}},
        }),
        &[],
    )
    .await;
    assert_eq!(reply.status(), reqwest::StatusCode::OK);
    let session = reply
        .headers()
        .get("mcp-session-id")
        .expect("initialize issues a session id")
        .to_str()
        .expect("session id")
        .to_owned();

    let reply = post(
        &client,
        &server.base_url,
        &token,
        json!([
            {"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {}},
            {"jsonrpc": "2.0", "id": 2, "method": "ping", "params": {}},
        ]),
        &[("mcp-session-id", session.as_str())],
    )
    .await;
    assert_eq!(reply.status(), reqwest::StatusCode::OK);
    let replies: Vec<Value> = reply.json().await.unwrap();
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(replies[0]["id"], 1);
    assert_eq!(replies[1]["id"], 2);

    server.cleanup();
}

#[tokio::test]
async fn batch_is_rejected_for_latest_version_and_outside_size_bounds() {
    let (server, client, token) = setup().await;
    let reply = post(
        &client,
        &server.base_url,
        &token,
        json!([{"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {}}]),
        &[("mcp-protocol-version", "2026-07-28")],
    )
    .await;
    assert_eq!(reply.status(), reqwest::StatusCode::OK);
    let body: Value = reply.json().await.unwrap();
    assert!(
        body.is_object(),
        "latest version must reject batches: {body}"
    );
    assert_eq!(body["id"], Value::Null);
    assert_eq!(body["error"]["code"], -32600);

    let reply = post(
        &client,
        &server.base_url,
        &token,
        json!([]),
        &[("mcp-protocol-version", "2025-03-26")],
    )
    .await;
    let body: Value = reply.json().await.unwrap();
    assert!(body.is_object(), "empty batch must be rejected: {body}");
    assert_eq!(body["error"]["code"], -32600);

    let batch = |count: usize| -> Value {
        Value::Array(
            (0..count)
                .map(|id| json!({"jsonrpc": "2.0", "id": id, "method": "ping", "params": {}}))
                .collect(),
        )
    };
    let reply = post(
        &client,
        &server.base_url,
        &token,
        batch(32),
        &[("mcp-protocol-version", "2025-03-26")],
    )
    .await;
    assert_eq!(reply.status(), reqwest::StatusCode::OK);
    let replies: Vec<Value> = reply.json().await.unwrap();
    assert_eq!(replies.len(), 32);

    let reply = post(
        &client,
        &server.base_url,
        &token,
        batch(33),
        &[("mcp-protocol-version", "2025-03-26")],
    )
    .await;
    let body: Value = reply.json().await.unwrap();
    assert!(body.is_object(), "oversized batch must be rejected: {body}");
    assert_eq!(body["error"]["code"], -32600);

    server.cleanup();
}

#[tokio::test]
async fn request_id_accepts_only_integers_and_strings() {
    let (server, client, token) = setup().await;
    for id in [
        json!(1.5),
        json!(1.0),
        json!(null),
        json!(true),
        json!({}),
        json!([]),
    ] {
        let reply = post(
            &client,
            &server.base_url,
            &token,
            json!({"jsonrpc": "2.0", "id": id, "method": "ping", "params": {}}),
            &[],
        )
        .await;
        assert_eq!(reply.status(), reqwest::StatusCode::OK);
        let body: Value = reply.json().await.unwrap();
        assert_eq!(body["id"], Value::Null, "invalid id {id}: {body}");
        assert_eq!(body["error"]["code"], -32600, "invalid id {id}: {body}");
    }

    for id in [json!(42), json!(-7), json!("req-1")] {
        let reply = post(
            &client,
            &server.base_url,
            &token,
            json!({"jsonrpc": "2.0", "id": id, "method": "ping", "params": {}}),
            &[],
        )
        .await;
        assert_eq!(reply.status(), reqwest::StatusCode::OK);
        let body: Value = reply.json().await.unwrap();
        assert_eq!(body["id"], id, "valid id {id}: {body}");
        assert_eq!(body["result"], json!({}));
    }

    let reply = post(
        &client,
        &server.base_url,
        &token,
        json!([
            {"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {}},
            {"jsonrpc": "2.0", "id": 1.5, "method": "ping", "params": {}},
        ]),
        &[("mcp-protocol-version", "2025-03-26")],
    )
    .await;
    assert_eq!(reply.status(), reqwest::StatusCode::OK);
    let replies: Vec<Value> = reply.json().await.unwrap();
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(replies[1]["id"], Value::Null);
    assert_eq!(replies[1]["error"]["code"], -32600);

    server.cleanup();
}

#[tokio::test]
async fn body_read_error_returns_400() {
    let (server, _client, token) = setup().await;
    let addr = server
        .base_url
        .strip_prefix("http://")
        .expect("loopback base url");
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connect to test server");
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{{\"jsonrpc\":\"2.0\""
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write partial body");
    stream.shutdown().await.expect("shut down write half");
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .expect("response timeout")
        .expect("read response");
    let response = String::from_utf8_lossy(&response);
    assert!(
        response.starts_with("HTTP/1.1 400"),
        "expected 400 for a truncated body, got {response:?}"
    );

    server.cleanup();
}
