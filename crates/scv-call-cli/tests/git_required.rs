mod common;

use std::process::Command;

use common::{TempDir, assert_cli_stdout};
use serde_json::Value;

#[test]
fn missing_git_returns_json_error_before_opening_state() {
    let empty = TempDir::new("missing-git");
    let state = empty.path().join("state");
    for args in [
        &["assistant", "list"][..],
        &["task", "messages", "t1"],
        &["task", "send", "t1", "hello"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_scv-call"))
            .env("PATH", empty.path())
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty());
        let value: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(value["error"]["code"], "invalid_argument");
        let message = value["error"]["message"].as_str().unwrap();
        let cause = message
            .strip_prefix("scv-call requires git: install git and make sure it is on PATH (")
            .and_then(|s| s.strip_suffix(')'));
        assert!(cause.is_some_and(|s| !s.is_empty()), "{message}");
        assert!(!state.exists());
    }
}

#[test]
fn help_and_version_work_without_git() {
    let empty = TempDir::new("git-free-flags");
    for flag in ["--version", "--help"] {
        let output = Command::new(env!("CARGO_BIN_EXE_scv-call"))
            .env("PATH", empty.path())
            .arg(flag)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{flag}: {output:?}");
        assert!(!output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn assistant_list_works_with_git_on_path() {
    let state = TempDir::new("git-on-path");
    assert_cli_stdout(
        state.path(),
        &["--json", "assistant", "list"],
        "{\"assistants\":[]}\n",
    );
}
