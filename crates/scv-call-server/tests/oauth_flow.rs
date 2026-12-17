//! End-to-end remote OAuth 2.1 + `/mcp` flow following metadata discovery and
//! parsing the actual HTML consent form instead of hand-building POST fields.

mod common;

use reqwest::StatusCode;
use reqwest::header::{LOCATION, WWW_AUTHENTICATE};
use serde_json::{Value, json};

use common::{PKCE_CHALLENGE, PKCE_VERIFIER, TestServer};

const CALLBACK_URI: &str = "https://agent.example.com/oauth/callback";
const PUBLIC_BASE: &str = "https://tunnel-demo.scv.email";

#[derive(Debug)]
struct ParsedForm {
    method: String,
    action: String,
    inputs: Vec<(String, String)>,
    decisions: Vec<String>,
}

struct DiscoveredEndpoints {
    resource: String,
    public_base: String,
    registration_endpoint: String,
    authorization_endpoint: String,
    token_endpoint: String,
}

fn html_unescape(input: &str) -> String {
    input
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn attr_value(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let end = tag[start..].find('"')? + start;
    Some(html_unescape(&tag[start..end]))
}

fn parse_form(html: &str) -> ParsedForm {
    let form_start = html
        .find("<form")
        .expect("consent HTML must contain <form>");
    let form_open_end = html[form_start..].find('>').expect("form open tag end") + form_start;
    let form_open = &html[form_start..=form_open_end];
    let form_end = html[form_open_end..]
        .find("</form>")
        .expect("form close tag")
        + form_open_end;
    let inner = &html[form_open_end + 1..form_end];

    let method = attr_value(form_open, "method")
        .unwrap_or_else(|| "get".to_string())
        .to_ascii_lowercase();
    let action = attr_value(form_open, "action").expect("form action attribute");

    let mut inputs = Vec::new();
    let mut rest = inner;
    while let Some(pos) = rest.find("<input") {
        let after = &rest[pos..];
        let end = after.find('>').expect("input tag end");
        let tag = &after[..=end];
        if let Some(name) = attr_value(tag, "name") {
            let value = attr_value(tag, "value").unwrap_or_default();
            inputs.push((name, value));
        }
        rest = &after[end + 1..];
    }

    let mut decisions = Vec::new();
    let mut rest = inner;
    while let Some(pos) = rest.find("<button") {
        let after = &rest[pos..];
        let end = after.find('>').expect("button tag end");
        let tag = &after[..=end];
        if attr_value(tag, "name").as_deref() == Some("decision")
            && let Some(val) = attr_value(tag, "value")
        {
            decisions.push(val);
        }
        rest = &after[end + 1..];
    }

    ParsedForm {
        method,
        action,
        inputs,
        decisions,
    }
}

fn form_fields_for_submit(
    form: &ParsedForm,
    password: Option<&str>,
    decision: &str,
) -> Vec<(String, String)> {
    assert_eq!(form.method, "post", "consent form must use POST");
    assert!(
        form.decisions.iter().any(|d| d == decision),
        "consent form missing decision button {decision:?}: {:?}",
        form.decisions
    );
    let mut fields = Vec::with_capacity(form.inputs.len() + 1);
    for (name, value) in &form.inputs {
        if name == "password" {
            if let Some(secret) = password {
                fields.push((name.clone(), secret.to_string()));
            }
        } else {
            fields.push((name.clone(), value.clone()));
        }
    }
    fields.push(("decision".to_string(), decision.to_string()));
    fields
}

fn to_local_url(endpoint: &str, public_base: &str, local_base: &str) -> String {
    let public_base = public_base.trim_end_matches('/');
    if let Some(rest) = endpoint.strip_prefix(public_base) {
        format!("{local_base}{rest}")
    } else if endpoint.starts_with('/') {
        format!("{local_base}{endpoint}")
    } else {
        panic!("endpoint {endpoint:?} does not match public_base {public_base:?}")
    }
}

fn extract_resource_metadata_url(www_authenticate: &str) -> String {
    let marker = "resource_metadata=\"";
    let start = www_authenticate
        .find(marker)
        .expect("WWW-Authenticate must include resource_metadata")
        + marker.len();
    let end = www_authenticate[start..]
        .find('"')
        .expect("resource_metadata closing quote")
        + start;
    www_authenticate[start..end].to_string()
}

fn query_param(location: &str, key: &str) -> Option<String> {
    let query = location.split_once('?')?.1;
    let query = query.split_once('#').map_or(query, |(q, _)| q);
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=')?;
        if name == key {
            return Some(value.to_string());
        }
    }
    None
}

async fn discover(
    client: &reqwest::Client,
    local_base: &str,
    expected_public_base: &str,
) -> DiscoveredEndpoints {
    let unauth = client
        .post(format!("{local_base}/mcp"))
        .send()
        .await
        .expect("unauthenticated /mcp");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    let www_auth = unauth
        .headers()
        .get(WWW_AUTHENTICATE)
        .expect("WWW-Authenticate header")
        .to_str()
        .expect("WWW-Authenticate utf8");
    let prm_public = extract_resource_metadata_url(www_auth);
    let prm_url = to_local_url(&prm_public, expected_public_base, local_base);

    let prm: Value = client
        .get(&prm_url)
        .send()
        .await
        .expect("GET protected resource metadata")
        .json()
        .await
        .expect("protected resource metadata json");
    let resource = prm["resource"]
        .as_str()
        .expect("metadata resource")
        .to_string();
    let public_base = prm["authorization_servers"][0]
        .as_str()
        .expect("metadata authorization_servers[0]")
        .trim_end_matches('/')
        .to_string();
    assert_eq!(public_base, expected_public_base);

    let as_meta_url = to_local_url(
        &format!("{public_base}/.well-known/oauth-authorization-server"),
        &public_base,
        local_base,
    );
    let as_meta: Value = client
        .get(&as_meta_url)
        .send()
        .await
        .expect("GET authorization server metadata")
        .json()
        .await
        .expect("authorization server metadata json");

    DiscoveredEndpoints {
        resource,
        public_base,
        registration_endpoint: as_meta["registration_endpoint"]
            .as_str()
            .expect("registration_endpoint")
            .to_string(),
        authorization_endpoint: as_meta["authorization_endpoint"]
            .as_str()
            .expect("authorization_endpoint")
            .to_string(),
        token_endpoint: as_meta["token_endpoint"]
            .as_str()
            .expect("token_endpoint")
            .to_string(),
    }
}

async fn register_client(
    client: &reqwest::Client,
    discovered: &DiscoveredEndpoints,
    local_base: &str,
) -> String {
    let reg_url = to_local_url(
        &discovered.registration_endpoint,
        &discovered.public_base,
        local_base,
    );
    let resp = client
        .post(&reg_url)
        .json(&json!({
            "redirect_uris": [CALLBACK_URI],
            "client_name": "Remote Agent Client",
            "token_endpoint_auth_method": "none",
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
        }))
        .send()
        .await
        .expect("POST registration_endpoint");
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: Value = resp.json().await.expect("registration json");
    body["client_id"]
        .as_str()
        .expect("registered client_id")
        .to_string()
}

async fn get_consent_form(
    client: &reqwest::Client,
    discovered: &DiscoveredEndpoints,
    local_base: &str,
    client_id: &str,
    state: &str,
) -> ParsedForm {
    let auth_url = to_local_url(
        &discovered.authorization_endpoint,
        &discovered.public_base,
        local_base,
    );
    let resp = client
        .get(&auth_url)
        .query(&[
            ("client_id", client_id),
            ("redirect_uri", CALLBACK_URI),
            ("response_type", "code"),
            ("code_challenge", PKCE_CHALLENGE),
            ("code_challenge_method", "S256"),
            ("resource", discovered.resource.as_str()),
            ("state", state),
        ])
        .send()
        .await
        .expect("GET authorization_endpoint");
    assert_eq!(resp.status(), StatusCode::OK);
    let html = resp.text().await.expect("consent HTML");
    parse_form(&html)
}

#[tokio::test]
async fn full_remote_oauth_and_mcp_flow() {
    let server = TestServer::start_with_public_base_url(PUBLIC_BASE).await;
    let client = TestServer::http_client();
    let secret = server.register("muse");

    let discovered = discover(&client, &server.base_url, PUBLIC_BASE).await;
    let client_id = register_client(&client, &discovered, &server.base_url).await;
    let form = get_consent_form(&client, &discovered, &server.base_url, &client_id, "st-ok").await;

    assert_eq!(
        form.action,
        format!("{PUBLIC_BASE}/oauth/authorize"),
        "consent form action must use public_base_url"
    );

    let post_url = to_local_url(&form.action, &discovered.public_base, &server.base_url);
    let fields = form_fields_for_submit(&form, Some(&secret), "approve");
    let approval = client
        .post(&post_url)
        .form(&fields)
        .send()
        .await
        .expect("POST consent form approve");
    assert_eq!(
        approval.status(),
        StatusCode::FOUND,
        "parsed consent form approval must redirect"
    );
    let location = approval.headers()[LOCATION]
        .to_str()
        .expect("Location header");
    assert!(
        location.starts_with(CALLBACK_URI),
        "unexpected redirect location: {location}"
    );
    assert_eq!(query_param(location, "state").as_deref(), Some("st-ok"));
    let code = query_param(location, "code").expect("authorization code in redirect");
    assert!(!code.is_empty());

    let token_url = to_local_url(
        &discovered.token_endpoint,
        &discovered.public_base,
        &server.base_url,
    );
    let token_resp = client
        .post(&token_url)
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id.as_str()),
            ("code", code.as_str()),
            ("redirect_uri", CALLBACK_URI),
            ("code_verifier", PKCE_VERIFIER),
            ("resource", discovered.resource.as_str()),
        ])
        .send()
        .await
        .expect("POST token_endpoint");
    assert_eq!(token_resp.status(), StatusCode::OK);
    let token_body: Value = token_resp.json().await.expect("token json");
    let access_token = token_body["access_token"]
        .as_str()
        .expect("access_token")
        .to_string();

    let init_resp = client
        .post(format!("{}/mcp", server.base_url))
        .bearer_auth(&access_token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "oauth-flow-test", "version": "0"}
            }
        }))
        .send()
        .await
        .expect("POST /mcp initialize");
    assert_eq!(init_resp.status(), StatusCode::OK);
    let init_json: Value = init_resp.json().await.expect("initialize json");
    let instructions = init_json["result"]["instructions"]
        .as_str()
        .expect("initialize instructions");
    assert!(
        instructions.contains("scv-call-contract/2"),
        "missing contract version in instructions: {instructions}"
    );

    let list_resp = client
        .post(format!("{}/mcp", server.base_url))
        .bearer_auth(&access_token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }))
        .send()
        .await
        .expect("POST /mcp tools/list");
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json: Value = list_resp.json().await.expect("tools/list json");
    let tools = list_json["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert!(tools.iter().any(|t| t["name"] == "get_assignment"));
    assert!(tools.iter().any(|t| t["name"] == "submit_result"));

    server.cleanup();
}

#[tokio::test]
async fn consent_form_deny_redirects_with_access_denied() {
    let server = TestServer::start_with_public_base_url(PUBLIC_BASE).await;
    let client = TestServer::http_client();
    server.register("muse");

    let discovered = discover(&client, &server.base_url, PUBLIC_BASE).await;
    let client_id = register_client(&client, &discovered, &server.base_url).await;
    let form = get_consent_form(
        &client,
        &discovered,
        &server.base_url,
        &client_id,
        "st-deny",
    )
    .await;

    let post_url = to_local_url(&form.action, &discovered.public_base, &server.base_url);
    let fields = form_fields_for_submit(&form, None, "deny");
    let denial = client
        .post(&post_url)
        .form(&fields)
        .send()
        .await
        .expect("POST consent form deny");
    assert_eq!(denial.status(), StatusCode::FOUND);
    let location = denial.headers()[LOCATION]
        .to_str()
        .expect("Location header");
    assert!(location.starts_with(CALLBACK_URI));
    assert_eq!(
        query_param(location, "error").as_deref(),
        Some("access_denied")
    );
    assert_eq!(query_param(location, "state").as_deref(), Some("st-deny"));

    server.cleanup();
}

#[tokio::test]
async fn wrong_approval_secret_then_retry_on_returned_page_succeeds() {
    let server = TestServer::start_with_public_base_url(PUBLIC_BASE).await;
    let client = TestServer::http_client();
    let secret = server.register("muse");

    let discovered = discover(&client, &server.base_url, PUBLIC_BASE).await;
    let client_id = register_client(&client, &discovered, &server.base_url).await;
    let form = get_consent_form(
        &client,
        &discovered,
        &server.base_url,
        &client_id,
        "st-retry",
    )
    .await;

    let post_url = to_local_url(&form.action, &discovered.public_base, &server.base_url);
    let wrong_fields = form_fields_for_submit(&form, Some("wrong-secret"), "approve");
    let rejected = client
        .post(&post_url)
        .form(&wrong_fields)
        .send()
        .await
        .expect("POST wrong secret");
    assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
    let retry_html = rejected.text().await.expect("retry consent HTML");
    assert!(retry_html.contains("The approval key does not match."));

    let retry_form = parse_form(&retry_html);
    assert_eq!(retry_form.action, format!("{PUBLIC_BASE}/oauth/authorize"));
    let retry_post_url = to_local_url(
        &retry_form.action,
        &discovered.public_base,
        &server.base_url,
    );
    let ok_fields = form_fields_for_submit(&retry_form, Some(&secret), "approve");
    let approved = client
        .post(&retry_post_url)
        .form(&ok_fields)
        .send()
        .await
        .expect("POST retry secret");
    assert_eq!(approved.status(), StatusCode::FOUND);
    let location = approved.headers()[LOCATION]
        .to_str()
        .expect("Location header");
    assert_eq!(query_param(location, "state").as_deref(), Some("st-retry"));
    let code = query_param(location, "code").expect("authorization code after retry");

    let token_url = to_local_url(
        &discovered.token_endpoint,
        &discovered.public_base,
        &server.base_url,
    );
    let token_resp = client
        .post(&token_url)
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id.as_str()),
            ("code", code.as_str()),
            ("redirect_uri", CALLBACK_URI),
            ("code_verifier", PKCE_VERIFIER),
            ("resource", discovered.resource.as_str()),
        ])
        .send()
        .await
        .expect("POST token_endpoint after retry");
    assert_eq!(token_resp.status(), StatusCode::OK);
    let token_body: Value = token_resp.json().await.expect("token json");
    assert!(token_body["access_token"].as_str().is_some());

    server.cleanup();
}
