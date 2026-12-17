mod cli;
mod connect;
mod dev_mcp;
mod human;
mod service;
mod update;
mod version;
mod watch_all;

use std::fs;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, FromArgMatches, Subcommand};
use scv_call_app::{ActivityEntry, ActivityKind, App, MAX_RESULT_ACTIVITY_CHARS, truncate_chars};
use scv_call_core::{
    AgentDef, CheckDef, CheckOutcome, FileStore, NewTask, ShellMode, Task, TaskKind, TaskState,
    WakeMode, default_state_dir, escape_for_log, now_rfc3339,
};
use scv_call_relay::auth::EnrollmentStatus;
use scv_call_relay::auth::RelayAccount;
use scv_call_relay::auth::RelayAuth;
use scv_call_relay::tunnel::{
    TunnelConfig, TunnelEvent, TunnelOutcome, run_tunnel_with_outcome, tunnel_id_for,
};
use scv_call_server::{ServerConfig, serve};
use scv_call_wake::WakeOutcome;
use serde_json::{Value, json};

use crate::cli::{
    AgentCommand, ApproverCommand, AssistantCommand, CheckCommand, Cli, Command, Conversation,
    DEFAULT_RELAY_PORT, DelegationCommand, RelayCommand, RoutineCommand, RulesCommand, TaskCommand,
};

pub(crate) const EXIT_OK: u8 = 0;
pub(crate) const EXIT_WAKE_WARNING: u8 = 2;
pub(crate) const EXIT_NOT_COMPLETED: u8 = 3;
/// `scv-call relay run` ended because the relay stopped the tunnel (4409/4410).
pub(crate) const EXIT_RELAY_STOPPED: u8 = 4;
/// `scv-call relay login` succeeded but the resident service failed to install/start.
pub(crate) const EXIT_SERVICE_FAILED: u8 = 1;
pub(crate) const TASK_NEXT_STEP: &str = "For capable MCP clients, task_wait returns an MCP task immediately and completion is read with tasks/get; there is no synchronous MCP wait. For live progress notices, run `scv-call task watch <task_id>` as a background command whose output lines reach you as notifications.";

fn cli_command() -> clap::Command {
    cli::command().version(version::version())
}

async fn run_matches(matches: clap::ArgMatches) -> Result<u8> {
    if let Some(task) = matches.subcommand_matches("task")
        && task
            .subcommand_name()
            .is_some_and(Conversation::has_subcommand)
    {
        ensure_git().await?;
        let dir = matches
            .get_one::<PathBuf>("state_dir")
            .cloned()
            .unwrap_or_else(default_state_dir);
        let app = open_app(&dir)?;
        let value = match Conversation::from_arg_matches(task)? {
            Conversation::Send { id, text } => task_send_json(&app, id, text, false).await?.0,
            Conversation::Messages { id, after_seq } => json!(app.messages(&id, after_seq)?),
        };
        println!("{value}");
        return Ok(EXIT_OK);
    }
    run(Cli::from_arg_matches(&matches)?).await
}

#[tokio::main]
async fn main() -> ExitCode {
    let matches = cli_command().get_matches();
    let machine = matches.get_flag("json");
    match run_matches(matches).await {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            if machine {
                eprintln!("{}", dev_mcp::error_value(&err));
            } else {
                eprintln!("Error: {err:#}");
            }
            ExitCode::FAILURE
        }
    }
}

async fn ensure_git() -> Result<()> {
    let mut git = tokio::process::Command::new("git");
    git.arg("--version").stdin(Stdio::null()).kill_on_drop(true);
    let cause = match tokio::time::timeout(Duration::from_secs(5), git.output()).await {
        Ok(Ok(output)) if output.status.success() => return Ok(()),
        Ok(Ok(output)) => format!("git --version failed with {}", output.status),
        Ok(Err(err)) => err.to_string(),
        Err(_) => "git --version timed out after 5 seconds".into(),
    };
    Err(dev_mcp::ToolError::invalid_argument(format!(
        "scv-call requires git: install git and make sure it is on PATH ({cause})"
    ))
    .into())
}

async fn run(cli: Cli) -> Result<u8> {
    ensure_git().await?;
    let state_dir = cli.state_dir.unwrap_or_else(default_state_dir);
    let machine = cli.json;
    match cli.command {
        Command::Serve {
            bind,
            public_base_url,
        } => {
            serve(ServerConfig {
                bind,
                public_base_url,
                state_dir,
            })
            .await?;
            Ok(EXIT_OK)
        }
        Command::Assistant(command) => {
            let app = open_app(&state_dir)?;
            assistant_command(&app, command, machine)
        }
        Command::Connect {
            platform,
            id,
            new_key,
            routine_url,
            routine_key_file,
            wake_pr,
        } => {
            let app = open_app(&state_dir)?;
            let routine_key = match routine_key_file {
                Some(path) => Some(connect::read_secret_file(&path, "routine key")?),
                None => None,
            };
            let interactive = !machine && std::io::stdin().is_terminal();
            connect::run_cli(
                &app,
                connect::ConnectOptions {
                    platform: platform.into(),
                    id,
                    new_key,
                    routine_url,
                    routine_key,
                    wake_pr,
                    machine,
                    interactive,
                    background_login: false,
                },
            )
            .await
        }
        Command::Agent(command) => {
            let app = open_app(&state_dir)?;
            agent_command(&app, command, machine)
        }
        Command::Session(command) => {
            let app = open_app(&state_dir)?;
            let task = match command {
                cli::SessionCommand::Open {
                    assistant,
                    workspace,
                    note,
                } => TaskCommand::Create {
                    assistant,
                    kind: cli::TaskKindArg::Edit,
                    workspace,
                    workspace_exact: true,
                    instructions: Some(session_instructions(note.as_deref())),
                    instructions_file: None,
                },
                cli::SessionCommand::Close { id } => {
                    require_session(&app, &id)?;
                    TaskCommand::Cancel { id }
                }
            };
            task_command(&app, task, machine).await
        }
        Command::Task(command) => {
            let app = open_app(&state_dir)?;
            task_command(&app, command, machine).await
        }
        Command::Check(command) => {
            let app = open_app(&state_dir)?;
            check_command(&app, command, machine)
        }
        Command::Delegation(command) => {
            let app = open_app(&state_dir)?;
            let value = match command {
                DelegationCommand::On => delegation_set_json(&app, true)?,
                DelegationCommand::Off => delegation_set_json(&app, false)?,
                DelegationCommand::Status => delegation_status_json(&app)?,
            };
            if machine {
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                let state = if value["delegation"].as_bool() == Some(true) {
                    "enabled"
                } else {
                    "disabled"
                };
                println!("Delegation is {state}.");
            }
            Ok(EXIT_OK)
        }
        Command::Relay(command) => relay_command(&state_dir, command, machine).await,
        Command::Approver(command) => approver_command(&state_dir, command, machine).await,
        Command::Service(command) => service::command(&state_dir, command, machine).await,
        Command::Update { check } => update_command(&state_dir, check, machine).await,
        Command::Mcp { admin } => dev_mcp::run_stdio(&state_dir, admin).await,
    }
}

async fn update_command(state_dir: &std::path::Path, check: bool, machine: bool) -> Result<u8> {
    let target = update::target_triple().context(
        "No release binary is published for this platform; update by rebuilding from source.",
    )?;
    let exe = update::current_exe()?;
    let outcome = update::update(
        update::RELEASES_API,
        &exe,
        env!("CARGO_PKG_VERSION"),
        target,
        check,
    )
    .await?;
    let restarted = if outcome.updated {
        let state_dir = state_dir.to_path_buf();
        let exe = exe.clone();
        tokio::task::spawn_blocking(move || service::restart_if_running(&state_dir, &exe))
            .await
            .context("The service restart task failed")??
    } else {
        false
    };
    if machine {
        println!(
            "{}",
            serde_json::to_string_pretty(&outcome.to_json(restarted))?
        );
    } else if outcome.updated {
        println!(
            "Updated scv-call {} -> {} ({}).",
            outcome.current,
            outcome.latest,
            exe.display()
        );
        if restarted {
            println!(
                "Restarted the service. Refresh the connector tool list in each assistant app."
            );
        }
    } else if outcome.update_available {
        println!(
            "scv-call {} is available (installed: {}). Run `scv-call update` to install it.",
            outcome.latest, outcome.current
        );
    } else {
        println!(
            "scv-call {} is up to date (latest release: {}).",
            outcome.current, outcome.latest
        );
    }
    Ok(EXIT_OK)
}

fn open_app(state_dir: &std::path::Path) -> Result<App> {
    let store = Arc::new(FileStore::open(state_dir)?);
    Ok(App::new(store))
}

pub(crate) fn assistant_list_json(app: &App) -> Result<Value> {
    Ok(json!({ "assistants": app.store().list_assistants()? }))
}

pub(crate) fn assistant_set_shell_json(app: &App, id: &str, mode: ShellMode) -> Result<Value> {
    app.store().set_assistant_shell(id, mode)?;
    Ok(json!({ "assistant": id, "shell": mode }))
}

pub(crate) fn agent_enable_json(app: &App, workspace: &Path, def: &AgentDef) -> Result<Value> {
    app.store().enable_agent(workspace, def.clone())?;
    Ok(json!({ "workspace": workspace, "agent": def }))
}

pub(crate) fn agent_disable_json(app: &App, workspace: &Path, agent: &str) -> Result<Value> {
    let disabled = app.store().disable_agent(workspace, agent)?;
    if !disabled {
        return Err(
            dev_mcp::ToolError::invalid_argument(format!("Agent is not enabled: {agent}")).into(),
        );
    }
    Ok(json!({
        "workspace": workspace,
        "agent": agent,
        "disabled": true,
    }))
}

pub(crate) fn agent_list_json(app: &App, workspace: &Path) -> Result<Value> {
    Ok(json!({ "agents": app.store().list_agents(workspace)? }))
}

pub(crate) fn check_set_json(app: &App, workspace: &Path, def: &CheckDef) -> Result<Value> {
    app.store().set_check(workspace, def.clone())?;
    Ok(json!({ "workspace": workspace, "check": def }))
}

pub(crate) fn check_list_json(app: &App, workspace: &Path) -> Result<Value> {
    Ok(json!({ "checks": app.store().list_checks(workspace)? }))
}

pub(crate) fn check_remove_json(app: &App, workspace: &Path, name: &str) -> Result<Value> {
    let removed = app.store().remove_check(workspace, name)?;
    if !removed {
        return Err(dev_mcp::ToolError::unknown_check(format!("Check not found: {name}")).into());
    }
    Ok(json!({
        "workspace": workspace,
        "name": name,
        "removed": true,
    }))
}

async fn task_create_core(
    app: &App,
    assistant: String,
    kind: TaskKind,
    workspace: PathBuf,
    workspace_exact: bool,
    instructions: Option<String>,
    instructions_file: Option<PathBuf>,
) -> Result<(Task, WakeOutcome)> {
    let instructions = task_instructions(instructions, instructions_file).await?;
    let (task, outcome) = run_app_blocking(app, move |app| {
        let workspace = task_workspace(&app, &assistant, workspace, workspace_exact)?;
        Ok(
            tokio::runtime::Handle::current().block_on(app.create_task(NewTask {
                assistant,
                kind,
                workspace,
                instructions,
            }))?,
        )
    })
    .await?;
    Ok((task, outcome))
}

fn task_workspace(app: &App, assistant: &str, workspace: PathBuf, exact: bool) -> Result<PathBuf> {
    if exact {
        return Ok(workspace);
    }
    Ok(tokio::runtime::Handle::current().block_on(app.project_workspace(assistant, &workspace))?)
}

async fn run_app_blocking<T, F>(app: &App, operation: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(App) -> Result<T> + Send + 'static,
{
    let app = app.clone();
    tokio::task::spawn_blocking(move || operation(app)).await?
}

async fn task_instructions(
    instructions: Option<String>,
    instructions_file: Option<PathBuf>,
) -> Result<String> {
    match (instructions, instructions_file) {
        (Some(text), None) => Ok(text),
        (None, Some(file)) => Ok(tokio::task::spawn_blocking(move || {
            fs::read_to_string(&file).map_err(|err| {
                dev_mcp::ToolError::invalid_argument(format!(
                    "Failed to read the instructions file: {err}"
                ))
            })
        })
        .await??),
        _ => Err(dev_mcp::ToolError::invalid_argument(
            "Specify exactly one of instructions or instructions_file.",
        )
        .into()),
    }
}

pub(crate) async fn task_create_json(
    app: &App,
    assistant: String,
    kind: TaskKind,
    workspace: PathBuf,
    workspace_exact: bool,
    instructions: Option<String>,
    instructions_file: Option<PathBuf>,
) -> Result<Value> {
    let (task, outcome) = task_create_core(
        app,
        assistant,
        kind,
        workspace,
        workspace_exact,
        instructions,
        instructions_file,
    )
    .await?;
    Ok(wake_result_json(&task, &outcome, app.store().state_dir()))
}

pub(crate) async fn task_create_detached_json(
    app: &App,
    assistant: String,
    kind: TaskKind,
    workspace: PathBuf,
    workspace_exact: bool,
    instructions: Option<String>,
    instructions_file: Option<PathBuf>,
) -> Result<(Value, tokio::task::JoinHandle<()>)> {
    let instructions = task_instructions(instructions, instructions_file).await?;
    let (task, outcome, handle) = run_app_blocking(app, move |app| {
        let workspace = task_workspace(&app, &assistant, workspace, workspace_exact)?;
        Ok(
            tokio::runtime::Handle::current().block_on(app.create_task_detached(NewTask {
                assistant,
                kind,
                workspace,
                instructions,
            }))?,
        )
    })
    .await?;
    Ok((
        wake_result_json(&task, &outcome, app.store().state_dir()),
        handle,
    ))
}

pub(crate) const TASK_LIST_MAX_LIMIT: u64 = 500;
pub(crate) const TASK_LIST_RESULT_HEAD_CHARS: usize = 300;

/// Which tasks `task list --state` keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskStateFilter {
    Active,
    Terminal,
    Exact(TaskState),
}

impl TaskStateFilter {
    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "active" => Ok(Self::Active),
            "terminal" => Ok(Self::Terminal),
            other => serde_json::from_value::<TaskState>(Value::String(other.to_string()))
                .map(Self::Exact)
                .map_err(|_| {
                    dev_mcp::ToolError::invalid_argument(format!(
                        "state must be active, terminal or a task state name, got {}",
                        printable(other)
                    ))
                    .into()
                }),
        }
    }

    fn matches(self, state: TaskState) -> bool {
        match self {
            Self::Active => !state.is_terminal(),
            Self::Terminal => state.is_terminal(),
            Self::Exact(exact) => state == exact,
        }
    }
}

/// Options for the compact task list. The default reproduces the full
/// listing exactly.
#[derive(Debug, Clone, Default)]
pub(crate) struct TaskListOptions {
    pub(crate) summary: bool,
    pub(crate) state: Option<TaskStateFilter>,
    pub(crate) limit: Option<u64>,
}

impl TaskListOptions {
    pub(crate) fn parse(summary: bool, state: Option<&str>, limit: Option<u64>) -> Result<Self> {
        let state = state.map(TaskStateFilter::parse).transpose()?;
        if let Some(limit) = limit
            && !(1..=TASK_LIST_MAX_LIMIT).contains(&limit)
        {
            return Err(dev_mcp::ToolError::invalid_argument(format!(
                "limit must be between 1 and {TASK_LIST_MAX_LIMIT}"
            ))
            .into());
        }
        Ok(Self {
            summary,
            state,
            limit,
        })
    }

    /// Apply the state filter, then keep the newest `limit` tasks. Input
    /// and output are oldest first.
    fn select(&self, mut tasks: Vec<Task>) -> Vec<Task> {
        if let Some(filter) = self.state {
            tasks.retain(|task| filter.matches(task.state));
        }
        if let Some(limit) = self.limit {
            let limit = usize::try_from(limit).unwrap_or(usize::MAX);
            let skip = tasks.len().saturating_sub(limit);
            tasks.drain(..skip);
        }
        tasks
    }
}

fn result_head(task: &Task) -> Value {
    match &task.result {
        Some(result) => json!(
            result
                .summary
                .chars()
                .take(TASK_LIST_RESULT_HEAD_CHARS)
                .collect::<String>()
        ),
        None => Value::Null,
    }
}

fn task_summary_value(task: &Task, status: &Value) -> Value {
    let mut summary = serde_json::Map::new();
    for key in [
        "id",
        "assistant",
        "kind",
        "state",
        "workspace",
        "created_at",
        "updated_at",
    ] {
        summary.insert(key.to_string(), status[key].clone());
    }
    for key in [
        "unclaimed_secs",
        "stall_notice",
        "wake_age_secs",
        "stale_wake",
        "stale_wake_after_secs",
    ] {
        if let Some(value) = status.get(key) {
            summary.insert(key.to_string(), value.clone());
        }
    }
    summary.insert(
        "needs_reply".to_string(),
        status.get("needs_reply").cloned().unwrap_or(json!(false)),
    );
    summary.insert("result_head".to_string(), result_head(task));
    Value::Object(summary)
}

pub(crate) fn task_list_json(
    app: &App,
    assistant: Option<&str>,
    options: &TaskListOptions,
) -> Result<Value> {
    let now = unix_now_secs();
    // The store lists oldest first by (created_at, id).
    let tasks = options.select(app.store().list(assistant)?);
    let tasks: Vec<Value> = tasks
        .iter()
        .map(|task| {
            let status = task_status_value(app, task, now)?;
            Ok(if options.summary {
                task_summary_value(task, &status)
            } else {
                status
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({
        "tasks": tasks,
        "corrupt": app.store().corrupt_task_files()?,
    }))
}

pub(crate) fn task_status_json(app: &App, id: &str) -> Result<Value> {
    let task = app.store().get(id)?;
    task_status_value(app, &task, unix_now_secs())
}

fn is_unclaimed_state(state: TaskState) -> bool {
    matches!(state, TaskState::WakeRequested | TaskState::WakeDelivered)
}

// Unclaimed-wake thresholds, all in one place. Both measure how long a task
// has sat in wake_requested or wake_delivered (see wake_state_entered_secs).
//
// STALE_WAKE_*: past this, task_status and task_list set `stale_wake` and the
// human `scv-call task status` / `scv-call task list` output says "not claimed".
// Push modes (mcp_events, routine_webhook, presence_hook) normally claim
// within a minute or two of the wake, so 5 min means the wake landed but the
// assistant never called scv-call. Poll assistants check get_assignment on their
// own schedule, so they get 90 min. Unknown wake strings use the push value.
//
// UNCLAIMED_*_NOTICE_SECS: past this, `stall_notice` appears and
// `scv-call task watch` prints its first notice (and a second at 3x).
const STALE_WAKE_PUSH_SECS: u64 = 5 * 60;
const STALE_WAKE_POLL_SECS: u64 = 90 * 60;
const UNCLAIMED_NOTICE_SECS: u64 = 10 * 60;
const UNCLAIMED_POLL_NOTICE_SECS: u64 = 70 * 60;

fn stale_wake_threshold_secs(wake: &WakeMode) -> u64 {
    match wake {
        WakeMode::Poll => STALE_WAKE_POLL_SECS,
        WakeMode::McpEvents
        | WakeMode::RoutineWebhook
        | WakeMode::GithubComment
        | WakeMode::PresenceHook
        | WakeMode::Unknown(_) => STALE_WAKE_PUSH_SECS,
    }
}

fn unclaimed_threshold_secs(wake: &WakeMode) -> u64 {
    match wake {
        WakeMode::Poll => UNCLAIMED_POLL_NOTICE_SECS,
        _ => UNCLAIMED_NOTICE_SECS,
    }
}

fn is_stale_wake(wake_age_secs: u64, wake: &WakeMode) -> bool {
    wake_age_secs >= stale_wake_threshold_secs(wake)
}

/// Compact age for human output: `45s`, `14m`, `2h14m`, `3d4h`.
fn format_age(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = secs % 86_400 / 3_600;
    let minutes = secs % 3_600 / 60;
    if days > 0 {
        format!("{days}d{hours}h")
    } else if hours > 0 {
        format!("{hours}h{minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        format!("{secs}s")
    }
}

/// Human sentence for a task still waiting in a wake state, e.g.
/// `wake delivered 2h14m ago, not claimed — check the Dot chat`.
fn wake_age_line(task: &Task, wake: &WakeMode, now_secs: u64) -> Option<String> {
    let age = unclaimed_secs_at(task, now_secs)?;
    let event = if task.state == TaskState::WakeDelivered {
        "delivered"
    } else {
        "requested"
    };
    let who = printable(assistant_display_name(&task.assistant));
    let ago = format_age(age);
    Some(if !is_stale_wake(age, wake) {
        format!("wake {event} {ago} ago, waiting for {who} to claim")
    } else if *wake == WakeMode::Poll {
        format!(
            "wake {event} {ago} ago, not claimed — {who} polls on its own schedule; run scv-call task wake {} to retry",
            printable(&task.id)
        )
    } else {
        format!("wake {event} {ago} ago, not claimed — check the {who} chat")
    })
}

fn task_list_human_line(task: &Task, wake: &WakeMode, now_secs: u64) -> String {
    let mut line = format!(
        "{}\t{}\t{}\t{}",
        task.id,
        task.assistant,
        format_task_kind(task.kind),
        human_task_state(task.state)
    );
    if let Some(age) = wake_age_line(task, wake, now_secs) {
        line.push('\t');
        line.push_str(&age);
    }
    line
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn rfc3339_unix_secs(at: &str) -> Option<u64> {
    let (year, month, day, hour, minute, second) = parse_rfc3339_utc(at)?;
    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour.checked_mul(3_600)?)?
        .checked_add(minute.checked_mul(60)?)?
        .checked_add(second)?;
    u64::try_from(secs).ok()
}

/// When the task entered its current wake state: the latest history entry
/// whose target is that state, so a rewake that transitions into
/// WakeRequested restarts the clock.
fn wake_state_entered_secs(task: &Task) -> Option<u64> {
    if !is_unclaimed_state(task.state) {
        return None;
    }
    task.history
        .iter()
        .rev()
        .filter(|change| change.to == task.state)
        .find_map(|change| rfc3339_unix_secs(&change.at))
        .or_else(|| rfc3339_unix_secs(&task.updated_at))
        .or_else(|| rfc3339_unix_secs(&task.created_at))
}

fn unclaimed_secs_at(task: &Task, now_secs: u64) -> Option<u64> {
    let entered = wake_state_entered_secs(task)?;
    Some(now_secs.saturating_sub(entered))
}

fn unclaimed_notice_sentence(task: &Task, wake: &WakeMode, notice_secs: u64) -> String {
    let who = printable(assistant_display_name(&task.assistant));
    let id = printable(&task.id);
    let minutes = notice_secs / 60;
    match wake {
        WakeMode::Poll => format!(
            "{who} has not claimed the task {minutes} min after the wake; the assistant checks on its own schedule or run scv-call task wake {id}"
        ),
        _ => format!(
            "{who} has not claimed the task {minutes} min after the wake; check the {who} chat or run scv-call task wake {id}"
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StallNotice {
    minutes: u64,
    unclaimed_secs: u64,
    text: String,
}

impl StallNotice {
    fn new(task: &Task, wake: &WakeMode, notice_secs: u64, unclaimed_secs: u64) -> Self {
        Self {
            minutes: notice_secs / 60,
            unclaimed_secs,
            text: unclaimed_notice_sentence(task, wake, notice_secs),
        }
    }
}

#[derive(Default)]
struct UnclaimedTracker {
    entered_secs: Option<u64>,
    stage: u8,
}

impl UnclaimedTracker {
    fn take_notices(&mut self, task: &Task, wake: &WakeMode, now_secs: u64) -> Vec<StallNotice> {
        let Some(entered) = wake_state_entered_secs(task) else {
            self.entered_secs = None;
            self.stage = 0;
            return Vec::new();
        };
        if self.entered_secs != Some(entered) {
            self.entered_secs = Some(entered);
            self.stage = 0;
        }
        let elapsed = now_secs.saturating_sub(entered);
        let threshold = unclaimed_threshold_secs(wake);
        let mut notices = Vec::new();
        if self.stage < 1 && elapsed >= threshold {
            self.stage = 1;
            notices.push(StallNotice::new(task, wake, threshold, elapsed));
        }
        let third = threshold.saturating_mul(3);
        if self.stage < 2 && elapsed >= third {
            self.stage = 2;
            notices.push(StallNotice::new(task, wake, third, elapsed));
        }
        notices
    }

    fn awaiting_notices(&self) -> bool {
        self.entered_secs.is_some() && self.stage < 2
    }
}

/// The assistant's wake mode, looked up only for tasks in a wake state.
fn task_wake_mode(app: &App, task: &Task) -> WakeMode {
    if is_unclaimed_state(task.state) {
        app.store()
            .get_assistant(&task.assistant)
            .map(|config| config.wake)
            .unwrap_or(WakeMode::McpEvents)
    } else {
        WakeMode::McpEvents
    }
}

fn task_status_value(app: &App, task: &Task, now_secs: u64) -> Result<Value> {
    task_status_value_at(task, &task_wake_mode(app, task), now_secs)
}

fn task_status_value_at(task: &Task, wake: &WakeMode, now_secs: u64) -> Result<Value> {
    let mut value = serde_json::to_value(task)?;
    if let Some(unclaimed) = unclaimed_secs_at(task, now_secs) {
        value["unclaimed_secs"] = json!(unclaimed);
        value["wake_age_secs"] = json!(unclaimed);
        value["stale_wake"] = json!(is_stale_wake(unclaimed, wake));
        value["stale_wake_after_secs"] = json!(stale_wake_threshold_secs(wake));
        let threshold = unclaimed_threshold_secs(wake);
        let third = threshold.saturating_mul(3);
        let notice_secs = if unclaimed >= third {
            Some(third)
        } else if unclaimed >= threshold {
            Some(threshold)
        } else {
            None
        };
        if let Some(notice_secs) = notice_secs {
            value["stall_notice"] = json!(unclaimed_notice_sentence(task, wake, notice_secs));
        }
    }
    Ok(value)
}

fn task_result_value(task: Task) -> Result<Value> {
    let Task {
        id, state, result, ..
    } = task;
    let result = match state {
        TaskState::Completed => json!(result.context("The completed task has no result.")?),
        TaskState::Failed => match result {
            Some(result) => json!(result),
            None => Value::Null,
        },
        _ => Value::Null,
    };
    Ok(json!({
        "task_id": id,
        "state": state,
        "result": result,
    }))
}

pub(crate) fn task_result_json(app: &App, id: &str) -> Result<Value> {
    let task = app.store().get(id)?;
    task_result_value(task)
}

fn task_wait_value(task: Task) -> Result<Value> {
    let timed_out = !task.state.is_terminal();
    let mut value = task_result_value(task)?;
    value["timed_out"] = json!(timed_out);
    Ok(value)
}

#[cfg(test)]
pub(crate) async fn task_wait_json(app: &App, task_id: &str, timeout_secs: u64) -> Result<Value> {
    if timeout_secs > 600 {
        return Err(
            dev_mcp::ToolError::invalid_argument("timeout_secs must be at most 600").into(),
        );
    }
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        let task = app.store().get(task_id)?;
        let now = Instant::now();
        if task.state.is_terminal() || now >= deadline {
            return task_wait_value(task);
        }
        let next = (now + Duration::from_secs(1)).min(deadline);
        tokio::time::sleep(next - now).await;
    }
}

async fn task_send_json(
    app: &App,
    id: String,
    text: String,
    detached: bool,
) -> Result<(Value, Option<tokio::task::JoinHandle<()>>)> {
    let receipt = run_app_blocking(app, move |app| Ok(app.send_message(&id, text)?)).await?;
    let mut value = json!(receipt);
    if receipt.state == TaskState::WaitingOwner {
        return Ok((value, None));
    }
    // A wake failure must not turn a committed message into a failed send.
    let app = app.clone();
    let wake = tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(app.wake_message(&receipt))
    });
    if detached {
        let handle = tokio::spawn(async move {
            if !matches!(
                wake.await,
                Ok(Ok(
                    WakeOutcome::Delivered { .. } | WakeOutcome::Pending { .. }
                ))
            ) {
                eprintln!("owner message wake failed");
            }
        });
        return Ok((value, Some(handle)));
    }
    value["wake"] = json!(match wake.await {
        Ok(Ok(WakeOutcome::Delivered { .. })) => "delivered",
        Ok(Ok(WakeOutcome::Pending { .. })) => "pending",
        Ok(Ok(WakeOutcome::NoSubscription)) => "no_subscription",
        _ => "failed",
    });
    Ok((value, None))
}

pub(crate) async fn task_wake_json(app: &App, id: &str) -> Result<Value> {
    let id = id.to_string();
    let (task, outcome) = run_app_blocking(app, move |app| {
        Ok(tokio::runtime::Handle::current().block_on(app.rewake(&id))?)
    })
    .await?;
    Ok(wake_result_json(&task, &outcome, app.store().state_dir()))
}

pub(crate) async fn task_wake_detached_json(
    app: &App,
    id: &str,
) -> Result<(Value, tokio::task::JoinHandle<()>)> {
    let id = id.to_string();
    let (task, outcome, handle) = run_app_blocking(app, move |app| {
        Ok(tokio::runtime::Handle::current().block_on(app.rewake_detached(&id))?)
    })
    .await?;
    Ok((
        wake_result_json(&task, &outcome, app.store().state_dir()),
        handle,
    ))
}

const SESSION_INSTRUCTIONS: &str = "Free session opened by the owner. There is no fixed instruction: work on this workspace as the owner directs you in your own chat, using the scv-call tools (read, search, edit, run_command, background processes). Post short progress notes with post_message. Keep the task open between requests; call submit_result only when the owner says the session is finished.";

fn session_instructions(note: Option<&str>) -> String {
    match note {
        Some(note) => format!("{SESSION_INSTRUCTIONS}\n\nOwner note: {note}"),
        None => SESSION_INSTRUCTIONS.to_owned(),
    }
}

fn require_session(app: &App, id: &str) -> Result<()> {
    let task = app.store().get(id)?;
    // Recognize the complete header, so ordinary edit instructions that
    // only share its opening sentence are never cancelled as a session.
    let is_session = task
        .instructions
        .strip_prefix(SESSION_INSTRUCTIONS)
        .is_some_and(|tail| tail.is_empty() || tail.starts_with("\n\nOwner note: "));
    if task.kind != TaskKind::Edit || !is_session {
        return Err(dev_mcp::ToolError::invalid_argument(format!(
            "Task {id} is not a free session; use task cancel to cancel an ordinary task."
        ))
        .into());
    }
    Ok(())
}

pub(crate) fn task_cancel_json(app: &App, id: &str) -> Result<Value> {
    let task = app.cancel(id)?;
    Ok(json!(task))
}

pub(crate) fn relay_status_json(state_dir: &Path) -> Result<Value> {
    let stop = service::relay_stop(state_dir)?;
    relay_status(state_dir, stop.as_ref())
}

fn relay_status(state_dir: &Path, stop: Option<&service::RelayStop>) -> Result<Value> {
    let relay_error = stop.map(|stop| &stop.reason);
    let next_step = stop.map(service::RelayStop::next_step);
    // Without an enrolled account there is nothing to open: `RelayAuth::open`
    // would create a new device key, and a status read must not write state.
    // The same holds for an account file whose device key is gone: the key
    // `open` would create was never enrolled, so this is not a login.
    let origin = match RelayAuth::enrolled_origin(state_dir)? {
        Some(origin) if state_dir.join("relay/device.json").try_exists()? => origin,
        _ => {
            return Ok(json!({
                "logged_in": false,
                "relay_error": relay_error,
                "next_step": next_step,
            }));
        }
    };
    let auth = RelayAuth::open(state_dir, &origin)?;
    match auth.account() {
        Some(account) => {
            let tunnel_id = tunnel_id_for(&account.user_id, &account.channel_id);
            let public_url = relay_public_url(&account.origin, &tunnel_id);
            let device_revoked = stop.is_some_and(|stop| stop.device_revoked);
            Ok(json!({
                "logged_in": !device_revoked,
                "origin": account.origin,
                "user_id": account.user_id,
                "channel_id": account.channel_id,
                "tunnel_id": tunnel_id,
                "url": public_url,
                "relay_error": relay_error,
                "next_step": next_step,
            }))
        }
        None => Ok(json!({
            "logged_in": false,
            "relay_error": relay_error,
            "next_step": next_step,
        })),
    }
}

fn wake_result_json(task: &Task, outcome: &WakeOutcome, state_dir: &Path) -> Value {
    json!({
        "task_id": task.id,
        "state": task.state,
        "task": task,
        "wake": outcome,
        "wake_message": wake_message(outcome),
        "next_step": task_next_step(task, state_dir),
    })
}

fn wake_outcome_exit_code(value: &Value) -> u8 {
    match value
        .get("wake")
        .and_then(|wake| wake.get("outcome"))
        .and_then(Value::as_str)
    {
        Some("delivered" | "pending") => EXIT_OK,
        _ => EXIT_WAKE_WARNING,
    }
}

fn task_result_exit_code(value: &Value) -> u8 {
    match value.get("state").and_then(Value::as_str) {
        Some("completed") => EXIT_OK,
        _ => EXIT_NOT_COMPLETED,
    }
}

fn resolve_presence_base_url(state_dir: &Path, explicit: Option<String>) -> Result<Option<String>> {
    if let Some(url) = explicit {
        return Ok(Some(url.trim_end_matches('/').to_string()));
    }
    let Some(origin) =
        RelayAuth::enrolled_origin(state_dir).context("Failed to look up the relay account")?
    else {
        return Ok(None);
    };
    let auth = RelayAuth::open(state_dir, &origin).context("Failed to open the relay account")?;
    let account = auth
        .account()
        .context("The relay account disappeared during lookup.")?;
    let tunnel_id = tunnel_id_for(&account.user_id, &account.channel_id);
    Ok(Some(
        relay_public_url(&account.origin, &tunnel_id)
            .trim_end_matches('/')
            .to_string(),
    ))
}

fn assistant_command(app: &App, command: AssistantCommand, machine: bool) -> Result<u8> {
    match command {
        AssistantCommand::Register { id, wake } => {
            let wake_mode: WakeMode = wake.into();
            let base = if wake_mode == WakeMode::PresenceHook {
                resolve_presence_base_url(app.store().state_dir(), None)?
            } else {
                None
            };
            let secret = app.store().register_assistant(&id, wake_mode.clone())?;
            let hint = "Enter this approval secret on the MCP client's OAuth approval screen. It is shown only once.";
            if wake_mode == WakeMode::PresenceHook {
                let binding = app.store().ensure_presence_binding(&id)?;
                let guide_url = base
                    .as_deref()
                    .map(|url| format!("{url}/connect/{}", binding.id));
                let hook_url = guide_url.as_deref().map(|url| format!("{url}/hook.sh"));
                let signal_url = guide_url.as_deref().map(|url| format!("{url}/signal"));
                if machine {
                    println!(
                        "{}",
                        json!({
                            "assistant": id,
                            "wake": wake_mode,
                            "approval_secret": secret,
                            "instructions": hint,
                            "binding_id": binding.id,
                            "guide_url": guide_url,
                            "hook_url": hook_url,
                            "signal_url": signal_url,
                        })
                    );
                } else {
                    println!("{hint}\n{secret}");
                    match guide_url {
                        Some(url) => println!("Connection guide: {url}"),
                        None => println!(
                            "Connection path: /connect/{} (run `scv-call assistant connect-link {id} --public-base-url <URL>` for the full URL)",
                            binding.id
                        ),
                    }
                }
            } else if machine {
                println!(
                    "{}",
                    json!({
                        "assistant": id,
                        "wake": wake_mode,
                        "approval_secret": secret,
                        "instructions": hint,
                    })
                );
            } else {
                println!("{hint}\n{secret}");
            }
        }
        AssistantCommand::List => {
            if machine {
                println!("{}", assistant_list_json(app)?);
            } else {
                let assistants = app.store().list_assistants()?;
                if assistants.is_empty() {
                    println!(
                        "No assistants registered. Run `scv-call connect <dot|muse|grokbot|duet|gemini-agent>` to add one."
                    );
                }
                for assistant in assistants {
                    println!(
                        "{}\t{}\tshell {}",
                        assistant.id,
                        format_wake_mode(&assistant.wake),
                        assistant.shell.as_str()
                    );
                }
            }
        }
        AssistantCommand::ConnectLink {
            id,
            reissue,
            revoke,
            public_base_url,
        } => {
            let value = connect_link_json(app, &id, reissue, revoke, public_base_url)?;
            if machine {
                println!("{value}");
            } else if revoke {
                println!(
                    "{id}: Revoked {} connection links",
                    value["revoked"].as_u64().unwrap_or(0)
                );
            } else {
                println!("Guide: {}", value["guide_url"].as_str().unwrap_or_default());
                println!("Hook: {}", value["hook_url"].as_str().unwrap_or_default());
                println!(
                    "Signal: {}",
                    value["signal_url"].as_str().unwrap_or_default()
                );
            }
        }
        AssistantCommand::SetWake { id, wake } => {
            let wake_mode: WakeMode = wake.into();
            let value = assistant_set_wake_json(app, &id, wake_mode.clone())?;
            if machine {
                println!("{value}");
            } else if wake_mode == WakeMode::PresenceHook && value["guide_url"].is_null() {
                println!(
                    "{id}: Wake method set to presence-hook. Run `scv-call assistant connect-link {id} --public-base-url <URL>` to see the link."
                );
            } else if wake_mode == WakeMode::PresenceHook {
                println!("Guide: {}", value["guide_url"].as_str().unwrap_or_default());
                println!("Hook: {}", value["hook_url"].as_str().unwrap_or_default());
                println!(
                    "Signal: {}",
                    value["signal_url"].as_str().unwrap_or_default()
                );
            } else {
                println!("{id}: Wake method set to {}", format_wake_mode(&wake_mode));
            }
        }
        AssistantCommand::SetShell { id, mode } => {
            let mode = match mode {
                cli::ShellArg::On => ShellMode::On,
                cli::ShellArg::Sandboxed => ShellMode::Sandboxed,
                cli::ShellArg::Off => ShellMode::Off,
            };
            let value = assistant_set_shell_json(app, &id, mode)?;
            if machine {
                println!("{value}");
            } else {
                println!("{id}: Shell {}", mode.as_str());
            }
        }
        AssistantCommand::Routine(command) => routine_command(app, command, machine)?,
        AssistantCommand::WakePr(command) => wake_pr_command(app, command, machine)?,
        AssistantCommand::Rules(command) => rules_command(app, command, machine)?,
    }
    Ok(EXIT_OK)
}

pub(crate) fn delegation_status_json(app: &App) -> Result<Value> {
    Ok(json!({ "delegation": app.store().delegation_enabled()? }))
}

pub(crate) fn delegation_set_json(app: &App, enabled: bool) -> Result<Value> {
    app.store().set_delegation(enabled)?;
    delegation_status_json(app)
}

pub(crate) fn rules_show_json(app: &App) -> Result<Value> {
    Ok(json!(app.store().rules()?))
}

fn read_rule_text_file(path: &Path) -> Result<String> {
    fs::read_to_string(path)
        .map_err(|err| {
            dev_mcp::ToolError::invalid_argument(format!(
                "Failed to read the rules file {}: {err}",
                path.display()
            ))
        })
        .with_context(|| format!("rule text file: {}", path.display()))
}

/// `id` None changes the default text (branch must then be None).
pub(crate) fn rules_set_json(
    app: &App,
    id: Option<&str>,
    branch: Option<Option<String>>,
    text: Option<Option<String>>,
) -> Result<Value> {
    if branch.is_none() && text.is_none() {
        return Err(dev_mcp::ToolError::invalid_argument(
            "nothing to change: give a branch or a text, or clear one",
        )
        .into());
    }
    let rules = match id {
        None => {
            if branch.is_some() {
                return Err(dev_mcp::ToolError::invalid_argument(
                    "the default rules have no branch",
                )
                .into());
            }
            let text = text.unwrap_or_default();
            app.store().set_default_rules(text.as_deref())?
        }
        Some(id) => app
            .store()
            .set_assistant_rules(id, scv_call_core::rules::RulesUpdate { branch, text })?,
    };
    Ok(json!(rules))
}

fn rules_command(app: &App, command: RulesCommand, machine: bool) -> Result<()> {
    let changed = matches!(command, RulesCommand::Set { .. });
    let value = match command {
        RulesCommand::Show => rules_show_json(app)?,
        RulesCommand::Set {
            id,
            default: _,
            branch,
            clear_branch,
            text,
            text_file,
            clear_text,
        } => {
            let branch = if clear_branch {
                Some(None)
            } else {
                branch.map(Some)
            };
            let text = if clear_text {
                Some(None)
            } else if let Some(path) = text_file {
                let text = if path == Path::new("-") {
                    std::io::read_to_string(std::io::stdin()).map_err(|err| {
                        dev_mcp::ToolError::invalid_argument(format!(
                            "Failed to read rules from stdin: {err}"
                        ))
                    })?
                } else {
                    read_rule_text_file(&path)?
                };
                Some(Some(text))
            } else {
                text.map(Some)
            };
            rules_set_json(app, id.as_deref(), branch, text)?
        }
    };
    if machine {
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        if changed {
            println!("Assistant rules updated.");
        }
        human::print_rules(&value);
    }
    Ok(())
}

pub(crate) fn routine_set_json(app: &App, id: &str, url: &str, key: &str) -> Result<Value> {
    app.store().set_routine(id, url, key)?;
    routine_show_json(app, id)
}

pub(crate) fn routine_clear_json(app: &App, id: &str) -> Result<Value> {
    let removed = app.store().clear_routine(id)?;
    Ok(json!({"assistant": id, "configured": false, "removed": removed}))
}

pub(crate) fn routine_show_json(app: &App, id: &str) -> Result<Value> {
    match app.store().get_routine(id)? {
        Some(routine) => Ok(json!({"assistant": id, "configured": true, "url": routine.url})),
        None => Ok(json!({"assistant": id, "configured": false})),
    }
}

fn routine_command(app: &App, command: RoutineCommand, machine: bool) -> Result<()> {
    match command {
        RoutineCommand::Set { id, url, key_file } => {
            let key = read_routine_key(&key_file)?;
            let value = routine_set_json(app, &id, &url, &key)?;
            print_routine_value(&id, &value, machine);
        }
        RoutineCommand::Clear { id } => {
            let value = routine_clear_json(app, &id)?;
            if machine {
                println!("{value}");
            } else if value["removed"].as_bool().unwrap_or(false) {
                println!("{id}: Configuration removed");
            } else {
                println!("{id}: Not configured");
            }
        }
        RoutineCommand::Show { id } => {
            let value = routine_show_json(app, &id)?;
            print_routine_value(&id, &value, machine);
        }
    }
    Ok(())
}

pub(crate) fn wake_pr_set_json(app: &App, id: &str, target: &str) -> Result<Value> {
    use scv_call_core::wake_pr::WakePrConfig;
    app.store().get_assistant(id)?;
    app.store()
        .set_wake_pr(id, WakePrConfig::prepare(target)?)?;
    wake_pr_show_json(app, id)
}

pub(crate) fn wake_pr_clear_json(app: &App, id: &str) -> Result<Value> {
    Ok(json!({"assistant": id, "removed": app.store().clear_wake_pr(id)?}))
}

pub(crate) fn wake_pr_show_json(app: &App, id: &str) -> Result<Value> {
    let target = app
        .store()
        .get_wake_pr(id)?
        .map(|config| config.target().to_string());
    Ok(json!({"assistant": id, "configured": target.is_some(), "wake_pr": target}))
}

fn wake_pr_command(app: &App, command: cli::WakePrCommand, machine: bool) -> Result<()> {
    use cli::WakePrCommand;
    let (id, value, cleared) = match command {
        WakePrCommand::Set { id, target } => {
            let value = wake_pr_set_json(app, &id, &target)?;
            (id, value, false)
        }
        WakePrCommand::Clear { id } => {
            let value = wake_pr_clear_json(app, &id)?;
            (id, value, true)
        }
        WakePrCommand::Show { id } => {
            let value = wake_pr_show_json(app, &id)?;
            (id, value, false)
        }
    };
    if machine {
        println!("{value}");
    } else if cleared {
        println!("{id}: Wake PR cleared");
    } else {
        println!(
            "{id}: Wake PR {}",
            value["wake_pr"].as_str().unwrap_or("not configured")
        );
    }
    Ok(())
}

fn read_routine_key(path: &Path) -> Result<String> {
    connect::read_secret_file(path, "routine key")
}

fn print_routine_value(id: &str, value: &Value, machine: bool) {
    if machine {
        println!("{value}");
    } else if let Some(url) = value.get("url").and_then(Value::as_str) {
        println!("{id}\t{url}");
    } else {
        println!("{id}\tNot configured");
    }
}

pub(crate) fn connect_link_json(
    app: &App,
    id: &str,
    reissue: bool,
    revoke: bool,
    public_base_url: Option<String>,
) -> Result<Value> {
    app.store().get_assistant(id)?;
    if revoke {
        let revoked = app.store().revoke_presence_bindings(id)?;
        return Ok(json!({
            "assistant": id,
            "revoked": revoked,
        }));
    }
    let assistant = app.store().get_assistant(id)?;
    if assistant.wake != WakeMode::PresenceHook {
        return Err(dev_mcp::ToolError::invalid_argument(format!(
            "Assistant {id} does not use the presence-hook wake method. Current method: {}.",
            format_wake_mode(&assistant.wake)
        ))
        .into());
    }
    let base = resolve_presence_base_url(app.store().state_dir(), public_base_url)?.ok_or_else(|| {
        dev_mcp::ToolError::invalid_argument(
            "A public base URL is required. Specify --public-base-url or run `scv-call relay login` first.",
        )
    })?;
    let binding = if reissue {
        app.store().reissue_presence_binding(id, None)?
    } else {
        app.store().ensure_presence_binding(id)?
    };
    let guide_url = format!("{base}/connect/{}", binding.id);
    let hook_url = format!("{guide_url}/hook.sh");
    let signal_url = format!("{guide_url}/signal");
    Ok(json!({
        "assistant": id,
        "binding_id": binding.id,
        "guide_url": guide_url,
        "hook_url": hook_url,
        "signal_url": signal_url,
        "created_at": binding.created_at,
        "check_interval_secs": binding.config.check_interval_secs,
        "rewake_secs": binding.config.rewake_secs,
    }))
}

pub(crate) fn assistant_set_wake_json(app: &App, id: &str, wake: WakeMode) -> Result<Value> {
    let base = if wake == WakeMode::PresenceHook {
        resolve_presence_base_url(app.store().state_dir(), None)?
    } else {
        None
    };
    app.store().set_assistant_wake(id, wake.clone())?;
    if wake == WakeMode::PresenceHook {
        if base.is_none() {
            // No relay account yet: the binding exists, and
            // `assistant connect-link --public-base-url` prints its URLs.
            let binding = app.store().ensure_presence_binding(id)?;
            return Ok(json!({
                "assistant": id,
                "wake": wake,
                "binding_id": binding.id,
                "guide_url": null,
                "hook_url": null,
                "signal_url": null,
            }));
        }
        let mut value = connect_link_json(app, id, false, false, base)?;
        value["wake"] = json!(wake);
        Ok(value)
    } else {
        Ok(json!({ "assistant": id, "wake": wake }))
    }
}

fn agent_command(app: &App, command: AgentCommand, machine: bool) -> Result<u8> {
    match command {
        AgentCommand::Enable {
            workspace,
            agent,
            model,
            env_pass,
        } => {
            let def = AgentDef {
                agent: agent.as_str().to_string(),
                model,
                env_pass,
            };
            let value = agent_enable_json(app, &workspace, &def)?;
            if machine {
                println!("{value}");
            } else {
                println!("{}", format_agent_def(&def));
            }
        }
        AgentCommand::Disable { workspace, agent } => {
            let value = agent_disable_json(app, &workspace, &agent)?;
            if machine {
                println!("{value}");
            } else {
                println!("{agent}: Disabled");
            }
        }
        AgentCommand::List { workspace } => {
            if machine {
                println!("{}", agent_list_json(app, &workspace)?);
            } else {
                for agent in app.store().list_agents(&workspace)? {
                    println!("{}", format_agent_def(&agent));
                }
            }
        }
    }
    Ok(EXIT_OK)
}

fn format_agent_def(agent: &AgentDef) -> String {
    let mut parts = vec![agent.agent.clone()];
    if let Some(model) = &agent.model {
        parts.push(format!("model={model}"));
    }
    if !agent.env_pass.is_empty() {
        parts.push(format!(
            "environment variables={}",
            agent.env_pass.join(",")
        ));
    }
    parts.join("\t")
}

async fn task_command(app: &App, command: TaskCommand, machine: bool) -> Result<u8> {
    match command {
        TaskCommand::Create {
            assistant,
            kind,
            workspace,
            workspace_exact,
            instructions,
            instructions_file,
        } => {
            let kind: TaskKind = kind.into();
            if machine {
                let value = task_create_json(
                    app,
                    assistant,
                    kind,
                    workspace,
                    workspace_exact,
                    instructions,
                    instructions_file,
                )
                .await?;
                let code = wake_outcome_exit_code(&value);
                println!("{value}");
                return Ok(code);
            }
            let (task, outcome) = task_create_core(
                app,
                assistant,
                kind,
                workspace,
                workspace_exact,
                instructions,
                instructions_file,
            )
            .await?;
            return Ok(emit_wake_result(
                &task,
                &outcome,
                false,
                app.store().state_dir(),
            ));
        }
        TaskCommand::List {
            assistant,
            summary,
            state,
            limit,
        } => {
            let options = TaskListOptions::parse(summary, state.as_deref(), limit)?;
            if machine {
                println!("{}", task_list_json(app, assistant.as_deref(), &options)?);
            } else {
                let tasks = options.select(app.store().list(assistant.as_deref())?);
                if tasks.is_empty() {
                    if assistant.is_some() || state.is_some() {
                        println!(
                            "No tasks match these filters. Run `scv-call task list` without filters."
                        );
                    } else {
                        println!("No tasks yet. Run `scv-call task create --help` to create one.");
                    }
                }
                let now = unix_now_secs();
                for task in tasks {
                    let wake = task_wake_mode(app, &task);
                    println!("{}", task_list_human_line(&task, &wake, now));
                }
                for corrupt in app.store().corrupt_task_files()? {
                    // Paths arrive escaped from the store; safe to print.
                    println!("Warning: Skipped corrupt task file {corrupt} (file retained).");
                }
            }
        }
        TaskCommand::Status { id } => {
            if machine {
                println!("{}", task_status_json(app, &id)?);
            } else {
                let task = app.store().get(&id)?;
                println!(
                    "{}: {} (assistant={}, kind={})",
                    task.id,
                    human_task_state(task.state),
                    task.assistant,
                    format_task_kind(task.kind)
                );
                let wake = task_wake_mode(app, &task);
                if let Some(line) = wake_age_line(&task, &wake, unix_now_secs()) {
                    println!("{line}");
                }
                for change in task.history {
                    match change.note {
                        // Notes carry wake failure reasons and workspace
                        // errors (file names an assistant can choose), so
                        // escape them like every other remote text.
                        Some(note) => println!(
                            "{}  {} -> {}  {}",
                            change.at,
                            human_task_state(change.from),
                            human_task_state(change.to),
                            printable(&note)
                        ),
                        None => println!(
                            "{}  {} -> {}",
                            change.at,
                            human_task_state(change.from),
                            human_task_state(change.to)
                        ),
                    }
                }
            }
        }
        TaskCommand::Result { id } => {
            if machine {
                let value = task_result_json(app, &id)?;
                let code = task_result_exit_code(&value);
                println!("{value}");
                return Ok(code);
            }
            let task = app.store().get(&id)?;
            let code = result_exit_code(task.state);
            if task.state == TaskState::Failed
                && let Some(result) = &task.result
            {
                let state = human_task_state(task.state);
                match failure_reason(&task) {
                    Some(reason) => {
                        println!(
                            "{}: {state} — {}\n{}",
                            task.id,
                            printable(&reason),
                            printable_lines(&result.summary)
                        );
                    }
                    None => println!("{}: {state}\n{}", task.id, printable_lines(&result.summary)),
                }
                for check in &result.checks {
                    let outcome = format_check_outcome(check.outcome);
                    match &check.detail {
                        Some(detail) => println!(
                            "[{outcome}] {}  {}",
                            printable(&check.name),
                            printable(detail)
                        ),
                        None => println!("[{outcome}] {}", printable(&check.name)),
                    }
                }
                return Ok(code);
            }
            if code != EXIT_OK {
                eprintln!(
                    "{}: {} — No completed result is available.",
                    task.id,
                    human_task_state(task.state)
                );
                return Ok(code);
            }
            let result = task.result.context("The completed task has no result.")?;
            println!(
                "{}: Completed\n{}",
                task.id,
                printable_lines(&result.summary)
            );
            for check in result.checks {
                let outcome = format_check_outcome(check.outcome);
                match check.detail {
                    Some(detail) => println!(
                        "[{outcome}] {}  {}",
                        printable(&check.name),
                        printable(&detail)
                    ),
                    None => println!("[{outcome}] {}", printable(&check.name)),
                }
            }
        }
        TaskCommand::Wake { id } => {
            if machine {
                let value = task_wake_json(app, &id).await?;
                let code = wake_outcome_exit_code(&value);
                println!("{value}");
                return Ok(code);
            }
            let (task, outcome) = app.rewake(&id).await?;
            return Ok(emit_wake_result(
                &task,
                &outcome,
                false,
                app.store().state_dir(),
            ));
        }
        TaskCommand::Cancel { id } => {
            let value = task_cancel_json(app, &id)?;
            if machine {
                println!("{value}");
            } else {
                let id = value.get("id").and_then(Value::as_str).unwrap_or_default();
                let state = human_task_state(serde_json::from_value(value["state"].clone())?);
                let stopped = value
                    .get("stopped_turns")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let unverified = value
                    .get("unverified_turns")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if stopped > 0 || unverified > 0 {
                    println!(
                        "{id}: {state} ({stopped} delegated tasks stopped, {unverified} unverified)"
                    );
                } else {
                    println!("{id}: {state}");
                }
            }
        }
        TaskCommand::Watch {
            id,
            after,
            all,
            assistant,
        } => {
            if assistant.is_some() && !all {
                // clap's `requires` treats a SetTrue flag's default as present.
                Cli::command()
                    .error(
                        clap::error::ErrorKind::MissingRequiredArgument,
                        "the argument '--assistant <ASSISTANT>' requires '--all'",
                    )
                    .exit();
            }
            if all {
                return watch_all::watch_all(app, assistant.as_deref(), machine).await;
            }
            let id = id.context("task watch needs a task id or --all")?;
            return watch_task(app, &id, machine, after.unwrap_or(0)).await;
        }
    }
    Ok(EXIT_OK)
}

const WATCH_POLL_MS: u64 = 250;
const WATCH_TERMINAL_SETTLE: Duration = Duration::from_secs(2);
const WATCH_TERMINAL_POLL_MS: u64 = 50;
const WATCH_CANCEL_SETTLE: Duration = Duration::from_millis(300);
const WATCH_WAKE_FAILED_GRACE: Duration = Duration::from_secs(3);
const WATCH_IDLE_EXIT: Duration = Duration::from_secs(300);

/// Debug builds let tests replace a watch timing constant with an `SCV_CALL_TEST_*_MS` variable
/// so a test that must wait a settle or grace period out does not pay the product value.
/// Release builds always return `default`.
fn watch_test_duration(var: &str, default: Duration) -> Duration {
    if cfg!(debug_assertions)
        && let Some(ms) = std::env::var(var)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    default
}

fn state_dir_arg(state_dir: &Path) -> String {
    if state_dir == default_state_dir().as_path() {
        String::new()
    } else {
        format!(" --state-dir {}", shell_quote(&state_dir.to_string_lossy()))
    }
}

/// Per-task next_step: the concrete task id plus `--state-dir` when the
/// state directory is not the default one.
pub(crate) fn task_next_step(task: &Task, state_dir: &Path) -> String {
    let state_dir_arg = state_dir_arg(state_dir);
    format!(
        "For capable MCP clients, call task_wait for this task_id now; it returns an MCP task immediately and completion is read with tasks/get, never a synchronous MCP wait. For live progress notices, run `scv-call{state_dir_arg} task watch {}` as a background command whose output lines reach you as notifications; exit codes: 0=completed, 3=failed/cancelled/wake_failed, 4=still running (resume with --after <next_cursor>).",
        task.id
    )
}

pub(crate) fn task_get_json(
    app: &App,
    id: &str,
    activity_after: u64,
    messages_after: u64,
) -> Result<Value> {
    let task = app.store().get(id)?;
    let mut value = task_status_value(app, &task, unix_now_secs())?;
    let watch = task_watch_value(app, &task, activity_after)?;
    let messages = app.messages(id, messages_after)?;
    let result = task_result_value(task)?;
    value["task_id"] = result["task_id"].clone();
    value["result"] = result["result"].clone();
    value["lines"] = watch["lines"].clone();
    value["entries"] = watch["entries"].clone();
    if let Some(summary) = watch.get("result_summary") {
        value["result_summary"] = summary.clone();
    }
    value["next_cursor"] = json!({
        "activity": watch["next_cursor"],
        "messages": messages.next_seq,
    });
    value["messages"] = json!(messages.messages);
    value["more"] = json!(messages.more);
    Ok(value)
}

fn task_watch_value(app: &App, task: &Task, after: u64) -> Result<Value> {
    let id = &task.id;
    let offset = usize::try_from(after).unwrap_or(usize::MAX);
    let (mut entries, next_cursor) = app.task_activity_since(id, offset)?;
    let mut result_summary = None;
    if let Some(entry) = fallback_result_entry(task)
        && !entries
            .iter()
            .any(|logged| is_current_result_entry(task, logged))
        && !activity_has_result(app, task)?
    {
        result_summary = Some(entry.text.clone());
        entries.push(entry);
    }
    let clock_offset = local_utc_offset_secs();
    let lines: Vec<String> = entries
        .iter()
        .map(|entry| activity_line(entry, clock_offset))
        .filter(|line| !line.is_empty())
        .collect();
    let mut value = json!({
        "task_id": task.id,
        "assistant": assistant_display_name(&task.assistant),
        "state": format_task_state(task.state),
        "lines": lines,
        "entries": entries,
        "next_cursor": next_cursor,
    });
    if let Some(summary) = result_summary {
        value["result_summary"] = json!(summary);
    }
    Ok(value)
}

// The activity file spans all attempts. A result logged before the most
// recent resume cannot stand in for this attempt's result. Both timestamps
// are generated by now_rfc3339, with equal-length UTC fields.
fn result_is_current(task: &Task, at: &str) -> bool {
    task.history
        .iter()
        .rev()
        .find(|change| change.from == TaskState::Completed && change.to == TaskState::Created)
        .is_none_or(|resume| at >= resume.at.as_str())
}

fn is_current_result_entry(task: &Task, entry: &ActivityEntry) -> bool {
    entry.kind == ActivityKind::Result && result_is_current(task, &entry.at)
}

fn activity_has_result(app: &App, task: &Task) -> Result<bool> {
    let (entries, _) = app.task_activity_since(&task.id, 0)?;
    Ok(entries
        .iter()
        .any(|entry| is_current_result_entry(task, entry)))
}

fn fallback_result_entry(task: &Task) -> Option<ActivityEntry> {
    if !matches!(task.state, TaskState::Completed | TaskState::Failed) {
        return None;
    }
    let result = task.result.as_ref()?;
    Some(ActivityEntry {
        at: result.submitted_at.clone(),
        assistant: task.assistant.clone(),
        kind: ActivityKind::Result,
        text: truncate_chars(
            result.summary.lines().next().unwrap_or_default(),
            MAX_RESULT_ACTIVITY_CHARS,
        ),
    })
}

/// Latest visible activity line after a byte cursor, and the next cursor.
pub(crate) fn latest_activity_line(
    app: &App,
    task_id: &str,
    after: usize,
) -> (Option<String>, usize) {
    let (entries, next_cursor) = match app.task_activity_since(task_id, after) {
        Ok(value) => value,
        Err(_) => return (None, after),
    };
    let offset = local_utc_offset_secs();
    if let Some(line) = entries
        .iter()
        .rev()
        .map(|entry| activity_line(entry, offset))
        .find(|line| !line.is_empty())
    {
        return (Some(line), next_cursor);
    }
    let Some(task) = app.store().get(task_id).ok() else {
        return (None, next_cursor);
    };
    match task.state {
        TaskState::WakeFailed => Some(format!(
            "Wake failed: {}; run task_wake to retry",
            printable(&failure_reason(&task).unwrap_or_else(|| "unknown reason".to_string()))
        )),
        TaskState::Failed => Some(format!(
            "{}  failed: {}",
            printable(assistant_display_name(&task.assistant)),
            printable(&failure_reason(&task).unwrap_or_else(|| "unknown reason".to_string()))
        )),
        _ => None,
    }
    .map_or((None, next_cursor), |line| (Some(line), next_cursor))
}

const EXIT_STILL_RUNNING: u8 = 4;
const EXIT_BROKEN_PIPE: u8 = 141;

async fn watch_task(app: &App, id: &str, machine: bool, after: u64) -> Result<u8> {
    let offset = if machine {
        None
    } else {
        tokio::task::spawn_blocking(local_utc_offset_secs).await?
    };
    let mut cursor = usize::try_from(after).unwrap_or(usize::MAX);
    let idle_limit =
        if cfg!(debug_assertions) && std::env::var_os("SCV_CALL_TEST_WATCH_IDLE_NOW").is_some() {
            Duration::ZERO
        } else {
            WATCH_IDLE_EXIT
        };
    let terminal_settle = watch_test_duration(
        "SCV_CALL_TEST_WATCH_TERMINAL_SETTLE_MS",
        WATCH_TERMINAL_SETTLE,
    );
    let wake_failed_grace = watch_test_duration(
        "SCV_CALL_TEST_WATCH_WAKE_FAILED_GRACE_MS",
        WATCH_WAKE_FAILED_GRACE,
    );
    let mut last_date: Option<String> = None;
    let mut last_state = None;
    let mut latest_result_at: Option<String> = None;
    let mut wake_failed_since: Option<Instant> = None;
    let mut wake_failed_announced = false;
    let mut idle_since = Instant::now();
    let mut terminal_since: Option<Instant> = None;
    let mut unclaimed = UnclaimedTracker::default();
    loop {
        let reader = app.clone();
        let task_id = id.to_owned();
        let ((entries, next), task, wake) = tokio::task::spawn_blocking(move || -> Result<_> {
            let task = reader.store().get(&task_id)?;
            let wake = if is_unclaimed_state(task.state) {
                reader
                    .store()
                    .get_assistant(&task.assistant)
                    .ok()
                    .map(|config| config.wake)
            } else {
                None
            };
            Ok((reader.task_activity_since(&task_id, cursor)?, task, wake))
        })
        .await??;
        cursor = next;
        let got_entries = !entries.is_empty();
        for entry in &entries {
            if entry.kind == ActivityKind::Result
                && latest_result_at.as_ref().is_none_or(|at| entry.at > *at)
            {
                latest_result_at = Some(entry.at.clone());
            }
            if entry.kind == scv_call_app::ActivityKind::State && is_wake_failed_text(&entry.text) {
                wake_failed_announced = true;
            }
            if machine {
                if !print_activity_entry(entry, true, offset)? {
                    return Ok(EXIT_BROKEN_PIPE);
                }
            } else {
                if let Some(date) = local_parts(&entry.at, offset).map(|(date, _)| date)
                    && last_date.as_deref() != Some(date.as_str())
                {
                    if !write_stdout_line(&format!("--- {date} ---"))? {
                        return Ok(EXIT_BROKEN_PIPE);
                    }
                    last_date = Some(date);
                }
                if !print_activity_entry(entry, false, offset)? {
                    return Ok(EXIT_BROKEN_PIPE);
                }
            }
        }
        let now = Instant::now();
        if got_entries || Some(task.state) != last_state {
            idle_since = now;
        }
        if Some(task.state) != last_state {
            last_state = Some(task.state);
            if task.state != TaskState::WakeFailed {
                wake_failed_since = None;
                wake_failed_announced = false;
            }
        }
        if task.state == TaskState::WakeFailed {
            if wake_failed_since.is_none() {
                wake_failed_since = Some(now);
            }
            if !wake_failed_announced
                && !machine
                && wake_failed_since
                    .is_some_and(|since| now.duration_since(since) >= wake_failed_grace)
            {
                let at = task
                    .history
                    .iter()
                    .rev()
                    .find(|change| change.to == TaskState::WakeFailed)
                    .map(|change| change.at.clone())
                    .unwrap_or_else(now_rfc3339);
                if let Some((date, clock)) = local_parts(&at, offset) {
                    if last_date.as_deref() != Some(date.as_str()) {
                        if !write_stdout_line(&format!("--- {date} ---"))? {
                            return Ok(EXIT_BROKEN_PIPE);
                        }
                        last_date = Some(date);
                    }
                    let reason =
                        failure_reason(&task).unwrap_or_else(|| "unknown reason".to_string());
                    if !write_stdout_line(&format!(
                        "{clock} {}  wake failed: {}",
                        printable(assistant_display_name(&task.assistant)),
                        printable(&reason)
                    ))? {
                        return Ok(EXIT_BROKEN_PIPE);
                    }
                }
            }
        }
        let wake_mode = wake.unwrap_or(WakeMode::McpEvents);
        let notices = unclaimed.take_notices(&task, &wake_mode, unix_now_secs());
        if !notices.is_empty() {
            for notice in &notices {
                let line = if machine {
                    stall_event_line(&task, cursor, notice)?
                } else {
                    notice.text.clone()
                };
                if !write_stdout_line(&line)? {
                    return Ok(EXIT_BROKEN_PIPE);
                }
            }
            idle_since = now;
        }
        if task.state.is_terminal() {
            let mut saw_result = latest_result_at
                .as_deref()
                .is_some_and(|at| result_is_current(&task, at));
            let since = *terminal_since.get_or_insert(now);
            let expects_result = task.result.is_some()
                && matches!(task.state, TaskState::Completed | TaskState::Failed);
            let ready = match task.state {
                TaskState::Completed => saw_result || since.elapsed() >= terminal_settle,
                TaskState::Failed if expects_result => {
                    saw_result || since.elapsed() >= terminal_settle
                }
                _ => since.elapsed() >= WATCH_CANCEL_SETTLE,
            };
            if !ready {
                tokio::time::sleep(Duration::from_millis(WATCH_TERMINAL_POLL_MS)).await;
                continue;
            }
            if expects_result && !saw_result {
                let reader = app.clone();
                let task_id = id.to_owned();
                let (all, end) =
                    tokio::task::spawn_blocking(move || reader.task_activity_since(&task_id, 0))
                        .await??;
                if end > cursor {
                    continue;
                }
                saw_result = all
                    .iter()
                    .any(|entry| is_current_result_entry(&task, entry));
            }
            let mut synthetic_summary = None;
            if expects_result
                && !saw_result
                && let Some(entry) = fallback_result_entry(&task)
            {
                synthetic_summary = Some(entry.text.clone());
                if machine {
                    if !print_activity_entry(&entry, true, offset)? {
                        return Ok(EXIT_BROKEN_PIPE);
                    }
                } else {
                    if let Some(date) = local_parts(&entry.at, offset).map(|(date, _)| date)
                        && last_date.as_deref() != Some(date.as_str())
                        && !write_stdout_line(&format!("--- {date} ---"))?
                    {
                        return Ok(EXIT_BROKEN_PIPE);
                    }
                    if !print_activity_entry(&entry, false, offset)? {
                        return Ok(EXIT_BROKEN_PIPE);
                    }
                }
            }
            if machine {
                if !write_stdout_line(&state_event_line(
                    &task,
                    cursor,
                    synthetic_summary.as_deref(),
                )?)? {
                    return Ok(EXIT_BROKEN_PIPE);
                }
            } else if !write_stdout_line(&format!(
                "{}  {}",
                printable(assistant_display_name(&task.assistant)),
                format_task_state(task.state)
            ))? {
                return Ok(EXIT_BROKEN_PIPE);
            }
            return Ok(terminal_exit_code(task.state));
        }
        if let Some(since) = wake_failed_since
            && now.duration_since(since) >= wake_failed_grace
        {
            if machine && !write_stdout_line(&state_event_line(&task, cursor, None)?)? {
                return Ok(EXIT_BROKEN_PIPE);
            }
            return Ok(EXIT_NOT_COMPLETED);
        }
        if idle_since.elapsed() >= idle_limit
            && wake_failed_since.is_none()
            && !unclaimed.awaiting_notices()
        {
            let line = if machine {
                json!({"event":"idle", "task_id":id, "assistant":assistant_display_name(&task.assistant),
                    "state":format_task_state(task.state), "next_cursor":cursor}).to_string()
            } else {
                format!(
                    "{}  still running; resume with: scv-call{} task watch {id} --after {cursor}",
                    printable(assistant_display_name(&task.assistant)),
                    state_dir_arg(app.store().state_dir())
                )
            };
            return Ok(if write_stdout_line(&line)? {
                EXIT_STILL_RUNNING
            } else {
                EXIT_BROKEN_PIPE
            });
        }
        tokio::time::sleep(Duration::from_millis(WATCH_POLL_MS)).await;
    }
}

fn terminal_exit_code(state: TaskState) -> u8 {
    if state == TaskState::Completed {
        EXIT_OK
    } else {
        EXIT_NOT_COMPLETED
    }
}

fn state_event_line(task: &Task, cursor: usize, result_summary: Option<&str>) -> Result<String> {
    let mut value = json!({
        "event": "state",
        "task_id": task.id,
        "assistant": assistant_display_name(&task.assistant),
        "state": format_task_state(task.state),
        "next_cursor": cursor,
    });
    if matches!(task.state, TaskState::WakeFailed | TaskState::Failed)
        && let Some(reason) = failure_reason(task)
    {
        value["reason"] = json!(reason);
    }
    if let Some(summary) = result_summary {
        value["result_summary"] = json!(summary);
    }
    Ok(serde_json::to_string(&value)?)
}

fn stall_event_line(task: &Task, cursor: usize, notice: &StallNotice) -> Result<String> {
    let value = json!({
        "event": "stall",
        "task_id": task.id,
        "assistant": assistant_display_name(&task.assistant),
        "state": format_task_state(task.state),
        "unclaimed_secs": notice.unclaimed_secs,
        "stall_notice": notice.text,
        "next_cursor": cursor,
    });
    Ok(serde_json::to_string(&value)?)
}

pub(crate) fn failure_reason(task: &Task) -> Option<String> {
    if !matches!(task.state, TaskState::WakeFailed | TaskState::Failed) {
        return None;
    }
    task.history
        .iter()
        .rev()
        .find(|change| change.to == task.state)
        .and_then(|change| change.note.clone())
}

fn is_wake_failed_text(text: &str) -> bool {
    text == "wake_failed" || text.starts_with("wake_failed: ")
}

fn write_stdout_line(line: &str) -> Result<bool> {
    use std::io::Write as _;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    match writeln!(out, "{line}").and_then(|()| out.flush()) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Display name for an assistant in watch lines: the platform name for the
/// ids `scv-call connect` registers, otherwise the id itself.
pub(crate) fn assistant_display_name(id: &str) -> &str {
    match id {
        "dot" | "dots" => "Dot",
        "muse" => "Muse",
        "grokbot" | "grok" => "Grokbot",
        "duet" => "Duet",
        "gemini-agent" => "Gemini Agent",
        other => other,
    }
}

/// Local UTC offset in seconds from `date +%z`; None when date is missing or
/// prints an unexpected value, in which case times are shown as UTC with a Z.
fn local_utc_offset_secs() -> Option<i64> {
    static OFFSET: OnceLock<Option<i64>> = OnceLock::new();
    *OFFSET.get_or_init(local_utc_offset_secs_uncached)
}

fn local_utc_offset_secs_uncached() -> Option<i64> {
    let output = std::process::Command::new("date")
        .arg("+%z")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() != 5 {
        return None;
    }
    let sign = match bytes[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let hours: i64 = std::str::from_utf8(&bytes[1..3]).ok()?.parse().ok()?;
    let minutes: i64 = std::str::from_utf8(&bytes[3..5]).ok()?.parse().ok()?;
    Some(sign * (hours * 3600 + minutes * 60))
}

fn parse_rfc3339_utc(at: &str) -> Option<(i64, i64, i64, i64, i64, i64)> {
    let year: i64 = at.get(0..4)?.parse().ok()?;
    let month: i64 = at.get(5..7)?.parse().ok()?;
    let day: i64 = at.get(8..10)?.parse().ok()?;
    let hour: i64 = at.get(11..13)?.parse().ok()?;
    let minute: i64 = at.get(14..16)?.parse().ok()?;
    let second: i64 = at.get(17..19)?.parse().ok()?;
    Some((year, month, day, hour, minute, second))
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Local date (YYYY-MM-DD) and clock (HH:MM:SS, or HH:MM:SSZ when the local
/// offset is unknown) of an RFC 3339 UTC timestamp.
fn local_parts(at: &str, offset_secs: Option<i64>) -> Option<(String, String)> {
    let (year, month, day, hour, minute, second) = parse_rfc3339_utc(at)?;
    let total = hour * 3600 + minute * 60 + second + offset_secs.unwrap_or(0);
    let day_delta = total.div_euclid(86_400);
    let secs = total.rem_euclid(86_400);
    let (ly, lm, ld) = civil_from_days(days_from_civil(year, month, day) + day_delta);
    let date = format!("{ly:04}-{lm:02}-{ld:02}");
    let suffix = if offset_secs.is_none() { "Z" } else { "" };
    let clock = format!(
        "{:02}:{:02}:{:02}{suffix}",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    );
    Some((date, clock))
}

fn state_label(text: &str) -> Option<String> {
    match text {
        "wake_requested" => Some("waking".to_string()),
        "wake_delivered" => Some("wake delivered".to_string()),
        "wake_failed" => Some("wake failed".to_string()),
        "accepted" => Some("claimed the task".to_string()),
        "completed" | "cancelled" => None,
        other => {
            if let Some(reason) = other.strip_prefix("wake_failed: ") {
                Some(format!("wake failed: {reason}"))
            } else if let Some(detail) = other.strip_prefix("wake_delivered: ") {
                Some(format!("wake delivered: {detail}"))
            } else if let Some(detail) = other.strip_prefix("wake_redelivered: ") {
                Some(format!("wake delivered again: {detail}"))
            } else if let Some(detail) = other.strip_prefix("wake_replay_failed: ") {
                Some(format!("wake replay failed: {detail}"))
            } else if let Some(reason) = other.strip_prefix("failed: ") {
                Some(format!("failed: {reason}"))
            } else {
                Some(other.replace('_', " "))
            }
        }
    }
}

pub(crate) fn activity_line(
    entry: &scv_call_app::ActivityEntry,
    offset_secs: Option<i64>,
) -> String {
    activity_line_tagged(entry, offset_secs, None)
}

/// `activity_line` with an optional short task id shown after the speaker,
/// e.g. `19:16:02 Dot [adeccb]  run_command ...` (used by `task watch --all`).
pub(crate) fn activity_line_tagged(
    entry: &scv_call_app::ActivityEntry,
    offset_secs: Option<i64>,
    tag: Option<&str>,
) -> String {
    let at = local_parts(&entry.at, offset_secs)
        .map(|(_, clock)| clock)
        .unwrap_or_else(|| entry.at.clone());
    let tag = tag
        .map(|tag| format!(" [{}]", printable(tag)))
        .unwrap_or_default();
    let who = assistant_display_name(&entry.assistant);
    let what = match entry.kind {
        scv_call_app::ActivityKind::Tool => match entry.text.split_whitespace().next() {
            Some("get_assignment") => return String::new(),
            Some("submit_result") => return String::new(),
            _ => entry.text.clone(),
        },
        scv_call_app::ActivityKind::Message => {
            let label = if entry.assistant == "@owner" {
                format!("Owner{tag}")
            } else {
                format!("{}{tag} said", printable(who))
            };
            return format!("{at} {label}: {}", printable(&entry.text));
        }
        scv_call_app::ActivityKind::State => match state_label(&entry.text) {
            Some(label) => label,
            None => return String::new(),
        },
        scv_call_app::ActivityKind::Result => format!("submitted: {}", entry.text),
    };
    format!("{at} {}{tag}  {}", printable(who), printable(&what))
}

/// Like `printable`, but keeps line breaks of multi-line text such as a
/// submitted summary.
fn printable_lines(text: &str) -> String {
    text.split('\n')
        .map(|line| printable(line.strip_suffix('\r').unwrap_or(line)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Remote assistants write activity text; escape control, bidi and invisible
/// formatting characters so it cannot drive the terminal or split lines.
pub(crate) fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || is_invisible_format(c) {
                c.escape_unicode().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
    )
}

fn print_activity_entry(
    entry: &scv_call_app::ActivityEntry,
    machine: bool,
    offset_secs: Option<i64>,
) -> Result<bool> {
    if machine {
        write_stdout_line(&serde_json::to_string(entry)?)
    } else {
        let line = activity_line(entry, offset_secs);
        if line.is_empty() {
            Ok(true)
        } else {
            write_stdout_line(&line)
        }
    }
}

pub(crate) async fn approver_login_json(
    state_dir: &Path,
    assistant: &str,
    opts: scv_call_approver::LoginOptions,
) -> Result<serde_json::Value> {
    if opts.port == Some(0) {
        return Err(
            dev_mcp::ToolError::invalid_argument("port must be between 1 and 65535").into(),
        );
    }
    scv_call_approver::login(
        state_dir,
        assistant,
        opts,
        &scv_call_approver::ChromeLauncher,
    )
    .await
}

async fn approver_command(state_dir: &Path, command: ApproverCommand, machine: bool) -> Result<u8> {
    let print_human: Option<fn(&Value)> = match &command {
        ApproverCommand::Status => Some(human::print_approver_status),
        ApproverCommand::Allow { .. } => Some(human::print_approver_allow),
        ApproverCommand::Login { .. } => None,
    };
    let value = match command {
        ApproverCommand::Login {
            assistant,
            site,
            url,
            port,
            profile,
        } => {
            let opts = scv_call_approver::LoginOptions {
                site,
                url,
                port,
                profile,
            };
            approver_login_json(state_dir, &assistant, opts).await?
        }
        ApproverCommand::Status => scv_call_approver::status(state_dir)?,
        ApproverCommand::Allow {
            assistant,
            action_contains,
            repo,
        } => scv_call_approver::allow(
            state_dir,
            scv_call_approver::AllowRule {
                assistant,
                action_contains,
                repo,
            },
        )?,
    };
    if machine {
        println!("{value}");
    } else if let Some(print) = print_human {
        print(&value);
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(EXIT_OK)
}

fn check_command(app: &App, command: CheckCommand, machine: bool) -> Result<u8> {
    match command {
        CheckCommand::Set {
            workspace,
            name,
            timeout_secs,
            env_pass,
            argv,
        } => {
            let def = CheckDef {
                name,
                argv,
                timeout_secs,
                env_pass,
            };
            let value = check_set_json(app, &workspace, &def)?;
            if machine {
                println!("{value}");
            } else {
                println!("{}", format_check_def(&def));
            }
        }
        CheckCommand::List { workspace } => {
            if machine {
                println!("{}", check_list_json(app, &workspace)?);
            } else {
                let checks = app.store().list_checks(&workspace)?;
                if checks.is_empty() {
                    println!(
                        "No checks configured for this workspace. Run `scv-call check set --help` to add one."
                    );
                }
                for check in checks {
                    println!("{}", format_check_def(&check));
                }
            }
        }
        CheckCommand::Remove { workspace, name } => {
            let value = check_remove_json(app, &workspace, &name)?;
            if machine {
                println!("{value}");
            } else {
                println!("{name}: Removed");
            }
        }
    }
    Ok(EXIT_OK)
}

fn format_check_def(check: &CheckDef) -> String {
    if check.env_pass.is_empty() {
        format!(
            "{}\t{}s\t{}",
            check.name,
            check.timeout_secs,
            check.argv.join(" ")
        )
    } else {
        format!(
            "{}\t{}s\tenvironment variables={}\t{}",
            check.name,
            check.timeout_secs,
            check.env_pass.join(","),
            check.argv.join(" ")
        )
    }
}

async fn relay_command(
    state_dir: &std::path::Path,
    command: RelayCommand,
    machine: bool,
) -> Result<u8> {
    match command {
        RelayCommand::Login {
            origin,
            new_key,
            force,
        } => {
            let lock = match connect::lock_enrollment(state_dir).await {
                Err(err) if err.is::<connect::LoginBusy>() => {
                    return Ok(connect::report_busy(machine));
                }
                result => result?,
            };
            let (account, service_error) =
                match relay_login(state_dir, &origin, new_key, force, machine, lock).await {
                    Err(err) if machine => {
                        let Some(warning) = err.downcast_ref::<RelayLoginWarning>() else {
                            return Err(err);
                        };
                        let mut error = dev_mcp::error_value(&err);
                        error["warning"] = json!(warning.0);
                        eprintln!("{error}");
                        return Ok(1);
                    }
                    result => result?,
                };
            let tunnel_id = tunnel_id_for(&account.user_id, &account.channel_id);
            let public_url = relay_public_url(&account.origin, &tunnel_id);
            let next_step = service_error
                .as_deref()
                .map(service::service_install_next_step);
            if machine {
                println!(
                    "{}",
                    json!({
                        "origin": account.origin,
                        "user_id": account.user_id,
                        "channel_id": account.channel_id,
                        "tunnel_id": tunnel_id,
                        "url": public_url,
                        "service_error": service_error,
                        "next_step": next_step,
                    })
                );
            } else {
                println!("Logged in (user ID: {})", printable(&account.user_id));
                println!("Tunnel ID: {tunnel_id}");
                println!("Public URL: {public_url}");
                if let Some(error) = &service_error {
                    println!("Service error: {error}");
                    println!("Next step: {}", service::service_install_next_step(error));
                }
            }
            Ok(if service_error.is_some() {
                EXIT_SERVICE_FAILED
            } else {
                EXIT_OK
            })
        }
        RelayCommand::Status => {
            let stop = service::relay_stop(state_dir)?;
            let value = relay_status(state_dir, stop.as_ref())?;
            if machine {
                println!("{value}");
            } else {
                let logged_in = value
                    .get("logged_in")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if logged_in {
                    let origin = value
                        .get("origin")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let user_id = value
                        .get("user_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let channel_id = value
                        .get("channel_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let tunnel_id = value
                        .get("tunnel_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let url = value.get("url").and_then(Value::as_str).unwrap_or_default();
                    println!("Relay server: {origin}");
                    println!("User ID: {}", printable(user_id));
                    println!("Channel ID: {}", printable(channel_id));
                    println!("Tunnel ID: {tunnel_id}");
                    println!("Public URL: {url}");
                }
                if let Some(stop) = stop {
                    println!("Relay error: {}", stop.reason);
                    println!("Next step: {}", stop.next_step());
                } else if !logged_in {
                    println!("No relay account is logged in. Run `scv-call relay login`.");
                }
            }
            Ok(EXIT_OK)
        }
        RelayCommand::Run { port, origin } => {
            relay_run(state_dir, port, origin, machine, true, |_| Ok(())).await
        }
        RelayCommand::Logout { force } => {
            let value = match relay_logout(state_dir, force, machine).await {
                Err(err) if err.is::<connect::LoginBusy>() => {
                    if machine {
                        eprintln!(
                            "{}",
                            json!({
                                "error": {"code": "invalid_argument", "message": LOGOUT_BUSY},
                                "next_step": RETRY_LOGOUT,
                            })
                        );
                    } else {
                        eprintln!("{LOGOUT_BUSY} {RETRY_LOGOUT}");
                    }
                    return Ok(1);
                }
                result => result?,
            };
            if machine {
                println!("{value}");
            } else {
                println!("Logged out of the relay server");
            }
            Ok(EXIT_OK)
        }
    }
}

async fn retire_enrolled_device(state_dir: &Path) -> Result<bool> {
    let Some(origin) = RelayAuth::enrolled_origin(state_dir)? else {
        return Ok(false);
    };
    let auth = RelayAuth::open(state_dir, &origin)?;
    auth.remove_device().await?;
    Ok(true)
}

async fn uninstall_service_for_logout(state_dir: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("Failed to locate the current executable")?;
    let output = tokio::process::Command::new(exe)
        .arg("--state-dir")
        .arg(state_dir)
        .args(["service", "uninstall"])
        .output()
        .await
        .context("Failed to run scv-call service uninstall")?;
    if !output.status.success() {
        bail!(
            "scv-call service uninstall failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

const LOGOUT_BUSY: &str = "Another scv-call login or service install is in progress.";
const RETRY_LOGOUT: &str = "Wait for it to finish, then retry `scv-call relay logout`.";

pub(crate) async fn relay_logout_json(state_dir: &Path, force: bool) -> Result<Value> {
    // The MCP server's stderr is its log, so keep the human warning there.
    match relay_logout(state_dir, force, false).await {
        Err(err) if err.is::<connect::LoginBusy>() => {
            let message = format!("{LOGOUT_BUSY} {RETRY_LOGOUT}");
            Err(dev_mcp::ToolError::invalid_argument(message).into())
        }
        result => result,
    }
}

async fn relay_logout(state_dir: &Path, force: bool, machine: bool) -> Result<Value> {
    // With --json, stderr carries only the one JSON error object; each warning
    // below is already part of the JSON result's warning field.
    let warn = |message: &str| {
        if !machine {
            eprintln!("{message}");
        }
    };
    let _lock = connect::lock_enrollment(state_dir).await?;
    let mut warnings: Vec<String> = Vec::new();
    let server_device_removed = if force {
        warn("Warning: --force left the device registered on the server.");
        warnings.push("server device remains registered".to_string());
        false
    } else {
        match retire_enrolled_device(state_dir).await {
            Ok(removed) => removed,
            Err(err) if relay_remove_already_gone(&err) => {
                warn(&format!(
                    "Warning: The relay device is already absent from the server; continuing local cleanup: {err:#}"
                ));
                warnings.push(
                    "device was already gone from the server (revoked); local state cleaned up"
                        .to_string(),
                );
                true
            }
            Err(err) => {
                return Err(err).context("Failed to revoke the relay device; local state was kept");
            }
        }
    };
    let service_uninstalled = if service::manages_automatically(state_dir) {
        match uninstall_service_for_logout(state_dir).await {
            Ok(()) => true,
            Err(err) => {
                warn(&format!(
                    "Warning: Could not remove scv-call.service; continuing local cleanup: {err:#}"
                ));
                warnings.push(format!("failed to uninstall scv-call.service: {err:#}"));
                false
            }
        }
    } else {
        false
    };
    RelayAuth::forget(state_dir)?;
    let warning = if warnings.is_empty() {
        None
    } else {
        Some(warnings.join("; "))
    };
    Ok(json!({
        "logged_in": false,
        "server_device_removed": server_device_removed,
        "service_uninstalled": service_uninstalled,
        "forced": force,
        "warning": warning,
    }))
}

fn relay_status_warning(machine: bool, message: String) {
    if machine {
        eprintln!("{}", json!({"warning": message}));
    } else {
        eprintln!("{message}");
    }
}

pub(crate) async fn relay_run(
    state_dir: &Path,
    port: u16,
    origin: Option<String>,
    machine: bool,
    show_serve_command: bool,
    mut on_event: impl FnMut(&TunnelEvent) -> Result<()>,
) -> Result<u8> {
    // Check enrollment before `RelayAuth::open`, which creates a device key.
    let no_login = || {
        dev_mcp::ToolError::invalid_argument(
            "No relay account is logged in. Run `scv-call relay login` first.",
        )
    };
    let Some(enrolled) = RelayAuth::enrolled_origin(state_dir)? else {
        return Err(no_login().into());
    };
    let origin = origin.unwrap_or(enrolled);
    let auth = Arc::new(relay_auth_open(state_dir, &origin)?);
    let Some(account) = auth.account() else {
        return Err(no_login().into());
    };
    let cfg = TunnelConfig {
        // The enrolled origin is normalized (no trailing slash).
        origin: account.origin.clone(),
        user_id: account.user_id,
        channel_id: account.channel_id,
        local_port: port,
    };
    let key = auth.key();
    let exe = std::env::current_exe().context("Failed to locate the current executable")?;
    let (tx, mut rx) = tokio::sync::mpsc::channel(32);
    let tunnel_auth = Arc::clone(&auth);
    let tunnel = run_tunnel_with_outcome(cfg, key, tunnel_auth, tx);
    tokio::pin!(tunnel);
    let mut stopped = false;
    // The tunnel may emit its last event (Stopped with its reason) and return
    // in the same poll; keep the result and drain queued events before leaving.
    let mut finished: Option<Result<()>> = None;
    let result = loop {
        let event = if let Some(done) = finished.take() {
            match rx.try_recv() {
                Ok(event) => {
                    finished = Some(done);
                    event
                }
                Err(_) => break done,
            }
        } else {
            tokio::select! {
                result = &mut tunnel => {
                    finished = Some(result.map(|outcome| {
                        stopped |= outcome == TunnelOutcome::Stopped;
                    }));
                    continue;
                }
                event = rx.recv() => match event {
                    Some(event) => event,
                    None => break (&mut tunnel).await.map(|outcome| {
                        stopped |= outcome == TunnelOutcome::Stopped;
                    }),
                },
            }
        };
        on_event(&event)?;
        match event {
            TunnelEvent::Ready { tunnel_id, url } => {
                if let Err(err) = service::mark_relay_ready(state_dir) {
                    relay_status_warning(
                        machine,
                        format!("scv-call: Failed to record relay status: {err:#}"),
                    );
                }
                let base_url = url.trim_end_matches('/');
                let serve_argv = relay_serve_argv(&exe, state_dir, port, base_url);
                let serve_hint = serve_argv
                    .iter()
                    .map(|arg| shell_quote(arg))
                    .collect::<Vec<_>>()
                    .join(" ");
                if machine {
                    println!(
                        "{}",
                        json!({
                            "event": "ready",
                            "tunnel_id": tunnel_id,
                            "url": base_url,
                            "serve_command": serve_hint,
                            "serve_argv": serve_argv,
                        })
                    );
                } else {
                    println!("Relay connected: {base_url}");
                    if show_serve_command {
                        println!("Start the server: {serve_hint}");
                    }
                }
            }
            TunnelEvent::Disconnected { code, reason } => {
                let reason = sanitize_relay_output(&reason);
                if machine {
                    println!(
                        "{}",
                        json!({
                            "event": "disconnected",
                            "code": code,
                            "reason": reason,
                        })
                    );
                } else {
                    match code {
                        Some(code) => eprintln!("Relay disconnected (code: {code}): {reason}"),
                        None => eprintln!("Relay disconnected: {reason}"),
                    }
                }
            }
            TunnelEvent::ReplacementFailed { code, reason } => {
                let reason = sanitize_relay_output(&reason);
                if machine {
                    println!(
                        "{}",
                        json!({
                            "event": "replacement_failed",
                            "code": code,
                            "reason": reason,
                        })
                    );
                } else {
                    match code {
                        Some(code) => eprintln!(
                            "Failed to replace the relay session (code: {code}): {reason}"
                        ),
                        None => eprintln!("Failed to replace the relay session: {reason}"),
                    }
                }
            }
            TunnelEvent::Stopped { reason } => {
                let reason = sanitize_relay_output(&reason);
                if machine {
                    println!(
                        "{}",
                        json!({
                            "event": "stopped",
                            "reason": reason,
                        })
                    );
                } else {
                    eprintln!("Relay stopped: {reason}");
                }
                stopped = true;
            }
        }
    };
    if let Some(error) = auth.permanent_error()
        && let Err(err) = service::record_relay_permanent_error(state_dir, error, &auth.key().kid())
    {
        relay_status_warning(
            machine,
            format!("scv-call: Failed to record relay error state: {err:#}"),
        );
    }
    result?;
    if stopped {
        return Ok(EXIT_RELAY_STOPPED);
    }
    Ok(EXIT_OK)
}

pub(crate) fn relay_auth_open(state_dir: &Path, origin: &str) -> Result<RelayAuth> {
    if reqwest::Url::parse(origin).is_err() {
        return Err(
            dev_mcp::ToolError::invalid_argument("Invalid relay origin: not a valid URL").into(),
        );
    }
    RelayAuth::open(state_dir, origin).map_err(|err| {
        let msg = format!("{err:#}");
        if msg.contains("expected HTTPS relay origin")
            || msg.contains("relay origin differs from enrolled account")
        {
            dev_mcp::ToolError::invalid_argument(format!("Invalid relay origin: {msg}")).into()
        } else {
            err
        }
    })
}

fn relay_remove_already_gone(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<scv_call_relay::auth::PermanentRelayError>(),
            Some(scv_call_relay::auth::PermanentRelayError::DeviceRevoked)
        )
    })
}

#[derive(Debug)]
struct RelayLoginWarning(String);

impl std::fmt::Display for RelayLoginWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub(crate) async fn relay_login(
    state_dir: &Path,
    origin: &str,
    new_key: bool,
    force: bool,
    machine: bool,
    lock: fs::File,
) -> Result<(RelayAccount, Option<String>)> {
    let mut warning = None;
    if new_key && let Err(err) = retire_enrolled_device(state_dir).await {
        let message = if relay_remove_already_gone(&err) {
            format!(
                "Warning: The old relay device is already absent from the server; continuing local key removal: {err:#}"
            )
        } else if force {
            format!(
                "Warning: Could not revoke the old relay device on the server; --force will remove the local key: {err:#}"
            )
        } else {
            return Err(err).context(
                "Could not revoke the old relay device on the server; the local key was kept. To proceed anyway, use --new-key --force.",
            );
        };
        if machine {
            warning = Some(message);
        } else {
            eprintln!("{message}");
        }
    }
    let start = async {
        if new_key {
            RelayAuth::forget(state_dir)?;
        }
        let auth = relay_auth_open(state_dir, origin)?;
        let enrollment = auth.start_enrollment().await?;
        Ok::<_, anyhow::Error>((auth, enrollment))
    }
    .await;
    let (auth, enrollment) = match warning.as_ref() {
        Some(message) => start.context(RelayLoginWarning(message.clone()))?,
        None => start?,
    };
    let device_kid: String = auth.key().kid().chars().take(8).collect();
    if machine {
        let mut event = json!({
            "event": "verification_required",
            "user_code": enrollment.user_code,
            "verification_uri": enrollment.verification_uri,
        });
        if let Some(message) = warning {
            event["warning"] = json!(message);
        }
        eprintln!("{event}");
    } else {
        eprintln!("Open this URL in a browser and enter the code:");
        // Both come from the relay server; never let them drive the terminal.
        eprintln!("  URL: {}", printable(&enrollment.verification_uri));
        eprintln!("  Code: {}", printable(&enrollment.user_code));
        if let Err(error) = open_browser(&enrollment.verification_uri) {
            eprintln!("Could not open the browser automatically: {error}");
        }
        eprintln!("{}", connect::WAITING_BROWSER_NEXT_STEP);
    }
    let mut last_status = if machine {
        None
    } else {
        Some(EnrollmentStatus::WaitingBrowser)
    };
    let account = auth
        .wait_enrollment_with(enrollment, |status| {
            if last_status == Some(status) {
                return;
            }
            last_status = Some(status);
            if machine {
                let mut event = json!({
                    "event": "login_status",
                    "login_state": connect::enrollment_status_name(status),
                    "next_step": connect::enrollment_status_next_step(status, &device_kid, origin),
                });
                if status == EnrollmentStatus::WaitingDevice {
                    event["device_kid"] = json!(device_kid);
                }
                eprintln!("{event}");
            } else {
                eprintln!(
                    "{}",
                    connect::enrollment_status_next_step(status, &device_kid, origin)
                );
            }
        })
        .await?;
    service::clear_relay_stop(state_dir)?;
    drop(lock);
    let service_err = service::after_login_async(state_dir).await;
    Ok((account, service_err))
}

pub(crate) fn open_browser(url: &str) -> std::io::Result<()> {
    // The relay serves its login page over https; a plain-http verification
    // URL comes from a local test relay, which must never open a real browser.
    // `SCV_CALL_BROWSER_CMD` overrides the platform launcher (tests set it to a
    // stub), so no test ever opens a real browser on any OS.
    if !url.starts_with("https://") {
        return Ok(());
    }
    if let Some(program) = std::env::var_os("SCV_CALL_BROWSER_CMD")
        && !program.is_empty()
    {
        ProcessCommand::new(program)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())?;
        return Ok(());
    }
    let mut command = {
        #[cfg(target_os = "macos")]
        {
            let mut command = ProcessCommand::new("open");
            command.arg(url);
            command
        }
        #[cfg(target_os = "windows")]
        {
            let mut command = ProcessCommand::new("cmd");
            command.args(["/C", "start", "", url]);
            command
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let mut command = ProcessCommand::new("xdg-open");
            command.arg(url);
            command
        }
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

fn sanitize_relay_output(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') { ' ' } else { ch })
        .collect()
}

fn relay_serve_argv(
    exe: &std::path::Path,
    state_dir: &std::path::Path,
    port: u16,
    base_url: &str,
) -> Vec<String> {
    let mut argv = vec![
        exe.to_string_lossy().into_owned(),
        "--state-dir".into(),
        state_dir.to_string_lossy().into_owned(),
        "serve".into(),
    ];
    if port != DEFAULT_RELAY_PORT {
        argv.extend(["--bind".into(), format!("127.0.0.1:{port}")]);
    }
    argv.extend(["--public-base-url".into(), base_url.into()]);
    argv
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub(crate) fn relay_public_url(origin: &str, tunnel_id: &str) -> String {
    if let Ok(url) = reqwest::Url::parse(origin)
        && let Some(host) = url.host_str()
    {
        return match url.port() {
            Some(port) => format!("{}://{tunnel_id}.{host}:{port}", url.scheme()),
            None => format!("{}://{tunnel_id}.{host}", url.scheme()),
        };
    }
    format!("https://{tunnel_id}.scv.email")
}

fn emit_wake_result(task: &Task, outcome: &WakeOutcome, machine: bool, state_dir: &Path) -> u8 {
    let code = wake_exit_code(outcome);
    let message = wake_message(outcome);
    if machine {
        println!(
            "{}",
            json!({
                "task_id": task.id,
                "state": task.state,
                "task": task,
                "wake": outcome,
                "wake_message": message,
                "next_step": task_next_step(task, state_dir),
            })
        );
    } else {
        println!("{}  status={}", task.id, human_task_state(task.state));
        if code == EXIT_OK {
            println!("Wake: {message}");
        } else {
            eprintln!("Wake: {message}");
        }
    }
    code
}

pub(crate) fn wake_exit_code(outcome: &WakeOutcome) -> u8 {
    match outcome {
        WakeOutcome::Delivered { .. } | WakeOutcome::Pending { .. } => EXIT_OK,
        WakeOutcome::NoSubscription | WakeOutcome::Failed { .. } => EXIT_WAKE_WARNING,
    }
}

pub(crate) fn wake_message(outcome: &WakeOutcome) -> String {
    match outcome {
        WakeOutcome::Delivered { subscriptions } => {
            format!("Wake delivered, not accepted ({subscriptions} subscriptions)")
        }
        WakeOutcome::Pending { reason } => {
            if reason.is_empty() {
                "Waiting for the assistant to check for the task".to_string()
            } else {
                format!("Waiting for the assistant to check for the task ({reason})")
            }
        }
        WakeOutcome::NoSubscription => "Warning: No subscription; the task is kept.".to_string(),
        WakeOutcome::Failed { reason } => {
            format!("Warning: Wake failed ({reason}); the task is kept.")
        }
    }
}

pub(crate) fn result_exit_code(state: TaskState) -> u8 {
    match state {
        TaskState::Completed => EXIT_OK,
        _ => EXIT_NOT_COMPLETED,
    }
}

pub(crate) fn format_check_outcome(outcome: CheckOutcome) -> &'static str {
    match outcome {
        CheckOutcome::Passed => "Passed",
        CheckOutcome::Failed => "Failed",
        CheckOutcome::NotRun => "Not run",
    }
}

fn format_wake_mode(mode: &WakeMode) -> String {
    match mode {
        WakeMode::McpEvents => "mcp-events".to_string(),
        WakeMode::Poll => "poll".to_string(),
        WakeMode::PresenceHook => "presence-hook".to_string(),
        WakeMode::RoutineWebhook => "routine-webhook".to_string(),
        WakeMode::GithubComment => "github-comment".to_string(),
        // Never print the stored original raw: it can carry terminal
        // escapes. The escaped form stays readable.
        WakeMode::Unknown(raw) => {
            format!("unknown({})", escape_for_log(raw))
        }
    }
}

fn format_task_kind(kind: TaskKind) -> &'static str {
    match kind {
        TaskKind::Review => "Review",
        TaskKind::Edit => "Edit",
    }
}

fn human_task_state(state: TaskState) -> &'static str {
    match state {
        TaskState::Created => "Created",
        TaskState::WakeRequested => "Wake requested",
        TaskState::WakeDelivered => "Wake delivered",
        TaskState::WakeFailed => "Wake failed",
        TaskState::Accepted => "Accepted",
        TaskState::WaitingOwner => "Waiting for owner",
        TaskState::Completed => "Completed",
        TaskState::Failed => "Failed",
        TaskState::Cancelled => "Cancelled",
    }
}

fn format_task_state(state: TaskState) -> &'static str {
    match state {
        TaskState::Created => "created",
        TaskState::WakeRequested => "wake_requested",
        TaskState::WakeDelivered => "wake_delivered",
        TaskState::WakeFailed => "wake_failed",
        TaskState::Accepted => "accepted",
        TaskState::WaitingOwner => "waiting_owner",
        TaskState::Completed => "completed",
        TaskState::Failed => "failed",
        TaskState::Cancelled => "cancelled",
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod dev_mcp_tests;

#[cfg(test)]
mod version_tests;
