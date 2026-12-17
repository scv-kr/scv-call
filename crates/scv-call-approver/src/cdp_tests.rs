use super::evaluate;

#[tokio::test]
async fn evaluate_rejects_userinfo_bypass_urls() {
    for url in [
        "ws://127.0.0.1:@evil.invalid/devtools/page/1",
        "ws://localhost:pass@evil.invalid/devtools/page/1",
        "ws://127.0.0.1:9222@evil.invalid/devtools/page/1",
    ] {
        let err = evaluate(url, "1")
            .await
            .expect_err("non-loopback userinfo URL must be rejected");
        assert!(
            err.to_string()
                .contains("refusing non-loopback debugger url"),
            "url {url} bypassed loopback guard: {err}"
        );
    }
}
