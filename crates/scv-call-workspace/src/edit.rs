use super::{
    DotGit, Error, FileStamp, MAX_FILE_BYTES, Workspace, metadata, open_read, relative_with,
};
#[cfg(target_os = "linux")]
use super::{descriptor, open_dir};
use std::{
    collections::HashSet,
    fs,
    io::ErrorKind,
    path::{Component, PathBuf},
};

pub const MAX_EDIT_FILE_EDITS: usize = 100;
pub const MAX_PATCH_BYTES: usize = 1024 * 1024;
/// Cap on the aggregate original + result text retained for one patch, so a
/// small patch touching many near-`MAX_FILE_BYTES` files cannot retain an
/// unbounded amount of prepared content.
pub const MAX_PATCH_PREPARED_BYTES: usize = 32 * 1024 * 1024;

impl Workspace {
    pub fn edit_file(&self, rel: &str, edits: &[(String, String)]) -> Result<(), Error> {
        self.edit_file_with_hook(rel, edits, || {})
    }

    fn edit_file_with_hook(
        &self,
        rel: &str,
        edits: &[(String, String)],
        before_rename: impl FnOnce(),
    ) -> Result<(), Error> {
        self.writable()?;
        if edits.is_empty() || edits.len() > MAX_EDIT_FILE_EDITS {
            return Err(Error::Invalid(format!(
                "edit_file requires between 1 and {MAX_EDIT_FILE_EDITS} edits"
            )));
        }
        let (original, stamp) = self.text_with_stamp(rel, DotGit::Reject)?;
        let mut ranges = Vec::with_capacity(edits.len());
        for (index, (old, _new)) in edits.iter().enumerate() {
            if old.is_empty() {
                return Err(edit_error(index, "empty match"));
            }
            let Some(start) = original.find(old.as_str()) else {
                return Err(edit_error(index, "old text not found"));
            };
            let first = old.chars().next().map(char::len_utf8).unwrap_or(0);
            if original[start + first..].contains(old.as_str()) {
                return Err(edit_error(index, "old text occurs more than once"));
            }
            ranges.push((start, start + old.len(), index));
        }
        ranges.sort_by_key(|&(start, _, _)| start);
        for pair in ranges.windows(2) {
            let (_, previous_end, previous_index) = pair[0];
            let (start, _, index) = pair[1];
            if start < previous_end {
                return Err(edit_error(
                    index,
                    &format!("overlaps edit {previous_index}"),
                ));
            }
        }
        let mut final_len = original.len();
        for &(start, end, index) in &ranges {
            final_len = final_len
                .checked_sub(end - start)
                .and_then(|len| len.checked_add(edits[index].1.len()))
                .ok_or_else(|| Error::TooLarge {
                    path: rel.into(),
                    size: u64::MAX,
                })?;
        }
        if final_len as u64 > MAX_FILE_BYTES {
            return Err(Error::TooLarge {
                path: rel.into(),
                size: final_len as u64,
            });
        }
        let mut content = String::with_capacity(final_len);
        let mut cursor = 0usize;
        for (start, end, index) in ranges {
            content.push_str(&original[cursor..start]);
            content.push_str(&edits[index].1);
            cursor = end;
        }
        content.push_str(&original[cursor..]);
        self.write_file_inner(rel, &content, Some(stamp), before_rename)
    }

    pub fn apply_patch(&self, patch: &str) -> Result<Vec<String>, Error> {
        self.apply_patch_with_limits(patch, MAX_PATCH_PREPARED_BYTES)
    }

    pub(crate) fn apply_patch_with_limits(
        &self,
        patch: &str,
        max_prepared_bytes: usize,
    ) -> Result<Vec<String>, Error> {
        self.writable()?;
        if patch.len() > MAX_PATCH_BYTES {
            return Err(Error::TooLarge {
                path: "patch".into(),
                size: patch.len() as u64,
            });
        }
        let patches = parse_patch(patch)?;
        let prepared = self.prepare_patches(patches, max_prepared_bytes)?;
        self.write_prepared(&prepared)
    }

    fn prepare_patches(
        &self,
        patches: Vec<FilePatch>,
        max_prepared_bytes: usize,
    ) -> Result<Vec<PreparedFile>, Error> {
        if patches.is_empty() {
            return Err(Error::Invalid("patch does not touch any files".into()));
        }
        let mut prepared = Vec::with_capacity(patches.len());
        let mut seen = HashSet::new();
        let mut prepared_bytes = 0usize;
        for patch in patches {
            let path = match (&patch.old_path, &patch.new_path) {
                (Some(old), Some(new)) if old == new => old.clone(),
                (Some(old), None) => old.clone(),
                (None, Some(new)) => new.clone(),
                (Some(_), Some(_)) => return Err(rename_or_copy_error()),
                (None, None) => {
                    return Err(Error::Invalid(
                        "patch has /dev/null on both file headers".into(),
                    ));
                }
            };
            if path.is_empty() {
                return Err(Error::Invalid("empty path in patch".into()));
            }
            // Normalize `./a.txt`, `a//b.txt` and `a/./b.txt` so aliases of
            // one file cannot bypass the duplicate check.
            let clean = relative_with(&path, DotGit::Reject)?;
            if !seen.insert(clean.clone()) {
                return Err(Error::Invalid(format!("duplicate path in patch: {path}")));
            }
            let path = clean
                .to_str()
                .ok_or_else(|| Error::Invalid("non-UTF-8 path in patch".into()))?
                .to_string();
            match (patch.old_path, patch.new_path) {
                (None, Some(_)) => {
                    match self.checked(&path) {
                        Ok(_) => {
                            return Err(Error::Invalid(format!("file already exists: {path}")));
                        }
                        Err(Error::NotFound(_)) => {}
                        Err(err) => return Err(err),
                    }
                    let parents = self.prepare_parent_dirs(&path)?;
                    let content = apply_hunks(&path, "", &patch.hunks)?;
                    check_result_size(&path, &content)?;
                    charge_prepared(&mut prepared_bytes, content.len(), max_prepared_bytes)?;
                    prepared.push(PreparedFile {
                        path,
                        action: PreparedAction::Create { content, parents },
                    });
                }
                (Some(_), Some(_)) => {
                    if patch.hunks.is_empty() {
                        return Err(Error::Invalid(format!("patch has no hunks for {path}")));
                    }
                    let (original, stamp) = self.text_with_stamp(&path, DotGit::Reject)?;
                    let content = apply_hunks(&path, &original, &patch.hunks)?;
                    check_result_size(&path, &content)?;
                    charge_prepared(
                        &mut prepared_bytes,
                        original.len().saturating_add(content.len()),
                        max_prepared_bytes,
                    )?;
                    prepared.push(PreparedFile {
                        path,
                        action: PreparedAction::Update {
                            original,
                            stamp,
                            content,
                        },
                    });
                }
                (Some(_), None) => {
                    let (original, stamp) = self.text_with_stamp(&path, DotGit::Reject)?;
                    let result = apply_hunks(&path, &original, &patch.hunks)?;
                    if !result.is_empty() {
                        return Err(Error::Invalid(format!(
                            "deletion patch does not remove all content of {path}"
                        )));
                    }
                    let target = self.checked_regular_file(&path, DotGit::Reject)?;
                    let meta =
                        metadata(&target.path)?.ok_or_else(|| Error::NotFound(path.clone()))?;
                    if !meta.is_file() {
                        return Err(Error::Invalid("expected a regular file".into()));
                    }
                    charge_prepared(&mut prepared_bytes, original.len(), max_prepared_bytes)?;
                    prepared.push(PreparedFile {
                        path,
                        action: PreparedAction::Delete {
                            original,
                            permissions: meta.permissions(),
                            stamp,
                        },
                    });
                }
                (None, None) => unreachable!(),
            }
        }
        Ok(prepared)
    }

    fn write_prepared(&self, prepared: &[PreparedFile]) -> Result<Vec<String>, Error> {
        let mut applied = Vec::new();
        let mut created_dirs = Vec::new();
        for (index, file) in prepared.iter().enumerate() {
            let mut committed = false;
            let result = match &file.action {
                PreparedAction::Create { content, parents } => {
                    match self.create_parent_dirs(parents, &mut created_dirs) {
                        Ok(()) => match self.checked(&file.path) {
                            Ok(_) => Err(Error::Invalid(format!(
                                "file already exists: {}",
                                file.path
                            ))),
                            // Create-only publish: a file created by someone
                            // else after the existence check is not clobbered.
                            Err(Error::NotFound(_)) => self.commit_file(
                                &file.path,
                                content,
                                None,
                                true,
                                || {},
                                || committed = true,
                            ),
                            Err(err) => Err(err),
                        },
                        Err(err) => Err(err),
                    }
                }
                PreparedAction::Update { stamp, content, .. } => self.write_file_inner_tracked(
                    &file.path,
                    content,
                    Some(*stamp),
                    || {},
                    || committed = true,
                ),
                PreparedAction::Delete { stamp, .. } => {
                    self.remove_file_with_stamp_tracked(&file.path, *stamp, || committed = true)
                }
            };
            if committed {
                applied.push(index);
            }
            if let Err(err) = result {
                let mut rollback_errors = self.rollback_prepared(prepared, &applied);
                rollback_errors.extend(self.remove_created_dirs(&created_dirs));
                if rollback_errors.is_empty() {
                    return Err(err);
                }
                return Err(Error::Invalid(format!(
                    "{err}; rollback failed: {}",
                    rollback_errors.join("; ")
                )));
            }
        }
        Ok(prepared.iter().map(|file| file.path.clone()).collect())
    }

    fn rollback_prepared(&self, prepared: &[PreparedFile], applied: &[usize]) -> Vec<String> {
        let mut errors = Vec::new();
        for &index in applied.iter().rev() {
            let file = &prepared[index];
            let result = match &file.action {
                PreparedAction::Create { content, .. } => {
                    self.rollback_created(&file.path, content)
                }
                PreparedAction::Update {
                    original, content, ..
                } => self.rollback_updated(&file.path, original, content),
                PreparedAction::Delete {
                    original,
                    permissions,
                    ..
                } => self.rollback_deleted(&file.path, original, permissions),
            };
            if let Err(err) = result {
                errors.push(format!("{}: {err}", file.path));
            }
        }
        errors
    }

    fn rollback_created(&self, path: &str, created: &str) -> Result<(), Error> {
        match self.text_with_stamp(path, DotGit::Reject) {
            Ok((current, stamp)) => {
                if current != created {
                    return Err(Error::Invalid("file changed after write".into()));
                }
                self.remove_file_with_stamp(path, stamp)
            }
            Err(Error::NotFound(_)) => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn rollback_updated(&self, path: &str, original: &str, written: &str) -> Result<(), Error> {
        // Like rollback_created, refuse to clobber an edit made after our
        // write but before a later file in the patch failed.
        let (current, stamp) = self.text_with_stamp(path, DotGit::Reject)?;
        if current != written {
            return Err(Error::Invalid("file changed after write".into()));
        }
        self.write_file_inner(path, original, Some(stamp), || {})
    }

    fn rollback_deleted(
        &self,
        path: &str,
        original: &str,
        permissions: &fs::Permissions,
    ) -> Result<(), Error> {
        match self.checked(path) {
            Ok(_) => return Err(Error::Invalid("path already exists".into())),
            Err(Error::NotFound(_)) => {}
            Err(err) => return Err(err),
        }
        self.commit_file(path, original, None, true, || {}, || {})?;
        let target = self.checked_regular_file(path, DotGit::Reject)?;
        open_read(&target.path)?.set_permissions(permissions.clone())?;
        Ok(())
    }

    fn prepare_parent_dirs(&self, rel: &str) -> Result<Vec<String>, Error> {
        let clean = relative_with(rel, DotGit::Reject)?;
        let Some(parent) = clean.parent() else {
            return Ok(Vec::new());
        };
        let mut current = self.root.clone();
        let mut relative_dir = PathBuf::new();
        let mut missing = Vec::new();
        let mut parent_missing = false;
        for component in parent.components() {
            let Component::Normal(name) = component else {
                return Err(Error::OutsideRoot(rel.into()));
            };
            current.push(name);
            relative_dir.push(name);
            let relative_name = relative_dir
                .to_str()
                .ok_or_else(|| Error::Invalid("non-UTF-8 path".into()))?
                .to_string();
            if parent_missing {
                missing.push(relative_name);
                continue;
            }
            let Some(meta) = metadata(&current)? else {
                parent_missing = true;
                missing.push(relative_name);
                continue;
            };
            if meta.is_symlink() {
                return Err(Error::OutsideRoot(rel.into()));
            }
            if !meta.is_dir() {
                return Err(Error::Invalid("parent is not a directory".into()));
            }
            self.reject_git_dir(&meta, rel)?;
            self.confined(&current, rel)?;
        }
        Ok(missing)
    }

    pub(super) fn create_parent_dirs(
        &self,
        parents: &[String],
        created: &mut Vec<String>,
    ) -> Result<(), Error> {
        #[cfg(target_os = "linux")]
        {
            // Walk from the workspace root descriptor so a parent swapped
            // for a symlink after prepare cannot redirect creation outside.
            let Some(deepest) = parents.last() else {
                return Ok(());
            };
            let clean = relative_with(deepest, DotGit::Reject)?;
            let mut parent = self.directory.try_clone()?;
            let mut relative_dir = PathBuf::new();
            for component in clean.components() {
                let Component::Normal(name) = component else {
                    return Err(Error::OutsideRoot(deepest.clone()));
                };
                relative_dir.push(name);
                let rel = relative_dir
                    .to_str()
                    .ok_or_else(|| Error::Invalid("non-UTF-8 path".into()))?
                    .to_string();
                let path = descriptor(&parent).join(name);
                match fs::create_dir(&path) {
                    Ok(()) => {
                        if !created.contains(&rel) {
                            created.push(rel.clone());
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err.into()),
                }
                let meta = metadata(&path)?
                    .ok_or_else(|| Error::Invalid("parent disappeared while creating".into()))?;
                if meta.is_symlink() {
                    return Err(Error::OutsideRoot(rel));
                }
                if !meta.is_dir() {
                    return Err(Error::Invalid("parent is not a directory".into()));
                }
                self.reject_git_dir(&meta, &rel)?;
                let opened = open_dir(&path)?;
                self.reject_git_dir(&opened.metadata()?, &rel)?;
                parent = opened;
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            for rel in parents {
                let clean = relative_with(rel, DotGit::Reject)?;
                let path = self.root.join(clean);
                match fs::create_dir(&path) {
                    Ok(()) => created.push(rel.clone()),
                    Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                        let meta = metadata(&path)?.ok_or_else(|| {
                            Error::Invalid("parent disappeared while creating".into())
                        })?;
                        if meta.is_symlink() {
                            return Err(Error::OutsideRoot(rel.clone()));
                        }
                        if !meta.is_dir() {
                            return Err(Error::Invalid("parent is not a directory".into()));
                        }
                        self.reject_git_dir(&meta, rel)?;
                        self.confined(&path, rel)?;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            Ok(())
        }
    }

    fn remove_created_dirs(&self, created: &[String]) -> Vec<String> {
        let mut errors = Vec::new();
        for rel in created.iter().rev() {
            let Ok(clean) = relative_with(rel, DotGit::Reject) else {
                continue;
            };
            #[cfg(target_os = "linux")]
            let result = (|| -> Result<(), Error> {
                // Resolve the parent chain by descriptor (O_NOFOLLOW) so a
                // swapped symlink parent cannot redirect removal outside.
                let mut parent = self.directory.try_clone()?;
                let mut components = clean.components().peekable();
                let mut name = None;
                while let Some(component) = components.next() {
                    let Component::Normal(part) = component else {
                        return Err(Error::OutsideRoot(rel.clone()));
                    };
                    if components.peek().is_none() {
                        name = Some(part.to_os_string());
                    } else {
                        let path = descriptor(&parent).join(part);
                        let meta = metadata(&path)?.ok_or_else(|| Error::NotFound(rel.clone()))?;
                        if meta.is_symlink() {
                            return Err(Error::OutsideRoot(rel.clone()));
                        }
                        parent = open_dir(&path)?;
                    }
                }
                let Some(name) = name else {
                    return Ok(());
                };
                fs::remove_dir(descriptor(&parent).join(name))?;
                Ok(())
            })();
            #[cfg(not(target_os = "linux"))]
            let result = fs::remove_dir(self.root.join(&clean)).map_err(Error::from);
            match result {
                Ok(()) => {}
                Err(Error::Io(err))
                    if matches!(
                        err.kind(),
                        ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(Error::NotFound(_)) => {}
                Err(err) => errors.push(format!("{rel}: {err}")),
            }
        }
        errors
    }

    fn remove_file_with_stamp(&self, rel: &str, expected: FileStamp) -> Result<(), Error> {
        self.remove_file_with_stamp_tracked(rel, expected, || {})
    }

    fn remove_file_with_stamp_tracked(
        &self,
        rel: &str,
        expected: FileStamp,
        on_remove: impl FnOnce(),
    ) -> Result<(), Error> {
        let target = self.checked_regular_file(rel, DotGit::Reject)?;
        let meta = metadata(&target.path)?.ok_or_else(|| Error::NotFound(rel.into()))?;
        if meta.is_symlink() || !meta.is_file() || FileStamp::from_metadata(&meta) != expected {
            return Err(Error::Invalid(format!(
                "file changed while deleting: {rel}; retry"
            )));
        }
        fs::remove_file(&target.path)?;
        on_remove();
        self.sync_parent_after_commit(&target, &target.path)?;
        Ok(())
    }
}

fn edit_error(index: usize, reason: &str) -> Error {
    Error::Invalid(format!("edit {index}: {reason}"))
}

fn charge_prepared(total: &mut usize, bytes: usize, limit: usize) -> Result<(), Error> {
    *total = total.saturating_add(bytes);
    if *total > limit {
        return Err(Error::TooLarge {
            path: "patch".into(),
            size: *total as u64,
        });
    }
    Ok(())
}

fn check_result_size(path: &str, content: &str) -> Result<(), Error> {
    if content.len() as u64 > MAX_FILE_BYTES {
        return Err(Error::TooLarge {
            path: path.into(),
            size: content.len() as u64,
        });
    }
    Ok(())
}

fn rename_or_copy_error() -> Error {
    Error::Invalid("rename or copy patches are not supported".into())
}

struct PreparedFile {
    path: String,
    action: PreparedAction,
}

enum PreparedAction {
    Create {
        content: String,
        parents: Vec<String>,
    },
    Update {
        original: String,
        stamp: FileStamp,
        content: String,
    },
    Delete {
        original: String,
        permissions: fs::Permissions,
        stamp: FileStamp,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TextLine {
    text: String,
    newline: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HunkKind {
    Context,
    Remove,
    Add,
}

#[derive(Clone, Debug)]
struct HunkLine {
    kind: HunkKind,
    text: String,
    no_newline: bool,
}

#[derive(Clone, Debug)]
struct Hunk {
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
    lines: Vec<HunkLine>,
}

impl Hunk {
    fn old_lines(&self) -> Vec<TextLine> {
        self.lines
            .iter()
            .filter_map(|line| match line.kind {
                HunkKind::Context | HunkKind::Remove => Some(TextLine {
                    text: line.text.clone(),
                    newline: !line.no_newline,
                }),
                HunkKind::Add => None,
            })
            .collect()
    }

    fn new_lines(&self) -> Vec<TextLine> {
        self.lines
            .iter()
            .filter_map(|line| match line.kind {
                HunkKind::Context | HunkKind::Add => Some(TextLine {
                    text: line.text.clone(),
                    newline: !line.no_newline,
                }),
                HunkKind::Remove => None,
            })
            .collect()
    }
}

#[derive(Debug)]
struct FilePatch {
    old_path: Option<String>,
    new_path: Option<String>,
    hunks: Vec<Hunk>,
}

enum HeaderPath {
    File(String),
    Null,
}

#[derive(Default)]
struct FileBuilder {
    saw_diff_git: bool,
    diff_old: Option<String>,
    diff_new: Option<String>,
    old: Option<HeaderPath>,
    new: Option<HeaderPath>,
    new_file_mode: bool,
    deleted_file_mode: bool,
    hunks: Vec<Hunk>,
}

fn parse_patch(patch: &str) -> Result<Vec<FilePatch>, Error> {
    let lines = split_patch_lines(patch);
    let mut files = Vec::new();
    let mut current: Option<FileBuilder> = None;
    let mut index = 0usize;
    while index < lines.len() {
        let raw = lines[index];
        let structural = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = structural.strip_prefix("diff --git ") {
            if let Some(builder) = current.take() {
                files.push(finish_file(builder)?);
            }
            let (old, new) = parse_git_diff_header(rest)?;
            current = Some(FileBuilder {
                saw_diff_git: true,
                diff_old: Some(old),
                diff_new: Some(new),
                ..FileBuilder::default()
            });
            index += 1;
            continue;
        }
        if let Some(rest) = structural.strip_prefix("--- ") {
            if current
                .as_ref()
                .is_some_and(|builder| builder.old.is_some())
            {
                let builder = current.take().expect("checked above");
                files.push(finish_file(builder)?);
            }
            let builder = current.get_or_insert_with(FileBuilder::default);
            if builder.new.is_some() {
                return Err(Error::Invalid("malformed patch: --- after +++".into()));
            }
            builder.old = Some(parse_file_header_path(rest)?);
            index += 1;
            continue;
        }
        if let Some(rest) = structural.strip_prefix("+++ ") {
            let Some(builder) = current.as_mut() else {
                return Err(Error::Invalid("malformed patch: +++ without ---".into()));
            };
            if builder.old.is_none() {
                return Err(Error::Invalid("malformed patch: +++ before ---".into()));
            }
            if builder.new.is_some() {
                return Err(Error::Invalid("malformed patch: duplicate +++".into()));
            }
            builder.new = Some(parse_file_header_path(rest)?);
            index += 1;
            continue;
        }
        if structural.starts_with("@@") {
            let Some(builder) = current.as_mut() else {
                return Err(Error::Invalid(
                    "malformed patch: hunk without file headers".into(),
                ));
            };
            if builder.old.is_none() || builder.new.is_none() {
                return Err(Error::Invalid(
                    "malformed patch: hunk without file headers".into(),
                ));
            }
            let (hunk, next) = parse_hunk(&lines, index, structural)?;
            builder.hunks.push(hunk);
            index = next;
            continue;
        }
        if structural.starts_with("rename ")
            || structural.starts_with("copy ")
            || structural.starts_with("similarity index ")
            || structural.starts_with("dissimilarity index ")
        {
            return Err(rename_or_copy_error());
        }
        if structural.starts_with("Binary files ") || structural == "GIT binary patch" {
            return Err(Error::Invalid("binary patches are not supported".into()));
        }
        if structural.starts_with("old mode ") || structural.starts_with("new mode ") {
            return Err(Error::Invalid("mode changes are not supported".into()));
        }
        if let Some(mode) = structural.strip_prefix("new file mode ") {
            // Only plain files can be created; silently dropping 100755 or
            // 120000 would create the wrong kind of file.
            if mode.trim() != "100644" {
                return Err(Error::Invalid(format!(
                    "unsupported new file mode {}: only 100644 is supported",
                    mode.trim()
                )));
            }
            let Some(builder) = current.as_mut() else {
                return Err(Error::Invalid(
                    "malformed patch: new file mode without diff header".into(),
                ));
            };
            if builder.new_file_mode || builder.deleted_file_mode {
                return Err(Error::Invalid(
                    "malformed patch: duplicate file mode".into(),
                ));
            }
            builder.new_file_mode = true;
            index += 1;
            continue;
        }
        if let Some(mode) = structural.strip_prefix("deleted file mode ") {
            if !matches!(mode.trim(), "100644" | "100755") {
                return Err(Error::Invalid(format!(
                    "unsupported deleted file mode {}",
                    mode.trim()
                )));
            }
            let Some(builder) = current.as_mut() else {
                return Err(Error::Invalid(
                    "malformed patch: deleted file mode without diff header".into(),
                ));
            };
            if builder.new_file_mode || builder.deleted_file_mode {
                return Err(Error::Invalid(
                    "malformed patch: duplicate file mode".into(),
                ));
            }
            builder.deleted_file_mode = true;
            index += 1;
            continue;
        }
        if structural != "---" && (structural.starts_with('+') || structural.starts_with('-')) {
            // A +/- line outside a hunk (for example past the hunk's stated
            // counts) must not be silently dropped.
            return Err(Error::Invalid(
                "malformed patch: +/- line outside a hunk".into(),
            ));
        }
        index += 1;
    }
    if let Some(builder) = current.take() {
        files.push(finish_file(builder)?);
    }
    if files.is_empty() {
        return Err(Error::Invalid("patch does not touch any files".into()));
    }
    Ok(files)
}

fn split_patch_lines(patch: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = patch.split('\n').collect();
    if patch.ends_with('\n') {
        lines.pop();
    }
    lines
}

fn parse_file_header_path(rest: &str) -> Result<HeaderPath, Error> {
    let raw = rest.split('\t').next().unwrap_or(rest);
    let path = unquote_git_path(raw)?;
    if path == "/dev/null" {
        return Ok(HeaderPath::Null);
    }
    if path.is_empty() {
        return Err(Error::Invalid("empty path in patch".into()));
    }
    Ok(HeaderPath::File(path))
}

fn finish_file(mut builder: FileBuilder) -> Result<FilePatch, Error> {
    // `git diff` writes a new or deleted empty file as a `diff --git`
    // block with only its mode and `index` lines: no `---`/`+++` headers
    // and no hunks. Read the paths from the `diff --git` line instead.
    if builder.saw_diff_git
        && builder.old.is_none()
        && builder.new.is_none()
        && builder.hunks.is_empty()
    {
        if builder.new_file_mode {
            builder.old = Some(HeaderPath::Null);
            builder.new = builder.diff_new.clone().map(HeaderPath::File);
        } else if builder.deleted_file_mode {
            builder.old = builder.diff_old.clone().map(HeaderPath::File);
            builder.new = Some(HeaderPath::Null);
        }
    }
    let Some(old_header) = builder.old else {
        return Err(Error::Invalid("malformed patch: missing --- header".into()));
    };
    let Some(new_header) = builder.new else {
        return Err(Error::Invalid("malformed patch: missing +++ header".into()));
    };
    let old_path = header_file_path(old_header);
    let new_path = header_file_path(new_header);
    let no_prefix = if builder.saw_diff_git {
        builder.diff_old == builder.diff_new
    } else {
        old_path == new_path
    };
    let (old_prefix, new_prefix) = if no_prefix { ("", "") } else { ("a/", "b/") };
    let old_path = old_path.map(|path| strip_patch_prefix(&path, old_prefix));
    let new_path = new_path.map(|path| strip_patch_prefix(&path, new_prefix));
    if let Some(path) = &old_path {
        validate_patch_path(path)?;
    }
    if let Some(path) = &new_path {
        validate_patch_path(path)?;
    }
    if builder.saw_diff_git
        && let (Some(diff_old), Some(diff_new)) = (builder.diff_old, builder.diff_new)
    {
        let diff_old = strip_patch_prefix(&diff_old, old_prefix);
        let diff_new = strip_patch_prefix(&diff_new, new_prefix);
        validate_patch_path(&diff_old)?;
        validate_patch_path(&diff_new)?;
        if diff_old != diff_new {
            return Err(rename_or_copy_error());
        }
        if let Some(old) = &old_path
            && old != &diff_old
        {
            return Err(Error::Invalid(format!("patch headers disagree for {old}")));
        }
        if let Some(new) = &new_path
            && new != &diff_new
        {
            return Err(Error::Invalid(format!("patch headers disagree for {new}")));
        }
    }
    if builder.new_file_mode && old_path.is_some() {
        return Err(Error::Invalid(
            "malformed patch: new file mode for an existing file".into(),
        ));
    }
    if builder.deleted_file_mode && new_path.is_some() {
        return Err(Error::Invalid(
            "malformed patch: deleted file mode for a surviving file".into(),
        ));
    }
    match (&old_path, &new_path) {
        (None, None) => {
            return Err(Error::Invalid(
                "patch has /dev/null on both file headers".into(),
            ));
        }
        (Some(old), Some(new)) if old != new => return Err(rename_or_copy_error()),
        (Some(_), Some(_)) if builder.hunks.is_empty() => {
            let path = old_path.as_deref().unwrap_or_default();
            return Err(Error::Invalid(format!("patch has no hunks for {path}")));
        }
        _ => {}
    }
    Ok(FilePatch {
        old_path,
        new_path,
        hunks: builder.hunks,
    })
}

fn header_file_path(header: HeaderPath) -> Option<String> {
    match header {
        HeaderPath::File(path) => Some(path),
        HeaderPath::Null => None,
    }
}

fn strip_patch_prefix(path: &str, prefix: &str) -> String {
    path.strip_prefix(prefix).unwrap_or(path).to_string()
}

fn validate_patch_path(path: &str) -> Result<(), Error> {
    if path.is_empty() {
        return Err(Error::Invalid("empty path in patch".into()));
    }
    relative_with(path, DotGit::Reject)?;
    Ok(())
}

fn parse_git_diff_header(rest: &str) -> Result<(String, String), Error> {
    if let Some((old, tail)) = rest.split_at_checked(rest.len() / 2)
        && let Some(new) = tail.strip_prefix(' ')
        && let Some(path) = old.strip_prefix("a/")
        && new.strip_prefix("b/") == Some(path)
    {
        return Ok((old.to_string(), new.to_string()));
    }
    let line = rest.trim_end_matches([' ', '\t', '\r']);
    if line.starts_with('"') {
        let Some((first, remaining)) = take_git_token(line)? else {
            return Err(Error::Invalid("malformed diff --git header".into()));
        };
        let Some((second, tail)) = take_git_token(remaining)? else {
            return Err(Error::Invalid("malformed diff --git header".into()));
        };
        if !tail.trim().is_empty() {
            return Err(Error::Invalid("malformed diff --git header".into()));
        }
        return Ok((first, second));
    }
    if let Some((first, remaining)) = take_git_token(line)?
        && let Some((second, tail)) = take_git_token(remaining)?
        && tail.trim().is_empty()
    {
        return Ok((first, second));
    }
    if let Some(pos) = line.find(" b/") {
        let old = line[..pos].trim();
        let new = line[pos + 1..].trim();
        if !old.is_empty() && !new.is_empty() {
            return Ok((old.to_string(), new.to_string()));
        }
    }
    Err(Error::Invalid("malformed diff --git header".into()))
}

fn take_git_token(input: &str) -> Result<Option<(String, &str)>, Error> {
    let input = input.trim_start_matches([' ', '\t']);
    if input.is_empty() {
        return Ok(None);
    }
    if input.starts_with('"') {
        let bytes = input.as_bytes();
        let mut index = 1usize;
        let mut escaped = false;
        while index < bytes.len() {
            match bytes[index] {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => {
                    let token = &input[..=index];
                    let rest = &input[index + 1..];
                    return Ok(Some((unquote_git_path(token)?, rest)));
                }
                _ => {}
            }
            index += 1;
        }
        return Err(Error::Invalid("unterminated quoted path in patch".into()));
    }
    let end = input.find(char::is_whitespace).unwrap_or(input.len());
    Ok(Some((input[..end].to_string(), &input[end..])))
}

fn unquote_git_path(text: &str) -> Result<String, Error> {
    if !text.starts_with('"') {
        return Ok(text.to_string());
    }
    let inner = text
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .ok_or_else(|| Error::Invalid("malformed quoted path in patch".into()))?;
    let mut bytes = Vec::with_capacity(inner.len());
    let mut chars = inner.bytes().peekable();
    while let Some(byte) = chars.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let escaped = chars
            .next()
            .ok_or_else(|| Error::Invalid("malformed quoted path in patch".into()))?;
        match escaped {
            b'a' => bytes.push(0x07),
            b'b' => bytes.push(0x08),
            b't' => bytes.push(b'\t'),
            b'n' => bytes.push(b'\n'),
            b'v' => bytes.push(0x0b),
            b'f' => bytes.push(0x0c),
            b'r' => bytes.push(b'\r'),
            b'\\' => bytes.push(b'\\'),
            b'"' => bytes.push(b'"'),
            b'0'..=b'7' => {
                let mut value = u32::from(escaped - b'0');
                for _ in 0..2 {
                    let Some(&next) = chars.peek() else {
                        break;
                    };
                    if !(b'0'..=b'7').contains(&next) {
                        break;
                    }
                    chars.next();
                    value = value * 8 + u32::from(next - b'0');
                }
                if value > u32::from(u8::MAX) {
                    return Err(Error::Invalid("invalid escape in quoted path".into()));
                }
                bytes.push(value as u8);
            }
            _ => {
                return Err(Error::Invalid("unsupported escape in quoted path".into()));
            }
        }
    }
    String::from_utf8(bytes).map_err(|_| Error::Invalid("non-UTF-8 path in quoted patch".into()))
}

fn parse_hunk_header(line: &str) -> Result<(usize, usize, usize, usize), Error> {
    let mut parts = line
        .strip_prefix("@@ ")
        .ok_or_else(|| Error::Invalid("malformed hunk header in patch".into()))?
        .split_whitespace();
    let old = parts
        .next()
        .and_then(|range| range.strip_prefix('-'))
        .and_then(parse_hunk_range)
        .ok_or_else(|| Error::Invalid("malformed hunk header in patch".into()))?;
    let new = parts
        .next()
        .and_then(|range| range.strip_prefix('+'))
        .and_then(parse_hunk_range)
        .ok_or_else(|| Error::Invalid("malformed hunk header in patch".into()))?;
    if parts.next() != Some("@@") {
        return Err(Error::Invalid("malformed hunk header in patch".into()));
    }
    Ok((old.0, old.1, new.0, new.1))
}

fn parse_hunk_range(range: &str) -> Option<(usize, usize)> {
    if !range.bytes().all(|b| b.is_ascii_digit() || b == b',') {
        return None;
    }
    let mut parts = range.split(',');
    let start = parts.next()?.parse::<usize>().ok()?;
    let count = match parts.next() {
        Some(count) => count.parse::<usize>().ok()?,
        None => 1,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((start, count))
}

fn parse_hunk(lines: &[&str], header_index: usize, header: &str) -> Result<(Hunk, usize), Error> {
    let (old_start, old_count, new_start, new_count) = parse_hunk_header(header)?;
    let mut index = header_index + 1;
    let mut old_seen = 0usize;
    let mut new_seen = 0usize;
    let mut hunk_lines: Vec<HunkLine> = Vec::new();
    let mut last: Option<usize> = None;
    loop {
        if index >= lines.len() {
            if old_seen < old_count || new_seen < new_count {
                return Err(Error::Invalid("truncated hunk in patch".into()));
            }
            break;
        }
        let raw = lines[index];
        let structural = raw.strip_suffix('\r').unwrap_or(raw);
        if structural.starts_with('\\') {
            // The marker text can be localized, but the backslash-space
            // prefix and a nonempty marker are part of the patch syntax.
            if !structural
                .strip_prefix("\\ ")
                .is_some_and(|marker| !marker.trim().is_empty())
            {
                return Err(Error::Invalid(
                    "malformed no-newline marker in patch".into(),
                ));
            }
            let Some(last_index) = last else {
                return Err(Error::Invalid(
                    "no-newline marker without a preceding hunk line".into(),
                ));
            };
            let entry = &mut hunk_lines[last_index];
            if entry.no_newline {
                return Err(Error::Invalid("duplicate no-newline marker in hunk".into()));
            }
            entry.no_newline = true;
            index += 1;
            continue;
        }
        if old_seen == old_count && new_seen == new_count {
            break;
        }
        if structural.is_empty() {
            // A blank context line whose leading space was stripped (by an
            // editor or a tool that trims trailing whitespace), as git
            // apply accepts it. Its text is the empty line (or a lone CR).
            if old_seen >= old_count || new_seen >= new_count {
                return Err(Error::Invalid(
                    "hunk line counts do not match header".into(),
                ));
            }
            old_seen += 1;
            new_seen += 1;
            last = Some(hunk_lines.len());
            hunk_lines.push(HunkLine {
                kind: HunkKind::Context,
                text: raw.to_string(),
                no_newline: false,
            });
            index += 1;
            continue;
        }
        let Some((prefix, text)) = raw.split_at_checked(1) else {
            return Err(Error::Invalid("malformed hunk line in patch".into()));
        };
        match prefix {
            " " => {
                if old_seen >= old_count || new_seen >= new_count {
                    return Err(Error::Invalid(
                        "hunk line counts do not match header".into(),
                    ));
                }
                old_seen += 1;
                new_seen += 1;
                hunk_lines.push(HunkLine {
                    kind: HunkKind::Context,
                    text: text.to_string(),
                    no_newline: false,
                });
            }
            "-" => {
                if old_seen >= old_count {
                    return Err(Error::Invalid(
                        "hunk line counts do not match header".into(),
                    ));
                }
                old_seen += 1;
                hunk_lines.push(HunkLine {
                    kind: HunkKind::Remove,
                    text: text.to_string(),
                    no_newline: false,
                });
            }
            "+" => {
                if new_seen >= new_count {
                    return Err(Error::Invalid(
                        "hunk line counts do not match header".into(),
                    ));
                }
                new_seen += 1;
                hunk_lines.push(HunkLine {
                    kind: HunkKind::Add,
                    text: text.to_string(),
                    no_newline: false,
                });
            }
            _ => return Err(Error::Invalid("malformed hunk line in patch".into())),
        }
        last = Some(hunk_lines.len() - 1);
        index += 1;
    }
    if old_seen != old_count || new_seen != new_count {
        return Err(Error::Invalid(
            "hunk line counts do not match header".into(),
        ));
    }
    Ok((
        Hunk {
            old_start,
            old_count,
            new_start,
            new_count,
            lines: hunk_lines,
        },
        index,
    ))
}

fn apply_hunks(path: &str, original: &str, hunks: &[Hunk]) -> Result<String, Error> {
    let mut lines = split_text_lines(original);
    let mut offset = 0isize;
    let mut prev_old_end = 0usize;
    let mut prev_was_insertion = false;
    for (hunk_number, hunk) in hunks.iter().enumerate() {
        let old_lines = hunk.old_lines();
        let new_lines = hunk.new_lines();
        if old_lines.len() != hunk.old_count || new_lines.len() != hunk.new_count {
            return Err(Error::Invalid(format!(
                "hunk {} line counts do not match header for {path}",
                hunk_number + 1
            )));
        }
        let old_base = if hunk.old_count == 0 {
            hunk.old_start
        } else {
            hunk.old_start.checked_sub(1).ok_or_else(|| {
                Error::Invalid(format!("hunk {} is outside {path}", hunk_number + 1))
            })?
        };
        if old_base < prev_old_end
            || (prev_was_insertion && hunk.old_count == 0 && old_base == prev_old_end)
        {
            return Err(Error::Invalid(format!(
                "hunk {} is out of order or overlaps the previous hunk in {path}",
                hunk_number + 1
            )));
        }
        let new_base = if hunk.new_count == 0 {
            hunk.new_start
        } else {
            hunk.new_start.checked_sub(1).ok_or_else(|| {
                Error::Invalid(format!("hunk {} is outside {path}", hunk_number + 1))
            })?
        };
        if old_base.checked_add_signed(offset) != Some(new_base) {
            return Err(Error::Invalid(format!(
                "hunk {} header does not match its position in {path}",
                hunk_number + 1
            )));
        }
        let start = new_base;
        let Some(end) = start.checked_add(old_lines.len()) else {
            return Err(Error::Invalid(format!(
                "hunk {} is outside {path}",
                hunk_number + 1
            )));
        };
        if end > lines.len() || lines[start..end] != old_lines[..] {
            return Err(Error::Invalid(format!(
                "hunk {} does not match {path}",
                hunk_number + 1
            )));
        }
        let old_len = old_lines.len();
        lines.splice(start..end, new_lines);
        offset += hunk.new_count as isize - old_len as isize;
        // A pure insertion (`-N,0`) lands after original line N, so a later
        // hunk may not touch line N again.
        prev_was_insertion = hunk.old_count == 0;
        prev_old_end = old_base
            .checked_add(hunk.old_count)
            .ok_or_else(|| Error::Invalid(format!("hunk {} is outside {path}", hunk_number + 1)))?;
    }
    for (index, line) in lines.iter().enumerate() {
        if !line.newline && index + 1 != lines.len() {
            return Err(Error::Invalid(format!(
                "patch leaves an unterminated line before the end of {path}"
            )));
        }
    }
    let mut result = String::new();
    for line in lines {
        result.push_str(&line.text);
        if line.newline {
            result.push('\n');
        }
    }
    Ok(result)
}

fn split_text_lines(text: &str) -> Vec<TextLine> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (index, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            lines.push(TextLine {
                text: text[start..index].to_string(),
                newline: true,
            });
            start = index + 1;
        }
    }
    if start < text.len() {
        lines.push(TextLine {
            text: text[start..].to_string(),
            newline: false,
        });
    }
    lines
}

#[cfg(all(test, unix))]
#[path = "edit_tests.rs"]
mod tests;
