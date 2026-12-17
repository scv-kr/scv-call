use super::{
    DotGit, Error, MAX_FILE_BYTES, SNAPSHOT_MAX_FILES, Workspace, is_dotgit_component, open_read,
    relative,
};
use globset::{GlobBuilder, GlobMatcher};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use regex::RegexBuilder;
use serde::Serialize;
use std::{
    ffi::OsString,
    fs,
    io::{BufRead as _, BufReader, Read as _},
    path::{Path, PathBuf},
};

pub const SEARCH_DEFAULT_MAX_RESULTS: usize = 200;
pub const SEARCH_MAX_RESULTS: usize = 500;
pub const SEARCH_MAX_LINE_CHARS: usize = 500;
pub const SEARCH_MAX_BYTES: usize = 256 * 1024;
pub const SEARCH_REGEX_SIZE_LIMIT: usize = 2 * 1024 * 1024;
pub const GLOB_MAX_FILES: usize = 2_000;

const RESPONSE_ENVELOPE_BYTES: usize = 32;

#[derive(Debug, Default, Clone, Copy)]
pub struct SearchOptions<'a> {
    pub path: Option<&'a str>,
    pub glob: Option<&'a str>,
    pub case_insensitive: bool,
    pub max_results: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchMatch {
    pub path: String,
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchResult {
    pub matches: Vec<SearchMatch>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GlobResult {
    pub paths: Vec<String>,
    pub truncated: bool,
}

struct GlobFilter {
    matcher: GlobMatcher,
    match_basename: bool,
}

impl GlobFilter {
    fn compile(raw: &str, allow_basename: bool) -> Result<Self, Error> {
        if raw.is_empty() {
            return Err(Error::Invalid("empty glob pattern".into()));
        }
        let normalized = raw.strip_prefix("./").unwrap_or(raw);
        if normalized.is_empty() {
            return Err(Error::Invalid("empty glob pattern".into()));
        }
        let match_basename = allow_basename && !normalized.contains('/');
        let matcher = GlobBuilder::new(normalized)
            .literal_separator(true)
            .build()
            .map_err(|err| Error::Invalid(format!("invalid glob: {err}")))?
            .compile_matcher();
        Ok(Self {
            matcher,
            match_basename,
        })
    }

    fn is_match(&self, rel_to_start: &str, file_name: Option<&str>) -> bool {
        if self.match_basename {
            file_name.is_some_and(|name| self.matcher.is_match(name))
        } else {
            self.matcher.is_match(rel_to_start)
        }
    }
}

fn normalized_rel(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    Some(text.replace(std::path::MAIN_SEPARATOR, "/"))
}

fn json_escaped_len(s: &str) -> usize {
    let mut len = 2;
    for ch in s.chars() {
        len += match ch {
            '"' | '\\' | '\x08' | '\x0c' | '\n' | '\r' | '\t' => 2,
            c if (c as u32) < 0x20 => 6,
            c => c.len_utf8(),
        };
    }
    len
}

fn match_json_bytes(item: &SearchMatch) -> usize {
    let line_digits = item.line.checked_ilog10().map_or(1, |d| d as usize + 1);
    26 + json_escaped_len(&item.path) + line_digits + json_escaped_len(&item.text)
}

fn truncate_line(line: &str) -> String {
    line.chars().take(SEARCH_MAX_LINE_CHARS).collect()
}

fn search_single_file(
    file: fs::File,
    workspace_rel: &str,
    regex: &regex::Regex,
    max_results: usize,
    max_bytes: usize,
    total_bytes: &mut usize,
    matches: &mut Vec<SearchMatch>,
) -> Result<bool, Error> {
    if file.metadata()?.len() > MAX_FILE_BYTES {
        return Ok(false);
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES || bytes.contains(&0) {
        return Ok(false);
    }
    let Ok(content) = std::str::from_utf8(&bytes) else {
        return Ok(false);
    };
    for (idx, line) in content.lines().enumerate() {
        if !regex.is_match(line) {
            continue;
        }
        if matches.len() >= max_results {
            return Ok(true);
        }
        let item = SearchMatch {
            path: workspace_rel.to_owned(),
            line: idx + 1,
            text: truncate_line(line),
        };
        // Charge the comma separator between matches too.
        let item_bytes = match_json_bytes(&item) + usize::from(!matches.is_empty());
        if total_bytes.saturating_add(item_bytes) > max_bytes {
            return Ok(true);
        }
        *total_bytes = total_bytes.saturating_add(item_bytes);
        matches.push(item);
    }
    Ok(false)
}

struct SearchRules {
    ignore: Option<Gitignore>,
    exclude: Option<Gitignore>,
}

fn ignored(rules: &[SearchRules], path: &Path, is_dir: bool) -> bool {
    rules
        .iter()
        .rev()
        .filter_map(|rule| rule.ignore.as_ref())
        .chain(rules.iter().rev().filter_map(|rule| rule.exclude.as_ref()))
        .map(|matcher| matcher.matched(path, is_dir))
        .find(|matched| !matched.is_none())
        .is_some_and(|matched| matched.is_ignore())
}

impl Workspace {
    #[cfg(target_os = "linux")]
    fn check_search_fd(&self, file: &fs::File, rel: &str) -> Result<(), Error> {
        if !fs::read_link(super::descriptor(file))?.starts_with(&self.root) {
            return Err(Error::OutsideRoot(rel.into()));
        }
        Ok(())
    }

    fn open_search_file(&self, rel: &str, dotgit: DotGit) -> Result<fs::File, Error> {
        let target = self.checked_regular_file(rel, dotgit)?;
        let file = open_read(&target.path)?;
        #[cfg(target_os = "linux")]
        self.check_search_fd(&file, rel)?;
        if !file.metadata()?.is_file() {
            return Err(Error::Invalid("expected a regular file".into()));
        }
        Ok(file)
    }

    fn search_rules(&self, dir: &Path) -> SearchRules {
        let load = |name: &str, dotgit| {
            let path = dir.join(name);
            let file = self.open_search_file(path.to_str()?, dotgit).ok()?;
            let mut builder = GitignoreBuilder::new(self.root.join(dir));
            for bytes in BufReader::new(file).split(b'\n').map_while(Result::ok) {
                if let Ok(line) = std::str::from_utf8(&bytes) {
                    let _ = builder.add_line(None, line.strip_suffix('\r').unwrap_or(line));
                }
            }
            builder.build().ok()
        };
        SearchRules {
            ignore: load(".gitignore", DotGit::Reject),
            exclude: load(".git/info/exclude", DotGit::Allow),
        }
    }

    fn search_entries(
        &self,
        rel: &str,
        incomplete: &mut bool,
    ) -> Result<Vec<(OsString, fs::FileType)>, Error> {
        let target = self.checked(rel)?;
        #[cfg(target_os = "linux")]
        let dir = if rel.is_empty() {
            self.directory.try_clone()?
        } else {
            super::open_dir(&target.path)?
        };
        #[cfg(target_os = "linux")]
        let entries = {
            self.check_search_fd(&dir, rel)?;
            self.reject_git_dir(&dir.metadata()?, rel)?;
            fs::read_dir(super::descriptor(&dir))?
        };
        #[cfg(not(target_os = "linux"))]
        let entries = fs::read_dir(&target.path)?;
        let mut children = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else {
                *incomplete = true;
                continue;
            };
            let name = entry.file_name();
            if is_dotgit_component(&name) {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                *incomplete = true;
                continue;
            };
            if kind.is_dir()
                && let Ok(meta) = entry.metadata()
                && self.reject_git_dir(&meta, rel).is_err()
            {
                continue;
            }
            children.push((name, kind));
        }
        children.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(children)
    }

    fn walk_files(
        &self,
        path: Option<&str>,
        max_walk_entries: usize,
        mut before_open: impl FnMut(&str),
        mut visit: impl FnMut(&str, Option<&str>) -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        let rel = path.unwrap_or(".");
        let (_, meta) = self.checked_meta(rel, DotGit::Reject)?;
        let start = relative(rel)?;
        if let Some(meta) = meta
            && !meta.is_dir()
        {
            if !meta.is_file() {
                return Ok(false);
            }
            let rel = normalized_rel(&start).ok_or_else(|| Error::OutsideRoot(rel.into()))?;
            before_open(&rel);
            return match visit(&rel, None) {
                Err(Error::Io(_)) => Ok(true),
                result => result,
            };
        }

        let mut rules = Vec::new();
        let mut ancestor = PathBuf::new();
        for name in &start {
            rules.push(self.search_rules(&ancestor));
            ancestor.push(name);
            if ignored(&rules, &self.root.join(&ancestor), true) {
                return Ok(false);
            }
        }
        let mut stack = Vec::new();
        let mut incomplete = false;
        let mut walked = 0;
        let mut next_dir = Some(start.clone());
        loop {
            if let Some(dir) = next_dir.take() {
                let rel = dir.to_str().unwrap();
                before_open(rel);
                match self.search_entries(rel, &mut incomplete) {
                    Ok(entries) => {
                        rules.push(self.search_rules(&dir));
                        stack.push((dir, entries.into_iter()));
                    }
                    Err(_) => incomplete = true,
                }
            }
            let Some((dir, entries)) = stack.last_mut() else {
                return Ok(incomplete);
            };
            let Some((name, kind)) = entries.next() else {
                stack.pop();
                rules.pop();
                continue;
            };
            let path = dir.join(name);
            if ignored(&rules, &self.root.join(&path), kind.is_dir()) {
                continue;
            }
            walked += 1;
            if walked > max_walk_entries {
                return Ok(true);
            }
            let Some(rel) = normalized_rel(&path) else {
                incomplete = true;
                continue;
            };
            if kind.is_dir() {
                next_dir = Some(path);
            } else if kind.is_file() {
                let Some(sub) = path.strip_prefix(&start).ok().and_then(normalized_rel) else {
                    incomplete = true;
                    continue;
                };
                before_open(&rel);
                match visit(&rel, Some(&sub)) {
                    Ok(true) => return Ok(true),
                    Ok(false) => {}
                    Err(_) => incomplete = true,
                }
            }
        }
    }

    pub fn search_files(
        &self,
        pattern: &str,
        options: SearchOptions<'_>,
    ) -> Result<SearchResult, Error> {
        self.search_files_with_limits(pattern, options, SEARCH_MAX_BYTES, SNAPSHOT_MAX_FILES)
    }

    pub(crate) fn search_files_with_limits(
        &self,
        pattern: &str,
        options: SearchOptions<'_>,
        max_bytes: usize,
        max_walk_entries: usize,
    ) -> Result<SearchResult, Error> {
        self.search_files_with_hook(pattern, options, max_bytes, max_walk_entries, |_| {})
    }

    fn search_files_with_hook(
        &self,
        pattern: &str,
        options: SearchOptions<'_>,
        max_bytes: usize,
        max_walk_entries: usize,
        before_open: impl FnMut(&str),
    ) -> Result<SearchResult, Error> {
        if pattern.is_empty() {
            return Err(Error::Invalid("empty search pattern".into()));
        }
        let max_results = match options.max_results {
            Some(0) => return Err(Error::Invalid("max_results must be at least 1".into())),
            Some(n) => n.min(SEARCH_MAX_RESULTS),
            None => SEARCH_DEFAULT_MAX_RESULTS,
        };
        let regex = RegexBuilder::new(pattern)
            .case_insensitive(options.case_insensitive)
            .size_limit(SEARCH_REGEX_SIZE_LIMIT)
            .dfa_size_limit(SEARCH_REGEX_SIZE_LIMIT)
            .build()
            .map_err(|err| Error::Invalid(format!("invalid regex: {err}")))?;
        let glob_filter = match options.glob {
            Some(raw) => Some(GlobFilter::compile(raw, true)?),
            None => None,
        };
        let mut matches = Vec::new();
        let mut total_bytes = RESPONSE_ENVELOPE_BYTES;
        let truncated =
            self.walk_files(options.path, max_walk_entries, before_open, |rel, sub| {
                let file_name = Path::new(rel).file_name().and_then(|name| name.to_str());
                if let Some(filter) = &glob_filter
                    && !filter.is_match(sub.unwrap_or(rel), file_name)
                {
                    return Ok(false);
                }
                search_single_file(
                    self.open_search_file(rel, DotGit::Reject)?,
                    rel,
                    &regex,
                    max_results,
                    max_bytes,
                    &mut total_bytes,
                    &mut matches,
                )
            })?;
        Ok(SearchResult { matches, truncated })
    }

    pub fn glob_files(&self, pattern: &str, path: Option<&str>) -> Result<GlobResult, Error> {
        self.glob_files_with_limits(pattern, path, GLOB_MAX_FILES, SNAPSHOT_MAX_FILES)
    }

    pub(crate) fn glob_files_with_limits(
        &self,
        pattern: &str,
        path: Option<&str>,
        max_files: usize,
        max_walk_entries: usize,
    ) -> Result<GlobResult, Error> {
        let filter = GlobFilter::compile(pattern, false)?;
        let mut paths = Vec::new();
        let truncated = self.walk_files(
            path,
            max_walk_entries,
            |_| {},
            |rel, sub| {
                let file_name = Path::new(rel).file_name().and_then(|name| name.to_str());
                let matched = filter.is_match(sub.unwrap_or(rel), file_name)
                    || (sub.is_none() && file_name.is_some_and(|name| filter.is_match(name, None)));
                if !matched {
                    return Ok(false);
                }
                if paths.len() >= max_files {
                    return Ok(true);
                }
                paths.push(rel.to_owned());
                Ok(false)
            },
        )?;
        Ok(GlobResult { paths, truncated })
    }
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
