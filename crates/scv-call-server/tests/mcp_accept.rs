mod common;

use common::TestServer;
use reqwest::{StatusCode, header};

#[tokio::test]
async fn browser_hint_respects_case_insensitive_accept_weight() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let url = format!("{}/mcp", server.base_url);

    for (accept, expects_html) in [
        ("text/html;q=0", false),
        ("text/html;Q=0", false),
        ("text/html;Q=0.5", true),
        ("text/html", true),
    ] {
        let response = client
            .get(&url)
            .header(header::ACCEPT, accept)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers()[header::ALLOW], "POST");
        let is_html = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|header| header.to_str().ok())
            .is_some_and(|content_type| content_type.starts_with("text/html"));
        assert_eq!(is_html, expects_html, "Accept: {accept}");
        let body = response.text().await.unwrap();
        if expects_html {
            assert!(body.contains("MCP server"), "{body}");
        } else {
            assert!(body.is_empty(), "{body}");
        }
    }
    server.cleanup();
}
