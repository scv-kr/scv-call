#![cfg(target_os = "linux")]

mod common;

use common::{TestServer, fetch_token, mcp, tool};
use scv_call_core::ShellMode;
use serde_json::json;
use std::fs;

#[tokio::test]
async fn sandboxed_run_command_denies_outside_read_and_records_boundary_denial() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("muse");
    server
        .store
        .set_assistant_shell("muse", ShellMode::Sandboxed)
        .unwrap();
    let bearer = fetch_token(&client, &server.base_url, &secret).await;
    server.store.set_delegation(true).unwrap();
    let list = mcp(
        &client,
        &server.base_url,
        &bearer,
        10,
        "tools/list",
        json!({}),
    )
    .await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    for name in ["run_command", "process", "delegate"] {
        assert!(
            names.contains(&name),
            "sandboxed tool list missing {name}: {names:?}"
        );
    }
    let workspace = server.workspace("sandbox");
    fs::write(workspace.join("inside.txt"), "inside").unwrap();
    let outside = server.state_dir.join("outside.txt");
    fs::write(&outside, "outside-secret-content").unwrap();
    let task = server.create_edit_task("muse", workspace).await;
    let (failed, assignment) = tool(
        &client,
        &server.base_url,
        &bearer,
        1,
        "get_assignment",
        json!({}),
    )
    .await;
    assert!(!failed, "{assignment}");

    let (failed, inside) = tool(
        &client,
        &server.base_url,
        &bearer,
        2,
        "run_command",
        json!({"task_id": task.id, "command": "cat inside.txt"}),
    )
    .await;
    if failed && inside["error"]["code"] == "sandbox_unavailable" {
        server.cleanup();
        return;
    }
    assert!(!failed, "{inside}");
    assert_eq!(inside["exit_code"], 0, "{inside}");
    assert_eq!(inside["stdout"], "inside");

    let outside_arg = outside.display().to_string();
    let (failed, denied) = tool(
        &client,
        &server.base_url,
        &bearer,
        3,
        "run_command",
        json!({
            "task_id": task.id,
            "command": format!("cat '{}'", outside_arg),
        }),
    )
    .await;
    assert!(!failed, "{denied}");
    assert_ne!(denied["exit_code"], 0, "{denied}");
    assert!(
        denied["stdout"]
            .as_str()
            .unwrap()
            .contains("Permission denied")
            || denied["stderr"]
                .as_str()
                .unwrap()
                .contains("Permission denied"),
        "{denied}"
    );
    assert!(
        !denied.to_string().contains("outside-secret-content"),
        "{denied}"
    );

    let expected = format!("boundary denied: {outside_arg}");
    let entries = server.app.task_activity(&task.id, 0).unwrap();
    assert!(
        entries.iter().any(|entry| {
            entry.kind == scv_call_app::ActivityKind::Tool && entry.text == expected
        }),
        "missing {expected}: {entries:?}"
    );
    server.cleanup();
}
