//! Remote MCP tool consolidation (issue #27, contract 2).
//!
//! `read_files` absorbs `read_file`, `git` replaces `git_status`/`git_diff`,
//! `edit_file` absorbs `replace_in_file`/`edit_file`/`apply_patch`, and
//! `process` replaces `process_list`/`process_read`/`process_kill`, and
//! `delegate` replaces the four `delegate_*` tools (listed only while the
//! owner's delegation switch is on). The
//! removed names are unknown tools, each consolidated tool keeps the
//! behaviour of the tools it replaced, and an argument that does not belong
//! to the chosen action or mode is `invalid_argument`. The `delegate_*`
//! tools are left as they are until the delegation switch (PR #25) merges.

mod common;

use serde_json::{Value, json};

use common::{TestServer, fetch_token, mcp, tool};

struct Fixture {
    server: TestServer,
    client: reqwest::Client,
    bearer: String,
    workspace: std::path::PathBuf,
    task_id: String,
    next_id: std::cell::Cell<i64>,
}

impl Fixture {
    async fn start(label: &str) -> Self {
        let server = TestServer::start().await;
        let client = TestServer::http_client();
        let secret = server.register("alpha");
        let bearer = fetch_token(&client, &server.base_url, &secret).await;
        let workspace = server.workspace(label);
        std::fs::write(workspace.join("hello.txt"), "hello\nworld\n").expect("seed file");
        let task = server.create_edit_task("alpha", workspace.clone()).await;
        let fixture = Self {
            server,
            client,
            bearer,
            workspace,
            task_id: task.id,
            next_id: std::cell::Cell::new(10),
        };
        let (failed, claim) = fixture.call("get_assignment", json!({})).await;
        assert!(!failed, "claim: {claim}");
        fixture
    }

    fn id(&self) -> i64 {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        id
    }

    async fn call(&self, name: &str, args: Value) -> (bool, Value) {
        tool(
            &self.client,
            &self.server.base_url,
            &self.bearer,
            self.id(),
            name,
            args,
        )
        .await
    }

    async fn ok(&self, name: &str, args: Value) -> Value {
        let (failed, payload) = self.call(name, args).await;
        assert!(!failed, "{name} failed: {payload}");
        payload
    }

    async fn invalid(&self, name: &str, args: Value) -> Value {
        let (failed, payload) = self.call(name, args.clone()).await;
        assert!(failed, "{name} {args} must fail: {payload}");
        assert_eq!(
            payload["error"]["code"], "invalid_argument",
            "{name} {args}: {payload}"
        );
        payload
    }

    /// The raw JSON-RPC reply of a tools/call.
    async fn raw(&self, name: &str, args: Value) -> Value {
        mcp(
            &self.client,
            &self.server.base_url,
            &self.bearer,
            self.id(),
            "tools/call",
            json!({"name": name, "arguments": args}),
        )
        .await
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.workspace.join(path)).expect("read workspace file")
    }

    fn activity(&self) -> Vec<String> {
        self.server
            .app
            .task_activity(&self.task_id, 0)
            .unwrap()
            .into_iter()
            .map(|entry| entry.text)
            .collect()
    }
}

#[tokio::test]
async fn tools_list_has_the_consolidated_names_and_removed_names_are_unknown() {
    let f = Fixture::start("names").await;
    let list = mcp(
        &f.client,
        &f.server.base_url,
        &f.bearer,
        1,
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
    assert_eq!(
        names,
        [
            "get_assignment",
            "list_dir",
            "read_files",
            "search_files",
            "glob_files",
            "git",
            "write_file",
            "edit_file",
            "run_check",
            "run_command",
            "process",
            "post_message",
            "submit_result",
        ]
    );
    assert_eq!(names.len(), 13);

    // The delegate tool is listed only while the owner's switch is on.
    f.server.store.set_delegation(true).expect("delegation on");
    let list = mcp(
        &f.client,
        &f.server.base_url,
        &f.bearer,
        2,
        "tools/list",
        json!({}),
    )
    .await;
    let with_delegation: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(with_delegation.len(), 14);
    assert!(with_delegation.contains(&"delegate"));
    f.server
        .store
        .set_delegation(false)
        .expect("delegation off");
    let claim = f.ok("get_assignment", json!({})).await;
    let digest: Vec<&str> = claim["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap())
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(digest, sorted, "get_assignment tools digest");

    for removed in [
        "read_file",
        "git_status",
        "git_diff",
        "replace_in_file",
        "apply_patch",
        "process_list",
        "process_read",
        "process_kill",
        "delegate_start",
        "delegate_send",
        "delegate_read",
        "delegate_cancel",
    ] {
        let reply = f.raw(removed, json!({"task_id": f.task_id})).await;
        assert_eq!(
            reply["error"]["code"], -32602,
            "{removed} must be an unknown tool: {reply}"
        );
    }
    f.server.cleanup();
}

#[tokio::test]
async fn read_files_caps_even_the_skipped_paths() {
    let f = Fixture::start("skipped-cap").await;
    let paths = vec!["x".repeat(20_950); 50];
    let reply = f
        .raw("read_files", json!({"task_id": f.task_id, "paths": paths}))
        .await;
    f.server.cleanup();
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.len() <= 1024 * 1024, "payload: {} bytes", text.len());
}

#[tokio::test]
async fn read_files_returns_content_when_payload_exactly_fills_cap() {
    let f = Fixture::start("read-exact-cap").await;
    let args = json!({"task_id": f.task_id, "paths": ["hello.txt", "big.txt"]});
    std::fs::write(f.workspace.join("big.txt"), "x").unwrap();
    let small = f.ok("read_files", args.clone()).await;
    assert_eq!(small["files"][1]["content"], "x");
    let len = 1024 * 1024 - small.to_string().len() + 1;
    std::fs::write(f.workspace.join("big.txt"), "x".repeat(len)).unwrap();
    let full = f.ok("read_files", args).await;
    assert_eq!(full["files"][1]["content"].as_str().unwrap().len(), len);
    assert_eq!(full.to_string().len(), 1024 * 1024);
    f.server.cleanup();
}

#[tokio::test]
async fn read_files_exact_fit_after_skipping_first_file() {
    let f = Fixture::start("read-skipped-exact-cap").await;
    let args = json!({"task_id": f.task_id, "paths": ["first.txt", "second.txt"]});
    let cap = 1024 * 1024;
    std::fs::write(f.workspace.join("first.txt"), "a".repeat(cap)).unwrap();
    let second = f.workspace.join("second.txt");
    std::fs::write(&second, "b").unwrap();
    let small = f.ok("read_files", args.clone()).await;
    assert_eq!(small["files"][0]["skipped"], "response limit");
    assert_eq!(small["files"][1]["content"], "b");
    let len = cap - small.to_string().len() + 1;
    std::fs::write(second, "b".repeat(len)).unwrap();
    let full = f.ok("read_files", args).await;
    f.server.cleanup();
    assert_eq!(
        full["files"][1]["content"].as_str().map(str::len),
        Some(len)
    );
    assert_eq!(full.to_string().len(), cap);
}

#[tokio::test]
async fn read_files_with_one_path_reads_one_file_with_the_former_limits() {
    let f = Fixture::start("read").await;
    let body = f
        .ok(
            "read_files",
            json!({"task_id": f.task_id, "paths": ["hello.txt"]}),
        )
        .await;
    assert_eq!(
        body["files"],
        json!([{"path": "hello.txt", "content": "hello\nworld", "total_lines": 2, "truncated": false}])
    );
    let body = f
        .ok(
            "read_files",
            json!({"task_id": f.task_id, "paths": ["hello.txt"], "offset": 2, "format": "text"}),
        )
        .await;
    assert_eq!(
        body["files"][0],
        json!({"path": "hello.txt", "content": "2\tworld", "start_line": 2,
            "line_count": 1, "total_lines": 2, "truncated": false})
    );
    // The singular `path` of the former read_file is not an argument.
    let reply = f
        .raw(
            "read_files",
            json!({"task_id": f.task_id, "path": "hello.txt"}),
        )
        .await;
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    f.server.cleanup();
}

#[tokio::test]
async fn git_actions_match_the_former_git_status_and_git_diff() {
    let f = Fixture::start("git").await;
    let status = f
        .ok("git", json!({"task_id": f.task_id, "action": "status"}))
        .await;
    assert_eq!(status["status"], "?? hello.txt\n");
    let diff = f
        .ok(
            "git",
            json!({"task_id": f.task_id, "action": "diff", "paths": ["hello.txt"]}),
        )
        .await;
    assert_eq!(diff["diff"], "");
    f.ok(
        "run_command",
        json!({"task_id": f.task_id, "command": "git add hello.txt"}),
    )
    .await;
    let staged = f
        .ok(
            "git",
            json!({"task_id": f.task_id, "action": "diff", "staged": true}),
        )
        .await;
    assert!(
        staged["diff"].as_str().unwrap().contains("+hello"),
        "{staged}"
    );

    for args in [
        json!({"task_id": f.task_id, "action": "status", "staged": false}),
        json!({"task_id": f.task_id, "action": "status", "paths": []}),
        json!({"task_id": f.task_id, "action": "log"}),
    ] {
        f.invalid("git", args).await;
    }
    // A missing required `action` stays a decoding failure.
    let reply = f.raw("git", json!({"task_id": f.task_id})).await;
    assert_eq!(reply["error"]["code"], -32602, "{reply}");

    let activity = f.activity();
    assert!(
        activity.iter().any(|text| text == "git status"),
        "{activity:?}"
    );
    assert!(
        activity.iter().any(|text| text == "git diff --staged"),
        "{activity:?}"
    );
    f.server.cleanup();
}

#[tokio::test]
async fn edit_file_modes_keep_each_former_tool_behaviour() {
    let f = Fixture::start("edit").await;
    // old/new: exact replace, exactly one occurrence.
    f.ok(
        "edit_file",
        json!({"task_id": f.task_id, "path": "hello.txt", "old": "hello", "new": "hi"}),
    )
    .await;
    assert_eq!(f.read("hello.txt"), "hi\nworld\n");
    let missing = f
        .invalid(
            "edit_file",
            json!({"task_id": f.task_id, "path": "hello.txt", "old": "absent", "new": "x"}),
        )
        .await;
    assert!(
        missing["error"]["detail"]
            .as_str()
            .unwrap()
            .contains("expected exactly one match"),
        "{missing}"
    );
    let empty = f
        .invalid(
            "edit_file",
            json!({"task_id": f.task_id, "path": "hello.txt", "old": "", "new": "x"}),
        )
        .await;
    assert!(
        empty["error"]["detail"]
            .as_str()
            .unwrap()
            .contains("empty match"),
        "{empty}"
    );

    // edits: several exact replacements written atomically.
    f.ok(
        "edit_file",
        json!({"task_id": f.task_id, "path": "hello.txt",
            "edits": [{"old": "hi", "new": "hey"}, {"old": "world", "new": "earth"}]}),
    )
    .await;
    assert_eq!(f.read("hello.txt"), "hey\nearth\n");
    f.invalid(
        "edit_file",
        json!({"task_id": f.task_id, "path": "hello.txt", "edits": []}),
    )
    .await;

    // patch: unified diff, returns the touched files.
    let patched = f
        .ok(
            "edit_file",
            json!({"task_id": f.task_id,
                "patch": "--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+created\n"}),
        )
        .await;
    assert_eq!(patched["files"], json!(["new.txt"]));
    assert_eq!(f.read("new.txt"), "created\n");

    let activity = f.activity();
    assert!(
        activity.iter().any(|text| text == "edit_file hello.txt"),
        "{activity:?}"
    );
    assert!(
        activity.iter().any(|text| text == "edit_file patch"),
        "{activity:?}"
    );
    f.server.cleanup();
}

#[tokio::test]
async fn edit_file_foreign_argument_detail_is_bounded_in_characters() {
    let f = Fixture::start("edit-detail").await;
    let mut args = json!({"task_id": f.task_id, "patch": ""});
    args["가".repeat(1000)] = json!(true);
    let payload = f.invalid("edit_file", args).await;
    let detail = payload["error"]["detail"].as_str().unwrap();
    assert_eq!(detail.chars().count(), 1000);
    assert!(detail.ends_with("..."));
    f.server.cleanup();
}

#[tokio::test]
async fn edit_file_rejects_mixed_missing_or_foreign_mode_arguments() {
    let f = Fixture::start("edit-modes").await;
    for args in [
        // No mode.
        json!({"task_id": f.task_id, "path": "hello.txt"}),
        // Mixed modes.
        json!({"task_id": f.task_id, "path": "hello.txt", "old": "hello", "new": "x",
            "edits": [{"old": "world", "new": "y"}]}),
        json!({"task_id": f.task_id, "edits": [{"old": "world", "new": "y"}], "patch": ""}),
        // path does not belong to patch mode.
        json!({"task_id": f.task_id, "path": "hello.txt", "patch": ""}),
        // Unknown argument.
        json!({"task_id": f.task_id, "path": "hello.txt", "old": "hello", "new": "x", "staged": true}),
        // Missing path outside patch mode.
        json!({"task_id": f.task_id, "old": "hello", "new": "x"}),
    ] {
        f.invalid("edit_file", args).await;
    }
    assert_eq!(f.read("hello.txt"), "hello\nworld\n");
    f.server.cleanup();
}

#[tokio::test]
async fn delegate_actions_keep_the_former_delegate_tool_behaviour() {
    let f = Fixture::start("delegate").await;
    // Hidden and refused like an unknown tool while the switch is off.
    let hidden = f
        .raw(
            "delegate",
            json!({"task_id": f.task_id, "action": "start", "agent": "claude", "instructions": "go"}),
        )
        .await;
    assert_eq!(hidden["error"]["code"], -32602, "{hidden}");

    f.server.store.set_delegation(true).expect("delegation on");
    // start on an edit task whose workspace enables no agent.
    let (failed, refused) = f
        .call(
            "delegate",
            json!({"task_id": f.task_id, "action": "start", "agent": "claude", "instructions": "go"}),
        )
        .await;
    assert!(failed, "{refused}");
    assert_eq!(refused["error"]["code"], "agent_not_enabled", "{refused}");
    let (failed, unknown) = f
        .call(
            "delegate",
            json!({"task_id": f.task_id, "action": "read", "session_id": "nope"}),
        )
        .await;
    assert!(failed, "{unknown}");
    assert_eq!(unknown["error"]["code"], "unknown_session", "{unknown}");

    for args in [
        json!({"task_id": f.task_id, "action": "start", "agent": "claude", "instructions": "go",
            "session_id": "s"}),
        json!({"task_id": f.task_id, "action": "cancel", "session_id": "s", "cursor": 0}),
        json!({"task_id": f.task_id, "action": "read", "session_id": "s", "message": "x"}),
        json!({"task_id": f.task_id, "action": "stop"}),
    ] {
        f.invalid("delegate", args).await;
    }
    // Missing session_id for read stays a decoding failure.
    let reply = f
        .raw("delegate", json!({"task_id": f.task_id, "action": "read"}))
        .await;
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    f.server.cleanup();
}

#[cfg(unix)]
#[tokio::test]
async fn process_actions_match_the_former_process_tools() {
    let f = Fixture::start("process").await;
    let empty = f
        .ok("process", json!({"task_id": f.task_id, "action": "list"}))
        .await;
    assert_eq!(empty["processes"], json!([]));
    let started = f
        .ok(
            "run_command",
            json!({"task_id": f.task_id, "background": true, "command": "printf out; exec sleep 300"}),
        )
        .await;
    let process_id = started["process_id"].clone();
    let list = f
        .ok("process", json!({"task_id": f.task_id, "action": "list"}))
        .await;
    assert_eq!(list["processes"][0]["process_id"], process_id);
    assert_eq!(list["processes"][0]["origin"], "background");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let read = f
            .ok(
                "process",
                json!({"task_id": f.task_id, "action": "read", "process_id": process_id}),
            )
            .await;
        if read["output"] == "out" {
            assert_eq!(read["running"], true);
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{read}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    f.invalid(
        "process",
        json!({"task_id": f.task_id, "action": "read", "process_id": process_id, "wait_secs": 26}),
    )
    .await;

    let killed = f
        .ok(
            "process",
            json!({"task_id": f.task_id, "action": "kill", "process_id": process_id}),
        )
        .await;
    assert_eq!(killed["killed"], true);
    let again = f
        .ok(
            "process",
            json!({"task_id": f.task_id, "action": "kill", "process_id": process_id}),
        )
        .await;
    assert_eq!(again["killed"], false);

    for args in [
        json!({"task_id": f.task_id, "action": "list", "process_id": process_id}),
        json!({"task_id": f.task_id, "action": "kill", "process_id": process_id, "since": 0}),
        json!({"task_id": f.task_id, "action": "read", "process_id": process_id, "wait": 1}),
        json!({"task_id": f.task_id, "action": "start"}),
    ] {
        f.invalid("process", args).await;
    }
    // Missing process_id for read/kill stays a decoding failure.
    let reply = f
        .raw("process", json!({"task_id": f.task_id, "action": "read"}))
        .await;
    assert_eq!(reply["error"]["code"], -32602, "{reply}");

    let activity = f.activity();
    let kills = activity
        .iter()
        .filter(|text| *text == &format!("process kill {}", process_id.as_str().unwrap()))
        .count();
    assert_eq!(kills, 2, "{activity:?}");
    assert!(
        !activity.iter().any(|text| text.starts_with("process list")
            || text.starts_with("process read")
            || text == "process"),
        "list and read are not recorded: {activity:?}"
    );
    f.server.cleanup();
}
