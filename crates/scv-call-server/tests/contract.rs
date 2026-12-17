//! Contract snapshot tests for the remote `/mcp` tool surface.
//!
//! Pins `tools/list` (`tests/contract/tools_list.json`), the stable
//! `ToolError` code list (`tests/contract/error_codes.json`), and one
//! normalized success-output shape per tool
//! (`tests/contract/outputs/<tool>.json`). `initialize` must advertise the
//! scv-call-server crate version and the token `scv-call-contract/2`.
//!
//! To generate or update snapshots after an intentional additive change:
//!
//! ```sh
//! SCV_CALL_UPDATE_CONTRACT=1 cargo test -p scv-call-server --test contract
//! ```

mod common;

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::PathBuf;

use serde_json::{Map, Value, json};

use common::{TestServer, fetch_token, mcp, tool};
use scv_call_core::AgentDef;
use scv_call_delegate::adapter::AgentKind;

fn sort_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, Value> =
                map.iter().map(|(k, v)| (k, sort_value(v))).collect();
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_value).collect()),
        other => other.clone(),
    }
}

fn canonical_json(value: &Value) -> String {
    let mut rendered =
        serde_json::to_string_pretty(&sort_value(value)).expect("serialize contract snapshot");
    rendered.push('\n');
    rendered
}

fn check_snapshot(filename: &str, actual: &Value) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/contract")
        .join(filename);
    let rendered = canonical_json(actual);
    if std::env::var("SCV_CALL_UPDATE_CONTRACT").as_deref() == Ok("1") {
        let dir = path.parent().expect("snapshot parent dir");
        std::fs::create_dir_all(dir).expect("create contract snapshot dir");
        std::fs::write(&path, &rendered).expect("write contract snapshot");
        return;
    }
    let expected = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            panic!(
                "missing contract snapshot {}. Generate it with:\n  SCV_CALL_UPDATE_CONTRACT=1 cargo test -p scv-call-server --test contract",
                path.display()
            );
        }
        Err(err) => panic!("failed to read {}: {err}", path.display()),
    };
    assert_eq!(
        expected,
        rendered,
        "contract snapshot {} drifted; if this is an intentional additive change, run:\n  SCV_CALL_UPDATE_CONTRACT=1 cargo test -p scv-call-server --test contract",
        path.display()
    );
}

#[tokio::test]
async fn tools_list_matches_contract_snapshot() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let bearer = fetch_token(&client, &server.base_url, &secret).await;

    let init = mcp(
        &client,
        &server.base_url,
        &bearer,
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "contract-test", "version": "0"}
        }),
    )
    .await;
    assert_eq!(
        init["result"]["serverInfo"]["name"].as_str(),
        Some("scv-call-server")
    );
    assert_eq!(
        init["result"]["serverInfo"]["version"].as_str(),
        Some(env!("CARGO_PKG_VERSION")),
        "serverInfo.version must be the scv-call-server crate version"
    );
    let instructions = init["result"]["instructions"]
        .as_str()
        .expect("initialize instructions");
    assert!(
        contains_contract_token(instructions),
        "instructions missing contract token scv-call-contract/2: {instructions}"
    );

    let list = mcp(
        &client,
        &server.base_url,
        &bearer,
        2,
        "tools/list",
        json!({}),
    )
    .await;
    check_snapshot("tools_list.json", &list["result"]);
    server.cleanup();
}

#[test]
fn error_codes_match_contract_snapshot() {
    check_snapshot(
        "error_codes.json",
        &json!(scv_call_server::tool_error_codes()),
    );
}

#[test]
fn contract_token_requires_a_word_boundary() {
    assert!(contains_contract_token("Contract: scv-call-contract/2."));
    assert!(contains_contract_token("scv-call-contract/2"));
    assert!(!contains_contract_token("scv-call-contract/20"));
    assert!(!contains_contract_token("xscv-call-contract/2"));
    assert!(!contains_contract_token("scv-call-contract/2-beta"));
}

/// `scv-call-contract/2` as a whole token. A following digit or identifier
/// character, as in `scv-call-contract/20`, does not match.
fn contains_contract_token(text: &str) -> bool {
    let token = "scv-call-contract/2";
    let mut start = 0;
    while let Some(rel) = text[start..].find(token) {
        let index = start + rel;
        let end = index + token.len();
        let before_ok = text[..index]
            .chars()
            .next_back()
            .is_none_or(|ch| !is_token_char(ch));
        let after_ok = text[end..]
            .chars()
            .next()
            .is_none_or(|ch| !is_token_char(ch));
        if before_ok && after_ok {
            return true;
        }
        start = index + 1;
    }
    false
}

fn is_token_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

/// Field names, JSON types, and fixed enum tokens. Volatile strings and
/// numbers become `"<string>"` and `"<number>"`. Arrays keep the first
/// element's shape only.
fn shape(value: &Value) -> Value {
    match value {
        Value::Array(items) => {
            let mut shaped = Vec::new();
            if let Some(first) = items.first() {
                shaped.push(shape(first));
            }
            Value::Array(shaped)
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, child) in map {
                out.insert(key.clone(), shape(child));
            }
            Value::Object(out)
        }
        Value::String(text) if is_fixed_enum(text) => Value::String(text.clone()),
        Value::String(_) => Value::String("<string>".into()),
        Value::Number(_) => Value::String("<number>".into()),
        other => other.clone(),
    }
}

fn is_fixed_enum(text: &str) -> bool {
    matches!(
        text,
        "review"
            | "edit"
            | "created"
            | "wake_requested"
            | "wake_delivered"
            | "wake_failed"
            | "accepted"
            | "completed"
            | "failed"
            | "cancelled"
            | "passed"
            | "not_run"
            | "running"
            | "read_only"
            | "read_write"
            | "file"
            | "dir"
            | "symlink"
    )
}

#[tokio::test]
async fn tool_output_shapes_match_contract_snapshots() {
    let server = TestServer::start().await;
    // Every tool, delegate included, has an output snapshot.
    server.store.set_delegation(true).expect("delegation on");
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let bearer = fetch_token(&client, &server.base_url, &secret).await;
    let list = mcp(
        &client,
        &server.base_url,
        &bearer,
        1,
        "tools/list",
        json!({}),
    )
    .await;
    let names: Vec<String> = list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|entry| entry["name"].as_str().expect("tool name").to_string())
        .collect();

    let workspace = server.workspace("shape");
    std::fs::write(workspace.join("hello.txt"), "hello\n").expect("seed file");
    server.set_check(&workspace, "build", &["sh", "-c", "printf hi"]);
    let task = server.create_edit_task("alpha", workspace.clone()).await;

    for name in &names {
        if !EXAMPLE_ORDER.contains(&name.as_str()) {
            panic!("add an example for {name}");
        }
    }
    let fake = std::env::temp_dir().join(format!("scv-call-contract-fake-{}", std::process::id()));
    // The first turn holds its output until the test has the delegate start
    // response, so that snapshot always shows a running turn without a
    // native id (bounded at ~30 s so a failed test never leaves it behind).
    let go = std::env::temp_dir().join(format!("scv-call-contract-go-{}", std::process::id()));
    let _ = std::fs::remove_file(&go);
    std::fs::write(
        &fake,
        format!("i=0; while [ ! -e '{}' ] && [ $i -lt 3000 ]; do sleep 0.01; i=$((i+1)); done\n", go.display())
            + "echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"123e4567-e89b-12d3-a456-426614174000\"}'\n\
         echo '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"working on it\"}]}}'\n\
         echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"contract done\"}'\n",
    )
    .expect("write fake agent");
    let _overridden = server.app.clone().with_program_override(
        AgentKind::Claude,
        vec!["sh".to_string(), fake.to_string_lossy().into_owned()],
    );
    server
        .store
        .enable_agent(
            &workspace,
            AgentDef {
                agent: "claude".to_string(),
                model: None,
                env_pass: Vec::new(),
            },
        )
        .expect("enable agent");

    let mut id = 2;
    let mut session = String::new();
    for name in example_call_order() {
        if !names.iter().any(|listed| listed == name) {
            continue;
        }
        // Only after the start example created the session.
        if name == "delegate" && !session.is_empty() {
            wait_for_terminal(
                &client,
                &server.base_url,
                &bearer,
                &task.id,
                &session,
                &mut id,
            )
            .await;
        }
        if name == "run_command" {
            let (failed, started) = tool(
                &client,
                &server.base_url,
                &bearer,
                id,
                "run_command",
                json!({"task_id": task.id, "command": "exec sleep 300", "background": true}),
            )
            .await;
            assert!(!failed, "{started}");
            assert_eq!(started["process_id"], "p1");
            id += 1;
        }
        let payload = call_example(
            &client,
            &server.base_url,
            &bearer,
            &task.id,
            &session,
            name,
            id,
        )
        .await;
        if name == "delegate" {
            std::fs::write(&go, "").expect("release fake agent");
            session = payload["session_id"]
                .as_str()
                .expect("session id")
                .to_string();
        }
        id += 1;
        check_snapshot(&format!("outputs/{name}.json"), &shape(&payload));
    }
    let _ = std::fs::remove_file(&go);
    server.cleanup();
}

/// The follow-up needs a terminal turn; the fake agent finishes fast, so
/// poll `delegate` action read until it does.
async fn wait_for_terminal(
    client: &reqwest::Client,
    base_url: &str,
    bearer: &str,
    task_id: &str,
    session: &str,
    next_id: &mut i64,
) {
    for _ in 0..200 {
        let (failed, payload) = tool(
            client,
            base_url,
            bearer,
            *next_id,
            "delegate",
            json!({"task_id": task_id, "action": "read", "session_id": session}),
        )
        .await;
        *next_id += 1;
        assert!(
            !failed,
            "delegate action read must succeed while waiting: {payload}"
        );
        match payload["state"].as_str() {
            Some("running") | Some("cancelling") => {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Some(_) => return,
            None => panic!("delegate action read without state: {payload}"),
        }
    }
    panic!("fake turn did not finish in time");
}

/// Tool order mirrors `tools/list`, and `submit_result` runs last. `tools/list`
/// decides which of these run; a listed name missing here fails the test.
const EXAMPLE_ORDER: &[&str] = &[
    "get_assignment",
    "list_dir",
    "read_files",
    "search_files",
    "glob_files",
    "git",
    "write_file",
    "edit_file",
    // Delegation runs before the check so the submit example still shows a
    // passing check: starting a turn bumps the write generation, which
    // invalidates previously recorded runs. `example_call_order` likewise
    // moves `run_command` before `run_check`.
    "delegate",
    "run_check",
    "run_command",
    "process",
    "post_message",
    "submit_result",
];

/// `run_command` runs before `run_check` even though `tools/list` lists it
/// after, because it bumps the write generation and would otherwise
/// invalidate the check recorded by `run_check`.
fn example_call_order() -> Vec<&'static str> {
    let mut order = EXAMPLE_ORDER.to_vec();
    if let Some(command) = order.iter().position(|name| *name == "run_command") {
        let name = order.remove(command);
        let check = order
            .iter()
            .position(|name| *name == "run_check")
            .unwrap_or(order.len());
        order.insert(check, name);
    }
    order
}

/// Name → one deterministic success call. A tool returned by `tools/list`
/// and missing here fails with `add an example for <tool>`.
async fn call_example(
    client: &reqwest::Client,
    base_url: &str,
    bearer: &str,
    task_id: &str,
    _session: &str,
    name: &str,
    id: i64,
) -> Value {
    let args = match name {
        "get_assignment" => json!({}),
        "list_dir" => json!({"task_id": task_id, "path": "."}),
        "read_files" => json!({"task_id": task_id, "paths": ["hello.txt"]}),
        "search_files" => json!({"task_id": task_id, "pattern": "hello"}),
        "glob_files" => json!({"task_id": task_id, "pattern": "*.txt"}),
        "git" => {
            json!({"task_id": task_id, "action": "diff", "staged": false, "paths": ["hello.txt"]})
        }
        "write_file" => json!({"task_id": task_id, "path": "extra.txt", "content": "x\n"}),
        "edit_file" => {
            json!({"task_id": task_id, "path": "hello.txt", "edits": [{"old": "hello", "new": "edited"}]})
        }
        "run_check" => json!({"task_id": task_id, "name": "build"}),
        "process" => json!({"task_id": task_id, "action": "read", "process_id": "p1"}),
        "run_command" => json!({"task_id": task_id, "command": "printf run-command"}),
        "delegate" => {
            json!({"task_id": task_id, "action": "start", "agent": "claude", "instructions": "do it"})
        }
        "post_message" => json!({"task_id": task_id, "text": "checking hello.txt"}),
        "submit_result" => json!({"task_id": task_id, "summary": "done", "checks": []}),
        other => panic!("add an example for {other}"),
    };
    let (failed, payload) = tool(client, base_url, bearer, id, name, args).await;
    assert!(!failed, "{name} example must succeed: {payload}");
    payload
}
