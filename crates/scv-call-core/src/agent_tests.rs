use super::*;

fn store() -> FileStore {
    let dir = std::env::temp_dir().join(format!("scv-call-agents-{}", random_hex(12)));
    FileStore::open(&dir).unwrap()
}

fn def(agent: &str) -> AgentDef {
    AgentDef {
        agent: agent.into(),
        model: None,
        env_pass: Vec::new(),
    }
}

#[test]
fn validates_agent_definitions() {
    let store = store();
    let root = store.state_dir();
    let invalid = |agent_def| {
        assert!(matches!(
            store.enable_agent(root, agent_def),
            Err(StoreError::Invalid(_))
        ))
    };

    for bad_agent in ["", "Claude", "CODEX", "gemini", "../claude", "claude "] {
        invalid(def(bad_agent));
    }
    for bad_model in [
        "".to_string(),
        "m".repeat(129),
        "bad\nmodel".to_string(),
        "bad\tmodel".to_string(),
        "bad\x00model".to_string(),
        "bad\x7fmodel".to_string(),
    ] {
        invalid(AgentDef {
            model: Some(bad_model),
            ..def("claude")
        });
    }
    for bad_env in [
        vec!["".to_string()],
        vec!["1BAD".to_string()],
        vec!["A-B".to_string()],
        vec!["FOO".to_string(), "FOO".to_string()],
        (0..33).map(|i| format!("V_{i}")).collect(),
    ] {
        invalid(AgentDef {
            env_pass: bad_env,
            ..def("codex")
        });
    }
    assert!(store.list_agents(root).unwrap().is_empty());

    let valid = AgentDef {
        agent: "codex".into(),
        model: Some("m".repeat(128)),
        env_pass: vec!["OPENAI_API_KEY".into(), "_CUSTOM_1".into()],
    };
    store.enable_agent(root, valid.clone()).unwrap();
    assert_eq!(store.list_agents(root).unwrap(), vec![valid]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn agents_are_sorted_overwritten_and_scoped_to_canonical_workspace() {
    let store = store();
    let root = store.state_dir();
    let other = root.join("other");
    fs::create_dir(&other).unwrap();

    store.enable_agent(root, def("codex")).unwrap();
    store.enable_agent(root, def("claude")).unwrap();

    let updated = AgentDef {
        agent: "claude".into(),
        model: Some("claude-sonnet-4-6".into()),
        env_pass: vec!["ANTHROPIC_API_KEY".into()],
    };
    store
        .enable_agent(&other.join(".."), updated.clone())
        .unwrap();

    assert!(store.list_agents(&other).unwrap().is_empty());
    let canonical = fs::canonicalize(root).unwrap();
    assert_eq!(
        store.list_agents(&canonical).unwrap(),
        vec![updated, def("codex")]
    );

    #[cfg(unix)]
    {
        let link = root.join("alias");
        std::os::unix::fs::symlink(root, &link).unwrap();
        assert_eq!(
            store.list_agents(&link).unwrap(),
            store.list_agents(root).unwrap()
        );
    }

    assert!(store.disable_agent(root, "claude").unwrap());
    assert!(!store.disable_agent(root, "claude").unwrap());
    assert_eq!(store.list_agents(root).unwrap(), vec![def("codex")]);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn agent_file_is_private() {
    use std::os::unix::fs::PermissionsExt;

    let store = store();
    let root = store.state_dir();
    store.enable_agent(root, def("claude")).unwrap();
    assert_eq!(
        fs::metadata(root.join("agents.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn reads_minimal_agents_json_with_defaults() {
    let store = store();
    let root = store.state_dir();
    let key = fs::canonicalize(root)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let minimal = serde_json::json!({
        key: [
            { "agent": "claude" }
        ]
    });
    fs::write(
        root.join("agents.json"),
        serde_json::to_vec_pretty(&minimal).unwrap(),
    )
    .unwrap();
    assert_eq!(store.list_agents(root).unwrap(), vec![def("claude")]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn disable_rejects_unknown_agent_names() {
    let store = store();
    let root = store.state_dir();
    assert!(matches!(
        store.disable_agent(root, "gemini"),
        Err(StoreError::Invalid(_))
    ));
}

#[test]
fn hand_edited_invalid_agent_is_an_error_when_listed() {
    let store = store();
    let root = store.state_dir().to_path_buf();
    let key = workspace_key(&root).unwrap();
    let json = serde_json::json!({ key: [{ "agent": "unknown", "env_pass": ["1BAD"] }] });
    std::fs::write(
        store.state_dir().join("agents.json"),
        serde_json::to_vec(&json).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        store.list_agents(&root),
        Err(StoreError::Invalid(_))
    ));
}
