use scv_call_core::{AssistantConfig, FileStore, ShellMode, WakeMode};
use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn old_boolean_and_absent_shell_values_load_and_rotation_preserves_restrictions() {
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "scv-call-shell-store-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
    )));
    let store = FileStore::open(&fixture.0).unwrap();
    fs::write(
        fixture.0.join("assistants.json"),
        br#"{
            "absent":{"secret_sha256":"legacy-fixture","wake":"poll","secret_generation":1},
            "legacy-on":{"secret_sha256":"legacy-fixture","wake":"poll","secret_generation":1,"shell":true},
            "legacy-off":{"secret_sha256":"legacy-fixture","wake":"poll","secret_generation":1,"shell":false},
            "already":{"secret_sha256":"legacy-fixture","wake":"poll","secret_generation":1,"shell":"sandboxed"}
        }"#,
    )
    .unwrap();
    assert_eq!(store.get_assistant("absent").unwrap().shell, ShellMode::On);
    assert_eq!(
        store.get_assistant("legacy-on").unwrap().shell,
        ShellMode::On
    );
    assert_eq!(
        store.get_assistant("legacy-off").unwrap().shell,
        ShellMode::Off
    );
    assert_eq!(
        store.get_assistant("already").unwrap().shell,
        ShellMode::Sandboxed
    );
    store
        .set_assistant_shell("legacy-off", ShellMode::Sandboxed)
        .unwrap();
    assert_eq!(store.assistant_secret_generation("legacy-off").unwrap(), 1);
    let raw = fs::read_to_string(fixture.0.join("assistants.json")).unwrap();
    assert!(raw.contains("\"shell\": \"sandboxed\""), "{raw}");
    let reopened = FileStore::open(&fixture.0).unwrap();
    assert_eq!(
        reopened.get_assistant("legacy-off").unwrap().shell,
        ShellMode::Sandboxed
    );
    store
        .register_assistant("legacy-off", WakeMode::Poll)
        .unwrap();
    assert_eq!(store.assistant_secret_generation("legacy-off").unwrap(), 2);
    assert_eq!(
        store.get_assistant("legacy-off").unwrap().shell,
        ShellMode::Sandboxed
    );
    store.set_assistant_shell("absent", ShellMode::Off).unwrap();
    assert_eq!(store.list_assistants().unwrap().len(), 4);
}

#[test]
fn shell_mode_serializes_as_names_and_accepts_old_booleans() {
    for (mode, name) in [
        (ShellMode::On, "on"),
        (ShellMode::Sandboxed, "sandboxed"),
        (ShellMode::Off, "off"),
    ] {
        assert_eq!(serde_json::to_value(mode).unwrap(), serde_json::json!(name));
        assert_eq!(
            serde_json::from_value::<ShellMode>(serde_json::json!(name)).unwrap(),
            mode
        );
        assert_eq!(ShellMode::parse_str(name), Some(mode));
    }
    assert_eq!(
        serde_json::from_value::<ShellMode>(serde_json::json!(true)).unwrap(),
        ShellMode::On
    );
    assert_eq!(
        serde_json::from_value::<ShellMode>(serde_json::json!(false)).unwrap(),
        ShellMode::Off
    );
    assert!(serde_json::from_value::<ShellMode>(serde_json::json!("future")).is_err());
    let legacy: AssistantConfig =
        serde_json::from_str(r#"{"id":"alpha","wake":"poll","shell":true}"#).unwrap();
    assert_eq!(legacy.shell, ShellMode::On);
    let absent: AssistantConfig = serde_json::from_str(r#"{"id":"alpha","wake":"poll"}"#).unwrap();
    assert_eq!(absent.shell, ShellMode::On);
}

#[test]
fn unknown_record_rotation_stays_conservative() {
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "scv-call-shell-unknown-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
    )));
    let store = FileStore::open(&fixture.0).unwrap();
    fs::write(
        fixture.0.join("assistants.json"),
        br#"{
            "broken-off":{"secret_sha256":5,"wake":"poll","shell":false},
            "broken-missing":{"secret_sha256":5,"wake":"poll"},
            "broken-future":{"secret_sha256":5,"wake":"poll","shell":"future"},
            "broken-sandboxed":{"secret_sha256":5,"wake":"poll","shell":"sandboxed"}
        }"#,
    )
    .unwrap();
    for (id, expected) in [
        ("broken-off", ShellMode::Off),
        ("broken-missing", ShellMode::Off),
        ("broken-future", ShellMode::Off),
        ("broken-sandboxed", ShellMode::Sandboxed),
    ] {
        store.register_assistant(id, WakeMode::Poll).unwrap();
        assert_eq!(store.get_assistant(id).unwrap().shell, expected, "{id}");
    }
}
