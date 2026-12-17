//! Regression test for the issue #46 bug hunt: `scv-call task status`
//! printed state-history notes raw.

mod common;

use std::process::Command;
use std::sync::Arc;

use common::{TempDir, git_init_with_commit};
use scv_call_app::App;
use scv_call_core::{FileStore, NewTask, TaskKind, TaskState, WakeMode};

/// History notes hold wake failure reasons and workspace errors, which can
/// carry file names an assistant chose. The human `task status` listing
/// printed them unescaped, so a note could drive the owner's terminal
/// (title, clear screen) while every other remote text goes through
/// `printable`.
#[tokio::test]
async fn human_task_status_escapes_history_notes() {
    let tmp = TempDir::new("status-notes");
    let state_dir = tmp.path().join("state");
    let workspace = tmp.path().join("ws");
    git_init_with_commit(&workspace);
    let store = Arc::new(FileStore::open(&state_dir).unwrap());
    store.register_assistant("dots", WakeMode::Poll).unwrap();
    let app = App::new(Arc::clone(&store));
    let (task, _) = app
        .create_task(NewTask {
            assistant: "dots".into(),
            kind: TaskKind::Review,
            workspace,
            instructions: "inspect".into(),
        })
        .await
        .unwrap();
    store
        .transition(
            &task.id,
            TaskState::WakeFailed,
            Some("bad \u{1b}]0;pwned\u{7} name \u{1b}[2J\u{202e}end".to_string()),
        )
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["task", "status", &task.id])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        !stdout.contains('\u{1b}') && !stdout.contains('\u{7}') && !stdout.contains('\u{202e}'),
        "raw control characters in task status output: {stdout:?}"
    );
    assert!(
        stdout.contains("bad \\u{1b}]0;pwned\\u{7} name"),
        "{stdout}"
    );
}
