mod common;

use common::{McpStdio, TempDir};
use scv_call_core::{FileStore, WakeMode};
use serde_json::{Value, json};
use std::process::Command;

#[test]
fn owner_cli_and_admin_mcp_share_the_shell_mode() {
    let dir = TempDir::new("shell-cli");
    let store = FileStore::open(dir.path()).unwrap();
    store.register_assistant("alpha", WakeMode::Poll).unwrap();
    let cli = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_scv-call"))
            .arg("--state-dir")
            .arg(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let disabled: Value =
        serde_json::from_str(&cli(&["--json", "assistant", "set-shell", "alpha", "off"])).unwrap();
    assert_eq!(disabled, json!({"assistant":"alpha","shell":"off"}));
    assert!(cli(&["assistant", "list"]).contains("shell off"));

    let mut mcp = McpStdio::spawn(dir.path());
    mcp.request(
        1,
        "initialize",
        json!({
            "protocolVersion":"2025-03-26", "capabilities":{},
            "clientInfo":{"name":"shell-fixture","version":"0"}
        }),
    );
    let list = |mcp: &mut McpStdio, id| mcp.call_tool(id, "assistant", json!({"action":"list"}));
    assert_eq!(list(&mut mcp, 2)["assistants"][0]["shell"], "off");
    let set = |mcp: &mut McpStdio, id, arguments: Value| {
        let mut args = arguments.as_object().cloned().expect("object arguments");
        args.insert("action".into(), json!("set_shell"));
        args.insert("id".into(), json!("alpha"));
        mcp.call_tool(id, "assistant", Value::Object(args))
    };
    assert_eq!(
        set(&mut mcp, 3, json!({"enabled":true})),
        json!({"assistant":"alpha","shell":"on"})
    );
    assert_eq!(list(&mut mcp, 4)["assistants"][0]["shell"], "on");
    assert_eq!(
        set(&mut mcp, 5, json!({"enabled":false})),
        json!({"assistant":"alpha","shell":"off"})
    );
    assert_eq!(
        set(&mut mcp, 6, json!({"mode":"sandboxed"})),
        json!({"assistant":"alpha","shell":"sandboxed"})
    );
    assert!(cli(&["assistant", "list"]).contains("shell sandboxed"));
    assert_eq!(list(&mut mcp, 7)["assistants"][0]["shell"], "sandboxed");
    let enabled: Value =
        serde_json::from_str(&cli(&["--json", "assistant", "set-shell", "alpha", "on"])).unwrap();
    assert_eq!(enabled["shell"], "on");
    assert_eq!(list(&mut mcp, 8)["assistants"][0]["shell"], "on");

    // Giving both mode and enabled is invalid_argument.
    let both = mcp.request(
        9,
        "tools/call",
        json!({
            "name":"assistant",
            "arguments":{"action":"set_shell","id":"alpha","mode":"on","enabled":true}
        }),
    );
    assert_eq!(both["result"]["isError"], true, "{both}");
    assert_eq!(
        both["result"]["structuredContent"]["error"]["code"],
        "invalid_argument"
    );
    let unknown = mcp.request(
        10,
        "tools/call",
        json!({
            "name":"assistant",
            "arguments":{"action":"set_shell","id":"alpha","mode":"future"}
        }),
    );
    assert_eq!(unknown["result"]["isError"], true, "{unknown}");
    assert_eq!(
        unknown["result"]["structuredContent"]["error"]["code"],
        "invalid_argument"
    );
}
