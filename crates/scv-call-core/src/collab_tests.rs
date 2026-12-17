use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(10_000);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new() -> Self {
        let counter = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "scv-call-core-collab-{nanos}-{counter}-{}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn state_dir(&self) -> PathBuf {
        self.path.join("state")
    }

    fn workspace(&self, name: &str) -> PathBuf {
        let path = self.path.join(name);
        fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn new_task(assistant: &str, workspace: &Path) -> NewTask {
    NewTask {
        assistant: assistant.to_string(),
        kind: TaskKind::Review,
        workspace: workspace.to_path_buf(),
        instructions: "review the diff".to_string(),
    }
}

fn rich_result() -> TaskResult {
    TaskResult {
        summary: "done".to_string(),
        checks: vec![CheckReport {
            name: "unit".to_string(),
            outcome: CheckOutcome::Passed,
            detail: Some("ok".to_string()),
        }],
        submitted_at: "2026-12-15T00:00:00Z".to_string(),
        warnings: Vec::new(),
        delegations: Vec::new(),
        extras: Extras {
            outcome: Some("partial".to_string()),
            findings: Some(vec![Finding {
                file: "a.rs".to_string(),
                line: 3,
                kind: "target".to_string(),
                expected: "Linux".to_string(),
                observed: "Windows".to_string(),
                evidence: "cfg".to_string(),
                confidence: 0.9,
            }]),
            suggested_actions: Some(vec!["check macOS".to_string()]),
            artifacts: Some(vec!["out.log".to_string()]),
            uncertainties: Some(vec!["flaky".to_string()]),
            needs_reply: false,
        },
    }
}

fn err_text(err: StoreError) -> String {
    format!("{err:?} {err:#}")
}

#[test]
fn reads_legacy_json_with_defaults_and_upgrades_on_write() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let ws_escaped = ws
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let created = store.create(new_task("dots", &ws)).unwrap();
    let id = created.id.clone();
    // Rewrite the record in the pre-collab shape: no new fields at all.
    let legacy = format!(
        concat!(
            "{{",
            "\"id\":\"{id}\",\"assistant\":\"dots\",\"kind\":\"review\",",
            "\"workspace\":\"{ws}\",\"instructions\":\"x\",",
            "\"state\":\"accepted\",\"created_at\":\"t\",\"updated_at\":\"t\",",
            "\"result\":null,\"history\":[]",
            "}}"
        ),
        id = id,
        ws = ws_escaped
    );
    fs::write(
        dir.state_dir().join("tasks").join(format!("{id}.json")),
        legacy,
    )
    .unwrap();

    let task = store.get(&id).unwrap();
    assert_eq!(task.epoch, 1);
    assert_eq!(task.seq, 0);
    assert!(task.messages.is_empty());
    assert_eq!(task.open_question_id, None);
    assert_eq!(task.delivered_seq, 0);
    assert_eq!(task.schema_version, 1);
    assert_eq!(task.state, TaskState::Accepted);

    store.transition(&id, TaskState::Cancelled, None).unwrap();
    let raw = fs::read_to_string(dir.state_dir().join("tasks").join(format!("{id}.json"))).unwrap();
    assert!(raw.contains("\"schema_version\": 2"), "{raw}");

    // A future schema version is refused, not silently accepted.
    let future = raw.replace("\"schema_version\": 2", "\"schema_version\": 99");
    fs::write(
        dir.state_dir().join("tasks").join(format!("{id}.json")),
        future,
    )
    .unwrap();
    let err = store.get(&id).unwrap_err();
    assert!(err_text(err).contains("unsupported schema version"));
}

#[test]
fn rejects_the_third_concurrent_claim() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = Arc::new(FileStore::open(&dir.state_dir()).unwrap());
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(store.create(new_task("dots", &ws)).unwrap().id);
        std::thread::sleep(Duration::from_millis(2));
    }
    // Distinct task ids: recovery can never substitute, so the third new
    // claim is rejected deterministically regardless of thread order.
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let mut handles = Vec::new();
    for id in ids {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            store
                .claim_for("dots", Some(&id))
                .map(|claim| claim.map(|claim| claim.task.id))
        }));
    }
    let mut ok = 0;
    let mut rejected = 0;
    for handle in handles {
        match handle.join().unwrap() {
            Ok(_) => ok += 1,
            Err(err) => {
                assert!(err_text(err).contains("capacity_exceeded"));
                rejected += 1;
            }
        }
    }
    assert_eq!((ok, rejected), (2, 1));
}

#[test]
fn waiting_owner_holds_a_slot() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let first = store.create(new_task("dots", &ws)).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let second = store.create(new_task("dots", &ws)).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let third = store.create(new_task("dots", &ws)).unwrap();

    let first_claim = store.claim_for("dots", None).unwrap().unwrap();
    assert_eq!(first_claim.task.id, first.id);
    // Recovery always wins for id=None, so the second slot needs an
    // explicit id, like a remote get_assignment(task_id).
    let second_claim = store.claim_for("dots", Some(&second.id)).unwrap().unwrap();
    assert!(!second_claim.resumed);
    assert_eq!(second_claim.task.id, second.id);

    let key = store.accepted_key("dots", &first.id).unwrap();
    let question = store.post(&key, "Which target?", true, None).unwrap();
    assert_eq!(store.get(&first.id).unwrap().state, TaskState::WaitingOwner);
    let second_key = store.accepted_key("dots", &second.id).unwrap();
    store
        .post(&second_key, "Which branch?", true, None)
        .unwrap();
    assert_eq!(
        store.get(&second.id).unwrap().state,
        TaskState::WaitingOwner
    );

    // No accepted task is outstanding, both slots are held by waiting
    // tasks, and a pending task remains: new claims are rejected.
    let err = store.claim_for("dots", None).unwrap_err();
    assert!(err_text(err).contains("capacity_exceeded"));
    let err = store.claim_for("dots", Some(&third.id)).unwrap_err();
    assert!(err_text(err).contains("capacity_exceeded"));

    let reply = store
        .owner(OwnerCmd {
            id: first.id.clone(),
            epoch: None,
            request_id: None,
            action: Action::Reply(question.seq, "Linux".to_string()),
        })
        .unwrap();
    assert_eq!(reply.state, TaskState::Accepted);
    // Slots are still full (one accepted, one waiting).
    let err = store.claim_for("dots", Some(&third.id)).unwrap_err();
    assert!(err_text(err).contains("capacity_exceeded"));
    // Recovery still wins for id=None.
    let recovered = store.claim_for("dots", None).unwrap().unwrap();
    assert!(recovered.resumed);
    assert_eq!(recovered.task.id, first.id);

    store.finish(&key, rich_result(), None).unwrap();
    let err = store.finish(&second_key, rich_result(), None).unwrap_err();
    assert!(err_text(err).contains("waiting_owner"));
    // One slot freed: the pending third task is claimed fresh.
    let claimed = store.claim_for("dots", None).unwrap().unwrap();
    assert!(!claimed.resumed);
    assert_eq!(claimed.task.id, third.id);
}

#[test]
fn recovers_the_oldest_accepted_first() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let first = store.create(new_task("dots", &ws)).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let second = store.create(new_task("dots", &ws)).unwrap();

    assert_eq!(
        store.claim_for("dots", None).unwrap().unwrap().task.id,
        first.id
    );
    let claimed_second = store.claim_for("dots", Some(&second.id)).unwrap().unwrap();
    assert!(!claimed_second.resumed);
    assert_eq!(claimed_second.task.id, second.id);
    drop(store);

    let reopened = FileStore::open(&dir.state_dir()).unwrap();
    let recovered = reopened.claim_for("dots", None).unwrap().unwrap();
    assert!(recovered.resumed);
    assert_eq!(recovered.task.id, first.id);
}

#[test]
fn replays_receipts_and_rejects_conflicts() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap().unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();

    let first = store.post(&key, "working", false, Some("r1")).unwrap();
    let replayed = store.post(&key, "working", false, Some("r1")).unwrap();
    assert_eq!(first, replayed);
    assert_eq!(store.get(&task.id).unwrap().messages.len(), 1);

    let err = store
        .post(&key, "different", false, Some("r1"))
        .unwrap_err();
    assert!(err_text(err).contains("conflict"));

    let owner_first = store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: Some("o1".to_string()),
            action: Action::Send("noted".to_string()),
        })
        .unwrap();
    let owner_replay = store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: Some("o1".to_string()),
            action: Action::Send("noted".to_string()),
        })
        .unwrap();
    assert_eq!(owner_first, owner_replay);

    let completed = store.finish(&key, rich_result(), Some("f1")).unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let replayed_task = store.finish(&key, rich_result(), Some("f1")).unwrap();
    assert_eq!(replayed_task.id, completed.id);

    let mut other = rich_result();
    other.summary = "changed".to_string();
    let err = store.finish(&key, other, Some("f1")).unwrap_err();
    let text = err_text(err);
    assert!(text.contains("conflict") || text.contains("not_accepted"));
}

#[test]
fn rejects_stale_epochs() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap().unwrap();
    let old_key = store.accepted_key("dots", &task.id).unwrap();

    store.post(&old_key, "working", false, None).unwrap();
    store.finish(&old_key, rich_result(), None).unwrap();
    let resumed = store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: None,
            action: Action::Resume("Check macOS too.".to_string()),
        })
        .unwrap();
    assert_eq!(resumed.epoch, 2);
    assert_eq!(resumed.state, TaskState::Created);

    let err = store.messages(&old_key, 0).unwrap_err();
    assert!(err_text(err).contains("stale_epoch"));
    let err = store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: Some(1),
            request_id: None,
            action: Action::Send("late".to_string()),
        })
        .unwrap_err();
    assert!(err_text(err).contains("stale_epoch"));

    let fresh = Key {
        id: task.id.clone(),
        epoch: 2,
    };
    let page = store.messages(&fresh, 0).unwrap();
    assert_eq!(page.messages.len(), 1);
    assert_eq!(page.messages[0].kind, "resume");
}

#[test]
fn cancel_wins_over_a_racing_reply() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap().unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    let question = store.post(&key, "Which target?", true, None).unwrap();

    store
        .transition(&task.id, TaskState::Cancelled, None)
        .unwrap();
    let err = store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: None,
            action: Action::Reply(question.seq, "Linux".to_string()),
        })
        .unwrap_err();
    assert!(err_text(err).contains("not_accepted"));

    let second = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&second.id)).unwrap().unwrap();
    let second_key = store.accepted_key("dots", &second.id).unwrap();
    let second_question = store
        .post(&second_key, "Which branch?", true, None)
        .unwrap();
    store
        .owner(OwnerCmd {
            id: second.id.clone(),
            epoch: None,
            request_id: None,
            action: Action::Reply(second_question.seq, "main".to_string()),
        })
        .unwrap();
    store
        .transition(&second.id, TaskState::Cancelled, None)
        .unwrap();
    assert_eq!(store.get(&second.id).unwrap().state, TaskState::Cancelled);
}

#[test]
fn cursor_advance_is_monotonic_and_clamped() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap().unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();

    store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: None,
            action: Action::Send("first".to_string()),
        })
        .unwrap();
    store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: None,
            action: Action::Send("second".to_string()),
        })
        .unwrap();

    store.delivered(&key, 2).unwrap();
    assert_eq!(store.get(&task.id).unwrap().delivered_seq, 2);
    store.delivered(&key, 1).unwrap();
    assert_eq!(store.get(&task.id).unwrap().delivered_seq, 2);
    store.delivered(&key, 999).unwrap();
    assert_eq!(store.get(&task.id).unwrap().delivered_seq, 2);

    for index in 0..40 {
        store
            .post(&key, &format!("progress {index}"), false, None)
            .unwrap();
    }
    let page = store.messages(&key, 0).unwrap();
    assert_eq!(page.messages.len(), 32);
    assert!(page.more);
    assert_eq!(page.next_seq, 32);
    let tail = store.messages(&key, page.next_seq).unwrap();
    assert!(!tail.messages.is_empty());
    assert!(!tail.more);
    assert!(tail.messages.iter().all(|message| message.seq > 32));
}

#[test]
fn replays_receipts_and_wakes_after_a_crash() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap().unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();

    let posted = store.post(&key, "working", false, Some("r1")).unwrap();
    store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: Some("o1".to_string()),
            action: Action::Send("noted".to_string()),
        })
        .unwrap();
    let leased = store.lease_wakes(10).unwrap();
    assert_eq!(leased.len(), 1);
    let intent = leased[0].clone();
    // Crash: drop the store without settling the leased wake.
    drop(store);

    let reopened = FileStore::open(&dir.state_dir()).unwrap();
    let key = Key {
        id: task.id.clone(),
        epoch: 1,
    };
    let replayed = reopened.post(&key, "working", false, Some("r1")).unwrap();
    assert_eq!(replayed, posted);
    assert_eq!(reopened.get(&task.id).unwrap().messages.len(), 2);

    // The crashed lease is still held, so nothing new is leased yet.
    assert!(reopened.lease_wakes(10).unwrap().is_empty());
    // Uncertain completion returns the intent to the pending queue.
    reopened.settle_wake(&intent, false).unwrap();
    let requeued = reopened.lease_wakes(10).unwrap();
    assert_eq!(requeued.len(), 1);
    assert_eq!(requeued[0], intent);
    reopened.settle_wake(&intent, true).unwrap();
    assert!(reopened.lease_wakes(10).unwrap().is_empty());
}

#[test]
fn finish_snapshot_does_not_nest_receipts() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    store.post(&key, "working", false, Some("p1")).unwrap();
    store.finish(&key, rich_result(), Some("f1")).unwrap();

    let raw = fs::read_to_string(
        dir.state_dir()
            .join("tasks")
            .join(format!("{}.json", task.id)),
    )
    .unwrap();
    let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let receipts = value["receipts"].as_object().unwrap();
    assert!(!receipts.is_empty());
    for (_, receipt) in receipts {
        let snapshot = &receipt["task"];
        if snapshot.is_null() {
            continue;
        }
        assert!(snapshot.is_object());
        // No nested receipts or archived attempts: the record must not
        // double in size with every finish.
        assert_eq!(snapshot["receipts"], serde_json::json!({}));
        for field in ["archived", "messages", "history"] {
            assert_eq!(snapshot[field], serde_json::json!([]));
        }
        assert_eq!(snapshot["state"], "completed");
    }
}

#[test]
fn lease_wakes_persists_only_changed_tasks() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let idle = store.create(new_task("dots", &ws)).unwrap();
    let busy = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&busy.id)).unwrap();
    let key = store.accepted_key("dots", &busy.id).unwrap();
    store.post(&key, "working", false, None).unwrap();
    store
        .owner(OwnerCmd {
            id: busy.id.clone(),
            epoch: None,
            request_id: None,
            action: Action::Send("ping".to_string()),
        })
        .unwrap();

    let idle_path = dir
        .state_dir()
        .join("tasks")
        .join(format!("{}.json", idle.id));
    let before = fs::read(&idle_path).unwrap();
    let intents = store.lease_wakes(10).unwrap();
    assert_eq!(intents.len(), 1);
    assert_eq!(fs::read(&idle_path).unwrap(), before);
}

#[test]
fn wire_view_hides_attempt_internals() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    store.post(&key, "working", false, Some("p1")).unwrap();
    store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: None,
            action: Action::Send("noted".to_string()),
        })
        .unwrap();
    store
        .record(
            &key,
            Reads {
                stamps: vec![Stamp {
                    path: "a.rs".to_string(),
                    source: "file".to_string(),
                    digest: Some("ab".repeat(32)),
                    varied: false,
                }],
                incomplete: false,
            },
        )
        .unwrap();

    let task = store.get(&task.id).unwrap();
    let value = serde_json::to_value(&task).unwrap();
    let map = value.as_object().unwrap();
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "assistant",
            "created_at",
            "epoch",
            "history",
            "id",
            "instructions",
            "kind",
            "needs_reply",
            "open_question_id",
            "result",
            "state",
            "updated_at",
            "workspace",
        ]
    );
}

#[test]
fn updates_replay_after_ignores_delivered_cursor() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    for text in ["first", "second"] {
        store
            .owner(OwnerCmd {
                id: task.id.clone(),
                epoch: None,
                request_id: None,
                action: Action::Send(text.to_string()),
            })
            .unwrap();
    }
    store.delivered(&key, 2).unwrap();
    assert!(store.updates(&key, None).unwrap().is_empty());
    let replayed = store.updates(&key, Some(0)).unwrap();
    assert_eq!(replayed.len(), 2);
    assert_eq!(replayed[0].text, "first");
}

#[test]
fn resume_cap_counts_total_attempts() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    for _ in 0..15 {
        store.claim_for("dots", Some(&task.id)).unwrap();
        let key = store.accepted_key("dots", &task.id).unwrap();
        store.finish(&key, rich_result(), None).unwrap();
        store
            .owner(OwnerCmd {
                id: task.id.clone(),
                epoch: None,
                request_id: None,
                action: Action::Resume("again".to_string()),
            })
            .unwrap();
    }
    assert_eq!(store.get(&task.id).unwrap().archived.len(), 15);
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    store.finish(&key, rich_result(), None).unwrap();
    let err = store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: None,
            action: Action::Resume("one too many".to_string()),
        })
        .unwrap_err();
    assert!(err_text(err).contains("limit_exceeded"));
}

#[test]
fn legacy_write_path_enforces_record_cap() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let huge = NewTask {
        assistant: "dots".to_string(),
        kind: TaskKind::Review,
        workspace: ws,
        instructions: "x".repeat(9 * 1024 * 1024),
    };
    let err = store.create(huge).unwrap_err();
    assert!(err_text(err).contains("limit_exceeded"));
}

#[test]
fn resume_receipt_replays_across_epochs() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    let resume = |text: &str, req: &str| {
        store
            .owner(OwnerCmd {
                id: task.id.clone(),
                epoch: None,
                request_id: Some(req.to_string()),
                action: Action::Resume(text.to_string()),
            })
            .unwrap()
    };
    let run_attempt = || {
        store.claim_for("dots", Some(&task.id)).unwrap();
        let key = store.accepted_key("dots", &task.id).unwrap();
        store.finish(&key, rich_result(), None).unwrap();
    };
    run_attempt();
    let first = resume("take two", "r1");
    assert_eq!(first.epoch, 2);
    run_attempt();
    let second = resume("take three", "r2");
    assert_eq!(second.epoch, 3);
    // Same request id and input as the first resume: replays the recorded
    // receipt even though the attempt moved on.
    let replayed = resume("take two", "r1");
    assert_eq!(replayed, first);
    assert_eq!(store.get(&task.id).unwrap().epoch, 3);
}

#[test]
fn resume_request_id_conflicts_when_targeting_the_next_completed_epoch() {
    let dir = TestDir::new();
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store
        .create(new_task("dots", &dir.workspace("ws")))
        .unwrap();
    let complete = || {
        store.claim_for("dots", Some(&task.id)).unwrap();
        let key = store.accepted_key("dots", &task.id).unwrap();
        store.finish(&key, rich_result(), None).unwrap();
    };
    let resume = |epoch| {
        store.owner(OwnerCmd {
            id: task.id.clone(),
            epoch: Some(epoch),
            request_id: Some("r1".into()),
            action: Action::Resume("again".into()),
        })
    };
    complete();
    let first = resume(1).unwrap();
    complete();
    assert_eq!(resume(1).unwrap(), first);
    assert!(err_text(resume(2).unwrap_err()).contains("conflict"));
}

#[test]
fn listing_resumes_after_a_vanished_cursor_task() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let first = store.create(new_task("dots", &ws)).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let second = store.create(new_task("dots", &ws)).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let third = store.create(new_task("dots", &ws)).unwrap();

    let page = store.assignments("dots", None, 1).unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].task_id, first.id);
    let cursor = page.next_cursor.clone().unwrap();

    fs::remove_file(
        dir.state_dir()
            .join("tasks")
            .join(format!("{}.json", first.id)),
    )
    .unwrap();
    let resumed = store
        .assignments("dots", Some(cursor.as_str()), 10)
        .unwrap();
    assert_eq!(resumed.items.len(), 2);
    assert_eq!(resumed.items[0].task_id, second.id);
    assert_eq!(resumed.items[1].task_id, third.id);

    // An unknown cursor restarts instead of ending silently.
    let restarted = store.assignments("dots", Some("bogus"), 10).unwrap();
    assert_eq!(restarted.items.len(), 2);
}

#[test]
fn explicit_claim_of_waiting_task_is_rejected() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    store.post(&key, "Which target?", true, None).unwrap();

    let err = store.claim_for("dots", Some(&task.id)).unwrap_err();
    assert!(err_text(err).contains("waiting_owner"));
}

#[test]
fn generic_transition_cannot_enter_or_leave_waiting() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();

    let err = store
        .transition(&task.id, TaskState::WaitingOwner, None)
        .unwrap_err();
    assert!(matches!(err, StoreError::InvalidTransition { .. }));

    let key = store.accepted_key("dots", &task.id).unwrap();
    store.post(&key, "Which target?", true, None).unwrap();
    let err = store
        .transition(&task.id, TaskState::Accepted, None)
        .unwrap_err();
    assert!(matches!(err, StoreError::InvalidTransition { .. }));

    let cancelled = store
        .transition(&task.id, TaskState::Cancelled, None)
        .unwrap();
    assert_eq!(cancelled.state, TaskState::Cancelled);
    assert_eq!(cancelled.open_question_id, None);

    let second = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&second.id)).unwrap();
    let second_key = store.accepted_key("dots", &second.id).unwrap();
    store
        .post(&second_key, "Which branch?", true, None)
        .unwrap();
    let failed = store
        .transition(&second.id, TaskState::Failed, None)
        .unwrap();
    assert_eq!(failed.open_question_id, None);
}

#[test]
fn resume_clears_check_runs_after_durable_write() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store
        .record_check_run(
            &task.id,
            CheckReport {
                name: "unit".to_string(),
                outcome: CheckOutcome::Passed,
                detail: None,
            },
        )
        .unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    store.finish(&key, rich_result(), Some("f1")).unwrap();
    let receipt = store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: Some("r1".to_string()),
            action: Action::Resume("again".to_string()),
        })
        .unwrap();
    assert_eq!(receipt.epoch, 2);
    // The resumed record is durable (receipt recorded) and the old
    // check-run baseline is gone.
    assert!(
        store
            .get(&task.id)
            .unwrap()
            .receipts
            .contains_key("owner\0owner:resume\0r1")
    );
    assert!(store.check_runs(&task.id).unwrap().is_empty());
}

#[test]
fn resume_retry_clears_old_checks_after_cleanup_io_error() {
    let dir = TestDir::new();
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store
        .create(new_task("dots", &dir.workspace("ws")))
        .unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    let result = rich_result();
    store
        .record_check_run(&task.id, result.checks[0].clone())
        .unwrap();
    store.finish(&key, result, None).unwrap();
    let resume = || {
        store.owner(OwnerCmd {
            id: task.id.clone(),
            epoch: Some(1),
            request_id: Some("r1".into()),
            action: Action::Resume("again".into()),
        })
    };
    let runs = dir.state_dir().join("check-runs");
    let saved = dir.state_dir().join("saved-runs");
    fs::rename(&runs, &saved).unwrap();
    fs::write(&runs, b"blocked").unwrap();
    assert!(matches!(resume(), Err(StoreError::Io(_))));
    fs::remove_file(&runs).unwrap();
    fs::rename(&saved, &runs).unwrap();
    assert_eq!(resume().unwrap().epoch, 2);
    assert!(store.check_runs(&task.id).unwrap().is_empty());
}

#[test]
fn action_tuple_wire_shape() {
    let send = OwnerCmd {
        id: "t_0".repeat(7),
        epoch: None,
        request_id: None,
        action: Action::Send("hi".to_string()),
    };
    assert_eq!(
        serde_json::to_value(&send).unwrap()["action"],
        serde_json::json!({"send": "hi"})
    );
    let reply = OwnerCmd {
        id: "t_0".repeat(7),
        epoch: Some(3),
        request_id: Some("r".to_string()),
        action: Action::Reply(7, "go".to_string()),
    };
    let value = serde_json::to_value(&reply).unwrap();
    assert_eq!(value["action"], serde_json::json!({"reply": [7, "go"]}));
    let back: OwnerCmd = serde_json::from_value(value).unwrap();
    assert_eq!(back, reply);
    let resume = Action::Resume("again".to_string());
    assert_eq!(
        serde_json::to_value(&resume).unwrap(),
        serde_json::json!({"resume": "again"})
    );
}

#[test]
fn wake_intent_coalesces_to_highest_seq() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    for text in ["one", "two", "three"] {
        store
            .owner(OwnerCmd {
                id: task.id.clone(),
                epoch: None,
                request_id: None,
                action: Action::Send(text.to_string()),
            })
            .unwrap();
    }
    let intents = store.lease_wakes(10).unwrap();
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].seq, 3);
}

#[test]
fn terminal_submit_fits_after_full_admissions() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    for index in 0..254 {
        store
            .post(&key, &format!("progress {index}"), false, None)
            .unwrap();
    }
    // The 255th message may be a question; the reply still fits.
    let question = store.post(&key, "Which target?", true, None).unwrap();
    assert_eq!(store.get(&task.id).unwrap().messages.len(), 255);
    store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: None,
            action: Action::Reply(question.seq, "Linux".to_string()),
        })
        .unwrap();
    // Admissions are full; a progress note rotates an older note out instead
    // of failing, and the terminal submit still fits.
    store.post(&key, "late", false, None).unwrap();
    assert!(store.get(&task.id).unwrap().messages.len() <= 256);
    let completed = store.finish(&key, rich_result(), None).unwrap();
    assert_eq!(completed.state, TaskState::Completed);
}

#[test]
fn finish_digest_ignores_server_owned_fields() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    let completed = store.finish(&key, rich_result(), Some("f1")).unwrap();

    let mut varied = rich_result();
    varied.submitted_at = "2099-01-01T00:00:00Z".to_string();
    varied.checks = vec![CheckReport {
        name: "other".to_string(),
        outcome: CheckOutcome::Failed,
        detail: Some("x".to_string()),
    }];
    varied.delegations = vec![DelegationSummary {
        session_id: "s".to_string(),
        agent: "claude".to_string(),
        turns: vec![],
    }];
    // Same user input, different server-owned fields: identical replay.
    let replayed = store.finish(&key, varied, Some("f1")).unwrap();
    assert_eq!(replayed.id, completed.id);
    assert_eq!(replayed.state, TaskState::Completed);

    let mut changed = rich_result();
    changed.summary = "different".to_string();
    let err = store.finish(&key, changed, Some("f1")).unwrap_err();
    assert!(err_text(err).contains("conflict"));
}

fn owner_send(store: &FileStore, id: &str, text: &str) -> Receipt {
    store
        .owner(OwnerCmd {
            id: id.to_string(),
            epoch: None,
            request_id: None,
            action: Action::Send(text.to_string()),
        })
        .unwrap()
}

#[test]
fn three_owner_notes_collapse_to_one_wake() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    for text in ["one", "two", "three"] {
        owner_send(&store, &task.id, text);
    }
    // Settle every lease as delivered: exactly one wake in total, no
    // repeats for the superseded seqs.
    let mut wakes = 0;
    loop {
        let intents = store.lease_wakes(10).unwrap();
        if intents.is_empty() {
            break;
        }
        assert_eq!(intents.len(), 1, "one intent per attempt");
        wakes += 1;
        for intent in &intents {
            store.settle_wake(intent, true).unwrap();
        }
    }
    assert_eq!(wakes, 1, "three notes must wake exactly once");
}

#[test]
fn failed_wake_delivery_retries_the_leased_seq() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    owner_send(&store, &task.id, "note");
    let intents = store.lease_wakes(10).unwrap();
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].seq, 1);
    store.settle_wake(&intents[0], false).unwrap();
    let retried = store.lease_wakes(10).unwrap();
    assert_eq!(retried.len(), 1);
    assert_eq!(retried[0].seq, 1);
    store.settle_wake(&retried[0], true).unwrap();
    assert!(store.lease_wakes(10).unwrap().is_empty());
}

#[test]
fn waiting_owner_tasks_are_not_leased_until_reply() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    owner_send(&store, &task.id, "background");
    let question = store.post(&key, "Which target?", true, None).unwrap();
    assert_eq!(store.get(&task.id).unwrap().state, TaskState::WaitingOwner);
    // The background note is still queued, but nothing leases while the
    // owner owes an answer.
    assert!(store.lease_wakes(10).unwrap().is_empty());
    let question_id = store
        .get(&task.id)
        .unwrap()
        .open_question_id
        .expect("open question");
    assert_eq!(question_id, question.seq);
    store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: None,
            action: Action::Reply(question_id, "Dot".to_string()),
        })
        .unwrap();
    assert_eq!(store.get(&task.id).unwrap().state, TaskState::Accepted);
    let intents = store.lease_wakes(10).unwrap();
    assert_eq!(intents.len(), 1, "the reply wakes exactly once");
    store.settle_wake(&intents[0], true).unwrap();
    assert!(store.lease_wakes(10).unwrap().is_empty());
}

#[test]
fn assignments_zero_limit_returns_first_item() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    store.create(new_task("dots", &ws)).unwrap();
    store.create(new_task("dots", &ws)).unwrap();
    // A zero limit clamps to one instead of underflowing the cursor math.
    let page = store.assignments("dots", None, 0).unwrap();
    assert_eq!(page.items.len(), 1);
    let capped = store.assignments("dots", None, 9999).unwrap();
    assert!(capped.items.len() <= collab::MAX_LISTING_PAGE);
}

#[test]
fn finish_replay_preserves_epoch_and_messages() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    store.finish(&key, rich_result(), Some("f1")).unwrap();
    // Move to epoch 2, then finish there with a request id.
    store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: None,
            action: Action::Resume("again".to_string()),
        })
        .unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    assert_eq!(key.epoch, 2);
    store.post(&key, "progress", false, None).unwrap();
    let completed = store.finish(&key, rich_result(), Some("f2")).unwrap();
    assert_eq!(completed.epoch, 2);
    // Reopen so the replay reads the snapshot back from disk, not memory.
    drop(store);
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let replayed = store.finish(&key, rich_result(), Some("f2")).unwrap();
    assert_eq!(replayed.epoch, 2);
    assert_eq!(replayed.state, TaskState::Completed);
    // Resume note plus the progress note, restored from the parent.
    assert_eq!(replayed.messages.len(), 2);
    assert!(replayed.messages.iter().all(|m| m.epoch == 2));
}

fn big_result() -> TaskResult {
    let mut result = rich_result();
    result.summary = "x".repeat(16 * 1024);
    result.extras.artifacts = Some(
        (0..32)
            .map(|i| format!("a{i}/{}", "z".repeat(1000)))
            .collect(),
    );
    result.extras.suggested_actions = Some(
        (0..31)
            .map(|i| format!("s{i}{}", "s".repeat(1000)))
            .collect(),
    );
    result.extras.uncertainties = Some(
        (0..32)
            .map(|i| format!("u{i}{}", "y".repeat(2000)))
            .collect(),
    );
    let bytes_without_summary = serde_json::to_vec(&result).unwrap().len() - result.summary.len();
    result.summary = "x".repeat(collab::MAX_SUBMISSION_BYTES - bytes_without_summary);
    assert_eq!(
        serde_json::to_vec(&result).unwrap().len(),
        collab::MAX_SUBMISSION_BYTES
    );
    result
}

#[test]
fn admission_stops_before_cap_and_finish_still_fits() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    // Fill the read map with ~1KiB paths until admission refuses.
    let mut counter = 0u32;
    let refused = loop {
        let batch = Reads {
            stamps: (0..256)
                .map(|_| {
                    counter += 1;
                    Stamp {
                        path: format!("{:0>1024}", counter),
                        source: "file".to_string(),
                        digest: None,
                        varied: false,
                    }
                })
                .collect(),
            incomplete: false,
        };
        match store.record(&key, batch) {
            Ok(()) => {}
            Err(err) => break err,
        }
    };
    let refused_text = err_text(refused);
    assert!(
        refused_text.contains("terminal space reserved"),
        "admission must refuse with the terminal reserve, got {refused_text}"
    );
    // The terminal write still fits: the reserved room covers the result
    // plus its idempotency snapshot (stored because of the request id).
    let completed = store.finish(&key, big_result(), Some("final")).unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let bytes = super::storage_bytes(&store.get(&task.id).unwrap()).unwrap();
    assert!(
        bytes.len() <= collab::MAX_RECORD_BYTES,
        "finished record must fit the cap, got {}",
        bytes.len()
    );
    drop(store);
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let replayed = store.finish(&key, big_result(), Some("final")).unwrap();
    assert_eq!(
        serde_json::to_value(replayed.result).unwrap(),
        serde_json::to_value(Some(big_result())).unwrap()
    );
    assert!(!replayed.read_map.is_empty());
}

#[test]
fn finish_fits_after_escaped_reply_at_admission_limit() {
    let dir = TestDir::new();
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store
        .create(new_task("dots", &dir.workspace("ws")))
        .unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    let question = store.post(&key, "?", true, None).unwrap();
    let reply = |seq, text| OwnerCmd {
        id: task.id.clone(),
        epoch: Some(key.epoch),
        request_id: None,
        action: Action::Reply(seq, text),
    };
    store.owner(reply(question.seq, "yes".into())).unwrap();

    // Repeat a real question/reply pair without hundreds of large disk writes.
    let mut full = store.get(&task.id).unwrap();
    let pair = full.history[full.history.len() - 2..].to_vec();
    while full.messages.len() < collab::MAX_WORK_ADMISSIONS {
        let index = full.messages.len() % 2;
        let mut message = full.messages[index].clone();
        full.seq += 1;
        message.seq = full.seq;
        if index == 1 {
            message.reply_to = Some(full.seq - 1);
            full.wake_pending.push(full.seq);
        }
        full.messages.push(message);
        full.history.push(pair[index].clone());
    }
    full.state = TaskState::WaitingOwner;
    full.open_question_id = Some(full.seq);
    for message in &mut full.messages {
        message.text.clear();
    }
    // Each control byte becomes six bytes in JSON.
    let room = collab::MAX_ADMISSION_BYTES - storage_bytes(&full).unwrap().len();
    let count = full.messages.len();
    for (i, message) in full.messages.iter_mut().enumerate() {
        let len = room / 6 / count + usize::from(i < room / 6 % count);
        assert!(len <= collab::MAX_MESSAGE_BYTES);
        message.text = "\x01".repeat(len);
    }
    assert!(storage_bytes(&full).unwrap().len() <= collab::MAX_ADMISSION_BYTES);
    store.write_task_unlocked(&full).unwrap();
    store
        .owner(reply(full.seq, "\x01".repeat(collab::MAX_MESSAGE_BYTES)))
        .unwrap();

    let mut result = rich_result();
    let mut finding = result.extras.findings.take().unwrap().remove(0);
    finding.evidence = "x".repeat(1750);
    result.extras.findings = Some(vec![finding; collab::MAX_FINDINGS]);
    let used = serde_json::to_vec(&result).unwrap().len();
    result
        .summary
        .push_str(&"x".repeat(collab::MAX_SUBMISSION_BYTES - used));
    let completed = store.finish(&key, result.clone(), Some("final")).unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let replay = store.finish(&key, result, Some("final")).unwrap();
    assert_eq!(replay.messages, completed.messages);
    assert_eq!(
        serde_json::to_value(replay.history).unwrap(),
        serde_json::to_value(completed.history).unwrap()
    );
}

#[test]
fn owner_reply_is_not_blocked_by_the_admission_reserve() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    let question = store.post(&key, "Continue?", true, None).unwrap();
    let mut counter = 0u32;
    loop {
        let batch = Reads {
            stamps: (0..256)
                .map(|_| {
                    counter += 1;
                    Stamp {
                        path: format!("{:0>1024}", counter),
                        source: "file".to_string(),
                        digest: None,
                        varied: false,
                    }
                })
                .collect(),
            incomplete: false,
        };
        if store.record(&key, batch).is_err() {
            break;
        }
    }
    assert_eq!(store.get(&task.id).unwrap().state, TaskState::WaitingOwner);
    let receipt = store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: Some(key.epoch),
            request_id: Some("near-cap-reply".to_string()),
            action: Action::Reply(question.seq, "yes".to_string()),
        })
        .unwrap();
    assert_eq!(receipt.state, TaskState::Accepted);
    assert_eq!(store.get(&task.id).unwrap().open_question_id, None);
}

#[test]
fn cancel_and_fail_land_on_oversize_legacy_record() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    for to in [TaskState::Cancelled, TaskState::Failed] {
        let task = store.create(new_task("dots", &ws)).unwrap();
        store.claim_for("dots", Some(&task.id)).unwrap();
        // Inflate past the cap and mark the record legacy v1: the read
        // path still parses it, but every gated write refuses it.
        let path = dir
            .state_dir()
            .join("tasks")
            .join(format!("{}.json", task.id));
        let mut value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        value["instructions"] = serde_json::json!("x".repeat(9 * 1024 * 1024));
        value["schema_version"] = serde_json::json!(1);
        std::fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        let stored = super::storage_bytes(&store.get(&task.id).unwrap()).unwrap();
        assert!(stored.len() > collab::MAX_RECORD_BYTES);
        let landed = store.transition(&task.id, to, None).unwrap();
        assert_eq!(landed.state, to);
    }
}

#[test]
fn task_wire_view_carries_collab_fields() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    store.post(&key, "Which target?", true, None).unwrap();
    let view: serde_json::Value = serde_json::to_value(store.get(&task.id).unwrap()).unwrap();
    assert_eq!(view["epoch"], serde_json::json!(1));
    assert_eq!(view["needs_reply"], serde_json::json!(true));
    assert!(
        view.get("open_question_id").is_some(),
        "open_question_id must be present"
    );
    assert!(view["open_question_id"].is_u64());
}

#[test]
fn wake_lease_expires_after_the_clock_steps_backward() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    owner_send(&store, &task.id, "note");
    let intents = store.lease_wakes(10).unwrap();
    assert_eq!(intents.len(), 1);
    // The lease was stamped while the clock ran a day ahead; the clock has
    // since stepped back. The dispatcher died without settling.
    let mut stored = store.get(&task.id).unwrap();
    for leased in &mut stored.wake_leased {
        leased.at += 86_400;
    }
    {
        let _guard = store.acquire_lock().unwrap();
        store.write_task_unlocked(&stored).unwrap();
    }
    let retried = store.lease_wakes(10).unwrap();
    assert_eq!(
        retried.len(),
        1,
        "a future-stamped lease must not strand the wake"
    );
    assert_eq!(retried[0].seq, 1);
}

#[test]
fn oversize_legacy_record_does_not_block_wake_leasing_or_settling() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let big = store.create(new_task("dots", &ws)).unwrap();
    let small = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&big.id)).unwrap();
    store.claim_for("dots", Some(&small.id)).unwrap();
    owner_send(&store, &big.id, "note");
    owner_send(&store, &small.id, "note");
    // Inflate one record past the cap (legacy): queue maintenance on it
    // must not fail leasing for the other task.
    let path = dir
        .state_dir()
        .join("tasks")
        .join(format!("{}.json", big.id));
    let mut value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    value["instructions"] = serde_json::json!("x".repeat(9 * 1024 * 1024));
    std::fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

    let intents = store.lease_wakes(10).unwrap();
    assert_eq!(intents.len(), 2);
    for intent in &intents {
        store.settle_wake(intent, true).unwrap();
    }
    assert!(store.get(&big.id).unwrap().wake_leased.is_empty());
    assert!(store.get(&small.id).unwrap().wake_leased.is_empty());
}

#[test]
fn owner_receipt_from_earlier_epoch_conflicts_for_current_epoch_send() {
    let dir = TestDir::new();
    let ws = dir.workspace("ws");
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store.create(new_task("dots", &ws)).unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    let first = store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: Some(1),
            request_id: Some("o1".to_string()),
            action: Action::Send("noted".to_string()),
        })
        .unwrap();
    store.finish(&key, rich_result(), None).unwrap();
    store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: None,
            request_id: None,
            action: Action::Resume("again".to_string()),
        })
        .unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();

    // Explicitly targeting epoch 2 with epoch 1's request id is reuse,
    // not a retry: it must not silently drop the message.
    let err = store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: Some(2),
            request_id: Some("o1".to_string()),
            action: Action::Send("noted".to_string()),
        })
        .unwrap_err();
    assert!(err_text(err).contains("conflict"));
    // A genuine retry of the epoch-1 request still replays its receipt.
    let replayed = store
        .owner(OwnerCmd {
            id: task.id.clone(),
            epoch: Some(1),
            request_id: Some("o1".to_string()),
            action: Action::Send("noted".to_string()),
        })
        .unwrap();
    assert_eq!(replayed, first);
}

#[test]
fn one_new_read_path_fits_even_if_the_batch_samples_it_twice() {
    let dir = TestDir::new();
    let store = FileStore::open(&dir.state_dir()).unwrap();
    let task = store
        .create(new_task("dots", &dir.workspace("ws")))
        .unwrap();
    store.claim_for("dots", Some(&task.id)).unwrap();
    let key = store.accepted_key("dots", &task.id).unwrap();
    let stamp = |path: String, digest| Stamp {
        path,
        source: "file".to_string(),
        digest,
        varied: false,
    };
    store
        .record(
            &key,
            Reads {
                stamps: (0..collab::MAX_PATHS_PER_ATTEMPT - 1)
                    .map(|n| stamp(format!("existing-{n}.txt"), None))
                    .collect(),
                incomplete: false,
            },
        )
        .unwrap();

    let updated = "a".repeat(64);
    store
        .record(
            &key,
            Reads {
                stamps: vec![
                    stamp("new.txt".to_string(), None),
                    stamp("new.txt".to_string(), Some(updated.clone())),
                ],
                incomplete: false,
            },
        )
        .expect("only one new path uses the final slot");
    let reads = store.reads(&key).unwrap();
    assert_eq!(reads.stamps.len(), collab::MAX_PATHS_PER_ATTEMPT);
    let last = reads
        .stamps
        .iter()
        .find(|stamp| stamp.path == "new.txt")
        .unwrap();
    assert_eq!(last.digest.as_deref(), Some(updated.as_str()));
    assert!(last.varied);
    let overflow = store.record(
        &key,
        Reads {
            stamps: vec![stamp("extra.txt".to_string(), None)],
            incomplete: false,
        },
    );
    assert!(err_text(overflow.unwrap_err()).contains("too many read paths"));
    assert_eq!(store.reads(&key).unwrap(), reads);
}
