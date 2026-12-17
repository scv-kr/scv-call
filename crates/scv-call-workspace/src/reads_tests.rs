use super::*;
use crate::{AccessMode, Workspace};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "scv-call-workspace-reads-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn open(&self, mode: AccessMode) -> Workspace {
        Workspace::open(&self.0, mode).unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo_with_commit(dir: &Path, files: &[(&str, &[u8])]) {
    git(dir, &["init", "-q"]);
    for (name, bytes) in files {
        let full = dir.join(name);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&full, bytes).unwrap();
        git(dir, &["add", name]);
    }
    git(
        dir,
        &[
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=test",
            "commit",
            "-m",
            "init",
        ],
    );
}

#[test]
fn read_with_stamp_excerpt_hashes_full_file_and_detects_tail_edit() {
    let tmp = TempDir::new();
    let full = "line1\nline2\nline3\n";
    fs::write(tmp.0.join("a.txt"), full).unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);

    let (slice, batch) = ws.read_with_stamp("a.txt", Some(1), Some(1)).unwrap();
    assert_eq!(slice.lines, ["line1"]);
    assert!(slice.truncated);
    assert!(!batch.incomplete);
    assert_eq!(batch.stamps.len(), 1);
    assert_eq!(batch.stamps[0].path, "a.txt");
    assert_eq!(batch.stamps[0].source, SOURCE_FILE);
    assert_eq!(
        batch.stamps[0].digest.as_deref(),
        Some(sha256_hex(full.as_bytes()).as_str())
    );
    assert!(!batch.stamps[0].varied);

    let cmp = ws.compare_reads(&batch).unwrap();
    assert_eq!(
        cmp,
        Comparison {
            changed: vec![],
            unknown: vec![],
            compared: 1
        }
    );

    // Edit outside the excerpted line 1 must still be detected.
    fs::write(tmp.0.join("a.txt"), "line1\nline2\nline3-modified\n").unwrap();
    let cmp = ws.compare_reads(&batch).unwrap();
    assert_eq!(
        cmp,
        Comparison {
            changed: vec!["a.txt".into()],
            unknown: vec![],
            compared: 1,
        }
    );
}

#[cfg(unix)]
#[test]
fn compare_reads_marks_symlink_swap_as_unknown() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new();
    let outside = TempDir::new();
    fs::write(tmp.0.join("a.txt"), "safe\n").unwrap();
    fs::write(outside.0.join("secret.txt"), "secret\n").unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);

    let (_, batch) = ws.read_with_stamp("a.txt", None, None).unwrap();
    fs::remove_file(tmp.0.join("a.txt")).unwrap();
    symlink(outside.0.join("secret.txt"), tmp.0.join("a.txt")).unwrap();

    let cmp = ws.compare_reads(&batch).unwrap();
    assert!(cmp.changed.is_empty());
    assert_eq!(cmp.unknown, vec!["a.txt"]);
    assert_eq!(cmp.compared, 0);
}

#[test]
fn compare_reads_detects_file_deletion_and_diff_deletion() {
    let tmp = TempDir::new();
    init_repo_with_commit(&tmp.0, &[("a.txt", b"hello\n"), ("b.txt", b"bye\n")]);
    let ws = tmp.open(AccessMode::ReadOnly);

    // read_with_stamp followed by deletion -> changed.
    let (_, read_batch) = ws.read_with_stamp("a.txt", None, None).unwrap();
    fs::remove_file(tmp.0.join("a.txt")).unwrap();
    let cmp = ws.compare_reads(&read_batch).unwrap();
    assert_eq!(cmp.changed, vec!["a.txt"]);
    assert!(cmp.unknown.is_empty());

    // diff_with_stamps captures unstaged deletion of a.txt.
    let (diff, diff_batch) = ws.diff_with_stamps(false, &[]).unwrap();
    assert!(diff.contains("-hello"));
    assert!(!diff_batch.incomplete);
    assert!(
        diff_batch
            .stamps
            .iter()
            .any(|s| s.path == "a.txt" && s.source == SOURCE_UNSTAGED)
    );
    let cmp = ws.compare_reads(&diff_batch).unwrap();
    assert!(cmp.changed.is_empty());
    assert!(cmp.unknown.is_empty());

    // Recreating the deleted file invalidates the deletion stamp.
    fs::write(tmp.0.join("a.txt"), "reborn\n").unwrap();
    let cmp = ws.compare_reads(&diff_batch).unwrap();
    assert_eq!(cmp.changed, vec!["a.txt"]);
}

#[test]
fn diff_with_stamps_captures_both_old_and_new_paths_on_rename() {
    let tmp = TempDir::new();
    init_repo_with_commit(
        &tmp.0,
        &[("old.txt", b"same content for rename detection\n")],
    );
    git(&tmp.0, &["mv", "old.txt", "new.txt"]);
    let ws = tmp.open(AccessMode::ReadOnly);

    let (_, batch) = ws.diff_with_stamps(true, &[]).unwrap();
    assert!(!batch.incomplete);
    let paths: Vec<&str> = batch.stamps.iter().map(|s| s.path.as_str()).collect();
    assert!(paths.contains(&"old.txt"), "missing old path: {paths:?}");
    assert!(paths.contains(&"new.txt"), "missing new path: {paths:?}");

    let cmp = ws.compare_reads(&batch).unwrap();
    assert!(cmp.changed.is_empty());
    assert!(cmp.unknown.is_empty());

    // Recreating old.txt must be detected as changed.
    fs::write(tmp.0.join("old.txt"), "back\n").unwrap();
    let cmp = ws.compare_reads(&batch).unwrap();
    assert_eq!(cmp.changed, vec!["old.txt"]);
}

#[test]
fn diff_with_stamps_handles_binary_diff() {
    let tmp = TempDir::new();
    let bin_v1: &[u8] = &[0x00, 0x01, 0x02, 0xff, 0xfe, 0x00, 0x42];
    let bin_v2: &[u8] = &[0x00, 0x01, 0x02, 0xff, 0xfe, 0x00, 0x43];
    let bin_v3: &[u8] = &[0x00, 0x01, 0x02, 0xff, 0xfe, 0x00, 0x44];
    init_repo_with_commit(&tmp.0, &[("data.bin", bin_v1)]);
    fs::write(tmp.0.join("data.bin"), bin_v2).unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);

    let (diff, batch) = ws.diff_with_stamps(false, &[]).unwrap();
    assert!(diff.contains("Binary files") || diff.contains("data.bin"));
    assert!(!batch.incomplete);
    assert_eq!(batch.stamps.len(), 1);
    assert_eq!(batch.stamps[0].path, "data.bin");
    assert!(batch.stamps[0].digest.is_some());

    let cmp = ws.compare_reads(&batch).unwrap();
    assert!(cmp.changed.is_empty());
    assert!(cmp.unknown.is_empty());

    fs::write(tmp.0.join("data.bin"), bin_v3).unwrap();
    let cmp = ws.compare_reads(&batch).unwrap();
    assert_eq!(cmp.changed, vec!["data.bin"]);
}

#[test]
fn diff_with_stamps_detects_index_only_change() {
    let tmp = TempDir::new();
    init_repo_with_commit(&tmp.0, &[("a.txt", b"v1\n")]);
    fs::write(tmp.0.join("a.txt"), b"v2\n").unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);

    let (_, batch) = ws.diff_with_stamps(false, &[]).unwrap();
    assert!(!batch.incomplete);
    let cmp = ws.compare_reads(&batch).unwrap();
    assert!(cmp.changed.is_empty());

    // Staging a.txt changes only the index; workspace bytes remain "v2\n".
    git(&tmp.0, &["add", "a.txt"]);
    let cmp = ws.compare_reads(&batch).unwrap();
    assert_eq!(cmp.changed, vec!["a.txt"]);
    assert!(cmp.unknown.is_empty());
}

#[test]
fn repeated_reads_and_varied_flag() {
    let tmp = TempDir::new();
    fs::write(tmp.0.join("a.txt"), "v1\n").unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);

    let (_, first) = ws.read_with_stamp("a.txt", None, None).unwrap();
    let (_, second) = ws.read_with_stamp("a.txt", None, None).unwrap();
    assert_eq!(first.stamps[0].digest, second.stamps[0].digest);

    fs::write(tmp.0.join("a.txt"), "v2\n").unwrap();
    let (_, third) = ws.read_with_stamp("a.txt", None, None).unwrap();
    assert_ne!(first.stamps[0].digest, third.stamps[0].digest);

    // A sticky varied stamp is always classified as changed, even if the file
    // currently matches the stored digest.
    let varied_batch = Batch {
        stamps: vec![Sample {
            path: "a.txt".into(),
            source: SOURCE_FILE.into(),
            digest: third.stamps[0].digest.clone(),
            varied: true,
        }],
        incomplete: false,
    };
    let cmp = ws.compare_reads(&varied_batch).unwrap();
    assert_eq!(cmp.changed, vec!["a.txt"]);
    assert!(cmp.unknown.is_empty());
    assert_eq!(cmp.compared, 1);
}

#[test]
fn unobserved_reverted_edit_is_known_limitation() {
    // Documented limitation (design doc A2/A3): stamp comparison checks only the
    // final bytes against the recorded digest; an unobserved v1 -> v2 -> v1
    // revert is not detected by compare_reads (workspace_unchanged handles that).
    let tmp = TempDir::new();
    fs::write(tmp.0.join("a.txt"), "v1\n").unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);

    let (_, batch) = ws.read_with_stamp("a.txt", None, None).unwrap();
    fs::write(tmp.0.join("a.txt"), "v2\n").unwrap();
    fs::write(tmp.0.join("a.txt"), "v1\n").unwrap();

    let cmp = ws.compare_reads(&batch).unwrap();
    assert!(cmp.changed.is_empty());
    assert!(cmp.unknown.is_empty());
    assert_eq!(cmp.compared, 1);
}

#[test]
fn compare_reads_enforces_stamp_file_and_total_budgets() {
    let tmp = TempDir::new();
    fs::write(tmp.0.join("a.txt"), "1234567890").unwrap();
    fs::write(tmp.0.join("b.txt"), "1234567890").unwrap();
    fs::write(tmp.0.join("c.txt"), "1234567890").unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);

    let (_, ba) = ws.read_with_stamp("a.txt", None, None).unwrap();
    let (_, bb) = ws.read_with_stamp("b.txt", None, None).unwrap();
    let (_, bc) = ws.read_with_stamp("c.txt", None, None).unwrap();
    let combined = Batch {
        stamps: vec![
            ba.stamps[0].clone(),
            bb.stamps[0].clone(),
            bc.stamps[0].clone(),
        ],
        incomplete: false,
    };

    // Stamp count budget (2 < 3): third stamp goes to unknown.
    let cmp = ws
        .compare_reads_with_limits(
            &combined,
            2,
            MAX_COMPARE_FILE_BYTES,
            MAX_COMPARE_TOTAL_BYTES,
        )
        .unwrap();
    assert_eq!(cmp.compared, 2);
    assert_eq!(cmp.unknown, vec!["c.txt"]);

    // Total bytes budget (15 bytes): a.txt (10B) fits, b.txt & c.txt exceed -> unknown.
    let cmp = ws
        .compare_reads_with_limits(&combined, MAX_READ_STAMPS, MAX_COMPARE_FILE_BYTES, 15)
        .unwrap();
    assert_eq!(cmp.compared, 1);
    assert_eq!(cmp.unknown, vec!["b.txt", "c.txt"]);

    // Per-file byte budget (5 bytes < 10 bytes): all unknown.
    let cmp = ws
        .compare_reads_with_limits(&combined, MAX_READ_STAMPS, 5, MAX_COMPARE_TOTAL_BYTES)
        .unwrap();
    assert_eq!(cmp.compared, 0);
    assert_eq!(cmp.unknown, vec!["a.txt", "b.txt", "c.txt"]);

    // Unsupported source -> unknown.
    let unsupported = Batch {
        stamps: vec![Sample {
            path: "a.txt".into(),
            source: "unsupported".into(),
            digest: Some("00".into()),
            varied: false,
        }],
        incomplete: false,
    };
    let cmp = ws.compare_reads(&unsupported).unwrap();
    assert_eq!(cmp.unknown, vec!["a.txt"]);
    assert_eq!(cmp.compared, 0);
}

#[cfg(unix)]
#[test]
fn compare_reads_marks_unreadable_file_as_unknown() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new();
    let path = tmp.0.join("secret.txt");
    fs::write(&path, "content\n").unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);

    let (_, batch) = ws.read_with_stamp("secret.txt", None, None).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    let cmp = ws.compare_reads(&batch).unwrap();
    // Restore permissions before asserting so TempDir cleanup always succeeds.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

    assert!(cmp.changed.is_empty());
    assert_eq!(cmp.unknown, vec!["secret.txt"]);
    assert_eq!(cmp.compared, 0);
}

#[cfg(unix)]
#[test]
fn stamped_read_rejects_fifo_without_writer() {
    let tmp = TempDir::new();
    nix::unistd::mkfifo(&tmp.0.join("pipe"), nix::sys::stat::Mode::S_IRUSR).unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        tx.send(ws.read_with_stamp("pipe", None, None)).unwrap();
    });
    assert!(matches!(
        rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn unstaged_edit_after_render_invalidates_evidence() {
    let tmp = TempDir::new();
    init_repo_with_commit(&tmp.0, &[("a", b"base")]);
    fs::write(tmp.0.join("a"), b"first").unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);
    let (text, batch) = ws
        .capture_diff(false, &[], || {
            let text = ws.git_diff(false, &[])?;
            fs::write(tmp.0.join("a"), b"later")?;
            Ok(text)
        })
        .unwrap();
    assert!(text.contains("first"));
    assert!(batch.incomplete);
}

#[test]
fn staged_raw_requires_both_head_and_index_identity() {
    let tmp = TempDir::new();
    init_repo_with_commit(&tmp.0, &[("a", b"base")]);
    fs::write(tmp.0.join("a"), b"first").unwrap();
    git(&tmp.0, &["add", "a"]);
    let ws = tmp.open(AccessMode::ReadOnly);
    let raw = ws
        .git(&["diff", "--cached", "--raw", "--no-abbrev", "-z"])
        .unwrap();
    let changes = parse_raw_diff(&raw.stdout).unwrap();
    let original = ws.load_git_meta(true, &["a"]).unwrap();
    assert!(changes[0].matches(&original, true));
    fs::write(tmp.0.join("a"), b"later").unwrap();
    git(&tmp.0, &["add", "a"]);
    assert!(!changes[0].matches(&ws.load_git_meta(true, &["a"]).unwrap(), true));
    let mut changed_head = original;
    changed_head.head.as_mut().unwrap().clear();
    assert!(!changes[0].matches(&changed_head, true));
}

#[test]
fn empty_directory_scope_and_untracked_inputs_are_incomplete() {
    let tmp = TempDir::new();
    init_repo_with_commit(&tmp.0, &[("dir/a", b"base")]);
    let ws = tmp.open(AccessMode::ReadOnly);
    for path in [".", "dir"] {
        for staged in [true, false] {
            let (_, batch) = ws.diff_with_stamps(staged, &[path.into()]).unwrap();
            assert!(batch.stamps.is_empty() && batch.incomplete);
        }
    }
    fs::write(tmp.0.join("dir/a"), b"changed").unwrap();
    fs::write(tmp.0.join("dir/new"), b"untracked").unwrap();
    for path in [".", "dir", "dir/new"] {
        assert!(
            ws.diff_with_stamps(false, &[path.into()])
                .unwrap()
                .1
                .incomplete
        );
    }
    assert!(
        !ws.diff_with_stamps(false, &["dir/a".into()])
            .unwrap()
            .1
            .incomplete
    );
}

#[test]
fn unchanged_directory_beside_a_file_is_incomplete() {
    let tmp = TempDir::new();
    init_repo_with_commit(&tmp.0, &[("a.txt", b"base"), ("dir/b", b"base")]);
    let ws = tmp.open(AccessMode::ReadOnly);
    for staged in [true, false] {
        let (_, batch) = ws
            .diff_with_stamps(staged, &["a.txt".into(), "dir".into()])
            .unwrap();
        assert_eq!(batch.stamps.len(), 1);
        assert!(batch.incomplete, "staged={staged}");
    }
    // A change under the directory covers it.
    fs::write(tmp.0.join("dir/b"), b"changed").unwrap();
    let (_, batch) = ws
        .diff_with_stamps(false, &["a.txt".into(), "dir".into()])
        .unwrap();
    assert!(!batch.incomplete);
    // A sibling whose name only shares the prefix does not.
    fs::create_dir(tmp.0.join("di")).unwrap();
    let (_, batch) = ws.diff_with_stamps(false, &["di".into()]).unwrap();
    assert!(batch.incomplete);
}

#[test]
fn scoped_stamps_in_large_index_and_head() {
    use std::io::Write;
    use std::process::Stdio;
    let tmp = TempDir::new();
    init_repo_with_commit(&tmp.0, &[("focus", b"base")]);
    let oid = Command::new("git")
        .current_dir(&tmp.0)
        .args(["rev-parse", "HEAD:focus"])
        .output()
        .unwrap();
    let oid = std::str::from_utf8(&oid.stdout).unwrap().trim();
    let mut child = Command::new("git")
        .current_dir(&tmp.0)
        .args(["update-index", "--index-info"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut input = std::io::BufWriter::new(child.stdin.take().unwrap());
        for i in 0..25_000 {
            writeln!(
                input,
                "100644 {oid}\tlarge/unrelated-long-file-name-for-metadata-cap-{i:05}"
            )
            .unwrap();
        }
        input.flush().unwrap();
    }
    assert!(child.wait().unwrap().success());
    git(
        &tmp.0,
        &[
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=test",
            "commit",
            "-qm",
            "large",
        ],
    );
    fs::write(tmp.0.join("focus"), b"updated").unwrap();
    git(&tmp.0, &["add", "focus"]);
    let ws = tmp.open(AccessMode::ReadOnly);
    let (_, batch) = ws.diff_with_stamps(true, &["focus".into()]).unwrap();
    assert!(!batch.incomplete);
    assert_eq!(batch.stamps.len(), 1);
    let cmp = ws.compare_reads(&batch).unwrap();
    assert_eq!(cmp.compared, 1);
    assert!(cmp.unknown.is_empty() && cmp.changed.is_empty());
}

#[test]
fn compare_reads_caps_unknown_entries_to_stamp_budget() {
    let tmp = TempDir::new();
    fs::write(tmp.0.join("p0.txt"), "0").unwrap();
    fs::write(tmp.0.join("p1.txt"), "1").unwrap();
    let ws = tmp.open(AccessMode::ReadOnly);
    let (_, b0) = ws.read_with_stamp("p0.txt", None, None).unwrap();
    let (_, b1) = ws.read_with_stamp("p1.txt", None, None).unwrap();

    let mut stamps = vec![b0.stamps[0].clone(), b1.stamps[0].clone()];
    for i in 2..10 {
        stamps.push(Sample {
            path: format!("p{i}.txt"),
            source: SOURCE_FILE.into(),
            digest: Some("00".into()),
            varied: false,
        });
    }
    let batch = Batch {
        stamps,
        incomplete: false,
    };

    let cmp = ws
        .compare_reads_with_limits(&batch, 2, MAX_COMPARE_FILE_BYTES, MAX_COMPARE_TOTAL_BYTES)
        .unwrap();
    assert_eq!(cmp.compared, 2);
    assert!(
        cmp.unknown.len() <= 2,
        "unknown exceeded stamp budget: {:?}",
        cmp.unknown
    );
}

#[test]
fn diff_with_stamps_rejects_more_than_256_paths() {
    let tmp = TempDir::new();
    init_repo_with_commit(&tmp.0, &[("a.txt", b"base\n")]);
    let ws = tmp.open(AccessMode::ReadOnly);

    let ok_paths = vec!["a.txt".to_string(); 256];
    assert!(ws.diff_with_stamps(false, &ok_paths).is_ok());

    let too_many = vec!["a.txt".to_string(); 257];
    let err = ws.diff_with_stamps(false, &too_many).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "unexpected error: {err}");
}

#[test]
fn hash_bounded_reader_charges_total_read_on_overflow_and_error() {
    use std::io;

    struct FailingReader {
        first: &'static [u8],
        sent: bool,
    }

    impl io::Read for FailingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.sent {
                self.sent = true;
                let n = self.first.len().min(buf.len());
                buf[..n].copy_from_slice(&self.first[..n]);
                return Ok(n);
            }
            Err(io::Error::other("injected read error"))
        }
    }

    let mut total_read = 0u64;
    let outcome = hash_bounded_reader(&b"0123456789abcdef"[..], 10, &mut total_read);
    assert_eq!(outcome, HashOutcome::Unknown);
    assert_eq!(total_read, 11);

    let mut total_read = 0u64;
    let failing = FailingReader {
        first: b"123456",
        sent: false,
    };
    let outcome = hash_bounded_reader(failing, 100, &mut total_read);
    assert_eq!(outcome, HashOutcome::Unknown);
    assert_eq!(total_read, 6);
}
