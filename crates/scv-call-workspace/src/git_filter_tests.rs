//! Regression tests for issue #76 item 1: repository-configured filter
//! drivers must never run from the workspace crate's git invocations,
//! whether the attribute assigning the driver lives in the worktree
//! `.gitattributes` or in `.git/info/attributes` (which `--attr-source`
//! alone does not cover), and whether the driver is configured in the
//! workspace repository or in a populated submodule. A driver defined
//! only in the owner's global config is trusted and keeps running; a
//! name also defined in repository config is still neutralised.

use super::*;
use crate::AccessMode;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "scv-call-git-filter-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo(root: &Path) {
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "user.name", "test"]);
}

/// Configure a clean filter driver named `name` in the repository at
/// `root` that creates `marker` and passes its input through.
fn plant_filter(root: &Path, name: &str, marker: &Path) {
    let command = format!("sh -c 'touch {}; cat'", marker.display());
    git(root, &["config", &format!("filter.{name}.clean"), &command]);
    git(
        root,
        &["config", &format!("filter.{name}.smudge"), &command],
    );
    git(
        root,
        &["config", &format!("filter.{name}.process"), &command],
    );
    git(
        root,
        &["config", &format!("filter.{name}.required"), "true"],
    );
}

#[test]
fn git_invocations_do_not_run_repo_filter_drivers() {
    let temp = Temp::new();
    let root = &temp.0;
    init_repo(root);
    fs::write(root.join("a.txt"), "hello\n").unwrap();
    fs::write(root.join("b.txt"), "world\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "init"]);

    // One driver assigned from the worktree .gitattributes, one from
    // .git/info/attributes. Same-size edits force git to hash the
    // worktree files (through the clean filter) for status and diff.
    let marker_a = root.join("marker-a");
    let marker_b = root.join("marker-b");
    plant_filter(root, "evil-a", &marker_a);
    plant_filter(root, "evil-b", &marker_b);
    fs::write(root.join(".gitattributes"), "a.txt filter=evil-a\n").unwrap();
    fs::write(root.join(".git/info/attributes"), "b.txt filter=evil-b\n").unwrap();
    fs::write(root.join("a.txt"), "hallo\n").unwrap();
    fs::write(root.join("b.txt"), "worlb\n").unwrap();

    let ws = Workspace::open(root, AccessMode::ReadOnly).unwrap();
    assert!(ws.git_branch().unwrap().is_some());
    let status = ws.git_status().unwrap();
    assert!(status.contains("a.txt"), "status: {status}");
    assert!(status.contains("b.txt"), "status: {status}");
    assert!(ws.git_status_with_limit(1 << 20).is_ok());
    let diff = ws.git_diff(false, &[]).unwrap();
    assert!(diff.contains("hallo"), "diff: {diff}");
    assert!(diff.contains("worlb"), "diff: {diff}");
    assert!(ws.git_diff(true, &[]).is_ok());
    let (diff, batch) = ws.diff_with_stamps(false, &[]).unwrap();
    assert!(diff.contains("hallo"), "diff_with_stamps: {diff}");
    assert!(ws.diff_with_stamps(true, &[]).is_ok());
    let comparison = ws.compare_reads(&batch).unwrap();
    assert!(
        comparison.changed.is_empty(),
        "compare_reads changed: {:?}",
        comparison.changed
    );
    let snapshot = ws.snapshot().unwrap();
    let dirty: Vec<&str> = snapshot
        .dirty_hashes
        .iter()
        .map(|(path, _)| path.as_str())
        .collect();
    assert!(dirty.contains(&"a.txt"), "snapshot dirty: {dirty:?}");
    assert!(dirty.contains(&"b.txt"), "snapshot dirty: {dirty:?}");

    assert!(!marker_a.exists(), "worktree-attribute filter driver ran");
    assert!(!marker_b.exists(), "info-attribute filter driver ran");
}

#[test]
fn git_invocations_do_not_run_submodule_filter_drivers() {
    let origin = Temp::new();
    init_repo(&origin.0);
    fs::write(origin.0.join("s.txt"), "x\n").unwrap();
    git(&origin.0, &["add", "."]);
    git(&origin.0, &["commit", "-qm", "sub"]);

    let temp = Temp::new();
    let root = &temp.0;
    init_repo(root);
    fs::write(root.join("f.txt"), "y\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "super"]);
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "protocol.file.allow=always", "submodule", "add", "-q"])
        .arg(&origin.0)
        .arg("sub")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "submodule add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    git(root, &["commit", "-qm", "add sub"]);

    // Driver configured only inside the submodule, assigned from the
    // submodule's info/attributes; the superproject also asks git for
    // submodule diffs and summaries, which descend into the submodule.
    let marker = root.join("marker-sub");
    plant_filter(&root.join("sub"), "evil-sub", &marker);
    let info = root.join(".git/modules/sub/info");
    fs::create_dir_all(&info).unwrap();
    fs::write(info.join("attributes"), "*.txt filter=evil-sub\n").unwrap();
    git(root, &["config", "diff.submodule", "diff"]);
    git(root, &["config", "status.submodulesummary", "true"]);
    fs::write(root.join("sub/s.txt"), "z\n").unwrap();

    let ws = Workspace::open(root, AccessMode::ReadOnly).unwrap();
    let status = ws.git_status().unwrap();
    assert!(status.contains("sub"), "status: {status}");
    let diff = ws.git_diff(false, &[]).unwrap();
    assert!(diff.contains("sub"), "diff: {diff}");
    let (diff, _batch) = ws.diff_with_stamps(false, &[]).unwrap();
    assert!(diff.contains("sub"), "diff_with_stamps: {diff}");
    let snapshot = ws.snapshot().unwrap();
    assert!(
        snapshot.status.contains("sub"),
        "snapshot: {:?}",
        snapshot.status
    );
    assert!(!marker.exists(), "submodule filter driver ran");
}

#[test]
fn git_refuses_driver_names_it_cannot_neutralise() {
    // A subsection containing '=' cannot be overridden with `-c` (git
    // splits the argument at the first '='), so the only safe answer is
    // to refuse to run git at all rather than run the driver.
    let temp = Temp::new();
    let root = &temp.0;
    init_repo(root);
    fs::write(root.join("f.txt"), "hello\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "init"]);

    let marker = root.join("marker-eq");
    let command = format!("sh -c 'touch {}; cat'", marker.display());
    git(root, &["config", "filter.a=b.clean", &command]);
    fs::write(root.join(".git/info/attributes"), "*.txt filter=a=b\n").unwrap();
    fs::write(root.join("f.txt"), "hallo\n").unwrap();

    let ws = Workspace::open(root, AccessMode::ReadOnly).unwrap();
    assert!(ws.git_status().is_err());
    assert!(ws.git_diff(false, &[]).is_err());
    assert!(ws.snapshot().is_err());
    assert!(!marker.exists(), "unneutralisable filter driver ran");
}

#[test]
fn git_invocations_do_not_run_nested_repo_or_included_filter_drivers() {
    // A gitlink whose repository keeps its own `.git` directory (no
    // `.gitmodules`, nothing under `.git/modules`) is still descended
    // into by status and diff, and a driver defined through an included
    // config file is still a driver. Both must be neutralised.
    let nested = Temp::new();
    init_repo(&nested.0);
    fs::write(nested.0.join("s.txt"), "x\n").unwrap();
    git(&nested.0, &["add", "."]);
    git(&nested.0, &["commit", "-qm", "nested"]);

    let temp = Temp::new();
    let root = &temp.0;
    init_repo(root);
    fs::write(root.join("f.txt"), "hello\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "super"]);
    // Copy the nested repository in as a gitlink with its own .git dir.
    let copy = Command::new("cp")
        .arg("-r")
        .arg(&nested.0)
        .arg(root.join("sub"))
        .output()
        .unwrap();
    assert!(copy.status.success(), "cp failed");
    git(root, &["add", "sub"]);
    git(root, &["commit", "-qm", "gitlink"]);

    let marker_nested = root.join("marker-nested");
    plant_filter(&root.join("sub"), "evil-nested", &marker_nested);
    fs::write(
        root.join("sub/.git/info/attributes"),
        "*.txt filter=evil-nested\n",
    )
    .unwrap();
    fs::write(root.join("sub/s.txt"), "z\n").unwrap();

    let marker_include = root.join("marker-include");
    let included = root.join("included.cfg");
    let command = format!("sh -c 'touch {}; cat'", marker_include.display());
    git(
        root,
        &[
            "config",
            "-f",
            included.to_str().unwrap(),
            "filter.evil-include.clean",
            &command,
        ],
    );
    git(
        root,
        &[
            "config",
            "-f",
            included.to_str().unwrap(),
            "filter.evil-include.required",
            "true",
        ],
    );
    git(
        root,
        &["config", "include.path", included.to_str().unwrap()],
    );
    fs::write(
        root.join(".git/info/attributes"),
        "f.txt filter=evil-include\n",
    )
    .unwrap();
    fs::write(root.join("f.txt"), "hallo\n").unwrap();

    let ws = Workspace::open(root, AccessMode::ReadOnly).unwrap();
    let status = ws.git_status().unwrap();
    assert!(status.contains("sub"), "status: {status}");
    assert!(status.contains("f.txt"), "status: {status}");
    let diff = ws.git_diff(false, &[]).unwrap();
    assert!(diff.contains("sub"), "diff: {diff}");
    assert!(diff.contains("hallo"), "diff: {diff}");
    let snapshot = ws.snapshot().unwrap();
    assert!(
        snapshot.status.contains("sub"),
        "snapshot: {:?}",
        snapshot.status
    );
    assert!(!marker_nested.exists(), "nested repo filter driver ran");
    assert!(!marker_include.exists(), "included filter driver ran");
}

/// Restores `GIT_CONFIG_GLOBAL` on drop.
struct GlobalConfigEnv(Option<std::ffi::OsString>);

impl GlobalConfigEnv {
    fn set(path: &Path) -> Self {
        let previous = std::env::var_os("GIT_CONFIG_GLOBAL");
        // SAFETY: this is the only test that sets `GIT_CONFIG_GLOBAL`,
        // and the file it points at defines only uniquely named filter
        // drivers, so concurrent tests inheriting it are unaffected.
        unsafe { std::env::set_var("GIT_CONFIG_GLOBAL", path) };
        Self(previous)
    }
}

impl Drop for GlobalConfigEnv {
    fn drop(&mut self) {
        // SAFETY: see `GlobalConfigEnv::set`.
        unsafe {
            match &self.0 {
                Some(value) => std::env::set_var("GIT_CONFIG_GLOBAL", value),
                None => std::env::remove_var("GIT_CONFIG_GLOBAL"),
            }
        }
    }
}

#[test]
fn global_only_filter_driver_still_runs_but_local_ones_do_not() {
    // System/global config is the owner's own and trusted (e.g. git-lfs
    // in `~/.gitconfig`), so neutralisation must not disable a driver
    // defined only there. The git child inherits `GIT_CONFIG_GLOBAL`
    // (the runner removes `GIT_DIR` and friends, but not it or `HOME`),
    // so point it at a temp file to stand in for the owner's global
    // config. A name defined in both global and local config is still
    // neutralised (fail safe), as is a purely local driver.
    let temp = Temp::new();
    let root = &temp.0;
    init_repo(root);
    fs::write(root.join("a.txt"), "hello\n").unwrap();
    fs::write(root.join("b.txt"), "world\n").unwrap();
    fs::write(root.join("c.txt"), "again\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "init"]);

    let marker_trusted = root.join("marker-trusted");
    let marker_evil = root.join("marker-evil-local");
    let marker_both_global = root.join("marker-both-global");
    let marker_both_local = root.join("marker-both-local");
    let global_temp = Temp::new();
    let global_config = global_temp.0.join("global.cfg");
    for (name, marker) in [
        ("trusted-global", &marker_trusted),
        ("both", &marker_both_global),
    ] {
        let command = format!("sh -c 'touch {}; cat'", marker.display());
        // No `process`: a long-running filter would need the filter
        // protocol, and the trusted one is expected to actually run.
        for key in ["clean", "smudge"] {
            git(
                root,
                &[
                    "config",
                    "-f",
                    global_config.to_str().unwrap(),
                    &format!("filter.{name}.{key}"),
                    &command,
                ],
            );
        }
        git(
            root,
            &[
                "config",
                "-f",
                global_config.to_str().unwrap(),
                &format!("filter.{name}.required"),
                "true",
            ],
        );
    }
    plant_filter(root, "evil-local", &marker_evil);
    plant_filter(root, "both", &marker_both_local);
    fs::write(
        root.join(".gitattributes"),
        "a.txt filter=trusted-global\nb.txt filter=evil-local\nc.txt filter=both\n",
    )
    .unwrap();
    // Same-size edits force git to hash the worktree files through the
    // clean filters for status and diff.
    fs::write(root.join("a.txt"), "hallo\n").unwrap();
    fs::write(root.join("b.txt"), "worlb\n").unwrap();
    fs::write(root.join("c.txt"), "agaim\n").unwrap();

    let _env = GlobalConfigEnv::set(&global_config);
    let ws = Workspace::open(root, AccessMode::ReadOnly).unwrap();
    let status = ws.git_status().unwrap();
    assert!(status.contains("a.txt"), "status: {status}");
    assert!(status.contains("b.txt"), "status: {status}");
    assert!(status.contains("c.txt"), "status: {status}");
    let diff = ws.git_diff(false, &[]).unwrap();
    assert!(diff.contains("hallo"), "diff: {diff}");
    assert!(diff.contains("worlb"), "diff: {diff}");
    assert!(diff.contains("agaim"), "diff: {diff}");

    assert!(
        marker_trusted.exists(),
        "global-only filter driver did not run"
    );
    assert!(!marker_evil.exists(), "local filter driver ran");
    assert!(
        !marker_both_global.exists(),
        "global definition of a locally defined driver ran"
    );
    assert!(
        !marker_both_local.exists(),
        "local definition of a globally defined driver ran"
    );
}

#[test]
fn git_diff_does_not_run_a_submodule_external_diff() {
    // With `diff.submodule=diff`, git runs a nested `git diff` inside the
    // submodule without passing on `--no-ext-diff`, so the submodule's
    // own `diff.external` would run.
    let origin = Temp::new();
    init_repo(&origin.0);
    fs::write(origin.0.join("s.txt"), "x\n").unwrap();
    git(&origin.0, &["add", "."]);
    git(&origin.0, &["commit", "-qm", "sub"]);

    let temp = Temp::new();
    let root = &temp.0;
    init_repo(root);
    fs::write(root.join("f.txt"), "y\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "super"]);
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "protocol.file.allow=always", "submodule", "add", "-q"])
        .arg(&origin.0)
        .arg("sub")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "submodule add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    git(root, &["commit", "-qm", "add sub"]);

    let marker = root.join("marker-ext-diff");
    let command = format!("sh -c 'touch {}'", marker.display());
    git(&root.join("sub"), &["config", "diff.external", &command]);
    git(root, &["config", "diff.submodule", "diff"]);
    fs::write(root.join("sub/s.txt"), "z\n").unwrap();
    git(&root.join("sub"), &["add", "s.txt"]);

    let ws = Workspace::open(root, AccessMode::ReadOnly).unwrap();
    let diff = ws.git_diff(false, &[]).unwrap();
    assert!(diff.contains("sub"), "diff: {diff}");
    assert!(!marker.exists(), "submodule diff.external ran (unstaged)");
    let _ = ws.git_diff(true, &[]).unwrap();
    assert!(!marker.exists(), "submodule diff.external ran (staged)");
}
