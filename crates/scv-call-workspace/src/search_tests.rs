use super::*;
use crate::AccessMode;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "scv-call-workspace-search-{}-{}",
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

#[test]
fn search_files_matches_respects_gitignore_skips_binary_large_and_dotgit() {
    let tmp = Temp::new();
    fs::create_dir_all(tmp.0.join("src")).unwrap();
    fs::create_dir_all(tmp.0.join(".git")).unwrap();
    fs::write(tmp.0.join(".gitignore"), "ignored/\n*.log\n").unwrap();
    fs::create_dir_all(tmp.0.join("ignored")).unwrap();

    fs::write(
        tmp.0.join("src/lib.rs"),
        "fn hello() {}\n// HELLO world\nfn other() {}\n",
    )
    .unwrap();
    fs::write(tmp.0.join("src/skip.log"), "hello sub log\n").unwrap();
    fs::write(tmp.0.join("notes.txt"), "hello from notes\n").unwrap();
    fs::write(tmp.0.join("ignored/secret.rs"), "fn hello() {}\n").unwrap();
    fs::write(tmp.0.join("debug.log"), "hello log\n").unwrap();
    fs::write(tmp.0.join(".git/HEAD"), "hello git\n").unwrap();
    fs::write(tmp.0.join("binary.bin"), b"hello\0binary\n").unwrap();
    fs::write(
        tmp.0.join("oversized.txt"),
        format!("hello\n{}", "a".repeat(MAX_FILE_BYTES as usize)),
    )
    .unwrap();

    let ws = tmp.open(AccessMode::ReadOnly);

    let res = ws.search_files("hello", SearchOptions::default()).unwrap();
    assert!(!res.truncated);
    assert_eq!(
        res.matches,
        [
            SearchMatch {
                path: "notes.txt".into(),
                line: 1,
                text: "hello from notes".into(),
            },
            SearchMatch {
                path: "src/lib.rs".into(),
                line: 1,
                text: "fn hello() {}".into(),
            },
        ]
    );

    let ci = ws
        .search_files(
            "hello",
            SearchOptions {
                case_insensitive: true,
                glob: Some("*.rs"),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!ci.truncated);
    assert_eq!(ci.matches.len(), 2);
    assert_eq!(ci.matches[0].path, "src/lib.rs");
    assert_eq!(ci.matches[0].line, 1);
    assert_eq!(ci.matches[1].line, 2);

    // Subdirectory search still respects root .gitignore (*.log skips src/skip.log).
    let sub = ws
        .search_files(
            "hello",
            SearchOptions {
                path: Some("src"),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(sub.matches.len(), 1);
    assert_eq!(sub.matches[0].path, "src/lib.rs");

    // Single-file search works.
    let single = ws
        .search_files(
            "other",
            SearchOptions {
                path: Some("src/lib.rs"),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(single.matches.len(), 1);
    assert_eq!(single.matches[0].path, "src/lib.rs");
    assert_eq!(single.matches[0].line, 3);
}

#[test]
fn search_and_glob_respect_excluded_ancestors_of_the_start_directory() {
    let tmp = Temp::new();
    fs::create_dir_all(tmp.0.join(".git/info")).unwrap();
    fs::write(tmp.0.join(".git/info/exclude"), "/generated/\n").unwrap();
    fs::create_dir_all(tmp.0.join("generated/sub")).unwrap();
    fs::write(tmp.0.join("generated/sub/file.txt"), "needle\n").unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);

    for path in [None, Some("generated/sub")] {
        let search = ws
            .search_files(
                "needle",
                SearchOptions {
                    path,
                    ..Default::default()
                },
            )
            .unwrap();
        let glob = ws.glob_files("**/*.txt", path).unwrap();
        assert!(
            search.matches.is_empty() && glob.paths.is_empty(),
            "from {path:?}: {:?}, {:?}",
            search.matches,
            glob.paths
        );
    }
}

#[test]
fn glob_honors_rules_after_a_non_utf8_gitignore_comment() {
    let tmp = Temp::new();
    fs::write(tmp.0.join(".gitignore"), b"# \xff\nskip.txt\n").unwrap();
    fs::write(tmp.0.join("keep.txt"), "").unwrap();
    fs::write(tmp.0.join("skip.txt"), "").unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);
    assert_eq!(ws.glob_files("*.txt", None).unwrap().paths, ["keep.txt"]);
}

#[test]
fn search_files_truncates_lines_counts_bytes_and_walk_entries() {
    let tmp = Temp::new();
    let long_line = format!("needle-{}", "x".repeat(700));
    fs::write(
        tmp.0.join("a.txt"),
        format!("{long_line}\nneedle 2\nneedle 3\n"),
    )
    .unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);

    // Line truncation to 500 chars and max_results truncation.
    let res = ws
        .search_files(
            "needle",
            SearchOptions {
                max_results: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(res.truncated);
    assert_eq!(res.matches.len(), 2);
    assert_eq!(res.matches[0].text.chars().count(), SEARCH_MAX_LINE_CHARS);

    // Byte budget truncation.
    let small_budget = ws
        .search_files_with_limits("needle", SearchOptions::default(), 600, SNAPSHOT_MAX_FILES)
        .unwrap();
    assert!(small_budget.truncated);
    assert_eq!(small_budget.matches.len(), 1);

    // Walk entry limit truncation.
    fs::write(tmp.0.join("b.txt"), "needle b\n").unwrap();
    fs::write(tmp.0.join("c.txt"), "needle c\n").unwrap();
    let walk_capped = ws
        .search_files_with_limits("needle", SearchOptions::default(), SEARCH_MAX_BYTES, 1)
        .unwrap();
    assert!(walk_capped.truncated);
}

#[test]
fn search_files_rejects_invalid_regex_oversized_regex_and_outside_root() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadOnly);

    assert!(matches!(
        ws.search_files("[unclosed", SearchOptions::default()),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        ws.search_files("", SearchOptions::default()),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        ws.search_files("a{100000}", SearchOptions::default()),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        ws.search_files(
            "a",
            SearchOptions {
                max_results: Some(0),
                ..Default::default()
            }
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        ws.search_files(
            "a",
            SearchOptions {
                path: Some("../escape"),
                ..Default::default()
            }
        ),
        Err(Error::OutsideRoot(_))
    ));
    assert!(matches!(
        ws.search_files(
            "a",
            SearchOptions {
                path: Some("/etc"),
                ..Default::default()
            }
        ),
        Err(Error::OutsideRoot(_))
    ));
}

#[cfg(unix)]
#[test]
fn search_and_glob_do_not_follow_symlinks() {
    use std::os::unix::fs::symlink;

    let tmp = Temp::new();
    let outside = Temp::new();
    fs::write(outside.0.join("secret.rs"), "needle\n").unwrap();
    fs::write(tmp.0.join("local.rs"), "needle\n").unwrap();
    symlink(&outside.0, tmp.0.join("dir_link")).unwrap();
    symlink(outside.0.join("secret.rs"), tmp.0.join("file_link.rs")).unwrap();

    let ws = tmp.open(AccessMode::ReadOnly);

    let search = ws.search_files("needle", SearchOptions::default()).unwrap();
    assert_eq!(search.matches.len(), 1);
    assert_eq!(search.matches[0].path, "local.rs");

    let glob = ws.glob_files("**/*.rs", None).unwrap();
    assert_eq!(glob.paths, ["local.rs"]);

    assert!(matches!(
        ws.search_files(
            "needle",
            SearchOptions {
                path: Some("dir_link"),
                ..Default::default()
            }
        ),
        Err(Error::OutsideRoot(_))
    ));
    assert!(matches!(
        ws.glob_files("*.rs", Some("dir_link")),
        Err(Error::OutsideRoot(_))
    ));
}

#[cfg(unix)]
fn search_during_swap(
    start: &str,
    swap_before: &str,
) -> (Result<SearchResult, Error>, Vec<String>) {
    use std::os::unix::fs::symlink;

    let tmp = Temp::new();
    let outside = Temp::new();
    fs::create_dir_all(tmp.0.join("a/sub")).unwrap();
    fs::create_dir(outside.0.join("sub")).unwrap();
    fs::write(tmp.0.join("a/sub/item.txt"), "inside").unwrap();
    fs::write(outside.0.join("sub/item.txt"), "outside").unwrap();
    fs::write(outside.0.join("sub/other.txt"), "outside").unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);
    let mut visited = Vec::new();
    let result = ws.search_files_with_hook(
        "outside",
        SearchOptions {
            path: Some(start),
            ..Default::default()
        },
        SEARCH_MAX_BYTES,
        SNAPSHOT_MAX_FILES,
        |rel| {
            visited.push(rel.to_owned());
            if rel == swap_before {
                fs::rename(tmp.0.join("a"), tmp.0.join("parked")).unwrap();
                symlink(&outside.0, tmp.0.join("a")).unwrap();
            }
        },
    );
    assert!(visited.iter().any(|path| path == swap_before));
    (result, visited)
}

#[cfg(unix)]
#[test]
fn search_rechecks_walked_file_after_parent_swap() {
    let (result, _) = search_during_swap("a", "a/sub/item.txt");
    let result = result.unwrap();
    assert!(result.matches.is_empty());
    assert!(result.truncated);
}

#[cfg(unix)]
#[test]
fn search_never_enumerates_through_a_swapped_intermediate_directory() {
    let (result, visited) = search_during_swap("a/sub", "a/sub");
    let result = result.unwrap();
    assert_eq!(visited, ["a/sub"]);
    assert!(result.matches.is_empty());
    assert!(result.truncated);
}

#[cfg(unix)]
#[test]
fn single_file_search_rechecks_ancestors_after_validation() {
    let (result, _) = search_during_swap("a/sub/item.txt", "a/sub/item.txt");
    assert!(matches!(result, Err(Error::OutsideRoot(_))));
}

#[cfg(unix)]
#[test]
fn search_and_glob_do_not_read_excludes_through_a_symlinked_parent() {
    use std::os::unix::fs::symlink;

    let tmp = Temp::new();
    let outside = Temp::new();
    fs::create_dir(tmp.0.join(".git")).unwrap();
    fs::create_dir(tmp.0.join("sub")).unwrap();
    fs::write(tmp.0.join("sub/visible.txt"), "inside").unwrap();
    fs::write(outside.0.join("exclude"), "/sub/visible.txt\n").unwrap();
    symlink(&outside.0, tmp.0.join(".git/info")).unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);
    let found = ws
        .search_files(
            "inside",
            SearchOptions {
                path: Some("sub"),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(found.matches.len(), 1);
    assert_eq!(found.matches[0].path, "sub/visible.txt");
    let glob = ws.glob_files("*.txt", Some("sub")).unwrap();
    assert_eq!(glob.paths, ["sub/visible.txt"]);
}

#[test]
fn glob_files_matches_respects_gitignore_truncates_and_rejects_outside_root() {
    let tmp = Temp::new();
    fs::create_dir_all(tmp.0.join("src/nested")).unwrap();
    fs::create_dir_all(tmp.0.join(".git")).unwrap();
    fs::create_dir_all(tmp.0.join("target")).unwrap();
    fs::write(tmp.0.join(".gitignore"), "target/\n").unwrap();
    fs::write(tmp.0.join("root.rs"), "").unwrap();
    fs::write(tmp.0.join("src/lib.rs"), "").unwrap();
    fs::write(tmp.0.join("src/nested/mod.rs"), "").unwrap();
    fs::write(tmp.0.join("target/gen.rs"), "").unwrap();
    fs::write(tmp.0.join(".git/head.rs"), "").unwrap();

    let ws = tmp.open(AccessMode::ReadOnly);

    let all_rs = ws.glob_files("**/*.rs", None).unwrap();
    assert!(!all_rs.truncated);
    assert_eq!(all_rs.paths, ["root.rs", "src/lib.rs", "src/nested/mod.rs"]);

    let src_only = ws.glob_files("*.rs", Some("src")).unwrap();
    assert!(!src_only.truncated);
    assert_eq!(src_only.paths, ["src/lib.rs"]);

    let capped = ws
        .glob_files_with_limits("**/*.rs", None, 2, SNAPSHOT_MAX_FILES)
        .unwrap();
    assert!(capped.truncated);
    assert_eq!(capped.paths, ["root.rs", "src/lib.rs"]);

    assert!(matches!(
        ws.glob_files("[unclosed", None),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        ws.glob_files("*.rs", Some("../escape")),
        Err(Error::OutsideRoot(_))
    ));
}

#[test]
fn search_byte_budget_counts_match_separators() {
    let tmp = Temp::new();
    fs::write(tmp.0.join("a.txt"), "needle\nneedle\n").unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);
    // Envelope (32) + two 42-byte matches = 116, plus the comma = 117.
    let res = ws
        .search_files_with_limits("needle", SearchOptions::default(), 116, SNAPSHOT_MAX_FILES)
        .unwrap();
    assert_eq!(res.matches.len(), 1);
    assert!(res.truncated);
}

#[cfg(unix)]
#[test]
fn search_continues_past_a_non_utf8_filename() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let tmp = Temp::new();
    fs::write(tmp.0.join(OsStr::from_bytes(b"a\xff")), "needle\n").unwrap();
    fs::write(tmp.0.join("b.txt"), "other\n").unwrap();
    fs::write(tmp.0.join("c.txt"), "needle\n").unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);
    let result = ws.search_files("needle", SearchOptions::default()).unwrap();
    assert!(result.truncated);
    assert_eq!(result.matches.len(), 1);
    assert_eq!(result.matches[0].path, "c.txt");
}

#[cfg(unix)]
#[test]
fn search_files_continues_past_an_unreadable_file() {
    use std::os::unix::fs::PermissionsExt as _;

    if unsafe { nix::libc::geteuid() } == 0 {
        return;
    }
    let tmp = Temp::new();
    let locked = tmp.0.join("a.txt");
    fs::write(&locked, "needle\n").unwrap();
    fs::write(tmp.0.join("c.txt"), "needle\n").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);
    let result = ws.search_files("needle", SearchOptions::default()).unwrap();
    assert!(result.truncated);
    assert_eq!(result.matches.len(), 1);
    assert_eq!(result.matches[0].path, "c.txt");
}

#[cfg(unix)]
#[test]
fn search_and_glob_report_truncated_when_a_directory_is_unreadable() {
    use std::os::unix::fs::PermissionsExt as _;
    let tmp = Temp::new();
    fs::create_dir(tmp.0.join("locked")).unwrap();
    fs::write(tmp.0.join("locked/secret.txt"), "needle\n").unwrap();
    fs::write(tmp.0.join("open.txt"), "needle\n").unwrap();
    fs::set_permissions(tmp.0.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);
    let search = ws.search_files("needle", SearchOptions::default()).unwrap();
    let glob = ws.glob_files("**/*.txt", None).unwrap();
    fs::set_permissions(tmp.0.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(search.matches.len(), 1);
    assert!(
        search.truncated,
        "unreadable directory must not look complete"
    );
    assert_eq!(glob.paths, ["open.txt"]);
    assert!(
        glob.truncated,
        "unreadable directory must not look complete"
    );
}
