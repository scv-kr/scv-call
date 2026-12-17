use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use scv_call_core::StoreError;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::App;

const GIT_TIMEOUT: Duration = Duration::from_secs(120);
const STDERR_LIMIT: usize = 2048;

impl App {
    pub async fn project_workspace(
        &self,
        assistant: &str,
        project: &Path,
    ) -> Result<PathBuf, StoreError> {
        self.store.get_assistant(assistant)?;
        if !project.is_dir() {
            return Err(StoreError::Invalid(format!(
                "workspace is not a directory: {}",
                project.display()
            )));
        }
        let project = project.canonicalize()?;
        if project
            .ancestors()
            .any(|dir| dir.ends_with(".scv-call/assistants") || dir.ends_with(".scv-call"))
        {
            return Err(StoreError::Invalid(
                "workspace is already an assistant clone; pass the project root or --workspace-exact"
                    .into(),
            ));
        }
        let url = origin_url(&project).await?;
        let branch = self
            .store
            .rules_for(assistant)?
            .and_then(|rules| rules.branch);
        if let Some(branch) = &branch {
            scv_call_core::rules::validate_branch(branch)?;
            let check = git(
                &project,
                &["check-ref-format", "--branch", branch],
                "branch",
            )
            .await?;
            if !check.status.success() {
                return Err(git_error(format!("invalid branch name: {branch}"), &check));
            }
        }

        let root = project.join(".scv-call");
        let clones = root.join("assistants");
        let dest = clones.join(assistant);
        let fresh = !directory_exists(&root)?;
        if !fresh && directory_exists(&clones)? && existing_clone(&dest)? {
            // A clone made before origins were recorded gets the project's
            // origin, read from the owner's project, never from the clone.
            if self.store.clone_origin(assistant, &dest).is_err() {
                self.store.record_clone_origin(assistant, &dest, &url)?;
            }
            return Ok(dest);
        }

        let pending = PendingClone::create(&project)?;
        let staging = pending.0.join("assistants");
        let temp = staging.join(assistant);
        fs::create_dir(&staging)?;
        fs::create_dir(&temp)?;
        let label = display_url(&url);
        let mut args = vec!["clone", "--no-local"];
        if branch.is_some() {
            args.push("--no-checkout");
        }
        args.extend(["--", &url, "."]);
        let cloned = git(&temp, &args, &label).await?;
        if !cloned.status.success() {
            return Err(git_error(format!("git clone failed for {label}"), &cloned));
        }
        let stripped = strip_userinfo(&url);
        if stripped != url {
            let args = ["remote", "set-url", "origin", &stripped];
            let update = git(&temp, &args, &label).await?;
            if !update.status.success() {
                return Err(git_error(format!("cannot set origin for {label}"), &update));
            }
        }
        if let Some(branch) = branch {
            checkout(&temp, &branch, &label).await?;
        }

        if fresh {
            fs::File::create_new(pending.0.join(".gitignore"))?.write_all(b"*\n")?;
            match fs::rename(&pending.0, &root) {
                Ok(()) => {
                    self.store.record_clone_origin(assistant, &dest, &url)?;
                    return Ok(dest);
                }
                Err(err) if !directory_exists(&root)? => return Err(err.into()),
                Err(_) => {}
            }
        }
        if let Err(err) = fs::create_dir(&clones)
            && (err.kind() != ErrorKind::AlreadyExists || !directory_exists(&clones)?)
        {
            return Err(err.into());
        }
        match fs::File::create_new(root.join(".gitignore")) {
            Ok(mut file) => file.write_all(b"*\n")?,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
        match fs::rename(&temp, &dest) {
            Ok(()) => self.store.record_clone_origin(assistant, &dest, &url)?,
            Err(err) if !existing_clone(&dest)? => {
                return Err(StoreError::Invalid(format!(
                    "cannot publish clone of {label}: {err}"
                )));
            }
            Err(_) => {}
        }
        Ok(dest)
    }
}

fn directory_exists(path: &Path) -> Result<bool, StoreError> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(StoreError::Invalid(format!(
            "expected a directory: {}",
            path.display()
        ))),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

async fn origin_url(project: &Path) -> Result<String, StoreError> {
    let top = git(project, &["rev-parse", "--show-toplevel"], "project").await?;
    if !top.status.success() {
        return Err(git_error(
            format!("not a Git working tree: {}", project.display()),
            &top,
        ));
    }
    let remote = git(project, &["remote", "get-url", "origin"], "origin").await?;
    if !remote.status.success() {
        return Err(git_error(
            format!("no origin remote for project {}", project.display()),
            &remote,
        ));
    }
    let url = std::str::from_utf8(&remote.stdout)
        .map_err(|_| StoreError::Invalid("origin URL is not UTF-8".into()))?;
    let url = url.strip_suffix('\n').unwrap_or(url);
    if url.trim().is_empty() || url.chars().any(char::is_control) {
        return Err(StoreError::Invalid("invalid origin URL".into()));
    }
    if let Some((scheme, rest)) = url.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let host = authority.rsplit('@').next().unwrap_or_default();
        if scheme.is_empty()
            || !scheme.as_bytes()[0].is_ascii_alphabetic()
            || !scheme
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+.-".contains(&c))
            || authority.contains(char::is_whitespace)
            || (host.is_empty() && !(scheme == "file" && rest.starts_with('/')))
        {
            return Err(StoreError::Invalid("invalid origin URL".into()));
        }
    } else if Path::new(url).is_relative()
        && !url.split('/').next().unwrap_or_default().contains(':')
    {
        let top = std::str::from_utf8(&top.stdout)
            .map_err(|_| StoreError::Invalid("project root is not UTF-8".into()))?;
        return Ok(Path::new(top.strip_suffix('\n').unwrap_or(top))
            .join(url)
            .to_string_lossy()
            .into_owned());
    }
    Ok(url.to_owned())
}

fn existing_clone(dest: &Path) -> Result<bool, StoreError> {
    match dest.symlink_metadata() {
        Ok(meta) if meta.is_dir() && dest.join(".git").is_dir() => Ok(true),
        Ok(_) => Err(StoreError::Invalid(format!(
            "expected an assistant clone at {}",
            dest.display()
        ))),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

struct PendingClone(PathBuf);

impl PendingClone {
    fn create(parent: &Path) -> Result<Self, StoreError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".clone-{}-{serial}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err.into()),
            }
        }
    }
}

impl Drop for PendingClone {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn checkout(dir: &Path, branch: &str, url: &str) -> Result<(), StoreError> {
    let remote = format!("refs/remotes/origin/{branch}");
    let probe = git(dir, &["show-ref", "--verify", "--quiet", &remote], url).await?;
    let (tracking, start) = match probe.status.code() {
        Some(0) => ("--track", remote),
        Some(1) => {
            let args = ["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"];
            let head = git(dir, &args, url).await?;
            let start = match head.status.code() {
                Some(0) => std::str::from_utf8(&head.stdout)
                    .map_err(|_| StoreError::Invalid("origin HEAD is not UTF-8".into()))?
                    .trim_end_matches('\n')
                    .to_owned(),
                Some(1) => "refs/remotes/origin/main".to_owned(),
                _ => {
                    return Err(git_error(
                        format!("cannot read origin HEAD of {url}"),
                        &head,
                    ));
                }
            };
            ("--no-track", start)
        }
        _ => return Err(git_error(format!("cannot read branches of {url}"), &probe)),
    };
    let args = ["checkout", tracking, "-B", branch, &start, "--"];
    let result = git(dir, &args, url).await?;
    if !result.status.success() {
        return Err(git_error(
            format!("cannot check out {branch} from {start} in clone of {url}"),
            &result,
        ));
    }
    Ok(())
}

async fn git(dir: &Path, args: &[&str], source: &str) -> Result<Output, StoreError> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let action = args[0];
    let run = async {
        let mut child = command.spawn()?;
        let mut stderr = child.stderr.take().expect("piped git stderr");
        let mut captured = Vec::new();
        let drain = async {
            (&mut stderr)
                .take(STDERR_LIMIT as u64 + 1)
                .read_to_end(&mut captured)
                .await?;
            tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await
        };
        let (mut output, _) = tokio::try_join!(child.wait_with_output(), drain)?;
        output.stderr = captured;
        Ok::<_, std::io::Error>(output)
    };
    tokio::time::timeout(GIT_TIMEOUT, run)
        .await
        .map_err(|_| {
            StoreError::Invalid(format!("git {action} timed out after 120s for {source}"))
        })?
        .map_err(|err| StoreError::Invalid(format!("git {action} failed for {source}: {err}")))
}

fn git_error(message: String, output: &Output) -> StoreError {
    let mut bytes = output.stderr.as_slice();
    if bytes.len() > STDERR_LIMIT {
        let end = bytes[..STDERR_LIMIT]
            .iter()
            .rposition(u8::is_ascii_whitespace)
            .unwrap_or(0);
        bytes = &bytes[..end];
    }
    let detail = String::from_utf8_lossy(bytes)
        .split_whitespace()
        .map(|word| {
            if word.contains("://") {
                display_url(word)
            } else {
                word.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if detail.is_empty() {
        StoreError::Invalid(message)
    } else {
        StoreError::Invalid(format!("{message}: {detail}"))
    }
}

fn strip_userinfo(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if let Some(at) = authority.rfind('@') {
            return format!("{scheme}://{}", &rest[at + 1..]);
        }
    }
    url.to_owned()
}

fn display_url(url: &str) -> String {
    strip_userinfo(url.split(['?', '#']).next().unwrap_or_default())
}
