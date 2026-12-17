use super::{
    DotGit, Error, FileSlice, MAX_FILE_BYTES, MAX_READ_LINES, Workspace, git::MAX_DIFF_PATHS,
    metadata, open_read, relative, relative_read,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read as _,
    path::Path,
};

pub const SOURCE_FILE: &str = "file";
pub const SOURCE_STAGED: &str = "staged";
pub const SOURCE_UNSTAGED: &str = "unstaged";

pub const MAX_READ_STAMPS: usize = 4_096;
pub const MAX_COMPARE_FILE_BYTES: u64 = MAX_FILE_BYTES;
pub const MAX_COMPARE_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    pub path: String,
    pub source: String,
    pub digest: Option<String>,
    #[serde(default)]
    pub varied: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Batch {
    pub stamps: Vec<Sample>,
    #[serde(default)]
    pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comparison {
    pub changed: Vec<String>,
    pub unknown: Vec<String>,
    pub compared: usize,
}

#[derive(Debug, Clone, Copy)]
struct CompareBudget {
    max_stamps: usize,
    max_file_bytes: u64,
    max_total_bytes: u64,
}

impl Default for CompareBudget {
    fn default() -> Self {
        Self {
            max_stamps: MAX_READ_STAMPS,
            max_file_bytes: MAX_COMPARE_FILE_BYTES,
            max_total_bytes: MAX_COMPARE_TOTAL_BYTES,
        }
    }
}

fn normalized_rel(path: &Path) -> Result<String, Error> {
    let text = path
        .to_str()
        .ok_or_else(|| Error::Invalid("non-UTF-8 path".into()))?;
    Ok(text.replace(std::path::MAIN_SEPARATOR, "/"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn domain_git_digest(
    source: &str,
    path: &str,
    head_id: Option<&str>,
    index_id: Option<&str>,
    ws_digest: Option<&str>,
) -> Option<String> {
    match source {
        SOURCE_STAGED => {
            if head_id.is_none() && index_id.is_none() && ws_digest.is_none() {
                return None;
            }
            let mut hasher = Sha256::new();
            hasher.update(b"scv-call-read-stamp-v1\0staged\0");
            hasher.update(path.as_bytes());
            hasher.update(b"\0head:");
            hasher.update(head_id.unwrap_or("missing").as_bytes());
            hasher.update(b"\0index:");
            hasher.update(index_id.unwrap_or("missing").as_bytes());
            hasher.update(b"\0ws:");
            hasher.update(ws_digest.unwrap_or("missing").as_bytes());
            Some(format!("{:x}", hasher.finalize()))
        }
        SOURCE_UNSTAGED => {
            if index_id.is_none() && ws_digest.is_none() {
                return None;
            }
            let mut hasher = Sha256::new();
            hasher.update(b"scv-call-read-stamp-v1\0unstaged\0");
            hasher.update(path.as_bytes());
            hasher.update(b"\0index:");
            hasher.update(index_id.unwrap_or("missing").as_bytes());
            hasher.update(b"\0ws:");
            hasher.update(ws_digest.unwrap_or("missing").as_bytes());
            Some(format!("{:x}", hasher.finalize()))
        }
        _ => None,
    }
}

#[derive(Debug, PartialEq)]
enum HashOutcome {
    Present(String),
    Missing,
    Unknown,
}

fn hash_bounded_reader(
    reader: impl std::io::Read,
    remaining: u64,
    total_read: &mut u64,
) -> HashOutcome {
    let mut hasher = Sha256::new();
    let mut read_this = 0u64;
    let mut reader = reader.take(remaining.saturating_add(1));
    let mut buf = [0u8; 64 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let count = n as u64;
                *total_read = total_read.saturating_add(count);
                read_this = read_this.saturating_add(count);
                if read_this > remaining {
                    return HashOutcome::Unknown;
                }
                hasher.update(&buf[..n]);
            }
            Err(_) => return HashOutcome::Unknown,
        }
    }
    HashOutcome::Present(format!("{:x}", hasher.finalize()))
}

struct GitMeta {
    index: BTreeMap<String, String>,
    head: Option<BTreeMap<String, String>>,
}

struct RawChange<'a> {
    old_path: &'a str,
    new_path: &'a str,
    old_oid: &'a str,
    new_oid: &'a str,
}

impl RawChange<'_> {
    fn matches(&self, meta: &GitMeta, staged: bool) -> bool {
        let index_oid = |path: &str| {
            meta.index
                .get(path)
                .and_then(|v| v.split_whitespace().nth(1))
        };
        let agrees = |oid: &str, actual: Option<&str>| {
            if oid.bytes().all(|b| b == b'0') {
                actual.is_none()
            } else {
                actual == Some(oid)
            }
        };
        if staged {
            let head_oid = meta
                .head
                .as_ref()
                .and_then(|tree| tree.get(self.old_path))
                .and_then(|v| v.split_whitespace().nth(2));
            agrees(self.old_oid, head_oid) && agrees(self.new_oid, index_oid(self.new_path))
        } else {
            agrees(self.old_oid, index_oid(self.old_path))
        }
    }
}

fn parse_raw_diff(raw: &[u8]) -> Result<Vec<RawChange<'_>>, Error> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| Error::Invalid("non-UTF-8 git diff metadata".into()))?;
    let mut parts = text.split_terminator('\0');
    let mut changes = Vec::new();
    let malformed = || Error::Git("malformed git diff --raw record".into());
    while let Some(header) = parts.next() {
        let mut fields = header.split_whitespace();
        let old_oid = fields.nth(2).ok_or_else(malformed)?;
        let new_oid = fields.next().ok_or_else(malformed)?;
        let status = fields.next().ok_or_else(malformed)?;
        let old_path = parts.next().ok_or_else(malformed)?;
        let new_path = if status.starts_with(['R', 'C']) {
            parts.next().ok_or_else(malformed)?
        } else {
            old_path
        };
        changes.push(RawChange {
            old_path,
            new_path,
            old_oid,
            new_oid,
        });
    }
    Ok(changes)
}

/// Parse `git ls-files --stage -z`: `<mode> <oid> <stage>\t<path>\0`.
fn parse_ls_files_stage(raw: &[u8]) -> Result<BTreeMap<String, String>, Error> {
    let mut entries: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for record in raw.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let text = std::str::from_utf8(record)
            .map_err(|_| Error::Invalid("non-UTF-8 git index entry".into()))?;
        let Some((meta, path)) = text.split_once('\t') else {
            return Err(Error::Git("malformed ls-files --stage record".into()));
        };
        entries
            .entry(path.to_string())
            .or_default()
            .push(meta.to_string());
    }
    Ok(entries
        .into_iter()
        .map(|(path, mut metas)| {
            metas.sort();
            (path, metas.join(";"))
        })
        .collect())
}

/// Parse `git ls-tree -r -z HEAD`: `<mode> <type> <oid>\t<path>\0`.
fn parse_ls_tree(raw: &[u8]) -> Result<BTreeMap<String, String>, Error> {
    let mut entries = BTreeMap::new();
    for record in raw.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let text = std::str::from_utf8(record)
            .map_err(|_| Error::Invalid("non-UTF-8 git tree entry".into()))?;
        let Some((meta, path)) = text.split_once('\t') else {
            return Err(Error::Git("malformed ls-tree record".into()));
        };
        entries.insert(path.to_string(), meta.to_string());
    }
    Ok(entries)
}

impl Workspace {
    fn hash_workspace_path(
        &self,
        rel: &str,
        budget: CompareBudget,
        total_read: &mut u64,
    ) -> HashOutcome {
        let target = match self.target_read(rel) {
            Ok(target) => target,
            Err(Error::NotFound(_)) => return HashOutcome::Missing,
            Err(_) => return HashOutcome::Unknown,
        };
        if !matches!(relative_read(rel), Ok(clean) if !clean.as_os_str().is_empty()) {
            return HashOutcome::Unknown;
        }
        match metadata(&target.path) {
            Ok(None) => return HashOutcome::Missing,
            Ok(Some(m)) if m.is_symlink() => return HashOutcome::Unknown,
            Ok(Some(m)) if !m.is_file() => return HashOutcome::Unknown,
            Ok(Some(_)) => {}
            Err(_) => return HashOutcome::Unknown,
        }
        if self.confined(&target.path, rel).is_err() {
            return HashOutcome::Unknown;
        }
        let file = match open_read(&target.path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return HashOutcome::Missing,
            Err(_) => return HashOutcome::Unknown,
        };
        let meta = match file.metadata() {
            Ok(meta) => meta,
            Err(_) => return HashOutcome::Unknown,
        };
        if !meta.is_file() {
            return HashOutcome::Unknown;
        }
        let size = meta.len();
        if size > budget.max_file_bytes {
            return HashOutcome::Unknown;
        }
        let Some(projected) = total_read.checked_add(size) else {
            return HashOutcome::Unknown;
        };
        if projected > budget.max_total_bytes {
            return HashOutcome::Unknown;
        }
        let remaining = budget
            .max_total_bytes
            .saturating_sub(*total_read)
            .min(budget.max_file_bytes);
        hash_bounded_reader(file, remaining, total_read)
    }

    fn load_git_meta(&self, need_head: bool, paths: &[&str]) -> Result<GitMeta, Error> {
        self.check_repo()?;
        if paths.is_empty() {
            return Err(Error::Invalid("empty metadata scope".into()));
        }
        let mut args = vec!["ls-files", "--stage", "-z", "--"];
        args.extend_from_slice(paths);
        let index_out = self.git(&args)?;
        if !index_out.status.success() {
            return Err(Error::Git(
                String::from_utf8_lossy(&index_out.stderr).trim().into(),
            ));
        }
        let index = parse_ls_files_stage(&index_out.stdout)?;
        let head = if need_head {
            let rev = self.git(&["rev-parse", "--verify", "--quiet", "HEAD"])?;
            match rev.status.code() {
                Some(0) => {
                    let mut args = vec!["ls-tree", "-r", "-z", "HEAD", "--"];
                    args.extend_from_slice(paths);
                    let tree_out = self.git(&args)?;
                    if !tree_out.status.success() {
                        return Err(Error::Git(
                            String::from_utf8_lossy(&tree_out.stderr).trim().into(),
                        ));
                    }
                    Some(parse_ls_tree(&tree_out.stdout)?)
                }
                Some(1) => Some(BTreeMap::new()),
                _ => {
                    return Err(Error::Git(
                        String::from_utf8_lossy(&rev.stderr).trim().into(),
                    ));
                }
            }
        } else {
            None
        };
        Ok(GitMeta { index, head })
    }

    pub fn read_with_stamp(
        &self,
        rel: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<(FileSlice, Batch), Error> {
        let start_line = offset.unwrap_or(1);
        if start_line == 0 {
            return Err(Error::Invalid("line numbers start at 1".into()));
        }
        let limit = match limit {
            Some(0) => return Err(Error::Invalid("limit_lines must be at least 1".into())),
            Some(n) => n.min(MAX_READ_LINES),
            None => MAX_READ_LINES,
        };
        let clean = relative_read(rel)?;
        let norm_path = normalized_rel(&clean)?;
        let target = self.checked_regular_file(rel, DotGit::Allow)?;
        let file = open_read(&target.path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(Error::Invalid("expected a regular file".into()));
        }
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
        let digest = sha256_hex(&bytes);
        let content =
            String::from_utf8(bytes).map_err(|_| Error::Invalid("file is not UTF-8".into()))?;
        let total_lines = content.lines().count();
        let lines: Vec<_> = content
            .lines()
            .skip(start_line - 1)
            .take(limit)
            .map(str::to_owned)
            .collect();
        let slice = FileSlice {
            path: rel.into(),
            start_line,
            truncated: (start_line - 1).saturating_add(lines.len()) < total_lines,
            lines,
            total_lines,
        };
        let batch = Batch {
            stamps: vec![Sample {
                path: norm_path,
                source: SOURCE_FILE.to_string(),
                digest: Some(digest),
                varied: false,
            }],
            incomplete: false,
        };
        Ok((slice, batch))
    }

    pub fn diff_with_stamps(
        &self,
        staged: bool,
        paths: &[String],
    ) -> Result<(String, Batch), Error> {
        self.capture_diff(staged, paths, || self.git_diff(staged, paths))
    }

    fn capture_diff(
        &self,
        staged: bool,
        paths: &[String],
        render: impl FnOnce() -> Result<String, Error>,
    ) -> Result<(String, Batch), Error> {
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
                normalized_rel(&clean)?
            };
            normalized.push(path_arg);
        }
        self.check_repo()?;

        let mut raw_args = vec![
            "diff",
            "--raw",
            "--no-abbrev",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
        ];
        if staged {
            raw_args.push("--cached");
        }
        raw_args.push("--");
        for p in &normalized {
            raw_args.push(p.as_str());
        }

        let uncovered = || Batch {
            stamps: Vec::new(),
            incomplete: true,
        };
        let raw = match self.git(&raw_args) {
            Ok(out) if out.status.success() => out.stdout,
            _ => return Ok((render()?, uncovered())),
        };
        let Ok(changes) = parse_raw_diff(&raw) else {
            return Ok((render()?, uncovered()));
        };
        let mut affected: BTreeSet<String> = changes
            .iter()
            .flat_map(|change| [change.old_path.to_owned(), change.new_path.to_owned()])
            .collect();

        // If the caller asked for specific file paths that had an empty diff,
        // include them so subsequent edits/index changes are still detected.
        // A requested directory (or ".") with no change under it leaves no stamp
        // that could later reveal an edit there, so such a batch is incomplete.
        let mut empty_directory = false;
        for path in &normalized {
            let is_dir = path == "."
                || matches!(
                    self.target(path).map(|target| metadata(&target.path)),
                    Ok(Ok(Some(m))) if m.is_dir()
                );
            if is_dir {
                let under = |changed: &str| {
                    path == "."
                        || changed
                            .strip_prefix(path.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                };
                if !changes
                    .iter()
                    .any(|change| under(change.old_path) || under(change.new_path))
                {
                    empty_directory = true;
                }
                continue;
            }
            affected.insert(path.clone());
        }

        let scope: Vec<_> = affected
            .iter()
            .take(MAX_READ_STAMPS)
            .map(String::as_str)
            .collect();
        if scope.is_empty() {
            return Ok((render()?, uncovered()));
        }
        let Ok(meta_before) = self.load_git_meta(staged, &scope) else {
            return Ok((render()?, uncovered()));
        };
        let mut incomplete = empty_directory
            || affected.len() > MAX_READ_STAMPS
            || changes.iter().any(|c| !c.matches(&meta_before, staged));
        let untracked = || {
            let mut args = vec!["ls-files", "--others", "--exclude-standard", "-z", "--"];
            args.extend(normalized.iter().map(String::as_str));
            !matches!(self.git(&args), Ok(out) if out.status.success() && out.stdout.is_empty())
        };
        incomplete |= !staged && untracked();
        let source = if staged {
            SOURCE_STAGED
        } else {
            SOURCE_UNSTAGED
        };
        let budget = CompareBudget::default();
        let mut total_read = 0u64;
        let mut stamps = Vec::new();
        let before: Vec<_> = scope
            .iter()
            .map(|path| self.hash_workspace_path(path, budget, &mut total_read))
            .collect();
        let diff_text = render()?;
        for (&path, prior) in scope.iter().zip(before) {
            let current = self.hash_workspace_path(path, budget, &mut total_read);
            if prior != current {
                incomplete = true;
                continue;
            }
            let ws_digest = match current {
                HashOutcome::Present(hex) => Some(hex),
                HashOutcome::Missing => None,
                HashOutcome::Unknown => {
                    incomplete = true;
                    continue;
                }
            };
            let head_id = meta_before
                .head
                .as_ref()
                .and_then(|map| map.get(path))
                .map(String::as_str);
            let index_id = meta_before.index.get(path).map(String::as_str);
            incomplete |= !staged && index_id.is_none() && ws_digest.is_some();
            let digest = domain_git_digest(source, path, head_id, index_id, ws_digest.as_deref());
            stamps.push(Sample {
                path: path.to_owned(),
                source: source.to_string(),
                digest,
                varied: false,
            });
        }

        incomplete |= !staged && !incomplete && untracked();
        // Re-check git metadata to catch index/HEAD races during hashing.
        incomplete |=
            !matches!(self.git(&raw_args), Ok(out) if out.status.success() && out.stdout == raw);
        match self.load_git_meta(staged, &scope) {
            Ok(meta_after)
                if meta_after.index == meta_before.index && meta_after.head == meta_before.head => {
            }
            _ => {
                incomplete = true;
            }
        }

        Ok((diff_text, Batch { stamps, incomplete }))
    }

    pub fn compare_reads(&self, batch: &Batch) -> Result<Comparison, Error> {
        self.compare_reads_with_budget(batch, CompareBudget::default())
    }

    #[cfg(test)]
    pub(crate) fn compare_reads_with_limits(
        &self,
        batch: &Batch,
        max_stamps: usize,
        max_file_bytes: u64,
        max_total_bytes: u64,
    ) -> Result<Comparison, Error> {
        self.compare_reads_with_budget(
            batch,
            CompareBudget {
                max_stamps,
                max_file_bytes,
                max_total_bytes,
            },
        )
    }

    fn compare_reads_with_budget(
        &self,
        batch: &Batch,
        budget: CompareBudget,
    ) -> Result<Comparison, Error> {
        let mut changed = BTreeSet::new();
        let mut unknown = BTreeSet::new();
        let mut compared = 0usize;
        let mut total_read = 0u64;

        let need_staged = batch
            .stamps
            .iter()
            .take(budget.max_stamps)
            .any(|s| !s.varied && s.source == SOURCE_STAGED);
        let scope: Vec<_> = batch
            .stamps
            .iter()
            .take(budget.max_stamps)
            .filter(|s| !s.varied && matches!(s.source.as_str(), SOURCE_STAGED | SOURCE_UNSTAGED))
            .map(|s| s.path.as_str())
            .collect();
        let git_meta = if !scope.is_empty() {
            Some(self.load_git_meta(need_staged, &scope))
        } else {
            None
        };

        for (idx, sample) in batch.stamps.iter().enumerate() {
            if idx >= budget.max_stamps {
                if unknown.len() >= budget.max_stamps {
                    break;
                }
                unknown.insert(sample.path.clone());
                continue;
            }
            if sample.varied {
                changed.insert(sample.path.clone());
                compared += 1;
                continue;
            }
            match sample.source.as_str() {
                SOURCE_FILE => {
                    match self.hash_workspace_path(&sample.path, budget, &mut total_read) {
                        HashOutcome::Present(hex) => {
                            compared += 1;
                            if sample.digest.as_deref() != Some(hex.as_str()) {
                                changed.insert(sample.path.clone());
                            }
                        }
                        HashOutcome::Missing => {
                            compared += 1;
                            if sample.digest.is_some() {
                                changed.insert(sample.path.clone());
                            }
                        }
                        HashOutcome::Unknown => {
                            unknown.insert(sample.path.clone());
                        }
                    }
                }
                SOURCE_STAGED | SOURCE_UNSTAGED => {
                    let Some(Ok(meta)) = &git_meta else {
                        unknown.insert(sample.path.clone());
                        continue;
                    };
                    let ws_digest =
                        match self.hash_workspace_path(&sample.path, budget, &mut total_read) {
                            HashOutcome::Present(hex) => Some(hex),
                            HashOutcome::Missing => None,
                            HashOutcome::Unknown => {
                                unknown.insert(sample.path.clone());
                                continue;
                            }
                        };
                    let head_id = meta
                        .head
                        .as_ref()
                        .and_then(|map| map.get(&sample.path))
                        .map(String::as_str);
                    let index_id = meta.index.get(&sample.path).map(String::as_str);
                    let current = domain_git_digest(
                        &sample.source,
                        &sample.path,
                        head_id,
                        index_id,
                        ws_digest.as_deref(),
                    );
                    compared += 1;
                    if current != sample.digest {
                        changed.insert(sample.path.clone());
                    }
                }
                _ => {
                    unknown.insert(sample.path.clone());
                }
            }
        }

        // If git metadata raced while comparing git stamps, mark those paths unknown.
        if let Some(Ok(before)) = &git_meta {
            let raced = match self.load_git_meta(need_staged, &scope) {
                Ok(after) => after.index != before.index || after.head != before.head,
                Err(_) => true,
            };
            if raced {
                for sample in batch.stamps.iter().take(budget.max_stamps) {
                    if !sample.varied
                        && matches!(sample.source.as_str(), SOURCE_STAGED | SOURCE_UNSTAGED)
                    {
                        unknown.insert(sample.path.clone());
                    }
                }
            }
        }

        Ok(Comparison {
            changed: changed.into_iter().collect(),
            unknown: unknown.into_iter().collect(),
            compared,
        })
    }
}

#[cfg(test)]
#[path = "reads_tests.rs"]
mod tests;
