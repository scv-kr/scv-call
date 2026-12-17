//! MCP protocol version handling: the `mcp-protocol-version` header wins,
//! then the per-method hint (`params.protocolVersion` on `initialize`,
//! `params._meta["io.modelcontextprotocol/protocolVersion"]` otherwise),
//! then the remembered `mcp-session-id` version, then the fallback. A header
//! that disagrees with the hint is `-32020`. Only `2026-07-28` results
//! carry `resultType: "complete"`.

mod common;

use common::{TestServer, fetch_token};
use serde_json::{Value, json};

const META: &str = "io.modelcontextprotocol/protocolVersion";

async fn post_mcp(
    client: &reqwest::Client,
    base_url: &str,
    bearer: Option<&str>,
    id: i64,
    method: &str,
    params: Value,
    headers: &[(&str, &str)],
) -> (reqwest::header::HeaderMap, Value) {
    let mut request = client.post(format!("{base_url}/mcp"));
    if let Some(token) = bearer {
        request = request.bearer_auth(token);
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let reply = request
        .json(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
        .send()
        .await
        .expect("mcp request");
    assert_eq!(reply.status(), reqwest::StatusCode::OK);
    let headers = reply.headers().clone();
    let body: Value = reply.json().await.expect("mcp reply");
    (headers, body)
}

async fn oauth_setup() -> (TestServer, reqwest::Client, String) {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let token = fetch_token(&client, &server.base_url, &secret).await;
    (server, client, token)
}

/// A header alone decides the version: `2026-07-28` marks results
/// complete, anything else does not.
#[tokio::test]
async fn header_alone_decides_result_type() {
    let (server, client, token) = oauth_setup().await;
    let bearer = Some(token.as_str());

    let (_, latest) = post_mcp(
        &client,
        &server.base_url,
        bearer,
        1,
        "tools/list",
        json!({}),
        &[("mcp-protocol-version", "2026-07-28")],
    )
    .await;
    assert_eq!(latest["result"]["resultType"], "complete");

    let (_, older) = post_mcp(
        &client,
        &server.base_url,
        bearer,
        2,
        "tools/list",
        json!({}),
        &[("mcp-protocol-version", "2025-06-18")],
    )
    .await;
    assert!(older["result"].get("resultType").is_none());
    server.cleanup();
}

/// A header that disagrees with the per-method hint is `-32020`.
#[tokio::test]
async fn header_hint_mismatch_is_rejected() {
    let (server, client, token) = oauth_setup().await;
    let bearer = Some(token.as_str());

    let (_, reply) = post_mcp(
        &client,
        &server.base_url,
        bearer,
        1,
        "tools/list",
        json!({"_meta": {META: "2025-06-18"}}),
        &[("mcp-protocol-version", "2026-07-28")],
    )
    .await;
    assert_eq!(reply["error"]["code"], -32020);

    // Agreeing header and hint are accepted.
    let (_, reply) = post_mcp(
        &client,
        &server.base_url,
        bearer,
        2,
        "tools/list",
        json!({"_meta": {META: "2026-07-28"}}),
        &[("mcp-protocol-version", "2026-07-28")],
    )
    .await;
    assert_eq!(reply["result"]["resultType"], "complete");
    server.cleanup();
}

/// `initialize` issues `mcp-session-id`; later requests that carry only
/// the session id keep the negotiated version.
#[tokio::test]
async fn initialize_session_keeps_version() {
    let (server, client, token) = oauth_setup().await;
    let bearer = Some(token.as_str());

    let (headers, init) = post_mcp(
        &client,
        &server.base_url,
        bearer,
        1,
        "initialize",
        json!({"protocolVersion": "2026-07-28", "capabilities": {}}),
        &[],
    )
    .await;
    assert_eq!(init["result"]["protocolVersion"], "2026-07-28");
    let session = headers
        .get("mcp-session-id")
        .expect("initialize issues a session id")
        .to_str()
        .expect("session id")
        .to_owned();
    assert!(!session.is_empty());

    let (_, tools) = post_mcp(
        &client,
        &server.base_url,
        bearer,
        2,
        "tools/list",
        json!({}),
        &[("mcp-session-id", session.as_str())],
    )
    .await;
    assert_eq!(
        tools["result"]["resultType"], "complete",
        "the remembered session version applies: {tools}"
    );
    server.cleanup();
}

/// With no header, hint, or session, the fallback is `2025-06-18`.
#[tokio::test]
async fn missing_version_falls_back() {
    let (server, client, token) = oauth_setup().await;
    let bearer = Some(token.as_str());

    let (_, init) = post_mcp(
        &client,
        &server.base_url,
        bearer,
        1,
        "initialize",
        json!({}),
        &[],
    )
    .await;
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert!(init["result"].get("resultType").is_none());

    let (_, tools) = post_mcp(
        &client,
        &server.base_url,
        bearer,
        2,
        "tools/list",
        json!({}),
        &[],
    )
    .await;
    assert!(tools["result"].get("resultType").is_none());
    server.cleanup();
}

/// A request that presents another assistant's session id resolves without
/// a version but must not evict the session: the owner's next request with
/// the same id still sees the remembered version.
#[tokio::test]
async fn stray_session_id_does_not_evict_the_session() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let alpha_secret = server.register("alpha");
    let beta_secret = server.register("beta");
    let alpha = fetch_token(&client, &server.base_url, &alpha_secret).await;
    let beta = fetch_token(&client, &server.base_url, &beta_secret).await;

    let (headers, _) = post_mcp(
        &client,
        &server.base_url,
        Some(alpha.as_str()),
        1,
        "initialize",
        json!({"protocolVersion": "2026-07-28", "capabilities": {}}),
        &[],
    )
    .await;
    let session = headers
        .get("mcp-session-id")
        .expect("session id")
        .to_str()
        .expect("session id")
        .to_owned();

    // Beta's stray use of alpha's session resolves without a version ...
    let (_, stray) = post_mcp(
        &client,
        &server.base_url,
        Some(beta.as_str()),
        2,
        "tools/list",
        json!({}),
        &[("mcp-session-id", session.as_str())],
    )
    .await;
    assert!(stray["result"].get("resultType").is_none());

    // ... and alpha's session still works afterwards.
    let (_, owner) = post_mcp(
        &client,
        &server.base_url,
        Some(alpha.as_str()),
        3,
        "tools/list",
        json!({}),
        &[("mcp-session-id", session.as_str())],
    )
    .await;
    assert_eq!(
        owner["result"]["resultType"], "complete",
        "the session must survive another assistant's stray use: {owner}"
    );
    server.cleanup();
}

/// `server/discover` always carries `resultType: "complete"`, even for an
/// old-version request: discovery precedes version selection, so its shape
/// cannot depend on the negotiated version (MCP
/// 2026-07-28 `server/discover` is sessionless and mandatory).
#[tokio::test]
async fn discover_marks_complete_for_old_versions() {
    let (server, client, token) = oauth_setup().await;
    let bearer = Some(token.as_str());

    let (_, old) = post_mcp(
        &client,
        &server.base_url,
        bearer,
        1,
        "server/discover",
        json!({}),
        &[("mcp-protocol-version", "2025-03-26")],
    )
    .await;
    assert_eq!(old["result"]["resultType"], "complete");
    assert_eq!(old["result"]["supportedVersions"][0], "2026-07-28");

    let (_, bare) = post_mcp(
        &client,
        &server.base_url,
        bearer,
        2,
        "server/discover",
        json!({}),
        &[],
    )
    .await;
    assert_eq!(bare["result"]["resultType"], "complete");
    server.cleanup();
}
