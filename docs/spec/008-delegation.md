# 008 Delegation

> **Status:** Accepted
> **Last Reviewed:** 2026-12-16

## Purpose And Scope

This contract covers assistant-initiated local agent turns, session visibility, workspace freshness and cancellation.

## Contract

### Assistant operations

Each operation requires `task_id` for an edit task accepted by the calling assistant. Start and send reject submission in progress and recheck ownership before entering the runner.

| Operation | Other inputs | Result |
| --- | --- | --- |
| `delegate` action `start` | agent, instructions | A new UUID session with a first turn, using the workspace-enabled agent and model. |
| `delegate` action `send` | session_id, message | A follow-up turn in the same session. The agent must still be enabled; the environment uses its current configuration. |
| `delegate` action `read` | session_id, optional unsigned cursor | Latest state, events as {cursor,event}, next_cursor, gap and nullable final_message. |
| `delegate` action `cancel` | session_id | Current state if inactive; otherwise requests termination and returns cancelling without waiting for exit. A turn another process started in the session (seen only in the stored record) cannot be signalled from here: `turn_running` while it is active. |

Instructions and follow-up messages each have a 256 KiB byte limit. Unknown session, busy turn and oversized input map to `unknown_session`, `turn_running` and `too_large`. Reviews give `delegation_needs_edit`; unavailable agents give `agent_not_enabled`.

### Records and turn admission

`delegations/<task_id>/<session_id>.json` stores id, task_id, agent, model, native_id and turns. Each turn has a zero-based index, state, optional reason, started_at and optional finished_at. Local records can also hold pgid and pgid_start_time. Start and send expose id as session_id and strip those process fields. States are running, cancelling, completed, failed, cancelled and lost. Running and cancelling are active and block another turn in the session. Active delegation also blocks task submission.

The App installs a before-turn callback that advances the task write generation. **Turn admission**, not receipt of a tool request, triggers it. Input rejection, an unknown session, a cancelled-task marker or a busy turn fails before the callback. The runner invokes it under the session lock after validation but **before** persisting the new record and spawning the worker. The generation change is not evidence that a child process successfully launched.

### Stream and result bounds

The runner reads stdout as newline-delimited records. A line exceeding 1 MiB before the newline is discarded, with `line exceeds line limit; discarded` passed to the line handler. Parsing resumes at the next line. The live event log retains the latest 2,000 events across turns. Reads return events strictly after the cursor. A cursor behind the retained range resumes at the oldest available event with gap=true; an omitted cursor also reports a gap if the beginning was evicted. next_cursor is the last returned position or the effective starting position.

A new turn clears the live final message. Active reads return null. Only a **Completed** latest turn can publish its final message, truncated at a UTF-8 boundary to 32 KiB. Failed, cancelled or lost turns do not publish partial answers. An empty Codex `agent_message` does not replace an earlier final message. The agent's native session id is recorded before the turn's terminal state is published, so a send admitted right after completion resumes that native session.

### Process cleanup and task cancellation

On Unix the runner gives the agent its own process group. Local cancellation requests TERM and escalates to KILL after a five-second grace period if still running. The 30-minute turn limit forces a kill and wait; timeout classification is failed with a time-limit reason. On the normal wait path, even after leader exit the runner signals group KILL **before** waiting up to two seconds for readers. It then collects stream outcome and the stderr tail and classifies the turn. The stderr tail and classified failure reason each have a 4 KiB budget.

Task cancellation persists Cancelled before delegated cleanup. Repeating cancellation of an already cancelled task retries cleanup. The runner writes a task cancellation marker and scans session records in sorted order for up to eight passes. It checks process-group identity against the recorded leader start time. A recorded group with no process left in it (`killpg` reports ESRCH) is marked cancelled and counted as stopped. Unverifiable groups and groups that survive forced termination can be marked lost and counted as unverified.

An individual session error is collected, not returned immediately. The scan continues with other sessions and skips failed sessions on later passes. After scanning, the runner returns combined errors or counts of stopped and unverified turns. This continuation rule applies to session failures, not a failure to write the marker or enumerate the task directory.

## Evidence

- Operations: `crates/scv-call-app/src/lib.rs#claimed_task`, `crates/scv-call-app/src/lib.rs#begin_submit`, `crates/scv-call-app/src/delegate.rs#delegate_start`, `crates/scv-call-app/src/delegate.rs#delegate_send`, `crates/scv-call-app/src/delegate.rs#delegate_read`, `crates/scv-call-app/src/delegate.rs#delegate_cancel`, `crates/scv-call-app/src/delegate.rs#enabled_agent`, `crates/scv-call-app/src/delegate.rs#delegate_failure`, `crates/scv-call-server/src/lib.rs#call`, `crates/scv-call-server/src/lib.rs#ToolError`, `crates/scv-call-server/src/lib.rs#session_value`, `crates/scv-call-server/src/lib.rs#public_record`.
- Admission and records: `crates/scv-call-app/src/delegate.rs#get`, `crates/scv-call-app/src/lib.rs#bump_write_generation_file`, `crates/scv-call-delegate/src/runner.rs#start`, `crates/scv-call-delegate/src/runner.rs#send`, `crates/scv-call-delegate/src/runner.rs#check_input`, `crates/scv-call-delegate/src/runner.rs#begin_turn`, `crates/scv-call-delegate/src/runner.rs#record_path`, `crates/scv-call-delegate/src/runner.rs#SessionRecord`, `crates/scv-call-delegate/src/runner.rs#TurnRecord`, `crates/scv-call-delegate/src/runner.rs#TurnState`.
- Streams: `crates/scv-call-delegate/src/runner.rs#read_stdout`, `crates/scv-call-delegate/src/runner.rs#EventLog`, `crates/scv-call-delegate/src/runner.rs#read`, `crates/scv-call-delegate/src/runner.rs#finish`, `crates/scv-call-delegate/src/runner.rs#truncate_text`.
- Termination: `crates/scv-call-delegate/src/runner.rs#cancel`, `crates/scv-call-delegate/src/runner.rs#request_term`, `crates/scv-call-delegate/src/runner.rs#kill_if_grace_elapsed`, `crates/scv-call-delegate/src/runner.rs#execute`, `crates/scv-call-delegate/src/runner.rs#wait_child`, `crates/scv-call-delegate/src/runner.rs#classify`, `crates/scv-call-delegate/src/runner.rs#cancel_task_turns`, `crates/scv-call-delegate/src/runner.rs#cancel_session_turns`, `crates/scv-call-app/src/lib.rs#cancel`.

## Verification

Static source and test review only; no build or test execution.

- Admission: `invalid_id_and_oversized_input_are_rejected_before_a_turn_starts`.
- Cleanup: `classify_reports_cancel_signal_failures` and `recancel_of_cancelled_task_reruns_turn_cleanup`.
