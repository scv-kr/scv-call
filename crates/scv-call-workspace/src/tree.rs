use super::{Error, SNAPSHOT_MAX_BYTES, SNAPSHOT_MAX_FILES, TreeEntry, TreeSnapshot, Workspace};

fn relative_path(rel: &std::path::Path) -> Result<String, Error> {
    let text = rel
        .to_str()
        .ok_or_else(|| Error::Invalid("non-UTF-8 path".into()))?;
    Ok(text.replace(std::path::MAIN_SEPARATOR, "/"))
}

fn push_entry(entries: &mut Vec<TreeEntry>, limit: usize, entry: TreeEntry) -> Result<(), Error> {
    if entries.len() >= limit {
        return Err(Error::SnapshotTooLarge(format!(
            "more than {limit} entries"
        )));
    }
    entries.push(entry);
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Error, TreeEntry, Workspace, push_entry, relative_path};
    use crate::is_dotgit_component;
    use nix::{
        dir::Dir,
        errno::Errno,
        fcntl::{AtFlags, OFlag, openat, readlinkat},
        sys::stat::{Mode, SFlag, fstat, fstatat},
    };
    use sha2::{Digest, Sha256};
    use std::{
        ffi::{OsStr, OsString},
        fs::File,
        io::Read,
        os::{
            fd::AsFd,
            unix::{ffi::OsStrExt, fs::PermissionsExt},
        },
        path::PathBuf,
    };

    struct Frame {
        relative: PathBuf,
        dir: Dir,
        pending: Vec<OsString>,
    }

    fn nix_io(err: Errno) -> Error {
        Error::Io(std::io::Error::from_raw_os_error(err as i32))
    }

    fn charge_bytes(total_bytes: &mut u64, amount: u64, max_bytes: u64) -> Result<(), Error> {
        let projected = total_bytes
            .checked_add(amount)
            .ok_or_else(|| Error::SnapshotTooLarge("total size overflow".into()))?;
        if projected > max_bytes {
            return Err(Error::SnapshotTooLarge(format!(
                "{projected} bytes exceeds {max_bytes} bytes"
            )));
        }
        *total_bytes = projected;
        Ok(())
    }

    fn read_names(dir: &mut Dir, max_entries: usize, limit: usize) -> Result<Vec<OsString>, Error> {
        let mut names = Vec::new();
        for entry in dir.iter() {
            let entry = entry.map_err(nix_io)?;
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            let name = OsStr::from_bytes(bytes).to_os_string();
            if is_dotgit_component(&name) {
                continue;
            }
            if names.len() >= max_entries {
                return Err(Error::SnapshotTooLarge(format!(
                    "more than {limit} entries"
                )));
            }
            names.push(name);
        }
        Ok(names)
    }

    pub(super) fn special_kind(file_type: SFlag) -> &'static str {
        match file_type & SFlag::S_IFMT {
            SFlag::S_IFIFO => "fifo",
            SFlag::S_IFSOCK => "socket",
            SFlag::S_IFCHR => "char",
            SFlag::S_IFBLK => "block",
            _ => "unknown",
        }
    }

    pub(super) fn tree_snapshot_with_limits(
        workspace: &Workspace,
        limit: usize,
        max_bytes: u64,
    ) -> Result<super::TreeSnapshot, Error> {
        tree_snapshot_observed(workspace, limit, max_bytes, &mut |_| {})
    }

    pub(super) fn tree_snapshot_observed(
        workspace: &Workspace,
        limit: usize,
        max_bytes: u64,
        on_buffer: &mut impl FnMut(usize),
    ) -> Result<super::TreeSnapshot, Error> {
        let root_fd = openat(
            workspace.directory.as_fd(),
            ".",
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(nix_io)?;
        let mut root_dir = Dir::from_fd(root_fd).map_err(nix_io)?;
        let git_slack = workspace.git_dir_count();
        let root_pending = read_names(&mut root_dir, limit.saturating_add(git_slack), limit)?;
        let mut buffered = root_pending.len();
        on_buffer(buffered);
        let mut stack = vec![Frame {
            relative: PathBuf::new(),
            dir: root_dir,
            pending: root_pending,
        }];
        let mut entries = Vec::new();
        let mut total_bytes = 0u64;

        while let Some(frame) = stack.last_mut() {
            let Some(name) = frame.pending.pop() else {
                stack.pop();
                continue;
            };
            buffered -= 1;
            if is_dotgit_component(&name) {
                continue;
            }
            let relative = frame.relative.join(&name);
            let path = relative_path(&relative)?;
            let stat = fstatat(
                frame.dir.as_fd(),
                name.as_os_str(),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            )
            .map_err(nix_io)?;
            let file_type = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
            if workspace.is_git_dir_identity(stat.st_dev as u64, stat.st_ino as u64) {
                continue;
            }
            match file_type {
                SFlag::S_IFLNK => {
                    let target = readlinkat(frame.dir.as_fd(), name.as_os_str()).map_err(nix_io)?;
                    let target = target
                        .to_str()
                        .ok_or_else(|| Error::Invalid("non-UTF-8 symlink target".into()))?
                        .to_owned();
                    let meta_bytes = (path.len() as u64).saturating_add(target.len() as u64);
                    charge_bytes(&mut total_bytes, meta_bytes, max_bytes)?;
                    push_entry(&mut entries, limit, TreeEntry::Symlink { path, target })?;
                }
                SFlag::S_IFDIR => {
                    let child_fd = openat(
                        frame.dir.as_fd(),
                        name.as_os_str(),
                        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
                        Mode::empty(),
                    )
                    .map_err(nix_io)?;
                    let child_stat = fstat(child_fd.as_fd()).map_err(nix_io)?;
                    if workspace
                        .is_git_dir_identity(child_stat.st_dev as u64, child_stat.st_ino as u64)
                    {
                        continue;
                    }
                    let executable = child_stat.st_mode & 0o111 != 0;
                    charge_bytes(&mut total_bytes, path.len() as u64, max_bytes)?;
                    push_entry(&mut entries, limit, TreeEntry::Dir { path, executable })?;
                    let mut child_dir = Dir::from_fd(child_fd).map_err(nix_io)?;
                    let remaining = limit
                        .saturating_add(git_slack)
                        .saturating_sub(entries.len())
                        .saturating_sub(buffered);
                    let pending = read_names(&mut child_dir, remaining, limit)?;
                    buffered = buffered.saturating_add(pending.len());
                    on_buffer(buffered);
                    let child = Frame {
                        relative,
                        dir: child_dir,
                        pending,
                    };
                    stack.push(child);
                }
                SFlag::S_IFREG => {
                    let fd = openat(
                        frame.dir.as_fd(),
                        name.as_os_str(),
                        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
                        Mode::empty(),
                    )
                    .map_err(nix_io)?;
                    let mut file = File::from(fd);
                    let metadata = file.metadata()?;
                    if !metadata.is_file() {
                        return Err(Error::Invalid("entry changed during snapshot".into()));
                    }
                    charge_bytes(&mut total_bytes, path.len() as u64, max_bytes)?;
                    let executable = metadata.permissions().mode() & 0o111 != 0;
                    let size = metadata.len();
                    let projected = total_bytes
                        .checked_add(size)
                        .ok_or_else(|| Error::SnapshotTooLarge("total size overflow".into()))?;
                    if projected > max_bytes {
                        return Err(Error::SnapshotTooLarge(format!(
                            "{projected} bytes exceeds {max_bytes} bytes"
                        )));
                    }
                    let remaining = max_bytes - total_bytes;
                    let mut hasher = Sha256::new();
                    let mut read_total = 0u64;
                    let mut buffer = [0u8; 64 * 1024];
                    loop {
                        let count = file.read(&mut buffer)?;
                        if count == 0 {
                            break;
                        }
                        read_total = read_total.saturating_add(count as u64);
                        if read_total > remaining {
                            return Err(Error::SnapshotTooLarge(format!(
                                "file {path} exceeds {max_bytes} bytes snapshot limit"
                            )));
                        }
                        hasher.update(&buffer[..count]);
                    }
                    total_bytes = total_bytes.saturating_add(read_total);
                    push_entry(
                        &mut entries,
                        limit,
                        TreeEntry::File {
                            path,
                            size: read_total,
                            sha256: format!("{:x}", hasher.finalize()),
                            executable,
                        },
                    )?;
                }
                other => {
                    charge_bytes(&mut total_bytes, path.len() as u64, max_bytes)?;
                    push_entry(
                        &mut entries,
                        limit,
                        TreeEntry::Special {
                            path,
                            file_type: special_kind(other).to_string(),
                        },
                    )?;
                }
            }
        }
        entries.sort_by(|left, right| left.path().cmp(right.path()));
        Ok(super::TreeSnapshot {
            head: None,
            status: String::new(),
            dirty_hashes: Vec::new(),
            tree: Some(entries),
        })
    }

    #[cfg(test)]
    mod tests;
}

#[cfg(target_os = "linux")]
impl Workspace {
    pub(crate) fn tree_snapshot(&self) -> Result<TreeSnapshot, Error> {
        linux::tree_snapshot_with_limits(self, SNAPSHOT_MAX_FILES, SNAPSHOT_MAX_BYTES)
    }

    #[cfg(test)]
    pub(crate) fn tree_snapshot_with_limit(&self, limit: usize) -> Result<TreeSnapshot, Error> {
        linux::tree_snapshot_with_limits(self, limit, SNAPSHOT_MAX_BYTES)
    }

    #[cfg(test)]
    pub(crate) fn tree_snapshot_with_limits(
        &self,
        limit: usize,
        max_bytes: u64,
    ) -> Result<TreeSnapshot, Error> {
        linux::tree_snapshot_with_limits(self, limit, max_bytes)
    }

    #[cfg(test)]
    pub(crate) fn tree_snapshot_peak_buffered(
        &self,
        limit: usize,
    ) -> (Result<TreeSnapshot, Error>, usize) {
        let mut peak = 0usize;
        let result = linux::tree_snapshot_observed(self, limit, SNAPSHOT_MAX_BYTES, &mut |cur| {
            peak = peak.max(cur);
        });
        (result, peak)
    }
}

#[cfg(not(target_os = "linux"))]
impl Workspace {
    pub(crate) fn tree_snapshot(&self) -> Result<TreeSnapshot, Error> {
        Err(Error::Invalid(
            "fd-based tree snapshot is not supported on this platform".into(),
        ))
    }
}
