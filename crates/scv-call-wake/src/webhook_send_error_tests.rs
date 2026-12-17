use super::{allow_local_transport, send, send_error};
use crate::mcp_events::Subscription;
use base64::Engine as _;
use serde_json::json;

#[tokio::test]
async fn send_error_does_not_print_callback_url() {
    // Port 1 on loopback refuses the connection, so reqwest returns an error
    // whose Display names the request URL, query included.
    let err = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post("http://127.0.0.1:1/cb/path-token?sig=callback-secret")
        .send()
        .await
        .expect_err("nothing listens on port 1");
    assert!(format!("{err}").contains("callback-secret"));
    let text = format!("{:#}", send_error(err));
    assert!(!text.contains("callback-secret"), "{text}");
    assert!(!text.contains("path-token"), "{text}");
}

#[tokio::test]
async fn send_transport_error_does_not_expose_callback_url() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let url = format!("https://localhost:{port}/cb/path-token?token=SECRET");
    allow_local_transport(&url);
    let sub: Subscription = serde_json::from_value(json!({
        "id": "sub_send_error",
        "url": &url,
        "secret": format!(
            "whsec_{}",
            base64::engine::general_purpose::STANDARD.encode([9u8; 32])
        ),
        "expires": 0,
        "revision": "rev_send_error",
    }))
    .unwrap();
    let Err(err) = send(&sub, "msg_send_error", "{}").await else {
        panic!("nothing listens on the closed port");
    };
    let text = format!("display={err}\nalternate={err:#}\ndebug={err:?}");
    assert!(!text.contains("SECRET"), "{text}");
    assert!(!text.contains(url.as_str()), "{text}");
    assert!(!text.contains("path-token"), "{text}");
}
