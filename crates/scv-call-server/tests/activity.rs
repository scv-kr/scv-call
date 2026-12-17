mod common;

use scv_call_app::ActivityKind;
use serde_json::json;

use common::{TestServer, fetch_token, tool};

#[tokio::test]
async fn post_message_enforces_ownership_and_activity_log_hides_file_contents_and_secrets() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let dots_secret = server.register("dots");
    let other_secret = server.register("other");

    let ws = server.workspace("activity");
    std::fs::write(ws.join("mul.py"), "def mul(a, b): return a * b\n").unwrap();
    let task = server.create_edit_task("dots", ws).await;

    let dots_bearer = fetch_token(&client, &server.base_url, &dots_secret).await;
    let other_bearer = fetch_token(&client, &server.base_url, &other_secret).await;

    let (failed, _) = tool(
        &client,
        &server.base_url,
        &dots_bearer,
        1,
        "get_assignment",
        json!({}),
    )
    .await;
    assert!(!failed);

    let sent = server
        .app
        .send_message(&task.id, "Still working?\n".into())
        .unwrap();
    assert_eq!(sent.state, scv_call_core::TaskState::Accepted);

    // Another assistant cannot post_message to dots's task.
    let (failed, err) = tool(
        &client,
        &server.base_url,
        &other_bearer,
        2,
        "post_message",
        json!({"task_id": task.id, "text": "intruder note"}),
    )
    .await;
    assert!(failed);
    assert_eq!(err["error"]["code"], "not_claimed");
    assert_eq!(err["owner_updates"], json!([]));

    // Claiming assistant can post_message, read_files, write_file, submit_result.
    let (failed, read) = tool(
        &client,
        &server.base_url,
        &dots_bearer,
        3,
        "read_files",
        json!({"task_id": task.id, "paths": ["mul.py"]}),
    )
    .await;
    assert!(!failed);
    assert_eq!(read["owner_updates"][0]["text"], "Still working?\n");
    assert_eq!(read["owner_updates"][0]["seq"], sent.seq);

    let (failed, _) = tool(
        &client,
        &server.base_url,
        &dots_bearer,
        4,
        "write_file",
        json!({"task_id": task.id, "path": "mul.py", "content": "SECRET_FILE_BODY_12345\n"}),
    )
    .await;
    assert!(!failed);

    let (failed, _) = tool(
        &client,
        &server.base_url,
        &dots_bearer,
        5,
        "post_message",
        json!({"task_id": task.id, "text": "Updated mul.py and checking"}),
    )
    .await;
    assert!(!failed);

    let page = server.app.messages(&task.id, 0).unwrap();
    assert_eq!(page.messages.len(), 2);
    assert_eq!(page.messages[0].actor, "owner");
    assert_eq!(page.messages[1].actor, "assistant");
    assert_eq!(page.messages[1].text, "Updated mul.py and checking");
    assert_eq!(page.next_seq, sent.seq + 1);
    assert!(!page.more);
    let (failed, claim) = tool(
        &client,
        &server.base_url,
        &dots_bearer,
        50,
        "get_assignment",
        json!({}),
    )
    .await;
    assert!(!failed);
    assert_eq!(claim["owner_updates"], json!([]));
    server.app.send_message(&task.id, "ETA?".into()).unwrap();
    let (failed, claim) = tool(
        &client,
        &server.base_url,
        &dots_bearer,
        51,
        "get_assignment",
        json!({}),
    )
    .await;
    assert!(!failed);
    assert_eq!(claim["owner_updates"][0]["text"], "ETA?");

    // Over 4000 chars is rejected with too_large.
    let too_long = "x".repeat(4001);
    let (failed, err) = tool(
        &client,
        &server.base_url,
        &dots_bearer,
        6,
        "post_message",
        json!({"task_id": task.id, "text": too_long}),
    )
    .await;
    assert!(failed);
    assert_eq!(err["error"]["code"], "too_large");

    server.app.send_message(&task.id, "Done?".into()).unwrap();
    let (failed, submitted) = tool(
        &client,
        &server.base_url,
        &dots_bearer,
        7,
        "submit_result",
        json!({"task_id": task.id, "summary": "all done", "checks": []}),
    )
    .await;
    assert!(!failed);

    assert_eq!(
        submitted["owner_updates"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["text"],
        "Done?"
    );

    let activity_file = server
        .state_dir
        .join("activity")
        .join(format!("{}.jsonl", task.id));
    let raw = std::fs::read_to_string(&activity_file).expect("activity jsonl exists");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&activity_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    assert!(!raw.contains("SECRET_FILE_BODY_12345"));
    assert!(!raw.contains(&dots_secret));
    assert!(!raw.contains(&dots_bearer));
    assert!(!raw.contains("intruder note"));

    let entries = server.app.task_activity(&task.id, 0).unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.kind == ActivityKind::Tool && e.text == "read_files mul.py")
    );
    assert!(
        entries
            .iter()
            .any(|e| e.kind == ActivityKind::Tool && e.text == "write_file mul.py")
    );
    assert!(
        entries
            .iter()
            .any(|e| e.kind == ActivityKind::Message && e.text == "Updated mul.py and checking")
    );
    assert!(
        entries
            .iter()
            .any(|e| e.kind == ActivityKind::Result && e.text == "all done")
    );

    server.cleanup();
}

#[tokio::test]
async fn resumed_get_assignment_records_tool_activity_once() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let ws = server.workspace("resumed-activity");
    let task = server.create_edit_task("alpha", ws).await;

    let bearer = fetch_token(&client, &server.base_url, &secret).await;
    let (failed, first) = tool(
        &client,
        &server.base_url,
        &bearer,
        1,
        "get_assignment",
        json!({}),
    )
    .await;
    assert!(!failed, "first claim must succeed: {first}");
    let (failed, second) = tool(
        &client,
        &server.base_url,
        &bearer,
        2,
        "get_assignment",
        json!({}),
    )
    .await;
    assert!(!failed, "resumed claim must succeed: {second}");
    assert_eq!(first["task"]["id"].as_str(), Some(task.id.as_str()));
    assert_eq!(second["task"]["id"].as_str(), Some(task.id.as_str()));

    let entries = server.app.task_activity(&task.id, 0).unwrap();
    let tool_claims = entries
        .iter()
        .filter(|entry| entry.kind == ActivityKind::Tool && entry.text == "get_assignment")
        .count();
    assert_eq!(
        tool_claims, 1,
        "resumed claim must not log a second tool entry"
    );

    server.cleanup();
}
