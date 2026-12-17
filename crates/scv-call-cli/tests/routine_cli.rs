mod common;

use common::TempDir;
use serde_json::Value;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn run(state: &Path, allowlist: &str, args: &[&str], stdin: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_scv-call"));
    command
        .arg("--state-dir")
        .arg(state)
        .args(args)
        .env("SCV_CALL_ROUTINE_HOST_ALLOWLIST", allowlist)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    let mut child = command.spawn().unwrap();
    if let Some(input) = stdin {
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(input.as_bytes()).unwrap();
        drop(pipe);
    }
    child.wait_with_output().unwrap()
}

fn json_output(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "invalid json: {err}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn assert_no_secret(output: &Output, secret: &str) {
    assert!(!String::from_utf8_lossy(&output.stdout).contains(secret));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(secret));
}

#[test]
fn assistant_routine_cli_hides_key_and_supports_json_and_stdin() {
    let tmp = TempDir::new("routine-cli");
    let state = tmp.path().join("state");
    let key_path = tmp.path().join("key.txt");
    std::fs::write(&key_path, "cli-secret-key\n").unwrap();

    let show_empty = run(
        &state,
        "8.8.8.8",
        &["assistant", "routine", "show", "grok", "--json"],
        None,
    );
    assert!(show_empty.status.success());
    let value = json_output(&show_empty);
    assert_eq!(value["assistant"], "grok");
    assert_eq!(value["configured"], false);
    assert_no_secret(&show_empty, "cli-secret-key");

    let set = run(
        &state,
        "8.8.8.8",
        &[
            "assistant",
            "routine",
            "set",
            "grok",
            "--url",
            "https://8.8.8.8/hook",
            "--key-file",
            key_path.to_str().unwrap(),
            "--json",
        ],
        None,
    );
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    let value = json_output(&set);
    assert_eq!(value["assistant"], "grok");
    assert_eq!(value["configured"], true);
    assert_eq!(value["url"], "https://8.8.8.8/hook");
    assert_no_secret(&set, "cli-secret-key");

    let show = run(
        &state,
        "8.8.8.8",
        &["assistant", "routine", "show", "grok", "--json"],
        None,
    );
    assert!(show.status.success());
    let value = json_output(&show);
    assert_eq!(value["url"], "https://8.8.8.8/hook");
    assert_no_secret(&show, "cli-secret-key");

    let show_text = run(
        &state,
        "8.8.8.8",
        &["assistant", "routine", "show", "grok"],
        None,
    );
    assert!(show_text.status.success());
    let stdout = String::from_utf8_lossy(&show_text.stdout);
    assert!(stdout.contains("https://8.8.8.8/hook"));
    assert_no_secret(&show_text, "cli-secret-key");

    let set_stdin = run(
        &state,
        "8.8.8.8",
        &[
            "assistant",
            "routine",
            "set",
            "other",
            "--url",
            "https://8.8.8.8/other",
            "--key-file",
            "-",
            "--json",
        ],
        Some("stdin-secret-key\n"),
    );
    assert!(
        set_stdin.status.success(),
        "{}",
        String::from_utf8_lossy(&set_stdin.stderr)
    );
    assert_no_secret(&set_stdin, "stdin-secret-key");
    let show_stdin = run(
        &state,
        "8.8.8.8",
        &["assistant", "routine", "show", "other"],
        None,
    );
    assert_no_secret(&show_stdin, "stdin-secret-key");

    let private = run(
        &state,
        "127.0.0.1",
        &[
            "assistant",
            "routine",
            "set",
            "bad",
            "--url",
            "https://127.0.0.1/hook",
            "--key-file",
            key_path.to_str().unwrap(),
        ],
        None,
    );
    assert!(!private.status.success());
    assert_no_secret(&private, "cli-secret-key");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(state.join("routine.json")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }

    let clear = run(
        &state,
        "8.8.8.8",
        &["assistant", "routine", "clear", "grok", "--json"],
        None,
    );
    assert!(clear.status.success());
    let value = json_output(&clear);
    assert_eq!(value["removed"], true);
    assert_eq!(value["configured"], false);
    assert_no_secret(&clear, "cli-secret-key");
    let show_after = run(
        &state,
        "8.8.8.8",
        &["assistant", "routine", "show", "grok", "--json"],
        None,
    );
    let value = json_output(&show_after);
    assert_eq!(value["configured"], false);
}
