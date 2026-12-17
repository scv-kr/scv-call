//! `scv-call task watch --all`: follow every active task, and tasks created
//! later, in one process. Lines reuse the single-task watch formatting with a
//! short task id added; the command never exits on idle and exits 0 on
//! SIGINT/SIGTERM.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use anyhow::Result;
use scv_call_app::{ActivityEntry, ActivityKind, App, truncate_chars};
use scv_call_core::{Task, TaskState, WakeMode, now_rfc3339};
use serde_json::json;

use super::{
    EXIT_BROKEN_PIPE, EXIT_OK, UnclaimedTracker, WATCH_CANCEL_SETTLE, WATCH_POLL_MS,
    WATCH_TERMINAL_SETTLE, WATCH_WAKE_FAILED_GRACE, activity_line_tagged, assistant_display_name,
    failure_reason, format_task_state, is_unclaimed_state, is_wake_failed_text, local_parts,
    local_utc_offset_secs, printable, result_is_current, stall_event_line, state_event_line,
    unix_now_secs, watch_test_duration, write_stdout_line,
};

/// How often the store is listed for tasks created after start.
const WATCH_ALL_DISCOVER: Duration = Duration::from_secs(2);
/// Characters of the result summary or failure reason shown on the end line.
const END_SUMMARY_CHARS: usize = 200;
/// Characters of the task id shown on each line.
const SHORT_ID_CHARS: usize = 6;

pub(crate) fn short_id(id: &str) -> &str {
    let count = id.chars().count();
    if count <= SHORT_ID_CHARS {
        return id;
    }
    let start = id
        .char_indices()
        .nth(count - SHORT_ID_CHARS)
        .map_or(0, |(index, _)| index);
    &id[start..]
}

struct Follower {
    cursor: usize,
    latest_result_at: Option<String>,
    last_state: Option<TaskState>,
    terminal_since: Option<Instant>,
    wake_failed_since: Option<Instant>,
    wake_failed_announced: bool,
    unclaimed: UnclaimedTracker,
}

impl Follower {
    fn new(cursor: usize) -> Self {
        Self {
            cursor,
            latest_result_at: None,
            last_state: None,
            terminal_since: None,
            wake_failed_since: None,
            wake_failed_announced: false,
            unclaimed: UnclaimedTracker::default(),
        }
    }
}

struct Printer {
    machine: bool,
    offset: Option<i64>,
    last_date: Option<String>,
}

impl Printer {
    /// Writes one line; false means stdout is closed.
    fn line(&mut self, at: Option<&str>, line: &str) -> Result<bool> {
        if !self.machine
            && let Some(date) = at
                .and_then(|at| local_parts(at, self.offset))
                .map(|(d, _)| d)
            && self.last_date.as_deref() != Some(date.as_str())
        {
            if !write_stdout_line(&format!("--- {date} ---"))? {
                return Ok(false);
            }
            self.last_date = Some(date);
        }
        write_stdout_line(line)
    }

    fn entry(&mut self, task_id: &str, entry: &ActivityEntry) -> Result<bool> {
        if self.machine {
            let mut value = serde_json::to_value(entry)?;
            value["task_id"] = json!(task_id);
            return write_stdout_line(&value.to_string());
        }
        let line = activity_line_tagged(entry, self.offset, Some(short_id(task_id)));
        if line.is_empty() {
            return Ok(true);
        }
        self.line(Some(&entry.at), &line)
    }
}

fn one_line(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&joined, END_SUMMARY_CHARS)
}

/// The end line's detail: the result summary head, else the failure reason.
fn end_detail(task: &Task) -> Option<(&'static str, String)> {
    if let Some(result) = task.result.as_ref()
        && matches!(task.state, TaskState::Completed | TaskState::Failed)
        && !result.summary.trim().is_empty()
    {
        return Some(("result_summary", one_line(&result.summary)));
    }
    failure_reason(task).map(|reason| ("reason", one_line(&reason)))
}

fn end_line(task: &Task, cursor: usize, machine: bool) -> String {
    let detail = end_detail(task);
    if machine {
        let mut value = json!({
            "kind": "end",
            "task_id": task.id,
            "assistant": assistant_display_name(&task.assistant),
            "state": format_task_state(task.state),
            "next_cursor": cursor,
        });
        if let Some((key, text)) = detail {
            value[key] = json!(text);
        }
        return value.to_string();
    }
    let mut line = format!(
        "{} [{}]  {}",
        printable(assistant_display_name(&task.assistant)),
        printable(short_id(&task.id)),
        format_task_state(task.state)
    );
    if let Some((_, text)) = detail {
        line.push_str(": ");
        line.push_str(&printable(&text));
    }
    line
}

enum Step {
    Continue,
    Ended,
    BrokenPipe,
}

/// One poll of one followed task: print new activity, stall and wake-failed
/// notices, and the end line once the task is terminal and settled.
async fn step(app: &App, id: &str, f: &mut Follower, out: &mut Printer) -> Result<Step> {
    let reader = app.clone();
    let task_id = id.to_owned();
    let cursor = f.cursor;
    let Ok(Ok(((entries, next), task, wake))) =
        tokio::task::spawn_blocking(move || -> Result<_> {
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
        .await
    else {
        // A task file that cannot be read this tick is retried on the next.
        return Ok(Step::Continue);
    };
    f.cursor = next;
    for entry in &entries {
        if entry.kind == ActivityKind::Result
            && f.latest_result_at.as_ref().is_none_or(|at| entry.at > *at)
        {
            f.latest_result_at = Some(entry.at.clone());
        }
        // The activity line already tells a person; a JSON consumer still
        // needs the state event, which carries the resume cursor.
        if !out.machine && entry.kind == ActivityKind::State && is_wake_failed_text(&entry.text) {
            f.wake_failed_announced = true;
        }
        if !out.entry(id, entry)? {
            return Ok(Step::BrokenPipe);
        }
    }
    let now = Instant::now();
    if Some(task.state) != f.last_state {
        f.last_state = Some(task.state);
        if task.state != TaskState::WakeFailed {
            f.wake_failed_since = None;
            f.wake_failed_announced = false;
        }
    }
    if task.state == TaskState::WakeFailed {
        let since = *f.wake_failed_since.get_or_insert(now);
        let grace = watch_test_duration(
            "SCV_CALL_TEST_WATCH_WAKE_FAILED_GRACE_MS",
            WATCH_WAKE_FAILED_GRACE,
        );
        if !f.wake_failed_announced && now.duration_since(since) >= grace {
            f.wake_failed_announced = true;
            let line = if out.machine {
                state_event_line(&task, f.cursor, None)?
            } else {
                let at = task
                    .history
                    .iter()
                    .rev()
                    .find(|change| change.to == TaskState::WakeFailed)
                    .map(|change| change.at.clone())
                    .unwrap_or_else(now_rfc3339);
                let clock = local_parts(&at, out.offset)
                    .map(|(_, clock)| clock)
                    .unwrap_or(at);
                format!(
                    "{clock} {} [{}]  wake failed: {}",
                    printable(assistant_display_name(&task.assistant)),
                    printable(short_id(&task.id)),
                    printable(&failure_reason(&task).unwrap_or_else(|| "unknown reason".into()))
                )
            };
            if !out.line(None, &line)? {
                return Ok(Step::BrokenPipe);
            }
        }
    }
    let wake_mode = wake.unwrap_or(WakeMode::McpEvents);
    for notice in f.unclaimed.take_notices(&task, &wake_mode, unix_now_secs()) {
        let line = if out.machine {
            stall_event_line(&task, f.cursor, &notice)?
        } else {
            format!("[{}] {}", printable(short_id(&task.id)), notice.text)
        };
        if !out.line(None, &line)? {
            return Ok(Step::BrokenPipe);
        }
    }
    if task.state.is_terminal() {
        let since = *f.terminal_since.get_or_insert(now);
        let settle = watch_test_duration(
            "SCV_CALL_TEST_WATCH_TERMINAL_SETTLE_MS",
            WATCH_TERMINAL_SETTLE,
        );
        let expects_result =
            task.result.is_some() && matches!(task.state, TaskState::Completed | TaskState::Failed);
        let ready = if expects_result {
            f.latest_result_at
                .as_deref()
                .is_some_and(|at| result_is_current(&task, at))
                || since.elapsed() >= settle
        } else {
            since.elapsed() >= WATCH_CANCEL_SETTLE
        };
        if !ready {
            return Ok(Step::Continue);
        }
        if !out.line(None, &end_line(&task, f.cursor, out.machine))? {
            return Ok(Step::BrokenPipe);
        }
        return Ok(Step::Ended);
    }
    Ok(Step::Continue)
}

/// Lists tasks (optionally for one assistant); None when the store cannot be read this tick.
async fn list_tasks(app: &App, assistant: Option<&str>) -> Option<Vec<Task>> {
    let reader = app.clone();
    let assistant = assistant.map(str::to_owned);
    tokio::task::spawn_blocking(move || reader.store().list(assistant.as_deref()))
        .await
        .ok()?
        .ok()
}

/// Current end of a task's activity log, so a task already running at start
/// prints only lines recorded after start.
async fn activity_end(app: &App, id: &str) -> usize {
    let reader = app.clone();
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || reader.task_activity_since(&id, 0))
        .await
        .ok()
        .and_then(Result::ok)
        .map_or(0, |(_, end)| end)
}

pub(crate) async fn watch_all(app: &App, assistant: Option<&str>, machine: bool) -> Result<u8> {
    let offset = if machine {
        None
    } else {
        tokio::task::spawn_blocking(local_utc_offset_secs).await?
    };
    let mut out = Printer {
        machine,
        offset,
        last_date: None,
    };
    let discover_every =
        watch_test_duration("SCV_CALL_TEST_WATCH_ALL_DISCOVER_MS", WATCH_ALL_DISCOVER);
    let poll = Duration::from_millis(WATCH_POLL_MS);

    // Every task present at start is "seen": active ones are followed from
    // the current end of their log, finished ones are never printed.
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut following: BTreeMap<String, Follower> = BTreeMap::new();
    let mut started = false;
    while !started {
        if let Some(tasks) = list_tasks(app, assistant).await {
            for task in tasks {
                if !task.state.is_terminal() {
                    let end = activity_end(app, &task.id).await;
                    following.insert(task.id.clone(), Follower::new(end));
                }
                seen.insert(task.id);
            }
            started = true;
        } else {
            tokio::time::sleep(discover_every).await;
        }
    }

    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut last_discover = Instant::now();
    loop {
        if last_discover.elapsed() >= discover_every {
            last_discover = Instant::now();
            if let Some(tasks) = list_tasks(app, assistant).await {
                for task in tasks {
                    if seen.insert(task.id.clone()) {
                        // Created after start: print from its beginning.
                        following.insert(task.id, Follower::new(0));
                    }
                }
            }
        }
        let ids: Vec<String> = following.keys().cloned().collect();
        for id in ids {
            let Some(follower) = following.get_mut(&id) else {
                continue;
            };
            match step(app, &id, follower, &mut out).await? {
                Step::Continue => {}
                Step::Ended => {
                    following.remove(&id);
                }
                Step::BrokenPipe => return Ok(EXIT_BROKEN_PIPE),
            }
        }
        #[cfg(unix)]
        {
            tokio::select! {
                _ = tokio::time::sleep(poll) => {}
                _ = &mut ctrl_c => return Ok(EXIT_OK),
                _ = terminate.recv() => return Ok(EXIT_OK),
            }
        }
        #[cfg(not(unix))]
        {
            tokio::select! {
                _ = tokio::time::sleep(poll) => {}
                _ = &mut ctrl_c => return Ok(EXIT_OK),
            }
        }
    }
}
