mod common;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Command, Stdio};

use common::TempDir;
use serde_json::{Value, json};

#[test]
fn routine_mcp_tools_never_leak_key_in_outputs_errors_or_stderr() {
    let tmp = TempDir::new("routine-mcp");
    let state = tmp.path().join("state");
    let secret = "super-secret-routine-key-987654";

    let mut child = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(&state)
        .args(["mcp", "--admin"])
        .env("SCV_CALL_ROUTINE_HOST_ALLOWLIST", "8.8.8.8")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn scv-call mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut stderr = child.stderr.take().unwrap();

    let mut call = |id: i64, method: &str, params: Value| -> Value {
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert!(
            !line.contains(secret),
            "stdout response leaked routine key: {line}"
        );
        serde_json::from_str(&line).unwrap()
    };

    let init = call(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "routine-mcp-test", "version": "0"}
        }),
    );
    assert!(init["result"].is_object());

    // Valid set -> returns {assistant, configured: true, url} without key.
    let set = call(
        2,
        "tools/call",
        json!({
            "name": "routine",
            "arguments": {"action": "set",
                "id": "grok",
                "url": "https://8.8.8.8/hook",
                "key": secret
            }
        }),
    );
    assert_eq!(set["result"]["isError"], false);
    assert_eq!(
        set["result"]["structuredContent"],
        json!({
            "assistant": "grok",
            "configured": true,
            "url": "https://8.8.8.8/hook"
        })
    );

    // Show -> returns same object without key.
    let show = call(
        3,
        "tools/call",
        json!({
            "name": "routine",
            "arguments": {"action": "show","id": "grok"}
        }),
    );
    assert_eq!(show["result"]["isError"], false);
    assert_eq!(
        show["result"]["structuredContent"],
        json!({
            "assistant": "grok",
            "configured": true,
            "url": "https://8.8.8.8/hook"
        })
    );

    // Disallowed host -> invalid_argument, no key leak.
    let bad_host = call(
        4,
        "tools/call",
        json!({
            "name": "routine",
            "arguments": {"action": "set",
                "id": "grok",
                "url": "https://127.0.0.1/hook",
                "key": secret
            }
        }),
    );
    assert_eq!(bad_host["result"]["isError"], true);
    assert_eq!(
        bad_host["result"]["structuredContent"]["error"]["code"],
        "invalid_argument"
    );

    // Non-https URL -> invalid_argument, no key leak.
    let bad_url = call(
        5,
        "tools/call",
        json!({
            "name": "routine",
            "arguments": {"action": "set",
                "id": "grok",
                "url": "http://8.8.8.8/hook",
                "key": secret
            }
        }),
    );
    assert_eq!(bad_url["result"]["isError"], true);
    assert_eq!(
        bad_url["result"]["structuredContent"]["error"]["code"],
        "invalid_argument"
    );

    // Empty key -> invalid_argument.
    let empty_key = call(
        6,
        "tools/call",
        json!({
            "name": "routine",
            "arguments": {"action": "set",
                "id": "grok",
                "url": "https://8.8.8.8/hook",
                "key": "   "
            }
        }),
    );
    assert_eq!(empty_key["result"]["isError"], true);
    assert_eq!(
        empty_key["result"]["structuredContent"]["error"]["code"],
        "invalid_argument"
    );

    // Clear -> configured: false, removed: true; subsequent show -> configured: false.
    let clear = call(
        7,
        "tools/call",
        json!({
            "name": "routine",
            "arguments": {"action": "clear","id": "grok"}
        }),
    );
    assert_eq!(clear["result"]["isError"], false);
    assert_eq!(
        clear["result"]["structuredContent"],
        json!({
            "assistant": "grok",
            "configured": false,
            "removed": true
        })
    );

    let show_after = call(
        8,
        "tools/call",
        json!({
            "name": "routine",
            "arguments": {"action": "show","id": "grok"}
        }),
    );
    assert_eq!(show_after["result"]["isError"], false);
    assert_eq!(
        show_after["result"]["structuredContent"],
        json!({
            "assistant": "grok",
            "configured": false
        })
    );

    // Removed aliases are unknown, and rejected request data must not leak.
    for (id, name) in [
        (9, "assistant_routine-set"),
        (10, "assistant_routine-show"),
        (11, "assistant_routine-clear"),
    ] {
        let response = call(
            id,
            "tools/call",
            json!({"name": name, "arguments": {"id": "grok", "key": secret}}),
        );
        assert_eq!(response["result"]["isError"], true);
        assert_eq!(
            response["result"]["structuredContent"]["error"],
            json!({"code": "invalid_argument", "message": format!("unknown tool: {name}")})
        );
        assert!(!response.to_string().contains(secret));
    }

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
    let mut stderr_text = String::new();
    stderr.read_to_string(&mut stderr_text).unwrap();
    assert!(
        !stderr_text.contains(secret),
        "stderr leaked routine key: {stderr_text}"
    );
}
