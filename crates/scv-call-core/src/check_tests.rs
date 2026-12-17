use super::*;

const TASK: &str = "t_0123456789abcdef0123";

fn store() -> FileStore {
    let dir = std::env::temp_dir().join(format!("scv-call-checks-{}", random_hex(12)));
    FileStore::open(&dir).unwrap()
}

fn def(name: &str) -> CheckDef {
    CheckDef {
        name: name.into(),
        argv: vec!["example".into()],
        timeout_secs: DEFAULT_CHECK_TIMEOUT_SECS,
        env_pass: Vec::new(),
    }
}

#[test]
fn validates_definitions() {
    let store = store();
    let root = store.state_dir();
    let invalid = |check| {
        assert!(matches!(
            store.set_check(root, check),
            Err(StoreError::Invalid(_))
        ))
    };
    for name in [
        "",
        "-a",
        "_x",
        "A",
        "a.b",
        "a b",
        "é",
        "workspace_unchanged",
        &"a".repeat(33),
    ] {
        invalid(def(name));
    }
    for argv in [vec![], vec![String::new(), "arg".into()]] {
        invalid(CheckDef { argv, ..def("x") });
    }
    for timeout_secs in [0, 3601] {
        invalid(CheckDef {
            timeout_secs,
            ..def("x")
        });
    }
    assert!(store.list_checks(root).unwrap().is_empty());
    for timeout_secs in [1, 3600] {
        let mut check = def(&"0_a-".repeat(8));
        check.timeout_secs = timeout_secs;
        store.set_check(root, check).unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn definitions_are_sorted_and_scoped_to_canonical_workspace() {
    let store = store();
    let root = store.state_dir();
    let other = root.join("other");
    fs::create_dir(&other).unwrap();
    store.set_check(root, def("z")).unwrap();
    store.set_check(root, def("a")).unwrap();
    let mut replacement = def("a");
    replacement.argv.push("new".into());
    store
        .set_check(&other.join(".."), replacement.clone())
        .unwrap();
    assert!(store.list_checks(&other).unwrap().is_empty());
    let canonical = fs::canonicalize(root).unwrap();
    assert_eq!(
        store.list_checks(&canonical).unwrap(),
        vec![replacement, def("z")]
    );
    #[cfg(unix)]
    {
        let link = root.join("alias");
        std::os::unix::fs::symlink(root, &link).unwrap();
        assert_eq!(
            store.list_checks(&link).unwrap(),
            store.list_checks(root).unwrap()
        );
    }
    assert!(store.remove_check(root, "a").unwrap());
    assert!(!store.remove_check(root, "a").unwrap());
    assert_eq!(store.list_checks(root).unwrap(), vec![def("z")]);
    fs::remove_dir_all(root).unwrap();
}

fn report(outcome: CheckOutcome) -> CheckReport {
    CheckReport {
        name: "lint".into(),
        outcome,
        detail: None,
    }
}

#[test]
fn runs_replace_by_name_and_validate_task_ids() {
    let store = store();
    assert!(store.check_runs(TASK).unwrap().is_empty());
    for outcome in [CheckOutcome::Failed, CheckOutcome::Passed] {
        store.record_check_run(TASK, report(outcome)).unwrap();
    }
    let runs = store.check_runs(TASK).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].outcome, CheckOutcome::Passed);
    assert!(store.check_runs("../bad").is_err());
    assert!(
        store
            .record_check_run("../bad", report(CheckOutcome::Failed))
            .is_err()
    );
    fs::remove_dir_all(store.state_dir()).unwrap();
}

#[cfg(unix)]
#[test]
fn check_files_are_private() {
    use std::os::unix::fs::PermissionsExt;

    let store = store();
    let root = store.state_dir();
    store.set_check(root, def("lint")).unwrap();
    store
        .record_check_run(TASK, report(CheckOutcome::Passed))
        .unwrap();
    for path in [
        root.join("checks.json"),
        root.join(format!("check-runs/{TASK}.json")),
    ] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn validates_env_pass() {
    let store = store();
    let root = store.state_dir();
    let invalid = |env_pass| {
        assert!(matches!(
            store.set_check(
                root,
                CheckDef {
                    env_pass,
                    ..def("x")
                }
            ),
            Err(StoreError::Invalid(_))
        ))
    };
    for bad in [
        "".to_string(),
        "1ABC".to_string(),
        "A-B".to_string(),
        "A=B".to_string(),
        "A B".to_string(),
        "é".to_string(),
        "A".repeat(65),
    ] {
        invalid(vec![bad]);
    }
    invalid(vec!["FOO".into(), "FOO".into()]);
    invalid((0..33).map(|i| format!("V_{i}")).collect());
    assert!(store.list_checks(root).unwrap().is_empty());

    let mut env_pass: Vec<String> = (0..31).map(|i| format!("_V{i}")).collect();
    env_pass.push("A".repeat(64));
    let expected = CheckDef {
        env_pass,
        ..def("x")
    };
    store.set_check(root, expected.clone()).unwrap();
    assert_eq!(store.list_checks(root).unwrap(), vec![expected]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn reads_legacy_checks_json_without_env_pass() {
    let store = store();
    let root = store.state_dir();
    let key = fs::canonicalize(root)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let legacy = serde_json::json!({
        key: [
            {
                "name": "legacy",
                "argv": ["cargo", "test"],
                "timeout_secs": 600
            }
        ]
    });
    fs::write(
        root.join("checks.json"),
        serde_json::to_vec_pretty(&legacy).unwrap(),
    )
    .unwrap();
    assert_eq!(
        store.list_checks(root).unwrap(),
        vec![CheckDef {
            name: "legacy".into(),
            argv: vec!["cargo".into(), "test".into()],
            timeout_secs: 600,
            env_pass: Vec::new(),
        }]
    );
    fs::remove_dir_all(root).unwrap();
}
