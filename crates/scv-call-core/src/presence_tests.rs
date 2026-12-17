use super::*;

fn store() -> FileStore {
    let dir = std::env::temp_dir().join(format!("scv-call-presence-{}", random_hex(12)));
    FileStore::open(&dir).unwrap()
}

#[test]
fn presence_binding_lifecycle_and_permissions() {
    let store = store();
    let root = store.state_dir();
    assert!(matches!(
        store.ensure_presence_binding("missing"),
        Err(StoreError::UnknownAssistant(_))
    ));
    store
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();

    let first = store.ensure_presence_binding("muse").unwrap();
    assert!(valid_binding_id(&first.id));
    assert!(!first.revoked);
    assert_eq!(
        first.config.check_interval_secs,
        DEFAULT_CHECK_INTERVAL_SECS
    );
    assert_eq!(first.config.rewake_secs, DEFAULT_REWAKE_SECS);

    let same = store.ensure_presence_binding("muse").unwrap();
    assert_eq!(same.id, first.id);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(root.join("presence.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    let second = store
        .reissue_presence_binding(
            "muse",
            Some(PresenceConfig {
                check_interval_secs: 45,
                rewake_secs: 90,
            }),
        )
        .unwrap();
    assert_ne!(second.id, first.id);
    assert!(
        store
            .get_presence_binding(&first.id)
            .unwrap()
            .unwrap()
            .revoked
    );
    assert!(
        !store
            .get_presence_binding(&second.id)
            .unwrap()
            .unwrap()
            .revoked
    );
    assert_eq!(
        store.active_presence_binding("muse").unwrap().unwrap().id,
        second.id
    );

    assert_eq!(store.revoke_presence_bindings("muse").unwrap(), 1);
    assert_eq!(store.revoke_presence_bindings("muse").unwrap(), 0);
    assert!(store.active_presence_binding("muse").unwrap().is_none());
    assert!(
        store
            .get_presence_binding(&second.id)
            .unwrap()
            .unwrap()
            .revoked
    );
    assert!(store.get_presence_binding("not-hex").unwrap().is_none());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn presence_signal_tracks_pending_and_keeps_cursor_across_accept() {
    let store = store();
    let root = store.state_dir();
    let ws = root.join("ws");
    fs::create_dir(&ws).unwrap();
    store
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    let binding = store.ensure_presence_binding("muse").unwrap();

    let empty = store.presence_signal(&binding).unwrap();
    assert!(!empty.pending);
    assert_eq!(empty.cursor.len(), 64);

    let t1 = store
        .create(NewTask {
            assistant: "muse".into(),
            kind: TaskKind::Review,
            workspace: ws.clone(),
            instructions: "secret instruction".into(),
        })
        .unwrap();
    store
        .transition(&t1.id, TaskState::WakeRequested, None)
        .unwrap();

    let after_create = store.presence_signal(&binding).unwrap();
    assert!(after_create.pending);
    assert_ne!(after_create.cursor, empty.cursor);

    store.claim_next("muse").unwrap().unwrap();
    let after_accept = store.presence_signal(&binding).unwrap();
    assert!(after_accept.pending);
    assert_eq!(
        after_accept.cursor, after_create.cursor,
        "accepting a task must not change the signal cursor"
    );

    let t2 = store
        .create(NewTask {
            assistant: "muse".into(),
            kind: TaskKind::Review,
            workspace: ws,
            instructions: "second task".into(),
        })
        .unwrap();
    store
        .transition(&t2.id, TaskState::WakeRequested, None)
        .unwrap();
    let after_second = store.presence_signal(&binding).unwrap();
    assert!(after_second.pending);
    assert_ne!(after_second.cursor, after_accept.cursor);

    store
        .submit_result(
            "muse",
            &t1.id,
            TaskResult {
                summary: "done".into(),
                checks: vec![],
                submitted_at: now_rfc3339(),
                warnings: Vec::new(),
                delegations: vec![],
                extras: Extras::default(),
            },
        )
        .unwrap();
    store.claim_next("muse").unwrap().unwrap();
    store
        .submit_result(
            "muse",
            &t2.id,
            TaskResult {
                summary: "done 2".into(),
                checks: vec![],
                submitted_at: now_rfc3339(),
                warnings: Vec::new(),
                delegations: vec![],
                extras: Extras::default(),
            },
        )
        .unwrap();

    let after_submit = store.presence_signal(&binding).unwrap();
    assert!(!after_submit.pending);
    assert_eq!(after_submit.cursor, empty.cursor);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn reregister_revokes_presence_bindings_and_checks_generation_and_wake_mode() {
    let store = store();
    let root = store.state_dir();
    store
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    let first = store.ensure_presence_binding("muse").unwrap();
    assert_eq!(first.secret_generation, 1);
    assert!(store.active_presence_binding("muse").unwrap().is_some());

    // Re-registering rotates secret_generation and revokes old bindings.
    store
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    assert!(
        store
            .get_presence_binding(&first.id)
            .unwrap()
            .unwrap()
            .revoked
    );
    assert!(store.active_presence_binding("muse").unwrap().is_none());

    let second = store.ensure_presence_binding("muse").unwrap();
    assert_ne!(second.id, first.id);
    assert_eq!(second.secret_generation, 2);
    assert_eq!(
        store.active_presence_binding("muse").unwrap().unwrap().id,
        second.id
    );

    // Changing wake mode to Poll revokes bindings and makes active_presence_binding return None.
    store.register_assistant("muse", WakeMode::Poll).unwrap();
    assert!(
        store
            .get_presence_binding(&second.id)
            .unwrap()
            .unwrap()
            .revoked
    );
    assert!(store.active_presence_binding("muse").unwrap().is_none());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn ensure_after_reregister_inherits_previous_binding_config() {
    let store = store();
    let root = store.state_dir();
    store
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    store.ensure_presence_binding("muse").unwrap();
    store
        .reissue_presence_binding(
            "muse",
            Some(PresenceConfig {
                check_interval_secs: 45,
                rewake_secs: 90,
            }),
        )
        .unwrap();
    // Secret rotation revokes the tuned binding; the next ensure must
    // keep its intervals instead of resetting to defaults.
    store
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    let next = store.ensure_presence_binding("muse").unwrap();
    assert_eq!(next.config.check_interval_secs, 45);
    assert_eq!(next.config.rewake_secs, 90);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn resumed_attempt_changes_the_presence_cursor() {
    let store = store();
    let root = store.state_dir();
    store
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    let binding = store.ensure_presence_binding("muse").unwrap();
    let task = store
        .create(NewTask {
            assistant: "muse".into(),
            kind: TaskKind::Review,
            workspace: root.to_path_buf(),
            instructions: "Review first revision.".into(),
        })
        .unwrap();
    let initial = store.presence_signal(&binding).unwrap();
    assert!(initial.pending);
    store.claim_next("muse").unwrap().unwrap();
    assert_eq!(
        store.presence_signal(&binding).unwrap().cursor,
        initial.cursor
    );
    store
        .submit_result(
            "muse",
            &task.id,
            TaskResult {
                summary: "Reviewed first revision.".into(),
                checks: vec![],
                submitted_at: now_rfc3339(),
                warnings: vec![],
                delegations: vec![],
                extras: Extras::default(),
            },
        )
        .unwrap();
    assert!(!store.presence_signal(&binding).unwrap().pending);
    store
        .owner(crate::collab::OwnerCmd {
            id: task.id,
            epoch: Some(task.epoch),
            request_id: None,
            action: crate::collab::Action::Resume("Review the next revision.".into()),
        })
        .unwrap();
    let resumed = store.presence_signal(&binding).unwrap();
    assert!(resumed.pending);
    assert_ne!(resumed.cursor, initial.cursor);
    fs::remove_dir_all(root).unwrap();
}
