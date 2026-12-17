//! Regression test for #51: `approver login` over the developer MCP treats
//! `"port": null` as absent, like every other optional argument, instead of
//! rejecting it with "port must be between 1 and 65535".

mod common;

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

use common::{TempDir, scv_call_json};

#[test]
fn cli_approver_login_rejects_zero_port_before_launch() {
    let state = TempDir::new("approver-login-zero-port");
    let (code, _) = scv_call_json(
        state.path(),
        &["assistant", "register", "alpha", "--wake", "poll"],
    );
    assert_eq!(code, 0);
    let output = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(state.path())
        .args(["--json", "approver", "login", "alpha", "--port", "0"])
        .env("SCV_CALL_CHROME", "/bin/true")
        .env("HOME", state.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "invalid_argument");
    assert_eq!(
        error["error"]["message"],
        "port must be between 1 and 65535"
    );
}

#[test]
fn approver_login_treats_null_port_as_absent() {
    let state = TempDir::new("approver-login-null-port");
    let (code, _) = scv_call_json(
        state.path(),
        &["assistant", "register", "alpha", "--wake", "poll"],
    );
    assert_eq!(code, 0, "register assistant");
    let mut child = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(state.path())
        .args(["mcp", "--admin"])
        // approver_login must never start a real browser here.
        .env("SCV_CALL_CHROME", "/bin/true")
        .env("HOME", state.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn scv-call mcp");
    let mut stdin = child.stdin.take().expect("mcp stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("mcp stdout")).lines();
    let mut request = |id: i64, method: &str, params: Value| -> Value {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{request}").expect("write mcp request");
        stdin.flush().expect("flush mcp request");
        let line = lines
            .next()
            .expect("scv-call mcp closed stdout")
            .expect("read mcp response");
        serde_json::from_str(&line).expect("mcp response is json")
    };

    request(1, "initialize", json!({"protocolVersion": "2025-03-26"}));
    let reply = request(
        2,
        "tools/call",
        json!({
            "name": "approver",
            "arguments": {"action": "login", "assistant": "alpha", "port": null},
        }),
    );
    let result = &reply["result"];
    assert_eq!(
        result["isError"], false,
        "approver login with port null must succeed: {reply}"
    );
    let port = result["structuredContent"]["port"]
        .as_u64()
        .expect("login reports the chosen port");
    assert!(
        (9333..9433).contains(&port),
        "null port picks a free default port, got {port}"
    );

    let _ = child.kill();
    let _ = child.wait();
}
