mod common;

#[allow(dead_code)]
#[path = "../src/cli.rs"]
mod cli;

use common::{McpStdio, TempDir};
use serde_json::{Value, json};

// Product copy names the assistants Dot, Muse, Grokbot, Duet and Gemini
// Agent, not the services they run on. User-chosen IDs and arbitrary
// message content are intentionally not inspected.
const SERVICE_NAMES: &[&str] = &["ChatGPT", "Grok", "Claude"];

fn check_words(text: &str, surface: &str, problems: &mut Vec<String>) {
    for word in text.split(|c: char| !c.is_alphanumeric() && c != '_') {
        if SERVICE_NAMES.contains(&word) {
            problems.push(format!("{surface}: {word}"));
        }
    }
}

fn check_help(cmd: &mut clap::Command, path: &str, problems: &mut Vec<String>) {
    check_words(&cmd.render_help().to_string(), path, problems);
    check_words(&cmd.render_long_help().to_string(), path, problems);
    for sub in cmd.get_subcommands_mut() {
        if !sub.is_hide_set() && sub.get_name() != "help" {
            check_help(sub, &format!("{path} {}", sub.get_name()), problems);
        }
    }
}

fn check_descriptions(node: &Value, path: &str, problems: &mut Vec<String>) {
    match node {
        Value::Object(fields) => {
            for (key, value) in fields {
                if key == "description" {
                    if let Some(text) = value.as_str() {
                        check_words(text, path, problems);
                    }
                } else {
                    check_descriptions(value, &format!("{path}.{key}"), problems);
                }
            }
        }
        Value::Array(values) => {
            for (i, value) in values.iter().enumerate() {
                check_descriptions(value, &format!("{path}[{i}]"), problems);
            }
        }
        _ => {}
    }
}

#[test]
fn product_help_and_dev_mcp_use_assistant_names() {
    let mut problems = Vec::new();
    check_help(&mut cli::command(), "scv-call", &mut problems);

    let state = TempDir::new("platform-names");
    let mut mcp = McpStdio::spawn(state.path());
    let init = mcp.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "platform-names-test", "version": "0"}
        }),
    );
    let instructions = init["result"]["instructions"]
        .as_str()
        .expect("dev MCP instructions");
    check_words(instructions, "dev MCP instructions", &mut problems);
    let list = mcp.request(2, "tools/list", json!({}));
    let tools = list["result"]["tools"]
        .as_array()
        .expect("dev MCP tool list");
    assert!(
        tools.iter().any(|tool| tool["name"] == "assistant"),
        "admin tool list was not inspected"
    );
    for tool in tools {
        let name = tool["name"].as_str().expect("tool name");
        check_descriptions(tool, &format!("dev MCP {name}"), &mut problems);
    }

    assert!(
        problems.is_empty(),
        "Service names instead of assistant names in product text:\n{}",
        problems.join("\n")
    );
}
