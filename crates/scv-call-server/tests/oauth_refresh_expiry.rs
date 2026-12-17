//! Regression test for issue #44: refreshing shortly before the refresh
//! family's expiry must not mint an access token that outlives the family.

mod common;

use serde_json::{Value, json};

use common::{PKCE_CHALLENGE, PKCE_VERIFIER, REDIRECT_URI, RESOURCE, TestServer};

#[tokio::test]
async fn refreshed_access_token_does_not_outlive_refresh_family() {
    let server = TestServer::start().await;
    let secret = server.register("dots");
    let client = TestServer::http_client();
    let base = &server.base_url;

    let registration: Value = client
        .post(format!("{base}/oauth/register"))
        .json(&json!({
            "redirect_uris": [REDIRECT_URI],
            "client_name": "refresh-expiry-test",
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
        .to_string();

    let page = client
        .get(format!("{base}/oauth/authorize"))
        .query(&[
            ("client_id", client_id.as_str()),
            ("redirect_uri", REDIRECT_URI),
            ("response_type", "code"),
            ("code_challenge", PKCE_CHALLENGE),
            ("code_challenge_method", "S256"),
            ("resource", RESOURCE),
        ])
        .send()
        .await
        .expect("authorize page")
        .text()
        .await
        .expect("authorize body");
    let marker = "name=\"csrf\" value=\"";
    let start = page.find(marker).expect("csrf input") + marker.len();
    let csrf = &page[start..start + page[start..].find('"').expect("csrf end")];

    let approval = client
        .post(format!("{base}/oauth/authorize"))
        .form(&[
            ("csrf", csrf),
            ("client_id", client_id.as_str()),
            ("redirect_uri", REDIRECT_URI),
            ("response_type", "code"),
            ("code_challenge", PKCE_CHALLENGE),
            ("code_challenge_method", "S256"),
            ("resource", RESOURCE),
            ("scope", "mcp"),
            ("password", secret.as_str()),
            ("decision", "approve"),
        ])
        .send()
        .await
        .expect("authorize approval");
    let location = approval.headers()[reqwest::header::LOCATION]
        .to_str()
        .expect("redirect location")
        .to_string();
    let code = location
        .split_once("code=")
        .expect("redirect code")
        .1
        .split('&')
        .next()
        .expect("code value")
        .to_string();

    let pair: Value = client
        .post(format!("{base}/oauth/token"))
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
        .expect("code exchange")
        .json()
        .await
        .expect("token body");
    let refresh_token = pair["refresh_token"]
        .as_str()
        .expect("refresh token")
        .to_string();

    // Move the family's expiry to one hour from now, as if the client had
    // waited almost the whole 30-day family life before refreshing.
    let oauth_path = server.state_dir.join("oauth.json");
    let mut data: Value =
        serde_json::from_slice(&std::fs::read(&oauth_path).expect("read oauth.json"))
            .expect("parse oauth.json");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time")
        .as_secs();
    let family_expiry = now + 3600;
    for record in data["refresh_tokens"]
        .as_object_mut()
        .expect("refresh_tokens object")
        .values_mut()
    {
        record["expires_at"] = json!(family_expiry);
    }
    // The original access token is long expired by then; prune it on the
    // next update so only the refreshed token remains to be checked.
    for record in data["access_tokens"]
        .as_object_mut()
        .expect("access_tokens object")
        .values_mut()
    {
        record["expires_at"] = json!(now);
    }
    std::fs::write(
        &oauth_path,
        serde_json::to_vec(&data).expect("encode oauth.json"),
    )
    .expect("write oauth.json");

    let refreshed: Value = client
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id.as_str()),
            ("refresh_token", refresh_token.as_str()),
            ("resource", RESOURCE),
        ])
        .send()
        .await
        .expect("refresh exchange")
        .json()
        .await
        .expect("refreshed token body");

    let expires_in = refreshed["expires_in"].as_u64().expect("expires_in");
    assert!(
        expires_in <= 3600,
        "access token outlives its refresh family: expires_in={expires_in}"
    );

    let data: Value = serde_json::from_slice(&std::fs::read(&oauth_path).expect("read oauth.json"))
        .expect("parse oauth.json");
    for record in data["access_tokens"]
        .as_object()
        .expect("access_tokens object")
        .values()
    {
        let expires_at = record["expires_at"].as_u64().expect("access expires_at");
        assert!(
            expires_at <= family_expiry,
            "stored access token expires at {expires_at}, after family expiry {family_expiry}"
        );
    }
    server.cleanup();
}
