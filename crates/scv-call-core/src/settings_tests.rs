use crate::{FileStore, random_hex};

#[test]
fn delegation_is_off_until_turned_on_and_survives_reopening() {
    let dir = std::env::temp_dir().join(format!("scv-call-settings-{}", random_hex(12)));
    let store = FileStore::open(&dir).unwrap();
    assert!(!store.delegation_enabled().unwrap());
    store.set_delegation(true).unwrap();
    assert!(store.delegation_enabled().unwrap());
    let reopened = FileStore::open(&dir).unwrap();
    assert!(reopened.delegation_enabled().unwrap());
    reopened.set_delegation(false).unwrap();
    assert!(!store.delegation_enabled().unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}
