//! `run_check` integration coverage against the C6 contract.
//!
//! The server runs developer-registered checks for claimed edit tasks:
//! running and finished replies include output and elapsed_secs.
//! A running reply carries a bounded output preview, and re-attaching
//! with the same name joins the same execution. At `submit_result` every
//! registered check is reported from the server record, so an
//! assistant-supplied report for a registered name is replaced.
//!
//! A check that is still running refuses `submit_result` with
//! `{"error":"check still running"}` and leaves the task Accepted.

mod common;

use std::time::Duration;

use scv_call_core::{CheckOutcome, TaskKind, TaskState};
use serde_json::json;

use common::{TestServer, fetch_token, tool};

#[tokio::test]
async fn passing_check_reports_output() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let ws = server.workspace("pass");
    server.set_check(&ws, "build", &["sh", "-c", "echo hi; exit 0"]);
    let task = server.create_task("alpha", TaskKind::Edit, ws).await;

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
    assert!(!failed, "claim must succeed");

    let (failed, payload) = tool(
        &client,
        &server.base_url,
        &bearer,
        2,
        "run_check",
        json!({"task_id": task.id, "name": "build"}),
    )
    .await;
    assert!(!failed, "run_check must succeed: {payload}");
    assert_eq!(payload["name"], "build");
    assert_eq!(payload["status"], "passed");
    assert!(
        payload["output"]
            .as_str()
            .is_some_and(|out| out.contains("hi")),
        "output carries the check output: {payload}"
    );
    server.cleanup();
}

#[tokio::test]
async fn nonzero_exit_is_failed_with_code_detail() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let ws = server.workspace("fail");
    server.set_check(&ws, "build", &["sh", "-c", "exit 3"]);
    let task = server.create_task("alpha", TaskKind::Edit, ws).await;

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
    assert!(!failed, "claim must succeed");

    let (failed, payload) = tool(
        &client,
        &server.base_url,
        &bearer,
        2,
        "run_check",
        json!({"task_id": task.id, "name": "build"}),
    )
    .await;
    assert!(!failed, "run_check itself must succeed: {payload}");
    assert_eq!(payload["name"], "build");
    assert_eq!(payload["status"], "failed");
    assert_eq!(payload["detail"], "exit code 3");
    server.cleanup();
}

#[tokio::test]
async fn review_task_run_check_is_read_only() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let ws = server.workspace("review");
    server.set_check(&ws, "build", &["sh", "-c", "echo hi; exit 0"]);
    let task = server.create_task("alpha", TaskKind::Review, ws).await;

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
    assert!(!failed, "claim must succeed");

    let (failed, payload) = tool(
        &client,
        &server.base_url,
        &bearer,
        2,
        "run_check",
        json!({"task_id": task.id, "name": "build"}),
    )
    .await;
    assert!(failed, "review run_check must set isError");
    assert_eq!(
        payload["error"]["code"], "read_only",
        "unexpected payload: {payload}"
    );
    assert_eq!(
        payload["error"]["message"], "workspace is read-only",
        "unexpected payload: {payload}"
    );
    server.cleanup();
}

#[tokio::test]
async fn unregistered_check_name_is_rejected() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let ws = server.workspace("unknown");
    let task = server.create_task("alpha", TaskKind::Edit, ws).await;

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
    assert!(!failed, "claim must succeed");

    let (failed, payload) = tool(
        &client,
        &server.base_url,
        &bearer,
        2,
        "run_check",
        json!({"task_id": task.id, "name": "nope-missing"}),
    )
    .await;
    assert!(failed, "unknown check must set isError");
    assert_eq!(
        payload["error"]["code"], "unknown_check",
        "unexpected payload: {payload}"
    );
    assert_eq!(
        payload["error"]["message"], "unknown check",
        "unexpected payload: {payload}"
    );
    server.cleanup();
}

#[tokio::test]
async fn unrun_registered_check_is_not_run_in_stored_result() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let ws = server.workspace("unrun");
    server.set_check(&ws, "build", &["sh", "-c", "echo hi; exit 0"]);
    let task = server.create_task("alpha", TaskKind::Edit, ws).await;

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
    assert!(!failed, "claim must succeed");

    let (failed, _) = tool(
        &client,
        &server.base_url,
        &bearer,
        2,
        "submit_result",
        json!({"task_id": task.id, "summary": "done", "checks": []}),
    )
    .await;
    assert!(!failed, "submit must succeed");

    let stored = server.store.get(&task.id).expect("get stored task");
    let result = stored.result.expect("stored result");
    let report = result
        .checks
        .iter()
        .find(|check| check.name == "build")
        .expect("build in stored result");
    assert_eq!(report.outcome, CheckOutcome::NotRun);
    server.cleanup();
}

#[tokio::test]
async fn forged_passed_check_is_replaced_by_server_record() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let ws = server.workspace("forge");
    server.set_check(&ws, "lint", &["sh", "-c", "echo ok; exit 0"]);
    let task = server.create_task("alpha", TaskKind::Edit, ws).await;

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
    assert!(!failed, "claim must succeed");

    let (failed, run) = tool(
        &client,
        &server.base_url,
        &bearer,
        2,
        "run_check",
        json!({"task_id": task.id, "name": "lint"}),
    )
    .await;
    assert!(!failed && run["status"] == "passed", "run passes: {run}");

    let (failed, _) = tool(
        &client,
        &server.base_url,
        &bearer,
        3,
        "submit_result",
        json!({
            "task_id": task.id,
            "summary": "done",
            "checks": [{"name": "lint", "outcome": "failed", "detail": "forged-detail-xyz"}],
        }),
    )
    .await;
    assert!(!failed, "submit must succeed");

    let stored = server.store.get(&task.id).expect("get stored task");
    let checks = stored.result.expect("stored result").checks;
    let report = checks
        .iter()
        .find(|check| check.name == "lint")
        .expect("lint in stored result");
    assert_eq!(report.outcome, CheckOutcome::Passed);
    let raw = serde_json::to_string(&checks).expect("serialize checks");
    assert!(
        !raw.contains("forged-detail-xyz"),
        "forged detail must be gone: {raw}"
    );
    server.cleanup();
}

#[tokio::test]
async fn get_assignment_lists_registered_checks() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let ws = server.workspace("checks");
    server.set_check(&ws, "build", &["sh", "-c", "exit 0"]);
    server.set_check(&ws, "lint", &["sh", "-c", "exit 0"]);
    let task = server.create_task("alpha", TaskKind::Edit, ws).await;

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
    let mut names: Vec<&str> = assignment["checks"]
        .as_array()
        .expect("checks list")
        .iter()
        .map(|entry| entry.as_str().expect("check name"))
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["build", "lint"]);
    let commands = assignment["check_commands"].as_array().unwrap();
    assert_eq!(commands.len(), 2);
    for name in names {
        let command = commands.iter().find(|entry| entry["name"] == name).unwrap();
        assert_eq!(command["argv"], json!(["sh", "-c", "exit 0"]));
        assert!(
            command["timeout_secs"]
                .as_u64()
                .is_some_and(|secs| secs > 0)
        );
    }
    server.cleanup();
}

#[tokio::test]
async fn submit_result_rejected_while_check_running() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let ws = server.workspace("running");
    server.set_check(&ws, "slow", &["sh", "-c", "sleep 3"]);
    let task = server.create_task("alpha", TaskKind::Edit, ws).await;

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
    assert!(!failed, "claim must succeed");

    let run_client = client.clone();
    let base_url = server.base_url.clone();
    let run_bearer = bearer.clone();
    let task_id = task.id.clone();
    let run = tokio::spawn(async move {
        tool(
            &run_client,
            &base_url,
            &run_bearer,
            2,
            "run_check",
            json!({"task_id": task_id, "name": "slow"}),
        )
        .await
    });

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !run.is_finished(),
        "run_check returned before submit; the check was not still running"
    );

    let (failed, payload) = tool(
        &client,
        &server.base_url,
        &bearer,
        3,
        "submit_result",
        json!({"task_id": task.id, "summary": "too soon", "checks": []}),
    )
    .await;
    assert!(
        failed,
        "submit while a check is running must set isError: {payload}"
    );
    assert_eq!(
        payload["error"]["code"], "check_running",
        "unexpected payload: {payload}"
    );
    assert_eq!(
        payload["error"]["message"], "check still running",
        "unexpected payload: {payload}"
    );

    let stored = server.store.get(&task.id).expect("get stored task");
    assert_eq!(stored.state, TaskState::Accepted);
    assert!(
        stored.result.is_none(),
        "rejected submit must not record a result"
    );

    let (run_failed, run_payload) = run.await.expect("run_check task");
    assert!(!run_failed, "run_check must finish: {run_payload}");
    assert_eq!(
        run_payload["status"], "passed",
        "sleep 3 exits 0: {run_payload}"
    );

    let (failed, payload) = tool(
        &client,
        &server.base_url,
        &bearer,
        4,
        "submit_result",
        json!({"task_id": task.id, "summary": "done", "checks": []}),
    )
    .await;
    assert!(
        !failed,
        "submit after the check finishes must succeed: {payload}"
    );
    assert_eq!(payload["state"], "completed");
    let stored = server.store.get(&task.id).expect("get stored task");
    assert_eq!(stored.state, TaskState::Completed);
    server.cleanup();
}

#[tokio::test]
async fn finished_check_with_since_keeps_full_output_and_reports_next() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let ws = server.workspace("since");
    server.set_check(&ws, "build", &["sh", "-c", "echo hi; echo there"]);
    let task = server.create_task("alpha", TaskKind::Edit, ws).await;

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
    assert!(!failed, "claim must succeed");

    let (failed, payload) = tool(
        &client,
        &server.base_url,
        &bearer,
        2,
        "run_check",
        json!({"task_id": task.id, "name": "build", "since": 3}),
    )
    .await;
    assert!(!failed, "run_check must succeed: {payload}");
    assert_eq!(payload["status"], "passed");
    assert_eq!(payload["output"], "hi\nthere\n");
    assert_eq!(payload["next"], 9);
    assert!(payload.get("dropped").is_none(), "{payload}");
    server.cleanup();
}
