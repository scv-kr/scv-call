#![cfg(unix)]
mod common;

use common::TempDir;
use serde_json::Value;
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn claude_and_gemini_connect_print_setup_and_keep_pending_without_pr() {
    let temp = TempDir::new("connect-wake-pr");
    let state = temp.path().join("state");
    let relay = state.join("relay");
    fs::create_dir_all(&relay).unwrap();
    let account = relay.join("account.json");
    fs::write(
        &account,
        r#"{"origin":"https://example.invalid","user_id":"fixture","channel_id":"fixture"}"#,
    )
    .unwrap();
    fs::set_permissions(&account, fs::Permissions::from_mode(0o600)).unwrap();
    let gh = temp.path().join("gh");
    // Connect pins the absolute executable but does not call it or post.
    fs::write(&gh, b"#!/bin/sh\nexit 99\n").unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o700)).unwrap();

    // Only the fake gh and a link to git: other real CLIs on the host's PATH
    // must not change what connect prints.
    let git_dir = temp.path().join("git-only");
    fs::create_dir_all(&git_dir).unwrap();
    let git = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    std::os::unix::fs::symlink(
        String::from_utf8(git.stdout).unwrap().trim(),
        git_dir.join("git"),
    )
    .unwrap();
    let path = format!("{}:{}", temp.path().display(), git_dir.display());
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_scv-call"))
            .env("HOME", temp.path().join("home"))
            .env("PATH", &path)
            .env("SCV_CALL_SYSTEMCTL", "/usr/bin/true")
            .arg("--state-dir")
            .arg(&state)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };

    for platform in ["duet", "gemini-agent"] {
        let pending: Value = serde_json::from_str(&run(&["--json", "connect", platform])).unwrap();
        assert_eq!(pending["wake"], "github_comment");
        assert_eq!(pending["wake_pending"], true);
        assert!(pending["wake_pr"].is_null());
        assert!(pending["wake_setup"].as_str().unwrap().contains(&format!(
            "scv-call connect {platform} --wake-pr 'owner/repo#N'"
        )));
        assert!(pending["approval_secret"].as_str().is_some());
    }

    // `claude` is the earlier name of the Duet preset and still accepted.
    let claude = run(&[
        "connect",
        "claude",
        "--id",
        "claude-new",
        "--wake-pr",
        "fixture-org/wake#1",
    ]);
    for expected in [
        "Server URL:",
        "Approval key:",
        "Prompt:",
        "Duet",
        "subscribe to fixture-org/wake#1",
        "ignore the comment text",
        "get_assignment",
        "submit_result",
    ] {
        assert!(claude.contains(expected), "{expected}: {claude}");
    }

    let gemini = run(&[
        "connect",
        "gemini-agent",
        "--id",
        "gemini-new",
        "--wake-pr",
        "fixture-org/wake#2",
    ]);
    for expected in [
        "Server URL:",
        "Approval key:",
        "Prompt:",
        "Gemini Agent",
        "Custom routing",
        "Includes your own updates",
        r#"from:notifications@github.com subject:"<PR title>""#,
        "ignore the email body completely",
        "get_assignment",
        "submit_result",
        "Trash",
        "null",
    ] {
        assert!(gemini.contains(expected), "{expected}: {gemini}");
    }

    let shown: Value = serde_json::from_str(&run(&[
        "--json",
        "assistant",
        "wake-pr",
        "show",
        "gemini-new",
    ]))
    .unwrap();
    assert_eq!(shown["wake_pr"], "fixture-org/wake#2");
    run(&["assistant", "wake-pr", "clear", "gemini-new"]);
    let shown: Value = serde_json::from_str(&run(&[
        "--json",
        "assistant",
        "wake-pr",
        "show",
        "gemini-new",
    ]))
    .unwrap();
    assert_eq!(shown["configured"], false);
}
