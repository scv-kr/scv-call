mod common;
use common::TempDir;
use serde_json::Value;
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn connect_recovery_names_the_actual_cli_and_grouped_mcp_actions() {
    let temp = TempDir::new("connect-guidance");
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

    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_scv-call"))
            .env("HOME", temp.path().join("home"))
            .env("SCV_CALL_SYSTEMCTL", "/usr/bin/true")
            .arg("--state-dir")
            .arg(&state)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    run(&["connect", "dot"]);
    let retry = run(&["connect", "dot"]);
    let human = retry
        .lines()
        .find(|line| line.starts_with("Next step:"))
        .unwrap();
    assert!(human.contains("scv-call connect dot --new-key"), "{human}");
    assert!(!human.contains("assistant_connect"), "{human}");

    for (platform, expected) in [("dot", "new_key"), ("grokbot", "routine_key")] {
        let response: Value = serde_json::from_str(&run(&["--json", "connect", platform])).unwrap();
        let step = response["next_step"].as_str().unwrap();
        assert!(
            step.contains("assistant")
                && step.contains("action")
                && step.contains("connect")
                && step.contains(expected),
            "{step}"
        );
        assert!(!step.contains("assistant_connect"), "{step}");
    }
    let pending = run(&["connect", "grokbot", "--id", "fresh-grok"]);
    let human = pending
        .lines()
        .find(|line| line.starts_with("Next step:"))
        .unwrap();
    assert!(
        human.contains("scv-call connect grokbot --id fresh-grok --routine-url")
            && human.contains("--routine-key-file"),
        "{human}"
    );
}
