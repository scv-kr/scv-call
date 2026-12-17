# 007 Wake Delivery

> **Status:** Accepted
> **Last Reviewed:** 2026-12-17

## Purpose And Scope

This contract describes how a task requests attention, how delivery changes task state and when MCP events are replayed. Delivery is not a task claim.

## Contract

### State and activity

CLI `task create` and developer MCP `task_create` resolve the [task workspace](002-dev-mcp-tools.md#everyday-and-setupadmin-tools) before `App::create_task_record`. The store records the canonical clone path by default, or the canonical supplied path in exact mode. Preparation failure creates no task and requests no wake.

Creation stores `WakeRequested` under the same lock as task creation, then logs `wake_requested`. CLI `task create` waits for the wake outcome. Developer MCP `task_create` returns `pending` with reason `requested` while delivery runs separately; poll `task_get` for subsequent state. Neither response proves the assistant has claimed the task. Rewake moves Created or WakeFailed to WakeRequested, reuses WakeRequested, or sends again from WakeDelivered without recording another outcome. Other states reject rewake.

| Outcome when recording | Task state | State activity |
| --- | --- | --- |
| Pending | Unchanged | No outcome entry |
| Delivered | WakeDelivered | `wake_delivered: <status> from <host>` (bare `wake_delivered` when no webhook answer is known) |
| NoSubscription | WakeFailed | `wake_failed: no subscription` |
| Failed | WakeFailed | `wake_failed: <reason> (<status or error kind> from <host>)`; `wake_failed: <reason>` when no webhook was called |

WakeFailed stores the failure reason, followed by the webhook answer in parentheses when there is one. WakeDelivered stores `<status> from <host>` as its history note. `scv-call task watch` shows these as `wake delivered: 204 from <host>` and `wake failed: ...`.

### Delivery report and service log

`scv_call_wake::wake_reported` returns the outcome together with a `WakeReport` (host, HTTP status or error kind, attempt count) for McpEvents and RoutineWebhook. The report describes the deciding attempt: the delivering attempt for Delivered, the last attempt for Failed. Error kinds are `timeout`, `connect_error`, `dns_error`, `transport_error` and `destination_rejected`; the routine sender reports only `transport_error`.

Every webhook delivery attempt writes one stderr line:

`scv-call-wake: <webhook|routine> attempt assistant=<name> task=<id> event=<eventId> attempt=<n> host=<host> status=<code>|error=<kind> elapsed_ms=<ms>`

Routine batches list their task IDs comma-separated and log `event=-`. Only the host is logged: never the URL path or query, secrets, signatures or authorization headers. Control characters are escaped. Subscription verification is not a delivery attempt and keeps its own log line.

When recording an outcome, if a claim or terminal transition wins the race, the App reloads the task rather than overriding it. Activity write failures warn without rolling back the transition. A dispatch error propagated as an error is distinct from a returned Failed outcome.

### Poll and presence

Poll returns Pending because the assistant checks `get_assignment`. PresenceHook looks up the active link. An active link returns Pending with its check interval, not proof of hook installation or delivery. No link returns Failed with connect-link guidance; lookup failure returns Failed with `presence link lookup failed`.

### MCP events and verification

McpEvents enqueues `task.dispatched` with eventId, timestamp, cursor and data containing taskId and kind. No subscriptions gives NoSubscription. Delivery runs concurrently across subscriptions. Each attempt checks the subscription revision and assistant mode. A 2xx response succeeds; 410 removes the revision. Redirects and 4xx other than 408 and 429 end attempts for that target. A destination rejected by local callback validation is terminal for that delivery. Transient DNS or transport failures remain retryable. Retryable failures get up to five total attempts, with delays of 200, 400, 800 and 1,600 ms. Absent internal errors, one or more successes give Delivered with the success count; zero successes with targets gives Failed (`all webhook deliveries failed`). Worker or storage errors propagate.

The cache hashes the subscription ID and validated secret with a NUL separator. Verification cache entries written with the older format are not reused; an existing subscription stays active and its next verification uses the new key. When subscription verification is not cached, the callback must echo the challenge in a 2xx JSON response. Failure gives RPC `-32015` with `data.reason`. There are exactly two **send-error** reasons: `timeout` for elapsed or HTTP-client timeout errors and `transport_error` otherwise. Response failures are separate: `redirect` for 3xx, `http_error` for other non-2xx, and `challenge_failed` for an oversized body, invalid JSON or wrong echo.

### Resignal

Server startup spawns replay for MCP-event assistants with subscriptions, allowing up to 25 event jobs concurrently. A new subscription or changed URL or secret also triggers asynchronous replay to that revision for tasks created by the replay cutoff. Renewing the same URL and secret does not. Live delivery and replay are coalesced per workspace state store, task and subscription revision, even when they carry different event IDs. Replay skips a successful delivery recorded during an overlapping replay window. Distinct subscription revisions are still served, and a later explicit live wake may send again. A dispatch with no successful sends and at least one coalesced target is Pending; it does not overwrite the in-flight delivery outcome.

Eligible states are Created, WakeRequested, WakeFailed and **WakeDelivered**: a delivered task may still be unclaimed. Accepted and terminal tasks are excluded. Each attempt re-checks that eligibility under the subscription lock immediately before its webhook send, so a task claimed or finished after the replay was queued or after a backoff sleep is not woken. Replay selects the latest matching retained event with an ID or reconstructs one with a new ID. Successful replay marks delivery, first recording WakeRequested for Created or WakeFailed. Already delivered or accepted tasks are not advanced again. Replay records the corresponding state activity; unsuccessful delivery does not mark a task delivered. A replay delivered to a task already in WakeDelivered records `wake_redelivered: <status> from <host>`, and a replay that reached no webhook for a still-eligible task records `wake_replay_failed: <status or error kind> from <host>`; neither changes the task state.

An unclaimed delivered task is surfaced by `task_get` / `task_list` (CLI `task status` / `task list`) as `wake_age_secs` and `stale_wake` (5 min for push modes, 90 min for poll; see 002, Unclaimed wake notices). The age is measured from the history entry that entered the current wake state, so a `wake_redelivered` replay, which records activity only, does not reset it.

### Routine webhook

RoutineWebhook requires configuration. The dispatcher shares pending and in-flight slots by task ID. A duplicate waiter receives the current batch result rather than scheduling another send. New slots are refused at 100 pending; the payload retains an empty roomIds field. A worker sends JSON POST batches with bearer authorization. The persisted send interval is 15 seconds. Missing responses, 429 and 503 allow up to five attempts with exponential backoff starting at 200 ms in addition to the spacing check. A 2xx returns Delivered with subscriptions=1. Other HTTP failures end retries; 400, 401, 403 and 404 disable the matching configuration.

The caller waits at most **30 seconds** for the worker result. Expiry returns Pending (`routine wake still queued`), not Failed: queued work can still deliver. A closed reply channel returns Failed (`routine wake worker stopped`). This caller deadline is distinct from an individual request failure.

### GitHub pull request comment

`github_comment` is a push mode (5-minute stale threshold). The operator
provides `owner/repo#N` via `assistant wake-pr set` or the Duet/Gemini Agent
connect preset. The private state pins the absolute `gh` executable from
PATH; the service uses the service user's existing GitHub CLI authentication,
not an scv-call token. Each batch checks `gh auth status --hostname github.com`
and posts one fixed-text comment via stdin. The comment never carries task
instructions, task IDs or links. The PR/notification is only a doorbell:
assistants ignore its content and claim work through `get_assignment`.

Pending slots and overlapping waiters coalesce per assistant. A private
file lock serializes sends across processes and a persisted last-attempt
timestamp enforces 15 seconds between comment attempts. At most one retry
follows an explicit rate-limit rejection: a gh API error line (optionally
after `gh: `) that is `HTTP 429:`, or an `HTTP 403:` or `GraphQL:` error naming
`API rate limit exceeded` or a `secondary rate limit` (GraphQL limits can come
back with HTTP 200). Other text that only mentions a rate limit, ambiguous failures and timeouts are
not replayed automatically. Authentication waits up to 10 seconds and each comment
attempt up to 20 seconds. The caller wait remains 50 seconds.
Logs contain the configured repo/PR and outcome, not the subprocess output.
A successful comment returns Delivered, not proof an assistant claimed.
Missing configuration, missing CLI, authentication failure and comment failure
have separate operator guidance. A caller deadline returns Pending while
its batch is still queued.

## Evidence

- State: `crates/scv-call-app/src/lib.rs#create_task_record`, `crates/scv-call-app/src/lib.rs#prepare_rewake`, `crates/scv-call-app/src/lib.rs#rewake`, `crates/scv-call-app/src/lib.rs#wake_and_record`, `crates/scv-call-app/src/lib.rs#record_outcome`, `crates/scv-call-app/src/lib.rs#record_outcome_inner`, `crates/scv-call-app/src/activity.rs#record_activity_warning`.
- Report and log: `crates/scv-call-wake/src/lib.rs#WakeReport`, `crates/scv-call-wake/src/lib.rs#wake_reported`, `crates/scv-call-wake/src/lib.rs#attempt_log_line`, `crates/scv-call-wake/src/lib.rs#log_host`, `crates/scv-call-wake/src/mcp_events.rs#send_error_kind`, `crates/scv-call-wake/src/mcp_events.rs#delivered_activity_text`, `crates/scv-call-wake/src/mcp_events.rs#failed_activity_text`, `crates/scv-call-app/src/lib.rs#record_outcome_inner_reported`, `crates/scv-call-cli/src/main.rs#state_label`.
- Modes and delivery: `crates/scv-call-wake/src/lib.rs#wake`, `crates/scv-call-wake/src/mcp_events.rs#dispatch`, `crates/scv-call-wake/src/mcp_events.rs#enqueue_event`, `crates/scv-call-wake/src/mcp_events.rs#dispatched_event`, `crates/scv-call-wake/src/mcp_events.rs#deliver_event`, `crates/scv-call-wake/src/mcp_events.rs#deliver`, `crates/scv-call-wake/src/mcp_events.rs#subscribe`, `crates/scv-call-wake/src/webhook.rs#verify`.
- Replay: `crates/scv-call-server/src/lib.rs#serve`, `crates/scv-call-wake/src/mcp_events.rs#spawn_resignal_pending`, `crates/scv-call-wake/src/mcp_events.rs#resignal_pending`, `crates/scv-call-wake/src/mcp_events.rs#resignal_subscription`, `crates/scv-call-wake/src/mcp_events.rs#replay_eligible`, `crates/scv-call-wake/src/mcp_events.rs#select_replay_events`, `crates/scv-call-wake/src/mcp_events.rs#mark_wake_delivered`.
- Routine: `crates/scv-call-wake/src/routine_webhook.rs#wake_task`, `crates/scv-call-wake/src/routine_webhook.rs#run_routine`, `crates/scv-call-wake/src/routine_webhook.rs#deliver_batch`, `crates/scv-call-wake/src/routine_webhook.rs#ROUTINE_INTERVAL_MS`, `crates/scv-call-wake/src/routine_webhook.rs#ROUTINE_WAKE_TIMEOUT`.

## Verification

Static source and test review only; no build or test execution.

- Report and log (run with `cargo test -p scv-call-wake` and `-p scv-call-app`): `attempt_log_line_shows_host_status_and_elapsed_only`, `wake_report_activity_texts`, `send_error_kinds_name_no_cause`, `dispatch_reports_webhook_status_and_host`, `wake_report_is_recorded_in_activity_and_history`, `wake_report_state_labels`.

- Replay: `restart_replays_pending_event_without_reverification`, `accepted_task_is_not_resignaled` and `pending_task_with_truncated_event_is_rebuilt_from_task` and `replay_does_not_send_after_a_claim_in_the_pre_send_window`.
- Routine: `routine_wake_times_out_when_sender_never_returns` and `routine_503_retries_five_times_then_fails_once_without_leaking_key`.
