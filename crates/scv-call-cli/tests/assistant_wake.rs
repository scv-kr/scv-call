mod common;

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use scv_call_core::{FileStore, WakeMode};
use serde_json::Value;

use common::McpStdio;

static NEXT: AtomicU64 = AtomicU64::new(0);

fn temp_state_dir(tag: &str) -> std::path::PathBuf {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "scv-call-cli-wake-{tag}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_json(state_dir: &Path, args: &[&str]) -> (i32, Value) {
    let out = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(state_dir)
        .arg("--json")
        .args(args)
        .output()
        .expect("run scv-call");
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let text = if stdout.trim().is_empty() {
        stderr.as_ref()
    } else {
        stdout.as_ref()
    };
    let val: Value = serde_json::from_str(text).unwrap_or_else(|err| {
        panic!("invalid json (exit {code}): {err}\nstdout: {stdout}\nstderr: {stderr}")
    });
    (code, val)
}

/// A fake `relay/account.json` so presence URLs resolve without a real
/// relay login (the login flow needs a browser and cannot run in tests).
fn fake_relay_account(state_dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let relay = state_dir.join("relay");
    std::fs::create_dir_all(&relay).unwrap();
    let path = relay.join("account.json");
    std::fs::write(
        &path,
        r#"{"origin":"https://scv.email","user_id":"u1","channel_id":"c1"}"#,
    )
    .unwrap();
    // RelayAuth::open enforces 0600 on account.json ("insecure relay file"
    // otherwise) and requires the enrolled origin to match, because
    // set-wake resolves the presence base URL without an explicit flag.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn set_wake_keeps_secret_generation() {
    let state = temp_state_dir("keep-secret");
    let store = FileStore::open(&state).unwrap();
    let secret = store.register_assistant("muse", WakeMode::Poll).unwrap();
    let generation_before = store.assistant_secret_generation("muse").unwrap();

    let (code, out) = run_json(&state, &["assistant", "set-wake", "muse", "--wake", "poll"]);
    assert_eq!(code, 0);
    assert_eq!(out["assistant"].as_str(), Some("muse"));
    assert_eq!(out["wake"].as_str(), Some("poll"));

    let store = FileStore::open(&state).unwrap();
    assert_eq!(
        store.assistant_secret_generation("muse").unwrap(),
        generation_before,
        "set-wake must not rotate the secret generation"
    );
    assert_eq!(
        store.resolve_assistant_secret(&secret).unwrap().as_deref(),
        Some("muse"),
        "the approval secret stays valid"
    );
    assert_eq!(store.get_assistant("muse").unwrap().wake, WakeMode::Poll);

    let _ = std::fs::remove_dir_all(&state);
}

#[test]
fn set_wake_to_presence_hook_ensures_binding() {
    let state = temp_state_dir("ensure-binding");
    let store = FileStore::open(&state).unwrap();
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    fake_relay_account(&state);

    let (code, first) = run_json(
        &state,
        &["assistant", "set-wake", "muse", "--wake", "presence-hook"],
    );
    assert_eq!(code, 0);
    let binding = first["binding_id"].as_str().expect("binding_id");
    assert_eq!(binding.len(), 48);
    let guide = first["guide_url"].as_str().expect("guide_url");
    assert!(
        guide.contains(".scv.email/connect/") && guide.ends_with(&format!("/connect/{binding}")),
        "guide url derives the base from the relay account, like connect-link: {first}"
    );
    assert_eq!(
        first["hook_url"].as_str(),
        Some(format!("{guide}/hook.sh").as_str())
    );
    assert_eq!(
        first["signal_url"].as_str(),
        Some(format!("{guide}/signal").as_str())
    );

    // Switching again ensures the same binding instead of rotating it.
    let (code, second) = run_json(
        &state,
        &["assistant", "set-wake", "muse", "--wake", "presence-hook"],
    );
    assert_eq!(code, 0);
    assert_eq!(second["binding_id"].as_str(), Some(binding));

    let store = FileStore::open(&state).unwrap();
    assert_eq!(
        store.get_assistant("muse").unwrap().wake,
        WakeMode::PresenceHook
    );

    let _ = std::fs::remove_dir_all(&state);
}

#[test]
fn set_wake_unknown_assistant_is_invalid_argument() {
    let state = temp_state_dir("unknown");
    let (code, err) = run_json(
        &state,
        &["assistant", "set-wake", "ghost", "--wake", "poll"],
    );
    assert_ne!(code, 0);
    assert_eq!(err["error"]["code"].as_str(), Some("invalid_argument"));

    let _ = std::fs::remove_dir_all(&state);
}

#[test]
fn dev_mcp_set_wake_and_connect_link_round_trip() {
    let state = temp_state_dir("mcp-roundtrip");
    let (code, _) = run_json(
        &state,
        &["assistant", "register", "alpha", "--wake", "poll"],
    );
    assert_eq!(code, 0);

    let mut mcp = McpStdio::spawn(&state);
    // Tools require an initialized session (same rule as dev_mcp_contract).
    let init = mcp.request(
        0,
        "initialize",
        serde_json::json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "wake-test", "version": "0"}
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "scv-call-admin");
    let listed = mcp.request(90, "tools/list", serde_json::json!({}));
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"assistant"));
    assert!(!names.contains(&"assistant_set_wake"));
    assert!(!names.contains(&"assistant_connect_link"));
    let set = mcp.call_tool(
        1,
        "assistant",
        serde_json::json!({"action": "set_wake","id": "alpha", "wake": "poll"}),
    );
    assert_eq!(set["assistant"].as_str(), Some("alpha"));
    assert_eq!(set["wake"].as_str(), Some("poll"));
    // connect-link is refused until the assistant uses presence-hook wake.
    let set = mcp.call_tool(
        3,
        "assistant",
        serde_json::json!({"action": "set_wake","id": "alpha", "wake": "presence-hook"}),
    );
    assert_eq!(set["wake"].as_str(), Some("presence_hook"));

    let link = mcp.call_tool(
        2,
        "assistant",
        serde_json::json!({"action": "connect_link","id": "alpha", "public_base_url": "https://example.com"}),
    );
    assert_eq!(link["assistant"].as_str(), Some("alpha"));
    assert!(
        link["hook_url"]
            .as_str()
            .is_some_and(|url| url.starts_with("https://example.com/connect/")),
        "connect link follows the CLI rule: {link}"
    );

    let _ = std::fs::remove_dir_all(&state);
}

#[test]
fn invalid_account_does_not_succeed_or_change_wake() {
    let tmp = common::TempDir::new("invalid-account");
    let state = tmp.path();
    let store = FileStore::open(state).unwrap();
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    fake_relay_account(state);
    std::fs::write(state.join("relay/account.json"), b"{").unwrap();
    let (code, value) = run_json(
        state,
        &["assistant", "set-wake", "muse", "--wake", "presence-hook"],
    );
    assert_ne!(code, 0);
    assert!(value["error"].is_object());
    assert_eq!(store.get_assistant("muse").unwrap().wake, WakeMode::Poll);
}

#[test]
fn human_wake_output_keeps_mode_name_and_translates_labels() {
    let tmp = common::TempDir::new("human-wake");
    let store = FileStore::open(tmp.path()).unwrap();
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_scv-call"))
            .arg("--state-dir")
            .arg(tmp.path())
            .arg("assistant")
            .args(args)
            .output()
            .unwrap()
    };
    let output = run(&["set-wake", "muse", "--wake", "poll"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "muse: Wake method set to poll"
    );
    let denied = run(&["connect-link", "muse"]);
    assert!(!denied.status.success());
    assert!(
        String::from_utf8_lossy(&denied.stderr)
            .contains("does not use the presence-hook wake method"),
        "{denied:?}"
    );
}

#[test]
fn connect_link_and_set_wake_use_the_enrolled_custom_origin() {
    let state = temp_state_dir("custom-origin");
    let store = FileStore::open(&state).unwrap();
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        let relay = state.join("relay");
        std::fs::create_dir_all(&relay).unwrap();
        let path = relay.join("account.json");
        std::fs::write(
            &path,
            r#"{"origin":"https://relay.example.test","user_id":"u1","channel_id":"c1"}"#,
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let tunnel_id = scv_call_relay::tunnel::tunnel_id_for("u1", "c1");
    let expected_base = format!("https://{tunnel_id}.relay.example.test");

    let (code, wake) = run_json(
        &state,
        &["assistant", "set-wake", "muse", "--wake", "presence-hook"],
    );
    assert_eq!(code, 0);
    let guide = wake["guide_url"].as_str().expect("guide_url");
    assert!(
        guide.starts_with(&format!("{expected_base}/connect/")),
        "set-wake must use the enrolled origin: {wake}"
    );

    let (code, link) = run_json(&state, &["assistant", "connect-link", "muse"]);
    assert_eq!(code, 0);
    assert_eq!(link["guide_url"].as_str(), Some(guide));

    let _ = std::fs::remove_dir_all(&state);
}
