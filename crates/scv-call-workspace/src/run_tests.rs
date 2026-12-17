use super::run::{CHECK_HEAD_LIMIT, COMMAND_OUTPUT_HALF, COMMAND_OUTPUT_LIMIT, OUTPUT_LIMIT};
use super::*;
use std::time::{Duration, Instant};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "scv-call-workspace-run-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn open(&self, mode: AccessMode) -> Workspace {
        Workspace::open(&self.0, mode).unwrap()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn path_env() -> Vec<String> {
    vec!["PATH".to_string()]
}

fn command_env() -> Vec<String> {
    ["PATH", "HOME", "USER", "LANG", "LC_ALL", "TMPDIR"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

#[test]
fn run_rejects_read_only_before_starting_process() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadOnly);
    let marker = tmp.0.join("ran");
    let script = format!("touch {}", marker.display());
    let argv = ["sh".to_string(), "-c".to_string(), script];
    let err = ws
        .run(&argv, &path_env(), Duration::from_secs(5))
        .unwrap_err();
    assert!(matches!(err, Error::ReadOnly));
    assert!(!marker.exists());
}

#[test]
fn run_rejects_empty_argv() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let err = ws
        .run(&[], &path_env(), Duration::from_secs(1))
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)));
}

#[test]
fn run_reports_spawn_failure_as_io() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let argv = ["scv-call-workspace-missing-program".to_string()];
    let err = ws
        .run(&argv, &path_env(), Duration::from_secs(1))
        .unwrap_err();
    assert!(matches!(err, Error::Io(_)));
}

#[cfg(unix)]
#[test]
fn run_reports_exit_code_and_workspace_root() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    fs::write(tmp.0.join("input.txt"), "from-root").unwrap();

    let ok = ws
        .run(
            &["sh".into(), "-c".into(), "cat input.txt".into()],
            &path_env(),
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(ok.exit_code, Some(0));
    assert!(!ok.timed_out);
    assert_eq!(ok.output, "from-root");

    let failed = ws
        .run(
            &["sh".into(), "-c".into(), "printf bad; exit 7".into()],
            &path_env(),
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(failed.exit_code, Some(7));
    assert!(!failed.timed_out);
    assert_eq!(failed.output, "bad");
}

#[cfg(unix)]
#[test]
fn run_captures_stdout_and_stderr_and_closes_stdin() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let combined = ws
        .run(
            &[
                "sh".into(),
                "-c".into(),
                "printf out; printf err >&2".into(),
            ],
            &path_env(),
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(combined.exit_code, Some(0));
    assert!(combined.output.contains("out"));
    assert!(combined.output.contains("err"));
    assert_eq!(combined.output.len(), 6);

    let closed = ws
        .run(
            &["sh".into(), "-c".into(), "cat; printf done".into()],
            &path_env(),
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(closed.exit_code, Some(0));
    assert!(!closed.timed_out);
    assert_eq!(closed.output, "done");
}

#[cfg(unix)]
#[test]
fn run_keeps_only_the_tail_of_large_output() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    fs::write(tmp.0.join("big"), "a".repeat(100_000)).unwrap();
    let out = ws
        .run(
            &["sh".into(), "-c".into(), "cat big; printf TAIL".into()],
            &path_env(),
            Duration::from_secs(10),
        )
        .unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert!(!out.timed_out);
    let body = out
        .output
        .strip_prefix("[truncated]\n")
        .expect("truncation marker");
    assert!(body.len() <= OUTPUT_LIMIT);
    assert!(body.len() > OUTPUT_LIMIT - 16);
    assert!(body.ends_with("TAIL"));
    assert!(body[..body.len() - 4].bytes().all(|byte| byte == b'a'));
}

#[cfg(unix)]
#[test]
fn failed_run_keeps_the_start_and_the_end_of_large_output() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    fs::write(tmp.0.join("big"), "a".repeat(100_000)).unwrap();
    let out = ws
        .run(
            &[
                "sh".into(),
                "-c".into(),
                "printf 'Compiling start\n'; cat big; \
                 printf '\nfailures:\n    demo::fails\n\ntest result: FAILED. 1 passed; 1 failed\n'; \
                 exit 101"
                    .into(),
            ],
            &path_env(),
            Duration::from_secs(10),
        )
        .unwrap();
    assert_eq!(out.exit_code, Some(101));
    let (head, tail) = out
        .output
        .split_once("\n[truncated: ")
        .expect("omission marker");
    let (marker, tail) = tail.split_once("]\n").expect("marker end");
    assert!(head.starts_with("Compiling start\n"), "{head:?}");
    assert_eq!(head.len(), CHECK_HEAD_LIMIT);
    assert!(
        tail.ends_with("failures:\n    demo::fails\n\ntest result: FAILED. 1 passed; 1 failed\n")
    );
    assert_eq!(head.len() + tail.len(), OUTPUT_LIMIT);
    let total = "Compiling start\n".len() + 100_000 + 68;
    let omitted = total - OUTPUT_LIMIT;
    assert_eq!(
        marker,
        format!("{omitted} bytes omitted between the start and the end of the output")
    );
}

#[cfg(unix)]
#[test]
fn failed_run_output_cuts_stay_on_scalar_boundaries() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    // One ASCII byte then two-byte scalars: every even offset is a
    // continuation byte, so both cuts would split a scalar.
    fs::write(tmp.0.join("big"), format!("x{}", "é".repeat(30_000))).unwrap();
    let out = ws
        .run(
            &[
                "sh".into(),
                "-c".into(),
                "cat big; printf ' END'; exit 1".into(),
            ],
            &path_env(),
            Duration::from_secs(10),
        )
        .unwrap();
    assert_eq!(out.exit_code, Some(1));
    assert!(!out.output.contains('\u{FFFD}'), "a cut split a scalar");
    let (head, tail) = out.output.split_once("\n[truncated: ").unwrap();
    assert!(head.starts_with('x'));
    assert!(head.len() <= CHECK_HEAD_LIMIT);
    assert!(tail.ends_with("é END"));
}

#[cfg(unix)]
#[test]
fn passed_run_drops_a_partial_scalar_at_the_tail_boundary() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let suffix = "x".repeat(OUTPUT_LIMIT - 1);
    let data = format!("prefix한{suffix}");
    fs::write(tmp.0.join("big"), &data).unwrap();
    let result = ws
        .run(
            &["cat".into(), "big".into()],
            &path_env(),
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.output, format!("[truncated]\n{suffix}"));
    assert_eq!(result.output_end, data.len() as u64);
}

#[cfg(unix)]
#[test]
fn passed_run_keeps_the_tail_only_marker() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    fs::write(tmp.0.join("big"), "a".repeat(100_000)).unwrap();
    let out = ws
        .run(
            &["sh".into(), "-c".into(), "printf HEAD; cat big".into()],
            &path_env(),
            Duration::from_secs(10),
        )
        .unwrap();
    assert!(out.output.starts_with("[truncated]\n"));
    assert!(!out.output.contains("HEAD"));
}

#[cfg(unix)]
#[test]
fn run_timeout_kills_the_whole_process_group() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let marker = tmp.0.join("grandchild-survived");
    let script = format!(
        "echo started; sh -c 'sleep 1; touch {}' & wait",
        marker.display()
    );
    let started = Instant::now();
    let out = ws
        .run(
            &["sh".into(), "-c".into(), script],
            &path_env(),
            Duration::from_millis(500),
        )
        .unwrap();
    assert!(out.timed_out);
    assert_eq!(out.exit_code, None);
    assert!(out.output.contains("started"));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout did not return promptly"
    );

    std::thread::sleep(Duration::from_millis(1200));
    assert!(!marker.exists());
}

#[cfg(unix)]
#[test]
fn run_returns_after_leader_exit_and_kills_background_children() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let pid_file = tmp.0.join("child.pid");
    let script = format!("sleep 30 & echo $! > {}; echo done", pid_file.display());
    let started = Instant::now();
    let out = ws
        .run(
            &["sh".into(), "-c".into(), script],
            &path_env(),
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert!(!out.timed_out);
    assert_eq!(out.output, "done\n");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "background child kept the pipes open"
    );

    let pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
    assert!(!pid.is_empty());
    let mut alive = true;
    for _ in 0..50 {
        let status = std::process::Command::new("kill")
            .args(["-0", &pid])
            .status()
            .unwrap();
        if !status.success() {
            alive = false;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!alive, "background child {pid} is still alive");
}

#[cfg(unix)]
#[test]
fn run_timeout_drains_output_from_an_escaped_group_child() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let out = ws
        .run(
            &[
                "sh".into(),
                "-c".into(),
                "/usr/bin/setsid sh -c 'sleep 0.4; echo late-tail' & /bin/sleep 30".into(),
            ],
            &path_env(),
            Duration::from_millis(150),
        )
        .unwrap();
    assert!(out.timed_out);
    assert!(
        out.output.contains("late-tail"),
        "timeout output was not drained: {:?}",
        out.output
    );
}

#[cfg(unix)]
#[test]
fn run_returns_after_a_fresh_drain_deadline_when_escaped_child_holds_pipes() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let pid_file = tmp.0.join("escaped.pid");
    // The leader must not exit until the child has left the process group:
    // `run` SIGKILLs the whole group once the leader exits, and under load
    // that can reach the backgrounded child before it runs setsid. The child
    // writes its pid (atomically, via rename) only after setsid, so waiting
    // for the file guarantees it escaped before the leader exits.
    let script = format!(
        "/usr/bin/setsid sh -c 'echo $$ > {pid}.tmp && mv {pid}.tmp {pid}; exec /bin/sleep 30' &\n\
         while [ ! -s {pid} ]; do sleep 0.01; done\n\
         echo done",
        pid = pid_file.display()
    );
    let started = Instant::now();
    let out = ws
        .run(
            &["sh".into(), "-c".into(), script],
            &path_env(),
            Duration::from_secs(8),
        )
        .unwrap();
    let pid = fs::read_to_string(&pid_file)
        .unwrap_or_else(|err| panic!("escaped child pid: {err:?}; output: {:?}", out.output))
        .trim()
        .to_string();
    assert!(!pid.is_empty());
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid])
        .status();
    assert_eq!(out.exit_code, Some(0));
    assert!(!out.timed_out);
    assert!(out.output.contains("done"));
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "escaped child held the run past the drain deadline: {:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
#[test]
fn run_clears_environment_and_passes_only_requested_names() {
    const NAME: &str = "SCV_CALL_WORKSPACE_RUN_ENV_TEST";
    if std::env::var_os(NAME).is_none() {
        let exe = std::env::current_exe().unwrap();
        let output = std::process::Command::new(exe)
            .arg("run_clears_environment_and_passes_only_requested_names")
            .env(NAME, "secret-value")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "inner test failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let script = "printf %s \"$SCV_CALL_WORKSPACE_RUN_ENV_TEST\"".to_string();
    let hidden = ws
        .run(
            &["sh".into(), "-c".into(), script.clone()],
            &path_env(),
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(hidden.exit_code, Some(0));
    assert!(hidden.output.is_empty());

    let visible = ws
        .run(
            &["sh".into(), "-c".into(), script],
            &["PATH".to_string(), NAME.to_string()],
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(visible.exit_code, Some(0));
    assert_eq!(visible.output, "secret-value");
}

#[cfg(unix)]
#[test]
fn cancel_signals_group_before_forcing_exit() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let script = r#"trap 'echo received > term' TERM
sleep 30 &
echo ready > ready
wait
while :; do sleep 1; done"#;
    let start = Instant::now();
    let result = ws.run_with_cancel(
        &["sh".into(), "-c".into(), script.into()],
        &path_env(),
        Duration::from_secs(5),
        || tmp.0.join("ready").exists(),
    );
    assert!(
        matches!(result, Err(Error::Io(ref err)) if err.kind() == std::io::ErrorKind::Interrupted),
        "{result:?}"
    );
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(tmp.0.join("term").exists());
}

#[cfg(unix)]
#[test]
fn background_termination_reports_signal() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let mut process = ws
        .start_background("exec sleep 300", None, &[], || Ok(()))
        .unwrap();
    assert_eq!(process.read(0).unwrap().signal, None);
    assert!(process.terminate().unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    while process.running().unwrap() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let page = process.read(0).unwrap();
    assert_eq!(page.exit_code, None);
    assert!(matches!(page.signal, Some(15 | 9)));
}

#[cfg(unix)]
#[test]
fn output_watch_wakes_on_new_output_and_times_out_without_it() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let process = ws
        .start_background(
            "sleep 0.3; printf x; exec sleep 300",
            None,
            &path_env(),
            || Ok(()),
        )
        .unwrap();
    let watch = process.output_watch();
    assert_eq!(watch.end(), 0);
    let started = Instant::now();
    assert!(watch.wait_past(0, Duration::from_secs(10)));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(watch.end(), 1);
    let started = Instant::now();
    assert!(!watch.wait_past(1, Duration::from_millis(200)));
    assert!(started.elapsed() >= Duration::from_millis(200));
}

#[cfg(unix)]
#[test]
fn background_ring_reports_dropped_bytes_and_pages_after_exit() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let mut process = ws
        .start_background("head -c 1048580 /dev/zero; exit 7", None, &[], || Ok(()))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while process.running().unwrap() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let page = process.read(0).unwrap();
    assert!(page.dropped);
    assert_eq!(page.exit_code, Some(7));
    assert_eq!(page.signal, None);
    assert_eq!(page.output.len(), COMMAND_OUTPUT_LIMIT);
    assert_eq!(page.next, 65540);
    let next = process.read(page.next).unwrap();
    assert!(!next.dropped);
    assert_eq!(next.next, 131076);
    assert!(!process.terminate().unwrap());
}

#[cfg(unix)]
#[test]
fn background_read_keeps_split_utf8_scalar_for_next_read() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let mut process = ws
        .start_background(
            "printf 'a\\xc3'; sleep 1; printf '\\xa9b'",
            None,
            &[],
            || Ok(()),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut page = process.read(0).unwrap();
    while page.running && page.output.is_empty() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
        page = process.read(0).unwrap();
    }
    assert!(page.running, "page: {:?}", page.output);
    assert_eq!(page.output, "a");
    assert_eq!(page.next, 1);
    while process.running().unwrap() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let rest = process.read(page.next).unwrap();
    assert_eq!(rest.output, "\u{e9}b");
    assert_eq!(rest.next, 4);
    assert_eq!(rest.exit_code, Some(0));
}

#[cfg(unix)]
#[test]
fn run_command_separates_streams_uses_cwd_and_reports_exit_code() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    fs::create_dir(tmp.0.join("sub")).unwrap();
    let out = ws
        .run_command(
            "printf out; printf err >&2; pwd; exit 7",
            Some("sub"),
            &command_env(),
            Duration::from_secs(5),
            || false,
        )
        .unwrap();
    assert_eq!(out.0, Some(7));
    assert!(!out.1);
    assert!(out.2 < 5_000, "duration_ms: {}", out.2);
    assert!(out.3.starts_with("out"), "stdout: {:?}", out.3);
    assert!(out.3.contains("/sub\n"), "stdout: {:?}", out.3);
    assert_eq!(out.4, "err");
    assert!(!out.5);
    assert!(!out.6);
}

#[cfg(unix)]
#[test]
fn run_command_keeps_head_and_tail_of_each_stream() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let command = r#"head -c 70000 /dev/zero | tr '\0' a; printf TAIL; head -c 70000 /dev/zero | tr '\0' b >&2; printf ERR >&2"#;
    let out = ws
        .run_command(
            command,
            None,
            &command_env(),
            Duration::from_secs(10),
            || false,
        )
        .unwrap();
    assert_eq!(out.0, Some(0));
    assert!(!out.1);
    assert!(out.5, "stdout must be marked truncated");
    assert!(out.6, "stderr must be marked truncated");

    let stdout_parts: Vec<&str> = out.3.split("\n[truncated]\n").collect();
    assert_eq!(stdout_parts.len(), 2, "marker missing from stdout");
    assert_eq!(stdout_parts[0].len(), COMMAND_OUTPUT_HALF);
    assert!(stdout_parts[0].bytes().all(|byte| byte == b'a'));
    assert_eq!(stdout_parts[1].len(), COMMAND_OUTPUT_HALF);
    assert!(stdout_parts[1].ends_with("TAIL"));
    assert!(
        stdout_parts[1][..COMMAND_OUTPUT_HALF - 4]
            .bytes()
            .all(|byte| byte == b'a')
    );

    let stderr_parts: Vec<&str> = out.4.split("\n[truncated]\n").collect();
    assert_eq!(stderr_parts.len(), 2, "marker missing from stderr");
    assert_eq!(stderr_parts[0].len(), COMMAND_OUTPUT_HALF);
    assert!(stderr_parts[0].bytes().all(|byte| byte == b'b'));
    assert_eq!(stderr_parts[1].len(), COMMAND_OUTPUT_HALF);
    assert!(stderr_parts[1].ends_with("ERR"));
    assert!(
        stderr_parts[1][..COMMAND_OUTPUT_HALF - 3]
            .bytes()
            .all(|byte| byte == b'b')
    );
}

#[cfg(unix)]
#[test]
fn run_command_truncation_preserves_utf8_boundaries() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let expected = "한".repeat(COMMAND_OUTPUT_HALF / 3);
    let output = ws
        .run_command(
            "awk 'BEGIN {for (i = 0; i < 24000; i++) printf \"한\"}'",
            None,
            &command_env(),
            Duration::from_secs(10),
            || false,
        )
        .unwrap();

    assert_eq!(output.0, Some(0));
    assert!(output.5);
    let (head, tail) = output.3.split_once("\n[truncated]\n").unwrap();
    for part in [head, tail] {
        assert!(!part.contains(char::REPLACEMENT_CHARACTER));
        assert!(part.len() <= COMMAND_OUTPUT_HALF);
        assert_eq!(part, expected);
    }
}

#[cfg(unix)]
#[test]
fn run_command_does_not_truncate_output_at_the_limit() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let out = ws
        .run_command(
            &format!("head -c {COMMAND_OUTPUT_LIMIT} /dev/zero | tr '\\0' c"),
            None,
            &command_env(),
            Duration::from_secs(10),
            || false,
        )
        .unwrap();
    assert_eq!(out.0, Some(0));
    assert!(!out.5);
    assert_eq!(out.3.len(), COMMAND_OUTPUT_LIMIT);
    assert!(out.3.bytes().all(|byte| byte == b'c'));
}

#[test]
fn boundary_denials_filter_workspace_relative_and_unrelated_paths() {
    let output = "\
cat: /project/log: Permission denied
cat: relative/file: Permission denied
cat: /missing: No such file or directory
cat: '/other/a b': Permission denied
Permission denied: \"/project-old/x\"
cat: /project/../outside: Permission denied
cat: /other/a: Permission denied
cat: /other/a: Permission denied";
    assert_eq!(
        boundary_denials(output, Path::new("/project")),
        [
            "/other/a b",
            "/project-old/x",
            "/project/../outside",
            "/other/a"
        ]
    );
}

#[test]
fn boundary_denials_cap_unique_paths_in_output_order() {
    let output = "Permission denied: /b /b /a /c /d /e /f\nPermission denied: /g";
    assert_eq!(
        boundary_denials(output, Path::new("/project")),
        ["/b", "/a", "/c", "/d", "/e"]
    );
}

fn sandbox_workspace(tmp: &Temp) -> Workspace {
    let root = tmp.0.join("project");
    fs::create_dir(&root).unwrap();
    let mut ws = Workspace::open(&root, AccessMode::ReadWrite).unwrap();
    ws.set_sandbox(Some(SandboxPolicy {
        temp_dir: ws.root().join(".scv-call-tmp/task"),
        cache_dir: ws.root().join(".scv-call-cache"),
    }));
    ws
}

fn sandbox_command(ws: &Workspace, command: &str) -> Result<run::RunCommandResult, Error> {
    ws.run_command(command, None, &path_env(), Duration::from_secs(5), || false)
}

#[cfg(target_os = "linux")]
fn supports_landlock_v2() -> bool {
    use landlock::{ABI, Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr};

    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(ABI::V2))
        .is_ok()
}

#[cfg(target_os = "linux")]
thread_local! {
    pub(super) static EXTRA_SANDBOX_RULE: std::cell::Cell<Option<landlock::PathBeneath<landlock::PathFd>>> =
        const { std::cell::Cell::new(None) };
}

#[test]
fn sandbox_unavailable_never_runs_command() {
    let tmp = Temp::new();
    let ws = sandbox_workspace(&tmp);
    #[cfg(target_os = "linux")]
    {
        use landlock::{
            AccessFs, AccessNet, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
        };

        if Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessNet::BindTcp | AccessNet::ConnectTcp)
            .is_ok()
        {
            let file = PathFd::new("/dev/null").unwrap();
            let incompatible_rule = PathBeneath::new(file, AccessFs::ReadFile | AccessFs::ReadDir)
                .set_compatibility(CompatLevel::SoftRequirement);
            EXTRA_SANDBOX_RULE.set(Some(incompatible_rule));
        }
    }
    let result = sandbox_command(&ws, "touch ran");
    assert!(!ws.root().join("ran").exists());
    assert!(
        matches!(result, Err(Error::SandboxUnavailable(_))),
        "{result:?}"
    );
    #[cfg(target_os = "linux")]
    assert!(EXTRA_SANDBOX_RULE.take().is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_cat_reads_inside_but_not_outside() {
    if !supports_landlock_v2() {
        return;
    }
    let tmp = Temp::new();
    let mut ws = sandbox_workspace(&tmp);
    fs::write(tmp.0.join("outside"), "outside").unwrap();
    fs::write(ws.root().join("inside"), "inside").unwrap();

    let inside = sandbox_command(&ws, "cat inside").unwrap();
    assert_eq!(inside.0, Some(0), "{inside:?}");
    assert_eq!(inside.3, "inside");
    let outside = sandbox_command(&ws, "cat ../outside").unwrap();
    assert_eq!(outside.0, Some(1), "{outside:?}");
    assert!(outside.3.is_empty());
    assert!(outside.4.contains("Permission denied"), "{outside:?}");

    ws.set_sandbox(None);
    assert_eq!(sandbox_command(&ws, "cat ../outside").unwrap().3, "outside");
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_denies_hard_link_from_outside() {
    if !supports_landlock_v2() {
        return;
    }
    let tmp = Temp::new();
    let ws = sandbox_workspace(&tmp);
    fs::write(tmp.0.join("outside"), "outside").unwrap();
    let result = sandbox_command(&ws, "ln ../outside imported").unwrap();
    assert_eq!(result.0, Some(1), "{result:?}");
    assert!(!ws.root().join("imported").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_writes_to_task_tmpdir_and_redirects_caches() {
    if !supports_landlock_v2() {
        return;
    }
    let tmp = Temp::new();
    let ws = sandbox_workspace(&tmp);
    let result = sandbox_command(
        &ws,
        r#"printf ok > "$TMPDIR/check" &&
           printf '%s\n' "$CARGO_HOME" "$npm_config_cache" "$XDG_CACHE_HOME""#,
    )
    .unwrap();
    assert_eq!(result.0, Some(0), "{result:?}");
    assert_eq!(
        fs::read_to_string(ws.root().join(".scv-call-tmp/task/check")).unwrap(),
        "ok"
    );
    let cache = ws.root().join(".scv-call-cache");
    assert_eq!(
        result.3.lines().map(PathBuf::from).collect::<Vec<_>>(),
        [cache.join("cargo"), cache.join("npm"), cache.join("xdg")]
    );
    for dir in [ws.root().join(".scv-call-tmp"), cache] {
        assert_eq!(fs::read_to_string(dir.join(".gitignore")).unwrap(), "*\n");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_setup_rejects_a_symlinked_temp_parent() {
    if !supports_landlock_v2() {
        return;
    }
    let tmp = Temp::new();
    let ws = sandbox_workspace(&tmp);
    std::os::unix::fs::symlink(&tmp.0, ws.root().join(".scv-call-tmp")).unwrap();
    assert!(matches!(
        sandbox_command(&ws, "touch ran"),
        Err(Error::OutsideRoot(_))
    ));
    assert!(!tmp.0.join("task").exists());
    assert!(!tmp.0.join(".gitignore").exists());
    assert!(!ws.root().join("ran").exists());
}

#[cfg(unix)]
#[test]
fn run_command_runs_on_read_only_workspace() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadOnly);
    let out = ws
        .run_command(
            "printf ok",
            None,
            &command_env(),
            Duration::from_secs(5),
            || false,
        )
        .unwrap();
    assert_eq!(out.0, Some(0));
    assert!(!out.1);
    assert_eq!(out.3, "ok");
    assert_eq!(out.4, "");
}

#[cfg(unix)]
#[test]
fn run_command_rejects_cwd_outside_workspace_and_non_directory() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    fs::write(tmp.0.join("file.txt"), "x").unwrap();

    let err = ws
        .run_command(
            "pwd",
            Some(".."),
            &command_env(),
            Duration::from_secs(5),
            || false,
        )
        .unwrap_err();
    assert!(matches!(err, Error::OutsideRoot(_)), "{err:?}");

    let err = ws
        .run_command(
            "pwd",
            Some("file.txt"),
            &command_env(),
            Duration::from_secs(5),
            || false,
        )
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err:?}");

    let err = ws
        .run_command(
            "pwd",
            Some("missing"),
            &command_env(),
            Duration::from_secs(5),
            || false,
        )
        .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err:?}");
}

#[cfg(unix)]
#[test]
fn run_command_timeout_kills_the_whole_process_group() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let marker = tmp.0.join("grandchild-survived");
    let script = format!(
        "echo started; sh -c 'sleep 1; touch {}' & wait",
        marker.display()
    );
    let started = Instant::now();
    let out = ws
        .run_command(
            &script,
            None,
            &command_env(),
            Duration::from_millis(500),
            || false,
        )
        .unwrap();
    assert!(out.1);
    assert_eq!(out.0, None);
    assert!(out.3.contains("started"));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout did not return promptly"
    );

    std::thread::sleep(Duration::from_millis(1200));
    assert!(!marker.exists());
}

#[cfg(unix)]
#[test]
fn background_terminate_reports_exit_before_the_grace_period_ends() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let mut process = ws
        .start_background("exec sleep 300", None, &path_env(), || Ok(()))
        .unwrap();
    assert!(process.terminate().unwrap());
    // sleep dies from SIGTERM at once; the 2 s SIGKILL grace must not keep it
    // reported as running.
    let deadline = Instant::now() + Duration::from_secs(1);
    while process.running().unwrap() {
        assert!(Instant::now() < deadline, "still running after SIGTERM");
        std::thread::sleep(Duration::from_millis(10));
    }
    let page = process.read(0).unwrap();
    assert!(!page.running);
    assert_eq!(page.exit_code, None);
    assert_eq!(page.signal, Some(15));
}

fn yielding_spec<'a>(
    command: &'a str,
    env_pass: &'a [String],
    timeout: Duration,
    yield_after: Duration,
) -> CommandSpec<'a> {
    CommandSpec {
        command,
        cwd: None,
        env_pass,
        timeout,
        yield_after: Some(yield_after),
    }
}

/// Spawn and yield callbacks for `run_command_tracked` that accept every
/// yield and hand back the shared process.
fn accept_yield() -> (
    impl FnOnce(&SharedProcess),
    impl FnOnce() -> Option<SharedProcess>,
) {
    let slot = std::rc::Rc::new(std::cell::OnceCell::new());
    let set = std::rc::Rc::clone(&slot);
    (
        move |process: &SharedProcess| {
            let _ = set.set(std::sync::Arc::clone(process));
        },
        move || slot.get().cloned(),
    )
}

#[cfg(unix)]
#[test]
fn check_and_command_accept_durations_beyond_the_instant_range() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let check = ws
        .run(&["true".into()], &path_env(), Duration::MAX)
        .unwrap();
    assert_eq!(check.exit_code, Some(0));
    let run = ws
        .run_command_tracked(
            yielding_spec("exit 0", &command_env(), Duration::MAX, Duration::MAX),
            || false,
            || Ok(()),
            |_| {},
            || Some(()),
        )
        .unwrap();
    let CommandRun::Finished(out) = run else {
        panic!("unexpected yield");
    };
    assert_eq!(out.exit_code, Some(0));
    assert!(!out.timed_out);
}

#[cfg(unix)]
#[test]
fn yielding_fast_command_finishes_without_yielding() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let env = command_env();
    let offered = std::cell::Cell::new(false);
    let run = ws
        .run_command_tracked(
            yielding_spec(
                "printf out; printf err >&2; exit 7",
                &env,
                Duration::from_secs(10),
                Duration::from_secs(5),
            ),
            || false,
            || Ok(()),
            |_| {},
            || {
                offered.set(true);
                None::<()>
            },
        )
        .unwrap();
    assert!(!offered.get(), "fast command must not be offered for yield");
    match run {
        CommandRun::Finished(out) => {
            assert_eq!(out.exit_code, Some(7));
            assert!(!out.timed_out);
            assert_eq!(out.stdout, "out");
            assert_eq!(out.stderr, "err");
        }
        CommandRun::Yielded(_) => panic!("fast command yielded"),
    }
}

#[cfg(unix)]
#[test]
fn yielding_command_hands_over_background_process_with_its_output() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let env = command_env();
    let started = Instant::now();
    let (on_spawn, on_yield) = accept_yield();
    let run = ws
        .run_command_tracked(
            yielding_spec(
                "printf before; printf err >&2; sleep 1; printf after",
                &env,
                Duration::from_secs(10),
                Duration::from_millis(100),
            ),
            || false,
            || Ok(()),
            on_spawn,
            on_yield,
        )
        .unwrap();
    let process = match run {
        CommandRun::Yielded(yielded) => {
            assert!(
                yielded.duration_ms >= 100,
                "duration_ms: {}",
                yielded.duration_ms
            );
            yielded.value
        }
        CommandRun::Finished(out) => panic!("command finished instead of yielding: {out:?}"),
    };
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "yield must not wait for the command to finish"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while process.lock().unwrap().running().unwrap() {
        assert!(Instant::now() < deadline, "yielded process did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    let page = process.lock().unwrap().read(0).unwrap();
    assert!(!page.running);
    assert_eq!(page.exit_code, Some(0));
    assert_eq!(page.signal, None);
    assert!(!page.timed_out);
    // Output from before the yield is in the ring alongside later output.
    assert!(page.output.contains("before"), "output: {:?}", page.output);
    assert!(page.output.contains("err"), "output: {:?}", page.output);
    assert!(page.output.ends_with("after"), "output: {:?}", page.output);
}

#[cfg(unix)]
#[test]
fn yielded_command_dies_at_the_original_timeout() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let env = command_env();
    let (on_spawn, on_yield) = accept_yield();
    let run = ws
        .run_command_tracked(
            yielding_spec(
                "printf started; exec sleep 30",
                &env,
                Duration::from_millis(600),
                Duration::from_millis(100),
            ),
            || false,
            || Ok(()),
            on_spawn,
            on_yield,
        )
        .unwrap();
    let process = match run {
        CommandRun::Yielded(yielded) => yielded.value,
        CommandRun::Finished(out) => panic!("command finished instead of yielding: {out:?}"),
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while process.lock().unwrap().running().unwrap() {
        assert!(
            Instant::now() < deadline,
            "yielded process outlived its timeout"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let page = process.lock().unwrap().read(0).unwrap();
    assert!(!page.running);
    assert!(page.timed_out, "exit must read as timed out");
    assert_eq!(page.exit_code, None);
    assert_eq!(page.signal, Some(9));
    assert!(page.output.contains("started"), "output: {:?}", page.output);
}

#[cfg(unix)]
#[test]
fn refused_yield_keeps_waiting_in_the_foreground() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let env = command_env();
    let started = Instant::now();
    let run = ws
        .run_command_tracked(
            yielding_spec(
                "printf out; printf err >&2; sleep 1; printf done",
                &env,
                Duration::from_secs(10),
                Duration::from_millis(100),
            ),
            || false,
            || Ok(()),
            |_| {},
            || None::<()>,
        )
        .unwrap();
    match run {
        CommandRun::Finished(out) => {
            assert_eq!(out.exit_code, Some(0));
            assert!(!out.timed_out);
            assert_eq!(out.stdout, "outdone");
            assert_eq!(out.stderr, "err");
            assert!(out.duration_ms >= 1_000, "duration_ms: {}", out.duration_ms);
        }
        CommandRun::Yielded(_) => panic!("refused yield still yielded"),
    }
    assert!(started.elapsed() >= Duration::from_secs(1));
}

/// Terminating a yielded process before its original timeout must keep the
/// SIGTERM grace period: a timeout expiring during the grace neither cuts
/// cleanup short with SIGKILL nor relabels the exit as timed out.
#[cfg(unix)]
#[test]
fn terminate_before_timeout_keeps_grace_and_is_not_timed_out() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let env = command_env();
    let (on_spawn, on_yield) = accept_yield();
    let run = ws
        .run_command_tracked(
            yielding_spec(
                "trap '' TERM; printf ready; while :; do sleep 1; done",
                &env,
                Duration::from_millis(1500),
                Duration::from_millis(100),
            ),
            || false,
            || Ok(()),
            on_spawn,
            on_yield,
        )
        .unwrap();
    let process = match run {
        CommandRun::Yielded(yielded) => yielded.value,
        CommandRun::Finished(out) => panic!("command finished instead of yielding: {out:?}"),
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while !process
        .lock()
        .unwrap()
        .read(0)
        .unwrap()
        .output
        .contains("ready")
    {
        assert!(Instant::now() < deadline, "command did not become ready");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(process.lock().unwrap().terminate().unwrap());
    let terminated = Instant::now();
    while process.lock().unwrap().running().unwrap() {
        assert!(Instant::now() < deadline, "terminated process did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        terminated.elapsed() >= Duration::from_millis(1800),
        "timeout cut the SIGTERM grace short after {:?}",
        terminated.elapsed()
    );
    let page = process.lock().unwrap().read(0).unwrap();
    assert!(!page.running);
    assert!(
        !page.timed_out,
        "terminated exit must not read as timed out"
    );
    assert_eq!(page.exit_code, None);
    assert_eq!(page.signal, Some(9));
}

#[cfg(unix)]
#[test]
fn check_run_output_end_matches_render_despite_late_writes() {
    let temp = Temp::new();
    let workspace = temp.open(AccessMode::ReadWrite);
    let output = CheckOutput::default();
    // The child escapes the group kill with setsid (the leader lingers so
    // the kill at its exit cannot beat setsid), holds the pipes past the
    // 2 s drain limit and writes only after the render.
    let argv = [
        "sh",
        "-c",
        "printf early; setsid sh -c 'sleep 3; printf late' & sleep 0.5",
    ]
    .map(str::to_string);
    let run = workspace
        .run_with_check_output(
            &argv,
            &path_env(),
            Duration::from_secs(30),
            || false,
            output.clone(),
        )
        .unwrap();
    assert_eq!(run.exit_code, Some(0));
    assert_eq!(run.output, "early");
    assert_eq!(run.output_end, 5);
    let deadline = Instant::now() + Duration::from_secs(10);
    while output.end() == 5 {
        assert!(Instant::now() < deadline, "late write never arrived");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(output.end(), 9);
    assert_eq!(run.output_end, 5);
}

#[test]
fn check_output_read_since_returns_only_new_bytes() {
    let output = CheckOutput::default();
    output.push_for_test(b"first line\n");
    let page = output.read_since(0);
    assert_eq!(page.output, "first line\n");
    assert_eq!(page.next, 11);
    assert!(!page.dropped);
    assert_eq!(output.preview_with_next().1, 11);

    let again = output.read_since(page.next);
    assert_eq!(again.output, "");
    assert_eq!(again.next, 11);

    output.push_for_test(b"second\n");
    let more = output.read_since(page.next);
    assert_eq!(more.output, "second\n");
    assert_eq!(more.next, 18);
    assert!(!more.dropped);
}

#[test]
fn check_output_read_since_pages_by_4_kib() {
    let output = CheckOutput::default();
    output.push_for_test(&vec![b'a'; 10_000]);
    let first = output.read_since(0);
    assert_eq!(first.output.len(), 4096);
    assert_eq!(first.next, 4096);
    let second = output.read_since(first.next);
    assert_eq!(second.next, 8192);
    let third = output.read_since(second.next);
    assert_eq!(third.output.len(), 10_000 - 8192);
    assert_eq!(third.next, 10_000);
}

#[test]
fn check_output_read_since_reports_dropped() {
    let output = CheckOutput::default();
    output.push_for_test(&vec![b'x'; OUTPUT_LIMIT + 100]);
    output.push_for_test(b"tail");
    assert_eq!(output.end(), (OUTPUT_LIMIT + 104) as u64);
    let page = output.read_since(10);
    assert!(page.dropped);
    // Resumes at the oldest held byte.
    assert_eq!(page.next, 104 + 4096);
    let current = output.read_since(output.end() - 4);
    assert!(!current.dropped);
    assert_eq!(current.output, "tail");
}

#[test]
fn check_output_read_since_skips_partial_scalar_after_drop() {
    let output = CheckOutput::default();
    // 'é' is two bytes; make the oldest held byte its continuation byte.
    let mut data = vec![b'x'; OUTPUT_LIMIT - 1];
    data.splice(0..0, "é".bytes());
    output.push_for_test(&data[..1]);
    output.push_for_test(&data[1..]);
    let page = output.read_since(0);
    assert!(page.dropped);
    assert!(page.output.starts_with('x'), "{:?}", &page.output[..4]);
    assert!(!page.output.contains('\u{FFFD}'));
}

#[test]
fn check_output_read_since_holds_back_split_scalar_at_live_end() {
    let output = CheckOutput::default();
    let snowman = "☃".as_bytes();
    output.push_for_test(b"ab");
    output.push_for_test(&snowman[..2]);
    let page = output.read_since(0);
    assert_eq!(page.output, "ab");
    assert_eq!(page.next, 2);
    assert_eq!(output.preview_with_next().1, 2);
    output.push_for_test(&snowman[2..]);
    let rest = output.read_since(page.next);
    assert_eq!(rest.output, "☃");
    assert_eq!(rest.next, 5);
}

#[test]
fn check_output_read_since_holds_back_incomplete_scalar_across_page_cut() {
    let output = CheckOutput::default();
    let snowman = "☃".as_bytes();
    output.push_for_test(&[b'a'; 4095]);
    output.push_for_test(&snowman[..2]);
    let first = output.read_since(0);
    assert_eq!(first.next, 4095);
    assert_eq!(first.output, "a".repeat(4095));
    output.push_for_test(&snowman[2..]);
    let second = output.read_since(first.next);
    assert_eq!(second.output, "☃");
    assert_eq!(second.next, 4098);
}

#[test]
fn check_output_read_since_page_cut_stays_on_scalar_boundary() {
    let output = CheckOutput::default();
    let mut data = vec![b'a'; 4095];
    data.extend_from_slice("é".as_bytes());
    data.extend_from_slice(b"z");
    output.push_for_test(&data);
    let first = output.read_since(0);
    assert_eq!(first.next, 4095);
    assert!(!first.output.contains('\u{FFFD}'));
    let second = output.read_since(first.next);
    assert_eq!(second.output, "éz");
}

// Landlock does not mediate connect() on pathname Unix sockets; without the
// seccomp filter a sandboxed command could reach the user D-Bus or other
// local daemons outside the workspace.
#[cfg(target_os = "linux")]
#[test]
fn sandbox_refuses_unix_sockets_to_outside_daemons() {
    if !supports_landlock_v2()
        || std::process::Command::new("python3")
            .arg("-V")
            .output()
            .is_err()
    {
        return;
    }
    let tmp = Temp::new();
    let ws = sandbox_workspace(&tmp);
    let socket = tmp.0.join("daemon.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let script = format!(
        "python3 -c 'import socket; s=socket.socket(socket.AF_UNIX); s.connect(\"{}\"); print(\"connected\")'",
        socket.display()
    );
    let result = sandbox_command(&ws, &script).unwrap();
    assert_ne!(result.0, Some(0), "{result:?}");
    assert!(!result.3.contains("connected"), "{result:?}");
    assert!(result.4.contains("Permission denied"), "{result:?}");

    let pair = sandbox_command(
        &ws,
        "python3 -c 'import socket; socket.socketpair(); print(\"ok\")'",
    )
    .unwrap();
    assert_eq!(pair.3.trim(), "ok", "{pair:?}");
}

// Loopback daemons (browser debugging ports, databases, the scv-call server)
// must not be reachable from the sandbox; only outbound ports 80/443 are.
#[cfg(target_os = "linux")]
#[test]
fn sandbox_refuses_loopback_tcp_and_bind() {
    if !supports_landlock_v2()
        || std::process::Command::new("python3")
            .arg("-V")
            .output()
            .is_err()
    {
        return;
    }
    let tmp = Temp::new();
    let ws = sandbox_workspace(&tmp);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let script = format!(
        "python3 -c 'import socket; socket.create_connection((\"127.0.0.1\", {port}), timeout=5); print(\"connected\")'"
    );
    let result = sandbox_command(&ws, &script).unwrap();
    assert!(!result.3.contains("connected"), "{result:?}");
    assert!(result.4.contains("Permission denied"), "{result:?}");
    let bind = sandbox_command(
        &ws,
        "python3 -c 'import socket; socket.socket().bind((\"127.0.0.1\", 0)); print(\"bound\")'",
    )
    .unwrap();
    assert!(!bind.3.contains("bound"), "{bind:?}");
}

#[cfg(target_os = "linux")]
fn assert_sandbox_python(script: &str) {
    if !supports_landlock_v2()
        || std::process::Command::new("python3")
            .arg("-V")
            .output()
            .is_err()
    {
        return;
    }
    let tmp = Temp::new();
    let ws = sandbox_workspace(&tmp);
    let result = match sandbox_command(&ws, &format!("python3 -c '{script}'")) {
        Err(Error::SandboxUnavailable(_)) => return,
        result => result.unwrap(),
    };
    assert_eq!(result.0, Some(0), "{result:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_refuses_io_uring_setup() {
    assert_sandbox_python(
        r#"
import ctypes, errno
libc = ctypes.CDLL(None, use_errno=True)
io_uring_setup = 425
fd = libc.syscall(io_uring_setup, 1, ctypes.create_string_buffer(256))
assert fd == -1 and ctypes.get_errno() == errno.EACCES, (fd, ctypes.get_errno())
"#,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_refuses_signals_to_outside_processes() {
    use landlock::{CompatLevel, Compatible, Ruleset, RulesetAttr, Scope};

    if Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .scope(Scope::Signal)
        .is_err()
    {
        return;
    }
    let tmp = Temp::new();
    let ws = sandbox_workspace(&tmp);
    let mut sleeper = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let result = sandbox_command(&ws, &format!("kill -0 {}", sleeper.id()));
    sleeper.kill().unwrap();
    sleeper.wait().unwrap();
    let result = match result {
        Err(Error::SandboxUnavailable(_)) => return,
        result => result.unwrap(),
    };
    assert_eq!(result.0, Some(1), "{result:?}");
    assert!(
        result.4.contains("Operation not permitted") || result.4.contains("Permission denied"),
        "{result:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_enforces_socket_allowlist_and_refuses_tcp_fast_open() {
    assert_sandbox_python(
        r#"
import errno, socket
NETLINK_KOBJECT_UEVENT = 15
for args in [
    (socket.AF_INET, socket.SOCK_STREAM, socket.IPPROTO_SCTP),
    (socket.AF_VSOCK, socket.SOCK_STREAM, 0),
    (socket.AF_NETLINK, socket.SOCK_RAW, NETLINK_KOBJECT_UEVENT),
]:
    try:
        socket.socket(*args).close()
    except PermissionError as e:
        assert e.errno == errno.EACCES, (args, e)
    else:
        raise AssertionError(args)

socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, socket.NETLINK_ROUTE).close()
with socket.socket(socket.AF_INET, socket.SOCK_STREAM, socket.IPPROTO_TCP) as tcp:
    tcp.setblocking(False)
    try:
        tcp.sendto(b"", socket.MSG_FASTOPEN, ("127.0.0.1", 80))
    except PermissionError as e:
        assert e.errno == errno.EACCES, e
    else:
        raise AssertionError("MSG_FASTOPEN succeeded")
"#,
    );
}

#[cfg(unix)]
#[test]
fn background_read_after_dropped_output_starts_on_a_scalar_boundary() {
    // 400,000 three-byte scalars overflow the 1 MiB ring, and the oldest
    // kept byte (1,200,000 - 1,048,576 = 151,424) is two bytes into one.
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let mut process = ws
        .start_background(
            "awk 'BEGIN { for (i = 0; i < 400000; i++) printf \"\\355\\225\\234\" }'",
            None,
            &path_env(),
            || Ok(()),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while process.running().unwrap() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut page = process.read(0).unwrap();
    assert!(page.dropped);
    assert!(
        page.output.starts_with('한'),
        "page starts with {:?}",
        page.output.chars().next()
    );
    loop {
        assert!(!page.output.contains('\u{FFFD}'));
        if page.output.is_empty() {
            break;
        }
        page = process.read(page.next).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn yielded_output_keeps_scalars_split_across_interleaved_streams() {
    // stdout's "é" (c3 a9) arrives in two reads with a stderr chunk in
    // between; the merged ring must not interleave the scalar's bytes.
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let env = command_env();
    let (on_spawn, on_yield) = accept_yield();
    let run = ws
        .run_command_tracked(
            yielding_spec(
                "printf 'a\\303'; sleep 0.3; printf X >&2; sleep 0.3; printf '\\251b'",
                &env,
                Duration::from_secs(10),
                Duration::from_millis(100),
            ),
            || false,
            || Ok(()),
            on_spawn,
            on_yield,
        )
        .unwrap();
    let process = match run {
        CommandRun::Yielded(yielded) => yielded.value,
        CommandRun::Finished(out) => panic!("command finished instead of yielding: {out:?}"),
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while process.lock().unwrap().running().unwrap() {
        assert!(Instant::now() < deadline, "yielded process did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    let page = process.lock().unwrap().read(0).unwrap();
    assert!(
        !page.output.contains('\u{FFFD}'),
        "output: {:?}",
        page.output
    );
    assert_eq!(page.output, "aXéb");
}

#[cfg(unix)]
#[test]
fn yielded_read_does_not_change_after_exit_when_an_escaped_child_holds_the_pipe() {
    // The child escapes the group kill with setsid, holds the pipes past the
    // 2 s drain limit and completes stdout's split "é" only after the run has
    // been reported as exited.
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    let env = command_env();
    let holder = tmp.0.join("holder.done");
    let go = tmp.0.join("holder.go");
    // The escaped child finishes the split scalar only when the test lets it,
    // so the remaining byte always arrives after the exit was reported.
    let script = format!(
        "/usr/bin/setsid sh -c 'for i in $(seq 1 200); do [ -e {go} ] && break; sleep 0.05; done; \\
         printf \"\\251\"; echo done > {holder}' &\n\
         printf 'a\\303'\n\
         sleep 0.3",
        go = go.display(),
        holder = holder.display()
    );
    let (on_spawn, on_yield) = accept_yield();
    let run = ws
        .run_command_tracked(
            yielding_spec(
                &script,
                &env,
                Duration::from_secs(30),
                Duration::from_millis(100),
            ),
            || false,
            || Ok(()),
            on_spawn,
            on_yield,
        )
        .unwrap();
    let process = match run {
        CommandRun::Yielded(yielded) => yielded.value,
        CommandRun::Finished(out) => panic!("command finished instead of yielding: {out:?}"),
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while process.lock().unwrap().running().unwrap() {
        assert!(Instant::now() < deadline, "yielded process did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    let first = process.lock().unwrap().read(0).unwrap();
    assert!(!first.running);
    fs::write(&go, "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !holder.exists() {
        assert!(Instant::now() < deadline, "escaped child never wrote");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    let again = process.lock().unwrap().read(0).unwrap();
    assert_eq!(
        (again.output.as_str(), again.next),
        (first.output.as_str(), first.next),
        "a read after the exit reported different output"
    );
    let rest = process.lock().unwrap().read(first.next).unwrap();
    assert_eq!(
        (rest.output.as_str(), rest.next),
        ("", first.next),
        "the cursor moved after the exit"
    );
    // The exit confirmed no byte can complete the held-back first byte of "é",
    // so it is decoded lossily instead of waiting for a write that is refused.
    assert_eq!(first.output, "a\u{FFFD}");
    assert_eq!(first.next, 2);
}
