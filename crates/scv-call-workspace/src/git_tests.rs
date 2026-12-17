use super::*;
use crate::AccessMode;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn git_stderr_is_drained_after_the_capture_limit() {
    let mut warnings = vec![b'w'; MAX_GIT_STDERR_BYTES as usize];
    warnings.extend_from_slice(b"another warning\n");
    let mut input = warnings.as_slice();
    let captured = read_git_stderr(&mut input).unwrap();
    assert_eq!(captured, &warnings[..MAX_GIT_STDERR_BYTES as usize]);
    assert!(input.is_empty());
}

#[test]
fn dirty_hash_includes_file_type_and_mode() {
    let root = std::env::temp_dir().join(format!(
        "scv-call-workspace-dirty-hash-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let status = Command::new("git")
            .args(["init", "-q"])
            .arg(&root)
            .status()
            .unwrap();
        assert!(status.success());
        let file = root.join("script.sh");
        fs::write(&file, "echo hi\n").unwrap();
        let ws = Workspace::open(&root, AccessMode::ReadWrite).unwrap();

        let before = ws.snapshot().unwrap();
        assert_eq!(before.dirty_hashes.len(), 1);

        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&file, permissions).unwrap();
        let executable = ws.snapshot().unwrap();
        assert_eq!(before.status, executable.status);
        assert_ne!(before.dirty_hashes, executable.dirty_hashes);
        assert!(before.differs(&executable));

        fs::remove_file(&file).unwrap();
        symlink("echo hi\n", &file).unwrap();
        let symlink_snapshot = ws.snapshot().unwrap();
        assert_ne!(executable.dirty_hashes, symlink_snapshot.dirty_hashes);
        assert!(executable.differs(&symlink_snapshot));
    }));
    fs::remove_dir_all(&root).unwrap();
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

#[test]
fn snapshot_skips_deleted_paths_whose_parent_is_no_longer_a_directory() {
    let root = std::env::temp_dir().join(format!(
        "scv-call-workspace-parent-replaced-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        fs::create_dir(root.join("dir")).unwrap();
        fs::write(root.join("dir/a.txt"), "a\n").unwrap();
        fs::create_dir(root.join("link")).unwrap();
        fs::write(root.join("link/b.txt"), "b\n").unwrap();
        git(&["add", "dir/a.txt", "link/b.txt"]);

        // A tracked directory replaced by a regular file, and another by
        // a symlink: git reports the tracked paths as deleted.
        fs::remove_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("dir"), "now a file\n").unwrap();
        fs::remove_dir_all(root.join("link")).unwrap();
        symlink("elsewhere", root.join("link")).unwrap();

        let ws = Workspace::open(&root, AccessMode::ReadOnly).unwrap();
        let snapshot = ws.snapshot().unwrap();
        assert!(
            snapshot.status.contains("dir/a.txt"),
            "{:?}",
            snapshot.status
        );
        assert!(
            snapshot.status.contains("link/b.txt"),
            "{:?}",
            snapshot.status
        );
    }));
    let _ = fs::remove_dir_all(&root);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
