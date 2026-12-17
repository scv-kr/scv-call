//! Regression test for issue #44: the `read_files` 1 MiB response cap must
//! include the `owner_updates` wrapper added to every tool reply, so a
//! payload that exactly fills the cap does not exceed it once wrapped.

mod common;

use serde_json::{Value, json};

use common::{TestServer, fetch_token, mcp, tool};

const CAP: usize = 1024 * 1024;

#[tokio::test]
async fn read_files_response_stays_within_cap_including_owner_updates() {
    let server = TestServer::start().await;
    let secret = server.register("dots");
    let client = TestServer::http_client();
    let ws = server.workspace("cap");
    // Size the file so its entry, plus the `{"files":[...]}` wrapper the
    // batch accounting reserves, exactly fills the cap. Before the fix the
    // entry was accepted and the `owner_updates` field then pushed the
    // returned text past the cap.
    let entry_overhead = json!({
        "path": "big.txt",
        "content": "",
        "total_lines": 1,
        "truncated": false,
    })
    .to_string()
    .len();
    let content_len = CAP - 12 - 1 - entry_overhead;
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
    assert_eq!(payload["owner_updates"], json!([]));
    server.cleanup();
}
