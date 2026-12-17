mod common;

use std::process::Command;

use common::{TempDir, git_init_with_commit};
use scv_call_core::{FileStore, NewTask, TaskKind, TaskState, WakeMode};

#[test]
fn close_keeps_ordinary_edit_with_session_like_first_sentence() {
    let tmp = TempDir::new("ordinary-edit");
    let state = tmp.path().join("state");
    let workspace = tmp.path().join("work");
    git_init_with_commit(&workspace);
    let store = FileStore::open(&state).unwrap();
    store.register_assistant("dots", WakeMode::Poll).unwrap();
    let task = store
        .create(NewTask {
            assistant: "dots".into(),
            kind: TaskKind::Edit,
            workspace,
            instructions: "Free session opened by the owner. This task only updates the README."
                .into(),
        })
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(&state)
        .args(["session", "close", &task.id])
        .output()
        .unwrap();
    assert_eq!(store.get(&task.id).unwrap().state, TaskState::Created);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("not a free session"), "{error}");
}

#[test]
fn close_accepts_session_header_with_and_without_note() {
    let tmp = TempDir::new("session-headers");
    let state = tmp.path().join("state");
    let workspace = tmp.path().join("work");
    git_init_with_commit(&workspace);
    let store = FileStore::open(&state).unwrap();
    store.register_assistant("dots", WakeMode::Poll).unwrap();

    for tool in ["scv-call"] {
        for note in ["", "\n\nOwner note: Use a temporary workspace."] {
            let task = store
                .create(NewTask {
                    assistant: "dots".into(),
                    kind: TaskKind::Edit,
                    workspace: workspace.clone(),
                    instructions: format!(
                        "Free session opened by the owner. There is no fixed instruction: work on this workspace as the owner directs you in your own chat, using the {tool} tools (read, search, edit, run_command, background processes). Post short progress notes with post_message. Keep the task open between requests; call submit_result only when the owner says the session is finished.{note}"
                    ),
                })
                .unwrap();
            let output = Command::new(env!("CARGO_BIN_EXE_scv-call"))
                .arg("--state-dir")
                .arg(&state)
                .args(["session", "close", &task.id])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{tool}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(store.get(&task.id).unwrap().state, TaskState::Cancelled);
        }
    }
}
