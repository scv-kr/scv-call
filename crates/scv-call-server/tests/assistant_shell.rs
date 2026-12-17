mod common;

use common::{TestServer, fetch_token, mcp, tool};
use scv_call_core::ShellMode;
use serde_json::{Value, json};

const SHELL_TOOLS: [&str; 3] = ["run_command", "process", "delegate"];

#[tokio::test]
async fn shell_switch_filters_catalog_and_rejects_calls_for_existing_bearer() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    server.store.set_delegation(true).unwrap();
    let token = fetch_token(&client, &server.base_url, &secret).await;
    let workspace = server.workspace("shell-switch");
    let task = server.create_edit_task("alpha", workspace).await;
    let list = |id| {
        mcp(
            &client,
            &server.base_url,
            &token,
            id,
            "tools/list",
            json!({}),
        )
    };
    fn has(response: &Value, name: &str) -> bool {
        response["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == name)
    }
    let before = list(1).await;
    for name in SHELL_TOOLS {
        assert!(has(&before, name));
    }

    server
        .store
        .set_assistant_shell("alpha", ShellMode::Off)
        .unwrap();
    let after = list(2).await;
    assert!(has(&after, "run_check"));
    for (idx, name) in SHELL_TOOLS.into_iter().enumerate() {
        assert!(!has(&after, name));
        let (failed, payload) = tool(
            &client,
            &server.base_url,
            &token,
            3 + idx as i64,
            name,
            json!({"task_id": task.id}),
        )
        .await;
        assert!(failed, "{payload}");
        assert_eq!(payload["error"]["code"], "shell_disabled");
        assert!(
            payload["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Ask the owner")
        );
    }
    let (failed, assignment) = tool(
        &client,
        &server.base_url,
        &token,
        7,
        "get_assignment",
        json!({}),
    )
    .await;
    assert!(!failed, "{assignment}");
    for name in SHELL_TOOLS {
        assert!(
            !assignment["tools"]
                .as_array()
                .unwrap()
                .contains(&json!(name))
        );
    }
    let (failed, check) = tool(
        &client,
        &server.base_url,
        &token,
        8,
        "run_check",
        json!({
            "task_id":task.id, "name":"not-configured"
        }),
    )
    .await;
    assert!(failed, "{check}");
    assert_eq!(check["error"]["code"], "unknown_check");

    server
        .store
        .set_assistant_shell("alpha", ShellMode::On)
        .unwrap();
    let reenabled = list(9).await;
    for name in SHELL_TOOLS {
        assert!(has(&reenabled, name));
    }
}
