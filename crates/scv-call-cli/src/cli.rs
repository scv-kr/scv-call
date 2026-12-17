use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use scv_call_core::{DEFAULT_CHECK_TIMEOUT_SECS, TaskKind, WakeMode};

pub const DEFAULT_RELAY_ORIGIN: &str = "https://scv.email";
pub const DEFAULT_RELAY_PORT: u16 = 8787;

// `task send` and `task messages`, added to the derived `task` subcommand by
// `command()`. A plain comment: a doc comment here would become the help text
// of `task` itself.
#[derive(Debug, Subcommand)]
pub enum Conversation {
    /// Send a message to the assistant working on a task
    Send {
        /// Task id
        id: String,
        /// Message text
        text: String,
    },
    /// Read a task's conversation
    Messages {
        /// Task id
        id: String,
        /// Only messages after this sequence number
        #[arg(long, default_value_t = 0)]
        after_seq: u64,
    },
}

/// The full clap command tree the binary parses (without the version string).
/// Kept free of the rest of the crate so tests can include this file on its own.
pub fn command() -> clap::Command {
    Cli::command().mut_subcommand("task", Conversation::augment_subcommands)
}

#[derive(Debug, Parser)]
#[command(
    name = "scv-call",
    about = "Hand local reviews and edits to remote assistants over MCP (requires Git on PATH)"
)]
pub struct Cli {
    /// State directory (default: SCV_CALL_STATE_DIR, then ~/.scv-call, or .scv-call without HOME)
    #[arg(long, global = true)]
    pub state_dir: Option<PathBuf>,
    /// Print machine-readable JSON
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Register assistants and manage wake modes, shell access, routines and rules
    #[command(subcommand)]
    Assistant(AssistantCommand),
    /// Set up an assistant platform in one step (Dot, Muse, Grokbot, Duet, Gemini Agent)
    Connect {
        /// Assistant platform
        #[arg(value_enum)]
        platform: ConnectPlatformArg,
        /// Assistant id to register (default: the platform name)
        #[arg(long)]
        id: Option<String>,
        /// Issue a new approval key and revoke the assistant's existing tokens
        #[arg(long)]
        new_key: bool,
        /// Routine webhook URL (Grokbot)
        #[arg(long)]
        routine_url: Option<String>,
        /// File holding the routine webhook key, or - for stdin
        #[arg(long, allow_hyphen_values = true)]
        routine_key_file: Option<PathBuf>,
        /// Doorbell pull request in owner/repo#N form (Duet or Gemini Agent)
        #[arg(long)]
        wake_pr: Option<String>,
    },
    /// Control the delegate tool globally (off by default; also requires shell access)
    #[command(subcommand)]
    Delegation(DelegationCommand),
    /// Allow local coding agents (claude, codex) to be delegated to in a workspace
    #[command(subcommand)]
    Agent(AgentCommand),
    /// Create, follow and manage tasks for assistants
    #[command(subcommand)]
    Task(TaskCommand),
    /// Open or close a free session directed from the assistant's chat
    #[command(subcommand)]
    Session(SessionCommand),
    /// Register checks for the task workspace (by default, the assistant clone)
    #[command(subcommand)]
    Check(CheckCommand),
    /// Log in to the scv.email relay that gives this machine a public HTTPS address
    #[command(subcommand)]
    Relay(RelayCommand),
    /// Install and inspect the resident systemd user service
    #[command(subcommand)]
    Service(ServiceCommand),
    /// Replace this binary with the latest release from GitHub and restart the service
    #[command(
        long_about = "Download the latest scv-call release for this machine from github.com/scv-kr/scv-call, check its SHA-256 and replace this executable. A running service that uses this executable is restarted; refresh the assistants' connector tool lists afterwards."
    )]
    Update {
        /// Only report whether a newer release exists
        #[arg(long)]
        check: bool,
    },
    /// Run the OAuth/MCP server in the foreground (debugging; the service normally runs it)
    #[command(
        long_about = "Run the OAuth/MCP server in the foreground. It binds to localhost; the scv.email relay makes it reachable. Normal installs run it through the resident service."
    )]
    Serve {
        /// Address to listen on
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: SocketAddr,
        /// OAuth issuer and MCP resource origin (for example the scv.email
        /// relay URL).
        #[arg(long, value_parser = parse_https_base_url)]
        public_base_url: String,
    },
    /// Run the developer MCP server on stdio for a local coding agent
    Mcp {
        /// Expose setup and administrator tools in addition to everyday tools.
        #[arg(long)]
        admin: bool,
    },
    /// Answer an assistant's in-app approval cards through a browser profile
    #[command(subcommand)]
    Approver(ApproverCommand),
}

#[derive(Debug, Subcommand)]
pub enum ApproverCommand {
    /// Watch an assistant's approval cards and open a browser window to log in
    Login {
        /// Assistant id
        assistant: String,
        /// Assistant site
        #[arg(long, default_value = "muse")]
        site: String,
        /// Page to keep open (for example the thread with the side chats).
        #[arg(long)]
        url: Option<String>,
        /// Chrome remote debugging port
        #[arg(long)]
        port: Option<u16>,
        /// Chrome profile directory to use instead of the scv-call default.
        #[arg(long)]
        profile: Option<PathBuf>,
    },
    /// Show the browser and login state and recently handled cards
    Status,
    /// Add an auto-approval rule (purchase and payment cards always wait for you)
    Allow {
        /// Assistant id
        #[arg(long)]
        assistant: String,
        /// Approve cards whose action contains this text
        #[arg(long)]
        action_contains: String,
        /// Only for this repository (owner/repo)
        #[arg(long)]
        repo: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ConnectPlatformArg {
    /// Dot; `dots` is accepted as the earlier name.
    #[value(name = "dot", alias = "dots")]
    Dots,
    #[value(name = "muse")]
    Muse,
    /// Grokbot; `grok` is accepted as the earlier name.
    #[value(name = "grokbot", alias = "grok")]
    Grok,
    /// Duet; `claude` is accepted as the earlier name.
    #[value(name = "duet", alias = "claude")]
    Duet,
    /// Gemini Agent; `gemini` is accepted as the earlier name.
    #[value(name = "gemini-agent", alias = "gemini")]
    Gemini,
}

#[derive(Debug, Subcommand)]
pub enum AssistantCommand {
    /// Print a new approval key. New assistants default to shell on; rotation preserves the mode
    Register {
        /// Assistant id
        id: String,
        /// How the assistant is woken for a new task
        #[arg(long, value_enum)]
        wake: WakeModeArg,
    },
    /// List registered assistants with their wake modes and shell modes
    List,
    /// Issue or replace a presence-hook link, or revoke an assistant's links
    ConnectLink {
        /// Assistant id
        id: String,
        /// Replace the current link with a new one
        #[arg(long, conflicts_with = "revoke")]
        reissue: bool,
        /// Revoke all presence links for this assistant, regardless of its current wake mode
        #[arg(long, conflicts_with = "reissue")]
        revoke: bool,
        /// Public HTTPS base URL (default: derived from the relay login)
        #[arg(long, value_parser = parse_https_base_url)]
        public_base_url: Option<String>,
    },
    /// Change how an assistant is woken
    SetWake {
        /// Assistant id
        id: String,
        /// How the assistant is woken for a new task
        #[arg(long, value_enum)]
        wake: WakeModeArg,
    },
    /// Change shell access for subsequent requests without stopping running processes
    SetShell {
        /// Assistant id
        id: String,
        /// on: no sandbox (default); sandboxed: confine commands, checks and delegated turns
        /// with Linux Landlock ABI 4+ and seccomp; off: hide run_command, process and delegate
        /// and run registered checks in the sandbox
        #[arg(value_enum)]
        mode: ShellArg,
    },
    /// Configure the routine webhook that wakes an assistant
    #[command(subcommand)]
    Routine(RoutineCommand),
    /// Configure the GitHub pull request that wakes an assistant
    #[command(subcommand)]
    WakePr(WakePrCommand),
    /// Working rules every assignment carries to the assistant
    #[command(subcommand)]
    Rules(RulesCommand),
}

#[derive(Debug, Subcommand)]
pub enum WakePrCommand {
    /// Set the pull request in owner/repo#N form
    Set {
        /// Assistant id
        id: String,
        /// Doorbell pull request in owner/repo#N form
        target: String,
    },
    /// Show the configured pull request
    Show {
        /// Assistant id
        id: String,
    },
    /// Remove the configured pull request
    Clear {
        /// Assistant id
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum DelegationCommand {
    /// Offer the delegate tool to assistants whose shell mode is not off
    On,
    /// Hide and refuse the delegate tool
    Off,
    /// Show whether delegation is on
    Status,
}

#[derive(Debug, Subcommand)]
pub enum RulesCommand {
    /// Show the default rules and every assistant's branch and text
    Show,
    /// Change one assistant's rules, or the default text with --default
    Set {
        /// Assistant id
        #[arg(required_unless_present = "default", conflicts_with = "default")]
        id: Option<String>,
        /// Change the default text that applies to every assistant
        #[arg(long, conflicts_with_all = ["branch", "clear_branch"])]
        default: bool,
        /// The branch the assistant works on
        #[arg(long, conflicts_with = "clear_branch")]
        branch: Option<String>,
        /// Remove the assistant's branch
        #[arg(long)]
        clear_branch: bool,
        /// Rules text
        #[arg(long, conflicts_with_all = ["text_file", "clear_text"])]
        text: Option<String>,
        /// File holding the rules text, or - for stdin
        #[arg(long, allow_hyphen_values = true, conflicts_with = "clear_text")]
        text_file: Option<PathBuf>,
        /// Remove the rules text
        #[arg(long)]
        clear_text: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum RoutineCommand {
    /// Set the routine webhook URL and key
    Set {
        /// Assistant id
        id: String,
        /// Routine webhook URL
        #[arg(long)]
        url: String,
        /// File holding the webhook key, or - for stdin
        #[arg(long, allow_hyphen_values = true)]
        key_file: PathBuf,
    },
    /// Remove the routine webhook
    Clear {
        /// Assistant id
        id: String,
    },
    /// Show the routine webhook URL (the key is never printed)
    Show {
        /// Assistant id
        id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AgentKindArg {
    Claude,
    Codex,
}

impl AgentKindArg {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentKindArg::Claude => "claude",
            AgentKindArg::Codex => "codex",
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum AgentCommand {
    /// Allow a local agent in a workspace
    Enable {
        /// Task workspace directory (by default, the assistant clone)
        #[arg(long)]
        workspace: PathBuf,
        /// Agent to allow
        #[arg(long, value_enum)]
        agent: AgentKindArg,
        /// Model the agent runs with
        #[arg(long)]
        model: Option<String>,
        /// Environment variable name to pass to the agent (repeatable)
        #[arg(long = "env")]
        env_pass: Vec<String>,
    },
    /// Remove a local agent from a workspace
    Disable {
        /// Workspace directory
        #[arg(long)]
        workspace: PathBuf,
        /// Agent name
        #[arg(long)]
        agent: String,
    },
    /// List the local agents allowed in a workspace
    List {
        /// Workspace directory
        #[arg(long)]
        workspace: PathBuf,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ShellArg {
    On,
    Sandboxed,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WakeModeArg {
    #[value(name = "mcp-events")]
    McpEvents,
    #[value(name = "poll")]
    Poll,
    #[value(name = "presence-hook")]
    PresenceHook,
    #[value(name = "routine-webhook")]
    RoutineWebhook,
    #[value(name = "github-comment")]
    GithubComment,
}

impl From<WakeModeArg> for WakeMode {
    fn from(value: WakeModeArg) -> Self {
        match value {
            WakeModeArg::McpEvents => WakeMode::McpEvents,
            WakeModeArg::Poll => WakeMode::Poll,
            WakeModeArg::PresenceHook => WakeMode::PresenceHook,
            WakeModeArg::RoutineWebhook => WakeMode::RoutineWebhook,
            WakeModeArg::GithubComment => WakeMode::GithubComment,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TaskKindArg {
    Review,
    Edit,
}

impl From<TaskKindArg> for TaskKind {
    fn from(value: TaskKindArg) -> Self {
        match value {
            TaskKindArg::Review => TaskKind::Review,
            TaskKindArg::Edit => TaskKind::Edit,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum SessionCommand {
    /// Open an edit task for ongoing work directed in the assistant's chat
    Open {
        /// Assistant id
        #[arg(long)]
        assistant: String,
        /// Use this directory directly, without preparing an assistant clone
        #[arg(long)]
        workspace: PathBuf,
        /// Note shown to the assistant
        #[arg(long)]
        note: Option<String>,
    },
    /// Close a free session (ordinary tasks are not affected)
    Close {
        /// Session task id
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum TaskCommand {
    /// Create a review or edit task and wake the assistant
    Create {
        /// Assistant id
        #[arg(long)]
        assistant: String,
        /// Review blocks file-tool writes and checks but allows enabled shell commands;
        /// edit permits all three
        #[arg(long, value_enum)]
        kind: TaskKindArg,
        /// Git project with origin. Clone into .scv-call/assistants/<id> on first use;
        /// reuse without fetching or resetting on later tasks
        #[arg(long)]
        workspace: PathBuf,
        #[arg(
            long,
            help = "Use the directory directly (including local changes); no clone or origin required"
        )]
        workspace_exact: bool,
        /// Instructions for the assistant
        #[arg(
            long,
            required_unless_present = "instructions_file",
            conflicts_with = "instructions_file"
        )]
        instructions: Option<String>,
        /// File holding the instructions
        #[arg(long)]
        instructions_file: Option<PathBuf>,
    },
    /// List tasks, oldest first
    List {
        /// Only this assistant's tasks
        #[arg(long)]
        assistant: Option<String>,
        /// With --json, show compact entries: id, assistant, kind, state, workspace, times,
        /// needs_reply and the first 300 characters of the result summary
        #[arg(long)]
        summary: bool,
        /// active, terminal, or one exact task state name
        #[arg(long)]
        state: Option<String>,
        /// Keep only the newest N tasks (1..500), still listed oldest first
        #[arg(long)]
        limit: Option<u64>,
    },
    /// Show a task's state and history
    Status {
        /// Task id
        id: String,
    },
    /// Show a task's result (exit code 3 while it is not completed)
    Result {
        /// Task id
        id: String,
    },
    /// Wake the assistant again for a task
    Wake {
        /// Task id
        id: String,
    },
    /// Cancel a task
    Cancel {
        /// Task id
        id: String,
    },
    /// Follow a task's activity live until it finishes
    #[command(
        long_about = "Follow a task's activity live until it finishes. Prints visible activity (local time, assistant names). Exits 0 on completion, 3 on failure, cancellation or wake failure lasting 3 seconds, or 4 after 5 minutes idle (resume with --after). While an unclaimed task awaits stall notices, idle exit is deferred. With --all, follows every active task and new ones, tagging each line with the short task id; never exits on idle, and exits 0 on SIGINT/SIGTERM."
    )]
    Watch {
        /// Task id
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        id: Option<String>,
        /// Cursor to resume from (next_cursor of an earlier watch)
        #[arg(long, conflicts_with = "all")]
        after: Option<u64>,
        /// Follow every active task, then tasks created later, starting from now
        #[arg(long)]
        all: bool,
        /// With --all, follow only this assistant's tasks
        #[arg(long, requires = "all")]
        assistant: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum CheckCommand {
    /// Create or replace a check command
    Set {
        /// Task workspace directory (by default, the assistant clone)
        #[arg(long)]
        workspace: PathBuf,
        /// Check name
        #[arg(long)]
        name: String,
        /// Time limit in seconds
        #[arg(long, default_value_t = DEFAULT_CHECK_TIMEOUT_SECS)]
        timeout_secs: u64,
        /// Environment variable name to pass to the check (repeatable)
        #[arg(long = "env")]
        env_pass: Vec<String>,
        /// Command and arguments, after --
        #[arg(last = true, required = true, num_args = 1..)]
        argv: Vec<String>,
    },
    /// List a workspace's checks
    List {
        /// Workspace directory
        #[arg(long)]
        workspace: PathBuf,
    },
    /// Remove a check
    Remove {
        /// Workspace directory
        #[arg(long)]
        workspace: PathBuf,
        /// Check name
        #[arg(long)]
        name: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum RelayCommand {
    /// Enroll this machine with the relay. If service startup fails, login is saved but exit is 1
    Login {
        /// Relay origin
        #[arg(long, default_value = DEFAULT_RELAY_ORIGIN)]
        origin: String,
        /// Discard the stored device key and account and enroll a new key
        /// (after the relay revoked the key, or to change origin). When the
        /// relay reports the device as already revoked, local deletion
        /// proceeds without --force
        #[arg(long)]
        new_key: bool,
        /// Delete the local key even if removing the device at the relay
        /// fails or cannot be confirmed
        #[arg(long, requires = "new_key")]
        force: bool,
    },
    /// Run the relay tunnel in the foreground (debugging; the service normally runs it)
    Run {
        /// Local port of the OAuth/MCP server
        #[arg(long, default_value_t = DEFAULT_RELAY_PORT)]
        port: u16,
        /// Relay origin (default: the one used at login)
        #[arg(long)]
        origin: Option<String>,
    },
    /// Remove the relay device and local login; already revoked devices allow local cleanup
    Logout {
        /// Skip removing the device at the relay and delete only local state;
        /// the device stays registered at the relay
        #[arg(long)]
        force: bool,
    },
    /// Show local relay enrollment and any recorded relay error, not live tunnel status
    Status,
}

#[derive(Debug, Subcommand)]
pub enum ServiceCommand {
    #[command(hide = true)]
    Run,
    /// Install (or update) and start the service
    Install,
    /// Show the service and relay state
    Status,
    /// Stop and remove the service
    Uninstall,
}

pub fn parse_https_base_url(raw: &str) -> Result<String, String> {
    // Use the same trimmed input for validation and the generated links.
    let raw = raw.trim_ascii();
    let url = reqwest::Url::parse(raw).map_err(|err| err.to_string())?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "expected a public HTTPS base URL (https://host, no user, query or fragment)"
                .to_string(),
        );
    }
    Ok(raw.to_string())
}
