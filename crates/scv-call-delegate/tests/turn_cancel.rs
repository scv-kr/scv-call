//! Cancel mid-turn: `Cancelled` plus whole process-group cleanup (item 5).
//!
//! Pinned contract: cancel sends SIGTERM to the group, then SIGKILL after
//! 5 s, and leftover group processes are killed after the turn.

mod common;

use std::time::{Duration, Instant};

use common::{
    PATIENT, STEP, fresh_paths, open_delegations, pid_alive, session_record, sleep_script,
    start_turn, wait_pid_gone, wait_turn, write_script,
};
use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::{TurnState, cancel_task_turns};

/// While the fake agent sleeps, `cancel` stops the turn and the process
/// group — including the background `sleep` the script spawned, proven gone
/// through its pid file.
#[test]
fn cancel_kills_process_group_and_marks_cancelled() {
    let paths = fresh_paths("cancel");
    let script = write_script(&paths, "fake-sleep.sh", &sleep_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);

    let record = start_turn(&d, "task-cancel", &paths.workspace, AgentKind::Claude, "go");
    let session = record.id.clone();

    // Wait until the script is really sleeping (background child pid filed).
    let start = Instant::now();
    let child: i32 = loop {
        if let Ok(text) = std::fs::read_to_string(paths.base.join("child.pid"))
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            break pid;
        }
        if start.elapsed() > PATIENT {
            panic!("fake agent did not start sleeping in time");
        }
        std::thread::sleep(STEP);
    };
    assert!(pid_alive(child), "background sleep runs before cancel");

    let state = d.cancel("task-cancel", &session).expect("cancel turn");
    assert!(
        matches!(state, TurnState::Cancelling | TurnState::Cancelled),
        "cancel reports stopping at once: {state:?}"
    );

    wait_turn(&d, "task-cancel", &session, TurnState::Cancelled);
    wait_pid_gone(child, "background sleep");

    let stored = session_record(&d, "task-cancel");
    assert_eq!(stored.turns[0].state, TurnState::Cancelled);
    assert!(!d.any_running("task-cancel"));
}

#[test]
fn cancel_task_turns_stops_turn_spawned_by_live_delegations() {
    let paths = fresh_paths("cancel-external");
    let script = write_script(&paths, "fake-sleep.sh", &sleep_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);

    let record = start_turn(
        &d,
        "task-external",
        &paths.workspace,
        AgentKind::Claude,
        "go",
    );
    let session = record.id.clone();
    assert!(
        record.turns[0].pgid.is_some(),
        "pgid is persisted at turn start"
    );
    #[cfg(target_os = "linux")]
    assert!(
        record.turns[0].pgid_start_time.is_some(),
        "process start time is persisted at turn start"
    );

    let start = Instant::now();
    let child: i32 = loop {
        if let Ok(text) = std::fs::read_to_string(paths.base.join("child.pid"))
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            break pid;
        }
        if start.elapsed() > PATIENT {
            panic!("fake agent did not start sleeping in time");
        }
        std::thread::sleep(STEP);
    };
    assert!(pid_alive(child), "background sleep runs before cancel");

    let outcome = cancel_task_turns(&paths.state, "task-external").expect("cancel task turns");
    assert_eq!(outcome.stopped, 1, "one running turn was stopped");
    assert_eq!(outcome.unverified, 0, "verified stop is not unverified");
    wait_pid_gone(child, "background sleep");
    wait_turn(&d, "task-external", &session, TurnState::Cancelled);

    let read = d
        .read("task-external", &session, None)
        .expect("read after external cancel");
    assert_eq!(read.state, TurnState::Cancelled);
    let stored = session_record(&d, "task-external");
    assert_eq!(stored.turns[0].state, TurnState::Cancelled);
    assert!(!d.any_running("task-external"));
}

#[cfg(target_os = "linux")]
#[test]
fn cancel_task_turns_marks_unverifiable_pgid_lost_without_signal() {
    use std::os::unix::process::CommandExt as _;
    use std::process::Command;

    use scv_call_delegate::runner::{SessionRecord, TurnRecord};

    let paths = fresh_paths("cancel-stale");
    let mut sleeper = Command::new("/bin/sleep")
        .arg("120")
        .process_group(0)
        .spawn()
        .expect("spawn unrelated sleeper");
    let pgid = sleeper.id();
    assert!(pid_alive(pgid as i32));

    let task = "task-stale";
    let session = "session-stale";
    let record = SessionRecord {
        id: session.to_string(),
        task_id: task.to_string(),
        agent: AgentKind::Claude,
        model: None,
        native_id: None,
        turns: vec![TurnRecord {
            index: 0,
            state: TurnState::Running,
            reason: None,
            started_at: "2026-12-15T00:00:00.000000000Z".into(),
            finished_at: None,
            pgid: Some(pgid),
            pgid_start_time: Some(u64::MAX),
        }],
    };
    let task_dir = paths.state.join("delegations").join(task);
    std::fs::create_dir_all(&task_dir).expect("create task dir");
    let path = task_dir.join(format!("{session}.json"));
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&record).expect("serialize"),
    )
    .expect("write");

    let outcome = cancel_task_turns(&paths.state, task).expect("cancel task turns");
    assert_eq!(
        outcome.stopped, 0,
        "unverified process is not counted as stopped"
    );
    assert_eq!(outcome.unverified, 1, "unverifiable turn is reported");
    assert!(pid_alive(pgid as i32), "unrelated process is not signalled");
    let stored: SessionRecord =
        serde_json::from_slice(&std::fs::read(&path).expect("read record")).expect("parse record");
    assert_eq!(stored.turns[0].state, TurnState::Lost);

    let _ = sleeper.kill();
    let _ = sleeper.wait();
}

/// A running turn with no recorded process group can never be verified, so
/// cancelling it reports `unverified` instead of `stopped`.
#[test]
fn cancel_task_turns_counts_pgid_less_turn_as_unverified() {
    use scv_call_delegate::runner::{SessionRecord, TurnRecord};

    let paths = fresh_paths("cancel-nopgid");
    let task = "task-nopgid";
    let session = "session-nopgid";
    let record = SessionRecord {
        id: session.to_string(),
        task_id: task.to_string(),
        agent: AgentKind::Claude,
        model: None,
        native_id: None,
        turns: vec![TurnRecord {
            index: 0,
            state: TurnState::Running,
            reason: None,
            started_at: "2026-12-15T00:00:00.000000000Z".into(),
            finished_at: None,
            pgid: None,
            pgid_start_time: None,
        }],
    };
    let task_dir = paths.state.join("delegations").join(task);
    std::fs::create_dir_all(&task_dir).expect("create task dir");
    let path = task_dir.join(format!("{session}.json"));
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&record).expect("serialize"),
    )
    .expect("write");

    let outcome = cancel_task_turns(&paths.state, task).expect("cancel task turns");
    assert_eq!(outcome.stopped, 0);
    assert_eq!(outcome.unverified, 1);
    let stored: SessionRecord =
        serde_json::from_slice(&std::fs::read(&path).expect("read record")).expect("parse record");
    assert_eq!(stored.turns[0].state, TurnState::Lost);
}

/// Helper invoked in a child process by `cancel_task_turns_stops_turn_owned_by_another_process`.
#[test]
#[ignore]
fn cross_process_owner_helper() {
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
    let start = Instant::now();
    loop {
        let read = d.read(&task, &record.id, None).expect("read turn");
        if !matches!(read.state, TurnState::Running | TurnState::Cancelling) {
            assert_eq!(read.state, TurnState::Cancelled);
            return;
        }
        assert!(
            start.elapsed() < PATIENT,
            "owner helper timed out waiting for external cancel (state={:?})",
            read.state
        );
        std::thread::sleep(STEP);
    }
}

#[test]
fn cancel_task_turns_stops_turn_owned_by_another_process() {
    let paths = fresh_paths("cancel-xproc");
    let script = write_script(&paths, "fake-sleep.sh", &sleep_script());
    let task = "task-xproc";
    let exe = std::env::current_exe().expect("current test exe");
    let mut owner = std::process::Command::new(exe)
        .args([
            "--exact",
            "cross_process_owner_helper",
            "--ignored",
            "--nocapture",
        ])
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
    assert!(pid_alive(child), "background sleep runs in owner process");

    let outcome = cancel_task_turns(&paths.state, task).expect("cross-process cancel_task_turns");
    assert_eq!(outcome.stopped, 1);
    assert_eq!(outcome.unverified, 0);
    wait_pid_gone(child, "background sleep");

    let status = owner.wait().expect("wait owner helper");
    assert!(status.success(), "owner helper should observe Cancelled");
}

#[test]
fn cancel_task_turns_continues_past_a_corrupt_session_and_reports_it() {
    let paths = fresh_paths("cancel-corrupt-session");
    let script = write_script(&paths, "fake-sleep.sh", &sleep_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);
    let task = "task-corrupt-session";
    let record = start_turn(&d, task, &paths.workspace, AgentKind::Claude, "go");
    let session = record.id.clone();

    let start = Instant::now();
    let child: i32 = loop {
        if let Ok(text) = std::fs::read_to_string(paths.base.join("child.pid"))
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            break pid;
        }
        assert!(
            start.elapsed() < PATIENT,
            "fake agent did not start sleeping"
        );
        std::thread::sleep(STEP);
    };
    assert!(pid_alive(child), "background sleep runs before cancel");

    let task_dir = paths.state.join("delegations").join(task);
    std::fs::create_dir_all(&task_dir).expect("create task dir");
    std::fs::write(task_dir.join("-corrupt.json"), "not json").expect("write corrupt session");

    let err = cancel_task_turns(&paths.state, task).expect_err("corrupt session is reported");
    assert!(
        format!("{err:#}").contains("-corrupt"),
        "corrupt session error: {err:#}"
    );
    wait_pid_gone(child, "background sleep");
    wait_turn(&d, task, &session, TurnState::Cancelled);
    let stored = session_record(&d, task);
    assert_eq!(stored.turns[0].state, TurnState::Cancelled);
}

#[test]
fn start_and_send_are_refused_after_task_cancel() {
    let paths = fresh_paths("cancel-refuse-start");
    let script = write_script(&paths, "fake-sleep.sh", &sleep_script());
    let d = open_delegations(&paths, AgentKind::Claude, &script);

    let outcome = cancel_task_turns(&paths.state, "task-cancelled").expect("cancel empty task");
    assert_eq!(outcome.stopped, 0);
    assert_eq!(outcome.unverified, 0, "no turn means nothing unverified");
    assert!(
        d.start(
            "task-cancelled",
            &paths.workspace,
            AgentKind::Claude,
            None,
            &[],
            "go"
        )
        .is_err(),
        "start must be refused after task cancel"
    );

    // Pre-registration race: cancel while a turn is starting leaves no live process.
    let race_task = "task-race";
    let state_for_cancel = paths.state.clone();
    let cancel_thread = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(5));
        cancel_task_turns(&state_for_cancel, race_task).expect("race cancel")
    });
    let _ = d.start(
        race_task,
        &paths.workspace,
        AgentKind::Claude,
        None,
        &[],
        "go",
    );
    let _ = cancel_thread.join().expect("join cancel thread");
    let _ = cancel_task_turns(&paths.state, race_task).expect("final cancel");
    if let Ok(text) = std::fs::read_to_string(paths.base.join("child.pid"))
        && let Ok(pid) = text.trim().parse::<i32>()
    {
        wait_pid_gone(pid, "raced background sleep");
    }
    assert!(!d.any_running(race_task));
}

#[test]
#[ignore]
fn pgroup_escape_helper() {
    let Ok(target) = std::env::var("SCV_CALL_TEST_PGID") else {
        return;
    };
    let ready = std::env::var("SCV_CALL_TEST_READY").expect("ready path");
    let target: i32 = target.parse().expect("target pgid");
    nix::unistd::setpgid(
        nix::unistd::Pid::from_raw(0),
        nix::unistd::Pid::from_raw(target),
    )
    .expect("move helper out of the agent process group");
    std::fs::write(&ready, std::process::id().to_string()).expect("write ready pid");
    std::thread::sleep(Duration::from_secs(120));
}

#[test]
fn cancel_kills_direct_child_that_left_its_process_group() {
    let paths = fresh_paths("cancel-escape-group");
    let exe = std::env::current_exe().expect("current test exe");
    let ready = paths.base.join("ready");
    let body = "#!/bin/sh\nexec \"$SCV_CALL_TEST_HELPER\" --exact pgroup_escape_helper --ignored --nocapture\n";
    let script = write_script(&paths, "fake-escape.sh", body);
    let d = open_delegations(&paths, AgentKind::Claude, &script);
    let pgid = nix::unistd::getpgrp().as_raw();
    let env_pass = [
        "SCV_CALL_TEST_HELPER".to_string(),
        "SCV_CALL_TEST_PGID".to_string(),
        "SCV_CALL_TEST_READY".to_string(),
    ];
    unsafe {
        std::env::set_var("SCV_CALL_TEST_HELPER", &exe);
        std::env::set_var("SCV_CALL_TEST_PGID", pgid.to_string());
        std::env::set_var("SCV_CALL_TEST_READY", &ready);
    }
    let record = d
        .start(
            "task-escape-group",
            &paths.workspace,
            AgentKind::Claude,
            None,
            &env_pass,
            "go",
        )
        .expect("start turn");
    let start = Instant::now();
    while !ready.exists() {
        assert!(start.elapsed() < PATIENT, "helper did not move groups");
        std::thread::sleep(STEP);
    }
    let helper_pid: i32 = std::fs::read_to_string(&ready)
        .expect("read ready pid")
        .trim()
        .parse()
        .expect("helper pid");
    let state = d
        .cancel("task-escape-group", &record.id)
        .expect("cancel turn");
    assert!(
        matches!(state, TurnState::Cancelling | TurnState::Cancelled),
        "cancel reports stopping at once: {state:?}"
    );
    wait_turn(&d, "task-escape-group", &record.id, TurnState::Cancelled);
    wait_pid_gone(helper_pid, "escaped direct child");
    unsafe {
        std::env::remove_var("SCV_CALL_TEST_HELPER");
        std::env::remove_var("SCV_CALL_TEST_PGID");
        std::env::remove_var("SCV_CALL_TEST_READY");
    }
}
