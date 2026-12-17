mod common;
use common::{TempDir, scv_call_cmd};
use serde_json::Value;

#[test]
fn relay_login_rejects_malformed_origin_as_invalid_argument() {
    let tmp = TempDir::new("relay-origin-invalid");
    let state = tmp.path().join("state");
    let out = scv_call_cmd(
        &state,
        &["--json", "relay", "login", "--origin", "not a url"],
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

#[test]
fn relay_login_origin_error_does_not_echo_the_origin() {
    // A rejected origin can carry userinfo or a query the user did not mean
    // to log; the error names the problem, not the input.
    let tmp = TempDir::new("relay-origin-echo");
    let state = tmp.path().join("state");
    for origin in [
        "not a url R5-ORIGIN-MARKER",
        "https://user:R5-ORIGIN-MARKER@relay.example.test",
        "https://relay.example.test/?k=R5-ORIGIN-MARKER",
    ] {
        let out = scv_call_cmd(&state, &["--json", "relay", "login", "--origin", origin]);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        let err: Value =
            serde_json::from_slice(&out.stderr).unwrap_or_else(|e| panic!("{e}: {stderr}"));
        assert_eq!(err["error"]["code"], "invalid_argument", "{err}");
        assert!(
            !stderr.contains("R5-ORIGIN-MARKER"),
            "origin echoed: {stderr}"
        );
    }
}
