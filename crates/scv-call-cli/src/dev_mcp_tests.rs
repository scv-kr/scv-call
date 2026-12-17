use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use scv_call_app::{App, DelegateFailure};
use scv_call_core::{
    FileStore, NewTask, StoreError, Task, TaskKind, TaskResult, TaskState, WakeMode,
};
use serde_json::{Value, json};

use crate::dev_mcp;

const EXCLUDED_LEAVES: &[&str] = &[
    "assistant register",
    "relay login",
    "relay run",
    "service run",
    "service install",
    "service uninstall",
    // Replaces the executable the MCP server itself runs: owner CLI only.
    "update",
    "serve",
    "mcp",
    // Owner-only switch: an MCP client must not turn delegation on itself.
    "delegation on",
    "delegation off",
    "delegation status",
];

fn cli_leaf_to_tool_action(path: &str) -> (&str, Option<&str>) {
    let Some((head, tail)) = path.split_once(' ') else {
        assert_eq!(path, "connect");
        return ("assistant", Some("connect"));
    };
    match (head, tail) {
        ("task", "create") => ("task_create", None),
        ("task", "list") => ("task_list", None),
        ("task", "status" | "watch" | "result" | "messages") => ("task_get", None),
        ("task", "send") => ("task_send", None),
        ("task", "wake") => ("task_wake", None),
        ("task", "cancel") => ("task_cancel", None),
        ("assistant", "connect-link") => ("assistant", Some("connect_link")),
        ("assistant", "set-wake") => ("assistant", Some("set_wake")),
        ("assistant", "set-shell") => ("assistant", Some("set_shell")),
        ("assistant", "wake-pr set") => ("assistant", Some("wake_pr_set")),
        ("assistant", "wake-pr show") => ("assistant", Some("wake_pr_show")),
        ("assistant", "wake-pr clear") => ("assistant", Some("wake_pr_clear")),
        ("assistant", "routine set") => ("routine", Some("set")),
        ("assistant", "routine clear") => ("routine", Some("clear")),
        ("assistant", "routine show") => ("routine", Some("show")),
        ("assistant", "rules set") => ("rules", Some("set")),
        ("assistant", "rules show") => ("rules", Some("show")),
        _ => (head, Some(tail)),
    }
}

fn tool_map() -> BTreeMap<String, Value> {
    dev_mcp::tools(true)
        .into_iter()
        .map(|tool| {
            let name = tool["name"].as_str().unwrap().to_string();
            (name, tool)
        })
        .collect()
}

fn collect_leaves(
    command: &clap::Command,
    prefix: &str,
    leaves: &mut Vec<(String, clap::Command)>,
) {
    for subcommand in command.get_subcommands() {
        let name = subcommand.get_name();
        if name == "help" {
            continue;
        }
        let path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix} {name}")
        };
        if subcommand.get_subcommands().next().is_some() {
            collect_leaves(subcommand, &path, leaves);
        } else {
            leaves.push((path, subcommand.clone()));
        }
    }
}

#[test]
fn dev_tool_input_schemas_match_cli_leaf_actions() {
    let mut leaves = Vec::new();
    collect_leaves(&crate::cli_command(), "", &mut leaves);
    let tools = tool_map();
    let mut mapped = BTreeSet::new();
    for (path, command) in &leaves {
        if EXCLUDED_LEAVES.contains(&path.as_str()) {
            continue;
        }
        let (name, action) = cli_leaf_to_tool_action(path);
        mapped.insert((name, action));
        let schema = &tools[name]["inputSchema"];
        let schema = if let Some(action) = action {
            schema["oneOf"]
                .as_array()
                .unwrap()
                .iter()
                .find(|schema| schema["properties"]["action"]["const"] == action)
                .unwrap_or_else(|| panic!("missing {name}.{action}"))
        } else {
            schema
        };
        let mut actual: BTreeSet<_> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|key| key.as_str() != "action")
            .cloned()
            .collect();
        // set_shell keeps the legacy boolean alias beside the CLI's mode.
        if name == "assistant" && action == Some("set_shell") {
            assert!(actual.remove("enabled"), "set_shell schema keeps enabled");
            assert_eq!(
                schema["properties"]["enabled"]["type"],
                json!("boolean"),
                "set_shell legacy enabled schema"
            );
        }
        // Four CLI read commands project onto the single task_get schema.
        // Activity offsets and message sequence numbers are distinct cursors.
        if name == "task_get" {
            assert_eq!(
                actual,
                BTreeSet::from(["id".to_owned(), "after".to_owned()])
            );
            let cursor = schema["properties"]["after"]["properties"]
                .as_object()
                .unwrap();
            assert_eq!(
                cursor.keys().map(String::as_str).collect::<BTreeSet<_>>(),
                BTreeSet::from(["activity", "messages"])
            );
            actual.remove("after");
            match path.as_str() {
                "task watch" => {
                    actual.insert("after".to_owned());
                }
                "task messages" => {
                    actual.insert("after_seq".to_owned());
                }
                _ => {}
            }
        }
        let expected: BTreeSet<_> = command
            .get_arguments()
            .filter(|arg| !arg.is_global_set())
            .map(|arg| arg.get_id().as_str().replace('-', "_"))
            .filter(|id| !matches!(id.as_str(), "help" | "version"))
            .filter(|id| !(path == "task watch" && matches!(id.as_str(), "all" | "assistant")))
            .map(|id| match (path.as_str(), id.as_str()) {
                ("assistant connect-link", "reissue" | "revoke") => "mode".to_owned(),
                ("assistant routine set", "key_file") => "key".to_owned(),
                ("connect", "routine_key_file") => "routine_key".to_owned(),
                _ => id,
            })
            .collect();
        assert_eq!(
            actual, expected,
            "inputSchema properties mismatch for {path} → {name}.{action:?}"
        );
    }
    mapped.extend([("task_wait", None), ("service", Some("restart"))]);
    let actual: BTreeSet<_> = tools
        .iter()
        .flat_map(|(name, tool)| {
            match tool["inputSchema"]["properties"]["action"]["enum"].as_array() {
                Some(actions) => actions
                    .iter()
                    .map(|a| (name.as_str(), a.as_str()))
                    .collect(),
                None => vec![(name.as_str(), None)],
            }
        })
        .collect();
    assert_eq!(actual, mapped);

    let wait = &tools["task_wait"]["inputSchema"];
    assert_eq!(
        wait["required"],
        json!(["task_id"]),
        "task_wait required arguments"
    );
    let properties = wait["properties"].as_object().unwrap();
    assert_eq!(
        properties.keys().cloned().collect::<BTreeSet<_>>(),
        BTreeSet::from(["task_id".to_string(), "timeout_secs".to_string()])
    );
}

#[test]
fn tool_list_descriptions_explain_that_a_wake_is_not_an_answer() {
    let tools = tool_map();
    assert_eq!(tools.len(), 16);
    assert_eq!(dev_mcp::tools(false).len(), 8);
    for name in ["task_create", "task_wait", "task_wake"] {
        let description = tools[name]["description"].as_str().unwrap();
        assert!(
            description.contains("not an answer"),
            "{name} description should say a delivered wake is not an answer"
        );
    }
    for name in ["task_create", "task_wake"] {
        let description = tools[name]["description"].as_str().unwrap();
        assert!(description.contains("Returns immediately"));
        assert!(description.contains("wake.reason `requested`"));
        assert!(description.contains("does not wait for wake delivery"));
        assert!(!description.contains("Returns the same JSON as"));
    }
    for (name, tool) in &tools {
        assert!(
            !tool["description"].as_str().unwrap().is_empty(),
            "{name} needs a description"
        );
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    }
}

#[test]
fn error_codes_are_stable_and_exposed() {
    for code in [
        "not_claimed",
        "read_only",
        "outside_root",
        "unknown_check",
        "check_running",
        "delegation_running",
        "unknown_session",
        "turn_running",
        "too_large",
        "invalid_argument",
        "internal",
    ] {
        assert!(dev_mcp::ERROR_CODES.contains(&code));
    }
}

#[test]
fn workspace_and_delegate_failures_use_declared_error_codes() {
    for (message, code) in [
        ("ReadOnly", "read_only"),
        ("OutsideRoot(\"../secret\")", "outside_root"),
        ("TooLarge { path: \"large.bin\", size: 42 }", "too_large"),
        ("SnapshotTooLarge(\"/tmp/work\")", "too_large"),
        ("NotFound(\"missing\")", "invalid_argument"),
        ("Invalid(\"bad input\")", "invalid_argument"),
        ("Git(\"not a git repository\")", "invalid_argument"),
        (
            "Io(Custom { kind: Other, error: \"ReadOnly\" })",
            "internal",
        ),
    ] {
        assert_eq!(dev_mcp::workspace_error_code(message), code, "{message}");
    }
    for (failure, code) in [
        (DelegateFailure::UnknownSession, "unknown_session"),
        (DelegateFailure::TurnRunning, "turn_running"),
        (DelegateFailure::TooLarge, "too_large"),
    ] {
        assert_eq!(dev_mcp::delegate_failure_code(failure), code);
    }
}

#[test]
fn initialize_reports_tools_capability_and_contract() {
    let result = dev_mcp::initialize_result(&json!({ "protocolVersion": "2025-03-26" }), false);
    assert_eq!(result["protocolVersion"], "2025-03-26");
    assert!(result["capabilities"]["tools"].is_object());
    assert_eq!(result["serverInfo"]["name"], "scv-call");
    assert!(
        result["instructions"]
            .as_str()
            .unwrap()
            .contains("scv-call-contract/2")
    );

    let fallback = dev_mcp::initialize_result(&json!({ "protocolVersion": "1900-01-01" }), false);
    assert_eq!(fallback["protocolVersion"], "2025-03-26");
}

fn temp_state_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "scv-call-dev-mcp-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn temp_app(label: &str) -> (App, PathBuf) {
    let state_dir = temp_state_dir(label);
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    (App::new(store), state_dir)
}

#[tokio::test]
async fn stdio_protocol_helpers_handle_notifications_errors_and_unknown_methods() {
    let (app, state_dir) = temp_app("protocol");
    assert!(
        dev_mcp::handle_message(
            &app,
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
        )
        .await
        .is_none()
    );

    let unknown_method = dev_mcp::handle_message(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "bogus/method" }),
    )
    .await
    .unwrap();
    assert_eq!(unknown_method["error"]["code"], -32601);

    let unknown_tool = dev_mcp::handle_message(
        &app,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "missing_tool", "arguments": {} }
        }),
    )
    .await
    .unwrap();
    let result = &unknown_tool["result"];
    assert_eq!(result["isError"], true);
    assert_eq!(
        result["structuredContent"]["error"]["code"],
        "invalid_argument"
    );
    let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(&text, &result["structuredContent"]);

    let missing_arg = dev_mcp::handle_message(
        &app,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "task_get", "arguments": {} }
        }),
    )
    .await
    .unwrap();
    assert_eq!(missing_arg["result"]["isError"], true);
    assert_eq!(
        missing_arg["result"]["structuredContent"]["error"]["code"],
        "invalid_argument"
    );

    let missing_task = dev_mcp::handle_message(
        &app,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "task_get", "arguments": { "id": "t_missing" } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(missing_task["result"]["isError"], true);
    assert_eq!(
        missing_task["result"]["structuredContent"]["error"]["code"],
        "invalid_argument"
    );

    let assistant_list = dev_mcp::handle_message(
        &app,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "assistant", "arguments": {"action": "list"} }
        }),
    )
    .await
    .unwrap();
    assert_eq!(assistant_list["result"]["isError"], false);
    assert!(assistant_list["result"]["structuredContent"]["assistants"].is_array());

    let _ = std::fs::remove_dir_all(state_dir);
}

fn wake_task(app: &App, workspace: &std::path::Path, instructions: &str) -> Task {
    app.store()
        .register_assistant("muse", WakeMode::Poll)
        .unwrap();
    let task = app
        .store()
        .create(NewTask {
            assistant: "muse".to_string(),
            kind: TaskKind::Review,
            workspace: workspace.to_path_buf(),
            instructions: instructions.to_string(),
        })
        .unwrap();
    app.store()
        .transition(&task.id, TaskState::WakeRequested, None)
        .unwrap()
}

fn complete_wake_task(app: &App, id: &str) {
    let claim = app.store().claim_next("muse").unwrap().unwrap();
    assert_eq!(claim.task.id, id);
    app.store()
        .submit_result(
            "muse",
            id,
            TaskResult {
                summary: "done".to_string(),
                checks: Vec::new(),
                submitted_at: "2026-12-15T00:00:00Z".to_string(),
                warnings: Vec::new(),
                delegations: Vec::new(),
                extras: Default::default(),
            },
        )
        .unwrap();
}

fn tool_call(id: u64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments },
    })
}

#[tokio::test]
async fn session_close_refuses_reviews_with_session_instructions() {
    let (app, state_dir) = temp_app("review-session");
    let review = wake_task(&app, &state_dir, crate::SESSION_INSTRUCTIONS);
    let response = dev_mcp::handle_message(
        &app,
        tool_call(1, "session", json!({"action": "close", "id": review.id})),
    )
    .await
    .unwrap();
    assert_eq!(
        response["result"]["structuredContent"]["error"]["code"],
        "invalid_argument"
    );
    assert_eq!(app.store().get(&review.id).unwrap().state, review.state);
    let _ = std::fs::remove_dir_all(state_dir);
}

#[tokio::test]
async fn free_session_opens_an_edit_task_and_close_refuses_ordinary_tasks() {
    let (app, state_dir) = temp_app("free-session");
    let workspace = state_dir.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    app.store()
        .register_assistant("dots", WakeMode::Poll)
        .unwrap();
    let opened = dev_mcp::handle_message(
        &app,
        tool_call(
            1,
            "session",
            json!({"action": "open","assistant": "dots", "workspace": workspace, "note": "use chat"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(opened["result"]["isError"], false, "{opened}");
    let payload = &opened["result"]["structuredContent"];
    assert_eq!(payload["wake"]["outcome"], "pending");
    let id = payload["task_id"].as_str().unwrap();
    let task = app.store().get(id).unwrap();
    assert_eq!(task.kind, TaskKind::Edit);
    assert_eq!(
        task.instructions,
        format!("{}\n\nOwner note: use chat", crate::SESSION_INSTRUCTIONS)
    );
    let closed = dev_mcp::handle_message(
        &app,
        tool_call(2, "session", json!({"action": "close","id": id})),
    )
    .await
    .unwrap();
    assert_eq!(closed["result"]["structuredContent"]["state"], "cancelled");

    let ordinary = wake_task(&app, &workspace, "review this");
    let refused = dev_mcp::handle_message(
        &app,
        tool_call(3, "session", json!({"action": "close","id": ordinary.id})),
    )
    .await
    .unwrap();
    assert_eq!(
        refused["result"]["structuredContent"]["error"]["code"],
        "invalid_argument"
    );
    assert_eq!(app.store().get(&ordinary.id).unwrap().state, ordinary.state);
    let _ = std::fs::remove_dir_all(state_dir);
}

#[tokio::test]
async fn initialize_is_required_for_tools_and_ping_is_allowed() {
    let (app, state_dir) = temp_app("init");
    let initialized = AtomicBool::new(false);

    let denied_list = dev_mcp::handle_message_with_state(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        &initialized,
    )
    .await
    .unwrap();
    assert_eq!(denied_list["error"]["code"], -32002);
    assert_eq!(denied_list["error"]["message"], "server not initialized");

    let denied_call = dev_mcp::handle_message_with_state(
        &app,
        tool_call(2, "assistant", json!({"action": "list"})),
        &initialized,
    )
    .await
    .unwrap();
    assert_eq!(denied_call["error"]["code"], -32002);

    let pong = dev_mcp::handle_message_with_state(
        &app,
        json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }),
        &initialized,
    )
    .await
    .unwrap();
    assert_eq!(pong["result"], json!({}));

    let init = dev_mcp::handle_message_with_state(
        &app,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "initialize",
            "params": { "protocolVersion": "2025-03-26" }
        }),
        &initialized,
    )
    .await
    .unwrap();
    assert!(init["result"].is_object());

    let allowed = dev_mcp::handle_message_with_state(
        &app,
        json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/list" }),
        &initialized,
    )
    .await
    .unwrap();
    assert_eq!(allowed["result"]["tools"].as_array().unwrap().len(), 16);

    let notification_with_id = dev_mcp::handle_message(
        &app,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "notifications/cancelled",
            "params": { "requestId": 3 }
        }),
    )
    .await
    .unwrap();
    assert_eq!(notification_with_id["error"]["code"], -32601);

    let _ = std::fs::remove_dir_all(state_dir);
}

#[test]
fn error_classification_hides_internal_details_and_keeps_input_messages() {
    let internal = Err::<(), _>(StoreError::Corrupt(
        "/secret/state/tasks/t_bad.json: bad json".to_string(),
    ))
    .context("/secret/state-dir")
    .unwrap_err();
    let payload = dev_mcp::error_value(&internal);
    assert_eq!(payload["error"]["code"], "internal");
    assert_eq!(payload["error"]["message"], "tool operation failed");
    assert!(!payload.to_string().contains("/secret"));

    let user = anyhow::Error::new(StoreError::NotFound("t_00000000000000000000".to_string()));
    let payload = dev_mcp::error_value(&user);
    assert_eq!(payload["error"]["code"], "invalid_argument");
    assert_eq!(
        payload["error"]["message"],
        "task not found: t_00000000000000000000"
    );

    let tool = anyhow::Error::new(dev_mcp::ToolError::invalid_argument("unknown task: t_x"));
    let payload = dev_mcp::error_value(&tool);
    assert_eq!(payload["error"]["code"], "invalid_argument");
    assert_eq!(payload["error"]["message"], "unknown task: t_x");
}

#[tokio::test]
async fn approver_reports_invalid_arguments_instead_of_internal_errors() {
    let (app, state_dir) = temp_app("bad-approver");
    app.store()
        .register_assistant("alpha", WakeMode::Poll)
        .unwrap();
    let dir = state_dir.join("approver");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.json"),
        json!({"assistants":{"beta":{
            "site":"muse","port":9333,"profile":"beta","url":"https://muse.ai/"
        }}})
        .to_string(),
    )
    .unwrap();
    for arguments in [
        json!({"action":"login","assistant":"unknown"}),
        json!({"action":"login","assistant":"alpha","site":"other"}),
        json!({"action":"login","assistant":"alpha","url":"not a URL"}),
        json!({"action":"login","assistant":"alpha","port":9333}),
        json!({"action":"allow","assistant":"alpha","action_contains":" "}),
        json!({"action":"allow","assistant":"alpha","action_contains":"create","repo":"bad"}),
    ] {
        let response = dev_mcp::handle_message(&app, tool_call(1, "approver", arguments))
            .await
            .unwrap();
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert_eq!(
            response["result"]["structuredContent"]["error"]["code"], "invalid_argument",
            "{response}"
        );
    }
    let _ = std::fs::remove_dir_all(state_dir);
}

#[tokio::test]
async fn rules_set_reports_invalid_arguments_instead_of_internal_errors() {
    let (app, state_dir) = temp_app("bad-rules");
    for arguments in [
        json!({"action": "set", "id": "muse"}),
        json!({"action": "set", "default": true, "branch": "main"}),
        json!({"action": "set", "default": true, "text_file": state_dir.join("missing")}),
    ] {
        let response = dev_mcp::handle_message(&app, tool_call(1, "rules", arguments))
            .await
            .unwrap();
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert_eq!(
            response["result"]["structuredContent"]["error"]["code"], "invalid_argument",
            "{response}"
        );
    }
    let _ = std::fs::remove_dir_all(state_dir);
}

#[test]
fn connect_link_schema_exposes_only_one_optional_mode() {
    let tools = tool_map();
    let schema = &tools["assistant"]["inputSchema"];
    let variant = schema["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["properties"]["action"]["const"] == "connect_link")
        .unwrap();
    for input in [schema, variant] {
        let props = &input["properties"];
        assert!(props.get("reissue").is_none());
        assert!(props.get("revoke").is_none());
        assert_eq!(props["mode"]["type"], "string");
        assert_eq!(
            props["mode"]["enum"],
            json!(["ensure", "reissue", "revoke"])
        );
        assert_eq!(props["mode"]["default"], "ensure");
        assert!(
            !input["required"]
                .as_array()
                .unwrap()
                .contains(&json!("mode"))
        );
    }
}

#[tokio::test]
async fn connect_link_defaults_to_ensure_then_reissues_and_revokes() {
    let (app, state_dir) = temp_app("connect-link-mode");
    app.store()
        .register_assistant("hook", WakeMode::PresenceHook)
        .unwrap();
    let call = async |id, mode: Option<&str>| {
        let mut args = json!({"action": "connect_link", "id": "hook"});
        if mode != Some("revoke") {
            args["public_base_url"] = json!("https://example.com");
        }
        if let Some(mode) = mode {
            args["mode"] = json!(mode);
        }
        let response = dev_mcp::handle_message(&app, tool_call(id, "assistant", args))
            .await
            .unwrap();
        assert_eq!(response["result"]["isError"], false, "{response}");
        response["result"]["structuredContent"].clone()
    };
    let initial = call(1, None).await;
    assert!(initial["binding_id"].is_string());
    assert_eq!(
        call(2, Some("ensure")).await["binding_id"],
        initial["binding_id"]
    );
    assert_eq!(call(3, None).await["binding_id"], initial["binding_id"]);
    let replacement = call(4, Some("reissue")).await;
    assert!(replacement["binding_id"].is_string());
    assert_ne!(replacement["binding_id"], initial["binding_id"]);
    assert_eq!(call(5, Some("revoke")).await["revoked"], 1);
    assert_eq!(call(6, Some("revoke")).await["revoked"], 0);
    let _ = std::fs::remove_dir_all(state_dir);
}

#[tokio::test]
async fn connect_link_rejects_invalid_modes_and_old_flags() {
    let (app, state_dir) = temp_app("connect-link-invalid");
    app.store()
        .register_assistant("hook", WakeMode::PresenceHook)
        .unwrap();
    for (index, mut args) in [
        json!({"mode": "replace"}),
        json!({"mode": true}),
        json!({"mode": null}),
        json!({"reissue": true}),
        json!({"revoke": true}),
        json!({"reissue": true, "revoke": true}),
    ]
    .into_iter()
    .enumerate()
    {
        args["action"] = json!("connect_link");
        args["id"] = json!("hook");
        args["public_base_url"] = json!("https://example.com");
        let response =
            dev_mcp::handle_message(&app, tool_call(index as u64 + 1, "assistant", args))
                .await
                .unwrap();
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert_eq!(
            response["result"]["structuredContent"]["error"]["code"],
            "invalid_argument"
        );
    }
    let _ = std::fs::remove_dir_all(state_dir);
}

#[tokio::test]
async fn connect_link_without_a_public_base_url_is_invalid_argument() {
    let (app, state_dir) = temp_app("connect-link-base");
    app.store()
        .register_assistant("hook", WakeMode::PresenceHook)
        .unwrap();
    let response = dev_mcp::handle_message(
        &app,
        tool_call(
            1,
            "assistant",
            json!({"action": "connect_link", "id": "hook"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(response["result"]["isError"], true);
    assert_eq!(
        response["result"]["structuredContent"]["error"]["code"],
        "invalid_argument"
    );
    assert!(
        response["result"]["structuredContent"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("A public base URL is required.")
    );
    let _ = std::fs::remove_dir_all(state_dir);
}

#[tokio::test]
async fn connect_link_rejects_a_non_https_public_base_url_like_the_cli() {
    let (app, state_dir) = temp_app("connect-link-https");
    app.store()
        .register_assistant("hook", WakeMode::PresenceHook)
        .unwrap();
    for (index, url) in [
        "http://example.com",
        "https://example.com/x?y=1",
        "https://example.com/#frag",
        "https://user:pw@example.com",
        "not a url",
    ]
    .into_iter()
    .enumerate()
    {
        assert!(crate::cli::parse_https_base_url(url).is_err(), "{url}");
        let response = dev_mcp::handle_message(
            &app,
            tool_call(
                index as u64 + 1,
                "assistant",
                json!({"action": "connect_link", "id": "hook", "public_base_url": url }),
            ),
        )
        .await
        .unwrap();
        assert_eq!(response["result"]["isError"], true, "{url}: {response}");
        assert_eq!(
            response["result"]["structuredContent"]["error"]["code"], "invalid_argument",
            "{url}: {response}"
        );
    }
    let ok = dev_mcp::handle_message(
        &app,
        tool_call(
            10,
            "assistant",
            json!({"action": "connect_link", "id": "hook", "public_base_url": "https://example.com/" }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(ok["result"]["isError"], false, "{ok}");
    assert!(
        ok["result"]["structuredContent"]["guide_url"]
            .as_str()
            .unwrap()
            .starts_with("https://example.com/connect/")
    );
    let _ = std::fs::remove_dir_all(state_dir);
}

#[test]
fn process_limit_exceeded_maps_to_declared_limit_exceeded_code() {
    let payload = dev_mcp::error_value(&anyhow::Error::new(
        scv_call_app::AppError::ProcessLimitExceeded,
    ));
    assert_eq!(payload["error"]["code"], "limit_exceeded");
    assert!(dev_mcp::ERROR_CODES.contains(&"limit_exceeded"));
}

#[tokio::test]
async fn relay_logout_busy_explains_the_shared_lock_and_retry() {
    let (app, state_dir) = temp_app("logout-busy");
    let lock = std::fs::File::create(state_dir.join("service.lock")).unwrap();
    lock.lock().unwrap();
    let response = dev_mcp::handle_message(
        &app,
        tool_call(1, "relay", json!({"action": "logout", "force": true})),
    )
    .await
    .unwrap();
    assert_eq!(response["result"]["isError"], true);
    let error = &response["result"]["structuredContent"]["error"];
    assert_eq!(error["code"], "invalid_argument");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("scv-call login or service install"));
    assert!(message.contains("retry `scv-call relay logout`"));
    drop(lock);
    let _ = std::fs::remove_dir_all(state_dir);
}

#[test]
fn task_wait_timeout_uses_the_snapshot_before_concurrent_completion() {
    let (app, state_dir) = temp_app("wait-snapshot");
    let task = wake_task(&app, &state_dir, "finish at deadline");
    let at_deadline = app.store().get(&task.id).unwrap();
    complete_wake_task(&app, &task.id);

    let timeout = crate::task_wait_value(at_deadline).unwrap();
    assert_eq!(timeout["state"], "wake_requested");
    assert_eq!(timeout["timed_out"], true);
    assert_eq!(timeout["result"], Value::Null);

    let completed = crate::task_wait_value(app.store().get(&task.id).unwrap()).unwrap();
    assert_eq!(completed["state"], "completed");
    assert_eq!(completed["timed_out"], false);
    assert_eq!(completed["result"]["summary"], "done");
    let _ = std::fs::remove_dir_all(state_dir);
}

tokio::task_local! {
    pub(super) static AFTER_TASK_WAIT_SNAPSHOT: fn(&App, &str);
}

#[tokio::test(flavor = "current_thread")]
async fn task_wait_timeout_keeps_snapshot_when_task_completes_during_refresh() {
    let (app, state_dir) = temp_app("wait-during-refresh");
    let task = wake_task(&app, &state_dir, "finish during refresh");
    let claim = app.store().claim_next("muse").unwrap().unwrap();
    assert_eq!(claim.task.id, task.id);
    let meta = json!({
        "io.modelcontextprotocol/clientCapabilities": {
            "extensions": {"io.modelcontextprotocol/tasks": {}}
        }
    });
    let mut request = tool_call(
        1,
        "task_wait",
        json!({"task_id": task.id, "timeout_secs": 0}),
    );
    request["params"]["_meta"] = meta.clone();
    let created = dev_mcp::handle_message(&app, request).await.unwrap();
    assert_eq!(created["result"]["status"], "working", "{created}");

    let get = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tasks/get",
        "params": {"taskId": created["result"]["taskId"], "_meta": meta},
    });
    let reply = AFTER_TASK_WAIT_SNAPSHOT
        .scope(complete_wake_task, dev_mcp::handle_message(&app, get))
        .await
        .unwrap();
    assert_eq!(
        app.store().get(&task.id).unwrap().state,
        TaskState::Completed
    );
    assert_eq!(reply["result"]["status"], "completed", "{reply}");
    let result = &reply["result"]["result"]["structuredContent"];
    assert_eq!(result["task_id"], task.id);
    assert_eq!(result["timed_out"], true);
    assert_eq!(result["state"], "accepted");
    assert_eq!(result["result"], Value::Null);
    let _ = std::fs::remove_dir_all(state_dir);
}

#[tokio::test(flavor = "current_thread")]
async fn task_wait_reports_completion_between_registration_and_first_refresh() {
    let (app, state_dir) = temp_app("wait-first-refresh");
    let task = wake_task(&app, &state_dir, "finish before refresh");
    let meta = json!({
        "io.modelcontextprotocol/clientCapabilities": {
            "extensions": {"io.modelcontextprotocol/tasks": {}}
        }
    });
    let arguments = json!({"task_id": task.id, "timeout_secs": 0});
    let mut request = tool_call(1, "task_wait", arguments);
    request["params"]["_meta"] = meta.clone();
    let created = dev_mcp::handle_message(&app, request).await.unwrap();
    assert_eq!(created["result"]["status"], "working", "{created}");
    complete_wake_task(&app, &task.id);

    let reply = dev_mcp::handle_message(
        &app,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tasks/get",
            "params": {"taskId": created["result"]["taskId"], "_meta": meta},
        }),
    )
    .await
    .unwrap();
    assert_eq!(reply["result"]["status"], "completed", "{reply}");
    let result = &reply["result"]["result"]["structuredContent"];
    assert_eq!(result["task_id"], task.id);
    assert_eq!(result["state"], "completed");
    assert_eq!(result["timed_out"], false);
    assert_eq!(result["result"]["summary"], "done");
    let _ = std::fs::remove_dir_all(state_dir);
}

#[tokio::test]
async fn task_wait_handles_timeouts_and_terminal_states() {
    let (app, state_dir) = temp_app("wait-states");
    let workspace = state_dir.clone();

    let wake = wake_task(&app, &workspace, "wake");
    let waiting = crate::task_wait_json(&app, &wake.id, 0).await.unwrap();
    assert_eq!(waiting["task_id"], wake.id);
    assert_eq!(waiting["state"], "wake_requested");
    assert_eq!(waiting["result"], Value::Null);
    assert_eq!(waiting["timed_out"], true);

    let over = dev_mcp::handle_message(
        &app,
        tool_call(
            1,
            "task_wait",
            json!({ "task_id": wake.id, "timeout_secs": 601 }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(over["error"]["code"], -32601);
    assert_eq!(
        over["error"]["message"],
        "task_wait requires MCP task support; use task_get"
    );
    app.cancel(&wake.id).unwrap();

    let completed = wake_task(&app, &workspace, "completed");
    complete_wake_task(&app, &completed.id);
    let done = crate::task_wait_json(&app, &completed.id, 600)
        .await
        .unwrap();
    assert_eq!(done["state"], "completed");
    assert_eq!(done["result"]["summary"], "done");
    assert_eq!(done["timed_out"], false);

    let failed = wake_task(&app, &workspace, "failed");
    let claim = app.store().claim_next("muse").unwrap().unwrap();
    assert_eq!(claim.task.id, failed.id);
    app.store()
        .transition(&failed.id, TaskState::Failed, Some("boom".to_string()))
        .unwrap();
    let failed_wait = crate::task_wait_json(&app, &failed.id, 0).await.unwrap();
    assert_eq!(failed_wait["state"], "failed");
    assert_eq!(failed_wait["result"], Value::Null);
    assert_eq!(failed_wait["timed_out"], false);

    let cancelled = wake_task(&app, &workspace, "cancelled");
    app.cancel(&cancelled.id).unwrap();
    let cancelled_wait = crate::task_wait_json(&app, &cancelled.id, 0).await.unwrap();
    assert_eq!(cancelled_wait["state"], "cancelled");
    assert_eq!(cancelled_wait["result"], Value::Null);
    assert_eq!(cancelled_wait["timed_out"], false);

    let _ = std::fs::remove_dir_all(state_dir);
}

#[tokio::test]
async fn task_wait_keeps_waiting_from_wake_state_until_completed() {
    let (app, state_dir) = temp_app("wait-transition");
    let task = wake_task(&app, &state_dir, "transition");
    let app = Arc::new(app);
    let waiter_app = Arc::clone(&app);
    let task_id = task.id.clone();
    let waiter = tokio::spawn(async move {
        crate::task_wait_json(&waiter_app, &task_id, 5)
            .await
            .unwrap()
    });

    tokio::time::sleep(Duration::from_millis(20)).await;
    let claim = app.store().claim_next("muse").unwrap().unwrap();
    assert_eq!(claim.task.id, task.id);
    app.store()
        .submit_result(
            "muse",
            &task.id,
            TaskResult {
                summary: "done later".to_string(),
                checks: Vec::new(),
                submitted_at: "2026-12-15T00:00:00Z".to_string(),
                warnings: Vec::new(),
                delegations: Vec::new(),
                extras: Default::default(),
            },
        )
        .unwrap();

    let waited = waiter.await.unwrap();
    assert_eq!(waited["state"], "completed");
    assert_eq!(waited["result"]["summary"], "done later");
    assert_eq!(waited["timed_out"], false);

    let _ = std::fs::remove_dir_all(state_dir);
}

/// Four tasks, oldest first: completed (multi-byte summary), cancelled,
/// wake_requested, created.
fn task_list_fixture(app: &App, workspace: &std::path::Path) -> Vec<String> {
    let completed = wake_task(app, workspace, "first");
    let claim = app.store().claim_next("muse").unwrap().unwrap();
    assert_eq!(claim.task.id, completed.id);
    app.store()
        .submit_result(
            "muse",
            &completed.id,
            TaskResult {
                summary: "가".repeat(400),
                checks: Vec::new(),
                submitted_at: "2026-12-15T00:00:00Z".to_string(),
                warnings: Vec::new(),
                delegations: Vec::new(),
                extras: Default::default(),
            },
        )
        .unwrap();
    let cancelled = wake_task(app, workspace, "second");
    app.store()
        .transition(&cancelled.id, TaskState::Cancelled, None)
        .unwrap();
    let waiting = wake_task(app, workspace, "third");
    let created = app
        .store()
        .create(NewTask {
            assistant: "muse".to_string(),
            kind: TaskKind::Edit,
            workspace: workspace.to_path_buf(),
            instructions: "fourth".to_string(),
        })
        .unwrap();
    let ids = vec![completed.id, cancelled.id, waiting.id, created.id];
    let listed: Vec<String> = app
        .store()
        .list(None)
        .unwrap()
        .into_iter()
        .map(|task| task.id)
        .collect();
    assert_eq!(listed, ids, "fixture must list in creation order");
    ids
}

fn listed_ids(value: &Value) -> Vec<String> {
    value["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["id"].as_str().unwrap().to_string())
        .collect()
}

fn list_with(app: &App, summary: bool, state: Option<&str>, limit: Option<u64>) -> Value {
    let options = crate::TaskListOptions::parse(summary, state, limit).unwrap();
    crate::task_list_json(app, None, &options).unwrap()
}

#[tokio::test]
async fn task_list_default_output_is_the_full_task_records() {
    let (app, state_dir) = temp_app("list-default");
    let ids = task_list_fixture(&app, &state_dir);

    let response = dev_mcp::handle_message(&app, tool_call(1, "task_list", json!({})))
        .await
        .unwrap();
    assert_eq!(response["result"]["isError"], false);
    let listed = &response["result"]["structuredContent"];
    assert_eq!(listed_ids(listed), ids);
    assert_eq!(listed["corrupt"], json!([]));
    let keys: BTreeSet<&str> = listed
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, BTreeSet::from(["tasks", "corrupt"]));

    // Terminal tasks carry no unclaimed fields, so they equal the stored
    // record's wire form byte for byte.
    for (index, id) in ids.iter().enumerate().take(2) {
        let stored = serde_json::to_value(app.store().get(id).unwrap()).unwrap();
        assert_eq!(listed["tasks"][index], stored);
    }
    // The waiting task is the stored record plus unclaimed_secs.
    let mut waiting = listed["tasks"][2].clone();
    assert!(waiting["unclaimed_secs"].is_u64());
    let waiting = waiting.as_object_mut().unwrap();
    for key in [
        "unclaimed_secs",
        "stall_notice",
        "wake_age_secs",
        "stale_wake",
        "stale_wake_after_secs",
    ] {
        waiting.remove(key);
    }
    let stored = serde_json::to_value(app.store().get(&ids[2]).unwrap()).unwrap();
    assert_eq!(Value::Object(waiting.clone()), stored);
    assert_eq!(listed["tasks"][0]["instructions"], "first");
    assert_eq!(listed["tasks"][0]["result"]["summary"], "가".repeat(400));

    let _ = std::fs::remove_dir_all(state_dir);
}

#[test]
fn task_list_summary_has_the_compact_shape_and_truncates_by_character() {
    let (app, state_dir) = temp_app("list-summary");
    let ids = task_list_fixture(&app, &state_dir);

    let listed = list_with(&app, true, None, None);
    assert_eq!(listed_ids(&listed), ids);
    assert_eq!(listed["corrupt"], json!([]));

    let completed = listed["tasks"][0].as_object().unwrap();
    let keys: BTreeSet<&str> = completed.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "id",
            "assistant",
            "kind",
            "state",
            "workspace",
            "created_at",
            "updated_at",
            "needs_reply",
            "result_head",
        ])
    );
    assert_eq!(completed["state"], "completed");
    assert_eq!(completed["assistant"], "muse");
    assert_eq!(completed["kind"], "review");
    assert_eq!(completed["needs_reply"], false);
    let head = completed["result_head"].as_str().unwrap();
    assert_eq!(head.chars().count(), 300);
    assert_eq!(head, "가".repeat(300));

    assert_eq!(listed["tasks"][1]["result_head"], Value::Null);
    let waiting = listed["tasks"][2].as_object().unwrap();
    assert_eq!(waiting["state"], "wake_requested");
    assert!(waiting["unclaimed_secs"].is_u64());
    assert_eq!(waiting["wake_age_secs"], waiting["unclaimed_secs"]);
    assert_eq!(waiting["stale_wake"], false);
    assert!(waiting["stale_wake_after_secs"].is_u64());
    assert!(!waiting.contains_key("instructions"));
    assert!(!waiting.contains_key("history"));
    assert_eq!(listed["tasks"][3]["state"], "created");

    let _ = std::fs::remove_dir_all(state_dir);
}

#[test]
fn task_list_state_filters_keep_the_matching_tasks() {
    let (app, state_dir) = temp_app("list-state");
    let ids = task_list_fixture(&app, &state_dir);

    let cases: [(&str, Vec<&String>); 5] = [
        ("active", vec![&ids[2], &ids[3]]),
        ("terminal", vec![&ids[0], &ids[1]]),
        ("completed", vec![&ids[0]]),
        ("cancelled", vec![&ids[1]]),
        ("wake_requested", vec![&ids[2]]),
    ];
    for (state, expected) in cases {
        let listed = list_with(&app, false, Some(state), None);
        let expected: Vec<String> = expected.into_iter().cloned().collect();
        assert_eq!(listed_ids(&listed), expected, "state {state}");
    }
    assert!(listed_ids(&list_with(&app, true, Some("failed"), None)).is_empty());

    let _ = std::fs::remove_dir_all(state_dir);
}

#[test]
fn task_list_limit_keeps_the_newest_in_oldest_first_order() {
    let (app, state_dir) = temp_app("list-limit");
    let ids = task_list_fixture(&app, &state_dir);

    assert_eq!(
        listed_ids(&list_with(&app, false, None, Some(2))),
        vec![ids[2].clone(), ids[3].clone()]
    );
    assert_eq!(listed_ids(&list_with(&app, true, None, Some(500))), ids);
    assert_eq!(
        listed_ids(&list_with(&app, true, Some("terminal"), Some(1))),
        vec![ids[1].clone()]
    );

    let _ = std::fs::remove_dir_all(state_dir);
}

#[tokio::test]
async fn task_list_rejects_unknown_state_and_out_of_range_limit() {
    let (app, state_dir) = temp_app("list-invalid");
    for arguments in [
        json!({ "state": "running" }),
        json!({ "state": "Active" }),
        json!({ "limit": 0 }),
        json!({ "limit": 501 }),
        json!({ "limit": -1 }),
        json!({ "summary": "yes" }),
    ] {
        let response = dev_mcp::handle_message(&app, tool_call(1, "task_list", arguments.clone()))
            .await
            .unwrap();
        assert_eq!(response["result"]["isError"], true, "{arguments}");
        assert_eq!(
            response["result"]["structuredContent"]["error"]["code"], "invalid_argument",
            "{arguments}"
        );
    }
    let response = dev_mcp::handle_message(
        &app,
        tool_call(
            2,
            "task_list",
            json!({ "summary": true, "state": "active", "limit": 10 }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(response["result"]["isError"], false);

    let _ = std::fs::remove_dir_all(state_dir);
}
