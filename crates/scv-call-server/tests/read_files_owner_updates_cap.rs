//! Regression test for issue #65 finding 5: pending owner updates appended
//! to a `read_files` reply must count against the 1 MiB response cap.

mod common;

use serde_json::{Value, json};

use common::{TestServer, fetch_token, mcp, tool};

const CAP: usize = 1024 * 1024;

#[tokio::test]
async fn read_files_cap_accounts_for_pending_owner_updates() {
    let server = TestServer::start().await;
    let secret = server.register("dots");
    let client = TestServer::http_client();
    let ws = server.workspace("cap-updates");
    // Size the file so its entry plus the empty-`owner_updates` wrapper
    // (31 bytes of wrapper, 1 byte of entry separator accounting) just
    // fills the cap; a pending owner update must then displace
    // file content instead of pushing the reply over the cap.
    let entry_overhead = json!({
        "path": "big.txt",
        "content": "",
        "total_lines": 1,
        "truncated": false,
    })
    .to_string()
    .len();
    let content_len = CAP - 32 - entry_overhead;
    std::fs::write(ws.join("big.txt"), "x".repeat(content_len)).expect("seed big file");
    let task = server.create_edit_task("dots", ws).await;
    let bearer = fetch_token(&client, &server.base_url, &secret).await;
    let (failed, assignment) = tool(
        &client,
        &server.base_url,
        &bearer,
        1,
        "get_assignment",
        json!({}),
    )
    .await;
    assert!(!failed, "claim must succeed: {assignment}");

    server
        .app
        .send_message(&task.id, "owner note while reading".into())
        .expect("send owner message");

    let reply = mcp(
        &client,
        &server.base_url,
        &bearer,
        2,
        "tools/call",
        json!({
            "name": "read_files",
            "arguments": {"task_id": task.id, "paths": ["big.txt"]},
        }),
    )
    .await;
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text");
    assert!(
        text.len() <= CAP,
        "response exceeded 1 MiB cap: {} bytes",
        text.len()
    );
    let payload: Value = serde_json::from_str(text).expect("tool text is json");
    let updates = payload["owner_updates"].as_array().expect("owner_updates");
    assert_eq!(updates.len(), 1, "owner update delivered: {payload}");
    assert_eq!(updates[0]["text"], "owner note while reading");
    server.cleanup();
}
