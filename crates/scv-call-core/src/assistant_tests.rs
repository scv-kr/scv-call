use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ASSISTANT_TMP: AtomicU64 = AtomicU64::new(0);

struct AssistantTmp {
    path: std::path::PathBuf,
}

impl AssistantTmp {
    fn fresh() -> Self {
        let counter = NEXT_ASSISTANT_TMP.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "scv-call-core-assistant-test-{}-{nanos}-{counter}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn state_dir(&self) -> std::path::PathBuf {
        self.path.join("state")
    }
}

impl Drop for AssistantTmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[test]
fn register_then_get_returns_configured_wake() {
    let tmp = AssistantTmp::fresh();
    let store = FileStore::open(&tmp.state_dir()).unwrap();

    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    store.register_assistant("muse", WakeMode::Poll).unwrap();

    assert_eq!(
        store.get_assistant("dots").unwrap(),
        AssistantConfig {
            id: "dots".to_string(),
            wake: WakeMode::McpEvents,
            shell: ShellMode::On,
        }
    );
    assert_eq!(
        store.get_assistant("muse").unwrap(),
        AssistantConfig {
            id: "muse".to_string(),
            wake: WakeMode::Poll,
            shell: ShellMode::On,
        }
    );
}

#[test]
fn get_unknown_assistant_reports_unknown_assistant() {
    let tmp = AssistantTmp::fresh();
    let store = FileStore::open(&tmp.state_dir()).unwrap();

    let err = store.get_assistant("ghost").unwrap_err();
    assert!(matches!(err, StoreError::UnknownAssistant(ref id) if id == "ghost"));
}

#[test]
fn reregister_changes_wake_and_invalidates_previous_secret() {
    let tmp = AssistantTmp::fresh();
    let store = FileStore::open(&tmp.state_dir()).unwrap();

    let first = store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    assert_eq!(
        store.get_assistant("dots").unwrap().wake,
        WakeMode::McpEvents
    );
    assert_eq!(
        store.resolve_assistant_secret(&first).unwrap(),
        Some("dots".to_string())
    );

    let second = store.register_assistant("dots", WakeMode::Poll).unwrap();
    assert_ne!(first, second);
    assert_eq!(store.get_assistant("dots").unwrap().wake, WakeMode::Poll);
    assert_eq!(store.resolve_assistant_secret(&first).unwrap(), None);
    assert_eq!(
        store.resolve_assistant_secret(&second).unwrap(),
        Some("dots".to_string())
    );
}

#[test]
fn list_assistants_is_sorted_and_carries_wake() {
    let tmp = AssistantTmp::fresh();
    let store = FileStore::open(&tmp.state_dir()).unwrap();

    store.register_assistant("zeta", WakeMode::Poll).unwrap();
    store
        .register_assistant("alpha", WakeMode::McpEvents)
        .unwrap();
    store.register_assistant("mike", WakeMode::Poll).unwrap();

    assert_eq!(
        store.list_assistants().unwrap(),
        vec![
            AssistantConfig {
                id: "alpha".to_string(),
                wake: WakeMode::McpEvents,
                shell: ShellMode::On,
            },
            AssistantConfig {
                id: "mike".to_string(),
                wake: WakeMode::Poll,
                shell: ShellMode::On,
            },
            AssistantConfig {
                id: "zeta".to_string(),
                wake: WakeMode::Poll,
                shell: ShellMode::On,
            },
        ]
    );
}

#[test]
fn assistants_file_hides_secrets_and_uses_snake_case_wake_names() {
    let tmp = AssistantTmp::fresh();
    let state_dir = tmp.state_dir();
    let store = FileStore::open(&state_dir).unwrap();

    let events_secret = store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let poll_secret = store.register_assistant("muse", WakeMode::Poll).unwrap();

    let raw = std::fs::read_to_string(state_dir.join("assistants.json")).unwrap();
    assert!(!raw.contains(&events_secret));
    assert!(!raw.contains(&poll_secret));
    assert!(raw.contains("mcp_events"));
    assert!(raw.contains("poll"));

    assert_eq!(
        serde_json::to_string(&WakeMode::McpEvents).unwrap(),
        "\"mcp_events\""
    );
    assert_eq!(serde_json::to_string(&WakeMode::Poll).unwrap(), "\"poll\"");
    assert_eq!(
        serde_json::from_str::<WakeMode>("\"mcp_events\"").unwrap(),
        WakeMode::McpEvents
    );
    assert_eq!(
        serde_json::from_str::<WakeMode>("\"poll\"").unwrap(),
        WakeMode::Poll
    );
}

#[test]
fn reregister_increments_secret_generation_per_assistant() {
    let tmp = AssistantTmp::fresh();
    let state_dir = tmp.state_dir();
    let store = FileStore::open(&state_dir).unwrap();

    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    assert_eq!(store.assistant_secret_generation("dots").unwrap(), 1);

    store.register_assistant("dots", WakeMode::Poll).unwrap();
    assert_eq!(store.assistant_secret_generation("dots").unwrap(), 2);

    store.register_assistant("muse", WakeMode::Poll).unwrap();
    assert_eq!(store.assistant_secret_generation("muse").unwrap(), 1);
    assert_eq!(store.assistant_secret_generation("dots").unwrap(), 2);

    store
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let reopened = FileStore::open(&state_dir).unwrap();
    assert_eq!(reopened.assistant_secret_generation("dots").unwrap(), 3);
    assert_eq!(reopened.assistant_secret_generation("muse").unwrap(), 1);
}

#[test]
fn assistant_secret_generation_reports_unknown_assistant() {
    let tmp = AssistantTmp::fresh();
    let store = FileStore::open(&tmp.state_dir()).unwrap();

    let err = store.assistant_secret_generation("ghost").unwrap_err();
    assert!(matches!(err, StoreError::UnknownAssistant(ref id) if id == "ghost"));
}

#[test]
fn assistant_record_without_secret_generation_reads_as_zero() {
    let tmp = AssistantTmp::fresh();
    let state_dir = tmp.state_dir();
    let store = FileStore::open(&state_dir).unwrap();

    std::fs::write(
        state_dir.join("assistants.json"),
        r#"{"legacy":{"secret_sha256":"deadbeef","wake":"poll"}}"#,
    )
    .unwrap();

    assert_eq!(store.assistant_secret_generation("legacy").unwrap(), 0);

    store
        .register_assistant("legacy", WakeMode::McpEvents)
        .unwrap();
    assert_eq!(store.assistant_secret_generation("legacy").unwrap(), 1);
}

#[test]
fn reregistering_an_unparseable_record_keeps_the_generation_moving_forward() {
    let tmp = AssistantTmp::fresh();
    let store = FileStore::open(&tmp.state_dir()).unwrap();
    // A record that no longer parses (wrong secret type) but still carries
    // its generation. Tokens minted at generations 1..=7 were revoked.
    std::fs::write(
        tmp.state_dir().join("assistants.json"),
        r#"{"muse":{"secret_sha256":5,"wake":"poll","secret_generation":7}}"#,
    )
    .unwrap();

    store.register_assistant("muse", WakeMode::Poll).unwrap();
    assert_eq!(
        store.assistant_secret_generation("muse").unwrap(),
        8,
        "re-registering must not reset the generation and revive old tokens"
    );
}
