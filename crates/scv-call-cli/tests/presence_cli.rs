use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static NEXT: AtomicU64 = AtomicU64::new(0);

fn temp_state_dir(tag: &str) -> std::path::PathBuf {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "scv-call-cli-presence-{tag}-{}-{id}",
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

#[test]
fn assistant_register_and_connect_link_lifecycle() {
    let state = temp_state_dir("connect-link");
    let base = "https://demo.scv.email";

    let (code, reg) = run_json(
        &state,
        &["assistant", "register", "muse", "--wake", "presence-hook"],
    );
    assert_eq!(code, 0);
    let binding_id = reg["binding_id"].as_str().expect("binding_id").to_string();
    assert_eq!(binding_id.len(), 48);
    assert!(reg["guide_url"].is_null());

    // Without --public-base-url and without relay account, connect-link fails.
    let (code, err) = run_json(&state, &["assistant", "connect-link", "muse"]);
    assert_ne!(code, 0);
    assert!(err["error"]["code"].is_string());
    assert!(err["error"]["message"].is_string());

    // With --public-base-url, returns the same active binding.
    let (code, link) = run_json(
        &state,
        &[
            "assistant",
            "connect-link",
            "muse",
            "--public-base-url",
            base,
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(link["binding_id"].as_str(), Some(binding_id.as_str()));
    assert_eq!(
        link["hook_url"].as_str(),
        Some(format!("{base}/connect/{binding_id}/hook.sh").as_str())
    );
    assert_eq!(
        link["signal_url"].as_str(),
        Some(format!("{base}/connect/{binding_id}/signal").as_str())
    );

    // --reissue rotates the binding id.
    let (code, reissued) = run_json(
        &state,
        &[
            "assistant",
            "connect-link",
            "muse",
            "--reissue",
            "--public-base-url",
            base,
        ],
    );
    assert_eq!(code, 0);
    let new_id = reissued["binding_id"].as_str().expect("new binding_id");
    assert_eq!(new_id.len(), 48);
    assert_ne!(new_id, binding_id);

    // --revoke revokes the active binding without requiring a public base URL.
    let (code, revoked) = run_json(&state, &["assistant", "connect-link", "muse", "--revoke"]);
    assert_eq!(code, 0);
    assert_eq!(revoked["revoked"].as_u64(), Some(1));

    // Switching wake mode away from presence-hook makes connect-link fail, while --revoke still works.
    let (code, _) = run_json(&state, &["assistant", "register", "muse", "--wake", "poll"]);
    assert_eq!(code, 0);
    let (code, err) = run_json(
        &state,
        &[
            "assistant",
            "connect-link",
            "muse",
            "--public-base-url",
            base,
        ],
    );
    assert_ne!(code, 0);
    assert_eq!(err["error"]["code"], "invalid_argument");
    assert!(err["error"]["message"].is_string());

    let (code, revoked_poll) = run_json(&state, &["assistant", "connect-link", "muse", "--revoke"]);
    assert_eq!(code, 0);
    assert_eq!(revoked_poll["revoked"].as_u64(), Some(0));

    let _ = std::fs::remove_dir_all(&state);
}

#[test]
fn assistant_connect_link_normalizes_copied_base_url() {
    let state = temp_state_dir("connect-link-whitespace");
    let (code, reg) = run_json(
        &state,
        &["assistant", "register", "muse", "--wake", "presence-hook"],
    );
    assert_eq!(code, 0);
    let id = reg["binding_id"].as_str().expect("binding_id");
    let (code, link) = run_json(
        &state,
        &[
            "assistant",
            "connect-link",
            "muse",
            "--public-base-url",
            " https://example.invalid/proxy/ ",
        ],
    );
    let _ = std::fs::remove_dir_all(&state);
    assert_eq!(code, 0);
    let base = format!("https://example.invalid/proxy/connect/{id}");
    assert_eq!(link["guide_url"], base);
    assert_eq!(link["hook_url"], format!("{base}/hook.sh"));
    assert_eq!(link["signal_url"], format!("{base}/signal"));
}
