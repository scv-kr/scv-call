# 005 Checks

> **Status:** Accepted
> **Last Reviewed:** 2026-12-16

## Purpose And Scope

This contract covers developer-defined workspace checks, assistant execution and the reports accepted at submission.

## Contract

### Registration

The developer tools use the canonical UTF-8 path of an existing workspace directory as the key in `checks.json`. Register against `task.workspace`: by default `<project>/.scv-call/assistants/<id>` once created, or the supplied directory for exact workspaces and free sessions. Registrations on a parent project do not carry over to its clones.

- `check` action `set` (`workspace, name, argv, timeout_secs?, env_pass?`) replaces the same name or creates it and returns workspace and check. Names match `[a-z0-9][a-z0-9_-]{0,31}` except reserved `workspace_unchanged`. The first argv string must be nonempty. Timeout is 1–3,600 seconds, default 600. The optional environment list defaults to empty and accepts up to 32 distinct names matching `[A-Za-z_][A-Za-z0-9_]{0,63}`.
- `check` action `list` (`workspace`) returns checks sorted by name, or an empty array in the checks field.
- `check` action `remove` (`workspace, name`) returns workspace, name and `removed:true`. A missing definition gives `unknown_check`.

### Execution and output

Remote `run_check(task_id, name)` requires the assistant's accepted edit task. Review rejects checks with `read_only` but can still allow shell commands. The server looks up the command by name, not caller-provided argv. In one App, callers share an active run by task and name. A changed definition cannot consume the old result: an idle finished entry is discarded; a conflicting running entry or one with waiters gives `check_running`.

All three shell modes allow registered checks. Both `sandboxed` and `off` apply the [workspace policy](004-workspace.md#commands-and-background-processes), including environment overrides, to a new check worker. Switching modes does not restart an active check. A runner launch error, including unavailable Landlock, produces `not_run` with `could not start check: …` and empty output, not a `sandbox_unavailable` tool error.

The remote wait is **25 seconds**, not the command timeout: assistant clients drop a tool call after roughly 45 s, so the wait stays well below that. If still running, the reply has name, `status:"running"`, null detail, the latest combined output (at most 4 KiB of source bytes, lossy UTF-8 without splitting a valid character), and elapsed_secs. The worker continues; another call can collect the result. A finished reply contains name, status, detail, the final output, and elapsed_secs. Every reply also carries `next`, the absolute byte count of combined output seen (less an incomplete scalar at the live end); the live buffer stays a 16 KiB tail but counts every byte, so offsets stay meaningful after older bytes fall out. A call with optional `since` (a previous `next`) on a running check returns only the bytes after since that the buffer still holds, at most 4 KiB of source bytes, without cutting a scalar at either end and holding an incomplete scalar at the live end for the next poll, plus `dropped: true` when since predates the buffer (output then resumes at the buffer's start). A finished check ignores `since` and returns the bounded output unless `grep` or `tail_lines` filters it. Filters do not change `next`. The elapsed value is integer seconds since the run started. Assignment replies preserve the checks name list and provide check_commands with name, argv and timeout_secs for registered edit checks. Exit zero passes; nonzero, no exit code and timeout fail before freshness checks.

The runner invokes argv directly in the workspace with null stdin. It clears the environment and passes available PATH, HOME, USER, LANG, LC_ALL, TMPDIR and configured names. Concurrent stdout and stderr readers share one **16 KiB byte tail** and also keep the first 4 KiB (plus up to 3 bytes of scalar lookaround) of combined output. Output within 16 KiB is returned whole. On overflow a passed check returns a `[truncated]` line followed by the 16 KiB tail; a failed check (nonzero exit, no exit code or timeout) returns the first 4 KiB, the line `[truncated: N bytes omitted between the start and the end of the output]`, then the last 16 KiB minus the kept start, so the end of the output (cargo's `failures:` section and `test result` lines) always survives and the kept source bytes stay within 16 KiB. Neither cut of a failed check's output splits a valid UTF-8 scalar. Lossy UTF-8 conversion and the marker lines occur after bounding the bytes; the rendered string can be larger.

### Termination

On Unix each command leads a new process group. Timeout sends KILL to the group and kills and waits for the child. Even normal leader exit triggers group KILL: on platforms using `waitid(WNOWAIT)` this happens before reaping, otherwise immediately after observing exit via `try_wait`. Reader drain waits up to two seconds.

Local task cancellation flags running entries, removes them and wakes waiters. The worker also checks persisted terminal state immediately and then on a **200 ms polling interval** to detect cancellation or completion by another process. Cancellation before spawn prevents launch. During execution cancellation sends group TERM on Unix, waits 200 ms, then kills the group and child, waits for the child and drains readers. This grace period is distinct from the store polling interval. A final cancellation or terminal-state check invalidates the fingerprint and sets `not_run` with `task cancelled`.

### Freshness and submission

`def_sha256` hashes JSON of the workspace path and definition with sorted, deduplicated env_pass; argv order matters. The workspace SHA-256 hashes a serialized snapshot containing HEAD, sorted status lines, sorted dirty hashes and tree. The task write generation is compared separately.

The worker requires a starting snapshot and generation. Once the starting evidence is available, the worker attempts to save a fingerprint if the report was recorded, the task did not stop and the workspace digest and generation still match. This can include a `not_run` launch failure; a fingerprint alone does not prove a pass. Missing end evidence also fails that comparison. Submission refuses running checks and active delegation. While submission is in progress, `run_command` foreground and background starts (and transitions to yielded background execution) are refused. A refused yield continues in the foreground; this guard does not stop commands already running. The write-generation bump for an admitted spawn or yield registration happens under the same lock `begin_submit` takes. Submission removes caller reports for registered edit checks and evaluates each current definition in this order:

| Condition | Submitted report |
| --- | --- |
| No recorded run | `not_run`: `not run during this task` |
| Fingerprint present but def_sha256 empty or different | `not_run`: `check definition changed or unavailable; rerun check` |
| Stored workspace digest and generation both match current values | Retain the recorded report |
| Recorded `not_run` | Retain its own reason, including launch failure or a change during execution |
| Otherwise, including absent fingerprint or unavailable current evidence | `not_run`: `workspace changed after the run…` |

#### Change details

Both freshness `not_run` details keep their prefix and then say which input differed, joined with `; `:

- Write generation: `write generation <before> -> <after>, last by <note>`. Every bump records a one-line note on the second line of the generation file (`<source> at HH:MM:SS`, UTC, at most 200 chars): `write_file <path>`, `write_file append <path>`, `edit_file <path>`, `edit_file patch`, `git fetch` (edit tasks only), `git push <branch>`, `run_command` (foreground, background and yield registration), and `delegate turn`. Files holding only the counter still read; the note is then omitted.
- Tree digest: `tree digest changed`, plus ` (HEAD moved)` when HEAD differs, plus `: ` and up to 5 sorted workspace-relative paths (each at most 120 chars) and ` (+N more)` when the two snapshots can tell them: changed status lines and dirty hashes for git, tree entries otherwise. During a run both snapshots are in memory. After a run, the check fingerprint also stores the run's snapshot when it is git-based with at most 500 status lines plus dirty hashes; otherwise only `tree digest changed` is reported.
- Missing evidence: `write generation unavailable` or `workspace snapshot unavailable`; after the run, an absent fingerprint gives `no fingerprint saved for the run`.

The whole detail is capped at 1,000 chars. Examples: `workspace changed during the run: write generation 3 -> 5, last by run_command at 09:31:02`; `workspace changed after the run: tree digest changed: src/a.rs, src/b.rs`.

Review uses a separate server-generated `workspace_unchanged` comparison against the claim snapshot. A difference fails the check; inability to compare gives `not_run` and a failed task. Caller reports cannot override that check.

## Evidence

- Registration: `crates/scv-call-cli/src/dev_mcp.rs#tools`, `crates/scv-call-cli/src/dev_mcp.rs#execute_tool`, `crates/scv-call-cli/src/main.rs#check_set_json`, `crates/scv-call-cli/src/main.rs#check_list_json`, `crates/scv-call-cli/src/main.rs#check_remove_json`, `crates/scv-call-core/src/lib.rs#set_check`, `crates/scv-call-core/src/lib.rs#list_checks`, `crates/scv-call-core/src/lib.rs#remove_check`, `crates/scv-call-core/src/lib.rs#validate_env_pass`, `crates/scv-call-core/src/lib.rs#workspace_key`, `crates/scv-call-core/src/lib.rs#DEFAULT_CHECK_TIMEOUT_SECS`.
- Execution: `crates/scv-call-server/src/lib.rs#call`, `crates/scv-call-app/src/lib.rs#CHECK_WAIT`, `crates/scv-call-app/src/lib.rs#run_check`, `crates/scv-call-app/src/lib.rs#run_check_command`, `crates/scv-call-app/src/lib.rs#map_run_output`, `crates/scv-call-core/src/lib.rs#BASE_ENV_PASS`, `crates/scv-call-workspace/src/run.rs#Tail` (and `Tail::render`, `CHECK_HEAD_LIMIT`), `crates/scv-call-workspace/src/run.rs#reader`, `crates/scv-call-workspace/src/run.rs#run_with_check_output` (and its `run_with_cancel` wrapper), `crates/scv-call-app/src/lib.rs#admit_spawn`.
- Termination: `crates/scv-call-app/src/lib.rs#cancel`, `crates/scv-call-app/src/lib.rs#clear_task_entries`, `crates/scv-call-app/src/lib.rs#clear_entries_locked`, `crates/scv-call-app/src/lib.rs#execute_check`, `crates/scv-call-workspace/src/run.rs#poll_child`, `crates/scv-call-workspace/src/run.rs#kill_tree`, `crates/scv-call-workspace/src/run.rs#wait_readers`.
- Freshness: `crates/scv-call-app/src/lib.rs#check_definition_digest`, `crates/scv-call-app/src/lib.rs#snapshot_fingerprint`, `crates/scv-call-app/src/lib.rs#workspace_change_detail`, `crates/scv-call-app/src/lib.rs#changed_snapshot_paths`, `crates/scv-call-app/src/lib.rs#stale_check_detail`, `crates/scv-call-app/src/lib.rs#bump_write_generation_file`, `crates/scv-call-app/src/lib.rs#execute_check`, `crates/scv-call-app/src/lib.rs#store_check_fingerprint`, `crates/scv-call-app/src/lib.rs#begin_submit`, `crates/scv-call-app/src/lib.rs#submit`, `crates/scv-call-app/src/lib.rs#workspace_check`.

## Verification

Static source and test review only; no build or test execution.

- Definition changes: `submit_invalidates_changed_check_definition` and `submit_invalidates_legacy_check_fingerprint`.
- Workspace changes: `run_check_marks_direct_fingerprint_change_during_run_as_not_run`, `run_check_marks_gitignored_wrapper_write_during_run_as_not_run`, `write_file_to_gitignored_path_after_passing_check_is_not_run_at_submit`.
- Change details: `workspace_change_detail_lists_at_most_five_paths`, `workspace_change_detail_stays_under_the_cap`, `stale_check_detail_names_paths_from_the_stored_snapshot`, `write_generation_note_is_one_bounded_line_and_old_files_still_read`.
- Cleanup: `run_timeout_kills_the_whole_process_group`, `run_returns_after_leader_exit_and_kills_background_children` and `cancel_signals_group_before_forcing_exit`.
