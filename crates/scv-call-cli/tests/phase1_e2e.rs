//! Phase 1 local rehearsal end-to-end tests driving the real `scv-call` binary.
//!
//! Phase 1 has no local coding-agent delegation code in scv-call yet, so the
//! "no local coding agent launched" criterion is satisfied structurally and
//! is not asserted separately at runtime.

mod common;

use std::path::PathBuf;

use common::{
    ServerProcess, TempDir, fetch_token, git_init_with_commit, http_client, scv_call_cmd,
    scv_call_json, tool, workspace_snapshot,
};
use serde_json::json;

#[tokio::test]
async fn phase1_review_and_edit_flows() {
    let temp = TempDir::new("phase1");
    let state_dir = temp.path().join("state");
    let workspace = temp.path().join("workspace");
    git_init_with_commit(&workspace);
    let ws_str = workspace.to_str().expect("workspace utf8");

    let (code, reg) = scv_call_json(
        &state_dir,
        &["assistant", "register", "rehearsal", "--wake", "poll"],
    );
    assert_eq!(code, 0);
    let secret = reg["approval_secret"]
        .as_str()
        .expect("approval_secret")
        .to_string();

    let (code, _) = scv_call_json(
        &state_dir,
        &[
            "check",
            "set",
            "--workspace",
            ws_str,
            "--name",
            "okfile",
            "--",
            "sh",
            "-c",
            "test -f ok.txt",
        ],
    );
    assert_eq!(code, 0);

    let client = http_client();
    let server = ServerProcess::start(&state_dir, &client).await;
    let bearer = fetch_token(&client, server.base_url(), &secret).await;

    // 1) Review flow: workspace must stay identical before and after.
    let before_review = workspace_snapshot(&workspace);
    let (code, created_review) = scv_call_json(
        &state_dir,
        &[
            "task",
            "create",
            "--assistant",
            "rehearsal",
            "--kind",
            "review",
            "--workspace-exact",
            "--workspace",
            ws_str,
            "--instructions",
            "review README.md without modifying files",
        ],
    );
    assert_eq!(code, 0);
    let review_id = created_review["task_id"]
        .as_str()
        .expect("review task_id")
        .to_string();

    let (is_err, assignment) = tool(
        &client,
        server.base_url(),
        &bearer,
        1,
        "get_assignment",
        json!({}),
    )
    .await;
    assert!(!is_err, "get_assignment failed: {assignment}");
    assert_eq!(assignment["task"]["id"].as_str(), Some(review_id.as_str()));
    assert_eq!(assignment["access"].as_str(), Some("read_only"));

    let (is_err, read) = tool(
        &client,
        server.base_url(),
        &bearer,
        2,
        "read_files",
        json!({"task_id": review_id, "paths": ["README.md"]}),
    )
    .await;
    assert!(!is_err, "read_files failed: {read}");
    assert_eq!(read["files"][0]["path"], "README.md");
    assert_eq!(read["files"][0]["content"], "hello scv-call");

    let (is_err, submitted) = tool(
        &client,
        server.base_url(),
        &bearer,
        3,
        "submit_result",
        json!({
            "task_id": review_id,
            "summary": "reviewed README.md",
            "checks": []
        }),
    )
    .await;
    assert!(!is_err, "review submit_result failed: {submitted}");
    assert_eq!(submitted["state"].as_str(), Some("completed"));
    assert_eq!(
        submitted["checks"],
        json!([{"name": "workspace_unchanged", "status": "passed"}])
    );

    let (code, review_result) = scv_call_json(&state_dir, &["task", "result", &review_id]);
    assert_eq!(code, 0);
    assert_eq!(review_result["state"].as_str(), Some("completed"));
    assert_eq!(
        review_result["result"]["summary"].as_str(),
        Some("reviewed README.md")
    );
    assert!(
        review_result["result"]["checks"]
            .as_array()
            .expect("review checks")
            .iter()
            .any(|check| check["name"] == "workspace_unchanged" && check["outcome"] == "passed")
    );

    let after_review = workspace_snapshot(&workspace);
    assert_eq!(
        before_review, after_review,
        "review task must not modify the workspace"
    );

    // 2) Edit flow: write ok.txt, run registered check, verify diff and report.
    let (code, created_edit) = scv_call_json(
        &state_dir,
        &[
            "task",
            "create",
            "--assistant",
            "rehearsal",
            "--kind",
            "edit",
            "--workspace-exact",
            "--workspace",
            ws_str,
            "--instructions",
            "create ok.txt and run okfile",
        ],
    );
    assert_eq!(code, 0);
    let edit_id = created_edit["task_id"]
        .as_str()
        .expect("edit task_id")
        .to_string();

    let (is_err, assignment) = tool(
        &client,
        server.base_url(),
        &bearer,
        4,
        "get_assignment",
        json!({}),
    )
    .await;
    assert!(!is_err, "edit get_assignment failed: {assignment}");
    assert_eq!(assignment["task"]["id"].as_str(), Some(edit_id.as_str()));
    assert_eq!(assignment["access"].as_str(), Some("read_write"));
    assert_eq!(assignment["checks"], json!(["okfile"]));

    let (is_err, replace) = tool(
        &client,
        server.base_url(),
        &bearer,
        5,
        "edit_file",
        json!({
            "task_id": edit_id,
            "path": "README.md",
            "old": "hello scv-call",
            "new": "hello scv-call edited"
        }),
    )
    .await;
    assert!(!is_err, "edit_file failed: {replace}");

    let (is_err, diff_resp) = tool(
        &client,
        server.base_url(),
        &bearer,
        6,
        "git",
        json!({"task_id": edit_id, "action": "diff"}),
    )
    .await;
    assert!(!is_err, "git_diff failed: {diff_resp}");
    let diff = diff_resp["diff"].as_str().expect("git_diff string");
    assert!(
        diff.contains("README.md"),
        "expected README.md in git_diff: {diff}"
    );
    assert!(
        diff.contains("-hello scv-call"),
        "expected removed line in git_diff: {diff}"
    );
    assert!(
        diff.contains("+hello scv-call edited"),
        "expected added line in git_diff: {diff}"
    );

    let (is_err, write) = tool(
        &client,
        server.base_url(),
        &bearer,
        7,
        "write_file",
        json!({"task_id": edit_id, "path": "ok.txt", "content": "ok\n"}),
    )
    .await;
    assert!(!is_err, "write_file failed: {write}");

    let (is_err, check_run) = tool(
        &client,
        server.base_url(),
        &bearer,
        8,
        "run_check",
        json!({"task_id": edit_id, "name": "okfile"}),
    )
    .await;
    assert!(!is_err, "run_check failed: {check_run}");
    assert_eq!(check_run["name"].as_str(), Some("okfile"));
    assert_eq!(check_run["status"].as_str(), Some("passed"));

    let (is_err, submitted) = tool(
        &client,
        server.base_url(),
        &bearer,
        9,
        "submit_result",
        json!({
            "task_id": edit_id,
            "summary": "updated README.md and created ok.txt",
            "checks": []
        }),
    )
    .await;
    assert!(!is_err, "edit submit_result failed: {submitted}");
    assert_eq!(submitted["state"].as_str(), Some("completed"));
    assert_eq!(
        submitted["checks"],
        json!([{"name": "okfile", "status": "passed"}])
    );

    let (code, edit_result) = scv_call_json(&state_dir, &["task", "result", &edit_id]);
    assert_eq!(code, 0);
    assert_eq!(edit_result["state"].as_str(), Some("completed"));
    assert_eq!(
        edit_result["result"]["summary"].as_str(),
        Some("updated README.md and created ok.txt")
    );
    assert!(
        edit_result["result"]["checks"]
            .as_array()
            .expect("edit checks")
            .iter()
            .any(|check| check["name"] == "okfile" && check["outcome"] == "passed")
    );

    let after_edit = workspace_snapshot(&workspace);
    assert_ne!(before_review, after_edit);
    assert!(
        after_edit.status.contains("README.md"),
        "expected README.md in git status: {}",
        after_edit.status
    );
    assert!(
        after_edit.status.contains("ok.txt"),
        "expected ok.txt in git status: {}",
        after_edit.status
    );
    assert_eq!(
        after_edit
            .files
            .get(&PathBuf::from("README.md"))
            .map(Vec::as_slice),
        Some(b"hello scv-call edited\n".as_slice())
    );
    assert_eq!(
        after_edit
            .files
            .get(&PathBuf::from("ok.txt"))
            .map(Vec::as_slice),
        Some(b"ok\n".as_slice())
    );
}

#[test]
fn unanswered_wake_is_not_reported_as_completed() {
    let temp = TempDir::new("unanswered");
    let state_dir = temp.path().join("state");
    let workspace = temp.path().join("workspace");
    git_init_with_commit(&workspace);
    let ws_str = workspace.to_str().expect("workspace utf8");

    let (code, _) = scv_call_json(
        &state_dir,
        &["assistant", "register", "silent", "--wake", "poll"],
    );
    assert_eq!(code, 0);

    let (code, created) = scv_call_json(
        &state_dir,
        &[
            "task",
            "create",
            "--assistant",
            "silent",
            "--kind",
            "review",
            "--workspace-exact",
            "--workspace",
            ws_str,
            "--instructions",
            "unclaimed task",
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(created["state"].as_str(), Some("wake_requested"));
    let task_id = created["task_id"].as_str().expect("task_id").to_string();

    let (code, status) = scv_call_json(&state_dir, &["task", "status", &task_id]);
    assert_eq!(code, 0);
    assert_eq!(status["state"].as_str(), Some("wake_requested"));
    assert!(status["result"].is_null());

    let (code, result_json) = scv_call_json(&state_dir, &["task", "result", &task_id]);
    assert_eq!(code, 3);
    assert_eq!(result_json["state"].as_str(), Some("wake_requested"));
    assert!(result_json["result"].is_null());

    let text_output = scv_call_cmd(&state_dir, &["task", "result", &task_id]);
    assert_eq!(text_output.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&text_output.stderr);
    assert!(
        stderr.contains("No completed result is available."),
        "unexpected stderr: {stderr}"
    );
}
