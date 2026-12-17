mod edit;
mod git;
mod reads;
mod run;
#[cfg(test)]
mod run_tests;
mod sandbox;
mod search;
#[cfg(test)]
mod tests;
mod tree;

pub use reads::{
    Batch, Comparison, MAX_COMPARE_FILE_BYTES, MAX_COMPARE_TOTAL_BYTES, MAX_READ_STAMPS,
    SOURCE_FILE, SOURCE_STAGED, SOURCE_UNSTAGED, Sample,
};
pub use run::{
    BackgroundProcess, CheckOutput, CheckRead, CommandRun, CommandSpec, ForegroundOutput,
    OutputWatch, ProcessInfo, ProcessRead, RunOutput, SharedProcess, YieldedCommand,
};
pub use sandbox::{SandboxPolicy, apply as sandbox_command, boundary_denials};
pub use search::{
    GLOB_MAX_FILES, GlobResult, SEARCH_DEFAULT_MAX_RESULTS, SEARCH_MAX_BYTES,
    SEARCH_MAX_LINE_CHARS, SEARCH_MAX_RESULTS, SearchMatch, SearchOptions, SearchResult,
};

use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirEntry {
    pub path: String,
    pub kind: EntryKind,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileSlice {
    pub path: String,
    pub start_line: usize,
    pub lines: Vec<String>,
    pub total_lines: usize,
    pub truncated: bool,
}

impl FileSlice {
    /// The slice as one string, each line prefixed by its 1-based line
    /// number and a tab (like `cat -n` without padding), lines joined by
    /// `\n`. The `MAX_FILE_BYTES` cap applies to the returned text, so a
    /// slice whose numbered form exceeds it is `TooLarge`.
    pub fn numbered_text(&self) -> Result<String, Error> {
        use std::fmt::Write as _;

        let mut text = String::new();
        for (idx, line) in self.lines.iter().enumerate() {
            if idx > 0 {
                text.push('\n');
            }
            let _ = write!(text, "{}\t{line}", self.start_line + idx);
            if text.len() as u64 > MAX_FILE_BYTES {
                return Err(Error::TooLarge {
                    path: self.path.clone(),
                    size: text.len() as u64,
                });
            }
        }
        Ok(text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TreeEntry {
    Dir {
        path: String,
        #[serde(default)]
        executable: bool,
    },
    File {
        path: String,
        size: u64,
        sha256: String,
        #[serde(default)]
        executable: bool,
    },
    Symlink {
        path: String,
        target: String,
    },
    Special {
        path: String,
        file_type: String,
    },
}

impl TreeEntry {
    pub fn path(&self) -> &str {
        match self {
            TreeEntry::Dir { path, .. }
            | TreeEntry::File { path, .. }
            | TreeEntry::Symlink { path, .. }
            | TreeEntry::Special { path, .. } => path,
        }
    }
}

/// Maximum number of snapshot entries, including directories, symlinks and
/// special files.
pub const SNAPSHOT_MAX_FILES: usize = 20_000;
pub const SNAPSHOT_MAX_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
pub const MAX_READ_LINES: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TreeSnapshot {
    pub head: Option<String>,
    pub status: String,
    pub dirty_hashes: Vec<(String, String)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tree: Option<Vec<TreeEntry>>,
}

impl TreeSnapshot {
    pub fn differs(&self, other: &TreeSnapshot) -> bool {
        self != other
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error("path outside workspace: {0}")]
    OutsideRoot(String),
    #[error("workspace is read-only")]
    ReadOnly,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("file too large: {path} ({size} bytes)")]
    TooLarge { path: String, size: u64 },
    #[error("git failed: {0}")]
    Git(String),
    #[error("workspace too large for snapshot: {0}")]
    SnapshotTooLarge(String),
    #[error("invalid: {0}")]
    Invalid(String),
    #[error("sandbox unavailable: {0}")]
    SandboxUnavailable(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

use WorkspaceError as Error;

pub struct Workspace {
    root: PathBuf,
    mode: AccessMode,
    sandbox: Option<SandboxPolicy>,
    #[cfg(target_os = "linux")]
    directory: File,
    #[cfg(unix)]
    git_dirs: Vec<(u64, u64)>,
    #[cfg(test)]
    fail_parent_sync: std::sync::atomic::AtomicBool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    mode: u32,
    #[cfg(unix)]
    mtime_sec: i64,
    #[cfg(unix)]
    mtime_nsec: i64,
    #[cfg(not(unix))]
    modified: Option<std::time::SystemTime>,
    len: u64,
}

impl FileStamp {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
                mode: meta.mode(),
                mtime_sec: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                len: meta.len(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                modified: meta.modified().ok(),
                len: meta.len(),
            }
        }
    }
}

struct Target {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    _parent: File,
}

fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
    }
    options
}

fn open_read(path: &Path) -> std::io::Result<File> {
    let mut opts = options();
    #[cfg(unix)]
    {
        use nix::fcntl::OFlag;
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_NOCTTY).bits());
    }
    opts.read(true).open(path)
}

#[cfg(unix)]
fn open_dir(path: &Path) -> std::io::Result<File> {
    use nix::fcntl::OFlag;
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = options();
    opts.custom_flags(
        (OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY | OFlag::O_NONBLOCK | OFlag::O_NOCTTY).bits(),
    );
    opts.read(true).open(path)
}

#[cfg(target_os = "linux")]
fn descriptor(file: &File) -> PathBuf {
    use std::os::fd::AsRawFd;
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DotGit {
    Allow,
    Reject,
}

fn relative(rel: &str) -> Result<PathBuf, Error> {
    relative_with(rel, DotGit::Reject)
}

fn relative_read(rel: &str) -> Result<PathBuf, Error> {
    relative_with(rel, DotGit::Allow)
}

fn relative_with(rel: &str, dotgit: DotGit) -> Result<PathBuf, Error> {
    if rel.contains('\0') {
        return Err(Error::Invalid("NUL in path".into()));
    }
    let mut clean = PathBuf::new();
    for part in Path::new(rel).components() {
        match part {
            Component::CurDir => {}
            Component::Normal(name) if dotgit == DotGit::Allow || !is_dotgit_component(name) => {
                clean.push(name);
            }
            _ => return Err(Error::OutsideRoot(rel.into())),
        }
    }
    Ok(clean)
}

fn is_hfs_ignorable(ch: char) -> bool {
    matches!(
        ch,
        '\u{200c}'
            | '\u{200d}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{206a}'..='\u{206f}'
            | '\u{feff}'
    )
}

fn is_dotgit_normalized(bytes: &[u8]) -> bool {
    let mut end = bytes
        .iter()
        .position(|&byte| byte == b':')
        .unwrap_or(bytes.len());
    while end > 0 && matches!(bytes[end - 1], b' ' | b'.') {
        end -= 1;
    }
    let name = &bytes[..end];
    if name.eq_ignore_ascii_case(b".git") {
        return true;
    }
    let short = name.strip_prefix(b".").unwrap_or(name);
    short.len() > 4
        && short[..4].eq_ignore_ascii_case(b"git~")
        && short[4..].iter().all(u8::is_ascii_digit)
}

fn is_dotgit_component(name: &OsStr) -> bool {
    let Some(text) = name.to_str() else {
        return is_dotgit_normalized(name.as_encoded_bytes());
    };
    let mut filtered = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch == ':' {
            break;
        }
        if !is_hfs_ignorable(ch) {
            filtered.push(ch);
        }
    }
    is_dotgit_normalized(filtered.as_bytes())
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, Error> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl Workspace {
    pub fn open(root: &Path, mode: AccessMode) -> Result<Workspace, Error> {
        let root = root.canonicalize().map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                Error::NotFound(root.display().to_string())
            } else {
                Error::Io(e)
            }
        })?;
        if !root.is_dir() {
            return Err(Error::Invalid("workspace must be a directory".into()));
        }
        #[cfg(unix)]
        let git_dirs = {
            use std::os::unix::fs::MetadataExt;
            let mut dirs = Vec::new();
            let mut push_dir = |path: &Path| {
                if let Ok(meta) = fs::metadata(path)
                    && meta.is_dir()
                {
                    let id = (meta.dev(), meta.ino());
                    if !dirs.contains(&id) {
                        dirs.push(id);
                    }
                }
            };
            push_dir(&root.join(".git"));
            if let Ok((git_dir, common_dir)) = git::resolve_git_dirs(&root) {
                push_dir(&git_dir);
                if let Some(common) = common_dir {
                    push_dir(&common);
                }
            }
            dirs
        };
        Ok(Self {
            #[cfg(target_os = "linux")]
            directory: open_dir(&root)?,
            #[cfg(unix)]
            git_dirs,
            #[cfg(test)]
            fail_parent_sync: std::sync::atomic::AtomicBool::new(false),
            root,
            mode,
            sandbox: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn fail_next_parent_sync(&self) {
        self.fail_parent_sync.store(true, Ordering::Relaxed);
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn mode(&self) -> AccessMode {
        self.mode
    }

    pub fn set_sandbox(&mut self, policy: Option<SandboxPolicy>) {
        self.sandbox = policy;
    }

    fn confined(&self, path: &Path, rel: &str) -> Result<(), Error> {
        let resolved = path.canonicalize()?;
        if !resolved.starts_with(&self.root) {
            return Err(Error::OutsideRoot(rel.into()));
        }
        Ok(())
    }

    fn reject_git_dir(&self, meta: &fs::Metadata, rel: &str) -> Result<(), Error> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.is_dir() && self.is_git_dir_identity(meta.dev(), meta.ino()) {
                return Err(Error::OutsideRoot(rel.into()));
            }
        }
        let _ = (meta, rel);
        Ok(())
    }

    #[cfg(unix)]
    fn is_git_dir_identity(&self, dev: u64, ino: u64) -> bool {
        self.git_dirs.contains(&(dev, ino))
    }

    #[cfg(unix)]
    fn git_dir_count(&self) -> usize {
        self.git_dirs.len()
    }

    fn target(&self, rel: &str) -> Result<Target, Error> {
        self.target_with(rel, DotGit::Reject)
    }

    fn target_read(&self, rel: &str) -> Result<Target, Error> {
        self.target_with(rel, DotGit::Allow)
    }

    fn target_with(&self, rel: &str, dotgit: DotGit) -> Result<Target, Error> {
        let clean = relative_with(rel, dotgit)?;
        #[cfg(target_os = "linux")]
        let mut parent = self.directory.try_clone()?;
        #[cfg(target_os = "linux")]
        let mut path = descriptor(&parent);
        #[cfg(not(target_os = "linux"))]
        let mut path = self.root.clone();
        self.confined(&path, rel)?;
        for name in clean.parent().unwrap_or(Path::new("")).iter() {
            path.push(name);
            let m = metadata(&path)?.ok_or_else(|| Error::NotFound(rel.into()))?;
            if m.is_symlink() {
                return Err(Error::OutsideRoot(rel.into()));
            }
            if !m.is_dir() {
                return Err(Error::Invalid("parent is not a directory".into()));
            }
            if dotgit == DotGit::Reject {
                self.reject_git_dir(&m, rel)?;
            }
            #[cfg(target_os = "linux")]
            {
                let opened = open_dir(&path)?;
                if dotgit == DotGit::Reject {
                    self.reject_git_dir(&opened.metadata()?, rel)?;
                }
                parent = opened;
                path = descriptor(&parent);
            }
        }
        self.confined(&path, rel)?;
        if let Some(name) = clean.file_name() {
            path.push(name);
        }
        Ok(Target {
            path,
            #[cfg(target_os = "linux")]
            _parent: parent,
        })
    }

    fn checked_meta(
        &self,
        rel: &str,
        dotgit: DotGit,
    ) -> Result<(Target, Option<fs::Metadata>), Error> {
        let target = self.target_with(rel, dotgit)?;
        let meta = if !relative_with(rel, dotgit)?.as_os_str().is_empty() {
            let m = metadata(&target.path)?.ok_or_else(|| Error::NotFound(rel.into()))?;
            if m.is_symlink() {
                return Err(Error::OutsideRoot(rel.into()));
            }
            if dotgit == DotGit::Reject {
                self.reject_git_dir(&m, rel)?;
            }
            Some(m)
        } else {
            None
        };
        self.confined(&target.path, rel)?;
        Ok((target, meta))
    }

    fn checked(&self, rel: &str) -> Result<Target, Error> {
        self.checked_meta(rel, DotGit::Reject)
            .map(|(target, _)| target)
    }

    fn checked_regular_file(&self, rel: &str, dotgit: DotGit) -> Result<Target, Error> {
        let (target, meta) = self.checked_meta(rel, dotgit)?;
        let Some(m) = meta else {
            return Err(Error::Invalid("expected a regular file".into()));
        };
        if !m.is_file() {
            return Err(Error::Invalid("expected a regular file".into()));
        }
        Ok(target)
    }

    pub fn list_dir(&self, rel: &str) -> Result<Vec<DirEntry>, Error> {
        let (target, meta) = self.checked_meta(rel, DotGit::Allow)?;
        // A file, socket or FIFO is invalid input, not an internal I/O failure:
        // opening it with O_DIRECTORY would report ENOTDIR.
        if meta.as_ref().is_some_and(|meta| !meta.is_dir()) {
            return Err(Error::Invalid("expected a directory".into()));
        }
        let base = relative_read(rel)?;
        #[cfg(target_os = "linux")]
        let dir = if base.as_os_str().is_empty() {
            self.directory.try_clone()?
        } else {
            open_dir(&target.path)?
        };
        #[cfg(target_os = "linux")]
        let entries = fs::read_dir(descriptor(&dir))?;
        #[cfg(not(target_os = "linux"))]
        let entries = fs::read_dir(&target.path)?;
        let mut result = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            if is_dotgit_component(&name) {
                continue;
            }
            let m = entry.metadata()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if self.is_git_dir_identity(m.dev(), m.ino()) {
                    continue;
                }
            }
            let kind = if m.is_symlink() {
                EntryKind::Symlink
            } else if m.is_dir() {
                EntryKind::Dir
            } else if m.is_file() {
                EntryKind::File
            } else {
                continue;
            };
            if result.len() >= SNAPSHOT_MAX_FILES {
                return Err(Error::TooLarge {
                    path: rel.into(),
                    size: (result.len() + 1) as u64,
                });
            }
            result.push(DirEntry {
                path: base
                    .join(name)
                    .to_str()
                    .ok_or_else(|| Error::Invalid("non-UTF-8 path".into()))?
                    .into(),
                kind,
                size: m.len(),
            });
        }
        result.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(result)
    }

    fn text_with_stamp(&self, rel: &str, dotgit: DotGit) -> Result<(String, FileStamp), Error> {
        let target = self.checked_regular_file(rel, dotgit)?;
        let file = open_read(&target.path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(Error::Invalid("expected a regular file".into()));
        }
        let stamp = FileStamp::from_metadata(&meta);
        let size = meta.len();
        let too_large = |size| Error::TooLarge {
            path: rel.into(),
            size,
        };
        if size > MAX_FILE_BYTES {
            return Err(too_large(size));
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(too_large(bytes.len() as u64));
        }
        let content =
            String::from_utf8(bytes).map_err(|_| Error::Invalid("file is not UTF-8".into()))?;
        Ok((content, stamp))
    }

    fn text(&self, rel: &str) -> Result<String, Error> {
        self.text_with_stamp(rel, DotGit::Allow)
            .map(|(content, _)| content)
    }

    pub fn read_file(
        &self,
        rel: &str,
        offset_line: Option<usize>,
        limit_lines: Option<usize>,
    ) -> Result<FileSlice, Error> {
        let start_line = offset_line.unwrap_or(1);
        if start_line == 0 {
            return Err(Error::Invalid("line numbers start at 1".into()));
        }
        let limit = match limit_lines {
            Some(0) => return Err(Error::Invalid("limit_lines must be at least 1".into())),
            Some(n) => n.min(MAX_READ_LINES),
            None => MAX_READ_LINES,
        };
        let content = self.text(rel)?;
        let total_lines = content.lines().count();
        let lines: Vec<_> = content
            .lines()
            .skip(start_line - 1)
            .take(limit)
            .map(str::to_owned)
            .collect();
        Ok(FileSlice {
            path: rel.into(),
            start_line,
            truncated: (start_line - 1).saturating_add(lines.len()) < total_lines,
            lines,
            total_lines,
        })
    }

    /// Count the entire file but buffer only the requested lines. Unlike
    /// read_file, the byte cap applies to the slice rather than the source.
    pub fn read_file_slice(
        &self,
        rel: &str,
        start_line: usize,
        limit: Option<usize>,
    ) -> Result<FileSlice, Error> {
        use std::io::{BufRead, BufReader};

        if start_line == 0 || limit == Some(0) {
            return Err(Error::Invalid("offset and limit must be at least 1".into()));
        }
        let target = self.checked_regular_file(rel, DotGit::Allow)?;
        let file = open_read(&target.path)?;
        if !file.metadata()?.is_file() {
            return Err(Error::Invalid("expected a regular file".into()));
        }
        let mut reader = BufReader::new(file);
        let limit = limit.unwrap_or(MAX_READ_LINES).min(MAX_READ_LINES);
        let end = (start_line - 1).saturating_add(limit);
        let mut total_lines = 0;
        let mut bytes = Vec::new();
        loop {
            let n = if total_lines >= start_line - 1 && total_lines < end {
                let remaining = MAX_FILE_BYTES + 1 - bytes.len() as u64;
                let n = reader
                    .by_ref()
                    .take(remaining)
                    .read_until(b'\n', &mut bytes)?;
                if bytes.len() as u64 > MAX_FILE_BYTES {
                    return Err(Error::TooLarge {
                        path: rel.into(),
                        size: bytes.len() as u64,
                    });
                }
                n
            } else {
                reader.skip_until(b'\n')?
            };
            if n == 0 {
                break;
            }
            total_lines += 1;
        }
        let content =
            String::from_utf8(bytes).map_err(|_| Error::Invalid("file is not UTF-8".into()))?;
        Ok(FileSlice {
            path: rel.into(),
            start_line,
            lines: content.lines().map(str::to_owned).collect(),
            total_lines,
            truncated: end < total_lines,
        })
    }

    fn writable(&self) -> Result<(), Error> {
        if self.mode == AccessMode::ReadOnly {
            return Err(Error::ReadOnly);
        }
        Ok(())
    }

    pub fn write_file(&self, rel: &str, content: &str) -> Result<(), Error> {
        self.write_file_inner(rel, content, None, || {})
    }

    pub fn append_file(&self, rel: &str, content: &str) -> Result<(), Error> {
        self.append_file_with_hook(rel, content, || {})
    }

    fn append_file_with_hook(
        &self,
        rel: &str,
        content: &str,
        before_rename: impl FnOnce(),
    ) -> Result<(), Error> {
        self.writable()?;
        match self.text_with_stamp(rel, DotGit::Reject) {
            Ok((mut text, stamp)) => {
                text.push_str(content);
                self.write_file_inner(rel, &text, Some(stamp), before_rename)
            }
            Err(Error::NotFound(_)) => {
                self.commit_file(rel, content, None, true, before_rename, || {})
            }
            Err(err) => Err(err),
        }
    }

    fn write_file_inner(
        &self,
        rel: &str,
        content: &str,
        expected_stamp: Option<FileStamp>,
        before_rename: impl FnOnce(),
    ) -> Result<(), Error> {
        self.write_file_inner_tracked(rel, content, expected_stamp, before_rename, || {})
    }

    fn write_file_inner_tracked(
        &self,
        rel: &str,
        content: &str,
        expected_stamp: Option<FileStamp>,
        before_rename: impl FnOnce(),
        on_commit: impl FnOnce(),
    ) -> Result<(), Error> {
        self.commit_file(
            rel,
            content,
            expected_stamp,
            false,
            before_rename,
            on_commit,
        )
    }

    fn commit_file(
        &self,
        rel: &str,
        content: &str,
        expected_stamp: Option<FileStamp>,
        create_only: bool,
        before_rename: impl FnOnce(),
        on_commit: impl FnOnce(),
    ) -> Result<(), Error> {
        self.writable()?;
        if relative(rel)?.file_name().is_none() {
            return Err(Error::Invalid("expected a file path".into()));
        }
        if content.len() as u64 > MAX_FILE_BYTES {
            return Err(Error::TooLarge {
                path: rel.into(),
                size: content.len() as u64,
            });
        }
        let target = self.target(rel)?;
        let path = &target.path;
        let permissions = match metadata(path)? {
            Some(m) if m.is_symlink() => return Err(Error::OutsideRoot(rel.into())),
            Some(m) if m.is_file() => {
                self.confined(path, rel)?;
                if let Some(expected) = expected_stamp
                    && FileStamp::from_metadata(&m) != expected
                {
                    return Err(Error::Invalid("file changed while replacing; retry".into()));
                }
                Some(m.permissions())
            }
            Some(_) => return Err(Error::Invalid("expected a regular file".into())),
            None => {
                if expected_stamp.is_some() {
                    return Err(Error::Invalid("file changed while replacing; retry".into()));
                }
                None
            }
        };
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (temp, mut file) = loop {
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let temp =
                path.with_file_name(format!(".scv-call-{}-{serial}.tmp", std::process::id()));
            if temp == *path {
                continue;
            }
            let mut opts = options();
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                // Existing files keep their permissions via set_permissions below;
                // new files use 0o644 & !umask (applied by the kernel).
                opts.mode(if permissions.is_some() { 0o600 } else { 0o644 });
            }
            match opts.write(true).create_new(true).open(&temp) {
                Ok(file) => break (temp, file),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        };
        let result = (|| -> Result<(), Error> {
            file.write_all(content.as_bytes())?;
            if let Some(p) = permissions {
                file.set_permissions(p)?;
            }
            file.sync_all()?;
            drop(file);
            before_rename();
            if let Some(expected) = expected_stamp {
                let current = match metadata(path)? {
                    Some(m) if m.is_file() => m,
                    _ => return Err(Error::Invalid("file changed while replacing; retry".into())),
                };
                if FileStamp::from_metadata(&current) != expected {
                    return Err(Error::Invalid("file changed while replacing; retry".into()));
                }
            }
            if create_only {
                // Publish without overwriting a file created since the missing read.
                fs::hard_link(&temp, path).map_err(|err| {
                    if err.kind() == ErrorKind::AlreadyExists {
                        Error::Invalid("file already exists; retry".into())
                    } else {
                        Error::Io(err)
                    }
                })?;
                fs::remove_file(&temp)?;
            } else {
                fs::rename(&temp, path)?;
            }
            on_commit();
            self.sync_parent_after_commit(&target, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    fn sync_parent_after_commit(&self, target: &Target, path: &Path) -> Result<(), Error> {
        #[cfg(test)]
        if self.fail_parent_sync.swap(false, Ordering::Relaxed) {
            return Err(Error::Io(std::io::Error::other(
                "injected parent sync failure",
            )));
        }
        #[cfg(target_os = "linux")]
        {
            let _ = path;
            target._parent.sync_all()?;
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        if let Some(parent) = path.parent() {
            open_dir(parent)?.sync_all()?;
        }
        #[cfg(not(unix))]
        let _ = (target, path);
        Ok(())
    }

    pub fn replace_in_file(&self, rel: &str, old: &str, new: &str) -> Result<(), Error> {
        self.replace_in_file_with_hook(rel, old, new, || {})
    }

    fn replace_in_file_with_hook(
        &self,
        rel: &str,
        old: &str,
        new: &str,
        before_rename: impl FnOnce(),
    ) -> Result<(), Error> {
        self.writable()?;
        if old.is_empty() {
            return Err(Error::Invalid("empty match".into()));
        }
        let (mut text, stamp) = self.text_with_stamp(rel, DotGit::Reject)?;
        let invalid = || Error::Invalid("expected exactly one match".into());
        let start = text.find(old).ok_or_else(invalid)?;
        if text[start + old.chars().next().unwrap().len_utf8()..].contains(old) {
            return Err(invalid());
        }
        text.replace_range(start..start + old.len(), new);
        self.write_file_inner(rel, &text, Some(stamp), before_rename)
    }
}
