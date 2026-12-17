# scv-call

Call your AI assistants (Dot, Duet, Gemini Agent, Grokbot, Muse) to work on your local repo.

[한국어](README.md) · **English**

Guide and relay: [https://scv.email](https://scv.email)

scv-call lets you hand a coding task — a review or an edit — to a remote
personal assistant (for example Dot, Duet, Gemini Agent, Grokbot or Muse) and
have it work directly in a Git workspace on your own machine, without exposing
that machine to the internet yourself. You create tasks from your terminal or your local
coding agent; the assistant claims them, reads and edits files through MCP
tools, runs the checks you registered, and submits a result you can inspect.

## How it works

```text
you / local coding agent
        │  CLI or stdio MCP (`scv-call mcp`)
        ▼
scv-call service on your machine ── outbound tunnel ──▶ scv.email relay
        │                                                      │
        │  workspace files, Git, checks                        │ HTTPS /mcp
        ▼                                                      ▼
   local Git workspace                              remote assistant app
```

- The resident `scv-call.service` (a systemd user unit) runs a local
  OAuth/MCP server on `127.0.0.1:8787` and keeps an outbound tunnel to the
  scv.email relay, which gives it a public HTTPS address. No inbound port is
  opened on your machine.
- Each assistant is registered separately and authorizes with its own approval
  key (OAuth). A task names one assistant and one workspace directory.
- The assistant's wake mode determines how it learns about new work: MCP
  events, a presence hook, a routine webhook, a GitHub PR comment, or
  polling. It claims the task with `get_assignment` and finishes with
  `submit_result`. A delivered wake is not an answer.
- Both MCP surfaces — the remote assistant server and the local developer
  server — advertise the contract `scv-call-contract/2`. The exact contracts
  are in [docs/spec](docs/spec/000-index.md).

## Requirements

- Linux with a systemd user session (the resident service is a systemd user
  unit; `systemctl --user` must work).
- Rust **1.97.1** to build from source (pinned in `rust-toolchain.toml`), or a
  release binary for Linux x86-64 or AArch64.
- Git on `PATH` for every command, including `serve` and `mcp`. The CLI runs
  `git --version` with a five-second timeout before opening state. Help and
  version output do not need Git. Check the service and MCP client's PATH too.
- For `sandboxed` mode: Linux on x86-64 or AArch64 with Landlock ABI **4**
  or newer (including TCP restrictions) and seccomp filters available.
  Sandboxed launches do not fall back to unrestricted execution.
- A [scv.email](https://scv.email) relay account (created during
  `scv-call relay login`).
- A remote assistant that can connect to a custom MCP server over HTTPS with
  OAuth. Presets exist for Dot (`dot`), Muse (`muse`), Grokbot (`grokbot`),
  Duet (`duet`) and Gemini Agent (`gemini-agent`).
- Optional: a local coding agent that speaks stdio MCP, if you want to create
  and follow tasks from it instead of the CLI. Chrome is only needed for the
  optional approver (see below).

## Install

```sh
rustup toolchain install 1.97.1
cargo +1.97.1 install --git https://github.com/scv-kr/scv-call --locked scv-call-cli
```

With Cargo's default install directory, the binary is installed as
`$HOME/.cargo/bin/scv-call`. If that directory is not on your `PATH`, add it
(e.g. `export PATH="$HOME/.cargo/bin:$PATH"`) before running the examples.
From a local checkout, `cargo install --path crates/scv-call-cli --locked`
uses the pinned toolchain. Alternatively, download the Linux archive for your
architecture from
[GitHub Releases](https://github.com/scv-kr/scv-call/releases), check it
against its `.sha256` file, extract it and put `scv-call` on your `PATH`.

## Update

```sh
scv-call update --check   # report whether a newer release exists
scv-call update           # install it and restart the service
```

`scv-call update` downloads the latest release for Linux x86-64 or AArch64
from GitHub Releases, verifies its SHA-256, checks that the new binary reports
the release version, and then replaces the running executable. A failed step
leaves the installed binary untouched. If the resident service runs that
executable and is active, it is restarted. Afterwards, refresh the
connector's tool list in each assistant app. On other platforms, rerun the
`cargo install` command above with `--force`, then `scv-call service install`
(which restarts the service).

## Quick start

1. **Log in to the relay.** This enrolls this machine as a device, opens your
   browser for approval, and installs and starts the resident service:

   ```sh
   scv-call relay login
   scv-call service status
   ```

   In the browser, enter the verification code printed by the CLI. If the
   browser does not open automatically, open the printed URL yourself. The
   CLI installs the service automatically only for the default state directory;
   for a custom state directory, explicitly run `scv-call --state-dir <path>
   service install` and use the same state directory for subsequent commands.
   There is one service per user, so this replaces any existing unit.

   `service status` should report the unit active with a public relay URL and
   a live relay connection. If login prints a service error and exits 1,
   enrollment is saved; follow the printed next step to start the service.
   Logs: `journalctl --user -u scv-call`.

2. **Connect an assistant.** Pick your platform — `dot` (Dot), `muse`
   (Muse), `grokbot` (Grokbot), `duet` (Duet), or `gemini-agent` (Gemini Agent):

   ```sh
   scv-call connect muse
   ```

   On first registration, the CLI prints `Server URL:`, `Approval key:`,
   `Prompt:`, and the next step (plus `Guide:` for Muse). In the assistant
   app, add the server URL, including `/mcp`, as a custom MCP server and
   approve OAuth with the approval key. For Muse, give it the guide URL to
   install its wake hook, then paste the printed prompt into a chat. For
   Dot, paste the prompt so it subscribes to `task.dispatched`. For Grokbot,
   create a routine webhook in the app and enter its URL and key when the CLI
   prompts, or supply both up front with
   `scv-call connect grokbot --routine-url <URL> --routine-key-file <path>`,
   then paste the printed prompt into Grokbot. A normal rerun does not print an
   existing key; if you lost it, use `--new-key` and reapprove OAuth.

   For Duet or Gemini Agent, use one never-merged draft pull request per assistant
   in a private GitHub repo. Install GitHub CLI and run `gh auth login` as the
   service user. Run `scv-call connect duet --wake-pr 'owner/repo#1'` (or
   `scv-call connect gemini-agent --wake-pr 'owner/repo#2'` for Gemini Agent). Duet
   needs the repo in its agent project and a PR subscription. Gemini Agent needs
   GitHub organization mail routed to the Gmail it reads, **Includes your own
   updates** enabled, and the printed email alert with the actual PR title.
   Without the flag, a new assistant is registered with wake setup pending.

   New assistants start with shell mode `on`. Before assigning work, choose
   the access you intend (see [Security model](#security-model)):

   ```sh
   scv-call assistant list
   scv-call assistant set-shell muse sandboxed  # requires the Linux features above
   ```

3. **Create a task** against a local Git project:

   ```sh
   scv-call task create --assistant muse --kind review \
     --workspace /path/to/repo \
     --instructions "Review the latest committed changes in your checkout."
   scv-call task watch <task_id>
   ```

   By default, `--workspace` names the project, not the assistant's working
   directory. The first task clones the project's `origin` into
   `<project>/.scv-call/assistants/<id>`. It does not copy your working tree
   or unpushed commits. Without a branch rule, Git uses its default checkout.
   With a rule, the clone tracks the matching remote branch if it exists;
   otherwise it creates the branch from `origin/HEAD`, falling back to
   `origin/main` only if that symbolic ref is absent.

   Subsequent tasks reuse the clone **as is**, without fetching, switching
   branches or resetting it. The project still needs a valid `origin`.
   Preparation errors stop creation before any wake; there is no fallback
   to your working tree.

   To review local changes or use a directory you manage yourself, add
   `--workspace-exact` (developer MCP: `workspace_exact: true`).
   `session open` always uses the supplied directory directly.

   `--kind review` blocks file-tool writes and registered checks. Shell
   commands can still modify files unless shell mode is `off`. `--kind edit`
   allows file-tool writes and checks. `task watch` follows the work and prints
   the submitted summary. `scv-call task list`, `task status <id>`,
   `task result <id>`, `task send <id> <text>` (message the assistant),
   `task wake <id>`, and `task cancel <id>` cover the rest of the lifecycle.

4. **Optional: drive it from a local coding agent.** Register the developer
   MCP server once (stdio, never served over HTTP):

   ```sh
   claude mcp add --scope user scv-call -- "$HOME/.cargo/bin/scv-call" mcp
   ```

   or the equivalent `mcpServers` entry in any MCP client config, with
   `command` set to the binary path and `args: ["mcp"]`.

## The two MCP servers

| Server | Who connects | Transport | Tools |
| --- | --- | --- | --- |
| Remote assistant server | The remote assistant app | HTTPS `/mcp` via the relay | 11 with shell off; otherwise 13 (14 with delegation on) |
| Developer server (`scv-call mcp`) | Your local coding agent | stdio | 8 everyday tools |
| Developer server, admin (`scv-call mcp --admin`) | A trusted local setup context | stdio | 16 tools (8 everyday + 8 admin) |

**Remote assistant tools:** `get_assignment`, `list_dir`, `read_files`,
`search_files`, `glob_files`, `git` (`status`/`diff`/`fetch`/`push`/`pr_create`), `write_file`,
`edit_file`, `run_check`, `run_command`, `process` (`list`/`read`/`kill`),
`post_message`, and `submit_result` — plus `delegate` when delegation is on.
Shell mode `off` removes `run_command`, `process` and `delegate`.
Every tool except `get_assignment` requires the `task_id` of a task that
assistant has claimed.

**Developer everyday tools:** `task_create`, `task_list`, `task_get`,
`task_wait`, `task_send`, `task_wake`, `task_cancel`, and `session`
(`open`/`close`). `task_wait` requires MCP task support in the client and
returns a task handle immediately; read progress and the result with
`tasks/get`. Without MCP task support, poll `task_get`.

**Admin tools** (only with `--admin`, for a trusted setup context):
`assistant`, `routine`, `rules`, `check`, `agent`, `approver`, `relay`, and
`service`, each taking an `action`. Register this as a separate MCP entry
(e.g. `scv-call-admin` with `args: ["mcp", "--admin"]`). The everyday server
rejects these names as unknown. This limits the published MCP surface; it is
not OS authorization — anyone who can run the binary locally can pass
`--admin`.

## Checks

Register checks against the **actual task workspace** (`task.workspace`), not
the parent project. For the default setup, use the clone once it exists.
For an exact workspace or a free session, use the supplied directory.

```sh
ws=/path/to/repo/.scv-call/assistants/muse
scv-call check set --workspace "$ws" --name test -- cargo test
scv-call check list --workspace "$ws"
# To remove it later:
# scv-call check remove --workspace "$ws" --name test
```

The assistant runs them by name with `run_check`; it cannot substitute its own
argv. `--timeout-secs` defaults to 600 (maximum 3600). At submission, the
server replaces reports for registered checks with its own evidence. A pass
counts only if the workspace, write generation and definition are current.
Run checks after edits and shell commands.

## Delegation

Delegation lets a remote assistant hand a claimed edit task to a local coding
agent (`claude` or `codex`) running on your machine. It is **off by default**
and controlled only from the CLI — no MCP client can turn it on:

```sh
scv-call delegation status   # show the switch
scv-call delegation on       # offer delegate when shell mode permits it
ws=/path/to/repo/.scv-call/assistants/muse
scv-call agent enable --workspace "$ws" --agent claude
scv-call agent list --workspace "$ws"
# To disable it later:
# scv-call agent disable --workspace "$ws" --agent claude
# scv-call delegation off
```

Starting a turn requires the global switch, shell mode `on` or `sandboxed`
and an agent enabled for that task's workspace. Follow-up turns also use
the current workspace configuration and shell mode.

## Security model

- **What an assistant can do:** only within a task you created, only in that
  task's workspace through the file tools, and only the tools above. Review
  tasks reject file-tool writes and registered checks. If shell commands are
  enabled, review is **not** read-only: `workspace_unchanged` compares the
  workspace at claim and submission, not every intervening change.
  Edit tasks may also write files through the file tools (never inside
  `.git`) and run your registered checks.
- **What it cannot do:** reach files outside the task workspace through the
  file tools (relative paths only; symlink parents and targets are rejected),
  create tasks, register assistants or checks, change rules, or turn on
  delegation. Those are CLI/admin operations on your machine.
- **Repository content:** the built-in Git status/diff/snapshot paths do not
  run filter drivers configured in a workspace repository (or its
  submodules), even when an attribute file assigns them; a driver whose
  name cannot be neutralised makes those paths fail instead. This does not
  restrict shell commands below.
- **Public OAuth page:** consent CSRF tokens are kept in memory only, so
  unauthenticated authorize requests and failed consent submissions do not
  rewrite the OAuth state file on disk; restarting the service only
  invalidates a consent page that is still open.
- **Per-assistant shell mode:** `scv-call assistant set-shell <id> <on|sandboxed|off>`.
  `assistant list` shows the setting. Changes apply to subsequent requests,
  not processes already running. Rotating the approval key preserves the mode.
  - `on` (default): commands, registered checks and delegated agents run as
    your user without the scv-call sandbox.
  - `off`: hides and refuses `run_command`, `process` and `delegate`. Registered
    checks still run on edit tasks, inside the same sandbox as `sandboxed`.
  - `sandboxed`: same tools as `on`. Landlock and seccomp apply to shell
    commands, checks and delegated turns. The workspace is writable; selected
    system and toolchain paths remain readable. Temporary files are per task;
    home and caches are shared within the workspace. TCP connections are
    limited to ports 80 and 443, TCP binds are denied and UDP remains
    available. This is not offline mode. See [Workspace](docs/spec/004-workspace.md#commands-and-background-processes).
- **Environment:** the base allowlist is `PATH`, `HOME`, `USER`, `LANG`,
  `LC_ALL` and `TMPDIR`. Checks and agents also receive configured `--env`
  names. The sandbox overrides home, temporary and cache locations.
- **Where state lives:** `~/.scv-call` by default (override with
  `--state-dir` or `$SCV_CALL_STATE_DIR`). It holds relay credentials, OAuth
  tokens, assistant registrations, tasks, check definitions, and rules, in a
  `0700` directory with `0600` files on Unix. Keep it private and out of
  backups you share.
- **What is shared:** task instructions, content read through MCP, and
  command output can reach the assistant provider through the relay.
  Unsandboxed commands can read other files accessible to your user,
  including the state directory. Approval keys are printed at issuance
  and stored only as hashes; enter the key only on
  the OAuth approval page, not in the assistant chat.
- **Approval keys:** `scv-call connect <platform> --new-key` rotates an
  assistant's key and revokes its existing OAuth tokens. Before uninstalling
  or resetting a machine, run `scv-call relay logout` so the device is
  retired at the relay.

## Troubleshooting

- **Sandbox unavailable:** check the host requirements above. A missing
  Landlock capability can surface as `sandbox_unavailable` for `run_command`,
  `not_run` for a check, or a failed delegated turn. `task watch` can show
  best-effort `boundary denied:` notices from finished foreground commands
  and checks; these are not a complete audit log.
- **Service not running / no public URL:** `scv-call service status`, then
  `journalctl --user -u scv-call`. `scv-call service install` (re)installs
  and restarts the unit; `scv-call service uninstall` removes it. If you are
  not logged in to the relay yet, run `scv-call relay login` first — the
  service cannot start without an enrolled device.
- **Assistant never claims the task:** check the wake mode matches the
  platform (`scv-call assistant list`); re-run `scv-call connect <platform>`
  and confirm the assistant app still has the server connected and the
  `Prompt:` pasted. `scv-call task wake <id>` retries delivery;
  `scv-call task watch <id>` shows wake failures and their reasons.
- **Duet's doorbell stopped waking it:** resubscribe to the draft PR.
- **Gemini Agent is not receiving doorbell mail:** verify GitHub's organization
  custom routing, **Includes your own updates**, and the alert's sender and
  subject. If posting failed, check `gh auth status --hostname github.com` as
  the service user. For a changed executable path, rerun `assistant wake-pr set`.
- **Assistant sees old or missing tools:** refresh the connector's tool list
  in the assistant app. Both surfaces speak `scv-call-contract/2`; a client
  that cached an older list will offer tool names the server no longer has.
- **`task_wait` fails immediately:** your local MCP client does not support
  MCP tasks. Poll `task_get` instead, or use `scv-call task watch <id>`.
- **OAuth approval fails:** the key may have been rotated. Re-run
  `scv-call connect <platform> --new-key` and approve with the new
  `Approval key:`.
- **Relay login waits for another device:** an old device is still enrolled.
  Approve from that device, or retire it with `scv-call relay logout` there.
  `scv-call relay login --new-key` enrolls a fresh device key.

## CLI reference

Global flags: `--state-dir <path>` and `--json`. For commands with a JSON
output mode, results go to stdout and runtime errors use
`{"error":{"code":"<code>","message":"<text>"}}` on stderr. Argument
parsing errors are printed as text, and `mcp` uses its own stdio protocol.

```sh
# Assistants and connection
scv-call assistant wake-pr set <id> <owner/repo#N>
scv-call assistant wake-pr show <id>
scv-call assistant wake-pr clear <id>
scv-call connect <dot|muse|grokbot|duet|gemini-agent> [--id <id>] [--new-key] \
  [--routine-url <URL>] [--routine-key-file <path|->] [--wake-pr <owner/repo#N>]
# Registering an existing id rotates its key. Use set-wake to change only the wake mode.
scv-call assistant register <id> --wake <mcp-events|poll|presence-hook|routine-webhook|github-comment>
scv-call assistant list
scv-call assistant set-wake <id> --wake <mode>
scv-call assistant set-shell <id> <on|sandboxed|off>
scv-call assistant connect-link <id> [--reissue|--revoke] [--public-base-url <https://...>]
scv-call assistant routine set <id> --url <URL> --key-file <path|->
scv-call assistant routine show <id>
scv-call assistant routine clear <id>

# Working rules carried with every assignment (default text, per-assistant
# branch and text; at most 8 KiB of text). Rules apply to all of an
# assistant's tasks in every workspace: with a branch rule, submit_result
# warns "Branch mismatch" in a workspace checked out on another branch.
scv-call assistant rules show
scv-call assistant rules set <id> [--branch <name>|--clear-branch] \
  [--text <text>|--text-file <path|->|--clear-text]
scv-call assistant rules set --default [--text <text>|--text-file <path|->|--clear-text]

# Tasks and sessions
scv-call task create --assistant <id> --kind <review|edit> --workspace <path> [--workspace-exact] \
  (--instructions <text> | --instructions-file <path>)
scv-call task list [--assistant <id>] [--summary] [--state <active|terminal|state>] [--limit <N>]
scv-call task status <id>
scv-call task result <id>
scv-call task send <id> <text>
scv-call task messages <id> [--after-seq <S>]
scv-call task wake <id>
scv-call task cancel <id>
scv-call task watch <id> [--after <cursor>]
scv-call task watch --all [--assistant <id>]
scv-call session open --assistant <id> --workspace <dir> [--note <text>]
scv-call session close <task_id>

# Checks, delegation, local agents
scv-call check set --workspace <path> --name <name> [--timeout-secs <N>] [--env <NAME>]... -- <argv>...
scv-call check list --workspace <path>
scv-call check remove --workspace <path> --name <name>
scv-call delegation on|off|status
scv-call agent enable --workspace <path> --agent <claude|codex> [--model <model>] [--env <NAME>]...
scv-call agent disable --workspace <path> --agent <name>
scv-call agent list --workspace <path>

# Relay and resident service
scv-call relay login [--origin <URL>] [--new-key [--force]]
scv-call relay status
scv-call relay logout [--force]
scv-call service install
scv-call service status
scv-call service uninstall
scv-call update [--check]

# Approver (optional; approves an assistant's own in-app approval cards
# through a Chrome profile you log in to; Muse only)
scv-call approver login <assistant> [--site muse] [--url <URL>] [--port <P>] [--profile <dir>]
scv-call approver status
scv-call approver allow --assistant <id> --action-contains <text> [--repo <owner/repo>]

# Manual debugging (normal installs use the resident service)
scv-call relay run [--port <N>] [--origin <URL>]
scv-call serve [--bind 127.0.0.1:8787] --public-base-url <https://...>
```

For `task list --limit <N>`, use a value from 1 to 500.

`task watch` prints visible activity as it happens and exits 0 on completion,
3 on failure, cancellation or persistent wake failure, and 4 after 5 minutes
idle (resume with `--after <cursor>`). Idle exit waits for pending stall
notices. `task watch --all` follows active and newly created tasks without
an idle timeout. With `--json`, watch prints activity entries and events
with resumable cursors for individual tasks.

Exit codes: `0` success, `1` runtime error, `2` wake warning (task kept) or
usage error, `3` task incomplete (`task result`) or failed/cancelled
(`task watch`), and `4` relay stopped (`relay run`) or watch idle timeout
(`task watch`). A broken output pipe during watch returns `141`.

## Documentation

- [Spec index](docs/spec/000-index.md) — the current contracts for the remote
  and developer MCP servers, relay client, workspace, checks, service and
  onboarding, wake delivery, delegation, and the approver.

## Contact and license

Questions and security reports: **help@scv.kr** (see [SECURITY.md](SECURITY.md)).
scv-call is licensed under the [MIT License](LICENSE).
