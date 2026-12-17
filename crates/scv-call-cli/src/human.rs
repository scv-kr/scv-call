//! Human-readable presentation only; machine output keeps the original JSON.
use serde_json::Value;

use crate::{printable, printable_lines};

pub(crate) fn print_rules(value: &Value) {
    let default = value["default"].as_str();
    let assistants = value["assistants"].as_object();
    if default.is_none() && assistants.is_none_or(|entries| entries.is_empty()) {
        println!(
            "No assistant rules configured. Run `scv-call assistant rules set --help` to add one."
        );
        return;
    }
    if let Some(text) = default {
        println!("Default rules:\n{}", indent(text));
    }
    if let Some(entries) = assistants {
        for (id, rule) in entries {
            println!("Assistant {}:", printable(id));
            if let Some(branch) = rule["branch"].as_str() {
                println!("  Branch: {}", printable(branch));
            }
            if let Some(text) = rule["text"].as_str() {
                println!("{}", indent(text));
            }
        }
    }
}

fn indent(text: &str) -> String {
    printable_lines(text)
        .split('\n')
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn print_approver_status(value: &Value) {
    let assistants = value["assistants"].as_object();
    if assistants.is_none_or(|entries| entries.is_empty()) {
        println!(
            "No approver sites configured. Run `scv-call approver login <assistant>` to add one."
        );
    }
    if let Some(entries) = assistants {
        for (id, config) in entries {
            let status = &value["sites"][id.as_str()];
            let browser = status["browser"].as_str().unwrap_or("not checked");
            let login = match status["logged_in"].as_bool() {
                Some(true) => "signed in",
                Some(false) => "not signed in",
                None => "sign-in unknown",
            };
            println!(
                "{} ({}): browser {}, {}",
                printable(id),
                field(config, "site"),
                printable(browser),
                login,
            );
            if let Some(error) = status["last_error"].as_str() {
                println!("  Error: {}", printable(error));
            }
        }
    }
    if let Some(rules) = value["rules"].as_array()
        && !rules.is_empty()
    {
        println!("Approval rules ({}):", rules.len());
        for rule in rules {
            println!("  {}", approval_rule_line(rule));
        }
    }
    if let Some(recent) = value["recent"].as_array()
        && !recent.is_empty()
    {
        println!("Recent cards:");
        for card in recent {
            println!(
                "  {}: {} ({}) — {}",
                field(card, "assistant"),
                field(card, "title"),
                field(card, "decision"),
                field(card, "reason")
            );
        }
    }
}

pub(crate) fn print_approver_allow(value: &Value) {
    println!(
        "Approval rule saved: {}",
        approval_rule_line(&value["rule"])
    );
}

fn approval_rule_line(rule: &Value) -> String {
    let scope = rule["repo"]
        .as_str()
        .map_or_else(|| "no repository filter".to_owned(), printable);
    format!(
        "{}: action contains {:?} ({scope})",
        field(rule, "assistant"),
        field(rule, "action_contains"),
    )
}

fn field(value: &Value, key: &str) -> String {
    printable(value[key].as_str().unwrap_or_default())
}
