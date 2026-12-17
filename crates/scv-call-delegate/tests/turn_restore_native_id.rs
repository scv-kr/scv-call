//! Stored session metadata follows the same native-ID validation as streams.

mod common;

use common::fresh_paths;
use scv_call_delegate::{
    adapter::AgentKind,
    runner::{Delegations, SessionRecord, TurnRecord, TurnState},
};

#[test]
fn restore_drops_invalid_native_id_and_preserves_valid_sessions() {
    let paths = fresh_paths("restore-native-id");
    let dir = paths.state.join("delegations/task-fixture");
    std::fs::create_dir_all(&dir).unwrap();
    let cases = [
        ("invalid", "invalid session id", None),
        ("valid", "session-42", Some("session-42")),
    ];
    for (session, id, _) in cases {
        let fixture = SessionRecord {
            id: session.into(),
            task_id: "task-fixture".into(),
            agent: AgentKind::Claude,
            model: None,
            native_id: Some(id.into()),
            turns: vec![TurnRecord {
                index: 1,
                state: TurnState::Completed,
                reason: None,
                started_at: "2026-12-16T00:00:00Z".into(),
                finished_at: Some("2026-12-16T00:00:01Z".into()),
                pgid: None,
                pgid_start_time: None,
            }],
        };
        std::fs::write(
            dir.join(format!("{session}.json")),
            serde_json::to_vec(&fixture).unwrap(),
        )
        .unwrap();
    }

    // No native agent runs: this checks the restored records and the repair.
    for _ in 0..2 {
        let delegations = Delegations::open(&paths.state).unwrap();
        let records = delegations.sessions("task-fixture").unwrap();
        assert_eq!(records.len(), cases.len());
        for (id, _, expected) in cases {
            let restored = records.iter().find(|record| record.id == id).unwrap();
            assert_eq!(restored.native_id.as_deref(), expected);
            assert_eq!(restored.turns.len(), 1);
            assert_eq!(restored.turns[0].state, TurnState::Completed);

            let disk = std::fs::read(dir.join(format!("{id}.json"))).unwrap();
            let disk: SessionRecord = serde_json::from_slice(&disk).unwrap();
            assert_eq!(disk.native_id.as_deref(), expected);
            assert_eq!(disk.turns[0].state, TurnState::Completed);
        }
    }
    std::fs::remove_dir_all(paths.base).unwrap();
}
