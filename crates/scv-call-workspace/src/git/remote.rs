//! Server-side `fetch`, `push` and `pr_create` for an assistant clone.
//!
//! No unconfined git process ever runs in the clone: the clone's config,
//! `objects/info/alternates` and symlinked refs could otherwise run code or
//! read other repositories as the owner. Objects cross between the clone and
//! the server-owned mirror only as bundle files in the task temp dir, and
//! every clone-side git runs under the given [`SandboxPolicy`].

use super::{
    Error, MAX_GIT_OUTPUT_BYTES, MAX_GIT_STDERR_BYTES, Workspace, read_git_pointer_file,
    read_git_stderr,
};
use crate::{DotGit, SandboxPolicy};
use std::fs::{self, File};
use std::io::{ErrorKind, Read as _};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const PUSH_BUNDLE: &str = "push.bundle";
const FETCH_BUNDLE: &str = "fetch.bundle";

fn redact_urls(bytes: &[u8]) -> String {
    static USERINFO: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)(https?://)[^/\s?#]*@").unwrap());
    static PARTIAL: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)(https?://)[^/\s?#]+\z").unwrap());
    let text = String::from_utf8_lossy(bytes);
    let text = if bytes.len() as u64 == MAX_GIT_STDERR_BYTES {
        PARTIAL.replace(&text, "$1[redacted]@")
    } else {
        std::borrow::Cow::Borrowed(text.as_ref())
    };
    USERINFO.replace_all(&text, "$1[redacted]@").into_owned()
}

/// Run one bounded git or gh process. `confined` marks a sandboxed spawn,
/// whose `pre_exec` failure means Landlock or seccomp is unavailable.
fn run(command: &mut Command, label: &'static str, confined: bool) -> Result<Output, Error> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            if confined && err.kind() == ErrorKind::Unsupported {
                Error::SandboxUnavailable(err.to_string())
            } else {
                Error::Git(format!("{label}: {err}"))
            }
        })?;
    let deadline = Instant::now() + Duration::from_secs(120);
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout
            .take(MAX_GIT_OUTPUT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_GIT_OUTPUT_BYTES {
            return Err(Error::TooLarge {
                path: label.into(),
                size: bytes.len() as u64,
            });
        }
        Ok(bytes)
    });
    let err = std::thread::spawn(move || read_git_stderr(stderr));
    let pause = || {
        if Instant::now() >= deadline {
            return Err(Error::Git(format!("{label} timed out after 120s")));
        }
        std::thread::sleep(Duration::from_millis(10));
        Ok(())
    };
    let result = (|| {
        while !out.is_finished() {
            pause()?;
        }
        let stdout = out
            .join()
            .map_err(|_| Error::Git("stdout reader panicked".into()))??;
        while !err.is_finished() {
            pause()?;
        }
        let stderr = err
            .join()
            .map_err(|_| Error::Git("stderr reader panicked".into()))??;
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            pause()?;
        }
    })();
    let output = match result {
        Ok(output) => output,
        Err(error) => {
            #[cfg(unix)]
            {
                use nix::sys::signal::{Signal, killpg};
                use nix::unistd::Pid;
                let _ = killpg(Pid::from_raw(child.id() as i32), Signal::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    if !output.status.success() {
        return Err(Error::Git(format!(
            "{label} ({}): {}",
            output.status,
            redact_urls(&output.stderr).trim()
        )));
    }
    Ok(output)
}

struct Mirror<'a> {
    dir: &'a Path,
    _lock: File,
}

impl<'a> Mirror<'a> {
    fn open(dir: &'a Path) -> Result<Self, Error> {
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.with_extension("lock"))?;
        lock.lock()?;
        let mirror = Self { dir, _lock: lock };
        if !dir.join("HEAD").try_exists()? {
            fs::create_dir_all(dir)?;
            mirror.git(&["init", "--bare"], false)?;
        }
        Ok(mirror)
    }

    fn git(&self, args: &[&str], local: bool) -> Result<String, Error> {
        let mut git = Command::new("git");
        git.current_dir(self.dir).args([
            "--git-dir=.",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "push.followTags=false",
            "-c",
            "push.recurseSubmodules=no",
            "-c",
            "fetch.recurseSubmodules=false",
        ]);
        if local {
            git.env_clear();
            if let Some(path) = std::env::var_os("PATH") {
                git.env("PATH", path);
            }
            git.env("GIT_ALLOW_PROTOCOL", "file")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["-c", "protocol.file.allow=always"]);
        }
        let output = run(git.args(args), "git", false)?;
        let mut text = redact_urls(&output.stdout);
        text.push_str(&redact_urls(&output.stderr));
        Ok(text)
    }

    fn gh(&self, args: &[&str]) -> Result<String, Error> {
        let output = run(
            Command::new("gh")
                .current_dir(self.dir)
                .env_remove("GH_REPO")
                .env("GH_HOST", "github.com")
                .env("GH_PROMPT_DISABLED", "1")
                .args(args),
            "gh",
            false,
        )?;
        Ok(redact_urls(&output.stdout).trim().to_owned())
    }
}

fn github_repo(url: &str) -> Result<&str, Error> {
    let invalid = || Error::Invalid("trusted origin is not a GitHub repository URL".into());
    let path = if let Some(path) = url.strip_prefix("git@github.com:") {
        path
    } else {
        let (scheme, rest) = url.split_once("://").ok_or_else(invalid)?;
        let (host, path) = rest.split_once('/').ok_or_else(invalid)?;
        if !matches!(scheme, "https" | "ssh" | "git" | "http")
            || !host
                .rsplit('@')
                .next()
                .unwrap()
                .eq_ignore_ascii_case("github.com")
        {
            return Err(invalid());
        }
        path
    };
    let path = path.trim_end_matches('/');
    let repo = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = repo.split_once('/').ok_or_else(invalid)?;
    for part in [owner, name] {
        if part.is_empty()
            || matches!(part, "." | "..")
            || part.starts_with('-')
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(invalid());
        }
    }
    Ok(repo)
}

impl Workspace {
    fn clone_path(&self, branch: Option<&str>) -> Result<(), Error> {
        let dir = self.root().join(".git");
        if !dir.symlink_metadata()?.is_dir() || dir.join("commondir").try_exists()? {
            return Err(Error::Invalid(
                "expected a standalone assistant clone".into(),
            ));
        }
        if let Some(branch) = branch {
            self.writable()?;
            let head = read_git_pointer_file(&dir.join("HEAD"), "HEAD")?;
            if head.trim_end_matches(['\r', '\n']) != format!("ref: refs/heads/{branch}") {
                return Err(Error::Invalid(format!(
                    "HEAD must be on rules.branch {branch}"
                )));
            }
        }
        Ok(())
    }

    /// Run git in the clone under `policy` (Landlock and seccomp), whatever
    /// the assistant's shell mode. It reads the clone's own config only
    /// inside the sandbox, so it can reach nothing the assistant could not.
    fn clone_git(&self, policy: &SandboxPolicy, args: &[&str]) -> Result<String, Error> {
        let mut git = Command::new("git");
        git.current_dir(self.root()).env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            git.env("PATH", path);
        }
        git.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("LC_ALL", "C")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
            ])
            .args(args);
        crate::sandbox::apply(self, policy, &mut git)?;
        let output = run(&mut git, "clone git", true)?;
        let mut text = redact_urls(&output.stdout);
        text.push_str(&redact_urls(&output.stderr));
        Ok(text)
    }

    /// The task temp dir, created inside the workspace, and the bundle
    /// path in it relative to the workspace root.
    fn bundle_path(&self, policy: &SandboxPolicy, name: &str) -> Result<(String, String), Error> {
        let temp = crate::sandbox::prepare_temp(self, policy)?;
        let rel = temp
            .strip_prefix(self.root())
            .map_err(|_| Error::Invalid("sandbox temp dir is outside the workspace".into()))?
            .join(name);
        let rel = rel
            .to_str()
            .ok_or_else(|| Error::Invalid("non-UTF-8 sandbox temp dir".into()))?
            .to_owned();
        let abs = self.root().join(&rel);
        let abs = abs
            .to_str()
            .ok_or_else(|| Error::Invalid("non-UTF-8 sandbox temp dir".into()))?
            .to_owned();
        Ok((rel, abs))
    }

    /// Copy a bundle the sandbox wrote into a server-owned file. The parent
    /// chain is resolved by descriptor and the file opened without
    /// following symlinks, so a swapped path cannot point the server at
    /// another file or repository on the host.
    fn take_bundle(&self, rel: &str, dest: &Path) -> Result<(), Error> {
        let target = self.checked_regular_file(rel, DotGit::Reject)?;
        let mut source = crate::open_read(&target.path)?;
        if !source.metadata()?.is_file() {
            return Err(Error::Invalid("bundle is not a regular file".into()));
        }
        let mut out = File::create(dest)?;
        std::io::copy(&mut source, &mut out)?;
        Ok(())
    }

    /// Place a server-made bundle in the task temp dir as a new file.
    fn give_bundle(&self, source: &Path, rel: &str) -> Result<(), Error> {
        self.remove_bundle(rel)?;
        let target = self.target(rel)?;
        let mut out = crate::options()
            .write(true)
            .create_new(true)
            .open(&target.path)?;
        std::io::copy(&mut File::open(source)?, &mut out)?;
        Ok(())
    }

    fn remove_bundle(&self, rel: &str) -> Result<(), Error> {
        let target = self.target(rel)?;
        match fs::remove_file(&target.path) {
            Err(err) if err.kind() != ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        }
    }

    /// Fetch the trusted origin into the mirror, then hand its branches to
    /// the clone's `refs/remotes/origin/*` as a bundle fetched inside the
    /// sandbox.
    pub fn git_fetch(
        &self,
        dir: &Path,
        origin: &str,
        policy: &SandboxPolicy,
    ) -> Result<String, Error> {
        let mirror = Mirror::open(dir)?;
        self.clone_path(None)?;
        let output = mirror.git(
            &[
                "fetch",
                "--no-tags",
                "--prune",
                "--",
                origin,
                "+refs/heads/*:refs/remotes/origin/*",
            ],
            false,
        )?;
        if mirror
            .git(
                &[
                    "for-each-ref",
                    "--count=1",
                    "--format=x",
                    "refs/remotes/origin/",
                ],
                true,
            )?
            .trim()
            .is_empty()
        {
            return Ok(output);
        }
        let staged = dir.join(FETCH_BUNDLE);
        let staged_str = staged
            .to_str()
            .ok_or_else(|| Error::Invalid("mirror path is not UTF-8".into()))?;
        mirror.git(
            &[
                "bundle",
                "create",
                "--quiet",
                staged_str,
                "--remotes=origin",
            ],
            true,
        )?;
        let (rel, abs) = self.bundle_path(policy, FETCH_BUNDLE)?;
        let result = self.give_bundle(&staged, &rel).and_then(|()| {
            self.clone_git(
                policy,
                &[
                    "fetch",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "--",
                    &abs,
                    "+refs/remotes/origin/*:refs/remotes/origin/*",
                ],
            )
        });
        let _ = fs::remove_file(&staged);
        let _ = self.remove_bundle(&rel);
        result?;
        Ok(output)
    }

    /// Bundle `rules.branch` inside the sandbox, import only that branch
    /// into the mirror, and push it to the trusted origin without force.
    pub fn git_push(
        &self,
        dir: &Path,
        origin: &str,
        branch: &str,
        policy: &SandboxPolicy,
    ) -> Result<String, Error> {
        let mirror = Mirror::open(dir)?;
        self.clone_path(Some(branch))?;
        let refname = format!("refs/heads/{branch}");
        let (rel, abs) = self.bundle_path(policy, PUSH_BUNDLE)?;
        let staged = dir.join(PUSH_BUNDLE);
        let staged_str = staged
            .to_str()
            .ok_or_else(|| Error::Invalid("mirror path is not UTF-8".into()))?;
        let result = self
            .clone_git(policy, &["bundle", "create", "--quiet", &abs, &refname])
            .and_then(|_| self.take_bundle(&rel, &staged))
            .and_then(|()| {
                mirror.git(
                    &[
                        "fetch",
                        "--no-tags",
                        "--no-write-fetch-head",
                        "--",
                        staged_str,
                        &format!("+{refname}:{refname}"),
                    ],
                    true,
                )
            });
        let _ = fs::remove_file(&staged);
        let _ = self.remove_bundle(&rel);
        result?;
        mirror.git(
            &["push", "--", origin, &format!("{refname}:{refname}")],
            false,
        )
    }

    pub fn git_pr_create(
        &self,
        dir: &Path,
        origin: &str,
        branch: &str,
        title: &str,
        body: &str,
    ) -> Result<String, Error> {
        let mirror = Mirror::open(dir)?;
        self.clone_path(Some(branch))?;
        let repo = github_repo(origin)?;
        let existing = mirror.gh(&[
            "pr",
            "list",
            "--repo",
            repo,
            "--head",
            branch,
            "--state",
            "open",
            "--json",
            "url",
            "--jq",
            ".[0].url // empty",
        ])?;
        let url = if existing.is_empty() {
            let base = mirror.gh(&[
                "repo",
                "view",
                repo,
                "--json",
                "defaultBranchRef",
                "--jq",
                ".defaultBranchRef.name",
            ])?;
            if base.is_empty() || base == "null" || base.contains(char::is_whitespace) {
                return Err(Error::Git("cannot determine the default branch".into()));
            }
            mirror.gh(&[
                "pr",
                "create",
                "--repo",
                repo,
                "--head",
                branch,
                "--base",
                &base,
                &format!("--title={title}"),
                &format!("--body={body}"),
            ])?
        } else {
            existing
        };
        if !url.starts_with("https://github.com/") || url.contains(char::is_whitespace) {
            return Err(Error::Git("gh did not return a pull request URL".into()));
        }
        Ok(url)
    }
}

#[cfg(test)]
mod tests;
