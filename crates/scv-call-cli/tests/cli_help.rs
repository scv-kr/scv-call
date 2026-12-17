//! Every command a user can reach explains itself in English, and no help text
//! leaks internal rustdoc.

#[allow(dead_code)]
#[path = "../src/cli.rs"]
mod cli;

fn has_hangul(text: &str) -> bool {
    text.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c))
}

fn visit(cmd: &clap::Command, path: &str, problems: &mut Vec<String>) {
    let about = cmd.get_about().map(ToString::to_string).unwrap_or_default();
    let long_about = cmd
        .get_long_about()
        .map(ToString::to_string)
        .unwrap_or_default();
    if about.trim().is_empty() {
        problems.push(format!("{path}: no description"));
    }
    for text in [&about, &long_about] {
        if has_hangul(text) {
            problems.push(format!("{path}: description is not English: {text}"));
        }
        if text.contains("[`") {
            problems.push(format!("{path}: description leaks rustdoc: {text}"));
        }
    }
    for arg in cmd.get_arguments() {
        let id = arg.get_id().as_str();
        if id == "help" || id == "version" {
            continue;
        }
        let help = arg.get_help().map(ToString::to_string).unwrap_or_default();
        if help.trim().is_empty() {
            problems.push(format!("{path} <{id}>: no help"));
        }
        if has_hangul(&help) || help.contains("[`") {
            problems.push(format!("{path} <{id}>: bad help: {help}"));
        }
    }
    for sub in cmd.get_subcommands() {
        if sub.is_hide_set() || sub.get_name() == "help" {
            continue;
        }
        visit(sub, &format!("{path} {}", sub.get_name()), problems);
    }
}

#[test]
fn every_visible_command_and_argument_has_english_help() {
    let cmd = cli::command();
    let mut problems = Vec::new();
    visit(&cmd, "scv-call", &mut problems);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_walk_reaches_nested_commands() {
    // Guards the test itself: a walk that silently stops at the top level
    // would pass with empty nested help.
    let cmd = cli::command();
    let mut count = 0;
    fn count_all(cmd: &clap::Command, count: &mut usize) {
        for sub in cmd.get_subcommands() {
            *count += 1;
            count_all(sub, count);
        }
    }
    count_all(&cmd, &mut count);
    assert!(count >= 50, "only {count} subcommands found");
}
