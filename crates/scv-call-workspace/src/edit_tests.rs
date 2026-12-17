use super::*;
use crate::AccessMode;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Temp(PathBuf);

impl Temp {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "scv-call-edit-{label}-{}-{}",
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
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        for entry in fs::read_dir(&self.0).into_iter().flatten().flatten() {
            if let Ok(meta) = entry.metadata()
                && meta.is_dir()
            {
                let _ = fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o755));
            }
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn edit(old: &str, new: &str) -> (String, String) {
    (old.to_string(), new.to_string())
}

#[test]
fn edit_file_applies_multiple_edits_atomically() {
    let temp = Temp::new("multi");
    let ws = temp.open(AccessMode::ReadWrite);
    ws.write_file("file.txt", "alpha beta gamma\n").unwrap();
    ws.edit_file("file.txt", &[edit("alpha", "A"), edit("gamma", "G")])
        .unwrap();
    assert_eq!(
        fs::read_to_string(temp.0.join("file.txt")).unwrap(),
        "A beta G\n"
    );
}

#[test]
fn edit_file_failure_reports_index_and_leaves_file_unchanged() {
    let temp = Temp::new("failure");
    let ws = temp.open(AccessMode::ReadWrite);
    ws.write_file("file.txt", "one\ntwo\n").unwrap();
    let err = ws
        .edit_file("file.txt", &[edit("one", "ONE"), edit("missing", "X")])
        .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref message) if message.contains("edit 1") && message.contains("not found")),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("file.txt")).unwrap(),
        "one\ntwo\n"
    );

    ws.write_file("twice.txt", "two\ntwo\n").unwrap();
    let err = ws
        .edit_file("twice.txt", &[edit("two", "TWO")])
        .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref message) if message.contains("edit 0") && message.contains("more than once")),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("twice.txt")).unwrap(),
        "two\ntwo\n"
    );
}

#[test]
fn edit_file_rejects_overlapping_edits_without_writing() {
    let temp = Temp::new("overlap");
    let ws = temp.open(AccessMode::ReadWrite);
    ws.write_file("file.txt", "abcdef").unwrap();
    let err = ws
        .edit_file("file.txt", &[edit("abc", "X"), edit("cde", "Y")])
        .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref message) if message.contains("edit 1") && message.contains("overlaps edit 0")),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("file.txt")).unwrap(),
        "abcdef"
    );
}

#[test]
fn edit_file_rechecks_the_file_stamp_before_rename() {
    let temp = Temp::new("stamp");
    let ws = temp.open(AccessMode::ReadWrite);
    ws.write_file("file.txt", "alpha\n").unwrap();
    let err = ws
        .edit_file_with_hook("file.txt", &[edit("alpha", "ALPHA")], || {
            fs::write(temp.0.join("file.txt"), "external\n").unwrap();
        })
        .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref message) if message.contains("changed while replacing")),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("file.txt")).unwrap(),
        "external\n"
    );
}

#[test]
fn replace_in_file_preserves_a_concurrent_executable_bit_change() {
    let temp = Temp::new("stamp-mode");
    let ws = temp.open(AccessMode::ReadWrite);
    let path = temp.0.join("script.sh");
    fs::write(&path, "echo alpha\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let err = ws
        .replace_in_file_with_hook("script.sh", "alpha", "beta", || {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        })
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(msg) if msg.contains("changed while replacing")));
    assert_eq!(fs::read_to_string(&path).unwrap(), "echo alpha\n");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[test]
fn edit_file_is_read_only_and_bounded() {
    let temp = Temp::new("edit-limits");
    fs::write(temp.0.join("file.txt"), "alpha\n").unwrap();
    let read_only = Workspace::open(&temp.0, AccessMode::ReadOnly).unwrap();
    assert!(matches!(
        read_only.edit_file("file.txt", &[edit("alpha", "A")]),
        Err(Error::ReadOnly)
    ));
    let ws = temp.open(AccessMode::ReadWrite);
    assert!(matches!(
        ws.edit_file("file.txt", &[]),
        Err(Error::Invalid(_))
    ));
    let too_many = vec![edit("a", "b"); MAX_EDIT_FILE_EDITS + 1];
    assert!(matches!(
        ws.edit_file("file.txt", &too_many),
        Err(Error::Invalid(_))
    ));
    assert_eq!(
        fs::read_to_string(temp.0.join("file.txt")).unwrap(),
        "alpha\n"
    );
}

#[test]
fn apply_patch_works_without_git_and_applies_multiple_hunks() {
    let temp = Temp::new("patch-ok");
    fs::write(temp.0.join("hello.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let files = ws
        .apply_patch(
            "diff --git a/hello.txt b/hello.txt\n--- a/hello.txt\n+++ b/hello.txt\n@@ -1,2 +1,2 @@\n-one\n+ONE\n two\n@@ -4,2 +4,3 @@\n four\n five\n+six\n",
        )
        .unwrap();
    assert_eq!(files, vec!["hello.txt".to_string()]);
    assert_eq!(
        fs::read_to_string(temp.0.join("hello.txt")).unwrap(),
        "ONE\ntwo\nthree\nfour\nfive\nsix\n"
    );
    assert!(!temp.0.join(".git").exists());

    let files = ws
        .apply_patch(
            "diff --git a/new.txt b/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+new\n",
        )
        .unwrap();
    assert_eq!(files, vec!["new.txt".to_string()]);
    assert_eq!(fs::read_to_string(temp.0.join("new.txt")).unwrap(), "new\n");
}

#[test]
fn apply_patch_handles_no_newline_markers_and_deletion() {
    let temp = Temp::new("patch-newline");
    fs::write(temp.0.join("nonewline.txt"), "old").unwrap();
    fs::write(temp.0.join("delete.txt"), "bye\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    ws.apply_patch(
        "diff --git a/nonewline.txt b/nonewline.txt\n--- a/nonewline.txt\n+++ b/nonewline.txt\n@@ -1 +1 @@\n-old\n\\ No newline at end of file\n+new\n\\ No newline at end of file\ndiff --git a/delete.txt b/delete.txt\ndeleted file mode 100644\n--- a/delete.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-bye\n",
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(temp.0.join("nonewline.txt")).unwrap(),
        "new"
    );
    assert!(!temp.0.join("delete.txt").exists());
}

#[test]
fn apply_patch_conflict_changes_nothing() {
    let temp = Temp::new("patch-conflict");
    fs::write(temp.0.join("hello.txt"), "hello\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws
        .apply_patch(
            "diff --git a/hello.txt b/hello.txt\n--- a/hello.txt\n+++ b/hello.txt\n@@ -1 +1 @@\n-goodbye\n+world\n",
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref detail) if !detail.is_empty()),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("hello.txt")).unwrap(),
        "hello\n"
    );
    let entries: Vec<_> = fs::read_dir(&temp.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("hello.txt")]);
}

#[test]
fn apply_patch_rolls_back_partial_writes() {
    let temp = Temp::new("patch-rollback");
    fs::write(temp.0.join("a.txt"), "alpha\n").unwrap();
    let ro = temp.0.join("ro");
    fs::create_dir(&ro).unwrap();
    fs::write(ro.join("b.txt"), "beta\n").unwrap();
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws
        .apply_patch(
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-alpha\n+ALPHA\ndiff --git a/ro/b.txt b/ro/b.txt\n--- a/ro/b.txt\n+++ b/ro/b.txt\n@@ -1 +1 @@\n-beta\n+BETA\n",
        )
        .unwrap_err();
    assert!(matches!(err, Error::Io(_)), "unexpected error: {err:?}");
    assert_eq!(fs::read_to_string(temp.0.join("a.txt")).unwrap(), "alpha\n");
    assert_eq!(fs::read_to_string(ro.join("b.txt")).unwrap(), "beta\n");
}

#[test]
fn apply_patch_rolls_back_deleted_file_on_later_write_failure() {
    let temp = Temp::new("patch-rollback-delete");
    fs::write(temp.0.join("a.txt"), "alpha\n").unwrap();
    let ro = temp.0.join("ro");
    fs::create_dir(&ro).unwrap();
    fs::write(ro.join("b.txt"), "beta\n").unwrap();
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws
        .apply_patch(
            "diff --git a/a.txt b/a.txt\ndeleted file mode 100644\n--- a/a.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-alpha\ndiff --git a/ro/b.txt b/ro/b.txt\n--- a/ro/b.txt\n+++ b/ro/b.txt\n@@ -1 +1 @@\n-beta\n+BETA\n",
        )
        .unwrap_err();
    assert!(matches!(err, Error::Io(_)), "unexpected error: {err:?}");
    assert_eq!(fs::read_to_string(temp.0.join("a.txt")).unwrap(), "alpha\n");
    assert_eq!(fs::read_to_string(ro.join("b.txt")).unwrap(), "beta\n");
}

#[test]
fn apply_patch_rejects_binary_and_rename_patches() {
    let temp = Temp::new("patch-reject");
    fs::write(temp.0.join("hello.txt"), "hello\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let binary = "diff --git a/image.bin b/image.bin\nnew file mode 100644\nindex 0000000..1111111\nGIT binary patch\nliteral 180000000\nzcmeAS@N?(olHyI6Jb\n";
    let err = ws.apply_patch(binary).unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref detail) if detail.contains("binary")),
        "unexpected error: {err:?}"
    );
    assert!(!temp.0.join("image.bin").exists());

    let rename = "diff --git a/hello.txt b/moved.txt\nsimilarity index 100%\nrename from hello.txt\nrename to moved.txt\n";
    let err = ws.apply_patch(rename).unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref detail) if detail.contains("rename")),
        "unexpected error: {err:?}"
    );
    assert!(temp.0.join("hello.txt").exists());
    assert!(!temp.0.join("moved.txt").exists());
}

#[test]
fn apply_patch_rejects_result_over_max_file_bytes() {
    let temp = Temp::new("patch-too-large");
    let mut original = String::new();
    for _ in 0..1000 {
        original.push_str(&"a".repeat(1000));
        original.push('\n');
    }
    fs::write(temp.0.join("big.txt"), &original).unwrap();
    let context = "a".repeat(1000);
    let patch = format!(
        "diff --git a/big.txt b/big.txt\n--- a/big.txt\n+++ b/big.txt\n@@ -998,3 +998,4 @@\n {context}\n {context}\n {context}\n+{}\n",
        "b".repeat(50_000)
    );
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws.apply_patch(&patch).unwrap_err();
    assert!(
        matches!(err, Error::TooLarge { ref path, .. } if path == "big.txt"),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fs::read(temp.0.join("big.txt")).unwrap(),
        original.as_bytes()
    );
}

#[test]
fn apply_patch_rejects_git_and_outside_paths() {
    let temp = Temp::new("patch-paths");
    fs::create_dir(temp.0.join(".git")).unwrap();
    let config_path = temp.0.join(".git/config");
    fs::write(&config_path, "old\n").unwrap();
    let config_before = fs::read(&config_path).unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws
        .apply_patch(
            "diff --git a/.git/config b/.git/config\n--- a/.git/config\n+++ b/.git/config\n@@ -1 +1 @@\n-old\n+new\n",
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::OutsideRoot(_)),
        "unexpected error: {err:?}"
    );
    assert_eq!(fs::read(&config_path).unwrap(), config_before);

    let escaped_name = format!(
        "{}-escaped.txt",
        temp.0.file_name().unwrap().to_string_lossy()
    );
    let escaped_path = temp.0.parent().unwrap().join(&escaped_name);
    let patch = format!(
        "diff --git a/../{escaped_name} b/../{escaped_name}\nnew file mode 100644\n--- /dev/null\n+++ b/../{escaped_name}\n@@ -0,0 +1 @@\n+escaped\n"
    );
    let err = ws.apply_patch(&patch).unwrap_err();
    assert!(
        matches!(err, Error::OutsideRoot(_)),
        "unexpected error: {err:?}"
    );
    assert!(!escaped_path.exists());
}

#[test]
fn apply_patch_is_read_only_and_bounded() {
    let temp = Temp::new("patch-limits");
    fs::write(temp.0.join("hello.txt"), "hello\n").unwrap();
    let patch = "diff --git a/hello.txt b/hello.txt\n--- a/hello.txt\n+++ b/hello.txt\n@@ -1 +1 @@\n-hello\n+world\n";
    let read_only = Workspace::open(&temp.0, AccessMode::ReadOnly).unwrap();
    assert!(matches!(read_only.apply_patch(patch), Err(Error::ReadOnly)));
    assert_eq!(
        fs::read_to_string(temp.0.join("hello.txt")).unwrap(),
        "hello\n"
    );
    let ws = temp.open(AccessMode::ReadWrite);
    let oversized = "x".repeat(MAX_PATCH_BYTES + 1);
    assert!(matches!(
        ws.apply_patch(&oversized),
        Err(Error::TooLarge { .. })
    ));
    assert_eq!(
        fs::read_to_string(temp.0.join("hello.txt")).unwrap(),
        "hello\n"
    );
}

#[test]
fn apply_patch_rejects_out_of_order_hunks() {
    let temp = Temp::new("patch-order");
    fs::write(temp.0.join("file.txt"), "a\na\nb\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws
        .apply_patch(
            "diff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -3,1 +3,2 @@\n b\n+c\n@@ -1,1 +1,1 @@\n-a\n+X\n",
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref detail) if detail.contains("out of order") || detail.contains("overlaps")),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("file.txt")).unwrap(),
        "a\na\nb\n"
    );
}

#[test]
fn apply_patch_rejects_overlapping_hunks() {
    let temp = Temp::new("patch-overlap");
    fs::write(temp.0.join("file.txt"), "x\ny\nz\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws
        .apply_patch(
            "diff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-x\n+y\n@@ -1 +1 @@\n-y\n+Q\n",
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref detail) if detail.contains("out of order") || detail.contains("overlaps")),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("file.txt")).unwrap(),
        "x\ny\nz\n"
    );
}

#[test]
fn apply_patch_rejects_hunk_touching_line_before_prior_insertion() {
    let temp = Temp::new("patch-insert-overlap");
    fs::write(temp.0.join("file.txt"), "a\nb\nc\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws
        .apply_patch(
            "diff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -2,0 +3,1 @@\n+b\n@@ -2,1 +3,1 @@\n-b\n+B\n",
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref detail) if detail.contains("out of order") || detail.contains("overlaps")),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("file.txt")).unwrap(),
        "a\nb\nc\n"
    );
}

#[test]
fn apply_patch_allows_edit_after_insertion_point() {
    let temp = Temp::new("patch-insert-then-edit");
    fs::write(temp.0.join("file.txt"), "a\nb\nc\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    ws.apply_patch(
        "diff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -2,0 +3,1 @@\n+n\n@@ -3,1 +4,1 @@\n-c\n+C\n",
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(temp.0.join("file.txt")).unwrap(),
        "a\nb\nn\nC\n"
    );
}

#[test]
fn apply_patch_allows_insertion_immediately_after_a_replaced_line() {
    let temp = Temp::new("patch-adjacent-insert");
    let ws = temp.open(AccessMode::ReadWrite);
    ws.write_file("note.txt", "one\ntwo\n").unwrap();
    ws.apply_patch(
        "--- a/note.txt\n+++ b/note.txt\n@@ -1 +1 @@\n-one\n+ONE\n@@ -1,0 +2 @@\n+extra\n",
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(temp.0.join("note.txt")).unwrap(),
        "ONE\nextra\ntwo\n"
    );
}

#[test]
fn apply_patch_rejects_mismatched_new_start() {
    let temp = Temp::new("patch-new-start");
    fs::write(temp.0.join("file.txt"), "a\nb\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws
        .apply_patch(
            "diff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-a\n+X\n@@ -2 +3 @@\n-b\n+Y\n",
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref detail) if detail.contains("does not match its position")),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("file.txt")).unwrap(),
        "a\nb\n"
    );
}

#[test]
fn apply_patch_creates_missing_parent_directories() {
    let temp = Temp::new("patch-parents");
    let ws = temp.open(AccessMode::ReadWrite);
    let files = ws
        .apply_patch(
            "diff --git a/nested/dir/new.txt b/nested/dir/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/nested/dir/new.txt\n@@ -0,0 +1 @@\n+new\n",
        )
        .unwrap();
    assert_eq!(files, vec!["nested/dir/new.txt".to_string()]);
    assert_eq!(
        fs::read_to_string(temp.0.join("nested/dir/new.txt")).unwrap(),
        "new\n"
    );
}

#[test]
fn apply_patch_rolls_back_created_directories() {
    let temp = Temp::new("patch-parent-rollback");
    fs::create_dir(temp.0.join("existing")).unwrap();
    fs::write(temp.0.join("existing/keep.txt"), "keep\n").unwrap();
    let ro = temp.0.join("ro");
    fs::create_dir(&ro).unwrap();
    fs::write(ro.join("fail.txt"), "beta\n").unwrap();
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws
        .apply_patch(
            "diff --git a/newdir/sub/a.txt b/newdir/sub/a.txt\nnew file mode 100644\n--- /dev/null\n+++ b/newdir/sub/a.txt\n@@ -0,0 +1 @@\n+new\ndiff --git a/existing/new/child.txt b/existing/new/child.txt\nnew file mode 100644\n--- /dev/null\n+++ b/existing/new/child.txt\n@@ -0,0 +1 @@\n+child\ndiff --git a/ro/fail.txt b/ro/fail.txt\n--- a/ro/fail.txt\n+++ b/ro/fail.txt\n@@ -1 +1 @@\n-beta\n+BETA\n",
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::Io(ref io) if io.kind() == ErrorKind::PermissionDenied),
        "unexpected error: {err:?}"
    );
    assert!(!temp.0.join("newdir").exists());
    assert!(!temp.0.join("existing/new").exists());
    assert_eq!(
        fs::read_to_string(temp.0.join("existing/keep.txt")).unwrap(),
        "keep\n"
    );
    assert_eq!(fs::read_to_string(ro.join("fail.txt")).unwrap(), "beta\n");
}

#[test]
fn apply_patch_rejects_symlink_parent_when_creating() {
    let temp = Temp::new("patch-parent-link");
    let outside = Temp::new("patch-parent-outside");
    std::os::unix::fs::symlink(&outside.0, temp.0.join("link")).unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws
        .apply_patch(
            "diff --git a/link/sub/new.txt b/link/sub/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/link/sub/new.txt\n@@ -0,0 +1 @@\n+new\n",
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::OutsideRoot(_)),
        "unexpected error: {err:?}"
    );
    assert!(!outside.0.join("sub").exists());
}

#[test]
fn apply_patch_rolls_back_when_parent_sync_fails_after_rename() {
    let temp = Temp::new("patch-sync-rename");
    fs::write(temp.0.join("a.txt"), "alpha\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    ws.fail_next_parent_sync();
    let err = ws
        .apply_patch(
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-alpha\n+ALPHA\n",
        )
        .unwrap_err();
    assert!(matches!(err, Error::Io(_)), "unexpected error: {err:?}");
    assert_eq!(fs::read_to_string(temp.0.join("a.txt")).unwrap(), "alpha\n");
}

#[test]
fn apply_patch_rolls_back_when_parent_sync_fails_after_remove() {
    let temp = Temp::new("patch-sync-remove");
    fs::write(temp.0.join("a.txt"), "alpha\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    ws.fail_next_parent_sync();
    let err = ws
        .apply_patch(
            "diff --git a/a.txt b/a.txt\ndeleted file mode 100644\n--- a/a.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-alpha\n",
        )
        .unwrap_err();
    assert!(matches!(err, Error::Io(_)), "unexpected error: {err:?}");
    assert_eq!(fs::read_to_string(temp.0.join("a.txt")).unwrap(), "alpha\n");
}
#[test]
fn apply_patch_rejects_unsupported_new_and_deleted_file_modes() {
    let temp = Temp::new("patch-modes");
    fs::write(temp.0.join("gone.txt"), "bye\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    for mode in ["100755", "120000"] {
        let patch = format!(
            "diff --git a/new.txt b/new.txt\nnew file mode {mode}\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+new\n"
        );
        let err = ws.apply_patch(&patch).unwrap_err();
        assert!(
            matches!(err, Error::Invalid(ref m) if m.contains("mode")),
            "mode {mode}: unexpected error: {err:?}"
        );
        assert!(!temp.0.join("new.txt").exists());
    }
    let err = ws
        .apply_patch(
            "diff --git a/gone.txt b/gone.txt\ndeleted file mode 120000\n--- a/gone.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-bye\n",
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref m) if m.contains("mode")),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("gone.txt")).unwrap(),
        "bye\n"
    );
}

#[test]
fn apply_patch_rejects_duplicate_path_aliases() {
    let temp = Temp::new("patch-dup-alias");
    fs::write(temp.0.join("a.txt"), "alpha\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws
        .apply_patch(
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-alpha\n+ALPHA\ndiff --git a/./a.txt b/./a.txt\n--- a/./a.txt\n+++ b/./a.txt\n@@ -1 +1 @@\n-alpha\n+beta\n",
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref m) if m.contains("duplicate path")),
        "unexpected error: {err:?}"
    );
    assert_eq!(fs::read_to_string(temp.0.join("a.txt")).unwrap(), "alpha\n");
}

#[cfg(target_os = "linux")]
#[test]
fn create_parent_dirs_does_not_follow_swapped_symlink_parent() {
    let temp = Temp::new("patch-parent-swap");
    let outside = Temp::new("patch-parent-swap-outside");
    fs::create_dir(temp.0.join("a")).unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let parents = ws.prepare_parent_dirs("a/b/new.txt").unwrap();
    fs::rename(temp.0.join("a"), temp.0.join("a-real")).unwrap();
    std::os::unix::fs::symlink(&outside.0, temp.0.join("a")).unwrap();
    let mut created = Vec::new();
    let err = ws.create_parent_dirs(&parents, &mut created).unwrap_err();
    assert!(
        matches!(err, Error::OutsideRoot(_)),
        "unexpected error: {err:?}"
    );
    assert!(!outside.0.join("b").exists());
}

#[test]
fn apply_patch_caps_aggregate_prepared_bytes() {
    let temp = Temp::new("patch-prepared-cap");
    fs::write(temp.0.join("a.txt"), "alpha\n").unwrap();
    fs::write(temp.0.join("b.txt"), "beta\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    // Each update retains original + result (12 and 10 bytes).
    let err = ws
        .apply_patch_with_limits(
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-alpha\n+ALPHA\ndiff --git a/b.txt b/b.txt\n--- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-beta\n+BETA\n",
            21,
        )
        .unwrap_err();
    assert!(matches!(err, Error::TooLarge { .. }), "unexpected: {err:?}");
    assert_eq!(fs::read_to_string(temp.0.join("a.txt")).unwrap(), "alpha\n");
    assert_eq!(fs::read_to_string(temp.0.join("b.txt")).unwrap(), "beta\n");
}

#[test]
fn rollback_updated_preserves_edits_made_after_the_write() {
    let temp = Temp::new("patch-rollback-external");
    fs::write(temp.0.join("a.txt"), "external\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws
        .rollback_updated("a.txt", "alpha\n", "ALPHA\n")
        .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref m) if m.contains("changed after write")),
        "unexpected: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("a.txt")).unwrap(),
        "external\n"
    );
}

#[test]
fn create_only_commit_does_not_clobber_an_existing_file() {
    let temp = Temp::new("patch-create-only");
    fs::write(temp.0.join("a.txt"), "theirs\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws
        .commit_file("a.txt", "ours\n", None, true, || {}, || {})
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "unexpected: {err:?}");
    assert_eq!(
        fs::read_to_string(temp.0.join("a.txt")).unwrap(),
        "theirs\n"
    );
}

#[test]
fn apply_patch_rejects_stray_lines_past_hunk_counts() {
    let temp = Temp::new("patch-stray");
    fs::write(temp.0.join("a.txt"), "alpha\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    let err = ws
        .apply_patch(
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-alpha\n+ALPHA\n+extra\n",
        )
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "unexpected: {err:?}");
    assert_eq!(fs::read_to_string(temp.0.join("a.txt")).unwrap(), "alpha\n");
}

#[cfg(target_os = "linux")]
#[test]
fn remove_created_dirs_does_not_follow_swapped_symlink_parent() {
    let temp = Temp::new("patch-remove-swap");
    let outside = Temp::new("patch-remove-swap-outside");
    fs::create_dir_all(temp.0.join("a/b")).unwrap();
    fs::create_dir(outside.0.join("b")).unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    fs::rename(temp.0.join("a"), temp.0.join("a-real")).unwrap();
    std::os::unix::fs::symlink(&outside.0, temp.0.join("a")).unwrap();
    let _ = ws.remove_created_dirs(&["a/b".to_string()]);
    assert!(outside.0.join("b").exists());
}

#[test]
fn apply_patch_preserves_a_real_a_directory_in_a_no_prefix_diff() {
    let temp = Temp::new("patch-no-prefix");
    fs::create_dir(temp.0.join("a")).unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    ws.write_file("a/note.txt", "before\n").unwrap();
    let files = ws
        .apply_patch(
            "diff --git a/note.txt a/note.txt\n--- a/note.txt\n+++ a/note.txt\n\
             @@ -1 +1 @@\n-before\n+after\n",
        )
        .unwrap();
    assert_eq!(files, ["a/note.txt"]);
    assert_eq!(
        fs::read_to_string(temp.0.join("a/note.txt")).unwrap(),
        "after\n"
    );
}

#[test]
fn apply_patch_preserves_embedded_diff_separator_in_filename() {
    let temp = Temp::new("patch-embedded-separator");
    fs::create_dir(temp.0.join("part b")).unwrap();
    let path = temp.0.join("part b/note.txt");
    fs::write(&path, "before\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    ws.apply_patch(
        "diff --git a/part b/note.txt b/part b/note.txt\n\
         --- a/part b/note.txt\t\n+++ b/part b/note.txt\t\n\
         @@ -1 +1 @@\n-before\n+after\n",
    )
    .unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), "after\n");
}

#[test]
fn apply_patch_rejects_out_of_range_position_after_insertion() {
    let temp = Temp::new("patch-position-overflow");
    let ws = temp.open(AccessMode::ReadWrite);
    ws.write_file("note.txt", "before\n").unwrap();
    let patch = format!(
        "--- a/note.txt\n+++ b/note.txt\n@@ -0,0 +1 @@\n+first\n@@ -{},0 +2 @@\n+last\n",
        isize::MAX
    );
    assert!(matches!(ws.apply_patch(&patch), Err(Error::Invalid(_))));
    assert_eq!(
        fs::read_to_string(temp.0.join("note.txt")).unwrap(),
        "before\n"
    );
}

#[test]
fn apply_patch_rejects_double_sign_in_hunk_range_before_writing() {
    let temp = Temp::new("patch-double-sign");
    let ws = temp.open(AccessMode::ReadWrite);
    ws.write_file("note.txt", "before\n").unwrap();
    let result = ws.apply_patch("--- a/note.txt\n+++ b/note.txt\n@@ -1 ++1 @@\n-before\n+after\n");
    assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
    assert_eq!(
        fs::read_to_string(temp.0.join("note.txt")).unwrap(),
        "before\n"
    );
}

#[test]
fn apply_patch_rejects_malformed_hunk_delimiters_and_markers() {
    let temp = Temp::new("hunk-syntax");
    let ws = temp.open(AccessMode::ReadWrite);
    ws.write_file("note.txt", "before\n").unwrap();

    let prefix = "diff --git a/note.txt b/note.txt\n--- a/note.txt\n+++ b/note.txt\n";
    for (hunk, expected) in [
        ("@@ -1 +1\n-before\n+after\n", "malformed hunk header"),
        ("@@ -1 +1 @@\n한글\n+after\n", "malformed hunk line"),
        (
            "@@ -1 +1 @@\n-before\n+after\n\\broken marker\n",
            "malformed no-newline marker",
        ),
    ] {
        let result = ws.apply_patch(&format!("{prefix}{hunk}"));
        assert!(
            matches!(result, Err(Error::Invalid(ref reason)) if reason.contains(expected)),
            "{result:?}"
        );
        assert_eq!(
            fs::read_to_string(temp.0.join("note.txt")).unwrap(),
            "before\n"
        );
    }
}

#[test]
fn patch_accepts_git_empty_file_blocks_without_file_headers() {
    // `git diff` writes a new or deleted empty file with only the
    // `diff --git`, mode and `index` lines: no `---`, `+++` or hunk.
    let temp = Temp::new("patch-empty-file");
    fs::write(temp.0.join("a.txt"), "alpha\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    ws.apply_patch(concat!(
        "diff --git a/e.txt b/e.txt\n",
        "new file mode 100644\n",
        "index 0000000..e69de29\n",
        "diff --git a/a.txt b/a.txt\n",
        "index 4a58007..a1b2c3d 100644\n",
        "--- a/a.txt\n",
        "+++ b/a.txt\n",
        "@@ -1 +1 @@\n",
        "-alpha\n",
        "+beta\n",
    ))
    .unwrap();
    assert_eq!(fs::read(temp.0.join("e.txt")).unwrap(), b"");
    assert_eq!(fs::read_to_string(temp.0.join("a.txt")).unwrap(), "beta\n");

    ws.apply_patch(concat!(
        "diff --git a/e.txt b/e.txt\n",
        "deleted file mode 100644\n",
        "index e69de29..0000000\n",
    ))
    .unwrap();
    assert!(!temp.0.join("e.txt").exists());

    // Without a mode line the block still says nothing to apply.
    let err = ws
        .apply_patch("diff --git a/a.txt b/a.txt\nindex 1..2 100644\n")
        .unwrap_err();
    assert!(err.to_string().contains("missing --- header"), "{err}");
}

#[test]
fn patch_accepts_an_empty_line_as_blank_context() {
    // Editors and tools that strip trailing whitespace turn a blank
    // context line (" ") into an empty line; git apply accepts it.
    let temp = Temp::new("patch-blank-context");
    fs::write(temp.0.join("n.txt"), "a\n\nb\n").unwrap();
    let ws = temp.open(AccessMode::ReadWrite);
    ws.apply_patch("--- a/n.txt\n+++ b/n.txt\n@@ -1,3 +1,3 @@\n a\n\n-b\n+c\n")
        .unwrap();
    assert_eq!(
        fs::read_to_string(temp.0.join("n.txt")).unwrap(),
        "a\n\nc\n"
    );

    // A blank line after a complete hunk still ends it.
    ws.apply_patch("--- a/n.txt\n+++ b/n.txt\n@@ -3 +3 @@\n-c\n+d\n\n")
        .unwrap();
    assert_eq!(
        fs::read_to_string(temp.0.join("n.txt")).unwrap(),
        "a\n\nd\n"
    );
}
