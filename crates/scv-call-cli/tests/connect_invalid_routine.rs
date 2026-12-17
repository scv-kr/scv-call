mod common;
use common::TempDir;
use scv_call_core::FileStore;
use serde_json::Value;
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn an_invalid_grok_routine_neither_registers_nor_rotates_the_assistant() {
    let temp = TempDir::new("invalid-grok-routine");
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
    let key = temp.path().join("fixture-key");
    fs::write(&key, "test-only-key").unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_scv-call"))
            .env("HOME", temp.path().join("home"))
            .env("SCV_CALL_SYSTEMCTL", "/usr/bin/true")
            .args(["--json", "--state-dir"])
            .arg(&state)
            .args(args)
            .output()
            .unwrap()
    };

    let invalid = [
        "connect",
        "grokbot",
        "--routine-url",
        "not-a-url",
        "--routine-key-file",
        key.to_str().unwrap(),
    ];
    let out = run(&invalid);
    let error: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(error["error"]["code"], "invalid_argument");
    let store = FileStore::open(&state).unwrap();
    assert!(
        store.get_assistant("grokbot").is_err(),
        "invalid URL registered an assistant"
    );

    let first = run(&["connect", "grokbot"]);
    assert!(first.status.success());
    let first: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert!(first["approval_secret"].is_string());
    let generation = store.assistant_secret_generation("grokbot").unwrap();
    let mut rotate = invalid.to_vec();
    rotate.push("--new-key");
    assert_eq!(run(&rotate).status.code(), Some(1));
    assert_eq!(
        store.assistant_secret_generation("grokbot").unwrap(),
        generation
    );
}

#[test]
fn interactive_grok_shows_connection_values_before_optional_routine_entry() {
    use std::{io::Write, process::Stdio};
    let temp = TempDir::new("grok-interactive");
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

    fn shell_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
    for (id, answers) in [
        ("skipped", "\n"),
        ("empty-key", "https://example.invalid/hook\n\n"),
        ("invalid", "not-a-url\nfixture-key\n"),
    ] {
        // util-linux script supplies a PTY, so the real CLI takes its TTY path.
        let command = format!(
            "{} --state-dir {} connect grokbot --id {id}",
            shell_quote(env!("CARGO_BIN_EXE_scv-call")),
            shell_quote(state.to_str().unwrap())
        );
        let mut child = Command::new("script")
            .env("HOME", temp.path().join("home"))
            .env("SCV_CALL_SYSTEMCTL", "/usr/bin/true")
            .args(["-q", "-e", "-c", &command, "/dev/null"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn util-linux script with a test PTY");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(answers.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let prompt = stdout
            .find("Grokbot routine webhook URL:")
            .expect("routine prompt");
        assert!(
            stdout.find("Server URL:").is_some_and(|i| i < prompt),
            "URL not printed before routine prompt"
        );
        assert!(
            stdout.find("Approval key:").is_some_and(|i| i < prompt),
            "approval key not printed before routine prompt"
        );
        assert!(
            output.status.success(),
            "optional routine must not fail connect for {id}"
        );
        let pending = stdout
            .find("Routine setup pending.")
            .expect("explicit pending result");
        assert!(stdout[pending..].contains(&format!(
            "scv-call connect grokbot --id {id} --routine-url <URL> --routine-key-file <path>"
        )));
        let store = FileStore::open(&state).unwrap();
        assert!(store.get_assistant(id).is_ok());
        assert!(store.get_routine(id).unwrap().is_none());
    }
}
