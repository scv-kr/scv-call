use super::*;
use crate::routine::{
    ROUTINE_STATE_FILE, RoutineSendClaim, is_public_ip, routine_host_allowed_with,
    validate_routine_url, validate_routine_url_with,
};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct RoutineTmp {
    path: std::path::PathBuf,
}

impl RoutineTmp {
    fn fresh() -> Self {
        let id = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "scv-call-core-routine-test-{}-{nanos}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for RoutineTmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn public_lookup(_host: &str, _port: u16) -> Result<Vec<IpAddr>, String> {
    Ok(vec!["8.8.8.8".parse().unwrap()])
}

fn private_lookup(_host: &str, _port: u16) -> Result<Vec<IpAddr>, String> {
    Ok(vec!["127.0.0.1".parse().unwrap()])
}

fn mixed_lookup(_host: &str, _port: u16) -> Result<Vec<IpAddr>, String> {
    Ok(vec![
        "8.8.8.8".parse().unwrap(),
        "192.168.1.2".parse().unwrap(),
    ])
}

fn empty_lookup(_host: &str, _port: u16) -> Result<Vec<IpAddr>, String> {
    Ok(Vec::new())
}

#[test]
fn routine_destination_policy_matches_scv_tok() {
    for url in [
        "https://grok.com/hook",
        "https://hooks.grok.com/hook",
        "https://x.ai/hook",
        "https://hooks.x.ai/fixture",
        "https://api2.cursor.sh/hook",
    ] {
        assert!(
            validate_routine_url_with(url, public_lookup).is_ok(),
            "{url}"
        );
    }

    for url in [
        "http://grok.com/hook",
        "https://user@grok.com/hook",
        "https://user:pass@grok.com/hook",
        "https://grok.com/hook#fragment",
        "https://grok.com/hook\\path",
        "https://grok.com/hook with space",
        "https://grok.com:bad/hook",
        "https://127.0.0.1/hook",
        "https://10.0.0.1/hook",
        "https://169.254.169.254/hook",
        "https://192.168.1.1/hook",
        "https://[::1]/hook",
        "https://[::ffff:127.0.0.1]/hook",
        "https://[2001:db8::1]/hook",
        "https://8.8.8.8/#",
        "https://evilgrok.com/hook",
        "https://grok.com.evil.test/hook",
    ] {
        assert!(
            validate_routine_url_with(url, public_lookup).is_err(),
            "{url}"
        );
    }

    assert!(validate_routine_url_with("https://hooks.x.ai/hook", private_lookup).is_err());
    assert!(validate_routine_url_with("https://hooks.x.ai/hook", mixed_lookup).is_err());
    assert!(validate_routine_url_with("https://hooks.x.ai/hook", empty_lookup).is_err());
    assert!(validate_routine_url_with("https://grok.com/hook", |_, _| Err("dns".into())).is_err());

    let long = format!("https://grok.com/{}", "a".repeat(2048));
    assert!(validate_routine_url_with(&long, public_lookup).is_err());

    assert!(routine_host_allowed_with(
        "custom.test",
        Some(" other.test , custom.test ")
    ));
    assert!(!routine_host_allowed_with(
        "other.test",
        Some("custom.test")
    ));
    assert!(!routine_host_allowed_with("evilgrok.com", None));
    assert!(is_public_ip("8.8.8.8".parse().unwrap()));
    assert!(!is_public_ip("100.64.0.1".parse().unwrap()));
    assert!(!is_public_ip("198.18.0.1".parse().unwrap()));
    assert!(!is_public_ip("3fff::1".parse().unwrap()));
    assert!(is_public_ip("2606:4700:4700::1111".parse().unwrap()));
}

#[test]
fn routine_config_roundtrip_redacts_key_and_uses_owner_only_file() {
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let previous = std::env::var("SCV_CALL_ROUTINE_HOST_ALLOWLIST").ok();
    unsafe {
        std::env::set_var("SCV_CALL_ROUTINE_HOST_ALLOWLIST", "8.8.8.8");
    }
    let tmp = RoutineTmp::fresh();
    let store = FileStore::open(&tmp.path.join("state")).unwrap();

    store
        .set_routine("grok", "https://8.8.8.8/hook", "super-secret-key")
        .unwrap();
    let config = store.get_routine("grok").unwrap().unwrap();
    assert_eq!(config.url, "https://8.8.8.8/hook");
    assert_eq!(config.key, "super-secret-key");
    let debug = format!("{config:?}");
    assert!(!debug.contains("super-secret-key"));
    assert!(debug.contains("<redacted>"));

    assert_eq!(
        store
            .claim_routine_send("grok", &config, 1_000, 15_000)
            .unwrap(),
        RoutineSendClaim::Allowed
    );
    assert_eq!(
        store
            .claim_routine_send("grok", &config, 15_999, 15_000)
            .unwrap(),
        RoutineSendClaim::Wait { remaining_ms: 1 }
    );
    assert_eq!(
        store
            .claim_routine_send("grok", &config, 16_000, 15_000)
            .unwrap(),
        RoutineSendClaim::Allowed
    );
    store.disable_routine("grok", &config, 401).unwrap();
    assert_eq!(
        store.routine_disabled_status("grok", &config).unwrap(),
        Some(401)
    );
    assert_eq!(
        store
            .claim_routine_send("grok", &config, 100_000, 15_000)
            .unwrap(),
        RoutineSendClaim::Disabled { status: 401 }
    );
    let state_path = store.state_dir().join(ROUTINE_STATE_FILE);
    let state_text = std::fs::read_to_string(&state_path).unwrap();
    assert!(state_text.contains("last_sent_ms"));
    assert!(state_text.contains("fingerprint"));
    assert!(!state_text.contains("super-secret-key"));
    assert!(!state_text.contains("https://8.8.8.8/hook"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&state_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    store
        .set_routine("grok", "https://8.8.8.8/hook", "replacement-key")
        .unwrap();
    let changed = store.get_routine("grok").unwrap().unwrap();
    assert_eq!(
        store.routine_disabled_status("grok", &changed).unwrap(),
        None
    );
    assert_eq!(
        store
            .claim_routine_send("grok", &changed, 100_000, 15_000)
            .unwrap(),
        RoutineSendClaim::Allowed
    );

    let path = store.state_dir().join("routine.json");
    let bytes = std::fs::read(&path).unwrap();
    assert!(
        String::from_utf8(bytes)
            .unwrap()
            .contains("replacement-key")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    let err = store
        .set_routine("grok", "http://8.8.8.8/hook", "leaked-secret-key")
        .unwrap_err();
    assert!(!err.to_string().contains("leaked-secret-key"));
    assert!(validate_routine_url("https://8.8.8.8/hook").is_ok());
    assert!(
        store
            .set_routine("grok", "https://8.8.8.8/hook", "")
            .is_err()
    );
    assert!(
        store
            .set_routine("Bad_ID", "https://8.8.8.8/hook", "key")
            .is_err()
    );

    assert!(store.clear_routine("grok").unwrap());
    assert!(store.get_routine("grok").unwrap().is_none());
    assert!(!store.clear_routine("grok").unwrap());

    store
        .set_routine("grok", "https://8.8.8.8/hook", "key")
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(store.get_routine("grok").is_err());
    }

    match previous {
        Some(value) => unsafe {
            std::env::set_var("SCV_CALL_ROUTINE_HOST_ALLOWLIST", value);
        },
        None => unsafe {
            std::env::remove_var("SCV_CALL_ROUTINE_HOST_ALLOWLIST");
        },
    }
}

#[test]
fn stale_disable_does_not_overwrite_current_routine_config() {
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let previous = std::env::var("SCV_CALL_ROUTINE_HOST_ALLOWLIST").ok();
    unsafe {
        std::env::set_var("SCV_CALL_ROUTINE_HOST_ALLOWLIST", "8.8.8.8");
    }
    let tmp = RoutineTmp::fresh();
    let store = FileStore::open(&tmp.path.join("state")).unwrap();
    store
        .set_routine("grok", "https://8.8.8.8/hook", "old-key")
        .unwrap();
    let old = store.get_routine("grok").unwrap().unwrap();
    store
        .set_routine("grok", "https://8.8.8.8/hook", "new-key")
        .unwrap();
    let current = store.get_routine("grok").unwrap().unwrap();
    store.disable_routine("grok", &current, 401).unwrap();
    // The old config's in-flight send now fails terminally: its disable
    // must not clear the current config's disabled entry.
    store.disable_routine("grok", &old, 403).unwrap();
    assert_eq!(
        store.routine_disabled_status("grok", &current).unwrap(),
        Some(401)
    );
    match previous {
        Some(value) => unsafe {
            std::env::set_var("SCV_CALL_ROUTINE_HOST_ALLOWLIST", value);
        },
        None => unsafe {
            std::env::remove_var("SCV_CALL_ROUTINE_HOST_ALLOWLIST");
        },
    }
}
