//! Assignment stickiness and the reduced `submit_result` payload.
//!
//! Covers: two `get_assignment` calls return the same task, and a successful
//! `submit_result` carries exactly `task_id`/`state`/`checks(name,status)`
//! with no detail or workspace path.

mod common;

use serde_json::json;

use common::{TestServer, fetch_token, tool};

#[tokio::test]
async fn repeated_get_assignment_returns_same_task() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let ws = server.workspace("sticky");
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
    assert!(!failed, "second claim must succeed: {second}");
    assert_eq!(
        first["task"]["id"].as_str(),
        Some(task.id.as_str()),
        "first claim returns the task"
    );
    assert_eq!(
        second["task"]["id"].as_str(),
        Some(task.id.as_str()),
        "second claim returns the same task"
    );
    server.cleanup();
}

#[tokio::test]
async fn submit_result_returns_reduced_payload() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let ws = server.workspace("shape");
    let task = server.create_edit_task("alpha", ws).await;

    let bearer = fetch_token(&client, &server.base_url, &secret).await;
    let (failed, _) = tool(
        &client,
        &server.base_url,
        &bearer,
        1,
        "get_assignment",
        json!({}),
    )
    .await;
    assert!(!failed, "claim must succeed before submit");

    let (failed, payload) = tool(
        &client,
        &server.base_url,
        &bearer,
        2,
        "submit_result",
        json!({
            "task_id": task.id,
            "summary": "done-summary-shape",
            "checks": [{"name": "build", "outcome": "passed", "detail": "all green detail"}],
        }),
    )
    .await;
    assert!(!failed, "submit must succeed: {payload}");

    let mut keys: Vec<&str> = payload
        .as_object()
        .expect("object payload")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["checks", "owner_updates", "state", "task_id"],
        "payload keys: {payload}"
    );
    assert_eq!(payload["task_id"].as_str(), Some(task.id.as_str()));
    assert_eq!(payload["state"], "completed");

    let checks = payload["checks"].as_array().expect("checks array");
    assert_eq!(checks.len(), 1, "checks: {checks:?}");
    let mut check_keys: Vec<&str> = checks[0]
        .as_object()
        .expect("check object")
        .keys()
        .map(String::as_str)
        .collect();
    check_keys.sort_unstable();
    assert_eq!(check_keys, ["name", "status"], "check keys: {checks:?}");
    assert_eq!(checks[0]["name"], "build");
    assert!(
        checks[0]["status"].is_string(),
        "status is a string: {checks:?}"
    );

    let raw = serde_json::to_string(&payload).expect("serialize payload");
    assert!(!raw.contains("detail"), "no check detail leaks: {raw}");
    assert!(
        !raw.contains("done-summary-shape"),
        "no summary echo: {raw}"
    );
    assert!(!raw.contains("ws-shape"), "no workspace path leaks: {raw}");
    server.cleanup();
}

#[tokio::test]
async fn submit_result_branch_warning_matches_persisted_result_and_activity() {
    use scv_call_core::{activity::ActivityKind, rules::RulesUpdate};
    use std::{path::Path, process::Command};

    fn git(workspace: &Path, args: &[&str]) {
        let result = Command::new("git")
            .current_dir(workspace)
            .args(args)
            .output()
            .expect("run git");
        assert!(result.status.success(), "{result:?}");
    }

    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let bearer = fetch_token(&client, &server.base_url, &secret).await;

    for (name, branch_rule, checkout, expected) in [
        (
            "mismatch",
            Some("dot"),
            Some("other/dot"),
            Some(r#"Branch mismatch: expected "dot", found "other/dot"."#),
        ),
        (
            "detached",
            Some("dot"),
            Some("detached"),
            Some(r#"Branch mismatch: expected "dot", but HEAD is detached."#),
        ),
        ("matching", Some("other/dot"), Some("other/dot"), None),
        ("no-rule", None, Some("other/dot"), None),
        ("non-git", Some("dot"), None, None),
    ] {
        server
            .store
            .set_assistant_rules(
                "alpha",
                RulesUpdate {
                    branch: Some(branch_rule.map(str::to_owned)),
                    ..Default::default()
                },
            )
            .unwrap();
        let workspace = if checkout.is_some() {
            let workspace = server.workspace(name);
            git(&workspace, &["symbolic-ref", "HEAD", "refs/heads/dot"]);
            workspace
        } else {
            let workspace = server.state_dir.join("non-git");
            std::fs::create_dir(&workspace).unwrap();
            workspace
        };
        let task = server.create_edit_task("alpha", workspace.clone()).await;
        let (failed, claim) = tool(
            &client,
            &server.base_url,
            &bearer,
            1,
            "get_assignment",
            json!({}),
        )
        .await;
        assert!(!failed, "{name}: {claim}");
        assert_eq!(claim["task"]["id"], task.id);
        assert!(claim.get("warnings").is_none(), "{name}: {claim}");

        // Change HEAD after claiming: only the branch at submission matters.
        match checkout {
            Some("detached") => {
                git(
                    &workspace,
                    &[
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.com",
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "--allow-empty",
                        "-m",
                        "fixture",
                    ],
                );
                git(&workspace, &["checkout", "--detach", "HEAD"]);
            }
            Some("other/dot") => git(
                &workspace,
                &["symbolic-ref", "HEAD", "refs/heads/other/dot"],
            ),
            Some(other) => panic!("unknown fixture: {other}"),
            None => {}
        }

        let summary = "result ".repeat(100);
        let (failed, reply) = tool(
            &client,
            &server.base_url,
            &bearer,
            2,
            "submit_result",
            json!({"task_id": task.id, "summary": summary, "checks": []}),
        )
        .await;
        assert!(!failed, "{name}: {reply}");
        assert_eq!(reply["state"], "completed", "{name}");
        let saved = server.store.get(&task.id).unwrap().result.unwrap();
        assert_eq!(saved.summary, summary);
        let activity = server.app.task_activity_since(&task.id, 0).unwrap().0;
        let activity_result = activity
            .iter()
            .find(|e| e.kind == ActivityKind::Result)
            .unwrap();
        if let Some(warning) = expected {
            assert_eq!(reply["warnings"], json!([warning]), "{name}");
            assert_eq!(saved.warnings, [warning], "{name}");
            assert_eq!(activity_result.text.lines().next(), Some(warning), "{name}");
        } else {
            assert!(reply.get("warnings").is_none(), "{name}: {reply}");
            assert!(saved.warnings.is_empty(), "{name}");
            assert!(activity_result.text.starts_with("result "), "{name}");
        }
    }
    server.cleanup();
}
