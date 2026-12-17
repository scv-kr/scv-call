mod common;
use common::{TempDir, scv_call_cmd};
use serde_json::Value;

#[test]
fn connect_grok_missing_key_file_is_invalid_argument() {
    let tmp = TempDir::new("secret-file-missing");
    let state = tmp.path().join("state");
    let missing = tmp.path().join("no-such-key");
    let out = scv_call_cmd(
        &state,
        &[
            "--json",
            "connect",
            "grok",
            "--routine-url",
            "https://example.invalid/hook",
            "--routine-key-file",
            missing.to_str().unwrap(),
        ],
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        out.stdout.is_empty(),
        "stdout must stay empty under --json: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let err: Value = serde_json::from_slice(&out.stderr)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(err["error"]["code"], "invalid_argument", "{err}");
}
