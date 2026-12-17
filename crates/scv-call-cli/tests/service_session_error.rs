mod common;
use common::TempDir;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

#[test]
fn absent_systemd_user_bus_is_actionable_in_cli_json_and_admin_mcp() {
    let temp = TempDir::new("service-user-bus");
    let stub = temp.path().join("systemctl");
    fs::write(&stub, "#!/bin/sh\n[ \"$1 $2\" = '--user is-active' ] || exit 99\nprintf '%s\\n' 'Failed to connect to bus: No medium found; fixture-private-sentinel' >&2\nexit 1\n").unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_scv-call"));
        cmd.env("HOME", temp.path().join("home"))
            .env("SCV_CALL_SYSTEMCTL", &stub)
            .arg("--state-dir")
            .arg(temp.path().join("state"));
        cmd
    };
    let out = command()
        .args(["--json", "service", "status"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let error: Value = serde_json::from_slice(&out.stderr).unwrap();

    let mut child = command()
        .args(["mcp", "--admin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut request = |id, method, params| {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    request(
        1,
        "initialize",
        json!({"protocolVersion":"2025-03-26","capabilities":{}}),
    );
    let reply = request(
        2,
        "tools/call",
        json!({"name":"service","arguments":{"action":"status"}}),
    );
    drop(input);
    assert!(child.wait().unwrap().success());
    assert_eq!(reply["result"]["isError"], true);
    for payload in [&error, &reply["result"]["structuredContent"]] {
        assert_eq!(payload["error"]["code"], "systemd_user_session_unavailable");
        let message = payload["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("systemctl --user") && message.contains("session"),
            "{message}"
        );
        assert!(!message.contains("fixture-private-sentinel"));
    }
}
