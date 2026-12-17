//! Environment allowlist: only `env_pass` names leak in (item 9).
//!
//! Pinned contract: the child environment is cleared except `PATH`, `HOME`,
//! `USER`, `LANG`, `LC_ALL`, `TMPDIR` and the enabled `--env` names.

mod common;

use common::{env_script, fresh_paths, open_delegations, wait_turn, write_script};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::TurnState;

/// A variable set in our own environment but missing from `env_pass` is
/// invisible to the agent; an allowed one (and `PATH`) is visible.
#[test]
fn env_pass_gates_visibility() {
    unsafe { std::env::set_var("SCV_CALL_TEST_SECRET_XY", "must-not-leak") }; // single test in this binary
    unsafe { std::env::set_var("SCV_CALL_TEST_VISIBLE_XY", "hello-agent") }; // single test in this binary

    let paths = fresh_paths("env");
    let script = write_script(&paths, "fake-env.sh", &env_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);

    let record = d
        .start(
            "task-env",
            &paths.workspace,
            AgentKind::Claude,
            None,
            // The app layer adds the base allowlist (PATH, HOME, ...); the runner
            // passes exactly the names it is given.
            &["SCV_CALL_TEST_VISIBLE_XY".to_owned(), "PATH".to_owned()],
            "go",
        )
        .expect("start turn");
    wait_turn(&d, "task-env", &record.id, TurnState::Completed);

    let env = std::fs::read_to_string(paths.base.join("env.txt")).expect("read env log");
    assert!(
        !env.lines()
            .any(|line| line.starts_with("SCV_CALL_TEST_SECRET_XY=")),
        "unlisted variable leaked: {env}"
    );
    assert!(
        env.lines()
            .any(|line| line == "SCV_CALL_TEST_VISIBLE_XY=hello-agent"),
        "listed variable missing: {env}"
    );
    assert!(
        env.lines().any(|line| line.starts_with("PATH=")),
        "listed PATH missing: {env}"
    );

    unsafe { std::env::remove_var("SCV_CALL_TEST_SECRET_XY") };
    unsafe { std::env::remove_var("SCV_CALL_TEST_VISIBLE_XY") };
}
