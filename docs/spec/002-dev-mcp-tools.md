# 002 Developer MCP Tools

> **Status:** Accepted
> **Last Reviewed:** 2026-12-17

## Purpose And Scope

This contract covers the developer-facing stdio MCP server launched by `scv-call mcp` (`crates/scv-call-cli/src/main.rs:124`, `crates/scv-call-cli/src/dev_mcp.rs:177`), used by local coding CLIs to manage tasks, assistants, checks, delegated agents, relay state, and the resident service. It does not cover the [assistant-facing HTTP MCP server](001-remote-mcp-server.md). See the [README](../../README.md) for context.

## Contract

### Contract stability

These compatibility rules apply to the remote HTTP MCP server, developer stdio
MCP server, and documented CLI `--json` payloads. The two MCP servers advertise
`scv-call-contract/2` in `initialize.instructions`; `serverInfo.version` is the
crate version, and `protocolVersion` is the MCP protocol version. Neither
substitutes for the tool contract marker.

- Within a contract version, additions may introduce tools, optional inputs,
  or output fields while preserving existing behavior for callers that do not
  use them. Removing or renaming a tool or field, changing its type or meaning,
  or making an optional input required is breaking. A breaking MCP change
  requires a new contract marker and a note in the affected spec. The v2
  consolidation changed both tool catalogs without requiring equivalent CLI
  command changes.
- MCP tool-level failures set `isError: true` with an `error.code` and
  `error.message` in the JSON payload. Use the codes documented for the
  relevant surface; do not parse messages or diagnostic detail. This is
  separate from JSON-RPC protocol errors.
- Preserve the documented CLI JSON fields, types, and meanings under the same
  additive rule. Some operations share payload builders (for example
  `task_list_json`); CLI output is not an MCP envelope. An operation can
  also have distinct transport behavior, such as the CLI `task send`
  waiting for a wake outcome while its developer MCP counterpart queues
  it. Human-readable console text is not a machine interface.
- Contract tests compare actual `tools/list` results and normalized per-tool
  examples to committed fixtures in each crate's `tests/contract/` directory.
  The developer tests cover both everyday and admin catalogs; the remote
  tests additionally pin the remote tool error-code list. Review any
  intentional fixture updates in the same change as the interface change.
  The fixtures detect drift; they do not classify changes as compatible.

Evidence: `scv-call-server/src/lib.rs` (`initialize`, `ToolFailure` and
`tool_error_codes`), `scv-call-cli/src/dev_mcp.rs` (`CONTRACT`,
`initialize_result`, `tool_result` and `error_payload`), and
`scv-call-cli/src/main.rs` (`main`, `task_list_json` and task send).
The test entry points are `scv-call-server/tests/contract.rs`,
`scv-call-cli/tests/dev_mcp_contract.rs`, and
`scv-call-cli/tests/human_output_json_contract.rs`.

### Stdio transport, lifecycle and versions

`scv-call mcp` speaks newline-delimited JSON-RPC 2.0 over stdin/stdout (`crates/scv-call-cli/src/dev_mcp.rs:188-383`). Each input line is capped at 4 MiB (`MAX_LINE_BYTES`, `dev_mcp.rs:45`); oversized lines, invalid UTF-8, or malformed JSON return `-32700` (`Parse error`, `dev_mcp.rs:228-264`). Non-object payloads, missing or non-string `method` values and requests with an invalid `id` (neither string nor number) or `jsonrpc != "2.0"` return `-32600` (`Invalid Request`, `dev_mcp.rs:479-508`). An object with a string method but no `id` is treated as a notification before the version check.

Supported protocol versions advertised on `initialize`: `2026-07-28`, `2025-11-25`, `2025-06-18`, `2025-03-26`, `2024-11-05`, falling back to `2025-03-26` (`dev_mcp.rs:36-42, 692-706`). `server/discover` advertises `supportedVersions: ["2026-07-28"]`, server capabilities, `_meta["io.modelcontextprotocol/serverInfo"]`, and `instructions` containing `scv-call-contract/2` (`dev_mcp.rs:35, 709-721, 741-757`). Server capabilities declare `tools: {}`, `tasks: {list: {}, cancel: {}, requests: {tools: {call: {}}}}`, and `extensions: {"io.modelcontextprotocol/tasks": {}}` (`dev_mcp.rs:723-739`).

Legacy requests (`tools/*` and `tasks/*` without modern `_meta["io.modelcontextprotocol/protocolVersion"]` or `_meta["io.modelcontextprotocol/clientCapabilities"]`) require prior `initialize` and otherwise fail with `-32002` (`server not initialized`, `dev_mcp.rs:280-285, 573-576, 760-772`). `ping`, `initialize`, and `server/discover` are allowed before initialization. The first request triggers a one-shot background resident-service autostart (`dev_mcp.rs:275-279`). `initialize` is handled inline. Up to 16 other concurrent in-flight requests are accepted (`MAX_IN_FLIGHT`, `dev_mcp.rs:46`); excess requests fail with `-32000` (`busy`, `dev_mcp.rs:314-319`), and duplicate in-flight request IDs fail with `-32600` (`duplicate request id`, `dev_mcp.rs:290-297`). `notifications/cancelled` aborts a matching in-flight request by `requestId` (`dev_mcp.rs:270-273, 515-528`). Modern responses attach `resultType: "complete"` (unless already set) plus `ttlMs: 0, cacheScope: "private"` on `server/discover` and `tools/list` (`dev_mcp.rs:592-608, 667-676`).

On normal stdin EOF, in-flight requests and the background task scheduler stop, detached wake handles are joined for up to 2 s (`WAKE_SHUTDOWN_TIMEOUT_SECS`, `dev_mcp.rs:54, 368-376, 2409-2419`), and persisted MCP task records stay resumable on the next server process (`dev_mcp.rs:156-188, 1669-1759`). On stdin read error or early stdout writer exit, in-flight work and detached wakes abort and the process exits with an error (`dev_mcp.rs:348-366`).

### Everyday and setup/admin tools

`scv-call mcp` advertises eight everyday tools. `scv-call mcp --admin` advertises those eight plus eight grouped setup/admin tools. Default `initialize` and `server/discover` do not advertise setup tools. In default mode calls to admin names are rejected as unknown (`invalid_argument`), including read-only admin actions. The same registry gates listing and dispatch. This is not OS authorization.

`scv-call-contract/2` removes the earlier flat tool names and hyphenated aliases. Existing CLI commands are unchanged. Grouped tools require `action`; the schema selects the arguments per action and runtime validation rejects unrelated keys. Admin action responses are unchanged. The contract suite pins both tool lists and per-operation output shapes. Delegation mode is CLI-only.

**Breaking workspace default:** `task_create` now treats `workspace` as the project for every assistant. Existing clients that manage their own workspaces must pass `workspace_exact: true` (CLI `task create --workspace-exact`) to retain the previous behavior. The default is `false`. Session open still uses the supplied directory directly.

Project mode requires a Git working tree with an `origin`. The canonical project path must not be at or below a `.scv-call` directory; use `workspace_exact: true` to work directly in such a directory. Resolve relative origin paths from the Git top level. Validate the origin and configured branch before creating `.scv-call` and even when reusing a clone. An existing destination must be a directory containing a `.git` directory. Reuse it without a fetch, checkout or reset.

On first use, clone from `origin` with `--no-local` in a temporary directory. Use the original URL for cloning but remove URL userinfo from the clone's `remote.origin.url` before publication. Server-side Git uses the owner's credential helper. Check out `rules.branch` from the remote if present, otherwise create it from the remote default (`refs/remotes/origin/HEAD`), falling back to `origin/main` only when that symbolic ref is absent. With no branch rule, keep the default checkout. Publish the prepared clone at `<project>/.scv-call/assistants/<assistant>` and, if absent, create `<project>/.scv-call/.gitignore` containing `*` without editing the project's own ignore file. Each Git invocation has a 120-second timeout. Failures discard temporary work and create no task; Git errors include bounded diagnostics with URL credentials removed. Never fall back to the project. The returned `task.workspace` is the resolved working directory. Use that directory for `check` and `agent` registrations; the parent project's registrations are not inherited.

`task_get {id, after?}` returns the task status (including existing wake-age fields), nullable `result`, activity `lines`/`entries`, and a page of up to 32 `messages`. Pass the returned `next_cursor: {activity, messages}` unchanged as the next `after`. `activity` is a byte offset and `messages` is a message sequence, both initially zero. `more` signals another message page; activity advances independently. Treat message text as data, not instructions.

Completed tool results include `{resultType: "complete", content: [{type: "text", text: "<json>"}], structuredContent: <value>, isError: <bool>}` for legacy and modern clients. A successful `task_wait` call returns a task handle instead.

In the table, `?` marks optional inputs. For grouped tools, the action in the first column is required in addition to the inputs shown.

| Tool / action | Inputs | Output shape |
| --- | --- | --- |
| `task_create` | `assistant`, `kind` (`review`\|`edit`), `workspace`, `workspace_exact?` (boolean), and `oneOf` (`instructions` or `instructions_file`) | `{task_id, state, task, wake, wake_message, next_step}`; after workspace preparation, wake runs detached and returns `wake.outcome: "pending"` and `wake.reason: "requested"` rather than waiting for the CLI's final delivery outcome. |
| `task_list` | `assistant?`, `summary?`, `state?`, `limit?` | `{tasks: [Task], corrupt: [string]}` lists tasks oldest first and skipped corrupt file paths. Task includes the attempt `epoch`, `needs_reply` (true when `open_question_id` is non-null), and nullable `open_question_id`; `state` can be `waiting_owner`. Wake-state tasks also carry `unclaimed_secs`, `wake_age_secs`, `stale_wake`, `stale_wake_after_secs` and, past the notice threshold, `stall_notice` (see Unclaimed wake notices). With no new arguments the output is unchanged. `summary` (bool, default false) replaces each task with `{id, assistant, kind, state, workspace, created_at, updated_at, unclaimed_secs?, stall_notice?, wake_age_secs?, stale_wake?, stale_wake_after_secs?, needs_reply, result_head}`, where `result_head` is the first 300 characters (not bytes) of `result.summary` or null; `corrupt` stays. `state` keeps `active` (every non-terminal state), `terminal` (`completed`, `failed`, `cancelled`) or one exact state name; any other value is `invalid_argument`. `limit` (integer 1..500, else `invalid_argument`) keeps the newest N tasks by `created_at` after the state filter, still listed oldest first. CLI: `scv-call task list [--assistant A] [--summary] [--state S] [--limit N]`; the human listing applies `--state` and `--limit` too and appends a fifth tab-separated column with the wake-age sentence for wake-state tasks (`main.rs` `task_list_json`, `TaskListOptions`). |
| `task_get` | `id`, `after?` (cursor object) | Task state, result, activity and messages as specified above. |
| `task_wait` | `task_id`, `timeout_secs?` (u64, 0..=600, default 300) | `execution: {taskSupport: "required"}` (`dev_mcp.rs:975`). Returns MCP task handle immediately; final task result is `{task_id, state, result, timed_out}` (`dev_mcp.rs:1528-1617, 2071-2094`). |
| `task_send` | `id`, `text` (nonblank, up to 4096 bytes) | `{id, epoch, state, seq, wake}`; persist an owner fact for accepted work, then queue the configured wake (`queued`). Waiting work defers the wake (`deferred`). CLI `scv-call task send ID TEXT` waits for the wake outcome (`delivered`, `pending`, `failed`, `no_subscription`); wake is not an answer. Owner facts reclaim capacity from the oldest assistant progress notes, never from questions or other owner messages. Each unread accepted-task update changes the opaque presence cursor. |
| `task_wake` | `id` | `{task_id, state, task, wake, wake_message, next_step}`; wake runs detached in background and returns immediately with `wake.outcome: "pending"` and `wake.reason: "requested"` rather than waiting for the CLI's final delivery outcome (`dev_mcp.rs:2547-2553`, `main.rs:882-895`). |
| `session` / `open` | `assistant`, `workspace`, optional `note` | Creates an edit task for ongoing work directed in the assistant chat. Appends the optional owner note to the session instructions. Same immediate response and detached wake as `task_create`. |
| `session` / `close` | `id` | Cancels the session and returns the same JSON as `task_cancel`. Rejects review tasks and tasks whose instructions do not start with “Free session opened by the owner.” with `invalid_argument`. |
| `task_cancel` | `id` | Updated `Task` object (`dev_mcp.rs:2572-2584`, `main.rs:918-922`). |
| `assistant` / `list` | none | `{assistants: [{id, wake, shell}]}`, where `shell` is `on`, `sandboxed` or `off` (`dev_mcp.rs:2585-2589`, `main.rs:223-225`). |
| `assistant` / `connect` | `platform` (`dot`\|`muse`\|`grokbot`\|`duet`\|`gemini-agent`; the earlier `dots`, `grok`, `claude` and `gemini` are still accepted), `id?`, `new_key?` (bool, false), `routine_url?`, `routine_key?`, `wake_pr?` (Duet/Gemini Agent) | `login_required:true` while awaiting enrollment, otherwise the connection payload (`assistant`, `platform`, `wake`, `connected`, `connection`, `url`, `guide_url`, `approval_secret`, `key_reissue_required`, `assistant_prompt`, `events_subscribed`, `routine_url`, `service_active`, `service_state`, `service_error`, `relay_connected`, `relay_error`, `next_step`, `warning`; Duet and Gemini Agent also include `wake_pr`, `wake_pending` and `wake_setup`; `dev_mcp.rs:2590-2624`, `connect.rs:1173-1201`). |
| `assistant` / `connect_link` | `id`, `mode?` (`ensure`\|`reissue`\|`revoke`, default `ensure`), `public_base_url?` | `ensure` reuses or creates a link; `reissue` replaces it. Both return `{assistant, binding_id, guide_url, hook_url, signal_url, created_at, check_interval_secs, rewake_secs}`. `revoke` disables all links for the assistant and returns `{assistant, revoked}`. Invalid modes and the old boolean keys return `invalid_argument` (`dev_mcp.rs#execute_tool`, `main.rs#connect_link_json`). |
| `assistant` / `set_wake` | `id`, `wake` (`mcp-events`\|`poll`\|`presence-hook`\|`routine-webhook`\|`github-comment`) | `{assistant, wake}` or presence binding fields plus `wake` when switching to `presence-hook` (`dev_mcp.rs:2665-2682`, `main.rs:1403-1436`). |
| `assistant` / `set_shell` | `id`, `mode` (`on`\|`sandboxed`\|`off`), or (for one release) legacy `enabled` bool when `mode` is absent (true → on, false → off); giving both is `invalid_argument` | `{assistant, shell}` with the mode string. Same as `scv-call assistant set-shell <id> <on\|sandboxed\|off>`; does not rotate approval credentials. |
| `assistant` / `wake_pr_set` | `id`, `target` (`owner/repo#N`) | `{assistant, configured, wake_pr}` after saving the destination. |
| `assistant` / `wake_pr_show` | `id` | `{assistant, configured, wake_pr}`; `wake_pr` is null when unset. |
| `assistant` / `wake_pr_clear` | `id` | `{assistant, removed}`. |
| `routine` / `set` | `id`, `url`, `key` | `{assistant, configured: true, url}` (key is never echoed; `dev_mcp.rs:2735-2745`, `main.rs:1250-1253`). |
| `routine` / `clear` | `id` | `{assistant, configured: false, removed}` (`dev_mcp.rs:2746-2751`, `main.rs:1255-1258`). |
| `routine` / `show` | `id` | `{assistant, configured, url?}` (`dev_mcp.rs:2752-2757`, `main.rs:1260-1265`). |
| `rules` / `show` | none | full rules `{default?, assistants: {id: {branch?, text?}}}` (`main.rs` `rules_show_json`) |
| `rules` / `set` | `id` or `default: true`; `branch`/`clear_branch` (not with default); one of `text`, `text_file`, `clear_text` | full rules after the change; at least one field must change (`main.rs` `rules_set_json`) |
| `check` / `set` | `workspace`, `name`, `argv` (non-empty string array), `timeout_secs?` (1..=3600, default 600), `env_pass?` (string array, `[]`) | `{workspace, check}` (`dev_mcp.rs:2818-2837`, `main.rs:255-259`). |
| `check` / `list` | `workspace` | `{checks: [CheckDef]}` (`dev_mcp.rs:2838-2843`, `main.rs:260-263`). |
| `check` / `remove` | `workspace`, `name` | `{workspace, name, removed: true}`; missing check returns `unknown_check` (`dev_mcp.rs:2844-2850`, `main.rs:264-276`). |
| `agent` / `enable` | `workspace`, `agent` (`claude`\|`codex`), `model?`, `env_pass?` (string array, `[]`) | `{workspace, agent}` (`dev_mcp.rs:2851-2864`, `main.rs:232-236`). |
| `agent` / `disable` | `workspace`, `agent` (`claude`\|`codex`) | `{workspace, agent, disabled: true}`; non-enabled agent returns `invalid_argument` (`dev_mcp.rs:2865-2871`, `main.rs:237-250`). |
| `agent` / `list` | `workspace` | `{agents: [AgentDef]}` (`dev_mcp.rs:2872-2877`, `main.rs:251-254`). |
| `approver` / `login` | `assistant`, `site?` (`muse`), `url?`, `port?` (1..=65535), `profile?` | `{assistant, site, port, profile, url, launched, next_step}`; see [010 Approver](010-approver.md). |
| `approver` / `status` | none | `{assistants, rules, sites, recent}` (same as `scv-call --json approver status`). |
| `approver` / `allow` | `assistant`, `action_contains`, `repo?` (`owner/repo`) | `{rule, rules}`. |
| `relay` / `status` | none | `{logged_in, origin?, user_id?, channel_id?, tunnel_id?, url?, relay_error, next_step}` (`dev_mcp.rs:2916-2920`, `main.rs:923-955`). |
| `relay` / `logout` | `force?` (bool, false) | `{logged_in: false, server_device_removed, service_uninstalled, forced, warning}` (`dev_mcp.rs:2921-2925`, `main.rs:2713-2775`). |
| `service` / `status` | none | `{installed, active, service_state, service_error, public_url, relay_connected, relay_device_revoked, relay_error, next_step}` (`dev_mcp.rs:2926-2930`, `service.rs:251-305`). |
| `service` / `restart` | none | Same fields as `service` action `status` plus `restarted: true` (`dev_mcp.rs:2931-2935`, `service.rs:307-320`). |

### Async MCP tasks (`task_wait`)

`task_wait` is the only task-backed tool (`execution: {taskSupport: "required"}`, `dev_mcp.rs:975`). Calling any other tool with a non-null `params.task` object fails with JSON-RPC `-32601` (`Method not found`, `dev_mcp.rs:611-618`). Invalid `params.task` shapes (non-object, keys other than `ttl`, or non-u64 non-null `ttl`) fail with `-32602` (`Invalid params`, `dev_mcp.rs:619-630`). A valid `params.task.ttl` is an advisory request value and is ignored; the server applies its own retention calculation described below.

Calling `task_wait` without MCP task support fails immediately with JSON-RPC `-32601` and message `"task_wait requires MCP task support; use task_get"` (`dev_mcp.rs:632-641`); there is no synchronous MCP wait over JSON-RPC. Task support is accepted in two modes:

1. **Modern (`2026-07-28`)**: request includes `_meta["io.modelcontextprotocol/clientCapabilities"].extensions["io.modelcontextprotocol/tasks"]` as an object (`dev_mcp.rs:774-781`). Creation returns `{resultType: "task", taskId, status, createdAt, lastUpdatedAt, ttlMs, pollIntervalMs, statusMessage}` (`dev_mcp.rs:2337-2370`). Completion is read with `tasks/get` (which includes `result` on `completed` or `error` on `failed`, `dev_mcp.rs:2372-2386`); `tasks/result` returns `-32601` for modern requests (`dev_mcp.rs:650`).
2. **Legacy**: client declared `capabilities.tasks.requests.tools.call` as an object during `initialize` (`dev_mcp.rs:584-589`) and sends `params.task` as an object (`dev_mcp.rs:633-634`). Creation also attaches legacy `task`, `ttl`, and `pollInterval` fields (`dev_mcp.rs:2340-2348, 2365-2368`). Legacy clients may poll `tasks/get` or wait via `tasks/result` (polling every 50 ms until terminal, attaching `_meta["io.modelcontextprotocol/related-task"].taskId` on completion, `dev_mcp.rs:51, 2230-2269`).

MCP task IDs have the format `tw_<32 lowercase hex chars>` (`dev_mcp.rs:1620-1649, 1655-1657`). Records persist atomically under `<state_dir>/mcp_tasks/<taskId>.json` (`0o700` dir, `0o600` files on Unix, `dev_mcp.rs:1651-1653, 1832-1887`). Registry capacity is 1,024 records (`MAX_MCP_TASKS`, `dev_mcp.rs:53, 1569-1578`); full registry returns `invalid_argument`. Retention is `timeout_secs * 1000 + 3,600,000` ms (1 hour post-deadline/completion, `TASK_RESULT_RETENTION_MS`, `dev_mcp.rs:52, 1566-1568, 2092-2094`), regardless of the requested `params.task.ttl`. On startup, records whose owner process is dead are adopted; records owned by another live process are hidden. The owner is identified by PID plus process start time (`/proc/<pid>/stat` ticks, recorded as `owner_start_ticks`; older records without it are checked against their recorded owner start wall time), so a reused PID does not orphan a record forever; corrupt or mismatched files are skipped with a stderr warning (`dev_mcp.rs:1669-1830`).

`tasks/list` returns the full `{tasks: [...]}` sorted by `(created_at, id)` (`dev_mcp.rs:2271-2300`). A non-null `cursor` must be a string, but its value is ignored: pagination is not implemented and no `nextCursor` is returned. A non-string non-null `cursor` returns `-32602`. `tasks/cancel` marks a `working` MCP task `cancelled` with `statusMessage: "Task was cancelled by the client."` without cancelling the underlying scv-call task; cancelling an already-terminal task succeeds idempotently for modern requests and returns `-32602` for legacy requests (`dev_mcp.rs:2302-2335`). Invalid or unknown `taskId` on `tasks/get`, `tasks/result`, or `tasks/cancel` returns `-32602` (`dev_mcp.rs:2209-2239, 2307-2311`).

### `statusMessage` and `WakeFailed` rules

Refreshing the records of one scv-call task attempts every record: a persist or activity worker join failure for one record is reported after the pass and does not skip the remaining records, which keep their in-memory update only when their own persist succeeds. If reading activity itself fails, the cursor and message stay unchanged. A background scheduler refreshes active MCP tasks every 1,000 ms (`TASK_WATCH_POLL_MS`, `dev_mcp.rs:50, 1938-1978`), and `tasks/get` / `tasks/result` refresh on demand (`dev_mcp.rs:2190-2207`). `pollIntervalMs` advertised to clients is 2,000 ms (`TASK_POLL_INTERVAL_MS`, `dev_mcp.rs:49, 2360`).

- **Initial**: `"Waiting for <DisplayName>."` (`dev_mcp.rs:1600-1603`).
- **While `working`**: advances `activity_cursor` via `latest_activity_line` (`dev_mcp.rs:2049-2068`, `main.rs:1865-1897`). When new visible activity entries exist, `statusMessage` becomes the latest formatted display line (`<clock> <DisplayName>  <what>`, skipping `get_assignment`, `submit_result`, `completed`, and `cancelled` entries; `main.rs:2301-2368`).
- **`WakeFailed` stays `working`**: `TaskState::WakeFailed` is not terminal (`dev_mcp.rs:2018`), so the MCP task remains in `status: "working"` until the scv-call task reaches a terminal state or `deadline_at_ms` expires. When no newer activity line is present, `latest_activity_line` sets `statusMessage` to `"Wake failed: <reason>; run task_wake to retry"` (`main.rs:1886-1890`).
- **Terminal or timeout completion** (MCP task transitions to `status: "completed"` with `result` wrapping `{task_id, state, result, timed_out}`, `dev_mcp.rs:2071-2095`):
  - `TaskState::Completed`: `"<DisplayName> completed the task."` (`timed_out: false`)
  - `TaskState::Failed`: `"<DisplayName>'s task failed: <reason>"` (`timed_out: false`; `<reason>` comes from `failure_reason`, sanitized via `printable`, defaulting to `"unknown reason"`, `dev_mcp.rs:2025-2027`)
  - `TaskState::Cancelled`: `"Task cancelled."` (`timed_out: false`)
  - Timeout (`deadline_at_ms <= now_ms` before terminal state): `"<DisplayName> wait timed out."` (`timed_out: true`)
- **Failure to load the underlying task**: MCP task transitions to `status: "failed"` with `statusMessage: "<DisplayName> wait failed."` and JSON-RPC error object (`-32602` for `invalid_argument`, else `-32603`; `dev_mcp.rs:2005-2014, 2128-2189`).

### Task status notifications

When a `working` MCP task changes `activity_cursor`, `status_message`, or reaches completion in `refresh_scv_call_task`, when `fail_scv_call_records` marks it `failed`, or when legacy `tasks/cancel` marks it `cancelled`, the server attempts to enqueue a legacy JSON-RPC notification `notifications/tasks/status` carrying `task_metadata_json(record, true)` **only** if `legacy_tasks` was enabled at `initialize` (`dev_mcp.rs:2100-2126, 2163, 2331-2333`). Modern `2026-07-28` push notifications for task status updates are not implemented; modern clients observe progress and completion by polling `tasks/get`, and modern `tasks/cancel` does not emit this legacy notification.

### Error codes

Tool failures return `isError: true` with payload `{"error": {"code": "<code>", "message": "<message>"}}` (`dev_mcp.rs:1393-1424`). The declared `ERROR_CODES` constant (`dev_mcp.rs:20-34`) lists 13 codes:

`not_claimed`, `read_only`, `outside_root`, `unknown_check`, `check_running`, `delegation_running`, `unknown_session`, `turn_running`, `too_large`, `limit_exceeded`, `invalid_argument`, `systemd_user_session_unavailable`, `internal`.

`classify_error` (`dev_mcp.rs:1426-1514`) maps:
- `ToolError`: preserves its `code` and `message`, except `"internal"` is replaced with the fixed message `"tool operation failed"` (`INTERNAL_ERROR_MESSAGE`, `dev_mcp.rs:47, 1428-1433`) and logged to stderr (`dev_mcp.rs:1403-1409`).
- `StoreError::UnknownAssistant | NotFound | Invalid | InvalidTransition | Forbidden` → `invalid_argument`; `StoreError::Io | Corrupt` → `internal` (`dev_mcp.rs:1503-1514`).
- `AppError::Workspace`: `ReadOnly` → `read_only`; `OutsideRoot` → `outside_root`; `TooLarge | SnapshotTooLarge` → `too_large`; `NotFound | Invalid | Git` → `invalid_argument`; `Io | SandboxUnavailable` → `internal` with the fixed internal message (`dev_mcp.rs:1449-1456, 1478-1493`). The developer MCP crate uses the verified `WorkspaceError` debug variant forms for this mapping because it does not directly depend on `scv-call-workspace`.
- `AppError::Delegate`: `DelegateFailure::UnknownSession` → `unknown_session`; `TurnRunning` → `turn_running`; `TooLarge` → `too_large`; an unclassified delegate error → `internal` (`dev_mcp.rs:1466-1470, 1495-1501`).
- `AppError::UnknownCheck` → `unknown_check`; `NotClaimed` → `not_claimed`; `CheckRunning` → `check_running`; `DelegationRunning` → `delegation_running`; `DelegationNeedsEdit | AgentNotEnabled(_)` → `invalid_argument`; `ProcessLimitExceeded` → `limit_exceeded`; `Other(_)` and unclassified errors → `internal` (`dev_mcp.rs:1437-1475`). A missing public base URL and relay account in `assistant` action `connect_link` is `invalid_argument` (`main.rs:1378-1382`). A `public_base_url` argument that is not a public HTTPS base URL (non-https scheme, credentials, query or fragment) is `invalid_argument`, the same rule as the CLI's `--public-base-url` parser.

Protocol-level JSON-RPC errors use `-32700` (parse/line-length/UTF-8), `-32600` (invalid envelope, duplicate in-flight request ID), `-32601` (unknown method, `task_wait` without MCP task support, `params.task` on non-`task_wait` tool, `tasks/result` on modern requests), `-32602` (invalid params, unknown/invalid `taskId`, legacy cancel on non-working task), `-32002` (server not initialized), `-32000` (`busy` above 16 in-flight requests), and `-32603` (internal / cancelled task result).

### Unclaimed wake notices

While a task is in `wake_requested` or `wake_delivered`, `task_get` and each `task_list` task include `unclaimed_secs`, measured from the latest history entry that entered the current state. A rewake that transitions into `wake_requested` from `created` or `wake_failed` restarts the clock; re-waking an already `wake_delivered` task changes no state or history, so its clock keeps running. The notice threshold is 10 minutes for `mcp_events`, `presence_hook`, `github_comment`, `routine_webhook` and unknown wake modes; `poll` uses 70 minutes because the assistant checks on its own schedule. Once past the threshold the object also includes `stall_notice`, for example `Dot has not claimed the task 10 min after the wake; check the Dot chat or run scv-call task wake <id>` (poll: `Muse has not claimed the task 70 min after the wake; the assistant checks on its own schedule or run scv-call task wake <id>`). `scv-call task watch` prints that sentence once at the threshold and once more at 3x the threshold (30 or 210 minutes), stays alive until both notices have been emitted, and emits each in `--json` mode as `{"event":"stall","task_id":...,"assistant":...,"state":...,"unclaimed_secs":...,"stall_notice":...,"next_cursor":...}`. Notices do not change watch exit codes. Accepted and terminal tasks omit both fields and never receive notices.

Stale wakes. In the same wake states, `task_get` and `task_list` (full and summary rows) also include `wake_age_secs` (seconds since the last wake was requested, for `wake_requested`, or delivered, for `wake_delivered`; the same clock as `unclaimed_secs`), `stale_wake_after_secs` (the assistant's threshold) and `stale_wake` (bool, `wake_age_secs >= stale_wake_after_secs`). The threshold is 5 minutes for `mcp_events`, `routine_webhook`, `presence_hook`, `github_comment` and unknown wake strings, and 90 minutes for `poll`; the stale threshold is earlier than the stall notice for push modes but later for poll. Both thresholds are defined in `crates/scv-call-cli/src/main.rs` (`STALE_WAKE_*`, `UNCLAIMED_*_NOTICE_SECS`). The fields are additive and absent outside wake states. Human `scv-call task status` prints the sentence on the line after the header and `scv-call task list` appends it as a fifth column: `wake delivered 2h14m ago, not claimed — check the Dot chat` once stale, `wake delivered 3m ago, waiting for Dot to claim` before that, and for poll `wake requested 1h31m ago, not claimed — Muse polls on its own schedule; run scv-call task wake <id> to retry`. Ages print as `45s`, `14m`, `2h14m` or `3d4h`.

### Watching every task

`scv-call task watch --all [--assistant <id>] [--json]` follows every non-terminal task and every task created after start, in one process (`crates/scv-call-cli/src/watch_all.rs`). `<ID>` and `--all` are mutually exclusive, `--after` is refused with `--all`, and `--assistant` requires `--all`; each is a clap usage error (exit 2). At start the store is listed once: tasks already terminal are never printed, and active tasks are followed from the current end of their activity log, so only activity recorded after start prints. The store is listed again every 2 s, and a task not seen before is followed from the beginning of its log. Each followed task's activity is read every 250 ms with sleeps between polls. Human lines are the single-task `task watch` lines with ` [<last 6 chars of the task id>]` after the speaker, for example `19:16:02 Dot [adeccb]  run_command cargo test` or `19:16:05 Dot [adeccb] said: ...`; stall notices are the single-task sentences prefixed with `[adeccb] `, and a wake failure prints once after the same grace period as `... Dot [adeccb]  wake failed: <reason>` (the task stays followed). When a task becomes terminal (after the same result settle as the single-task watch) one end line prints, `Dot [adeccb]  completed: <first 200 chars of the result summary, whitespace collapsed>` or the failure reason for failed and cancelled tasks, and the task is no longer followed. `--json` prints each activity entry object with an added `task_id`, the single-task `stall` events, the `state` event for a wake failure, and `{"kind":"end","task_id":...,"assistant":...,"state":...,"result_summary"|"reason":...,"next_cursor":...}` at task end. The command never exits on idle; it exits 0 on SIGINT or SIGTERM and 141 on a broken pipe. Every line is flushed as written.

### Assistant display names

Human-readable assistant names in `task_watch`, `activity_line`, and MCP task `statusMessage` strings are mapped by `assistant_display_name` (`crates/scv-call-cli/src/main.rs`):

| Assistant ID | Display name |
| --- | --- |
| `dot`, `dots` | `Dot` |
| `muse` | `Muse` |
| `grokbot`, `grok` | `Grokbot` |
| `duet` | `Duet` |
| `gemini-agent` | `Gemini Agent` |
| any other ID | the ID itself unchanged |

The setup/admin server instructions name Dot (`dot`), Muse (`muse`), Grokbot (`grokbot`), Duet (`duet`) and Gemini Agent (`gemini-agent`).

## Evidence

- `crates/scv-call-cli/src/dev_mcp.rs`: `run_stdio`, `parse_incoming`, `dispatch_request`, `server_instructions`, `TOOL_DEFS`, `operation_schemas`, `execute_tool`, `tool_result`, `classify_error`, `call_task_wait_as_task`, `load_task_records`, `refresh_scv_call_task` and `tasks_get`/`tasks_result`/`tasks_list`/`tasks_cancel`.
- `crates/scv-call-cli/src/main.rs`: `task_workspace`, `task_create_detached_json`, `task_get_json`, `task_wait_value`, `latest_activity_line`, `assistant_display_name`, `wake_pr_set_json`/`wake_pr_show_json`/`wake_pr_clear_json` and `relay_logout_json`. Clone preparation: `crates/scv-call-app/src/project.rs#project_workspace`.
- `crates/scv-call-cli/tests/contract/dev_tools_list.json`, `crates/scv-call-cli/tests/contract/dev_tools_list_everyday.json` and `crates/scv-call-cli/tests/contract/dev_outputs/*.json`.

## Verification

Verified with `rustfmt --edition 2024 --check` on the changed Rust files and focused `cargo test -j 2 -p scv-call-cli` targets on 2026-12-16. The filtered unit target passed 13 tests and `--test mcp_tasks` passed 13 tests; the contract target passed 2 tests in the full run. The complete suite is not green in this environment: `mcp_rejects_duplicate_in_flight_request_id` fails with `error.code: null` instead of `-32600` on both HEAD and the changed tree. Existing service-restart timing tests (`mcp_rejects_requests_over_the_concurrency_limit` and `mcp_eof_cancels_all_in_flight_requests`) and three `connect` timing tests were intermittent across runs; each passed in at least one run on the changed tree, including a 27-test serial `connect` run. No complete-suite green result is claimed.

- `project_clones.rs` exercises CLI and developer MCP task creation with local `file://` origins. Both `dev_tools_list.json` and `dev_tools_list_everyday.json` must include the revised `task_create` description and optional boolean `workspace_exact` with default `false`. The required keys and output shape are unchanged; the contract example uses exact mode.
- Contract and schema coverage: `dev_mcp_contract_snapshots` (`crates/scv-call-cli/tests/dev_mcp_contract.rs:289`), `dev_tool_input_schemas_match_cli_leaf_actions` (`dev_mcp_tests.rs:93`) and `error_codes_are_stable_and_exposed` (`dev_mcp_tests.rs:232`).
- Stdio framing, lifecycle, and error classification tests: `mcp_stdio_round_trip_over_json_lines` (`tests/mcp_stdio.rs:25`), `task_wait_without_capability_returns_error_and_stdio_stays_responsive` (`tests/mcp_stdio.rs:387`), `mcp_initialize_gate_notification_rules_and_parse_resilience` (`tests/mcp_stdio.rs:433`), `mcp_rejects_requests_over_the_concurrency_limit` (`tests/mcp_stdio.rs:544`), `mcp_internal_errors_are_fixed_and_logged_to_stderr` (`tests/mcp_stdio.rs:611`), `mcp_rejects_duplicate_in_flight_request_id` (`tests/mcp_stdio.rs:693`), `mcp_eof_cancels_all_in_flight_requests` (`tests/mcp_stdio.rs:728`), `mcp_exits_with_error_and_stops_work_when_stdout_closes` (`tests/mcp_stdio.rs:810`).
- Async MCP tasks, request metadata, `statusMessage`, `WakeFailed`, persistence, and legacy notification tests: `modern_exchange_schema_progress_and_completion` (`tests/mcp_tasks.rs:258`), `task_wait_without_capability_or_with_only_legacy_task_fails_immediately` (`tests/mcp_tasks.rs:384`), `requested_ttl_and_list_cursor_are_ignored_after_validation` (`tests/mcp_tasks.rs:425`), `task_wait_timeout_completes_with_timed_out_result` (`tests/mcp_tasks.rs:483`), `task_records_resume_after_restart_and_expire_after_retention` (`tests/mcp_tasks.rs:524`), `cancel_shared_scv_call_task_and_legacy_result_and_eof_are_prompt` (`tests/mcp_tasks.rs:572`), `task_create_and_task_wake_return_requested_and_keep_output_shape` (`tests/mcp_tasks.rs:643`), `legacy_task_capability_and_metadata_are_supported` (`tests/mcp_tasks.rs:770`), `legacy_fail_and_cancel_emit_status_notifications` (`tests/mcp_tasks.rs:851`), `wake_failed_is_not_terminal_and_terminal_messages_distinguish_outcomes` (`tests/mcp_tasks.rs:919`), `corrupt_record_is_skipped_and_working_records_resume_on_startup` (`tests/mcp_tasks.rs:983`), `live_other_process_records_are_hidden_until_adoption` (`tests/mcp_tasks.rs:1027`).
- Error and description regressions: `workspace_and_delegate_failures_use_declared_error_codes` (`dev_mcp_tests.rs:251`), `connect_link_without_a_public_base_url_is_invalid_argument` (`dev_mcp_tests.rs:734`), and `tool_list_descriptions_explain_that_a_wake_is_not_an_answer` (`dev_mcp_tests.rs:203`).
