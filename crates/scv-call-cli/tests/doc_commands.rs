//! Every `scv-call ...` line in a fenced code block of README.md, README.en.md and, when the
//! repository carries them, docs/spec/*.md must parse with the real clap definition, so the docs cannot
//! drift from the CLI unnoticed. Placeholders (`<id>`, `<path>`, `<https://...>`),
//! optional `[...]` and required `(... | ...)` groups and `a|b` alternatives are
//! replaced with sample values (first alternative), and the line is only parsed
//! with `try_get_matches_from`, never executed.

#[allow(dead_code)]
#[path = "../src/cli.rs"]
mod cli;

use std::fs;
use std::path::{Path, PathBuf};

/// Code-block lines that start with `scv-call ` but are not commands. Keep this
/// short and say why each entry is here; an entry that no longer matches any
/// line fails the test so the list cannot rot.
const NOT_COMMANDS: &[(&str, &str)] = &[(
    "scv-call service on your machine",
    "README.en.md architecture diagram, not a command",
)];

#[derive(Debug)]
struct DocCommand {
    source: String,
    text: String,
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn doc_files() -> Vec<PathBuf> {
    let root = repo_root();
    // The public source tree ships without docs/; the development repository
    // keeps the specs and checks them too.
    let mut specs: Vec<PathBuf> = match fs::read_dir(root.join("docs/spec")) {
        Ok(entries) => entries
            .map(|entry| entry.expect("docs/spec entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
            .collect(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(err) => panic!("read docs/spec: {err}"),
    };
    specs.sort();
    let mut files = vec![root.join("README.md"), root.join("README.en.md")];
    files.extend(specs);
    files
}

/// Lines starting with `scv-call ` inside fenced code blocks, with trailing-`\`
/// continuation lines joined.
fn extract(name: &str, content: &str) -> Vec<DocCommand> {
    let mut out = Vec::new();
    let mut in_fence = false;
    let mut lines = content.lines().enumerate();
    while let Some((idx, line)) = lines.next() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence || !trimmed.starts_with("scv-call ") {
            continue;
        }
        let mut text = trimmed.trim_end().to_string();
        while text.ends_with('\\') {
            text.pop();
            match lines.next() {
                Some((_, next)) => {
                    text.push(' ');
                    text.push_str(next.trim());
                }
                None => break,
            }
        }
        out.push(DocCommand {
            source: format!("{name}:{}", idx + 1),
            text,
        });
    }
    out
}

fn strip_comment(text: &str) -> &str {
    let code = match text.find(" #") {
        Some(at) => &text[..at],
        None => text,
    };
    code.trim_end()
}

/// The part before the first `|` that is not inside a `<...>` placeholder.
fn first_alternative(text: &str) -> &str {
    let mut depth = 0usize;
    for (at, c) in text.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            '|' if depth == 0 => return &text[..at],
            _ => {}
        }
    }
    text
}

/// Replaces each `[...]` and `(...)` group, innermost first, with its first
/// alternative, so optional flags are exercised too.
fn resolve_groups(mut text: String, source: &str) -> String {
    while let Some(close) = text.find([']', ')']) {
        let open_char = if text.as_bytes()[close] == b']' {
            '['
        } else {
            '('
        };
        let open = text[..close]
            .rfind(open_char)
            .unwrap_or_else(|| panic!("{source}: unbalanced group in {text:?}"));
        let inner = first_alternative(&text[open + 1..close]).trim().to_string();
        text.replace_range(open..=close, &inner);
    }
    text
}

fn sample_value<'a>(inner: &'a str, source: &str) -> &'a str {
    let (first, has_alternatives) = match inner.split_once('|') {
        Some((first, _)) => (first, true),
        None => (inner, false),
    };
    match first {
        "id" | "task_id" | "assistant" => "muse",
        "path" | "dir" => "/tmp/repo",
        "URL" | "https://..." => "https://relay.example.com",
        "N" | "P" | "S" | "cursor" => "1",
        "name" => "test",
        "NAME" => "API_KEY",
        "text" => "hello",
        "model" => "sonnet",
        "mode" => "poll",
        "argv" => "cargo",
        "owner/repo" => "owner/repo",
        "owner/repo#N" => "owner/repo#1",
        // A literal choice such as `<review|edit>`.
        literal if has_alternatives => literal,
        other => {
            panic!("{source}: no sample value for placeholder <{other}>; add one to sample_value")
        }
    }
}

fn fill_placeholders(text: &str, source: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let end = start
            + rest[start..]
                .find('>')
                .unwrap_or_else(|| panic!("{source}: unclosed placeholder in {text:?}"));
        out.push_str(sample_value(&rest[start + 1..end], source));
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Whitespace split honoring double quotes; an unquoted `a|b` word keeps `a`.
fn split_args(text: &str, source: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut word = String::new();
    let (mut in_word, mut in_quotes, mut quoted) = (false, false, false);
    let mut finish = |word: &mut String, quoted: bool| {
        let arg = if quoted {
            word.clone()
        } else {
            first_alternative(word).to_string()
        };
        args.push(arg);
        word.clear();
    };
    for c in text.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                in_word = true;
                quoted = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if in_word {
                    finish(&mut word, quoted);
                    in_word = false;
                    quoted = false;
                }
            }
            c => {
                word.push(c);
                in_word = true;
            }
        }
    }
    assert!(!in_quotes, "{source}: unbalanced quote in {text:?}");
    if in_word {
        finish(&mut word, quoted);
    }
    args
}

fn to_args(command: &DocCommand) -> Vec<String> {
    let text = strip_comment(&command.text)
        .replace("]...", "]")
        .replace(">...", ">");
    let text = resolve_groups(text, &command.source);
    let text = fill_placeholders(&text, &command.source);
    split_args(&text, &command.source)
}

#[test]
fn placeholders_groups_and_alternatives_become_sample_values() {
    let command = DocCommand {
        source: "example".into(),
        text: r#"scv-call x <a|b> [--id <id>|--all] (--t <text> | --f <path>) on|off [--env <NAME>]... "q r"   # note"#.into(),
    };
    assert_eq!(
        to_args(&command),
        [
            "scv-call", "x", "a", "--id", "muse", "--t", "hello", "on", "--env", "API_KEY", "q r"
        ]
    );
}

#[test]
fn every_documented_scv_call_command_parses() {
    let root = repo_root();
    let mut commands = Vec::new();
    for file in doc_files() {
        let content = fs::read_to_string(&file)
            .unwrap_or_else(|err| panic!("read {}: {err}", file.display()));
        let name = file
            .strip_prefix(&root)
            .unwrap_or(&file)
            .display()
            .to_string();
        commands.extend(extract(&name, &content));
    }
    assert!(
        commands.len() >= 40,
        "only {} documented commands found; did extraction break?",
        commands.len()
    );

    let mut allow_hits = vec![false; NOT_COMMANDS.len()];
    let mut failures = Vec::new();
    for command in &commands {
        if let Some(at) = NOT_COMMANDS
            .iter()
            .position(|(prefix, _)| command.text.starts_with(prefix))
        {
            allow_hits[at] = true;
            continue;
        }
        let args = to_args(command);
        if let Err(err) = cli::command().try_get_matches_from(&args) {
            failures.push(format!(
                "{}: {}\n  argv: {args:?}\n  {err}",
                command.source, command.text
            ));
        }
    }
    for (hit, (prefix, why)) in allow_hits.iter().zip(NOT_COMMANDS) {
        assert!(
            *hit,
            "allow-list entry {prefix:?} ({why}) matches no doc line; remove it"
        );
    }
    assert!(
        failures.is_empty(),
        "{} documented command(s) do not parse:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
