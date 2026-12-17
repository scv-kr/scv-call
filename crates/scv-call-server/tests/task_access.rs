//! Cross-assistant isolation and workspace path confinement.
//!
//! Covers: `read_files`/`submit_result` against another assistant's task fail
//! with `isError` and "task is not claimed by this assistant", and `../` or
//! absolute paths fail with "path outside workspace".

mod common;

use serde_json::json;

use common::{TestServer, fetch_token, tool};

#[tokio::test]
async fn other_assistant_task_is_not_claimed() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let alpha_secret = server.register("alpha");
    server.register("bravo");

    let ws = server.workspace("cross");
    std::fs::write(ws.join("notes.txt"), "hello\n").expect("seed file");
    let task = server.create_edit_task("bravo", ws).await;

    let bearer = fetch_token(&client, &server.base_url, &alpha_secret).await;

    let (failed, payload) = tool(
        &client,
        &server.base_url,
        &bearer,
        1,
        "read_files",
        json!({"task_id": task.id, "paths": ["notes.txt"]}),
    )
    .await;
    assert!(failed, "cross-assistant read must set isError");
    assert_eq!(
        payload["error"]["code"], "not_claimed",
        "unexpected payload: {payload}"
    );
    assert_eq!(
        payload["error"]["message"], "task is not claimed by this assistant",
        "unexpected payload: {payload}"
    );

    let (failed, payload) = tool(
        &client,
        &server.base_url,
        &bearer,
        2,
        "submit_result",
        json!({"task_id": task.id, "summary": "nope", "checks": []}),
    )
    .await;
    assert!(failed, "cross-assistant submit must set isError");
    assert_eq!(
        payload["error"]["code"], "not_claimed",
        "unexpected payload: {payload}"
    );
    assert_eq!(
        payload["error"]["message"], "task is not claimed by this assistant",
        "unexpected payload: {payload}"
    );
    server.cleanup();
}

#[tokio::test]
async fn path_escape_is_rejected() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");

    let ws = server.workspace("escape");
    std::fs::write(ws.join("notes.txt"), "hello\n").expect("seed file");
    let task = server.create_edit_task("alpha", ws).await;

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
    assert_eq!(assignment["task"]["id"].as_str(), Some(task.id.as_str()));

    for (id, path) in [(2i64, "../escape.txt"), (3i64, "/etc/hostname")] {
        let (failed, payload) = tool(
            &client,
            &server.base_url,
            &bearer,
            id,
            "read_files",
            json!({"task_id": task.id, "paths": [path]}),
        )
        .await;
        // read_files reports per-file errors inline.
        assert!(!failed, "unexpected failure for {path}: {payload}");
        assert_eq!(
            payload["files"][0]["error"]["code"], "outside_root",
            "unexpected payload for {path}: {payload}"
        );
        assert_eq!(
            payload["files"][0]["error"]["message"], "path outside workspace",
            "unexpected payload for {path}: {payload}"
        );
    }
    server.cleanup();
}
