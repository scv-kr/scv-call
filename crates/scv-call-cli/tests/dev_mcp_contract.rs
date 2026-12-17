//! Contract snapshot tests for the developer `scv-call mcp` stdio surface.
//!
//! Pins `tools/list` (`tests/contract/dev_tools_list.json`) and one normalized
//! success-output shape per tool (`tests/contract/dev_outputs/<tool>.json`).
//! `initialize` must advertise the scv-call-cli crate version and the token
//! `scv-call-contract/2`.
//!
//! Error-code snapshots are not here: `dev_mcp::ERROR_CODES` is `pub(crate)`
//! in a binary-only crate, so this integration test cannot read that array.
//!
//! To generate or update snapshots after an intentional additive change:
//!
//! ```sh
//! SCV_CALL_UPDATE_CONTRACT=1 cargo test -p scv-call-cli --test dev_mcp_contract
//! ```

mod common;

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};

use serde_json::{Map, Value, json};

use common::{TempDir, git_init_with_commit, scv_call_json};

struct ContractMcp {
    child: Child,
    stdin: ChildStdin,
    lines: std::io::Lines<BufReader<std::process::ChildStdout>>,
}

impl ContractMcp {
    fn spawn(state_dir: &Path, admin: bool) -> Self {
        use std::os::unix::fs::PermissionsExt as _;

        let systemctl = state_dir.join("fake-systemctl");
        std::fs::write(
            &systemctl,
            "#!/bin/sh\n\
printf '%s\\n' \"$*\" >> \"$SCV_CALL_SYSTEMCTL_LOG\"\n\
if [ \"$2\" = is-active ]; then exit 3; fi\n\
exit 0\n",
        )
        .expect("write fake systemctl");
        std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o700))
            .expect("make fake systemctl executable");
        let mut command = Command::new(env!("CARGO_BIN_EXE_scv-call"));
        command.arg("--state-dir").arg(state_dir).arg("mcp");
        if admin {
            command.arg("--admin");
        }
        let mut child = command
            // approver_login must never start a real browser here.
            .env("SCV_CALL_CHROME", "/bin/true")
            .env("SCV_CALL_ROUTINE_HOST_ALLOWLIST", "8.8.8.8")
            .env("SCV_CALL_SYSTEMCTL", systemctl)
            .env("SCV_CALL_SYSTEMCTL_LOG", state_dir.join("systemctl.log"))
            // service_status reads $HOME/.config/systemd/user; keep the
            // developer's real unit out of the snapshot.
            .env("HOME", state_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn scv-call mcp");
        let stdin = child.stdin.take().expect("mcp stdin");
        let stdout = child.stdout.take().expect("mcp stdout");
        Self {
            child,
            stdin,
            lines: BufReader::new(stdout).lines(),
        }
    }

    fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{request}").expect("write mcp request");
        self.stdin.flush().expect("flush mcp request");
        let line = self
            .lines
            .next()
            .expect("scv-call mcp closed stdout")
            .expect("read mcp response");
        serde_json::from_str(&line)
            .unwrap_or_else(|err| panic!("mcp response is not json: {err}: {line}"))
    }

    fn call_tool(&mut self, id: i64, name: &str, arguments: Value) -> Value {
        if name == "task_wait" {
            let meta = json!({
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": {
                    "name": "contract-test",
                    "version": "0"
                },
                "io.modelcontextprotocol/clientCapabilities": {
                    "extensions": { "io.modelcontextprotocol/tasks": {} }
                }
            });
            let created = self.request(
                id,
                "tools/call",
                json!({
                    "name": name,
                    "arguments": arguments,
                    "_meta": meta,
                }),
            );
            assert_eq!(created["result"]["resultType"], "task");
            let task_id = created["result"]["taskId"].as_str().unwrap().to_string();
            for _ in 0..20 {
                let reply =
                    self.request(id, "tasks/get", json!({ "taskId": task_id, "_meta": meta }));
                if reply["result"]["status"] == "completed" {
                    return reply["result"]["result"]["structuredContent"].clone();
                }
                assert_eq!(reply["result"]["status"], "working");
            }
            panic!("task_wait did not complete");
        }
        let reply = self.request(
            id,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        );
        assert_eq!(
            reply["result"]["isError"].as_bool(),
            Some(false),
            "tool {name} failed: {reply}"
        );
        reply["result"]["structuredContent"].clone()
    }
}

impl Drop for ContractMcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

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
                "missing contract snapshot {}. Generate it with:\n  SCV_CALL_UPDATE_CONTRACT=1 cargo test -p scv-call-cli --test dev_mcp_contract",
                path.display()
            );
        }
        Err(err) => panic!("failed to read {}: {err}", path.display()),
    };
    assert_eq!(
        expected,
        rendered,
        "contract snapshot {} drifted; if this is an intentional additive change, run:\n  SCV_CALL_UPDATE_CONTRACT=1 cargo test -p scv-call-cli --test dev_mcp_contract",
        path.display()
    );
}

#[test]
fn contract_token_requires_a_word_boundary() {
    assert!(contains_contract_token("contract: scv-call-contract/2."));
    assert!(contains_contract_token("scv-call-contract/2"));
    assert!(!contains_contract_token("scv-call-contract/20"));
    assert!(!contains_contract_token("xscv-call-contract/2"));
    assert!(!contains_contract_token("scv-call-contract/2-beta"));
}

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
            | "poll"
            | "mcp_events"
            | "pending"
            | "delivered"
            | "no_subscription"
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

#[test]
fn dev_mcp_contract_snapshots() {
    let state = TempDir::new("dev-mcp-contract");
    let workspace = TempDir::new("dev-mcp-ws");
    git_init_with_commit(workspace.path());
    let (code, _) = scv_call_json(
        state.path(),
        &["assistant", "register", "alpha", "--wake", "poll"],
    );
    assert_eq!(code, 0, "register assistant");
    let (code, _) = scv_call_json(
        state.path(),
        &["assistant", "register", "hooky", "--wake", "presence-hook"],
    );
    assert_eq!(code, 0, "register presence-hook assistant");
    fake_relay_account(state.path());

    let mut mcp = ContractMcp::spawn(state.path(), true);
    let init = mcp.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "contract-test", "version": "0"}
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call-admin");
    assert_eq!(
        init["result"]["serverInfo"]["version"].as_str(),
        Some(env!("CARGO_PKG_VERSION")),
        "serverInfo.version must be the scv-call-cli crate version"
    );
    let instructions = init["result"]["instructions"]
        .as_str()
        .expect("initialize instructions");
    assert!(
        contains_contract_token(instructions),
        "instructions missing contract token scv-call-contract/2: {instructions}"
    );

    let list = mcp.request(2, "tools/list", json!({}));
    check_snapshot("dev_tools_list.json", &list["result"]);
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 16);
    {
        let mut everyday = ContractMcp::spawn(state.path(), false);
        everyday.request(1, "initialize", json!({"protocolVersion": "2025-03-26"}));
        let list = everyday.request(2, "tools/list", json!({}));
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 8);
        check_snapshot("dev_tools_list_everyday.json", &list["result"]);
    }

    let workspace_arg = workspace.path().to_string_lossy().into_owned();
    let mut task_id = String::new();
    for (id, name) in (3_i64..).zip(EXAMPLE_ORDER) {
        if *name == "task_send" {
            let store = scv_call_core::FileStore::open(state.path()).unwrap();
            store.claim_next("alpha").unwrap().unwrap();
        }
        let payload = call_example(&mut mcp, name, id, &workspace_arg, &task_id);
        if *name == "task_get" {
            assert_eq!(payload["messages"][0]["actor"], "owner");
            assert_eq!(payload["messages"][0]["text"], "Still working?");
            let (code, sent) =
                scv_call_json(state.path(), &["task", "send", &task_id, "Status?\nPlease"]);
            assert_eq!(code, 0);
            assert_eq!(sent["wake"], "pending");
            assert_eq!(sent["seq"], 2);
            let (code, page) = scv_call_json(
                state.path(),
                &["task", "messages", &task_id, "--after-seq", "1"],
            );
            assert_eq!(code, 0);
            assert_eq!(page["messages"].as_array().unwrap().len(), 1);
            assert_eq!(page["messages"][0]["text"], "Status?\nPlease");
            assert_eq!(page["next_seq"], 2);
            assert_eq!(page["more"], false);
            let store = scv_call_core::FileStore::open(state.path()).unwrap();
            let app = scv_call_app::App::new(std::sync::Arc::new(store));
            for _ in 0..31 {
                app.post_message("alpha", &task_id, &"답".repeat(161))
                    .unwrap();
            }
            let first = mcp.call_tool(998, "task_get", json!({"id": task_id}));
            assert_eq!(first["messages"].as_array().unwrap().len(), 32);
            assert_eq!(first["next_cursor"]["messages"], 32);
            assert_eq!(first["more"], true);
            let last = mcp.call_tool(
                999,
                "task_get",
                json!({"id": task_id, "after": first["next_cursor"]}),
            );
            assert_eq!(last["messages"][0]["actor"], "assistant");
            assert_eq!(last["messages"][0]["text"], "답".repeat(161));
            assert_eq!(last["next_cursor"]["messages"], 33);
            assert_eq!(last["more"], false);
            let watch = mcp.call_tool(1000, "task_get", json!({"id": task_id}));
            assert_eq!(last["messages"].as_array().unwrap().len(), 1);
            let expected = format!("alpha said: {}", "답".repeat(160));
            assert!(
                watch["lines"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|line| { line.as_str().unwrap().ends_with(&expected) })
            );
            assert!(watch["lines"].as_array().unwrap().iter().any(|line| {
                line.as_str()
                    .unwrap()
                    .contains("Owner: Status?\\u{a}Please")
            }));
        }
        if name == &"assistant_routine_set" {
            assert!(
                !payload.to_string().contains("contract-routine-secret"),
                "routine set output must not contain secret key: {payload}"
            );
        }
        if matches!(*name, "task_create" | "session_open") {
            task_id = payload["task_id"]
                .as_str()
                .expect("created task_id")
                .to_string();
        }
        check_snapshot(&format!("dev_outputs/{name}.json"), &shape(&payload));
    }
}

const EXAMPLE_ORDER: &[&str] = &[
    "assistant_list",
    "assistant_connect",
    "assistant_connect_link",
    "assistant_set_wake",
    "assistant_set_shell",
    "assistant_routine_set",
    "assistant_routine_show",
    "assistant_routine_clear",
    "assistant_rules_set",
    "assistant_rules_show",
    "task_create",
    "task_list",
    "task_wait",
    "task_wake",
    "task_send",
    "task_get",
    "check_set",
    "check_list",
    "agent_enable",
    "agent_list",
    "approver_allow",
    "approver_login",
    "approver_status",
    "relay_status",
    "service_status",
    "service_restart",
    "task_cancel",
    "session_open",
    "session_close",
    "check_remove",
    "agent_disable",
    "relay_logout",
];

fn call_example(
    mcp: &mut ContractMcp,
    name: &str,
    id: i64,
    workspace: &str,
    task_id: &str,
) -> Value {
    let args = match name {
        "assistant_list" => json!({}),
        "assistant_connect" => json!({"platform": "muse", "id": "hooky"}),
        "assistant_connect_link" => {
            json!({"id": "hooky", "public_base_url": "https://example.com"})
        }
        "assistant_set_wake" => json!({"id": "alpha", "wake": "poll"}),
        "assistant_set_shell" => json!({"id": "alpha", "mode": "off"}),
        "assistant_routine_set" => json!({
            "id": "alpha",
            "url": "https://8.8.8.8/hook",
            "key": "contract-routine-secret",
        }),
        "assistant_routine_show" => json!({"id": "alpha"}),
        "assistant_routine_clear" => json!({"id": "alpha"}),
        "assistant_rules_set" => {
            json!({"id": "alpha", "branch": "alpha", "text": "PRs go to main."})
        }
        "assistant_rules_show" => json!({}),
        "task_create" => json!({
            "assistant": "alpha",
            "kind": "edit",
            "workspace_exact": true,
            "workspace": workspace,
            "instructions": "do the thing",
        }),
        "task_list" => json!({}),
        "task_wait" => json!({"task_id": task_id, "timeout_secs": 0}),
        "task_send" => json!({"id": task_id, "text": "Still working?"}),
        "task_get" => json!({"id": task_id}),
        "task_wake" => json!({"id": task_id}),
        "session_open" => json!({"assistant": "alpha", "workspace": workspace}),
        "task_cancel" | "session_close" => json!({"id": task_id}),
        "check_set" => json!({
            "workspace": workspace,
            "name": "build",
            "argv": ["true"],
            "env_pass": ["LANG"],
        }),
        "check_list" => json!({"workspace": workspace}),
        "check_remove" => json!({"workspace": workspace, "name": "build"}),
        "agent_enable" => json!({
            "workspace": workspace,
            "agent": "claude",
            "model": "sonnet",
            "env_pass": ["LANG"],
        }),
        "agent_list" => json!({"workspace": workspace}),
        "agent_disable" => json!({"workspace": workspace, "agent": "claude"}),
        "approver_allow" => json!({
            "assistant": "alpha",
            "action_contains": "Create a GitHub branch",
            "repo": "example-owner/scv-call",
        }),
        "approver_login" => json!({"assistant": "alpha", "port": 1}),
        "approver_status" => json!({}),
        "relay_status" => json!({}),
        "service_status" => json!({}),
        "service_restart" => json!({}),
        "relay_logout" => json!({"force": true}),
        other => panic!("add an example for {other}"),
    };
    let (tool, action) = match name {
        "assistant_connect_link" => ("assistant", Some("connect_link")),
        "assistant_set_wake" => ("assistant", Some("set_wake")),
        "assistant_set_shell" => ("assistant", Some("set_shell")),
        "assistant_routine_set" => ("routine", Some("set")),
        "assistant_routine_clear" => ("routine", Some("clear")),
        "assistant_routine_show" => ("routine", Some("show")),
        "assistant_rules_set" => ("rules", Some("set")),
        "assistant_rules_show" => ("rules", Some("show")),
        name if name.starts_with("task_") => (name, None),
        name => {
            let (tool, action) = name.split_once('_').expect("registered example");
            (tool, Some(action))
        }
    };
    let mut args = args;
    if let Some(action) = action {
        args["action"] = json!(action);
    }
    mcp.call_tool(id, tool, args)
}

fn fake_relay_account(state_dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let relay = state_dir.join("relay");
    std::fs::create_dir_all(&relay).expect("create relay dir");
    let path = relay.join("account.json");
    std::fs::write(
        &path,
        r#"{"origin":"https://scv.email","user_id":"u1","channel_id":"c1"}"#,
    )
    .expect("write relay account");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("relay account permissions");
}
