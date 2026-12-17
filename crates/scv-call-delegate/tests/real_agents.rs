//! Live verification tests against real local `claude` and `codex` CLIs.
//!
//! Opt-in only:
//! ```sh
//! SCV_CALL_REAL_AGENT_TESTS=1 cargo test -p scv-call-delegate --test real_agents -- --ignored --nocapture
//! ```

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::{Delegations, ReadResult, TurnState};

const TURN_TIMEOUT: Duration = Duration::from_secs(120);

struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("git stdout utf8")
}

fn init_workspace(workspace: &Path) {
    run_git(workspace, &["init", "--quiet"]);
    run_git(workspace, &["config", "user.name", "scv-call-test"]);
    run_git(
        workspace,
        &["config", "user.email", "scv-call@example.test"],
    );
    std::fs::write(workspace.join("README.md"), "hello\n").expect("write README.md");
    run_git(workspace, &["add", "README.md"]);
    run_git(workspace, &["commit", "--quiet", "-m", "initial"]);
}

fn wait_for_turn_finish(d: &Delegations, task: &str, session: &str) -> ReadResult {
    let start = Instant::now();
    loop {
        let res = d.read(task, session, None).expect("read turn");
        if !matches!(res.state, TurnState::Running | TurnState::Cancelling) {
            return res;
        }
        if start.elapsed() > TURN_TIMEOUT {
            panic!(
                "real agent turn timed out after {}s (state={:?}, events={:?})",
                TURN_TIMEOUT.as_secs(),
                res.state,
                res.events
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn short_id(s: &str) -> &str {
    s.get(..8).unwrap_or(s)
}

fn run_real_agent(kind: AgentKind, tag: &str) {
    if std::env::var("SCV_CALL_REAL_AGENT_TESTS").as_deref() != Ok("1") {
        return;
    }

    let paths = common::fresh_paths(tag);
    let _cleanup = Cleanup(paths.base.clone());
    init_workspace(&paths.workspace);

    let delegations = Delegations::open(&paths.state).expect("open delegations");
    let env_pass: Vec<String> = scv_call_core::BASE_ENV_PASS
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let task_id = format!("t_{tag}_01");

    let started = delegations
        .start(
            &task_id,
            &paths.workspace,
            kind,
            None,
            &env_pass,
            "Reply with exactly the word ok. Do not edit files or run tools.",
        )
        .expect("start turn 1");

    let turn1 = wait_for_turn_finish(&delegations, &task_id, &started.id);
    let rec1 = common::session_record(&delegations, &task_id);
    let native_short = rec1.native_id.as_deref().map(short_id).unwrap_or("<none>");
    eprintln!(
        "[{tag}] turn 1: session={} native={} state={:?} final={:?} turns={:?}",
        short_id(&started.id),
        native_short,
        turn1.state,
        turn1.final_message,
        rec1.turns
    );
    assert_eq!(
        turn1.state,
        TurnState::Completed,
        "[{tag}] turn 1 did not complete; turns={:?}, events={:?}",
        rec1.turns,
        turn1.events
    );
    let msg1 = turn1
        .final_message
        .as_deref()
        .expect("turn 1 final_message");
    assert!(
        msg1.to_ascii_lowercase().contains("ok"),
        "[{tag}] turn 1 final_message missing 'ok': {msg1:?}"
    );
    assert!(
        rec1.native_id.is_some(),
        "[{tag}] turn 1 did not capture native_id"
    );

    delegations
        .send(
            &task_id,
            &started.id,
            &paths.workspace,
            &env_pass,
            "Reply with exactly the word again.",
        )
        .expect("send turn 2");

    let turn2 = wait_for_turn_finish(&delegations, &task_id, &started.id);
    let rec2 = common::session_record(&delegations, &task_id);
    eprintln!(
        "[{tag}] turn 2: session={} native={} state={:?} final={:?} turns={:?}",
        short_id(&started.id),
        rec2.native_id.as_deref().map(short_id).unwrap_or("<none>"),
        turn2.state,
        turn2.final_message,
        rec2.turns
    );
    assert_eq!(
        turn2.state,
        TurnState::Completed,
        "[{tag}] turn 2 did not complete; turns={:?}, events={:?}",
        rec2.turns,
        turn2.events
    );
    let msg2 = turn2
        .final_message
        .as_deref()
        .expect("turn 2 final_message");
    assert!(
        msg2.to_ascii_lowercase().contains("again"),
        "[{tag}] turn 2 final_message missing 'again': {msg2:?}"
    );
    assert_eq!(rec2.turns.len(), 2);

    let status = run_git(&paths.workspace, &["status", "--porcelain"]);
    assert!(
        status.trim().is_empty(),
        "[{tag}] workspace was modified: {status:?}"
    );
}

#[test]
#[ignore]
fn real_claude_two_turn_resume() {
    run_real_agent(AgentKind::Claude, "real_claude");
}

#[test]
#[ignore]
fn real_codex_two_turn_resume() {
    run_real_agent(AgentKind::Codex, "real_codex");
}
