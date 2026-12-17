mod common;

use common::{TempDir, assert_cli_stdout};
use serde_json::json;

#[test]
fn human_approver_output_summarizes_status_and_saved_rules() {
    let temp = TempDir::new("approver-human");
    let state = temp.path();
    assert_cli_stdout(
        state,
        &["approver", "status"],
        "No approver sites configured. Run `scv-call approver login <assistant>` to add one.\n",
    );

    let dir = state.join("approver");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.json"),
        json!({"assistants": {"fixture": {
            "site": "muse", "port": 9001, "profile": "fixture", "url": "https://example.test"
        }}})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("status.json"),
        json!({
            "sites": {"fixture": {
                "browser": "running", "logged_in": true, "checked_at": "2026-01-01T00:00:00Z"
            }},
            "recent": [{
                "at": "2026-01-01T00:00:00Z", "assistant": "fixture",
                "title": "Read fixture metadata", "decision": "wait", "reason": "Needs review"
            }]
        })
        .to_string(),
    )
    .unwrap();

    assert_cli_stdout(
        state,
        &[
            "approver",
            "allow",
            "--assistant",
            "fixture",
            "--action-contains",
            "Read fixture",
            "--repo",
            "Example/Fixture",
        ],
        "Approval rule saved: fixture: action contains \"Read fixture\" (example/fixture)\n",
    );
    assert_cli_stdout(
        state,
        &["approver", "status"],
        concat!(
            "fixture (muse): browser running, signed in\n",
            "Approval rules (1):\n",
            "  fixture: action contains \"Read fixture\" (example/fixture)\n",
            "Recent cards:\n",
            "  fixture: Read fixture metadata (wait) — Needs review\n",
        ),
    );
}
