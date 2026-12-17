use super::*;

#[test]
fn wake_pr_strict_validation_and_private_round_trip() {
    for invalid in [
        "https://github.com/x/y#1",
        "x/y/extra#1",
        "x/y#01",
        "x/y#0",
        "x/y#+1",
        "x/y#1\n",
        "x/y#18446744073709551616",
        "x/..#1",
        "x/-bad#1",
        "-x/y#1",
        "x/y#1#2",
        "x/y z#1",
        "x/y#-1",
        "x/y%2f#1",
    ] {
        assert!(WakePr::parse(invalid).is_err(), "{invalid}");
    }
    let target = WakePr::parse("fixture-org/wake.repo_1#27").unwrap();
    assert_eq!(target.repo(), "fixture-org/wake.repo_1");
    assert_eq!(target.number(), 27);
    assert_eq!(target.to_string(), "fixture-org/wake.repo_1#27");

    let tmp = std::env::temp_dir().join(format!(
        "scv-call-wake-pr-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let bin = tmp.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let executable = bin.join("gh");
    fs::write(&executable, b"#!/bin/sh\nexit 0\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let config = WakePrConfig::from_path(target, Some(bin.as_os_str())).unwrap();
    assert_eq!(config.gh(), executable);
    let state_dir = tmp.join("state");
    let store = FileStore::open(&state_dir).unwrap();
    store
        .register_assistant("claude", crate::WakeMode::GithubComment)
        .unwrap();
    store.set_wake_pr("claude", config.clone()).unwrap();
    drop(store);
    let store = FileStore::open(&state_dir).unwrap();
    assert_eq!(
        store.get_assistant("claude").unwrap().wake,
        crate::WakeMode::GithubComment
    );
    assert_eq!(store.get_wake_pr("claude").unwrap(), Some(config));
    assert_eq!(
        fs::metadata(state_dir.join(CONFIG))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(store.clear_wake_pr("claude").unwrap());
    assert!(!store.clear_wake_pr("claude").unwrap());
    assert_eq!(store.get_wake_pr("claude").unwrap(), None);
    fs::remove_dir_all(tmp).unwrap();
}
