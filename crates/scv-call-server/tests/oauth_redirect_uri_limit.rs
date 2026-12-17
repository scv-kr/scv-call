//! Regression test for issue #44: registration errors must state the real
//! redirect URI limit (ten, per MAX_REDIRECT_URIS), not five.

mod common;

use serde_json::{Value, json};

use common::TestServer;

#[tokio::test]
async fn redirect_uri_limit_error_says_one_to_ten() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let base = &server.base_url;

    for uris in [
        Vec::new(),
        (0..11)
            .map(|i| format!("https://client.example.test/callback{i}"))
            .collect(),
    ] {
        let body: Value = client
            .post(format!("{base}/oauth/register"))
            .json(&json!({
                "redirect_uris": uris,
                "client_name": "redirect-limit-test",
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
        assert_eq!(
            body["error_description"], "Register one to ten redirect URIs",
            "unexpected registration error: {body}"
        );
    }

    // Ten URIs are within the limit the message states.
    let uris: Vec<String> = (0..10)
        .map(|i| format!("https://client.example.test/callback{i}"))
        .collect();
    let response = client
        .post(format!("{base}/oauth/register"))
        .json(&json!({
            "redirect_uris": uris,
            "client_name": "redirect-limit-test",
            "token_endpoint_auth_method": "none",
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
        }))
        .send()
        .await
        .expect("register client with ten URIs");
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    server.cleanup();
}
