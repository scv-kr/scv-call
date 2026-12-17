//! Shared harness for the scv-call-delegate integration tests (PD5).
//!
//! Real coding agents never run here. Each test writes a small fake agent
//! shell script and runs it through
//! [`Delegations::with_program_override`]. The scripts speak the two
//! adapter shapes from the memo: claude-style JSONL (`system` init with
//! `session_id`, `assistant` messages, `result` with `is_error`) and
//! codex-style JSONL (`thread.started` with `thread_id`, `turn.completed`).
//! Every script records the argv it received (`args.log`, one `---`
//! separated block per invocation) and its stdin (`stdin-<pid>.txt`) so the
//! tests can check resume arguments and prompt delivery.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use scv_call_delegate::adapter::AgentKind;
use scv_call_delegate::runner::{Delegations, ReadResult, SessionRecord, TurnState};

/// Generous wait for things that must happen (spawn, cancel, reconnect).
pub const PATIENT: Duration = Duration::from_secs(20);
/// Poll step while waiting.
pub const STEP: Duration = Duration::from_millis(100);

/// Native id the fake claude script reports in its init frame.
pub const NATIVE_CLAUDE: &str = "123e4567-e89b-12d3-a456-426614174000";
/// Native id the fake codex script reports in `thread.started`.
pub const NATIVE_CODEX: &str = "thr-abc123";

static SEQ: AtomicUsize = AtomicUsize::new(0);

pub struct Paths {
    pub base: PathBuf,
    pub state: PathBuf,
    pub workspace: PathBuf,
}

pub fn fresh_paths(tag: &str) -> Paths {
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let base = std::env::temp_dir().join(format!(
        "scv-call-delegate-test-{}-{tag}-{n}",
        std::process::id()
    ));
    let state = base.join("state");
    let workspace = base.join("work");
    std::fs::create_dir_all(&state).expect("create state dir");
    std::fs::create_dir_all(&workspace).expect("create workspace dir");
    Paths {
        base,
        state,
        workspace,
    }
}

/// Preamble every fake script starts with: append one `---` separated argv
/// block to `args.log`, then save stdin to `stdin-<pid>.txt`.
pub const RECORD_PREAMBLE: &str = r#"DIR=$(dirname "$0")
{
echo "---"
printf '%s\n' "$@"
} >> "$DIR/args.log"
cat > "$DIR/stdin-$$.txt"
"#;

pub fn write_script(paths: &Paths, name: &str, body: &str) -> PathBuf {
    let path = paths.base.join(name);
    std::fs::write(&path, body).expect("write fake agent script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake agent script");
    }
    path
}

pub fn claude_ok_script() -> String {
    format!(
        r#"{RECORD_PREAMBLE}echo '{{"type":"system","subtype":"init","session_id":"{NATIVE_CLAUDE}"}}'
echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"working on it"}}]}}}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"final answer here"}}'
"#
    )
}

pub fn claude_error_script() -> String {
    format!(
        r#"{RECORD_PREAMBLE}echo '{{"type":"system","subtype":"init","session_id":"{NATIVE_CLAUDE}"}}'
echo '{{"type":"result","subtype":"error_during_execution","is_error":true,"result":"boom: model exploded"}}'
"#
    )
}

pub fn claude_no_result_script() -> String {
    format!(
        r#"{RECORD_PREAMBLE}echo '{{"type":"system","subtype":"init","session_id":"{NATIVE_CLAUDE}"}}'
echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"working on it"}}]}}}}'
"#
    )
}

pub fn claude_nonzero_script() -> String {
    format!(
        r#"{RECORD_PREAMBLE}echo '{{"type":"system","subtype":"init","session_id":"{NATIVE_CLAUDE}"}}'
echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"working on it"}}]}}}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"final answer here"}}'
exit 3
"#
    )
}

/// Sleeps in foreground plus one background child (whose pid goes to
/// `child.pid`), so cancel tests can prove the whole group is gone.
pub fn sleep_script() -> String {
    format!(
        r#"{RECORD_PREAMBLE}/bin/sleep 120 &
echo $! > "$DIR/child.pid"
/bin/sleep 120
"#
    )
}

pub fn codex_ok_script() -> String {
    format!(
        r#"{RECORD_PREAMBLE}echo '{{"type":"thread.started","thread_id":"{NATIVE_CODEX}"}}'
echo '{{"type":"turn.started"}}'
echo '{{"type":"item.completed","item":{{"id":"i1","type":"agent_message","text":"codex working"}}}}'
echo '{{"type":"turn.completed","usage":{{"input_tokens":10,"output_tokens":5}}}}'
"#
    )
}

pub fn env_script() -> String {
    format!(
        r#"{RECORD_PREAMBLE}/usr/bin/env | /usr/bin/sort > "$DIR/env.txt"
echo '{{"type":"system","subtype":"init","session_id":"{NATIVE_CLAUDE}"}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"env done"}}'
"#
    )
}

pub fn many_events_script(count: u32) -> String {
    format!(
        r#"{RECORD_PREAMBLE}echo '{{"type":"system","subtype":"init","session_id":"{NATIVE_CLAUDE}"}}'
i=1
while [ "$i" -le {count} ]; do
echo "{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"line $i\"}}]}}}}"
i=$((i + 1))
done
echo '{{"type":"result","subtype":"success","is_error":false,"result":"many done"}}'
"#
    )
}

pub fn open_delegations(paths: &Paths, kind: AgentKind, script: &Path) -> Delegations {
    Delegations::open(&paths.state)
        .expect("open delegations")
        .with_program_override(
            kind,
            vec!["sh".to_owned(), script.to_string_lossy().into_owned()],
        )
}

pub fn start_turn(
    d: &Delegations,
    task: &str,
    workspace: &Path,
    agent: AgentKind,
    instructions: &str,
) -> SessionRecord {
    d.start(task, workspace, agent, None, &[], instructions)
        .expect("start turn")
}

/// Poll `read` until the latest turn reaches `want`.
pub fn wait_turn(d: &Delegations, task: &str, session: &str, want: TurnState) -> ReadResult {
    let start = Instant::now();
    loop {
        let result = d.read(task, session, None).expect("read turn");
        if result.state == want {
            return result;
        }
        if start.elapsed() > PATIENT {
            panic!(
                "turn did not reach {want:?} in time (still {:?})",
                result.state
            );
        }
        std::thread::sleep(STEP);
    }
}

pub fn session_record(d: &Delegations, task: &str) -> SessionRecord {
    let sessions = d.sessions(task).expect("list sessions");
    assert_eq!(sessions.len(), 1, "one session expected: {sessions:?}");
    sessions.into_iter().next().unwrap()
}

/// One argv vector per script invocation, in order.
pub fn argv_invocations(base: &Path) -> Vec<Vec<String>> {
    let log = std::fs::read_to_string(base.join("args.log")).unwrap_or_default();
    log.split("\n---\n")
        .filter_map(|block| {
            let args: Vec<String> = block
                .lines()
                .filter(|line| *line != "---" && !line.is_empty())
                .map(str::to_owned)
                .collect();
            (!args.is_empty()).then_some(args)
        })
        .collect()
}

/// Contents of every `stdin-<pid>.txt` the script saved.
pub fn stdin_texts(base: &Path) -> Vec<String> {
    let mut texts = Vec::new();
    for entry in std::fs::read_dir(base).expect("read script dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("stdin-") && name.ends_with(".txt") {
            texts.push(std::fs::read_to_string(entry.path()).expect("read stdin log"));
        }
    }
    texts
}

pub fn pid_alive(pid: i32) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
}

pub fn wait_pid_gone(pid: i32, what: &str) {
    let start = Instant::now();
    while pid_alive(pid) {
        if start.elapsed() > PATIENT {
            panic!("{what} (pid {pid}) still alive after cancel");
        }
        std::thread::sleep(STEP);
    }
}
