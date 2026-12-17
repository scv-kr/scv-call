use std::path::PathBuf;

use clap::{CommandFactory, Parser};
use scv_call_core::{
    CheckOutcome, DEFAULT_CHECK_TIMEOUT_SECS, StateChange, Task, TaskKind, TaskState, WakeMode,
};
use scv_call_wake::WakeOutcome;

use crate::cli::{
    AgentCommand, AgentKindArg, AssistantCommand, CheckCommand, Cli, Command, DEFAULT_RELAY_ORIGIN,
    DEFAULT_RELAY_PORT, RelayCommand, TaskCommand, TaskKindArg, WakeModeArg,
};
use crate::{
    EXIT_NOT_COMPLETED, EXIT_OK, EXIT_WAKE_WARNING, format_check_outcome, relay_serve_argv,
    result_exit_code, shell_quote, wake_exit_code, wake_message,
};

#[test]
fn session_open_and_close_parse() {
    use crate::cli::SessionCommand;

    let open = Cli::try_parse_from([
        "scv-call",
        "session",
        "open",
        "--assistant",
        "dots",
        "--workspace",
        "/tmp/work",
        "--note",
        "follow chat",
    ])
    .unwrap();
    assert!(matches!(
        open.command,
        Command::Session(SessionCommand::Open { assistant, workspace, note })
            if assistant == "dots" && workspace == *"/tmp/work"
                && note.as_deref() == Some("follow chat")
    ));
    let close = Cli::try_parse_from(["scv-call", "session", "close", "t_1"]).unwrap();
    assert!(matches!(
        close.command,
        Command::Session(SessionCommand::Close { id }) if id == "t_1"
    ));
}

#[test]
fn global_options_parse_before_and_after_subcommand() {
    let cli = Cli::try_parse_from([
        "scv-call",
        "--state-dir",
        "/tmp/scv-call-state",
        "task",
        "list",
        "--assistant",
        "alpha",
        "--json",
    ])
    .expect("global options should parse");

    assert!(cli.json);
    assert_eq!(cli.state_dir, Some(PathBuf::from("/tmp/scv-call-state")));
    assert!(matches!(
        cli.command,
        Command::Task(TaskCommand::List {
            assistant: Some(ref id),
            summary: false,
            state: None,
            limit: None,
        }) if id == "alpha"
    ));
}

#[test]
fn assistant_register_requires_wake_and_accepts_both_modes() {
    assert!(Cli::try_parse_from(["scv-call", "assistant", "register", "alpha"]).is_err());
    assert!(
        Cli::try_parse_from([
            "scv-call",
            "assistant",
            "register",
            "alpha",
            "--wake",
            "invalid"
        ])
        .is_err()
    );

    let mcp = Cli::try_parse_from([
        "scv-call",
        "assistant",
        "register",
        "alpha",
        "--wake",
        "mcp-events",
    ])
    .expect("mcp-events wake mode should parse");
    assert!(matches!(
        mcp.command,
        Command::Assistant(AssistantCommand::Register {
            ref id,
            wake: WakeModeArg::McpEvents
        }) if id == "alpha"
    ));
    assert_eq!(WakeMode::from(WakeModeArg::McpEvents), WakeMode::McpEvents);

    let poll = Cli::try_parse_from([
        "scv-call",
        "assistant",
        "register",
        "beta",
        "--wake",
        "poll",
    ])
    .expect("poll wake mode should parse");
    assert!(matches!(
        poll.command,
        Command::Assistant(AssistantCommand::Register {
            ref id,
            wake: WakeModeArg::Poll
        }) if id == "beta"
    ));
    assert_eq!(WakeMode::from(WakeModeArg::Poll), WakeMode::Poll);

    assert!(Cli::try_parse_from(["scv-call", "assistant", "list"]).is_ok());
}

#[test]
fn agent_subcommands_parse() {
    let claude = Cli::try_parse_from([
        "scv-call",
        "agent",
        "enable",
        "--workspace",
        "/repo",
        "--agent",
        "claude",
    ])
    .expect("agent enable claude should parse");
    assert!(matches!(
        claude.command,
        Command::Agent(AgentCommand::Enable {
            ref workspace,
            agent: AgentKindArg::Claude,
            model: None,
            ref env_pass,
        }) if workspace == &PathBuf::from("/repo") && env_pass.is_empty()
    ));

    let codex = Cli::try_parse_from([
        "scv-call",
        "agent",
        "enable",
        "--workspace",
        "/repo",
        "--agent",
        "codex",
        "--model",
        "gpt-5-codex",
        "--env",
        "OPENAI_API_KEY",
        "--env",
        "HTTPS_PROXY",
    ])
    .expect("agent enable codex with model and env should parse");
    assert!(matches!(
        codex.command,
        Command::Agent(AgentCommand::Enable {
            ref workspace,
            agent: AgentKindArg::Codex,
            model: Some(ref model),
            ref env_pass,
        }) if workspace == &PathBuf::from("/repo")
            && model == "gpt-5-codex"
            && env_pass == &["OPENAI_API_KEY", "HTTPS_PROXY"]
    ));

    assert!(
        Cli::try_parse_from([
            "scv-call",
            "agent",
            "enable",
            "--workspace",
            "/repo",
            "--agent",
            "invalid",
        ])
        .is_err()
    );

    let disable = Cli::try_parse_from([
        "scv-call",
        "agent",
        "disable",
        "--workspace",
        "/repo",
        "--agent",
        "claude",
    ])
    .expect("agent disable should parse");
    assert!(matches!(
        disable.command,
        Command::Agent(AgentCommand::Disable {
            ref workspace,
            ref agent,
        }) if workspace == &PathBuf::from("/repo") && agent == "claude"
    ));

    let list = Cli::try_parse_from([
        "scv-call",
        "agent",
        "list",
        "--workspace",
        "/repo",
        "--json",
    ])
    .expect("agent list should parse");
    assert!(list.json);
    assert!(matches!(
        list.command,
        Command::Agent(AgentCommand::List { ref workspace })
            if workspace == &PathBuf::from("/repo")
    ));
}

#[test]
fn task_create_instructions_are_exclusive_and_required() {
    let parse = |extra: &[&str]| {
        Cli::try_parse_from(
            [
                "scv-call",
                "task",
                "create",
                "--assistant",
                "alpha",
                "--kind",
                "review",
                "--workspace",
                ".",
            ]
            .into_iter()
            .chain(extra.iter().copied()),
        )
    };

    assert!(parse(&[]).is_err());
    assert!(parse(&["--instructions", "check diff"]).is_ok());
    assert!(parse(&["--instructions-file", "prompt.txt"]).is_ok());
    assert!(
        parse(&[
            "--instructions",
            "check diff",
            "--instructions-file",
            "prompt.txt",
        ])
        .is_err()
    );

    let edit = Cli::try_parse_from([
        "scv-call",
        "task",
        "create",
        "--assistant",
        "alpha",
        "--kind",
        "edit",
        "--workspace",
        "/repo",
        "--instructions",
        "fix bug",
    ])
    .expect("edit task create should parse");
    assert!(matches!(
        edit.command,
        Command::Task(TaskCommand::Create {
            kind: TaskKindArg::Edit,
            ..
        })
    ));
    assert_eq!(TaskKind::from(TaskKindArg::Review), TaskKind::Review);
    assert_eq!(TaskKind::from(TaskKindArg::Edit), TaskKind::Edit);
}

#[test]
fn task_subcommands_parse() {
    assert!(Cli::try_parse_from(["scv-call", "task", "list"]).is_ok());
    let compact = Cli::try_parse_from([
        "scv-call",
        "task",
        "list",
        "--summary",
        "--state",
        "active",
        "--limit",
        "10",
    ])
    .unwrap();
    assert!(matches!(
        compact.command,
        Command::Task(TaskCommand::List {
            assistant: None,
            summary: true,
            state: Some(ref state),
            limit: Some(10),
        }) if state == "active"
    ));
    for action in ["status", "result", "wake", "cancel"] {
        assert!(
            Cli::try_parse_from(["scv-call", "task", action, "t_0123456789abcdef0123"]).is_ok()
        );
    }
}

#[test]
fn serve_requires_https_public_base_url_and_defaults_to_loopback() {
    assert!(Cli::try_parse_from(["scv-call", "serve"]).is_err());
    assert!(
        Cli::try_parse_from([
            "scv-call",
            "serve",
            "--public-base-url",
            "http://example.com"
        ])
        .is_err()
    );
    assert!(
        Cli::try_parse_from([
            "scv-call",
            "serve",
            "--public-base-url",
            "https://example.com?a=1",
        ])
        .is_err()
    );
    assert!(
        Cli::try_parse_from([
            "scv-call",
            "serve",
            "--public-base-url",
            "https://user@example.com",
        ])
        .is_err()
    );

    let parsed = Cli::try_parse_from([
        "scv-call",
        "serve",
        "--public-base-url",
        "https://example.com",
    ])
    .expect("https public base url should parse");
    let Command::Serve {
        bind,
        public_base_url,
        ..
    } = parsed.command
    else {
        panic!("expected serve command");
    };
    assert_eq!(bind.to_string(), "127.0.0.1:8787");
    assert_eq!(public_base_url, "https://example.com");
}

#[test]
fn help_describes_wake_modes_json_summaries_and_deferred_idle_exit() {
    let cmd = Cli::command();
    let assistants = cmd.find_subcommand("assistant").unwrap();
    let list = assistants.find_subcommand("list").unwrap();
    assert!(list.get_about().unwrap().to_string().contains("wake modes"));

    let task = cmd.find_subcommand("task").unwrap();
    let summary = task
        .find_subcommand("list")
        .unwrap()
        .get_arguments()
        .find(|arg| arg.get_id() == "summary")
        .unwrap();
    assert!(summary.get_help().unwrap().to_string().contains("--json"));
    let watch = task.find_subcommand("watch").unwrap();
    let help = watch.get_long_about().unwrap().to_string();
    assert!(help.contains("stall notices") && help.contains("idle exit is deferred"));
}

#[test]
fn serve_help_mentions_relay_and_localhost_bind() {
    let mut cmd = Cli::command();
    let serve = cmd
        .find_subcommand_mut("serve")
        .expect("serve subcommand should exist");
    let help = serve.render_long_help().to_string();
    assert!(help.contains("scv.email relay"));
    assert!(help.contains("localhost"));
}

#[test]
fn wake_exit_code_mapping() {
    assert_eq!(
        wake_exit_code(&WakeOutcome::Delivered { subscriptions: 1 }),
        EXIT_OK
    );
    assert_eq!(
        wake_exit_code(&WakeOutcome::Pending {
            reason: "assistant checks get_assignment".to_string(),
        }),
        EXIT_OK
    );
    assert_eq!(
        wake_exit_code(&WakeOutcome::NoSubscription),
        EXIT_WAKE_WARNING
    );
    assert_eq!(
        wake_exit_code(&WakeOutcome::Failed {
            reason: "timeout".to_string(),
        }),
        EXIT_WAKE_WARNING
    );
}

#[test]
fn wake_messages_distinguish_delivery_pending_and_warnings() {
    let delivered = wake_message(&WakeOutcome::Delivered { subscriptions: 2 });
    assert!(delivered.contains("Wake delivered, not accepted"));

    let pending = wake_message(&WakeOutcome::Pending {
        reason: "poll".to_string(),
    });
    assert!(pending.contains("Waiting for the assistant to check for the task"));

    let no_sub = wake_message(&WakeOutcome::NoSubscription);
    assert!(no_sub.contains("Warning: No subscription"));

    let failed = wake_message(&WakeOutcome::Failed {
        reason: "502".to_string(),
    });
    assert!(failed.contains("Warning: Wake failed"));
    assert!(failed.contains("502"));
}

#[test]
fn result_exit_code_mapping() {
    assert_eq!(result_exit_code(TaskState::Completed), EXIT_OK);
    for state in [
        TaskState::Created,
        TaskState::WakeRequested,
        TaskState::WakeDelivered,
        TaskState::WakeFailed,
        TaskState::Accepted,
        TaskState::Failed,
        TaskState::Cancelled,
    ] {
        assert_eq!(result_exit_code(state), EXIT_NOT_COMPLETED);
    }
}

#[test]
fn check_outcome_labels() {
    assert_eq!(format_check_outcome(CheckOutcome::Passed), "Passed");
    assert_eq!(format_check_outcome(CheckOutcome::Failed), "Failed");
    assert_eq!(format_check_outcome(CheckOutcome::NotRun), "Not run");
}

#[test]
fn check_set_preserves_argv_after_double_dash_and_defaults_timeout() {
    let parsed = Cli::try_parse_from([
        "scv-call",
        "check",
        "set",
        "--workspace",
        "/repo",
        "--name",
        "test",
        "--",
        "cargo",
        "test",
        "--workspace",
        "--",
        "--nocapture",
    ])
    .expect("check set should parse");
    let Command::Check(CheckCommand::Set {
        workspace,
        name,
        timeout_secs,
        env_pass,
        argv,
    }) = parsed.command
    else {
        panic!("expected check set command");
    };
    assert_eq!(workspace, PathBuf::from("/repo"));
    assert_eq!(name, "test");
    assert_eq!(timeout_secs, DEFAULT_CHECK_TIMEOUT_SECS);
    assert!(env_pass.is_empty());
    assert_eq!(argv, ["cargo", "test", "--workspace", "--", "--nocapture"]);

    let custom = Cli::try_parse_from([
        "scv-call",
        "check",
        "set",
        "--workspace",
        "/repo",
        "--name",
        "lint",
        "--timeout-secs",
        "120",
        "--env",
        "RUST_LOG",
        "--env",
        "CARGO_HOME",
        "--",
        "cargo",
        "clippy",
        "--env",
        "ignored",
        "-D",
        "warnings",
    ])
    .expect("check set with custom timeout and env should parse");
    let Command::Check(CheckCommand::Set {
        timeout_secs,
        env_pass,
        argv,
        ..
    }) = custom.command
    else {
        panic!("expected check set command");
    };
    assert_eq!(timeout_secs, 120);
    assert_eq!(env_pass, ["RUST_LOG", "CARGO_HOME"]);
    assert_eq!(
        argv,
        ["cargo", "clippy", "--env", "ignored", "-D", "warnings"]
    );
}

#[test]
fn check_set_rejects_missing_argv() {
    assert!(
        Cli::try_parse_from([
            "scv-call",
            "check",
            "set",
            "--workspace",
            "/repo",
            "--name",
            "test"
        ])
        .is_err()
    );
    assert!(
        Cli::try_parse_from([
            "scv-call",
            "check",
            "set",
            "--workspace",
            "/repo",
            "--name",
            "test",
            "--",
        ])
        .is_err()
    );
    assert!(
        Cli::try_parse_from([
            "scv-call",
            "check",
            "set",
            "--workspace",
            "/repo",
            "--name",
            "test",
            "cargo",
            "test",
        ])
        .is_err()
    );
}

#[test]
fn check_list_and_remove_parse() {
    let list = Cli::try_parse_from(["scv-call", "check", "list", "--workspace", "/repo"])
        .expect("check list should parse");
    assert!(matches!(
        list.command,
        Command::Check(CheckCommand::List { ref workspace })
            if workspace == &PathBuf::from("/repo")
    ));

    let remove = Cli::try_parse_from([
        "scv-call",
        "check",
        "remove",
        "--workspace",
        "/repo",
        "--name",
        "test",
    ])
    .expect("check remove should parse");
    assert!(matches!(
        remove.command,
        Command::Check(CheckCommand::Remove {
            ref workspace,
            ref name,
        }) if workspace == &PathBuf::from("/repo") && name == "test"
    ));

    assert!(Cli::try_parse_from(["scv-call", "check", "remove", "--workspace", "/repo"]).is_err());
}

#[test]
fn relay_subcommands_parse() {
    let login =
        Cli::try_parse_from(["scv-call", "relay", "login"]).expect("relay login should parse");
    assert!(matches!(
        login.command,
        Command::Relay(RelayCommand::Login {
            ref origin,
            new_key: false,
            force: false,
        }) if origin == DEFAULT_RELAY_ORIGIN
    ));

    let login_custom = Cli::try_parse_from([
        "scv-call",
        "relay",
        "login",
        "--origin",
        "https://custom.example",
    ])
    .expect("relay login with origin should parse");
    assert!(matches!(
        login_custom.command,
        Command::Relay(RelayCommand::Login {
            ref origin,
            new_key: false,
            force: false,
        }) if origin == "https://custom.example"
    ));

    let login_new_key = Cli::try_parse_from(["scv-call", "relay", "login", "--new-key"])
        .expect("relay login --new-key should parse");
    assert!(matches!(
        login_new_key.command,
        Command::Relay(RelayCommand::Login {
            new_key: true,
            force: false,
            ..
        })
    ));

    let login_new_key_force =
        Cli::try_parse_from(["scv-call", "relay", "login", "--new-key", "--force"])
            .expect("relay login --new-key --force should parse");
    assert!(matches!(
        login_new_key_force.command,
        Command::Relay(RelayCommand::Login {
            new_key: true,
            force: true,
            ..
        })
    ));
    assert!(Cli::try_parse_from(["scv-call", "relay", "login", "--force"]).is_err());

    let run = Cli::try_parse_from(["scv-call", "relay", "run"]).expect("relay run should parse");
    assert!(matches!(
        run.command,
        Command::Relay(RelayCommand::Run {
            port,
            origin: None,
        }) if port == DEFAULT_RELAY_PORT
    ));

    let run_custom = Cli::try_parse_from([
        "scv-call",
        "relay",
        "run",
        "--port",
        "9000",
        "--origin",
        "https://custom.example",
    ])
    .expect("relay run with port and origin should parse");
    assert!(matches!(
        run_custom.command,
        Command::Relay(RelayCommand::Run {
            port: 9000,
            origin: Some(ref origin),
        }) if origin == "https://custom.example"
    ));

    let status = Cli::try_parse_from(["scv-call", "relay", "status", "--json"])
        .expect("relay status should parse");
    assert!(status.json);
    assert!(matches!(
        status.command,
        Command::Relay(RelayCommand::Status)
    ));
}

#[test]
fn relay_serve_argv_uses_the_real_paths_and_shell_quotes_them() {
    let argv = relay_serve_argv(
        std::path::Path::new("/tmp/scv-call bin/scv-call"),
        std::path::Path::new("/tmp/state'quote"),
        DEFAULT_RELAY_PORT,
        "https://tunnel.scv.email",
    );
    assert_eq!(
        argv,
        [
            "/tmp/scv-call bin/scv-call",
            "--state-dir",
            "/tmp/state'quote",
            "serve",
            "--public-base-url",
            "https://tunnel.scv.email",
        ]
    );
    assert_eq!(shell_quote(&argv[0]), "'/tmp/scv-call bin/scv-call'");
    assert_eq!(shell_quote(&argv[2]), "'/tmp/state'\\''quote'");

    let custom = relay_serve_argv(
        std::path::Path::new("/opt/scv-call"),
        std::path::Path::new("/var/lib/scv-call"),
        9000,
        "https://tunnel.scv.email",
    );
    assert_eq!(
        custom,
        [
            "/opt/scv-call",
            "--state-dir",
            "/var/lib/scv-call",
            "serve",
            "--bind",
            "127.0.0.1:9000",
            "--public-base-url",
            "https://tunnel.scv.email",
        ]
    );
}

#[test]
fn serve_requires_public_base_url() {
    let parse = |args: &[&str]| Cli::try_parse_from([&["scv-call", "serve"], args].concat());
    assert!(parse(&[]).is_err());
    assert!(parse(&["--tunnel-assistant", "dots"]).is_err());
    assert!(parse(&["--public-base-url", "http://127.0.0.1:8788"]).is_err());
}

#[test]
fn human_task_labels_leave_protocol_state_in_english() {
    assert_eq!(crate::human_task_state(TaskState::Completed), "Completed");
    assert_eq!(crate::format_task_state(TaskState::Completed), "completed");
    assert_eq!(crate::format_task_kind(TaskKind::Review), "Review");
}

const UNCLAIMED_TEST_TASK_ID: &str = "t_0123456789abcdef0123";
const UNCLAIMED_TEST_AT: &str = "2026-01-01T00:00:00.000000000Z";

fn unclaimed_test_task(state: TaskState, assistant: &str) -> Task {
    Task {
        id: UNCLAIMED_TEST_TASK_ID.into(),
        assistant: assistant.into(),
        kind: TaskKind::Edit,
        workspace: PathBuf::from("/tmp/ws"),
        instructions: "inspect".into(),
        state,
        created_at: UNCLAIMED_TEST_AT.into(),
        updated_at: UNCLAIMED_TEST_AT.into(),
        result: None,
        history: vec![StateChange {
            from: TaskState::Created,
            to: state,
            at: UNCLAIMED_TEST_AT.into(),
            note: None,
        }],
        epoch: 1,
        seq: 0,
        messages: Vec::new(),
        open_question_id: None,
        delivered_seq: 0,
        read_map: Default::default(),
        reads_incomplete: false,
        archived: Vec::new(),
        receipts: Default::default(),
        wake_pending: Vec::new(),
        wake_leased: Vec::new(),
        schema_version: 1,
    }
}

fn unclaimed_test_base() -> u64 {
    crate::rfc3339_unix_secs(UNCLAIMED_TEST_AT).unwrap()
}

#[test]
fn unclaimed_notice_below_threshold_is_silent() {
    let base = unclaimed_test_base();
    let task = unclaimed_test_task(TaskState::WakeDelivered, "dots");
    let mut tracker = crate::UnclaimedTracker::default();
    assert!(
        tracker
            .take_notices(&task, &WakeMode::McpEvents, base + 599)
            .is_empty()
    );
    assert!(tracker.awaiting_notices());
    let value = crate::task_status_value_at(&task, &WakeMode::McpEvents, base + 599).unwrap();
    assert_eq!(value["unclaimed_secs"], serde_json::json!(599));
    assert!(value.get("stall_notice").is_none());
}

#[test]
fn unclaimed_notice_prints_once_at_threshold() {
    let base = unclaimed_test_base();
    let task = unclaimed_test_task(TaskState::WakeDelivered, "dots");
    let mut tracker = crate::UnclaimedTracker::default();
    let notices = tracker.take_notices(&task, &WakeMode::McpEvents, base + 600);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].minutes, 10);
    assert_eq!(notices[0].unclaimed_secs, 600);
    assert_eq!(
        notices[0].text,
        format!(
            "ChatGPT has not claimed the task 10 min after the wake; check the ChatGPT chat or run scv-call task wake {UNCLAIMED_TEST_TASK_ID}"
        )
    );
    assert!(
        tracker
            .take_notices(&task, &WakeMode::McpEvents, base + 601)
            .is_empty()
    );
    assert!(
        tracker
            .take_notices(&task, &WakeMode::McpEvents, base + 1_799)
            .is_empty()
    );
    assert!(tracker.awaiting_notices());
}

#[test]
fn unclaimed_notice_prints_second_at_three_times_threshold() {
    let base = unclaimed_test_base();
    let task = unclaimed_test_task(TaskState::WakeDelivered, "dots");
    let mut tracker = crate::UnclaimedTracker::default();
    assert_eq!(
        tracker
            .take_notices(&task, &WakeMode::McpEvents, base + 600)
            .len(),
        1
    );
    let second = tracker.take_notices(&task, &WakeMode::McpEvents, base + 1_800);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].minutes, 30);
    assert!(
        second[0]
            .text
            .contains("has not claimed the task 30 min after the wake")
    );
    assert!(
        tracker
            .take_notices(&task, &WakeMode::McpEvents, base + 1_801)
            .is_empty()
    );
    assert!(!tracker.awaiting_notices());

    let mut late = crate::UnclaimedTracker::default();
    let notices = late.take_notices(&task, &WakeMode::McpEvents, base + 2_000);
    let minutes: Vec<u64> = notices.iter().map(|notice| notice.minutes).collect();
    assert_eq!(minutes, vec![10, 30]);
}

#[test]
fn unclaimed_notice_uses_poll_threshold_and_duet_name() {
    let base = unclaimed_test_base();
    let task = unclaimed_test_task(TaskState::WakeRequested, "duet");
    let mut tracker = crate::UnclaimedTracker::default();
    assert!(
        tracker
            .take_notices(&task, &WakeMode::Poll, base + 70 * 60 - 1)
            .is_empty()
    );
    let first = tracker.take_notices(&task, &WakeMode::Poll, base + 70 * 60);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].minutes, 70);
    assert_eq!(
        first[0].text,
        format!(
            "duet has not claimed the task 70 min after the wake; the assistant checks on its own schedule or run scv-call task wake {UNCLAIMED_TEST_TASK_ID}"
        )
    );
    let second = tracker.take_notices(&task, &WakeMode::Poll, base + 210 * 60);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].minutes, 210);
    assert!(second[0].text.contains("task 210 min after the wake"));
}

#[test]
fn accepted_task_never_gets_an_unclaimed_notice() {
    let base = unclaimed_test_base();
    let mut task = unclaimed_test_task(TaskState::Accepted, "dots");
    task.history = vec![
        StateChange {
            from: TaskState::Created,
            to: TaskState::WakeRequested,
            at: UNCLAIMED_TEST_AT.into(),
            note: None,
        },
        StateChange {
            from: TaskState::WakeRequested,
            to: TaskState::Accepted,
            at: UNCLAIMED_TEST_AT.into(),
            note: None,
        },
    ];
    let mut tracker = crate::UnclaimedTracker::default();
    assert!(
        tracker
            .take_notices(&task, &WakeMode::McpEvents, base + 100_000)
            .is_empty()
    );
    assert!(!tracker.awaiting_notices());
    assert!(crate::unclaimed_secs_at(&task, base + 100_000).is_none());
    let value = crate::task_status_value_at(&task, &WakeMode::McpEvents, base + 100_000).unwrap();
    assert!(value.get("unclaimed_secs").is_none());
    assert!(value.get("stall_notice").is_none());
}

#[test]
fn unclaimed_clock_starts_at_current_wake_state_history_entry() {
    let base = unclaimed_test_base();
    let mut task = unclaimed_test_task(TaskState::WakeDelivered, "dots");
    let delivered_at = scv_call_core::rfc3339_at(
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(base + 300),
    );
    task.history = vec![
        StateChange {
            from: TaskState::Created,
            to: TaskState::WakeRequested,
            at: UNCLAIMED_TEST_AT.into(),
            note: None,
        },
        StateChange {
            from: TaskState::WakeRequested,
            to: TaskState::WakeDelivered,
            at: delivered_at,
            note: None,
        },
    ];
    assert_eq!(crate::unclaimed_secs_at(&task, base + 710), Some(410));
    let mut tracker = crate::UnclaimedTracker::default();
    assert!(
        tracker
            .take_notices(&task, &WakeMode::McpEvents, base + 899)
            .is_empty()
    );
    assert_eq!(
        tracker
            .take_notices(&task, &WakeMode::McpEvents, base + 900)
            .len(),
        1
    );
}

#[test]
fn task_status_carries_unclaimed_secs_and_stall_notice() {
    let base = unclaimed_test_base();
    let task = unclaimed_test_task(TaskState::WakeDelivered, "grok");
    let value = crate::task_status_value_at(&task, &WakeMode::RoutineWebhook, base + 600).unwrap();
    assert_eq!(value["unclaimed_secs"], serde_json::json!(600));
    assert_eq!(
        value["stall_notice"],
        serde_json::json!(format!(
            "Grok has not claimed the task 10 min after the wake; check the Grok chat or run scv-call task wake {UNCLAIMED_TEST_TASK_ID}"
        ))
    );
    let past_three =
        crate::task_status_value_at(&task, &WakeMode::RoutineWebhook, base + 1_800).unwrap();
    assert!(
        past_three["stall_notice"]
            .as_str()
            .unwrap()
            .contains("task 30 min after the wake")
    );
}

#[test]
fn stale_wake_threshold_depends_on_wake_mode() {
    let base = unclaimed_test_base();
    let task = unclaimed_test_task(TaskState::WakeDelivered, "grok");
    for wake in [
        WakeMode::McpEvents,
        WakeMode::RoutineWebhook,
        WakeMode::PresenceHook,
    ] {
        let fresh = crate::task_status_value_at(&task, &wake, base + 299).unwrap();
        assert_eq!(fresh["wake_age_secs"], serde_json::json!(299));
        assert_eq!(fresh["stale_wake"], false, "{wake:?}");
        assert_eq!(fresh["stale_wake_after_secs"], serde_json::json!(300));
        let stale = crate::task_status_value_at(&task, &wake, base + 300).unwrap();
        assert_eq!(stale["stale_wake"], true, "{wake:?}");
        // The stall notice keeps its own, later threshold.
        assert!(stale.get("stall_notice").is_none());
    }
    let poll = unclaimed_test_task(TaskState::WakeRequested, "muse");
    let fresh = crate::task_status_value_at(&poll, &WakeMode::Poll, base + 90 * 60 - 1).unwrap();
    assert_eq!(fresh["stale_wake"], false);
    assert_eq!(fresh["stale_wake_after_secs"], serde_json::json!(90 * 60));
    let stale = crate::task_status_value_at(&poll, &WakeMode::Poll, base + 90 * 60).unwrap();
    assert_eq!(stale["stale_wake"], true);
    assert_eq!(stale["wake_age_secs"], stale["unclaimed_secs"]);
}

#[test]
fn accepted_task_has_no_wake_age_fields() {
    let base = unclaimed_test_base();
    let task = unclaimed_test_task(TaskState::Accepted, "dots");
    let value = crate::task_status_value_at(&task, &WakeMode::McpEvents, base + 100_000).unwrap();
    for key in ["wake_age_secs", "stale_wake", "stale_wake_after_secs"] {
        assert!(value.get(key).is_none(), "{key}");
    }
    assert!(crate::wake_age_line(&task, &WakeMode::McpEvents, base + 100_000).is_none());
}

#[test]
fn format_age_is_compact() {
    assert_eq!(crate::format_age(45), "45s");
    assert_eq!(crate::format_age(14 * 60 + 5), "14m");
    assert_eq!(crate::format_age(2 * 3_600 + 14 * 60 + 9), "2h14m");
    assert_eq!(crate::format_age(3 * 86_400 + 4 * 3_600 + 59), "3d4h");
}

#[test]
fn wake_age_line_says_plainly_when_a_wake_is_not_claimed() {
    let base = unclaimed_test_base();
    let task = unclaimed_test_task(TaskState::WakeDelivered, "dots");
    let stale_at = base + 2 * 3_600 + 14 * 60;
    assert_eq!(
        crate::wake_age_line(&task, &WakeMode::McpEvents, stale_at).as_deref(),
        Some("wake delivered 2h14m ago, not claimed — check the ChatGPT chat")
    );
    assert_eq!(
        crate::wake_age_line(&task, &WakeMode::McpEvents, base + 180).as_deref(),
        Some("wake delivered 3m ago, waiting for ChatGPT to claim")
    );
    let poll = unclaimed_test_task(TaskState::WakeRequested, "muse");
    assert_eq!(
        crate::wake_age_line(&poll, &WakeMode::Poll, base + 3_600).as_deref(),
        Some("wake requested 1h0m ago, waiting for Muse to claim")
    );
    assert_eq!(
        crate::wake_age_line(&poll, &WakeMode::Poll, base + 91 * 60).as_deref(),
        Some(
            format!(
                "wake requested 1h31m ago, not claimed — Muse polls on its own schedule; run scv-call task wake {UNCLAIMED_TEST_TASK_ID} to retry"
            )
            .as_str()
        )
    );
    assert_eq!(
        crate::task_list_human_line(&task, &WakeMode::McpEvents, stale_at),
        format!(
            "{UNCLAIMED_TEST_TASK_ID}\tdots\t{}\t{}\twake delivered 2h14m ago, not claimed — check the ChatGPT chat",
            crate::format_task_kind(TaskKind::Edit),
            crate::human_task_state(TaskState::WakeDelivered)
        )
    );
    let accepted = unclaimed_test_task(TaskState::Accepted, "dots");
    assert_eq!(
        crate::task_list_human_line(&accepted, &WakeMode::McpEvents, stale_at)
            .matches('\t')
            .count(),
        3
    );
}

#[test]
fn stall_event_is_a_distinct_machine_event() {
    let base = unclaimed_test_base();
    let task = unclaimed_test_task(TaskState::WakeDelivered, "dots");
    let mut tracker = crate::UnclaimedTracker::default();
    let notices = tracker.take_notices(&task, &WakeMode::McpEvents, base + 600);
    let line = crate::stall_event_line(&task, 7, &notices[0]).unwrap();
    let value: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(value["event"], "stall");
    assert_eq!(value["task_id"], UNCLAIMED_TEST_TASK_ID);
    assert_eq!(value["assistant"], "ChatGPT");
    assert_eq!(value["state"], "wake_delivered");
    assert_eq!(value["unclaimed_secs"], 600);
    assert_eq!(value["next_cursor"], 7);
    assert_eq!(value["stall_notice"], notices[0].text.as_str());
}

#[test]
fn assistant_display_name_maps_duet() {
    assert_eq!(crate::assistant_display_name("duet"), "duet");
}

#[test]
fn wake_report_state_labels() {
    assert_eq!(
        crate::state_label("wake_delivered").as_deref(),
        Some("wake delivered")
    );
    assert_eq!(
        crate::state_label("wake_delivered: 204 from hooks.example.com").as_deref(),
        Some("wake delivered: 204 from hooks.example.com")
    );
    assert_eq!(
        crate::state_label("wake_redelivered: 200 from hooks.example.com").as_deref(),
        Some("wake delivered again: 200 from hooks.example.com")
    );
    assert_eq!(
        crate::state_label("wake_replay_failed: timeout from hooks_x.example.com").as_deref(),
        Some("wake replay failed: timeout from hooks_x.example.com")
    );
    assert_eq!(
        crate::state_label("wake_failed: all webhook deliveries failed (503 from h.example)")
            .as_deref(),
        Some("wake failed: all webhook deliveries failed (503 from h.example)")
    );
}

#[test]
fn watch_all_short_id_and_tagged_lines() {
    use scv_call_app::{ActivityEntry, ActivityKind};

    assert_eq!(
        crate::watch_all::short_id("t_14b1b81dfba02e960699"),
        "960699"
    );
    assert_eq!(crate::watch_all::short_id("abc"), "abc");

    let entry = |assistant: &str, kind, text: &str| ActivityEntry {
        at: "2026-12-16T10:16:02Z".into(),
        assistant: assistant.into(),
        kind,
        text: text.into(),
    };
    let tool = entry("dots", ActivityKind::Tool, "run_command ls");
    assert_eq!(
        crate::activity_line_tagged(&tool, Some(0), Some("adeccb")),
        "10:16:02 ChatGPT [adeccb]  run_command ls"
    );
    // Untagged output is unchanged.
    assert_eq!(
        crate::activity_line(&tool, Some(0)),
        "10:16:02 ChatGPT  run_command ls"
    );
    let said = entry("muse", ActivityKind::Message, "hi");
    assert_eq!(
        crate::activity_line_tagged(&said, Some(0), Some("adeccb")),
        "10:16:02 Muse [adeccb] said: hi"
    );
    let owner = entry("@owner", ActivityKind::Message, "go");
    assert_eq!(
        crate::activity_line_tagged(&owner, Some(0), Some("adeccb")),
        "10:16:02 Owner [adeccb]: go"
    );
    let hidden = entry("dots", ActivityKind::Tool, "get_assignment");
    assert_eq!(crate::activity_line_tagged(&hidden, Some(0), Some("x")), "");
}

#[test]
fn task_watch_all_parses_flags() {
    let cli =
        Cli::try_parse_from(["scv-call", "task", "watch", "--all", "--assistant", "muse"]).unwrap();
    match cli.command {
        Command::Task(TaskCommand::Watch {
            id,
            after,
            all,
            assistant,
        }) => {
            assert_eq!(id, None);
            assert_eq!(after, None);
            assert!(all);
            assert_eq!(assistant.as_deref(), Some("muse"));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn relay_bidi_controls_do_not_change_display_order() {
    let emoji = "👩‍💻❤️";
    let controls = "\u{61c}\u{200e}\u{200f}\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}";
    assert_eq!(
        crate::sanitize_relay_output(&format!("{controls}{emoji}")),
        format!("{}{emoji}", " ".repeat(12))
    );
}
