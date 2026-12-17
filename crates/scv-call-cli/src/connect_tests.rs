use super::oauth_token_present;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempState(PathBuf);

impl TempState {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "scv-call-connect-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write_oauth(&self, value: serde_json::Value) {
        fs::write(self.0.join("oauth.json"), value.to_string()).unwrap();
    }
}

impl Drop for TempState {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Expired token records stay in oauth.json until the next OAuth write
/// prunes them; connect must not report such an assistant as connected.
#[test]
fn expired_oauth_tokens_are_not_present() {
    let state = TempState::new("expired");
    state.write_oauth(serde_json::json!({
        "access_tokens": {"a": {"assistant": "dots", "secret_generation": 1, "expires_at": 1}},
        "refresh_tokens": {"r": {"assistant": "dots", "secret_generation": 1, "expires_at": 1}},
    }));
    assert!(!oauth_token_present(&state.0, "dots", 1));
}

#[test]
fn unexpired_or_undated_oauth_tokens_are_present() {
    let state = TempState::new("live");
    state.write_oauth(serde_json::json!({
        "refresh_tokens": {"r": {
            "assistant": "dots", "secret_generation": 1, "expires_at": now_secs() + 3600
        }},
    }));
    assert!(oauth_token_present(&state.0, "dots", 1));
    assert!(!oauth_token_present(&state.0, "dots", 2));
    assert!(!oauth_token_present(&state.0, "muse", 1));

    state.write_oauth(serde_json::json!({
        "access_tokens": {"a": {"assistant": "dots", "secret_generation": 1}},
    }));
    assert!(oauth_token_present(&state.0, "dots", 1));
}

#[test]
fn presets_use_assistant_names_and_accept_earlier_ones() {
    use crate::connect::Platform;
    for (name, earlier, platform, display) in [
        ("dot", "dots", Platform::Dots, "Dot"),
        ("grokbot", "grok", Platform::Grok, "Grokbot"),
        ("duet", "claude", Platform::Duet, "Duet"),
        ("gemini-agent", "gemini", Platform::Gemini, "Gemini Agent"),
    ] {
        assert_eq!(Platform::parse(name), Some(platform));
        assert_eq!(Platform::parse(earlier), Some(platform));
        assert_eq!(platform.as_str(), name);
        assert_eq!(platform.display_name(), display);
        assert_eq!(crate::assistant_display_name(name), display);
    }
    assert_eq!(Platform::parse("muse"), Some(Platform::Muse));
}
