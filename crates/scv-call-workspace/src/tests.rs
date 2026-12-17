use super::*;
use sha2::{Digest, Sha256};

#[cfg(unix)]
mod editing_workflows {
    use super::*;

    #[test]
    fn patch_preserves_crlf_and_missing_final_newline() {
        let temp = Temp::new();
        let ws = temp.open(AccessMode::ReadWrite);
        let path = temp.0.join("notes.txt");
        fs::write(&path, b"heading\r\nold").unwrap();
        ws.apply_patch(concat!(
            "--- a/notes.txt\n",
            "+++ b/notes.txt\n",
            "@@ -1,2 +1,2 @@\n",
            " heading\r\n",
            "-old\n",
            "\\ No newline at end of file\n",
            "+new\n",
            "\\ No newline at end of file\n",
        ))
        .unwrap();
        assert_eq!(fs::read(path).unwrap(), b"heading\r\nnew");
    }

    #[test]
    fn patch_can_create_and_delete_in_one_batch() {
        let temp = Temp::new();
        let ws = temp.open(AccessMode::ReadWrite);
        fs::write(temp.0.join("old.txt"), "old\n").unwrap();
        ws.apply_patch(concat!(
            "--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+new\n",
            "--- a/old.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n",
        ))
        .unwrap();
        assert_eq!(fs::read_to_string(temp.0.join("new.txt")).unwrap(), "new\n");
        assert!(!temp.0.join("old.txt").exists());
    }

    #[test]
    fn patch_rejects_rename_without_changing_either_path() {
        let temp = Temp::new();
        let ws = temp.open(AccessMode::ReadWrite);
        fs::write(temp.0.join("old.txt"), "old\n").unwrap();
        let error = ws
            .apply_patch("diff --git a/old.txt b/new.txt\nsimilarity index 100%\nrename from old.txt\nrename to new.txt\n")
            .unwrap_err();
        assert!(error.to_string().contains("rename"));
        assert_eq!(fs::read_to_string(temp.0.join("old.txt")).unwrap(), "old\n");
        assert!(!temp.0.join("new.txt").exists());
    }

    #[test]
    fn patch_with_stale_second_file_does_not_apply_first_file() {
        let temp = Temp::new();
        let ws = temp.open(AccessMode::ReadWrite);
        let a = temp.0.join("a.txt");
        let b = temp.0.join("b.txt");
        fs::write(&a, "alpha\n").unwrap();
        fs::write(&b, "changed\n").unwrap();
        assert!(
            ws.apply_patch(concat!(
                "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-alpha\n+updated\n",
                "--- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-stale\n+updated\n",
            ))
            .is_err()
        );
        assert_eq!(fs::read_to_string(a).unwrap(), "alpha\n");
        assert_eq!(fs::read_to_string(b).unwrap(), "changed\n");
    }

    #[test]
    fn patch_uses_exact_offset_and_does_not_search_for_matching_context() {
        let temp = Temp::new();
        let ws = temp.open(AccessMode::ReadWrite);
        let path = temp.0.join("notes.txt");
        fs::write(&path, "intro\ncontext\nold\n").unwrap();
        let stale = "--- a/notes.txt\n+++ b/notes.txt\n@@ -1,2 +1,2 @@\n context\n-old\n+new\n";
        assert!(ws.apply_patch(stale).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "intro\ncontext\nold\n");
        let exact = stale.replace("-1,2 +1,2", "-2,2 +2,2");
        ws.apply_patch(&exact).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "intro\ncontext\nnew\n");
    }

    #[test]
    fn edit_rejects_bad_matches_and_accepts_unicode() {
        let temp = Temp::new();
        let ws = temp.open(AccessMode::ReadWrite);
        let path = temp.0.join("notes.txt");
        let original = "가나다\n같음 같음\n";
        fs::write(&path, original).unwrap();
        let edit = |old: &str, new: &str| (old.to_owned(), new.to_owned());
        for (invalid, reason) in [
            (vec![edit("가나", "A"), edit("나다", "B")], "overlaps"),
            (vec![edit("같음", "A")], "more than once"),
            (vec![edit("", "A")], "empty match"),
        ] {
            let error = ws.edit_file("notes.txt", &invalid).unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
        }
        ws.edit_file("notes.txt", &[edit("가나다", "수정됨")])
            .unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "수정됨\n같음 같음\n");
    }
}

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "scv-call-workspace-{}-{}",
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
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[cfg(unix)]
fn git_init(path: &std::path::Path) {
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn restricted_paths() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    for path in ["/absolute", "../escape", "a/../b", "bad\0name"] {
        assert!(ws.read_file(path, None, None).is_err());
        assert!(ws.write_file(path, "bad").is_err());
        assert!(ws.replace_in_file(path, "a", "b").is_err());
        assert!(ws.list_dir(path).is_err());
    }
    for path in [
        "a/.gIt/config",
        "a/.git./config",
        "a/.git /config",
        "GIT~1/config",
        ".git::$INDEX_ALLOCATION/config",
        ".g\u{200c}it/config",
        ".GIT",
    ] {
        assert!(
            matches!(ws.write_file(path, "bad"), Err(Error::OutsideRoot(_))),
            "write_file must reject {path:?}"
        );
        assert!(
            matches!(
                ws.replace_in_file(path, "a", "b"),
                Err(Error::OutsideRoot(_))
            ),
            "replace_in_file must reject {path:?}"
        );
        assert!(
            matches!(ws.read_file(path, None, None), Err(Error::NotFound(_))),
            "read_file must not block {path:?} as OutsideRoot"
        );
        assert!(
            matches!(ws.list_dir(path), Err(Error::NotFound(_))),
            "list_dir must not block {path:?} as OutsideRoot"
        );
    }
    fs::create_dir(tmp.0.join(".GiT")).unwrap();
    fs::write(tmp.0.join(".GiT/config"), "ok\n").unwrap();
    assert!(ws.list_dir("").unwrap().is_empty());
    assert_eq!(
        ws.list_dir(".GiT")
            .unwrap()
            .into_iter()
            .map(|e| e.path)
            .collect::<Vec<_>>(),
        [".GiT/config"]
    );
    assert_eq!(
        ws.read_file(".GiT/config", None, None).unwrap().lines,
        ["ok"]
    );
    assert!(matches!(
        ws.write_file(".GiT/config", "bad"),
        Err(Error::OutsideRoot(_))
    ));
}

#[test]
fn dotgit_component_variants_are_rejected() {
    for name in [
        ".git",
        ".GIT",
        ".gIt",
        ".git.",
        ".git ",
        ".git. . ",
        "GIT~1",
        "git~1",
        "GIT~12",
        ".git~1",
        ".git::$INDEX_ALLOCATION",
        ".git:$DATA",
        ".git:stream",
        "git~1:stream",
        ".g\u{200c}it",
        ".g\u{200d}it",
        ".g\u{200e}it",
        ".g\u{200f}it",
        ".g\u{202a}it",
        ".g\u{202e}it",
        ".g\u{206a}it",
        ".g\u{206f}it",
        ".g\u{feff}it",
        ".git.\u{200c} ",
    ] {
        assert!(
            is_dotgit_component(std::ffi::OsStr::new(name)),
            "{name:?} must be rejected"
        );
    }
    for name in [
        ".gitignore",
        ".github",
        "git",
        ".git2",
        "git~",
        "git~x",
        "GIT~",
        "GIT~1a",
        ".git-old",
        " .git",
        "foo",
        "",
        "...",
    ] {
        assert!(
            !is_dotgit_component(std::ffi::OsStr::new(name)),
            "{name:?} must be allowed"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn dotgit_variants_are_hidden_from_listing_and_snapshot() {
    let temp = Temp::new();
    for name in [
        ".git.",
        ".git ",
        "GIT~1",
        ".git~1",
        ".git::$INDEX_ALLOCATION",
        ".g\u{200c}it",
    ] {
        fs::create_dir(temp.0.join(name)).unwrap();
        fs::write(temp.0.join(name).join("config"), "secret").unwrap();
    }
    for name in [".gitignore", ".github", "git", ".git2"] {
        fs::write(temp.0.join(name), "allowed").unwrap();
    }
    let workspace = temp.open(AccessMode::ReadWrite);
    let mut names: Vec<_> = workspace
        .list_dir("")
        .unwrap()
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    names.sort();
    assert_eq!(names, [".git2", ".github", ".gitignore", "git"]);

    for variant in [
        ".git.",
        ".git ",
        "GIT~1",
        ".git~1",
        ".git::$INDEX_ALLOCATION",
        ".g\u{200c}it",
    ] {
        let listed: Vec<_> = workspace
            .list_dir(variant)
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert_eq!(listed, [format!("{variant}/config")]);
        assert_eq!(
            workspace
                .read_file(&format!("{variant}/config"), None, None)
                .unwrap()
                .lines,
            ["secret"]
        );
        assert!(matches!(
            workspace.write_file(&format!("{variant}/config"), "bad"),
            Err(Error::OutsideRoot(_))
        ));
        assert!(matches!(
            workspace.replace_in_file(&format!("{variant}/config"), "secret", "bad"),
            Err(Error::OutsideRoot(_))
        ));
    }

    let snapshot = workspace.snapshot().unwrap();
    let entries = snapshot.tree.expect("non-git tree snapshot");
    let tree_paths: Vec<_> = entries.iter().map(TreeEntry::path).collect();
    for allowed in [".git2", ".github", ".gitignore", "git"] {
        assert!(tree_paths.contains(&allowed), "{allowed} missing");
    }
    assert!(
        tree_paths.iter().all(|path| {
            !path.starts_with(".git.")
                && !path.starts_with(".git ")
                && !path.starts_with("GIT~")
                && !path.starts_with(".git~")
                && !path.starts_with(".git:")
                && !path.starts_with(".g\u{200c}it")
        }),
        "dotgit variant leaked into tree: {tree_paths:?}"
    );
}

#[cfg(unix)]
#[test]
fn workspace_git_directory_identity_is_rejected() {
    let temp = Temp::new();
    fs::create_dir(temp.0.join(".git")).unwrap();
    fs::create_dir(temp.0.join("normal")).unwrap();
    let workspace = temp.open(AccessMode::ReadOnly);
    let git = fs::metadata(temp.0.join(".git")).unwrap();
    let normal = fs::metadata(temp.0.join("normal")).unwrap();
    assert!(matches!(
        workspace.reject_git_dir(&git, ".git"),
        Err(Error::OutsideRoot(_))
    ));
    assert!(workspace.reject_git_dir(&normal, "normal").is_ok());
}

#[cfg(unix)]
#[test]
fn symlinks_do_not_escape() {
    use std::os::unix::fs::symlink;
    let tmp = Temp::new();
    let outside = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    fs::write(outside.0.join("file"), "original").unwrap();
    symlink(&outside.0, tmp.0.join("dir")).unwrap();
    symlink(outside.0.join("file"), tmp.0.join("link")).unwrap();
    for path in ["dir/file", "link"] {
        assert!(ws.read_file(path, None, None).is_err());
        assert!(ws.write_file(path, "changed").is_err());
        assert!(ws.replace_in_file(path, "original", "changed").is_err());
    }
    assert!(ws.list_dir("dir").is_err());
    assert!(ws.write_file("dir/new", "bad").is_err());
    assert_eq!(
        fs::read_to_string(outside.0.join("file")).unwrap(),
        "original"
    );
    assert!(!outside.0.join("new").exists());
}

#[test]
fn read_only_precedes_validation() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadOnly);
    assert!(matches!(ws.write_file("../bad", ""), Err(Error::ReadOnly)));
    assert!(matches!(
        ws.replace_in_file("missing", "", ""),
        Err(Error::ReadOnly)
    ));
}

#[test]
fn unique_replacement_and_slices() {
    let tmp = Temp::new();
    let ws = tmp.open(AccessMode::ReadWrite);
    ws.write_file("file", "one\ntwo\ntwo\n").unwrap();
    for old in ["missing", "two", ""] {
        assert!(matches!(
            ws.replace_in_file("file", old, "bad"),
            Err(Error::Invalid(_))
        ));
    }
    ws.replace_in_file("file", "one", "first").unwrap();
    let slice = ws.read_file("file", None, Some(2)).unwrap();
    assert_eq!(slice.lines, ["first", "two"]);
    assert_eq!(slice.total_lines, 3);
    assert!(slice.truncated);
    fs::write(tmp.0.join("big"), "a".repeat(1024 * 1024 + 1)).unwrap();
    assert!(matches!(
        ws.read_file("big", None, None),
        Err(Error::TooLarge { .. })
    ));
}

#[test]
fn snapshot_detects_content_with_unchanged_status() {
    let tmp = Temp::new();
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(&tmp.0)
        .status()
        .unwrap();
    assert!(init.success());
    let ws = tmp.open(AccessMode::ReadWrite);
    ws.write_file("a file", "first").unwrap();
    let before = ws.snapshot().unwrap();
    assert_eq!(before.head, None);
    assert_eq!(before.dirty_hashes.len(), 1);
    assert!(before.tree.is_none());
    assert!(!before.differs(&ws.snapshot().unwrap()));
    ws.write_file("a file", "other").unwrap();
    let after = ws.snapshot().unwrap();
    assert_eq!(before.status, after.status);
    assert!(before.differs(&after));
}

#[test]
#[cfg(target_os = "linux")]
fn planted_bare_repository_is_not_used() {
    // An assistant with write access plants bare-repository files at the root of a
    // workspace that is not a git repository; git must not pick them up.
    let temp = Temp::new();
    let marker = temp.0.join("ran");
    fs::create_dir_all(temp.0.join("objects")).unwrap();
    fs::create_dir_all(temp.0.join("refs")).unwrap();
    fs::write(temp.0.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        temp.0.join("config"),
        format!(
            "[core]\n\tbare = false\n\tworktree = {}\n[filter \"x\"]\n\tclean = touch {}\n",
            temp.0.display(),
            marker.display()
        ),
    )
    .unwrap();
    fs::write(temp.0.join(".gitattributes"), "* filter=x\n").unwrap();
    fs::write(temp.0.join("file.txt"), "content\n").unwrap();
    let workspace = temp.open(AccessMode::ReadOnly);
    assert!(matches!(workspace.git_status(), Err(Error::Git(_))));
    let snapshot = workspace.snapshot().unwrap();
    assert!(
        snapshot
            .tree
            .as_ref()
            .is_some_and(|entries| entries.iter().any(|entry| entry.path() == "file.txt"))
    );
    assert!(!marker.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn non_git_snapshot_records_files_and_symlinks_without_following() {
    use std::os::unix::fs::symlink;
    let temp = Temp::new();
    fs::create_dir_all(temp.0.join("sub")).unwrap();
    fs::create_dir_all(temp.0.join(".GiT")).unwrap();
    fs::write(temp.0.join(".GiT").join("config"), "ignored").unwrap();
    fs::write(temp.0.join("sub").join("a.txt"), "hello").unwrap();
    let outside = Temp::new();
    fs::write(outside.0.join("target.txt"), "outside").unwrap();
    symlink(outside.0.join("target.txt"), temp.0.join("link")).unwrap();

    let workspace = temp.open(AccessMode::ReadOnly);
    let before = workspace.snapshot().unwrap();
    let entries = before.tree.as_ref().expect("non-git tree snapshot");
    assert_eq!(entries.len(), 3);
    let expected_hash = format!("{:x}", Sha256::digest(b"hello"));
    let expected_target = outside.0.join("target.txt").to_string_lossy().into_owned();
    assert!(entries.iter().any(|entry| matches!(
        entry,
        TreeEntry::Dir { path, executable } if path == "sub" && *executable
    )));
    assert!(entries.iter().any(|entry| matches!(
        entry,
        TreeEntry::File { path, size: 5, sha256, executable: false }
            if path == "sub/a.txt" && sha256 == &expected_hash
    )));
    assert!(entries.iter().any(|entry| matches!(
        entry,
        TreeEntry::Symlink { path, target }
            if path == "link" && target == &expected_target
    )));

    fs::write(outside.0.join("target.txt"), "changed target").unwrap();
    assert!(!before.differs(&workspace.snapshot().unwrap()));
    fs::write(temp.0.join("sub").join("a.txt"), "hello!").unwrap();
    assert!(before.differs(&workspace.snapshot().unwrap()));
}

#[test]
#[cfg(target_os = "linux")]
fn non_git_snapshot_reports_size_limit() {
    let temp = Temp::new();
    let large = fs::File::create(temp.0.join("large.bin")).unwrap();
    large.set_len(SNAPSHOT_MAX_BYTES + 1).unwrap();
    let workspace = temp.open(AccessMode::ReadOnly);
    let error = workspace.snapshot().unwrap_err();
    assert!(
        matches!(error, Error::SnapshotTooLarge(_)),
        "unexpected error: {error}"
    );
    assert!(
        error
            .to_string()
            .starts_with("workspace too large for snapshot:")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn snapshot_records_empty_dirs_specials_and_exec_changes() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixListener;
    let temp = Temp::new();
    let outside = Temp::new();
    fs::create_dir(temp.0.join("empty")).unwrap();
    fs::write(temp.0.join("script.sh"), "echo hi\n").unwrap();
    nix::unistd::mkfifo(
        &temp.0.join("pipe"),
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .unwrap();
    let _sock = UnixListener::bind(temp.0.join("sock")).unwrap();
    fs::write(outside.0.join("secret.txt"), "secret").unwrap();
    symlink(&outside.0, temp.0.join("escape")).unwrap();

    let workspace = temp.open(AccessMode::ReadOnly);
    let before = workspace.snapshot().unwrap();
    let entries = before.tree.as_ref().expect("non-git tree snapshot");
    assert!(entries.iter().any(|entry| matches!(
        entry,
        TreeEntry::Dir { path, executable } if path == "empty" && *executable
    )));
    assert!(entries.iter().any(|entry| matches!(
        entry,
        TreeEntry::Special { path, file_type } if path == "pipe" && file_type == "fifo"
    )));
    assert!(entries.iter().any(|entry| matches!(
        entry,
        TreeEntry::Special { path, file_type } if path == "sock" && file_type == "socket"
    )));
    assert!(entries.iter().any(|entry| matches!(
        entry,
        TreeEntry::File { path, executable: false, .. } if path == "script.sh"
    )));
    assert!(entries.iter().any(|entry| matches!(
        entry,
        TreeEntry::Symlink { path, .. } if path == "escape"
    )));
    assert!(
        entries
            .iter()
            .all(|entry| !entry.path().starts_with("escape/")
                && !entry.path().contains("secret.txt")),
        "symlinked directory was traversed: {entries:?}"
    );

    let mut permissions = fs::metadata(temp.0.join("script.sh"))
        .unwrap()
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(temp.0.join("script.sh"), permissions).unwrap();
    let executable = workspace.snapshot().unwrap();
    assert!(before.differs(&executable));
    assert!(
        executable
            .tree
            .as_ref()
            .unwrap()
            .iter()
            .any(|entry| matches!(
                entry,
                TreeEntry::File { path, executable: true, .. } if path == "script.sh"
            ))
    );

    fs::remove_dir(temp.0.join("empty")).unwrap();
    assert!(executable.differs(&workspace.snapshot().unwrap()));
}

#[cfg(target_os = "linux")]
#[test]
fn snapshot_limit_counts_directories() {
    let temp = Temp::new();
    fs::create_dir(temp.0.join("a")).unwrap();
    fs::create_dir(temp.0.join("b")).unwrap();
    let workspace = temp.open(AccessMode::ReadOnly);
    assert!(workspace.tree_snapshot_with_limit(2).is_ok());
    let error = workspace.tree_snapshot_with_limit(1).unwrap_err();
    assert!(
        matches!(error, Error::SnapshotTooLarge(_)),
        "unexpected error: {error}"
    );
}

#[cfg(unix)]
#[test]
fn git_rejects_symlinked_dot_git() {
    use std::os::unix::fs::symlink;
    let workspace = Temp::new();
    let outside = Temp::new();
    git_init(&outside.0);
    symlink(outside.0.join(".git"), workspace.0.join(".git")).unwrap();
    let ws = workspace.open(AccessMode::ReadOnly);
    assert!(matches!(ws.git_status(), Err(Error::Git(_))));
    assert!(matches!(ws.git_diff(false, &[]), Err(Error::Git(_))));

    let internal = Temp::new();
    git_init(&internal.0);
    fs::rename(internal.0.join(".git"), internal.0.join("real-git")).unwrap();
    symlink(internal.0.join("real-git"), internal.0.join(".git")).unwrap();
    let ws = internal.open(AccessMode::ReadOnly);
    assert!(matches!(ws.git_status(), Err(Error::Git(_))));
}

#[cfg(unix)]
#[test]
fn git_rejects_gitdir_file_outside_workspace() {
    let workspace = Temp::new();
    let outside = Temp::new();
    git_init(&outside.0);
    fs::write(
        workspace.0.join(".git"),
        format!("gitdir: {}\n", outside.0.join(".git").display()),
    )
    .unwrap();
    let ws = workspace.open(AccessMode::ReadOnly);
    assert!(matches!(ws.git_status(), Err(Error::Git(_))));
    assert!(matches!(ws.git_diff(false, &[]), Err(Error::Git(_))));
    assert!(ws.snapshot().is_err());
}

#[cfg(unix)]
#[test]
fn git_rejects_gitdir_file_inside_workspace_outside_dot_git() {
    let workspace = Temp::new();
    git_init(&workspace.0);
    fs::rename(workspace.0.join(".git"), workspace.0.join("real-git")).unwrap();
    fs::write(workspace.0.join(".git"), "gitdir: real-git\n").unwrap();
    let ws = workspace.open(AccessMode::ReadOnly);
    assert!(matches!(ws.git_status(), Err(Error::Git(_))));
    assert!(matches!(ws.git_diff(false, &[]), Err(Error::Git(_))));
    assert!(ws.snapshot().is_err());
}

#[cfg(unix)]
#[test]
fn git_accepts_standard_linked_worktree() {
    let repo = Temp::new();
    let worktree_parent = Temp::new();
    let worktree = worktree_parent.0.join("wt");
    git_init(&repo.0);
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo.0)
        .args(["worktree", "add", "-b", "wt-branch"])
        .arg(&worktree)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git worktree add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let ws = Workspace::open(&worktree, AccessMode::ReadOnly).unwrap();
    assert!(ws.git_status().is_ok());
    assert!(ws.git_diff(false, &[]).is_ok());
    let snapshot = ws.snapshot().unwrap();
    assert!(snapshot.tree.is_none());
}

#[cfg(unix)]
#[test]
fn git_accepts_main_worktree_with_linked_worktree() {
    // Regression: without extensions.worktreeConfig, enumerating the
    // --worktree config scope fails once any linked worktree exists,
    // which broke every git call in the main worktree too.
    let repo = Temp::new();
    let worktree_parent = Temp::new();
    let worktree = worktree_parent.0.join("wt");
    git_init(&repo.0);
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo.0)
        .args(["config", "--local", "extensions.worktreeConfig", "false"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo.0)
        .args(["worktree", "add", "-b", "wt-branch"])
        .arg(&worktree)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git worktree add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let ws = Workspace::open(&repo.0, AccessMode::ReadOnly).unwrap();
    assert!(ws.git_status().is_ok());
    assert!(ws.git_diff(false, &[]).is_ok());
    let snapshot = ws.snapshot().unwrap();
    assert!(snapshot.tree.is_none());
}

#[cfg(unix)]
#[test]
fn git_accepts_standard_submodule() {
    let sub_origin = Temp::new();
    git_init(&sub_origin.0);
    fs::write(sub_origin.0.join("lib.txt"), "hello\n").unwrap();
    let add = std::process::Command::new("git")
        .arg("-C")
        .arg(&sub_origin.0)
        .args(["add", "lib.txt"])
        .output()
        .unwrap();
    assert!(add.status.success());
    let commit = std::process::Command::new("git")
        .arg("-C")
        .arg(&sub_origin.0)
        .args([
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=test",
            "commit",
            "-m",
            "init",
        ])
        .output()
        .unwrap();
    assert!(
        commit.status.success(),
        "sub commit failed: {}",
        String::from_utf8_lossy(&commit.stderr)
    );

    let super_repo = Temp::new();
    git_init(&super_repo.0);
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&super_repo.0)
        .args(["-c", "protocol.file.allow=always", "submodule", "add"])
        .arg(&sub_origin.0)
        .arg("sub")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git submodule add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let sub_path = super_repo.0.join("sub");
    let ws = Workspace::open(&sub_path, AccessMode::ReadOnly).unwrap();
    assert!(ws.git_status().is_ok());
    assert!(ws.git_diff(false, &[]).is_ok());
    let snapshot = ws.snapshot().unwrap();
    assert!(snapshot.tree.is_none());
}

#[test]
fn write_file_and_replace_in_file_enforce_1mib_limit() {
    let temp = Temp::new();
    let ws = temp.open(AccessMode::ReadWrite);

    let too_big = "a".repeat(MAX_FILE_BYTES as usize + 1);
    assert!(matches!(
        ws.write_file("big.txt", &too_big),
        Err(Error::TooLarge { .. })
    ));
    assert!(!temp.0.join("big.txt").exists());

    let exact = "a".repeat(MAX_FILE_BYTES as usize);
    ws.write_file("exact.txt", &exact).unwrap();
    assert_eq!(
        fs::read_to_string(temp.0.join("exact.txt")).unwrap().len(),
        MAX_FILE_BYTES as usize
    );

    let base = format!("{}MARKER", "b".repeat(600 * 1024));
    ws.write_file("grow.txt", &base).unwrap();
    let replacement = "c".repeat(600 * 1024);
    assert!(matches!(
        ws.replace_in_file("grow.txt", "MARKER", &replacement),
        Err(Error::TooLarge { .. })
    ));
    assert_eq!(fs::read_to_string(temp.0.join("grow.txt")).unwrap(), base);
}

#[test]
fn read_file_slice_caps_selected_lines_and_counts_the_rest() {
    let temp = Temp::new();
    let ws = temp.open(AccessMode::ReadOnly);
    let large = "x".repeat(MAX_FILE_BYTES as usize + 1);
    fs::write(temp.0.join("big"), format!("{large}\nsecond\r\nlast")).unwrap();
    let slice = ws.read_file_slice("big", 2, Some(1)).unwrap();
    assert_eq!(slice.lines, ["second"]);
    assert_eq!(slice.total_lines, 3);
    assert!(slice.truncated);
    let past = ws.read_file_slice("big", 4, None).unwrap();
    assert!(past.lines.is_empty());
    assert_eq!(past.total_lines, 3);
    assert!(!past.truncated);
    assert!(matches!(
        ws.read_file_slice("big", 1, Some(1)),
        Err(Error::TooLarge { .. })
    ));
}

#[test]
fn numbered_text_numbers_from_start_line_and_caps_the_text() {
    let temp = Temp::new();
    let ws = temp.open(AccessMode::ReadOnly);
    fs::write(temp.0.join("f"), "a\n\tb\n\nd\n").unwrap();
    let slice = ws.read_file_slice("f", 2, Some(2)).unwrap();
    assert_eq!(slice.numbered_text().unwrap(), "2\t\tb\n3\t");
    let past = ws.read_file_slice("f", 9, None).unwrap();
    assert_eq!(past.numbered_text().unwrap(), "");
    // The source slice fits 1 MiB, but its numbered form does not.
    let line = "x".repeat(MAX_FILE_BYTES as usize - 1);
    fs::write(temp.0.join("edge"), format!("{line}\n")).unwrap();
    let edge = ws.read_file_slice("edge", 1, None).unwrap();
    assert_eq!(edge.lines.len(), 1);
    assert!(matches!(edge.numbered_text(), Err(Error::TooLarge { .. })));
}

#[test]
fn append_creates_and_extends_without_clobbering_concurrent_edits() {
    let temp = Temp::new();
    let ws = temp.open(AccessMode::ReadWrite);
    ws.append_file("note", "first").unwrap();
    ws.append_file("note", " second").unwrap();
    assert_eq!(
        fs::read_to_string(temp.0.join("note")).unwrap(),
        "first second"
    );
    for path in ["note", "new"] {
        let err = ws.append_file_with_hook(path, " third", || {
            fs::write(temp.0.join(path), "owner").unwrap();
        });
        assert!(matches!(err, Err(Error::Invalid(_))));
        assert_eq!(fs::read_to_string(temp.0.join(path)).unwrap(), "owner");
    }
    assert!(matches!(
        ws.append_file("note", &"a".repeat(MAX_FILE_BYTES as usize)),
        Err(Error::TooLarge { .. })
    ));
    assert!(matches!(
        ws.append_file("../escape", "x"),
        Err(Error::OutsideRoot(_))
    ));
}

#[test]
fn read_file_validates_zero_limit_and_clamps_large_limit() {
    let temp = Temp::new();
    let content = (1..=2500)
        .map(|i| format!("line-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(temp.0.join("many.txt"), &content).unwrap();
    let ws = temp.open(AccessMode::ReadOnly);

    assert!(matches!(
        ws.read_file("many.txt", Some(1), Some(0)),
        Err(Error::Invalid(_))
    ));

    let slice = ws.read_file("many.txt", Some(1), Some(5000)).unwrap();
    assert_eq!(slice.lines.len(), MAX_READ_LINES);
    assert_eq!(slice.total_lines, 2500);
    assert!(slice.truncated);
    assert_eq!(slice.lines[0], "line-1");
    assert_eq!(
        slice.lines[MAX_READ_LINES - 1],
        format!("line-{MAX_READ_LINES}")
    );
}

#[test]
fn git_diff_rejects_empty_path_and_normalizes_relative_paths() {
    let temp = Temp::new();
    git_init(&temp.0);
    fs::write(temp.0.join("a.txt"), "before\n").unwrap();
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&temp.0)
            .args(["add", "a.txt"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&temp.0)
            .args([
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=test",
                "commit",
                "-m",
                "init",
            ])
            .status()
            .unwrap()
            .success()
    );
    fs::write(temp.0.join("a.txt"), "after\n").unwrap();

    let ws = temp.open(AccessMode::ReadOnly);
    assert!(matches!(
        ws.git_diff(false, &[String::new()]),
        Err(Error::Invalid(_))
    ));
    let diff = ws.git_diff(false, &["./a.txt".to_string()]).unwrap();
    assert!(diff.contains("-before"), "{diff}");
    assert!(diff.contains("+after"), "{diff}");
}

#[test]
fn git_diff_and_git_status_enforce_output_byte_limit() {
    let temp = Temp::new();
    git_init(&temp.0);
    fs::write(temp.0.join("big.txt"), "start\n").unwrap();
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&temp.0)
            .args(["add", "big.txt"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&temp.0)
            .args([
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=test",
                "commit",
                "-m",
                "init",
            ])
            .status()
            .unwrap()
            .success()
    );
    let large_body = "x".repeat(2 * 1024 * 1024 + 4096);
    fs::write(temp.0.join("big.txt"), large_body).unwrap();

    let ws = temp.open(AccessMode::ReadOnly);
    assert!(matches!(
        ws.git_diff(false, &[]),
        Err(Error::TooLarge { .. })
    ));

    // git_status enforces its byte bound too (verified with a small test bound).
    assert!(matches!(
        ws.git_status_with_limit(4),
        Err(Error::TooLarge { .. })
    ));
}

#[cfg(unix)]
#[test]
fn write_file_new_file_follows_umask_and_preserves_existing_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = Temp::new();
    let ws = temp.open(AccessMode::ReadWrite);

    // Reference file created with default 0o666 & !umask, masked to 0o644 & !umask.
    fs::File::create(temp.0.join("ref.txt")).unwrap();
    let expected_new_mode = fs::metadata(temp.0.join("ref.txt"))
        .unwrap()
        .permissions()
        .mode()
        & 0o644;

    ws.write_file("fresh.txt", "hello\n").unwrap();
    let fresh_mode = fs::metadata(temp.0.join("fresh.txt"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(fresh_mode, expected_new_mode);

    fs::write(temp.0.join("exec.sh"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(temp.0.join("exec.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    ws.write_file("exec.sh", "#!/bin/sh\necho ok\n").unwrap();
    let exec_mode = fs::metadata(temp.0.join("exec.sh"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(exec_mode, 0o755);
}

#[cfg(unix)]
#[test]
fn git_rejects_commondir_outside_workspace() {
    let workspace = Temp::new();
    let outside = Temp::new();
    git_init(&workspace.0);
    fs::rename(workspace.0.join(".git"), workspace.0.join("real-git")).unwrap();
    fs::write(workspace.0.join(".git"), "gitdir: real-git\n").unwrap();
    fs::write(
        workspace.0.join("real-git").join("commondir"),
        format!("{}\n", outside.0.display()),
    )
    .unwrap();
    let ws = workspace.open(AccessMode::ReadOnly);
    assert!(matches!(ws.git_status(), Err(Error::Git(_))));
}

#[cfg(target_os = "linux")]
#[test]
fn concurrent_non_git_snapshots_do_not_corrupt_entries() {
    use std::sync::{Arc, Barrier};

    let temp = Temp::new();
    let count = 1_200usize;
    for i in 0..count {
        let name = format!("entry-{i:04}-{}", "x".repeat(64));
        fs::write(temp.0.join(name), "").unwrap();
    }
    let ws = Arc::new(temp.open(AccessMode::ReadOnly));
    let threads = 8usize;
    let rounds = 15usize;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::with_capacity(threads);
    for _ in 0..threads {
        let ws = Arc::clone(&ws);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            for _ in 0..rounds {
                barrier.wait();
                let snap = ws.snapshot().unwrap();
                let entries = snap.tree.expect("non-git snapshot");
                assert_eq!(entries.len(), count);
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
}

#[cfg(unix)]
#[test]
fn git_snapshot_enforces_size_limit() {
    let temp = Temp::new();
    git_init(&temp.0);
    let large = fs::File::create(temp.0.join("large.bin")).unwrap();
    large.set_len(SNAPSHOT_MAX_BYTES + 1).unwrap();
    let ws = temp.open(AccessMode::ReadOnly);
    let err = ws.snapshot().unwrap_err();
    assert!(
        matches!(err, Error::SnapshotTooLarge(_)),
        "unexpected error: {err}"
    );
}

#[cfg(unix)]
#[test]
fn git_snapshot_enforces_entry_limit() {
    use std::io::Write as _;
    use std::process::Stdio;

    let temp = Temp::new();
    git_init(&temp.0);
    fs::write(temp.0.join("seed"), "").unwrap();
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&temp.0)
        .args(["hash-object", "-w", "seed"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let oid = std::str::from_utf8(&out.stdout).unwrap().trim();
    fs::remove_file(temp.0.join("seed")).unwrap();

    let mut child = std::process::Command::new("git")
        .arg("-C")
        .arg(&temp.0)
        .args(["update-index", "--index-info"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut input = std::io::BufWriter::new(child.stdin.take().unwrap());
        for i in 0..=SNAPSHOT_MAX_FILES {
            writeln!(input, "100644 {oid}\tf{i:05}").unwrap();
        }
        input.flush().unwrap();
    }
    assert!(child.wait().unwrap().success());

    let ws = temp.open(AccessMode::ReadOnly);
    let err = ws.snapshot().unwrap_err();
    assert!(
        matches!(err, Error::SnapshotTooLarge(_)),
        "unexpected error: {err}"
    );
}

#[cfg(unix)]
#[test]
fn read_file_and_list_dir_reject_fifo_without_blocking() {
    let temp = Temp::new();
    fs::write(temp.0.join("plain.txt"), "ok\n").unwrap();
    nix::unistd::mkfifo(
        &temp.0.join("pipe"),
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .unwrap();

    let ws_read = temp.open(AccessMode::ReadOnly);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(ws_read.read_file("pipe", None, None));
    });
    assert!(matches!(
        rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(),
        Err(Error::Invalid(_))
    ));

    let ws_list = temp.open(AccessMode::ReadOnly);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send((ws_list.list_dir("pipe"), ws_list.list_dir("plain.txt")));
    });
    let (pipe_res, file_res) = rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
    assert!(pipe_res.is_err());
    assert!(file_res.is_err());
}

#[test]
fn list_dir_enforces_entry_limit() {
    let temp = Temp::new();
    for i in 0..=SNAPSHOT_MAX_FILES {
        fs::File::create(temp.0.join(format!("e{i:05}"))).unwrap();
    }
    let ws = temp.open(AccessMode::ReadOnly);
    let err = ws.list_dir("").unwrap_err();
    assert!(
        matches!(err, Error::TooLarge { .. }),
        "unexpected error: {err}"
    );
}

#[test]
fn list_dir_on_a_non_directory_is_invalid_input() {
    let temp = Temp::new();
    fs::write(temp.0.join("plain.txt"), "hello\n").unwrap();
    fs::create_dir(temp.0.join("dir")).unwrap();
    let ws = temp.open(AccessMode::ReadOnly);
    let err = ws.list_dir("plain.txt").unwrap_err();
    assert!(
        matches!(err, Error::Invalid(_)),
        "listing a regular file must be invalid input, got: {err}"
    );
    assert!(ws.list_dir("dir").unwrap().is_empty());
    assert!(!ws.list_dir("").unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn list_dir_skips_git_dir_identity_alias() {
    use std::os::unix::fs::MetadataExt;

    let temp = Temp::new();
    fs::create_dir(temp.0.join("alias_git")).unwrap();
    fs::write(temp.0.join("visible.txt"), "ok").unwrap();
    let mut ws = temp.open(AccessMode::ReadOnly);
    let alias_meta = fs::metadata(temp.0.join("alias_git")).unwrap();
    ws.git_dirs.push((alias_meta.dev(), alias_meta.ino()));

    let names: Vec<_> = ws
        .list_dir("")
        .unwrap()
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    assert_eq!(names, ["visible.txt"]);
}

#[cfg(target_os = "linux")]
#[test]
fn non_git_snapshot_counts_path_bytes_toward_size_limit() {
    let temp = Temp::new();
    let exact = fs::File::create(temp.0.join("exact.bin")).unwrap();
    exact.set_len(SNAPSHOT_MAX_BYTES).unwrap();
    let ws = temp.open(AccessMode::ReadOnly);
    let err = ws.snapshot().unwrap_err();
    assert!(
        matches!(err, Error::SnapshotTooLarge(_)),
        "unexpected error: {err}"
    );
}

#[cfg(unix)]
#[test]
fn git_diff_rejects_more_than_256_paths() {
    let temp = Temp::new();
    git_init(&temp.0);
    fs::write(temp.0.join("a.txt"), "hello\n").unwrap();
    let ws = temp.open(AccessMode::ReadOnly);

    let ok_paths = vec!["a.txt".to_string(); 256];
    assert!(ws.git_diff(false, &ok_paths).is_ok());

    let too_many = vec!["a.txt".to_string(); 257];
    let err = ws.git_diff(false, &too_many).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "unexpected error: {err}");
}

#[cfg(unix)]
#[test]
fn workspace_registers_git_dir_identity_for_worktree_and_submodule() {
    use std::os::unix::fs::MetadataExt;

    let repo = Temp::new();
    let worktree_parent = Temp::new();
    let worktree = worktree_parent.0.join("wt");
    git_init(&repo.0);
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo.0)
        .args(["worktree", "add", "-b", "wt-branch"])
        .arg(&worktree)
        .output()
        .unwrap();
    assert!(out.status.success());

    let wt_ws = Workspace::open(&worktree, AccessMode::ReadOnly).unwrap();
    let wt_git_meta = fs::metadata(repo.0.join(".git/worktrees/wt")).unwrap();
    assert!(wt_ws.is_git_dir_identity(wt_git_meta.dev(), wt_git_meta.ino()));
    assert!(matches!(
        wt_ws.reject_git_dir(&wt_git_meta, "wt-git"),
        Err(Error::OutsideRoot(_))
    ));

    let sub_origin = Temp::new();
    git_init(&sub_origin.0);
    fs::write(sub_origin.0.join("lib.txt"), "hello\n").unwrap();
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&sub_origin.0)
            .args(["add", "lib.txt"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&sub_origin.0)
            .args([
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=test",
                "commit",
                "-qm",
                "init",
            ])
            .status()
            .unwrap()
            .success()
    );
    let super_repo = Temp::new();
    git_init(&super_repo.0);
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&super_repo.0)
            .args(["-c", "protocol.file.allow=always", "submodule", "add"])
            .arg(&sub_origin.0)
            .arg("sub")
            .status()
            .unwrap()
            .success()
    );

    let sub_ws = Workspace::open(&super_repo.0.join("sub"), AccessMode::ReadOnly).unwrap();
    let sub_git_meta = fs::metadata(super_repo.0.join(".git/modules/sub")).unwrap();
    assert!(sub_ws.is_git_dir_identity(sub_git_meta.dev(), sub_git_meta.ino()));
    assert!(matches!(
        sub_ws.reject_git_dir(&sub_git_meta, "sub-git"),
        Err(Error::OutsideRoot(_))
    ));
}

#[cfg(unix)]
#[test]
fn git_dir_rejects_oversized_pointer_files_and_fifo_commondir() {
    let repo = Temp::new();
    let worktree_parent = Temp::new();
    let worktree = worktree_parent.0.join("wt");
    git_init(&repo.0);
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo.0)
        .args(["worktree", "add", "-b", "wt-branch"])
        .arg(&worktree)
        .output()
        .unwrap();
    assert!(out.status.success());

    let dot_git_path = worktree.join(".git");
    let orig_dot_git = fs::read_to_string(&dot_git_path).unwrap();
    let padded_dot_git = format!("{}{}\n", orig_dot_git.trim_end(), " ".repeat(9 * 1024));
    fs::write(&dot_git_path, padded_dot_git).unwrap();
    let ws = Workspace::open(&worktree, AccessMode::ReadOnly).unwrap();
    assert!(matches!(ws.git_status(), Err(Error::Git(_))));

    // Restore .git file and test oversized commondir.
    fs::write(&dot_git_path, &orig_dot_git).unwrap();
    let commondir_path = repo.0.join(".git/worktrees/wt/commondir");
    let orig_commondir = fs::read_to_string(&commondir_path).unwrap();
    let padded_commondir = format!("{}{}\n", orig_commondir.trim_end(), " ".repeat(9 * 1024));
    fs::write(&commondir_path, padded_commondir).unwrap();
    assert!(matches!(ws.git_status(), Err(Error::Git(_))));

    // Replace commondir with a FIFO; git_status must reject without blocking.
    fs::remove_file(&commondir_path).unwrap();
    nix::unistd::mkfifo(
        &commondir_path,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(ws.git_status());
    });
    assert!(matches!(
        rx.recv_timeout(std::time::Duration::from_secs(2))
            .expect("git_status blocked on FIFO commondir"),
        Err(Error::Git(_))
    ));
}

#[cfg(unix)]
#[test]
fn git_snapshot_enforces_cumulative_byte_limit() {
    let temp = Temp::new();
    git_init(&temp.0);
    fs::write(temp.0.join("a.txt"), "0123456789").unwrap();
    fs::write(temp.0.join("b.txt"), "0123456789").unwrap();
    let ws = temp.open(AccessMode::ReadOnly);
    assert!(ws.git_snapshot_with_limits(SNAPSHOT_MAX_FILES, 20).is_ok());
    let err = ws
        .git_snapshot_with_limits(SNAPSHOT_MAX_FILES, 15)
        .unwrap_err();
    assert!(
        matches!(err, Error::SnapshotTooLarge(_)),
        "unexpected error: {err}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn non_git_snapshot_counts_symlink_target_bytes() {
    use std::os::unix::fs::symlink;

    let temp = Temp::new();
    symlink("x".repeat(40), temp.0.join("lnk")).unwrap();
    let ws = temp.open(AccessMode::ReadOnly);
    assert!(ws.tree_snapshot_with_limits(SNAPSHOT_MAX_FILES, 43).is_ok());
    let err = ws
        .tree_snapshot_with_limits(SNAPSHOT_MAX_FILES, 42)
        .unwrap_err();
    assert!(
        matches!(err, Error::SnapshotTooLarge(_)),
        "unexpected error: {err}"
    );
}

#[test]
fn replace_in_file_fails_when_file_changes_before_rename() {
    let temp = Temp::new();
    let file_path = temp.0.join("target.txt");
    fs::write(&file_path, "alpha beta\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);

    // Case 1: content/length changed before rename.
    let err = ws
        .replace_in_file_with_hook("target.txt", "alpha", "ALPHA", || {
            fs::write(&file_path, "alpha beta concurrent edit\n").unwrap();
        })
        .unwrap_err();
    assert!(
        matches!(&err, Error::Invalid(msg) if msg == "file changed while replacing; retry"),
        "unexpected error: {err}"
    );
    assert_eq!(
        fs::read_to_string(&file_path).unwrap(),
        "alpha beta concurrent edit\n"
    );

    // Case 2: file replaced with a new inode (same length) before rename.
    fs::write(&file_path, "alpha beta\n").unwrap();
    let err = ws
        .replace_in_file_with_hook("target.txt", "alpha", "ALPHA", || {
            let alt = temp.0.join("alt.txt");
            fs::write(&alt, "gamma beta\n").unwrap();
            fs::rename(&alt, &file_path).unwrap();
        })
        .unwrap_err();
    assert!(
        matches!(&err, Error::Invalid(msg) if msg == "file changed while replacing; retry"),
        "unexpected error: {err}"
    );
    assert_eq!(fs::read_to_string(&file_path).unwrap(), "gamma beta\n");

    // Case 3: file deleted before rename.
    let err = ws
        .replace_in_file_with_hook("target.txt", "gamma", "GAMMA", || {
            fs::remove_file(&file_path).unwrap();
        })
        .unwrap_err();
    assert!(
        matches!(&err, Error::Invalid(msg) if msg == "file changed while replacing; retry"),
        "unexpected error: {err}"
    );
    assert!(!file_path.exists());

    // No temporary .scv-call-*.tmp files left behind.
    let leftover: Vec<_> = fs::read_dir(&temp.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(leftover.is_empty(), "temp files leaked: {leftover:?}");
}

#[cfg(unix)]
#[test]
fn read_file_read_with_stamp_and_replace_reject_unix_socket_as_invalid() {
    use std::os::unix::net::UnixListener;

    let temp = Temp::new();
    let _listener = UnixListener::bind(temp.0.join("sock")).unwrap();
    let ws = temp.open(AccessMode::ReadWrite);

    let err = ws.read_file("sock", None, None).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "unexpected error: {err}");

    let err = ws.read_with_stamp("sock", None, None).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "unexpected error: {err}");

    let err = ws.replace_in_file("sock", "a", "b").unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "unexpected error: {err}");
}

#[cfg(target_os = "linux")]
#[test]
fn tree_snapshot_bounds_total_buffered_names_across_nested_frames() {
    use std::os::unix::fs::PermissionsExt;

    let temp = Temp::new();
    let mut locked = Vec::new();
    for i in 0..3 {
        let sub = temp.0.join(format!("sub{i}"));
        fs::create_dir(&sub).unwrap();
        for child in ["x", "y"] {
            let dir = sub.join(child);
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
            locked.push(dir);
        }
    }

    let ws = temp.open(AccessMode::ReadOnly);
    let err = ws.tree_snapshot_with_limit(4).unwrap_err();
    for dir in locked {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(
        matches!(err, Error::SnapshotTooLarge(_)),
        "expected SnapshotTooLarge before opening nested unreadable dir, got: {err}"
    );

    // Deep nesting: peak buffered names across the entire stack must never exceed limit.
    let deep = Temp::new();
    let mut cur = deep.0.clone();
    for level in 0..12 {
        fs::write(cur.join(format!("a-{level}.txt")), "x").unwrap();
        fs::write(cur.join(format!("b-{level}.txt")), "y").unwrap();
        cur = cur.join(format!("d{level}"));
        fs::create_dir(&cur).unwrap();
    }
    let deep_ws = deep.open(AccessMode::ReadOnly);
    let (res, peak) = deep_ws.tree_snapshot_peak_buffered(10);
    assert!(matches!(res, Err(Error::SnapshotTooLarge(_))));
    assert!(peak <= 10, "buffered names exceeded limit: peak={peak}");
}

#[cfg(unix)]
#[test]
fn worktree_and_submodule_block_commondir_identity() {
    use std::os::unix::fs::MetadataExt;

    // 1. Linked worktree registers commondir (<repo>/.git) and rejects it.
    let repo = Temp::new();
    let worktree_parent = Temp::new();
    let worktree = worktree_parent.0.join("wt");
    git_init(&repo.0);
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo.0)
        .args(["worktree", "add", "-b", "wt-branch"])
        .arg(&worktree)
        .output()
        .unwrap();
    assert!(out.status.success());

    let wt_ws = Workspace::open(&worktree, AccessMode::ReadWrite).unwrap();
    let common_meta = fs::metadata(repo.0.join(".git")).unwrap();
    assert!(wt_ws.is_git_dir_identity(common_meta.dev(), common_meta.ino()));
    assert!(matches!(
        wt_ws.reject_git_dir(&common_meta, "common-alias"),
        Err(Error::OutsideRoot(_))
    ));

    // 2. Submodule with a commondir file registers commondir (<super>/.git) and rejects it.
    let sub_origin = Temp::new();
    git_init(&sub_origin.0);
    fs::write(sub_origin.0.join("lib.txt"), "hello\n").unwrap();
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&sub_origin.0)
            .args(["add", "lib.txt"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&sub_origin.0)
            .args([
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=test",
                "commit",
                "-qm",
                "init",
            ])
            .status()
            .unwrap()
            .success()
    );
    let super_repo = Temp::new();
    git_init(&super_repo.0);
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&super_repo.0)
            .args(["-c", "protocol.file.allow=always", "submodule", "add"])
            .arg(&sub_origin.0)
            .arg("sub")
            .status()
            .unwrap()
            .success()
    );
    fs::write(super_repo.0.join(".git/modules/sub/commondir"), "../..\n").unwrap();
    let sub_ws = Workspace::open(&super_repo.0.join("sub"), AccessMode::ReadOnly).unwrap();
    let super_git_meta = fs::metadata(super_repo.0.join(".git")).unwrap();
    assert!(sub_ws.is_git_dir_identity(super_git_meta.dev(), super_git_meta.ino()));
    assert!(matches!(
        sub_ws.reject_git_dir(&super_git_meta, "super-common"),
        Err(Error::OutsideRoot(_))
    ));

    // 3. End-to-end blocking when a directory inside the workspace matches a registered git_dirs identity.
    let aliased = Temp::new();
    fs::create_dir_all(aliased.0.join("common_alias/hooks")).unwrap();
    fs::write(aliased.0.join("common_alias/config"), "secret\n").unwrap();
    fs::write(aliased.0.join("visible.txt"), "ok\n").unwrap();
    let mut ws = aliased.open(AccessMode::ReadWrite);
    let alias_meta = fs::metadata(aliased.0.join("common_alias")).unwrap();
    ws.git_dirs.push((alias_meta.dev(), alias_meta.ino()));

    assert_eq!(
        ws.read_file("common_alias/config", None, None)
            .unwrap()
            .lines,
        ["secret"]
    );
    assert_eq!(
        ws.read_with_stamp("common_alias/config", None, None)
            .unwrap()
            .0
            .lines,
        ["secret"]
    );
    assert!(matches!(
        ws.write_file("common_alias/hooks/pre-commit", "bad"),
        Err(Error::OutsideRoot(_))
    ));
    assert!(matches!(
        ws.replace_in_file("common_alias/config", "secret", "x"),
        Err(Error::OutsideRoot(_))
    ));
    let alias_entries: Vec<_> = ws
        .list_dir("common_alias")
        .unwrap()
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    assert_eq!(alias_entries, ["common_alias/config", "common_alias/hooks"]);
    let listed: Vec<_> = ws
        .list_dir("")
        .unwrap()
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    assert_eq!(listed, ["visible.txt"]);

    #[cfg(target_os = "linux")]
    {
        let snap = ws.tree_snapshot().unwrap();
        let tree_paths: Vec<_> = snap
            .tree
            .expect("tree snapshot")
            .into_iter()
            .map(|entry| entry.path().to_owned())
            .collect();
        assert_eq!(tree_paths, ["visible.txt"]);
    }
}

#[cfg(unix)]
#[test]
fn dotgit_allows_read_and_list_while_blocking_writes_and_preserving_snapshots() {
    let temp = Temp::new();
    git_init(&temp.0);
    let ws = temp.open(AccessMode::ReadWrite);

    let head_disk = fs::read_to_string(temp.0.join(".git/HEAD")).unwrap();
    let head = ws.read_file(".git/HEAD", None, None).unwrap();
    assert_eq!(head.lines, [head_disk.trim_end()]);

    let (stamped, batch) = ws.read_with_stamp(".git/HEAD", None, None).unwrap();
    assert_eq!(stamped.lines, [head_disk.trim_end()]);
    let cmp = ws.compare_reads(&batch).unwrap();
    assert_eq!(cmp.compared, 1);
    assert!(cmp.changed.is_empty() && cmp.unknown.is_empty());

    let git_entries: Vec<_> = ws
        .list_dir(".git")
        .unwrap()
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    assert!(
        git_entries.iter().any(|p| p == ".git/HEAD"),
        "expected .git/HEAD in {git_entries:?}"
    );
    assert!(
        git_entries.iter().any(|p| p == ".git/config"),
        "expected .git/config in {git_entries:?}"
    );

    assert!(matches!(
        ws.write_file(".git/hooks/x", "#!/bin/sh\necho pwn\n"),
        Err(Error::OutsideRoot(_))
    ));
    assert!(!temp.0.join(".git/hooks/x").exists());

    assert!(matches!(
        ws.replace_in_file(".git/HEAD", "ref:", "other:"),
        Err(Error::OutsideRoot(_))
    ));
    assert_eq!(
        fs::read_to_string(temp.0.join(".git/HEAD")).unwrap(),
        head_disk
    );

    // Internal .git mutations must not count as workspace changes in git snapshots.
    let before = ws.snapshot().unwrap();
    fs::write(temp.0.join(".git/description"), "changed description\n").unwrap();
    let after = ws.snapshot().unwrap();
    assert_eq!(before, after);

    // Non-git tree_snapshot must also ignore changes under .git.
    #[cfg(target_os = "linux")]
    {
        let non_git = Temp::new();
        fs::create_dir(non_git.0.join(".git")).unwrap();
        fs::write(non_git.0.join(".git/note"), "v1\n").unwrap();
        fs::write(non_git.0.join("src.txt"), "hello\n").unwrap();
        let non_git_ws = non_git.open(AccessMode::ReadWrite);
        let snap_before = non_git_ws.tree_snapshot().unwrap();
        fs::write(non_git.0.join(".git/note"), "v2\n").unwrap();
        let snap_after = non_git_ws.tree_snapshot().unwrap();
        assert_eq!(snap_before, snap_after);
    }
}

#[cfg(unix)]
#[test]
fn subdirectory_search_and_glob_apply_anchored_info_exclude_patterns() {
    let tmp = Temp::new();
    git_init(&tmp.0);
    fs::create_dir_all(tmp.0.join("sub/gen")).unwrap();
    fs::write(tmp.0.join(".git/info/exclude"), "sub/gen.txt\n/sub/gen/\n").unwrap();
    fs::write(tmp.0.join("sub/gen.txt"), "needle\n").unwrap();
    fs::write(tmp.0.join("sub/gen/out.txt"), "needle\n").unwrap();
    fs::write(tmp.0.join("sub/keep.txt"), "needle\n").unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);
    for path in [None, Some("sub")] {
        let found = ws
            .search_files(
                "needle",
                SearchOptions {
                    path,
                    ..Default::default()
                },
            )
            .unwrap();
        let found: Vec<_> = found.matches.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(found, ["sub/keep.txt"], "search from {path:?}");
        assert_eq!(
            ws.glob_files("**/*.txt", path).unwrap().paths,
            ["sub/keep.txt"],
            "glob from {path:?}"
        );
    }
}
