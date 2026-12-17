use super::{AccessMode, Error, Workspace};
use serde::Serialize;
use std::{
    fs,
    io::{ErrorKind, Read},
    process::{Child, Command, Stdio},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub(crate) const OUTPUT_LIMIT: usize = 16 * 1024;
pub(crate) const COMMAND_OUTPUT_LIMIT: usize = 64 * 1024;
pub(crate) const COMMAND_OUTPUT_HALF: usize = COMMAND_OUTPUT_LIMIT / 2;
const DRAIN_LIMIT: Duration = Duration::from_secs(2);
/// Source bytes of the start of a check's output kept in a failed check's
/// final output; the rest of the `OUTPUT_LIMIT` bound goes to the end.
pub(crate) const CHECK_HEAD_LIMIT: usize = 4 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunOutput {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub output: String,
    /// Absolute output offset just after `output`, taken under the same
    /// lock as the render, so bytes an escaped child writes after the
    /// drain are never counted as returned.
    #[serde(skip)]
    pub output_end: u64,
}

/// A foreground command that finished (or timed out) while the caller was
/// still waiting for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForegroundOutput {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

/// Inputs for one `bash -lc` command run. `yield_after` applies only to
/// foreground runs: a command still running after that long is handed to
/// the yield callback as a background process instead of being waited on.
pub struct CommandSpec<'a> {
    pub command: &'a str,
    pub cwd: Option<&'a str>,
    pub env_pass: &'a [String],
    pub timeout: Duration,
    pub yield_after: Option<Duration>,
}

/// A command that outlived its yield point and was accepted by the yield
/// callback; `value` is whatever the callback returned for it (for the app,
/// its registered process id and pid).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YieldedCommand<Y> {
    pub value: Y,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandRun<Y> {
    Finished(ForegroundOutput),
    Yielded(YieldedCommand<Y>),
}

struct Tail {
    /// The first `CHECK_HEAD_LIMIT` (plus scalar lookaround) bytes ever
    /// pushed, for a failed check's final output.
    head: Vec<u8>,
    bytes: Vec<u8>,
    truncated: bool,
    /// Absolute number of bytes ever pushed; `bytes` holds the last
    /// `bytes.len()` of them, so it starts at `end - bytes.len()`.
    end: u64,
}

/// Source bytes returned per `CheckOutput::read_since` page.
pub(crate) const CHECK_PAGE_LIMIT: usize = 4 * 1024;

/// A page of live check output read from a byte offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRead {
    pub output: String,
    /// Offset to pass as `since` on the next read.
    pub next: u64,
    /// True when `since` predates the oldest byte still held.
    pub dropped: bool,
}

/// Length of an incomplete (possibly still arriving) UTF-8 scalar at the
/// end of `bytes`, or 0.
fn incomplete_suffix(bytes: &[u8]) -> usize {
    bytes
        .utf8_chunks()
        .last()
        .map(|chunk| chunk.invalid())
        .filter(|invalid| std::str::from_utf8(invalid).is_err_and(|err| err.error_len().is_none()))
        .map_or(0, <[u8]>::len)
}

#[derive(Clone)]
pub struct CheckOutput(Arc<Mutex<Tail>>);

impl Default for CheckOutput {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Tail::new())))
    }
}

impl CheckOutput {
    /// Latest combined output, bounded to 4 KiB of source bytes.
    pub fn preview(&self) -> String {
        self.preview_with_next().0
    }

    /// `preview` together with the absolute offset just after it (an
    /// incomplete UTF-8 scalar at the live end is left for the next read),
    /// taken under one lock so passing it as `since` neither skips nor
    /// repeats bytes.
    pub fn preview_with_next(&self) -> (String, u64) {
        let tail = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let cut = tail.bytes.len().saturating_sub(CHECK_PAGE_LIMIT);
        let start = split_utf8_scalar(&tail.bytes, cut).map_or(cut, |(_, end)| end);
        let bytes = &tail.bytes[start..];
        let incomplete = incomplete_suffix(bytes);
        (
            String::from_utf8_lossy(&bytes[..bytes.len() - incomplete]).into_owned(),
            tail.end - incomplete as u64,
        )
    }

    #[cfg(test)]
    pub(crate) fn push_for_test(&self, data: &[u8]) {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(data);
    }

    /// Absolute byte count of combined output so far.
    pub fn end(&self) -> u64 {
        self.0.lock().unwrap_or_else(|err| err.into_inner()).end
    }

    /// Output after absolute byte offset `since`, bounded to 4 KiB of source
    /// bytes. A scalar cut at either end of the page is left out (at the
    /// start only when older bytes were dropped); an incomplete scalar at
    /// the live end is held back for the next read.
    pub fn read_since(&self, since: u64) -> CheckRead {
        let tail = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let start = tail.end - tail.bytes.len() as u64;
        let oldest = tail.end.saturating_sub(OUTPUT_LIMIT as u64);
        let dropped = since < oldest;
        let mut from = (since.clamp(oldest, tail.end) - start) as usize;
        if dropped {
            from = split_utf8_scalar(&tail.bytes, from).map_or(from, |(_, end)| end);
        }
        let end = tail.bytes.len() - incomplete_suffix(&tail.bytes[from..]);
        let mut to = (from + CHECK_PAGE_LIMIT).min(end);
        if let Some((scalar_start, _)) = split_utf8_scalar(&tail.bytes[..end], to) {
            to = scalar_start.max(from);
        }
        CheckRead {
            output: String::from_utf8_lossy(&tail.bytes[from..to]).into_owned(),
            next: start + to as u64,
            dropped,
        }
    }
}

impl Tail {
    fn new() -> Self {
        Self {
            head: Vec::with_capacity(CHECK_HEAD_LIMIT + UTF8_BOUNDARY_LOOKAROUND),
            bytes: Vec::with_capacity(OUTPUT_LIMIT + UTF8_BOUNDARY_LOOKAROUND),
            truncated: false,
            end: 0,
        }
    }

    /// Final output of a finished run. Within `OUTPUT_LIMIT` the whole
    /// output is returned. Past it, a passed run keeps the `[truncated]`
    /// line plus the 16 KiB tail. A failed run always keeps the end (where
    /// cargo's `failures:` section and `test result` lines are) and as much
    /// of the start as the same bound allows (`CHECK_HEAD_LIMIT`), with an
    /// omission marker between; neither cut splits a valid UTF-8 scalar.
    fn render(&self, failed: bool) -> String {
        if !self.truncated {
            return String::from_utf8_lossy(&self.bytes).into_owned();
        }
        if !failed {
            let cut = self.bytes.len() - OUTPUT_LIMIT;
            let start = split_utf8_scalar(&self.bytes, cut).map_or(cut, |(_, end)| end);
            return format!(
                "[truncated]\n{}",
                String::from_utf8_lossy(&self.bytes[start..])
            );
        }
        let head_cut = CHECK_HEAD_LIMIT.min(self.head.len());
        let head_end = split_utf8_scalar(&self.head, head_cut).map_or(head_cut, |(start, _)| start);
        let tail_cut = self
            .bytes
            .len()
            .saturating_sub(OUTPUT_LIMIT.saturating_sub(head_end));
        let tail_start = split_utf8_scalar(&self.bytes, tail_cut).map_or(tail_cut, |(_, end)| end);
        let kept = (head_end + self.bytes.len() - tail_start) as u64;
        let omitted = self.end.saturating_sub(kept);
        let mut text = String::from_utf8_lossy(&self.head[..head_end]).into_owned();
        text.push_str(&format!(
            "\n[truncated: {omitted} bytes omitted between the start and the end of the output]\n"
        ));
        text.push_str(&String::from_utf8_lossy(&self.bytes[tail_start..]));
        text
    }
}

struct Capture {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: usize,
}

const UTF8_BOUNDARY_LOOKAROUND: usize = 3;

impl Capture {
    fn new() -> Self {
        Self {
            head: Vec::with_capacity(COMMAND_OUTPUT_HALF + UTF8_BOUNDARY_LOOKAROUND),
            tail: Vec::with_capacity(COMMAND_OUTPUT_HALF + UTF8_BOUNDARY_LOOKAROUND),
            total: 0,
        }
    }

    fn finish(&self) -> (String, bool) {
        if self.total <= COMMAND_OUTPUT_LIMIT {
            let mut bytes = Vec::with_capacity(self.total);
            bytes.extend_from_slice(&self.head);
            let remaining = self.total - self.head.len();
            bytes.extend_from_slice(&self.tail[self.tail.len() - remaining..]);
            (String::from_utf8_lossy(&bytes).into_owned(), false)
        } else {
            let head_end = split_utf8_scalar(&self.head, COMMAND_OUTPUT_HALF)
                .map_or(COMMAND_OUTPUT_HALF, |(start, _)| start);
            let tail_cut = self.tail.len() - COMMAND_OUTPUT_HALF;
            let tail_start =
                split_utf8_scalar(&self.tail, tail_cut).map_or(tail_cut, |(_, end)| end);
            let mut text = String::from_utf8_lossy(&self.head[..head_end]).into_owned();
            text.push_str("\n[truncated]\n");
            text.push_str(&String::from_utf8_lossy(&self.tail[tail_start..]));
            (text, true)
        }
    }
}

// Only trim a complete scalar that actually straddles the cutoff. Invalid
// source bytes should still be decoded lossily, as for untruncated output.
fn split_utf8_scalar(bytes: &[u8], cut: usize) -> Option<(usize, usize)> {
    if !bytes
        .get(cut)
        .is_some_and(|b| b & 0b1100_0000 == 0b1000_0000)
    {
        return None;
    }
    for start in cut.saturating_sub(UTF8_BOUNDARY_LOOKAROUND)..cut {
        for end in cut + 1..=(start + 4).min(bytes.len()) {
            if std::str::from_utf8(&bytes[start..end]).is_ok_and(|s| s.chars().count() == 1) {
                return Some((start, end));
            }
        }
    }
    None
}

trait Sink {
    fn push(&mut self, data: &[u8]);
}

impl Sink for Tail {
    fn push(&mut self, data: &[u8]) {
        let room = (CHECK_HEAD_LIMIT + UTF8_BOUNDARY_LOOKAROUND).saturating_sub(self.head.len());
        self.head.extend_from_slice(&data[..room.min(data.len())]);
        self.end += data.len() as u64;
        self.truncated = self.end > OUTPUT_LIMIT as u64;
        let capacity = OUTPUT_LIMIT + UTF8_BOUNDARY_LOOKAROUND;
        if data.len() > capacity {
            self.bytes.clear();
            self.bytes.extend_from_slice(&data[data.len() - capacity..]);
            return;
        }
        let total = self.bytes.len() + data.len();
        if total > capacity {
            let drop = total - capacity;
            self.bytes.drain(..drop);
        }
        self.bytes.extend_from_slice(data);
    }
}

impl Sink for Capture {
    fn push(&mut self, data: &[u8]) {
        self.total = self.total.saturating_add(data.len());
        let capacity = COMMAND_OUTPUT_HALF + UTF8_BOUNDARY_LOOKAROUND;
        let take = (capacity - self.head.len()).min(data.len());
        self.head.extend_from_slice(&data[..take]);
        self.tail.extend_from_slice(data);
        if self.tail.len() > capacity {
            let drop = self.tail.len() - capacity;
            self.tail.drain(..drop);
        }
    }
}

/// Separate stdout/stderr captures for a foreground command. The readers
/// also record both streams, in arrival order, into the merged 1 MiB ring of
/// the command's `SharedProcess`, so `process_read` sees the output of a
/// foreground run while it is still waited on, and a yielded process keeps
/// everything printed before the yield.
struct ForegroundCapture {
    stdout: Capture,
    stderr: Capture,
}

#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

struct StreamSink {
    capture: Arc<Mutex<ForegroundCapture>>,
    ring: Arc<SharedRing>,
    stream: Stream,
    /// An incomplete UTF-8 scalar at the end of this stream's last read,
    /// held back from the merged ring so another stream's chunk cannot land
    /// between its bytes.
    pending: Vec<u8>,
    /// Set once the process exit is confirmed: a reader an escaped child left
    /// blocked on the pipe must not add bytes to the ring after the exit.
    finished: bool,
}

impl StreamSink {
    /// Hand the held-back bytes to the ring once and refuse later pushes.
    /// The exit path calls this before the ring is sealed, so what a read
    /// reports after the process has exited never changes again.
    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        if self.pending.is_empty() {
            return;
        }
        let capture = self.capture.lock().unwrap_or_else(|err| err.into_inner());
        self.ring.push(&self.pending);
        self.pending.clear();
        drop(capture);
    }
}

impl Sink for StreamSink {
    fn push(&mut self, data: &[u8]) {
        if self.finished {
            return;
        }
        let mut capture = self.capture.lock().unwrap_or_else(|err| err.into_inner());
        match self.stream {
            Stream::Stdout => capture.stdout.push(data),
            Stream::Stderr => capture.stderr.push(data),
        }
        // Push to the ring while still holding the capture lock so the
        // merged order matches the order the readers arrived in. A scalar cut
        // by this read boundary waits for its remaining bytes, so no other
        // stream's chunk can land between them.
        self.pending.extend_from_slice(data);
        let ready = self.pending.len() - incomplete_suffix(&self.pending);
        if ready > 0 {
            self.ring.push(&self.pending[..ready]);
            self.pending.drain(..ready);
        }
    }
}

fn reader<R: Read + Send + 'static, S: Sink + Send + 'static>(
    mut pipe: R,
    tail: Arc<Mutex<S>>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    let mut tail = tail.lock().unwrap_or_else(|err| err.into_inner());
                    tail.push(&buffer[..n]);
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })
}

#[cfg(unix)]
fn signal_group(child: &Child, signal: nix::sys::signal::Signal) {
    let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(child.id() as i32), signal);
}

fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    signal_group(child, nix::sys::signal::Signal::SIGKILL);
    let _ = child.kill();
}

fn poll_child(child: &mut Child) -> std::io::Result<Option<std::process::ExitStatus>> {
    #[cfg(any(
        all(target_os = "linux", not(target_env = "uclibc")),
        target_os = "android",
        target_os = "freebsd",
        target_os = "haiku"
    ))]
    {
        use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
        let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT;
        match waitid(
            Id::Pid(nix::unistd::Pid::from_raw(child.id() as i32)),
            flags,
        ) {
            Ok(WaitStatus::StillAlive) | Err(nix::errno::Errno::EINTR) => return Ok(None),
            Err(err) => return Err(err.into()),
            Ok(_) => signal_group(child, nix::sys::signal::Signal::SIGKILL),
        }
        child.try_wait()
    }
    // Without waitid(WNOWAIT) the leader cannot be observed without reaping it,
    // so kill the group right after: while any member is left the group id
    // stays in use and cannot name another group.
    #[cfg(not(any(
        all(target_os = "linux", not(target_env = "uclibc")),
        target_os = "android",
        target_os = "freebsd",
        target_os = "haiku"
    )))]
    {
        let status = child.try_wait()?;
        #[cfg(unix)]
        if status.is_some() {
            signal_group(child, nix::sys::signal::Signal::SIGKILL);
        }
        Ok(status)
    }
}

fn wait_readers(handles: Vec<JoinHandle<()>>, deadline: Instant) {
    loop {
        if handles.iter().all(JoinHandle::is_finished) {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(2)));
    }
    for handle in handles {
        if handle.is_finished() {
            let _ = handle.join();
        }
    }
}

/// Result of `Workspace::run_command`: (exit_code, timed_out, duration_ms,
/// stdout, stderr, stdout_truncated, stderr_truncated).
pub type RunCommandResult = (Option<i32>, bool, u64, String, String, bool, bool);

impl Workspace {
    pub fn run(
        &self,
        argv: &[String],
        env_pass: &[String],
        timeout: Duration,
    ) -> Result<RunOutput, Error> {
        self.run_with_cancel(argv, env_pass, timeout, || false)
    }

    pub fn run_with_cancel(
        &self,
        argv: &[String],
        env_pass: &[String],
        timeout: Duration,
        cancelled: impl FnMut() -> bool,
    ) -> Result<RunOutput, Error> {
        self.run_with_check_output(argv, env_pass, timeout, cancelled, CheckOutput::default())
    }

    pub fn run_with_check_output(
        &self,
        argv: &[String],
        env_pass: &[String],
        timeout: Duration,
        mut cancelled: impl FnMut() -> bool,
        output: CheckOutput,
    ) -> Result<RunOutput, Error> {
        if self.mode == AccessMode::ReadOnly {
            return Err(Error::ReadOnly);
        }
        let Some((program, args)) = argv.split_first() else {
            return Err(Error::Invalid("empty command".into()));
        };
        let mut command = Command::new(program);
        command.env_clear();
        for name in env_pass {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .args(args)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        if cancelled() {
            return Err(std::io::Error::new(ErrorKind::Interrupted, "task cancelled").into());
        }
        let (mut child, _) = self.spawn_process(command)?;
        let tail = output.0;
        let mut readers = Vec::new();
        if let Some(pipe) = child.stdout.take() {
            readers.push(reader(pipe, Arc::clone(&tail)));
        }
        if let Some(pipe) = child.stderr.take() {
            readers.push(reader(pipe, Arc::clone(&tail)));
        }
        let started = Instant::now();
        let mut timed_out = false;
        let status = loop {
            if cancelled() {
                #[cfg(unix)]
                {
                    signal_group(&child, nix::sys::signal::Signal::SIGTERM);
                    std::thread::sleep(Duration::from_millis(200));
                }
                kill_tree(&mut child);
                child.wait()?;
                wait_readers(readers, Instant::now() + DRAIN_LIMIT);
                return Err(std::io::Error::new(ErrorKind::Interrupted, "task cancelled").into());
            }
            if let Some(status) = poll_child(&mut child)? {
                break status;
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                timed_out = true;
                kill_tree(&mut child);
                break child.wait()?;
            }
            std::thread::sleep((timeout - elapsed).min(Duration::from_millis(10)));
        };
        wait_readers(readers, Instant::now() + DRAIN_LIMIT);
        let tail = tail.lock().unwrap_or_else(|err| err.into_inner());
        let exit_code = if timed_out { None } else { status.code() };
        let output = tail.render(exit_code != Some(0));
        let output_end = tail.end;
        drop(tail);
        Ok(RunOutput {
            exit_code,
            timed_out,
            output,
            output_end,
        })
    }

    /// Run `command` with `bash -lc` in a workspace-relative directory.
    /// Unlike check runs this is allowed on read-only workspaces so review
    /// tasks can execute commands; review workspace changes are caught by
    /// the server's `workspace_unchanged` snapshot. Returns
    /// (exit_code, timed_out, duration_ms, stdout, stderr, stdout_truncated,
    /// stderr_truncated).
    pub fn run_command(
        &self,
        command: &str,
        cwd: Option<&str>,
        env_pass: &[String],
        timeout: Duration,
        cancelled: impl FnMut() -> bool,
    ) -> Result<RunCommandResult, Error> {
        self.run_command_with_before_spawn(command, cwd, env_pass, timeout, cancelled, || Ok(()))
    }

    /// Like `run_command`, but calls `before_spawn` after validating inputs
    /// and immediately before spawning the process. The callback lets the
    /// caller bump write generation before the command can touch the
    /// workspace while keeping any task lock out of the long-running call.
    pub fn run_command_with_before_spawn(
        &self,
        command: &str,
        cwd: Option<&str>,
        env_pass: &[String],
        timeout: Duration,
        cancelled: impl FnMut() -> bool,
        before_spawn: impl FnOnce() -> Result<(), Error>,
    ) -> Result<RunCommandResult, Error> {
        let spec = CommandSpec {
            command,
            cwd,
            env_pass,
            timeout,
            yield_after: None,
        };
        match self.run_command_tracked(spec, cancelled, before_spawn, |_| {}, || None::<()>)? {
            CommandRun::Finished(out) => Ok((
                out.exit_code,
                out.timed_out,
                out.duration_ms,
                out.stdout,
                out.stderr,
                out.stdout_truncated,
                out.stderr_truncated,
            )),
            // No yield point was given, so the callback is never called.
            CommandRun::Yielded(_) => unreachable!("yield without a yield point"),
        }
    }

    /// Run a foreground command as a `SharedProcess` from the moment it is
    /// spawned: `on_spawn` receives the handle right after spawn (merged
    /// ring, original timeout armed, readers attached), so a caller can make
    /// the run reachable (read, kill, list) while it is still waited on. When
    /// `spec.yield_after` elapses with the command still running, `on_yield`
    /// decides once: `Some` stops waiting and returns `Yielded` (the process
    /// keeps running behind the handle), `None` keeps waiting in the
    /// foreground until exit, timeout or cancellation. A command that ends
    /// while waited on returns `Finished` with the separate stdout/stderr
    /// captures, exactly as `run_command` does; the handle then reads as exited
    /// with the same exit status.
    pub fn run_command_tracked<Y>(
        &self,
        spec: CommandSpec<'_>,
        mut cancelled: impl FnMut() -> bool,
        before_spawn: impl FnOnce() -> Result<(), Error>,
        on_spawn: impl FnOnce(&SharedProcess),
        on_yield: impl FnOnce() -> Option<Y>,
    ) -> Result<CommandRun<Y>, Error> {
        let (mut child, started) = self.spawn_command(
            spec.command,
            spec.cwd,
            spec.env_pass,
            None,
            &mut cancelled,
            before_spawn,
        )?;
        let capture = Arc::new(Mutex::new(ForegroundCapture {
            stdout: Capture::new(),
            stderr: Capture::new(),
        }));
        let ring = Arc::new(SharedRing::default());
        let mut readers = Vec::new();
        let mut sinks = Vec::new();
        if let Some(pipe) = child.stdout.take() {
            let sink = Arc::new(Mutex::new(StreamSink {
                capture: Arc::clone(&capture),
                ring: Arc::clone(&ring),
                stream: Stream::Stdout,
                pending: Vec::new(),
                finished: false,
            }));
            sinks.push(Arc::clone(&sink));
            readers.push(reader(pipe, sink));
        }
        if let Some(pipe) = child.stderr.take() {
            let sink = Arc::new(Mutex::new(StreamSink {
                capture: Arc::clone(&capture),
                ring: Arc::clone(&ring),
                stream: Stream::Stderr,
                pending: Vec::new(),
                finished: false,
            }));
            sinks.push(Arc::clone(&sink));
            readers.push(reader(pipe, sink));
        }
        let process: SharedProcess = Arc::new(Mutex::new(BackgroundProcess {
            child: Some(child),
            readers,
            sinks,
            ring,
            status: None,
            deadline: None,
            terminated_at: None,
            timeout_deadline: started.checked_add(spec.timeout),
            timed_out: false,
            started,
            ended: None,
        }));
        on_spawn(&process);
        let mut yield_at = spec
            .yield_after
            .and_then(|after| started.checked_add(after));
        let mut on_yield = Some(on_yield);
        loop {
            if cancelled() {
                #[cfg(unix)]
                {
                    let mut guard = lock_process(&process);
                    if guard.running()? {
                        signal_group(guard.child_mut(), nix::sys::signal::Signal::SIGTERM);
                        drop(guard);
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
                lock_process(&process).kill_now()?;
                return Err(std::io::Error::new(ErrorKind::Interrupted, "task cancelled").into());
            }
            // `running` reaps an exit, kills at the original timeout
            // (marking it timed out) and drains the readers once the command
            // has ended, whichever thread notices first.
            if !lock_process(&process).running()? {
                break;
            }
            let now = Instant::now();
            if let Some(at) = yield_at
                && now >= at
            {
                yield_at = None;
                if let Some(value) = on_yield.take().expect("yield attempted once")() {
                    return Ok(CommandRun::Yielded(YieldedCommand {
                        value,
                        duration_ms: u64::try_from(started.elapsed().as_millis())
                            .unwrap_or(u64::MAX),
                    }));
                }
            }
            std::thread::sleep(
                spec.timeout
                    .saturating_sub(now.duration_since(started))
                    .min(Duration::from_millis(10)),
            );
        }
        let guard = lock_process(&process);
        let duration_ms = guard.duration_ms();
        let timed_out = guard.timed_out;
        let exit_code = if timed_out {
            None
        } else {
            guard.status.and_then(|status| status.code())
        };
        drop(guard);
        let capture = capture.lock().unwrap_or_else(|err| err.into_inner());
        let (stdout, stdout_truncated) = capture.stdout.finish();
        let (stderr, stderr_truncated) = capture.stderr.finish();
        Ok(CommandRun::Finished(ForegroundOutput {
            exit_code,
            timed_out,
            duration_ms,
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
        }))
    }
}

/// A process shared between whoever waits on it and the caller's process
/// table: a foreground run (from spawn on), a yielded one, or a background
/// start.
pub type SharedProcess = Arc<Mutex<BackgroundProcess>>;

fn lock_process(process: &SharedProcess) -> MutexGuard<'_, BackgroundProcess> {
    process.lock().unwrap_or_else(|err| err.into_inner())
}

/// A point-in-time summary of a task process for listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProcessInfo {
    pub pid: u32,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    /// Milliseconds from spawn to the observed exit, or to now while running.
    pub duration_ms: u64,
    /// Absolute number of merged output bytes ever pushed to the ring (the
    /// ring's end offset).
    pub output_bytes: u64,
}

#[derive(Default)]
struct OutputRing {
    bytes: std::collections::VecDeque<u8>,
    end: u64,
    /// Set when the process exit is confirmed; a reader still blocked on the
    /// pipe is dropped from then on so a read never sees new bytes after the
    /// process was reported as exited.
    sealed: bool,
}

impl OutputRing {
    fn push(&mut self, data: &[u8]) {
        if self.sealed {
            return;
        }
        let excess = (self.bytes.len() + data.len()).saturating_sub(1024 * 1024);
        self.bytes.drain(..excess);
        self.bytes.extend(data);
        self.end += data.len() as u64;
    }
}

/// The merged output ring of a background process plus a condvar notified
/// on every push, so a reader can wait for new output without holding the
/// process lock.
#[derive(Default)]
struct SharedRing {
    ring: Mutex<OutputRing>,
    pushed: Condvar,
}

impl SharedRing {
    fn lock(&self) -> MutexGuard<'_, OutputRing> {
        self.ring.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn push(&self, data: &[u8]) {
        self.lock().push(data);
        self.pushed.notify_all();
    }

    /// Close the ring: the bytes already pushed are all a read will ever see.
    fn seal(&self) {
        self.lock().sealed = true;
    }
}

/// A handle on a background process's output ring for waiting on new output
/// while neither the process nor any registry lock is held.
#[derive(Clone)]
pub struct OutputWatch(Arc<SharedRing>);

impl OutputWatch {
    /// Absolute number of bytes ever pushed to the ring.
    pub fn end(&self) -> u64 {
        self.0.lock().end
    }

    /// Block until more than `end` bytes have ever been pushed or `timeout`
    /// elapses, woken by the push itself rather than by polling. Returns true
    /// when new output arrived.
    pub fn wait_past(&self, end: u64, timeout: Duration) -> bool {
        let guard = self.0.lock();
        let (guard, _) = self
            .0
            .pushed
            .wait_timeout_while(guard, timeout, |ring| ring.end <= end)
            .unwrap_or_else(|err| err.into_inner());
        guard.end > end
    }
}

pub struct ProcessRead {
    pub output: String,
    pub next: u64,
    pub dropped: bool,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    /// True when a yielded process was killed because the original
    /// foreground `timeout_secs` expired. Always false for processes
    /// started in the background, which ignore the timeout.
    pub timed_out: bool,
}

/// A task background process: either started with `background: true` or a
/// foreground command that yielded. `child` is an `Option` only so a
/// refused yield can hand the still-running child back to the foreground
/// wait; it is `Some` for the whole life of a registered process.
pub struct BackgroundProcess {
    child: Option<Child>,
    readers: Vec<JoinHandle<()>>,
    /// The per-stream sinks of the readers, so the exit path can hand their
    /// held-back bytes over before the ring is sealed.
    sinks: Vec<Arc<Mutex<StreamSink>>>,
    ring: Arc<SharedRing>,
    status: Option<std::process::ExitStatus>,
    /// SIGTERM grace deadline set by `terminate`.
    deadline: Option<Instant>,
    /// When `terminate` sent SIGTERM; a timeout expiring after this point
    /// must not cut the grace period short or relabel the exit timed out.
    terminated_at: Option<Instant>,
    /// Original foreground timeout of a yielded process; reaching it kills
    /// the process group and marks the exit `timed_out`.
    timeout_deadline: Option<Instant>,
    timed_out: bool,
    /// When the command was spawned.
    started: Instant,
    /// When its exit was first observed (reaped, killed at the timeout or
    /// after the terminate grace).
    ended: Option<Instant>,
}

impl Workspace {
    fn spawn_command(
        &self,
        command: &str,
        cwd: Option<&str>,
        env_pass: &[String],
        merged: Option<std::io::PipeWriter>,
        mut cancelled: impl FnMut() -> bool,
        before_spawn: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(Child, Instant), Error> {
        if command.contains('\0') {
            return Err(Error::Invalid("NUL in command".into()));
        }
        let cwd_target = match cwd {
            Some(rel) => {
                let target = self.checked(rel)?;
                if !fs::metadata(&target.path)?.is_dir() {
                    return Err(Error::Invalid("cwd must be a directory".into()));
                }
                Some(target)
            }
            None => None,
        };
        let cwd_path = match &cwd_target {
            Some(target) => target.path.as_path(),
            None => self.root.as_path(),
        };
        let mut process = Command::new("bash");
        process.env_clear();
        if self.sandbox.is_some() {
            process.arg("--noprofile");
        }
        for name in env_pass {
            if let Some(value) = std::env::var_os(name) {
                process.env(name, value);
            }
        }
        process
            .arg("-lc")
            .arg(command)
            .current_dir(cwd_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            process.process_group(0);
        }
        if let Some(writer) = merged {
            process.stdout(writer.try_clone()?).stderr(writer);
        }
        if cancelled() {
            return Err(std::io::Error::new(ErrorKind::Interrupted, "task cancelled").into());
        }
        before_spawn()?;
        self.spawn_process(process)
    }

    pub(super) fn spawn_process(&self, mut process: Command) -> Result<(Child, Instant), Error> {
        if let Some(policy) = &self.sandbox {
            super::sandbox::apply(self, policy, &mut process)?;
        }
        let started = Instant::now();
        let child = match process.spawn() {
            Err(err) if self.sandbox.is_some() && err.kind() == ErrorKind::Unsupported => {
                return Err(Error::SandboxUnavailable(err.to_string()));
            }
            result => result?,
        };
        Ok((child, started))
    }

    pub fn start_background(
        &self,
        command: &str,
        cwd: Option<&str>,
        env_pass: &[String],
        before_spawn: impl FnOnce() -> Result<(), Error>,
    ) -> Result<BackgroundProcess, Error> {
        let (mut pipe, writer) = std::io::pipe()?;
        let (child, started) =
            self.spawn_command(command, cwd, env_pass, Some(writer), || false, before_spawn)?;
        let mut process = BackgroundProcess {
            child: Some(child),
            readers: Vec::new(),
            sinks: Vec::new(),
            ring: Arc::default(),
            status: None,
            deadline: None,
            terminated_at: None,
            timeout_deadline: None,
            timed_out: false,
            started,
            ended: None,
        };
        let output = process.ring.clone();
        process
            .readers
            .push(std::thread::Builder::new().spawn(move || {
                let mut buf = [0; 8192];
                loop {
                    let n = match pipe.read(&mut buf) {
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(_) | Ok(0) => break,
                        Ok(n) => n,
                    };
                    output.push(&buf[..n]);
                }
            })?);
        Ok(process)
    }
}

impl BackgroundProcess {
    pub fn pid(&self) -> u32 {
        self.child.as_ref().expect("registered process").id()
    }

    /// A handle for waiting on new output after this process's lock is
    /// released.
    pub fn output_watch(&self) -> OutputWatch {
        OutputWatch(Arc::clone(&self.ring))
    }

    /// SIGKILL the group now (unless the exit was already observed), reap
    /// the leader and drain the readers.
    fn kill_now(&mut self) -> Result<(), Error> {
        if self.status.is_none() {
            kill_tree(self.child_mut());
            self.status = Some(self.child_mut().wait()?);
            self.ended.get_or_insert_with(Instant::now);
        }
        self.finish_readers();
        Ok(())
    }

    /// Milliseconds from spawn to the observed exit, or to now while the
    /// exit has not been observed.
    pub fn duration_ms(&self) -> u64 {
        let end = self.ended.unwrap_or_else(Instant::now);
        u64::try_from(end.saturating_duration_since(self.started).as_millis()).unwrap_or(u64::MAX)
    }

    fn exit_signal(&self) -> Option<i32> {
        #[cfg(unix)]
        {
            self.status
                .as_ref()
                .and_then(std::os::unix::process::ExitStatusExt::signal)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Current state for a process listing; observes an exit like
    /// `running`.
    pub fn info(&mut self) -> Result<ProcessInfo, Error> {
        let running = self.running()?;
        Ok(ProcessInfo {
            pid: self.pid(),
            running,
            exit_code: self.status.and_then(|status| status.code()),
            signal: self.exit_signal(),
            timed_out: self.timed_out,
            duration_ms: self.duration_ms(),
            output_bytes: self.ring.lock().end,
        })
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("registered process")
    }

    fn finish_readers(&mut self) {
        wait_readers(
            std::mem::take(&mut self.readers),
            Instant::now() + DRAIN_LIMIT,
        );
        // The exit is confirmed from here on: hand each stream's held-back
        // scalar over exactly once and seal the ring, so a reader an escaped
        // child still has blocked on the pipe cannot change what a read
        // reports after this point.
        for sink in &self.sinks {
            sink.lock().unwrap_or_else(|err| err.into_inner()).finish();
        }
        self.ring.seal();
    }

    pub fn running(&mut self) -> Result<bool, Error> {
        if self.status.is_some() {
            return Ok(false);
        }
        // Keep the leader unreaped during the grace period to pin the group id,
        // but still notice a leader that already exited from SIGTERM so it is
        // not reported as running until the grace period ends.
        self.status = poll_child(self.child_mut())?;
        if self.status.is_none() {
            let now = Instant::now();
            // Whichever deadline came first decides how the process dies: a
            // terminate grace that started before the timeout keeps its
            // SIGTERM/SIGKILL exit, a timeout that expired first reads as
            // timed out.
            let timeout_due = self.timeout_deadline.is_some_and(|at| {
                now >= at && self.terminated_at.is_none_or(|started| at <= started)
            });
            if timeout_due {
                self.timed_out = true;
                kill_tree(self.child_mut());
                self.status = Some(self.child_mut().wait()?);
            } else if self.deadline.is_some_and(|grace| now >= grace) {
                kill_tree(self.child_mut());
                self.status = Some(self.child_mut().wait()?);
            }
        }
        if self.status.is_some() {
            self.ended.get_or_insert_with(Instant::now);
            self.finish_readers();
        }
        Ok(self.status.is_none())
    }

    pub fn terminate(&mut self) -> Result<bool, Error> {
        if !self.running()? || self.deadline.is_some() {
            return Ok(false);
        }
        #[cfg(unix)]
        signal_group(
            self.child.as_ref().expect("registered process"),
            nix::sys::signal::Signal::SIGTERM,
        );
        let now = Instant::now();
        self.terminated_at = Some(now);
        self.deadline = Some(now + Duration::from_secs(2));
        Ok(true)
    }

    pub fn read(&mut self, since: u64) -> Result<ProcessRead, Error> {
        let running = self.running()?;
        let ring = self.ring.lock();
        let start = ring.end - ring.bytes.len() as u64;
        let mut offset = since.clamp(start, ring.end);
        if since < start {
            // The ring drops old bytes one at a time, so its oldest kept
            // byte can be inside a scalar. Skip the scalar's leftover
            // continuation bytes rather than show them as U+FFFD.
            let mut skipped = 0;
            while skipped < 3
                && offset < ring.end
                && ring.bytes[(offset - start) as usize] & 0xC0 == 0x80
            {
                offset += 1;
                skipped += 1;
            }
        }
        // Look ahead across a page boundary for a complete UTF-8 scalar.
        let next = (offset + COMMAND_OUTPUT_LIMIT as u64 + 3).min(ring.end);
        let at_live_end = running && next == ring.end;
        let bytes: Vec<_> = ring
            .bytes
            .range((offset - start) as usize..(next - start) as usize)
            .copied()
            .collect();
        drop(ring);
        // A lossy replacement may occupy more bytes than the invalid input.
        // Advance the cursor only for source bytes included in this page.
        let mut output = String::new();
        let mut consumed = 0;
        for chunk in bytes.utf8_chunks() {
            let valid = chunk.valid();
            let mut len = valid.len().min(COMMAND_OUTPUT_LIMIT - output.len());
            while !valid.is_char_boundary(len) {
                len -= 1;
            }
            output.push_str(&valid[..len]);
            consumed += len;
            if len < valid.len() || chunk.invalid().is_empty() {
                break;
            }
            // A multi-byte scalar split by the pipe read may still be
            // completing; leave its prefix for the next read instead of
            // replacing it and advancing past it.
            if at_live_end
                && consumed + chunk.invalid().len() == bytes.len()
                && std::str::from_utf8(chunk.invalid()).is_err_and(|e| e.error_len().is_none())
            {
                break;
            }
            if consumed + chunk.invalid().len() > COMMAND_OUTPUT_LIMIT
                || output.len() + char::REPLACEMENT_CHARACTER.len_utf8() > COMMAND_OUTPUT_LIMIT
            {
                break;
            }
            output.push(char::REPLACEMENT_CHARACTER);
            consumed += chunk.invalid().len();
        }
        Ok(ProcessRead {
            output,
            next: offset + consumed as u64,
            dropped: since < start,
            running,
            exit_code: self.status.and_then(|s| s.code()),
            signal: self.exit_signal(),
            timed_out: self.timed_out,
        })
    }
}

impl Drop for BackgroundProcess {
    fn drop(&mut self) {
        if self.status.is_none()
            && let Some(child) = &mut self.child
        {
            kill_tree(child);
            let _ = child.wait();
        }
    }
}
