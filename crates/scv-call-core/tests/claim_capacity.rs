use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use scv_call_core::{FileStore, NewTask, TaskKind, TaskState};

struct Cleanup(PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn polling_claim_waits_for_an_available_slot() {
    let root = Cleanup(std::env::temp_dir().join(format!(
        "scv-call-poll-capacity-{}-{}", std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
    )));
    let workspace = root.0.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let store = FileStore::open(&root.0.join("state")).unwrap();
    let create = || {
        store
            .create(NewTask {
                assistant: "dots".into(),
                kind: TaskKind::Review,
                workspace: workspace.clone(),
                instructions: "Review the fixture".into(),
            })
            .unwrap()
    };
    let first = create();
    let second = create();
    for task in [&first, &second] {
        store.claim_for("dots", Some(&task.id)).unwrap().unwrap();
        let key = store.accepted_key("dots", &task.id).unwrap();
        store.post(&key, "Which fixture?", true, None).unwrap();
    }
    let third = create();
    assert!(store.claim_next("dots").unwrap().is_none());
    assert_eq!(store.get(&third.id).unwrap().state, TaskState::Created);

    store
        .transition(&first.id, TaskState::Cancelled, None)
        .unwrap();
    let claimed = store.claim_next("dots").unwrap().unwrap();
    assert_eq!(claimed.task.id, third.id);
    assert!(!claimed.resumed);
    let recovered = store.claim_next("dots").unwrap().unwrap();
    assert_eq!(recovered.task.id, third.id);
    assert!(recovered.resumed);
}
