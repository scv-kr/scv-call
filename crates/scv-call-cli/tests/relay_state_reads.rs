mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Output};

use common::TempDir;
use serde_json::Value;

fn seed_account_without_device_key(state: &Path) {
    let relay = state.join("relay");
    fs::create_dir_all(&relay).unwrap();
    fs::set_permissions(&relay, fs::Permissions::from_mode(0o700)).unwrap();
    let account = relay.join("account.json");
    fs::write(
        &account,
        r#"{"origin":"https://example.invalid","user_id":"fixture","channel_id":"fixture"}"#,
    )
    .unwrap();
    fs::set_permissions(&account, fs::Permissions::from_mode(0o600)).unwrap();
}

fn run(temp: &TempDir, state: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .env("HOME", temp.path().join("home"))
        .env("SCV_CALL_SYSTEMCTL", "/usr/bin/false")
        .arg("--state-dir")
        .arg(state)
        .args(args)
        .output()
        .unwrap()
}

/// A status read must not write state: with the account file present but no
/// device key, `relay status` used to create a key the relay never enrolled
/// and then report it as logged in.
#[test]
fn relay_status_does_not_create_a_device_key() {
    let temp = TempDir::new("relay-status-no-key");
    let state = temp.path().join("state");
    seed_account_without_device_key(&state);

    let out = run(&temp, &state, &["--json", "relay", "status"]);
    assert!(out.status.success(), "{out:?}");
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        !state.join("relay/device.json").exists(),
        "relay status created a device key"
    );
    assert_eq!(status["logged_in"], false, "{status}");
}

/// `relay run` without a login is a usage error with its guidance, not an
/// opaque internal error.
#[test]
fn relay_run_without_a_login_is_an_invalid_argument_in_json_mode() {
    let temp = TempDir::new("relay-run-no-login");
    let state = temp.path().join("state");
    fs::create_dir_all(&state).unwrap();

    let out = run(&temp, &state, &["--json", "relay", "run"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let error: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(error["error"]["code"], "invalid_argument", "{error}");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("scv-call relay login"),
        "{error}"
    );
}
