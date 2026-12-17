mod common;

use std::collections::BTreeSet;

use common::{TestServer, fetch_token, mcp};
use scv_call_core::ShellMode;
use serde_json::{Value, json};

// Also reject retired names in unmarked prose. Backticks mark all current
// cross-tool references; field names, literal values and errors stay unmarked.
const RETIRED: &[&str] = &[
    "read_file",
    "git_status",
    "git_diff",
    "append_file",
    "replace_in_file",
    "apply_patch",
    "process_list",
    "process_read",
    "process_kill",
    "delegate_start",
    "delegate_send",
    "delegate_read",
    "delegate_cancel",
    "former",
    "previously",
];

fn validate_description(schema: &Value, path: &str, names: &BTreeSet<&str>) -> Result<(), String> {
    let text = schema["description"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| format!("{path}: missing description"))?;
    let mut references = text.split('`').skip(1);
    while let Some(name) = references.next() {
        if references.next().is_none() {
            return Err(format!("{path}: unclosed tool reference"));
        }
        if !names.contains(name) {
            return Err(format!("{path}: unknown tool reference {name}"));
        }
    }
    for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if RETIRED.contains(&word) {
            return Err(format!("{path}: stale reference {word}"));
        }
    }
    Ok(())
}

fn validate_parameter_tree(
    schema: &Value,
    path: &str,
    names: &BTreeSet<&str>,
    root: bool,
) -> Result<(), String> {
    if !root {
        validate_description(schema, path, names)?;
    }
    if let Some(fields) = schema["properties"].as_object() {
        for (name, field) in fields {
            validate_parameter_tree(field, &format!("{path}.{name}"), names, false)?;
        }
    }
    if let Some(items) = schema.get("items") {
        validate_parameter_tree(items, &format!("{path}[]"), names, false)?;
    }
    Ok(())
}

#[tokio::test]
async fn live_tool_descriptions_cover_all_parameters_and_reference_listed_tools() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let bearer = fetch_token(&client, &server.base_url, &secret).await;
    for (delegation, shell, count, id) in [
        (false, true, 13, 1),
        (true, true, 14, 2),
        (true, false, 11, 3),
    ] {
        server.store.set_delegation(delegation).unwrap();
        server
            .store
            .set_assistant_shell("alpha", if shell { ShellMode::On } else { ShellMode::Off })
            .unwrap();
        let list = mcp(
            &client,
            &server.base_url,
            &bearer,
            id,
            "tools/list",
            json!({}),
        )
        .await;
        let tools = list["result"]["tools"].as_array().expect("tool list");
        let names: BTreeSet<_> = tools
            .iter()
            .map(|tool| tool["name"].as_str().expect("tool name"))
            .collect();
        assert_eq!(tools.len(), count);
        assert_eq!(names.len(), count, "duplicate tool name");
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            validate_description(tool, name, &names).unwrap();
            validate_parameter_tree(&tool["inputSchema"], name, &names, true).unwrap();
            if !shell && name == "get_assignment" {
                let description = tool["description"].as_str().unwrap();
                assert!(!description.contains("delegate_agents"));
            }
        }
    }
    server.cleanup();
}

#[tokio::test]
async fn shell_off_instructions_keep_checks_but_not_shell_commands() {
    let server = TestServer::start().await;
    let client = TestServer::http_client();
    let secret = server.register("alpha");
    let bearer = fetch_token(&client, &server.base_url, &secret).await;
    server
        .store
        .set_assistant_shell("alpha", ShellMode::Off)
        .unwrap();
    for (id, method) in [(1, "initialize"), (2, "server/discover")] {
        let reply = mcp(&client, &server.base_url, &bearer, id, method, json!({})).await;
        let instructions = reply["result"]["instructions"].as_str().unwrap();
        assert!(instructions.contains("run_check"));
        assert!(!instructions.contains("run_command"));
    }
    server.cleanup();
}

#[test]
fn description_check_rejects_undeclared_tools_and_undocumented_nested_parameters() {
    let names = BTreeSet::from(["process"]);
    assert!(
        validate_description(&json!({"description": "Use `process`."}), "tool", &names).is_ok()
    );
    for description in ["Use `unknown_tool`.", "Use process_read.", "Use `process."] {
        assert!(
            validate_description(&json!({"description": description}), "tool", &names).is_err()
        );
    }
    let schema = json!({"properties": {"checks": {"description": "Checks.", "items": {
        "description": "One check.", "properties": {"name": {"type": "string"}}
    }}}});
    assert_eq!(
        validate_parameter_tree(&schema, "submit_result", &names, true),
        Err("submit_result.checks[].name: missing description".into())
    );
}
