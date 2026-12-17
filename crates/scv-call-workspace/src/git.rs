use super::{
    Error, SNAPSHOT_MAX_BYTES, SNAPSHOT_MAX_FILES, TreeSnapshot, Workspace, metadata, open_read,
    relative,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read as _},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

mod remote;

pub const MAX_GIT_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_DIFF_PATHS: usize = 256;
const MAX_GIT_STDERR_BYTES: u64 = 64 * 1024;
const MAX_GIT_POINTER_BYTES: u64 = 8 * 1024;
const MAX_FILTER_DRIVERS: usize = 512;
const MAX_FILTER_CONFIG_BYTES: usize = 1024 * 1024;
const MAX_GITLINK_REPOS: usize = 128;
const MAX_GITLINK_DEPTH: usize = 16;
const MAX_GITLINK_LIST_BYTES: usize = 16 * 1024 * 1024;

fn read_git_pointer_file(path: &Path, label: &str) -> Result<String, Error> {
    let file = open_read(path).map_err(|err| Error::Git(format!("cannot read {label}: {err}")))?;
    let meta = file
        .metadata()
        .map_err(|err| Error::Git(format!("cannot read {label}: {err}")))?;
    if !meta.is_file() {
        return Err(Error::Git(format!("{label} is not a regular file")));
    }
    if meta.len() > MAX_GIT_POINTER_BYTES {
        return Err(Error::Git(format!(
            "{label} exceeds {MAX_GIT_POINTER_BYTES} bytes"
        )));
    }
    let mut bytes = Vec::new();
    file.take(MAX_GIT_POINTER_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| Error::Git(format!("cannot read {label}: {err}")))?;
    if bytes.len() as u64 > MAX_GIT_POINTER_BYTES {
        return Err(Error::Git(format!(
            "{label} exceeds {MAX_GIT_POINTER_BYTES} bytes"
        )));
    }
    String::from_utf8(bytes).map_err(|_| Error::Git(format!("malformed {label}")))
}

fn failure(output: &Output) -> Error {
    Error::Git(String::from_utf8_lossy(&output.stderr).trim().into())
}

fn read_git_stderr(mut pipe: impl io::Read) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    pipe.by_ref()
        .take(MAX_GIT_STDERR_BYTES)
        .read_to_end(&mut buf)?;
    io::copy(&mut pipe, &mut io::sink())?;
    Ok(buf)
}

fn is_standard_worktree_git_dir(resolved: &Path, common: Option<&Path>) -> bool {
    let Some(common) = common else {
        return false;
    };
    let Some(worktrees_dir) = resolved.parent() else {
        return false;
    };
    if worktrees_dir.file_name() != Some(OsStr::new("worktrees")) {
        return false;
    }
    let Some(repo_dot_git) = worktrees_dir.parent() else {
        return false;
    };
    repo_dot_git.file_name() == Some(OsStr::new(".git"))
        && repo_dot_git.is_dir()
        && common == repo_dot_git
}

fn is_standard_submodule_git_dir(resolved: &Path, common: Option<&Path>) -> bool {
    let mut cursor = resolved.parent();
    while let Some(dir) = cursor {
        if dir.file_name() == Some(OsStr::new("modules"))
            && let Some(repo_dot_git) = dir.parent()
            && repo_dot_git.file_name() == Some(OsStr::new(".git"))
            && repo_dot_git.is_dir()
        {
            return match common {
                None => true,
                Some(c) => c == repo_dot_git || c == resolved || c.starts_with(resolved),
            };
        }
        cursor = dir.parent();
    }
    false
}

/// Resolve the repository metadata directory, accepting only:
/// (a) `<root>/.git` itself or a subdirectory under it,
/// (b) a standard linked worktree (`<repo>/.git/worktrees/<name>` whose
///     `commondir` resolves to `<repo>/.git`), or
/// (c) a standard submodule (`<repo>/.git/modules/<path>`).
pub(super) fn resolve_git_dirs(root: &Path) -> Result<(PathBuf, Option<PathBuf>), Error> {
    let dot_git = root.join(".git");
    let meta = match fs::symlink_metadata(&dot_git) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(Error::Git("workspace is not a git repository".into()));
        }
        Err(err) => return Err(Error::Io(err)),
    };
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        return Err(Error::Git(".git is a symlink".into()));
    }
    let candidate = if file_type.is_dir() {
        dot_git.clone()
    } else if file_type.is_file() {
        let content = read_git_pointer_file(&dot_git, ".git file")?;
        let value = content
            .strip_prefix("gitdir:")
            .ok_or_else(|| Error::Git("malformed .git file".into()))?
            .trim();
        if value.is_empty() {
            return Err(Error::Git("malformed .git file".into()));
        }
        let path = Path::new(value);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        }
    } else {
        return Err(Error::Git(".git is not a regular file or directory".into()));
    };
    let resolved = candidate
        .canonicalize()
        .map_err(|err| Error::Git(format!("cannot resolve git directory: {err}")))?;
    if !resolved.is_dir() {
        return Err(Error::Git("git directory is not a directory".into()));
    }
    let commondir_path = resolved.join("commondir");
    let common = match fs::symlink_metadata(&commondir_path) {
        Ok(commondir_meta) => {
            if commondir_meta.file_type().is_symlink() {
                return Err(Error::Git("commondir is a symlink".into()));
            }
            let content = read_git_pointer_file(&commondir_path, "commondir")?;
            let value = content.trim();
            if value.is_empty() {
                return Err(Error::Git("malformed commondir".into()));
            }
            let path = Path::new(value);
            let joined = if path.is_absolute() {
                path.to_path_buf()
            } else {
                resolved.join(path)
            };
            Some(
                joined
                    .canonicalize()
                    .map_err(|err| Error::Git(format!("cannot resolve commondir: {err}")))?,
            )
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(Error::Io(err)),
    };

    let allowed = if file_type.is_dir() {
        let dot_git_canonical = dot_git
            .canonicalize()
            .map_err(|err| Error::Git(format!("cannot resolve .git: {err}")))?;
        let gitdir_ok = resolved == dot_git_canonical || resolved.starts_with(&dot_git_canonical);
        let common_ok = match &common {
            None => true,
            Some(c) => *c == dot_git_canonical || c.starts_with(&dot_git_canonical),
        };
        gitdir_ok && common_ok
    } else {
        is_standard_worktree_git_dir(&resolved, common.as_deref())
            || is_standard_submodule_git_dir(&resolved, common.as_deref())
    };
    if !allowed {
        return Err(Error::Git(
            "git directory is not an allowed repository layout".into(),
        ));
    }
    Ok((resolved, common))
}

fn os_string_from_bytes(bytes: &[u8]) -> Option<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        Some(OsString::from_vec(bytes.to_vec()))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).ok().map(OsString::from)
    }
}

/// Resolve the git directory of a checked-out gitlink (submodule or nested
/// repository) at `child_root`, following a `.git` directory, symlink or
/// `gitdir:` pointer file wherever git itself would follow it. `Ok(None)`
/// means the gitlink is not checked out, so git cannot descend into it.
fn resolve_child_git_dir(child_root: &Path) -> Result<Option<PathBuf>, Error> {
    let dot_git = child_root.join(".git");
    let meta = match fs::metadata(&dot_git) {
        Ok(meta) => meta,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            // A dangling `.git` symlink is not "not checked out": git would
            // try to use it, so fail closed instead of skipping its config.
            if fs::symlink_metadata(&dot_git).is_ok() {
                return Err(Error::Git("submodule .git entry cannot be resolved".into()));
            }
            return Ok(None);
        }
        Err(err) => return Err(Error::Io(err)),
    };
    if meta.is_dir() {
        return dot_git
            .canonicalize()
            .map(Some)
            .map_err(|err| Error::Git(format!("cannot resolve submodule git directory: {err}")));
    }
    if !meta.is_file() {
        return Err(Error::Git(
            "submodule .git is not a file or directory".into(),
        ));
    }
    let content = read_git_pointer_file(&dot_git, "submodule .git file")?;
    let value = content
        .strip_prefix("gitdir:")
        .ok_or_else(|| Error::Git("malformed submodule .git file".into()))?
        .trim();
    if value.is_empty() {
        return Err(Error::Git("malformed submodule .git file".into()));
    }
    let path = Path::new(value);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        child_root.join(path)
    };
    joined
        .canonicalize()
        .map(Some)
        .map_err(|err| Error::Git(format!("cannot resolve submodule git directory: {err}")))
}

impl Workspace {
    fn git_dir(&self) -> Result<PathBuf, Error> {
        resolve_git_dirs(self.root()).map(|(dir, _)| dir)
    }

    /// Build `-c` overrides that neutralise every filter driver git could
    /// run for this workspace.
    ///
    /// Attribute assignment alone cannot execute anything: a driver runs
    /// only when some config file defines `filter.<name>.clean`,
    /// `.smudge` or `.process`. So instead of trying to suppress
    /// attributes (which `--attr-source` cannot do for
    /// `.git/info/attributes`), enumerate the driver names from the
    /// repository-controlled config and override each definition with an
    /// empty command and `required=false`, whatever file assigned the
    /// attribute. Only repository-controlled config scopes are enumerated
    /// (local and worktree, with their includes, via `git config` itself):
    /// system and global config are the owner's own and trusted, so a
    /// driver defined only there (e.g. git-lfs in `~/.gitconfig`) keeps
    /// running, while a name also defined in a repository-controlled
    /// scope is still neutralised. The enumeration covers this repository
    /// and, recursively, every checked-out gitlink, because `status` and
    /// `diff` descend into submodules and nested repositories and hash
    /// their worktree files. Overrides passed with `-c` propagate to the
    /// child git processes git spawns for those repositories. A driver
    /// name that cannot be expressed in a `-c` argument (it contains `=`
    /// or a control character) fails closed: no git command runs at all.
    fn filter_driver_overrides(&self, resolved_dir: &Path) -> Result<Vec<OsString>, Error> {
        let mut names: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut visited: BTreeSet<(PathBuf, PathBuf)> = BTreeSet::new();
        // (git directory, work tree root, gitlink depth)
        let mut queue = vec![(
            resolved_dir.to_path_buf(),
            self.root().to_path_buf(),
            0usize,
        )];
        while let Some((git_dir, root, depth)) = queue.pop() {
            if !visited.insert((git_dir.clone(), root.clone())) {
                continue;
            }
            if visited.len() > MAX_GITLINK_REPOS {
                return Err(Error::Git(format!(
                    "more than {MAX_GITLINK_REPOS} checked-out gitlink repositories"
                )));
            }
            self.collect_filter_names(&git_dir, &root, &mut names)?;
            // `ls-files --stage` reads only the index; it cannot run a
            // filter driver, so it is safe before overrides exist.
            let index = self.run_git(
                &git_dir,
                &root,
                &[],
                &["ls-files", "--stage", "-z"],
                "git ls-files",
                MAX_GITLINK_LIST_BYTES,
            )?;
            if !index.status.success() {
                return Err(failure(&index));
            }
            for record in index.stdout.split(|byte| *byte == 0) {
                let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
                    continue;
                };
                let mode = record[..tab].split(|byte| *byte == b' ').next();
                if mode != Some(b"160000".as_slice()) {
                    continue;
                }
                if depth >= MAX_GITLINK_DEPTH {
                    return Err(Error::Git(format!(
                        "gitlink nesting deeper than {MAX_GITLINK_DEPTH}"
                    )));
                }
                let path = os_string_from_bytes(&record[tab + 1..])
                    .ok_or_else(|| Error::Git("non-UTF-8 gitlink path cannot be checked".into()))?;
                let child_root = root.join(&path);
                let Some(child_git_dir) = resolve_child_git_dir(&child_root)? else {
                    continue;
                };
                let child_root = child_root.canonicalize().map_err(|err| {
                    Error::Git(format!("cannot resolve submodule work tree: {err}"))
                })?;
                queue.push((child_git_dir, child_root, depth + 1));
            }
        }
        let mut overrides = Vec::with_capacity(names.len() * 4);
        for name in &names {
            for (key, value) in [
                ("clean", ""),
                ("smudge", ""),
                ("process", ""),
                ("required", "false"),
            ] {
                let mut config = b"filter.".to_vec();
                config.extend_from_slice(name);
                config.push(b'.');
                config.extend_from_slice(key.as_bytes());
                config.push(b'=');
                config.extend_from_slice(value.as_bytes());
                overrides.push(os_string_from_bytes(&config).ok_or_else(|| {
                    Error::Git("filter driver name cannot be neutralised".into())
                })?);
            }
        }
        Ok(overrides)
    }

    /// Add the filter driver names defined in the repository-controlled
    /// config of the repository at `git_dir`/`root` to `names`: the
    /// `--local` scope, plus the `--worktree` scope when the
    /// `extensions.worktreeConfig` extension is enabled, each with
    /// `--includes` (which is not the default once a scope option is
    /// given), so config files included from those scopes count too.
    /// Without the extension, `git config --worktree` fails with exit
    /// 128 once the repository has linked worktrees, and the worktree
    /// scope falls back to the local config, which is already covered.
    /// System and global config are deliberately not enumerated; they
    /// are the owner's own. `git config --get-regexp` only reads config
    /// files; it runs no driver, hook or fsmonitor.
    fn collect_filter_names(
        &self,
        git_dir: &Path,
        root: &Path,
        names: &mut BTreeSet<Vec<u8>>,
    ) -> Result<(), Error> {
        self.collect_filter_names_in_scope(git_dir, root, "--local", names)?;
        if self.worktree_config_enabled(git_dir, root)? {
            self.collect_filter_names_in_scope(git_dir, root, "--worktree", names)?;
        }
        Ok(())
    }

    /// Whether `extensions.worktreeConfig` is true in the local config.
    /// An unset key (exit status 1) means the extension is disabled.
    fn worktree_config_enabled(&self, git_dir: &Path, root: &Path) -> Result<bool, Error> {
        let output = self.run_git(
            git_dir,
            root,
            &[],
            &[
                "config",
                "--local",
                "--bool",
                "--get",
                "extensions.worktreeConfig",
            ],
            "git config",
            MAX_FILTER_CONFIG_BYTES,
        )?;
        match output.status.code() {
            Some(0) => match output.stdout.as_slice() {
                b"true\n" => Ok(true),
                b"false\n" => Ok(false),
                _ => Err(Error::Git(
                    "unexpected extensions.worktreeConfig value".into(),
                )),
            },
            Some(1) => Ok(false),
            _ => Err(failure(&output)),
        }
    }

    fn collect_filter_names_in_scope(
        &self,
        git_dir: &Path,
        root: &Path,
        scope: &str,
        names: &mut BTreeSet<Vec<u8>>,
    ) -> Result<(), Error> {
        let output = self.run_git(
            git_dir,
            root,
            &[],
            &[
                "config",
                scope,
                "--includes",
                "--null",
                "--name-only",
                "--get-regexp",
                r"^filter\.",
            ],
            "git config",
            MAX_FILTER_CONFIG_BYTES,
        )?;
        // Exit status 1 is "no keys matched".
        if !matches!(output.status.code(), Some(0 | 1)) {
            return Err(failure(&output));
        }
        for key in output.stdout.split(|byte| *byte == 0) {
            let Some(rest) = key.strip_prefix(b"filter.".as_slice()) else {
                continue;
            };
            let Some(dot) = rest.iter().rposition(|byte| *byte == b'.') else {
                continue;
            };
            let name = &rest[..dot];
            if name.is_empty()
                || name
                    .iter()
                    .any(|byte| *byte == b'=' || *byte < 0x20 || *byte == 0x7f)
            {
                return Err(Error::Git(
                    "refusing to run git: a filter driver name cannot be \
                     neutralised with -c overrides"
                        .into(),
                ));
            }
            names.insert(name.to_vec());
            if names.len() > MAX_FILTER_DRIVERS {
                return Err(Error::Git(format!(
                    "more than {MAX_FILTER_DRIVERS} filter drivers"
                )));
            }
        }
        Ok(())
    }

    pub(super) fn git(&self, args: &[&str]) -> Result<Output, Error> {
        self.git_bounded(args, "git", MAX_GIT_OUTPUT_BYTES)
    }

    fn git_bounded(&self, args: &[&str], label: &str, max_bytes: usize) -> Result<Output, Error> {
        self.confined(self.root(), "")?;
        // Name the repository explicitly. Discovery would let files an assistant
        // writes at the root (HEAD, config, objects/) pass for a bare repository
        // whose config the assistant controls.
        let resolved_dir = self.git_dir()?;
        // Every git invocation in this crate funnels through here, so
        // neutralising filter drivers here covers status, diff, the
        // snapshot and read-stamp paths, and the metadata queries alike.
        let overrides = self.filter_driver_overrides(&resolved_dir)?;
        self.run_git(
            &resolved_dir,
            self.root(),
            &overrides,
            args,
            label,
            max_bytes,
        )
    }

    fn run_git(
        &self,
        resolved_dir: &Path,
        root: &Path,
        extra_config: &[OsString],
        args: &[&str],
        label: &str,
        max_bytes: usize,
    ) -> Result<Output, Error> {
        let mut git_dir = OsString::from("--git-dir=");
        git_dir.push(resolved_dir);
        let mut work_tree = OsString::from("--work-tree=");
        work_tree.push(root);
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(root)
            .arg(git_dir)
            .arg(work_tree)
            .args([
                "-c",
                "safe.bareRepository=explicit",
                "--no-pager",
                "--literal-pathspecs",
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
            ]);
        for config in extra_config {
            command.arg("-c").arg(config);
        }
        if self.sandbox.is_some() {
            command.env_clear().env("GIT_CONFIG_GLOBAL", "/dev/null");
            if let Some(path) = std::env::var_os("PATH") {
                command.env("PATH", path);
            }
        }
        command
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_EXTERNAL_DIFF")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (mut child, _) = self.spawn_process(command).map_err(|err| match err {
            Error::Io(err) => Error::Git(err.to_string()),
            other => other,
        })?;

        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| Error::Git("missing git stdout".into()))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| Error::Git("missing git stderr".into()))?;
        let stderr_handle = std::thread::spawn(move || read_git_stderr(stderr_pipe));

        let mut stdout = Vec::new();
        let read_res = stdout_pipe
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut stdout);
        if let Err(err) = read_res {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stderr_handle.join();
            return Err(Error::Git(err.to_string()));
        }
        if stdout.len() > max_bytes {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stderr_handle.join();
            return Err(Error::TooLarge {
                path: label.into(),
                size: stdout.len() as u64,
            });
        }
        let status = child.wait().map_err(|e| Error::Git(e.to_string()))?;
        let stderr = stderr_handle
            .join()
            .map_err(|_| Error::Git("git stderr reader panicked".into()))?
            .map_err(|e| Error::Git(e.to_string()))?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }

    pub(super) fn output(&self, args: &[&str]) -> Result<String, Error> {
        self.output_labeled(args, "git")
    }

    fn output_labeled(&self, args: &[&str], label: &str) -> Result<String, Error> {
        let output = self.git_bounded(args, label, MAX_GIT_OUTPUT_BYTES)?;
        if !output.status.success() {
            return Err(failure(&output));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    pub(super) fn check_repo(&self) -> Result<(), Error> {
        if self.output(&["rev-parse", "--show-prefix"])? != "\n" {
            return Err(Error::Git("expected workspace at repository root".into()));
        }
        Ok(())
    }

    /// Read the full branch name, or None if HEAD is detached.
    pub fn git_branch(&self) -> Result<Option<String>, Error> {
        self.check_repo()?;
        let output = self.git_bounded(
            &["symbolic-ref", "--quiet", "HEAD"],
            "git_branch",
            MAX_GIT_POINTER_BYTES as usize,
        )?;
        if output.status.code() == Some(1) {
            return Ok(None);
        }
        if !output.status.success() {
            return Err(failure(&output));
        }
        let reference = String::from_utf8_lossy(&output.stdout);
        reference
            .trim_end_matches(['\r', '\n'])
            .strip_prefix("refs/heads/")
            .map(|branch| Some(branch.to_owned()))
            .ok_or_else(|| Error::Git("HEAD does not point to a local branch".into()))
    }

    pub fn git_status(&self) -> Result<String, Error> {
        self.check_repo()?;
        self.output_labeled(
            &["status", "--porcelain=v1", "--untracked-files=all"],
            "git status",
        )
    }

    #[cfg(test)]
    pub(crate) fn git_status_with_limit(&self, max_bytes: usize) -> Result<String, Error> {
        self.check_repo()?;
        let output = self.git_bounded(
            &["status", "--porcelain=v1", "--untracked-files=all"],
            "git status",
            max_bytes,
        )?;
        if !output.status.success() {
            return Err(failure(&output));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    pub fn git_diff(&self, staged: bool, paths: &[String]) -> Result<String, Error> {
        if paths.len() > MAX_DIFF_PATHS {
            return Err(Error::Invalid(format!(
                "too many diff paths (maximum {MAX_DIFF_PATHS})"
            )));
        }
        let mut normalized = Vec::with_capacity(paths.len());
        for rel in paths {
            if rel.is_empty() {
                return Err(Error::Invalid("empty path".into()));
            }
            let clean = relative(rel)?;
            match self.checked(rel) {
                Ok(_) | Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
            let path_arg = if clean.as_os_str().is_empty() {
                ".".to_string()
            } else {
                clean
                    .to_str()
                    .ok_or_else(|| Error::Invalid("non-UTF-8 path".into()))?
                    .to_string()
            };
            normalized.push(path_arg);
        }
        // `--submodule=short` overrides a repository's `diff.submodule=diff`,
        // which makes git run a nested `git diff` in each submodule without
        // `--no-ext-diff` or `--no-textconv`, so the submodule's own
        // `diff.external` or textconv command would run.
        let mut args = vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--submodule=short",
        ];
        if staged {
            args.push("--cached");
        }
        args.push("--");
        for path in &normalized {
            args.push(path.as_str());
        }
        self.check_repo()?;
        self.output_labeled(&args, "git diff")
    }

    fn dirty_hash(
        &self,
        rel: &str,
        max_bytes: u64,
        total_bytes: &mut u64,
    ) -> Result<Option<String>, Error> {
        let target = match self.target(rel) {
            Ok(target) => target,
            // Git lists a tracked path as deleted once its parent directory
            // is gone, including when a file or a symlink now stands in its
            // place; resolving it then fails with Invalid or OutsideRoot.
            // There is nothing in the worktree to hash for such a path.
            Err(Error::NotFound(_) | Error::Invalid(_) | Error::OutsideRoot(_)) => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let Some(m) = metadata(&target.path)? else {
            return Ok(None);
        };
        let mut hash = Sha256::new();
        if m.is_symlink() {
            hash.update(b"symlink\0");
            hash.update(fs::read_link(&target.path)?.as_os_str().as_encoded_bytes());
        } else if m.is_file() {
            self.confined(&target.path, rel)?;
            let file = open_read(&target.path)?;
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(Error::Invalid("entry changed during snapshot".into()));
            }
            let size = meta.len();
            let projected = total_bytes
                .checked_add(size)
                .ok_or_else(|| Error::SnapshotTooLarge("total size overflow".into()))?;
            if projected > max_bytes {
                return Err(Error::SnapshotTooLarge(format!(
                    "{projected} bytes exceeds {max_bytes} bytes"
                )));
            }
            hash.update(b"file\0");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                hash.update(meta.permissions().mode().to_le_bytes());
            }
            #[cfg(not(unix))]
            {
                hash.update([u8::from(meta.permissions().readonly())]);
            }
            let remaining = max_bytes - *total_bytes;
            let mut reader = file.take(remaining.saturating_add(1));
            let mut read_total = 0u64;
            let mut buffer = [0u8; 64 * 1024];
            loop {
                let count = reader.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                read_total = read_total.saturating_add(count as u64);
                if read_total > remaining {
                    return Err(Error::SnapshotTooLarge(format!(
                        "file {rel} exceeds {max_bytes} bytes snapshot limit"
                    )));
                }
                hash.update(&buffer[..count]);
            }
            *total_bytes = total_bytes.saturating_add(read_total);
        } else {
            return Ok(None);
        }
        Ok(Some(format!("{:x}", hash.finalize())))
    }

    pub fn snapshot(&self) -> Result<TreeSnapshot, Error> {
        if fs::symlink_metadata(self.root().join(".git")).is_err() {
            return self.tree_snapshot();
        }
        self.git_snapshot()
    }

    fn git_snapshot(&self) -> Result<TreeSnapshot, Error> {
        self.git_snapshot_with_limits(SNAPSHOT_MAX_FILES, SNAPSHOT_MAX_BYTES)
    }

    pub(crate) fn git_snapshot_with_limits(
        &self,
        max_files: usize,
        max_bytes: u64,
    ) -> Result<TreeSnapshot, Error> {
        self.check_repo()?;
        let rev = self.git(&["rev-parse", "--verify", "--quiet", "HEAD"])?;
        let head = match rev.status.code() {
            Some(0) => Some(String::from_utf8_lossy(&rev.stdout).trim().to_owned()),
            Some(1) => None,
            _ => return Err(failure(&rev)),
        };
        let raw = self.git(&["status", "--porcelain=v1", "--untracked-files=all", "-z"])?;
        if !raw.status.success() {
            return Err(failure(&raw));
        }
        let names = std::str::from_utf8(&raw.stdout)
            .map_err(|_| Error::Invalid("non-UTF-8 git path".into()))?;
        let mut entries = names.split_terminator('\0');
        let mut keep_nul = names.contains(['\n', '\r']);
        let mut dirty_hashes = Vec::new();
        let mut total_bytes = 0u64;
        let mut entry_count = 0usize;
        while let Some(record) = entries.next() {
            let rel = record
                .get(3..)
                .ok_or_else(|| Error::Git("malformed status".into()))?;
            if record[..2].contains(['R', 'C']) {
                keep_nul = true;
                entries
                    .next()
                    .ok_or_else(|| Error::Git("missing rename source".into()))?;
            }
            entry_count += 1;
            if entry_count > max_files {
                return Err(Error::SnapshotTooLarge(format!(
                    "more than {max_files} entries"
                )));
            }
            if let Some(hash) = self.dirty_hash(rel, max_bytes, &mut total_bytes)? {
                dirty_hashes.push((rel.to_owned(), hash));
            }
        }
        dirty_hashes.sort();
        Ok(TreeSnapshot {
            head,
            status: if keep_nul {
                names.to_owned()
            } else {
                names.replace('\0', "\n")
            },
            dirty_hashes,
            tree: None,
        })
    }
}

#[cfg(all(test, unix))]
#[path = "git_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "git_filter_tests.rs"]
mod filter_tests;
