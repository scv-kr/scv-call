mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{McpStdio, TempDir, git_init_with_commit, run_git_stdout as git, scv_call_cmd};
use scv_call_core::rules::RulesUpdate;
use scv_call_core::{FileStore, WakeMode};
use serde_json::json;

struct Project {
    root: TempDir,
    state: PathBuf,
    path: PathBuf,
    dest: PathBuf,
}

impl Project {
    fn new() -> Self {
        let root = TempDir::new("project-clones");
        let state = root.path().join("state");
        let store = FileStore::open(&state).unwrap();
        store.register_assistant("alpha", WakeMode::Poll).unwrap();
        store
            .set_assistant_rules(
                "alpha",
                RulesUpdate {
                    branch: Some(Some("work".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        let path = root.path().join("project");
        git_init_with_commit(&path);
        git(&path, &["branch", "-M", "main"]);
        let path = path.canonicalize().unwrap();
        let dest = path.join(".scv-call/assistants/alpha");
        Self {
            root,
            state,
            path,
            dest,
        }
    }

    fn add_origin(&self) -> String {
        let bare = self.root.path().join("origin.git");
        git(
            &self.path,
            &["clone", "--bare", ".", bare.to_str().unwrap()],
        );
        let url = format!("file://{}", bare.display());
        git(&self.path, &["remote", "add", "origin", &url]);
        url
    }

    fn args(&self, exact: bool) -> Vec<&str> {
        let mut args = vec![
            "--json",
            "task",
            "create",
            "--assistant",
            "alpha",
            "--kind",
            "review",
            "--workspace",
            self.path.to_str().unwrap(),
            "--instructions",
            "review",
        ];
        if exact {
            args.push("--workspace-exact");
        }
        args
    }

    fn create(&self, exact: bool) -> std::process::Output {
        scv_call_cmd(&self.state, &self.args(exact))
    }

    fn assert_created(&self, exact: bool, workspace: &Path) {
        let output = self.create(exact);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let created: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let task = FileStore::open(&self.state)
            .unwrap()
            .get(created["task_id"].as_str().unwrap())
            .unwrap();
        assert_eq!(task.workspace, workspace);
    }

    fn assert_failed(&self, expected: &str) -> String {
        let output = self.create(false);
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(expected), "{error}");
        let store = FileStore::open(&self.state).unwrap();
        assert!(store.list(None).unwrap().is_empty());
        assert!(!self.path.join(".scv-call").exists());
        for entry in fs::read_dir(&self.path).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(!name.to_string_lossy().starts_with(".clone-"));
        }
        error.into_owned()
    }
}

#[test]
fn first_task_clones_origin_and_creates_branch_from_main() {
    let project = Project::new();
    let url = project.add_origin();
    fs::write(project.path.join(".gitignore"), "mine\n").unwrap();
    fs::write(project.path.join("README.md"), "local only").unwrap();
    git(&project.path, &["commit", "-am", "not on origin"]);
    project.assert_created(false, &project.dest);
    let read = |file: &str| fs::read_to_string(project.path.join(file)).unwrap();
    assert_eq!(read(".gitignore"), "mine\n");
    assert_eq!(read(".scv-call/.gitignore"), "*\n");
    let dest = &project.dest;
    assert_eq!(git(dest, &["remote", "get-url", "origin"]).trim(), url);
    assert_eq!(git(dest, &["branch", "--show-current"]).trim(), "work");
    assert_eq!(
        fs::read_to_string(dest.join("README.md")).unwrap(),
        "hello scv-call\n"
    );
}

#[cfg(unix)]
#[test]
fn local_path_clone_does_not_hardlink_origin_objects() {
    fn count_hardlinks(dir: &Path) -> usize {
        use std::os::unix::fs::MetadataExt as _;

        let mut count = 0;
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let metadata = entry.metadata().unwrap();
            if metadata.is_dir() {
                count += count_hardlinks(&entry.path());
            } else if metadata.is_file() && metadata.nlink() > 1 {
                count += 1;
            }
        }
        count
    }

    let project = Project::new();
    let url = project.add_origin();
    let origin = url.strip_prefix("file://").unwrap();
    git(&project.path, &["remote", "set-url", "origin", origin]);
    project.assert_created(false, &project.dest);
    assert_eq!(count_hardlinks(&project.dest.join(".git/objects")), 0);
}

#[test]
fn second_task_reuses_dirty_clone_without_fetch() {
    let project = Project::new();
    project.add_origin();
    project.assert_created(false, &project.dest);
    git(
        &project.path,
        &["remote", "set-url", "origin", "../offline.git"],
    );
    git(&project.dest, &["checkout", "-b", "unfinished"]);
    fs::write(project.dest.join("README.md"), "unfinished").unwrap();
    let fetch_head = project.dest.join(".git/FETCH_HEAD");
    fs::write(&fetch_head, "no fetch").unwrap();
    let before = common::workspace_snapshot(&project.dest);
    project.assert_created(false, &project.dest);
    assert_eq!(common::workspace_snapshot(&project.dest), before);
    assert_eq!(fs::read_to_string(fetch_head).unwrap(), "no fetch");
}

#[test]
fn missing_origin_blocks_reuse_without_changing_clone() {
    let project = Project::new();
    project.add_origin();
    project.assert_created(false, &project.dest);
    git(&project.path, &["remote", "remove", "origin"]);
    let before = common::workspace_snapshot(&project.dest);
    let output = project.create(false);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("origin"));
    assert_eq!(common::workspace_snapshot(&project.dest), before);
    let store = FileStore::open(&project.state).unwrap();
    assert_eq!(store.list(None).unwrap().len(), 1);
}

#[test]
fn clone_and_its_descendants_require_workspace_exact() {
    let mut project = Project::new();
    let url = project.add_origin();
    let clone = project.path.join(".scv-call/assistants/other");
    git(&project.path, &["clone", &url, clone.to_str().unwrap()]);
    let message =
        "workspace is already an assistant clone; pass the project root or --workspace-exact";
    project.path = clone;
    project.assert_failed(message);
    project.path = project.path.join("nested/deeper");
    fs::create_dir_all(&project.path).unwrap();
    project.assert_failed(message);
    project.assert_created(true, &project.path);
}

#[test]
fn invalid_project_origin_and_branch_leave_no_clone_tree() {
    let mut plain = Project::new();
    plain.path = plain.root.path().join("plain");
    fs::create_dir(&plain.path).unwrap();
    plain.assert_failed("not a Git working tree");

    let project = Project::new();
    git(&project.path, &["remote", "add", "origin", "https://"]);
    project.assert_failed("invalid origin URL");

    // An invalid branch is refused when the rules are saved, so it never
    // reaches clone creation.
    let project = Project::new();
    project.add_origin();
    let err = FileStore::open(&project.state)
        .unwrap()
        .set_assistant_rules(
            "alpha",
            RulesUpdate {
                branch: Some(Some("work/.hidden".into())),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("invalid branch name"), "{err}");
    assert!(!project.path.join(".scv-call/assistants").exists());
}

#[test]
fn clone_origin_strips_userinfo_but_keeps_at_in_path() {
    let project = Project::new();
    project.add_origin();
    let bare = project.root.path().join("origin@local.git");
    fs::rename(project.root.path().join("origin.git"), &bare).unwrap();
    let url = format!("file://user:pw@localhost{}", bare.display());
    git(&project.path, &["remote", "set-url", "origin", &url]);
    project.assert_created(false, &project.dest);
    let stored = git(&project.dest, &["config", "--local", "remote.origin.url"]);
    assert_eq!(stored.trim(), format!("file://localhost{}", bare.display()));
    let config = fs::read_to_string(project.dest.join(".git/config")).unwrap();
    assert!(!config.contains("user:pw"));
    assert_eq!(
        git(&project.path, &["remote", "get-url", "origin"]).trim(),
        url
    );
}

#[test]
fn relative_origin_is_resolved_from_git_toplevel() {
    let mut project = Project::new();
    project.add_origin();
    git(
        &project.path,
        &["remote", "set-url", "origin", "../origin.git"],
    );
    project.path = project.path.join("subdir");
    fs::create_dir(&project.path).unwrap();
    project.dest = project.path.join(".scv-call/assistants/alpha");
    project.assert_created(false, &project.dest);
    let url = git(&project.dest, &["remote", "get-url", "origin"]);
    let path = Path::new(url.trim());
    assert!(path.is_absolute());
    let bare = project.root.path().join("origin.git");
    assert_eq!(path.canonicalize().unwrap(), bare.canonicalize().unwrap());
}

#[test]
fn missing_rules_branch_starts_at_remote_master_not_main() {
    let project = Project::new();
    git(&project.path, &["checkout", "-b", "master"]);
    fs::write(project.path.join("README.md"), "remote default").unwrap();
    git(&project.path, &["commit", "-am", "default"]);
    project.add_origin();
    project.assert_created(false, &project.dest);
    let dest = &project.dest;
    assert_eq!(git(dest, &["branch", "--show-current"]).trim(), "work");
    assert_eq!(
        git(dest, &["rev-parse", "HEAD"]),
        git(&project.path, &["rev-parse", "master"])
    );
}

#[test]
fn missing_origin_head_falls_back_to_main() {
    let project = Project::new();
    project.add_origin();
    git(
        &project.root.path().join("origin.git"),
        &["symbolic-ref", "HEAD", "refs/heads/missing"],
    );
    project.assert_created(false, &project.dest);
    assert_eq!(
        git(&project.dest, &["rev-parse", "HEAD"]),
        git(&project.path, &["rev-parse", "main"])
    );
}

#[test]
fn workspace_exact_uses_project_without_origin() {
    let project = Project::new();
    project.assert_created(true, &project.path);
    assert!(!project.path.join(".scv-call").exists());
}

#[test]
fn missing_origin_fails_before_task_creation() {
    Project::new().assert_failed("origin");
}

#[test]
fn failed_clone_names_url_and_removes_temporary_directory() {
    let project = Project::new();
    let url = format!("file://{}/missing.git", project.root.path().display());
    git(&project.path, &["remote", "add", "origin", &url]);
    let error = project.assert_failed(&url);
    assert!(error.contains("fatal:"), "{error}");
    git(&project.path, &["remote", "remove", "origin"]);
    project.add_origin();
    project.assert_created(false, &project.dest);
}

#[cfg(unix)]
#[test]
fn git_stderr_is_bounded_and_redacts_url_credentials() {
    let project = Project::new();
    git(
        &project.path,
        &["remote", "add", "origin", "ssh://example.invalid/repo"],
    );
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_scv-call"))
        .arg("--state-dir")
        .arg(&project.state)
        .args(project.args(false))
        .env("GIT_SSH_VARIANT", "ssh")
        .env(
            "GIT_SSH_COMMAND",
            "echo 'probe https://fake:pw@host/repo?private=1' >&2; \
             printf '%080000d tail-marker' 0 >&2; exit 1;",
        )
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("probe https://host/repo"), "{error}");
    assert!(!error.contains("fake:pw"));
    assert!(!error.contains("private=1"));
    assert!(!error.contains("tail-marker"));
    assert!(error.len() < 4096);
    assert!(!project.path.join(".scv-call").exists());
}

#[test]
fn failed_checkout_does_not_publish_a_partial_clone() {
    let project = Project::new();
    git(&project.path, &["branch", "-m", "other"]);
    let url = project.add_origin();
    git(
        &project.root.path().join("origin.git"),
        &["symbolic-ref", "HEAD", "refs/heads/missing"],
    );
    let error = project.assert_failed(&url);
    assert!(error.contains("cannot check out work"), "{error}");
}

#[test]
fn mcp_task_checks_out_existing_origin_branch() {
    let project = Project::new();
    git(&project.path, &["checkout", "-b", "work"]);
    fs::write(project.path.join("README.md"), "remote work").unwrap();
    git(&project.path, &["commit", "-am", "work"]);
    git(&project.path, &["checkout", "main"]);
    project.add_origin();
    let mut mcp = McpStdio::spawn(&project.state);
    mcp.request(1, "initialize", json!({"protocolVersion": "2025-03-26"}));
    let created = mcp.call_tool(
        2,
        "task_create",
        json!({
            "assistant": "alpha",
            "kind": "edit",
            "workspace": project.path,
            "instructions": "edit",
        }),
    );
    assert_eq!(created["task"]["workspace"], json!(project.dest));
    let dest = &project.dest;
    assert_eq!(git(dest, &["branch", "--show-current"]).trim(), "work");
    assert_eq!(
        fs::read_to_string(dest.join("README.md")).unwrap(),
        "remote work"
    );
}
