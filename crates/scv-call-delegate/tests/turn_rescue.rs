//! Restart and external-cancellation rescue.
//!
//! #1: a restart must TERM/KILL a still-matching orphan group before
//! marking its turns `Lost`, so dead servers cannot leak workspace
//! writers. #2: `wait_child` must observe an externally decided
//! cancellation (disk `Lost` or the task marker) and stop the child
//! itself instead of waiting out its natural life.

mod common;

use std::time::{Duration, Instant};

use common::{
    PATIENT, STEP, fresh_paths, open_delegations, pid_alive, session_record, sleep_script,
    start_turn, wait_pid_gone, write_script,
};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::{Delegations, TurnState, cancel_task_turns};

/// Pid from a `<name>` file written by the fake script, waiting for it.
fn wait_file_pid(path: &std::path::Path) -> i32 {
    let start = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            return pid;
        }
        if start.elapsed() > PATIENT {
            panic!("pid file {} never appeared", path.display());
        }
        std::thread::sleep(STEP);
    }
}

fn session_file(paths: &common::Paths, task: &str, session: &str) -> std::path::PathBuf {
    paths
        .state
        .join("delegations")
        .join(task)
        .join(format!("{session}.json"))
}

/// Read the raw disk record for assertions and surgery.
fn disk_record(path: &std::path::Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).expect("read disk record"))
        .expect("parse disk record")
}

fn write_disk_record(path: &std::path::Path, record: &serde_json::Value) {
    std::fs::write(path, serde_json::to_vec_pretty(record).expect("serialize"))
        .expect("rewrite disk record");
}

/// Helper invoked in a child process by
/// `restart_kills_orphaned_group_and_marks_lost`: it starts a sleep turn
/// (a detached process group, like a real agent child) and then parks
/// until SIGKILLed, simulating a dead server. The agent group survives.
#[test]
#[ignore]
fn orphan_owner_helper() {
    let Ok(state) = std::env::var("SCV_CALL_TEST_STATE") else {
        return;
    };
    let workspace = std::path::PathBuf::from(std::env::var("SCV_CALL_TEST_WORKSPACE").unwrap());
    let script = std::path::PathBuf::from(std::env::var("SCV_CALL_TEST_SCRIPT").unwrap());
    let task = std::env::var("SCV_CALL_TEST_TASK").unwrap();
    let d = scv_call_delegate::runner::Delegations::open(std::path::Path::new(&state))
        .expect("open delegations")
        .with_program_override(
            AgentKind::Claude,
            vec!["sh".to_owned(), script.to_string_lossy().into_owned()],
        );
    let record = d
        .start(&task, &workspace, AgentKind::Claude, None, &[], "go")
        .expect("start turn");
    std::fs::write(std::path::Path::new(&state).join("owner.ready"), &record.id)
        .expect("write owner.ready");
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// Wait until the latest turn of `session` is no longer active.
fn wait_terminal(d: &Delegations, task: &str, session: &str) -> TurnState {
    let start = Instant::now();
    loop {
        let result = d.read(task, session, None).expect("read turn");
        if !matches!(result.state, TurnState::Running | TurnState::Cancelling) {
            return result.state;
        }
        if start.elapsed() > PATIENT {
            panic!("turn did not stop in time (still {:?})", result.state);
        }
        std::thread::sleep(STEP);
    }
}

/// #1: a restart terminates a still-matching orphan group, then marks the
/// turn `Lost`. The owner runs in a child process that is SIGKILLed, so no
/// owner thread can race the reopen.
#[test]
fn restart_kills_orphaned_group_and_marks_lost() {
    let paths = fresh_paths("orphan");
    let script = write_script(&paths, "fake-sleep.sh", &sleep_script());
    let task = "task-orphan";
    let exe = std::env::current_exe().expect("current test exe");
    let mut owner = std::process::Command::new(exe)
        .args(["--exact", "orphan_owner_helper", "--ignored", "--nocapture"])
        .env("SCV_CALL_TEST_STATE", &paths.state)
        .env("SCV_CALL_TEST_WORKSPACE", &paths.workspace)
        .env("SCV_CALL_TEST_SCRIPT", &script)
        .env("SCV_CALL_TEST_TASK", task)
        .spawn()
        .expect("spawn owner process");

    let start = Instant::now();
    let child: i32 = loop {
        if paths.state.join("owner.ready").exists()
            && let Ok(text) = std::fs::read_to_string(paths.base.join("child.pid"))
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            break pid;
        }
        assert!(start.elapsed() < PATIENT, "owner did not start sleeping");
        std::thread::sleep(STEP);
    };
    assert!(pid_alive(child), "background sleep runs before kill");

    // Simulate the dead server: SIGKILL the owner. Its thread dies with
    // the process; the detached agent group survives as an orphan.
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(owner.id() as i32),
        nix::sys::signal::Signal::SIGKILL,
    )
    .expect("kill owner");
    let _ = owner.wait().expect("wait owner");
    assert!(pid_alive(child), "agent group outlives its dead owner");

    // "Restart": a fresh handle must kill the group, then mark Lost.
    let reopened = open_delegations(&paths, AgentKind::Claude, &script);
    wait_pid_gone(child, "orphaned background sleep");
    let stored = session_record(&reopened, task);
    assert_eq!(stored.turns.len(), 1);
    assert_eq!(stored.turns[0].state, TurnState::Lost);
}

/// #2, part one: a group that cannot be verified is marked `Lost` without
/// any signal. The disk reason proves the no-signal path was taken.
#[test]
fn unverifiable_group_is_marked_lost_without_signals() {
    let paths = fresh_paths("lost-no-signal");
    let script = write_script(&paths, "fake-sleep.sh", &sleep_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);
    let record = start_turn(&d, "task-lost", &paths.workspace, AgentKind::Claude, "go");
    let session = record.id.clone();
    let child: i32 = wait_file_pid(&paths.base.join("child.pid"));
    assert!(pid_alive(child));

    // Break verification: the on-disk pgid matches no live group.
    let path = session_file(&paths, "task-lost", &session);
    let mut disk = disk_record(&path);
    disk["turns"][0]["pgid"] = serde_json::json!(4_000_000_000u64);
    disk["turns"][0]["pgid_start_time"] = serde_json::json!(1u64);
    write_disk_record(&path, &disk);

    let outcome = cancel_task_turns(&paths.state, "task-lost").expect("cancel task turns");
    assert_eq!(outcome.unverified, 1);
    assert_eq!(outcome.stopped, 0);
    let stored = session_record(&d, "task-lost");
    assert_eq!(stored.turns[0].state, TurnState::Lost);
    assert!(
        stored.turns[0]
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("could not be verified")),
        "Lost without verification, got {:?}",
        stored.turns[0].reason
    );
    // The owner still driving the turn rescues it (see below); either way
    // nothing may be left running.
    wait_pid_gone(child, "background sleep");
}

/// #2, part two: the owner driving the turn observes the external `Lost`
/// and stops the child itself within seconds, not after its natural life.
#[test]
fn owner_rescues_externally_lost_turn() {
    let paths = fresh_paths("lost-rescue");
    let script = write_script(&paths, "fake-sleep.sh", &sleep_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);
    let record = start_turn(&d, "task-rescue", &paths.workspace, AgentKind::Claude, "go");
    let session = record.id.clone();
    let child: i32 = wait_file_pid(&paths.base.join("child.pid"));
    assert!(pid_alive(child));

    // External decision without any signal: disk says Lost, task marker
    // absent, owner control flag unset.
    let path = session_file(&paths, "task-rescue", &session);
    let mut disk = disk_record(&path);
    disk["turns"][0]["state"] = serde_json::json!("lost");
    write_disk_record(&path, &disk);

    // The sleep would run 120 s; the rescue must end the turn promptly.
    let start = Instant::now();
    let end = wait_terminal(&d, "task-rescue", &session);
    let took = start.elapsed();
    assert!(
        took < Duration::from_secs(30),
        "owner must not wait out the child: took {took:?}"
    );
    assert!(
        matches!(end, TurnState::Cancelled | TurnState::Lost),
        "rescued turn ends stopped, got {end:?}"
    );
    wait_pid_gone(child, "background sleep");
    assert!(
        !d.any_running("task-rescue"),
        "nothing may still run after rescue"
    );
}
