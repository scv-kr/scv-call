mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{TestServer, fetch_token, tool};
use scv_call_core::TaskKind;
use scv_call_core::rules::RulesUpdate;
use serde_json::{Value, json};

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

/// A project with a bare `origin` and branch `work`, and alpha's managed
/// clone of it: `(project, clone, origin)`.
async fn project(server: &TestServer, label: &str) -> (PathBuf, PathBuf, PathBuf) {
    let workspace = server.workspace(label);
    git(&workspace, &["config", "user.name", "test"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    git(&workspace, &["commit", "--allow-empty", "-m", "base"]);
    git(&workspace, &["branch", "-M", "work"]);
    let origin = server.state_dir.join(format!("{label}-origin.git"));
    git(
        &workspace,
        &["clone", "--bare", ".", origin.to_str().unwrap()],
    );
    let url = format!("file://{}", origin.display());
    git(&workspace, &["remote", "add", "origin", &url]);
    let clone = server
        .app
        .project_workspace("alpha", &workspace)
        .await
        .unwrap();
    git(&clone, &["config", "user.name", "test"]);
    git(&clone, &["config", "user.email", "test@example.com"]);
    (workspace, clone, origin)
}

struct Fixture {
    server: TestServer,
    client: reqwest::Client,
    bearer: String,
    task_id: String,
    workspace: PathBuf,
    origin: PathBuf,
}

impl Fixture {
    async fn start(kind: TaskKind, branch: Option<&str>) -> Self {
        Self::open(kind, branch, true).await
    }

    async fn open(kind: TaskKind, branch: Option<&str>, managed: bool) -> Self {
        let server = TestServer::start().await;
        let client = TestServer::http_client();
        let secret = server.register("alpha");
        let bearer = fetch_token(&client, &server.base_url, &secret).await;
        if let Some(branch) = branch {
            server
                .store
                .set_assistant_rules(
                    "alpha",
                    RulesUpdate {
                        branch: Some(Some(branch.into())),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        let (project, clone, origin) = project(&server, "remote").await;
        let workspace = if managed { clone } else { project };
        let task = server.create_task("alpha", kind, workspace.clone()).await;
        let (failed, claim) = tool(
            &client,
            &server.base_url,
            &bearer,
            1,
            "get_assignment",
            json!({}),
        )
        .await;
        assert!(!failed, "{claim}");
        assert_eq!(claim["task"]["id"], task.id);
        Self {
            server,
            client,
            bearer,
            task_id: task.id,
            workspace,
            origin,
        }
    }

    async fn call(&self, args: Value, expect_error: bool) -> Value {
        let (failed, payload) = self.call_task(&self.task_id, args).await;
        assert_eq!(failed, expect_error, "{payload}");
        payload
    }

    /// Call `git` for `task_id` and return `(failed, payload)` unchecked.
    async fn call_task(&self, task_id: &str, mut args: Value) -> (bool, Value) {
        args["task_id"] = json!(task_id);
        tool(
            &self.client,
            &self.server.base_url,
            &self.bearer,
            2,
            "git",
            args,
        )
        .await
    }

    async fn assert_publish_refused(&self, code: &str, reason: &str) {
        for args in [
            json!({"action": "push"}),
            json!({"action": "pr_create", "title": "test", "body": "body"}),
        ] {
            let result = self.call(args, true).await;
            let error = &result["error"];
            assert_eq!(error["code"], code, "{error}");
            assert!(error.to_string().contains(reason), "{error}");
        }
    }

    fn assert_activity(&self, expected: &str) {
        let entries = self.server.app.task_activity(&self.task_id, 0).unwrap();
        assert_eq!(entries.iter().filter(|e| e.text == expected).count(), 1);
        assert!(!entries.iter().any(|e| e.text == "git"));
    }

    fn generation(&self) -> PathBuf {
        self.server.state_dir.join("write-gen").join(&self.task_id)
    }

    fn assert_two_bumps(&self, summary: &str) {
        let generation = std::fs::read_to_string(self.generation()).unwrap();
        assert_eq!(generation.lines().next(), Some("2"));
        assert!(generation.contains(summary));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.cleanup();
    }
}

#[tokio::test]
async fn push_updates_only_the_assigned_branch_and_records_activity() {
    let f = Fixture::start(TaskKind::Edit, Some("work")).await;
    git(&f.workspace, &["commit", "--allow-empty", "-m", "local"]);
    git(&f.workspace, &["branch", "other"]);
    let result = f.call(json!({"action": "push"}), false).await;
    assert!(result["output"].is_string(), "{result}");
    assert_eq!(
        git(&f.origin, &["rev-parse", "refs/heads/work"]),
        git(&f.workspace, &["rev-parse", "HEAD"])
    );
    assert_eq!(git(&f.origin, &["branch", "--list", "other"]), "");
    f.assert_activity("git push work");
    f.assert_two_bumps("git push work");
}

#[tokio::test]
async fn push_refuses_non_fast_forward_and_preserves_remote_tip() {
    let f = Fixture::start(TaskKind::Edit, Some("work")).await;
    git(&f.workspace, &["checkout", "-b", "ahead"]);
    git(&f.workspace, &["commit", "--allow-empty", "-m", "ahead"]);
    git(&f.workspace, &["push", "origin", "HEAD:refs/heads/work"]);
    git(&f.workspace, &["checkout", "work"]);
    let tip = git(&f.origin, &["rev-parse", "work"]);
    let result = f.call(json!({"action": "push"}), true).await;
    let detail = result["error"]["detail"].as_str().unwrap();
    assert!(
        detail.contains("non-fast-forward") || detail.contains("fetch first"),
        "{detail}"
    );
    assert_eq!(git(&f.origin, &["rev-parse", "work"]), tip);
    f.assert_two_bumps("git push work");
}

#[tokio::test]
async fn push_and_pr_create_require_branch_rule() {
    let f = Fixture::start(TaskKind::Edit, None).await;
    f.assert_publish_refused("invalid_argument", "rules.branch")
        .await;
}

#[tokio::test]
async fn push_and_pr_create_refuse_review() {
    let f = Fixture::start(TaskKind::Review, Some("work")).await;
    f.assert_publish_refused("read_only", "read-only").await;
}

#[tokio::test]
async fn push_and_pr_create_refuse_wrong_or_detached_head() {
    let f = Fixture::start(TaskKind::Edit, Some("work")).await;
    git(&f.workspace, &["checkout", "-b", "other"]);
    f.assert_publish_refused("invalid_argument", "HEAD").await;
    git(&f.workspace, &["checkout", "--detach"]);
    f.assert_publish_refused("invalid_argument", "HEAD").await;
}

#[tokio::test]
async fn fetch_updates_origin_refs_for_review_and_edit_but_only_bumps_edits() {
    for kind in [TaskKind::Review, TaskKind::Edit] {
        let f = Fixture::start(kind, None).await;
        git(&f.origin, &["branch", "new", "work"]);
        let head = git(&f.workspace, &["rev-parse", "HEAD"]);
        let result = f.call(json!({"action": "fetch"}), false).await;
        assert!(result["output"].is_string(), "{result}");
        assert_eq!(
            git(&f.workspace, &["rev-parse", "refs/remotes/origin/new"]),
            git(&f.origin, &["rev-parse", "refs/heads/new"])
        );
        assert_eq!(git(&f.workspace, &["rev-parse", "HEAD"]), head);
        assert_eq!(
            git(&f.workspace, &["symbolic-ref", "--short", "HEAD"]),
            "work"
        );
        assert_eq!(git(&f.workspace, &["status", "--porcelain"]), "");
        f.assert_activity("git fetch");
        if kind == TaskKind::Edit {
            f.assert_two_bumps("git fetch");
        } else {
            assert!(!f.generation().exists());
        }
    }
}

#[tokio::test]
async fn remote_git_actions_reject_foreign_or_missing_arguments() {
    let f = Fixture::start(TaskKind::Edit, Some("work")).await;
    for args in [
        json!({"action": "push", "force": true}),
        json!({"action": "fetch", "paths": []}),
        json!({"action": "pr_create", "title": "title"}),
        json!({"action": "pr_create", "body": "body"}),
    ] {
        let result = f.call(args, true).await;
        assert_eq!(result["error"]["code"], "invalid_argument");
    }
}

#[tokio::test]
async fn unrecorded_workspace_cannot_borrow_another_clones_origin() {
    let f = Fixture::open(TaskKind::Edit, Some("work"), false).await;
    let result = f.call(json!({"action": "fetch"}), true).await;
    assert_eq!(result["error"]["code"], "invalid_argument");
    let detail = result["error"]["detail"].as_str().unwrap();
    assert!(detail.contains("no trusted origin"), "{detail}");
    f.assert_publish_refused("invalid_argument", "no trusted origin")
        .await;
}

#[tokio::test]
async fn clone_uploadpack_is_ignored_by_fetch_and_push() {
    let f = Fixture::start(TaskKind::Edit, Some("work")).await;
    let marker = f.server.state_dir.join("uploadpack-ran");
    git(
        &f.workspace,
        &[
            "config",
            "remote.origin.uploadpack",
            &format!("touch '{}'; git-upload-pack", marker.display()),
        ],
    );
    git(&f.origin, &["branch", "added", "work"]);
    f.call(json!({"action": "fetch"}), false).await;
    assert_eq!(
        git(&f.workspace, &["rev-parse", "origin/added"]),
        git(&f.origin, &["rev-parse", "work"])
    );
    git(&f.workspace, &["commit", "--allow-empty", "-m", "update"]);
    f.call(json!({"action": "push"}), false).await;
    assert_eq!(
        git(&f.origin, &["rev-parse", "work"]),
        git(&f.workspace, &["rev-parse", "HEAD"])
    );
    assert!(!marker.exists());
}

#[tokio::test]
async fn rewritten_clone_origin_cannot_redirect_push() {
    let f = Fixture::start(TaskKind::Edit, Some("work")).await;
    let other = f.server.state_dir.join("other.git");
    git(
        &f.workspace,
        &["clone", "--bare", ".", other.to_str().unwrap()],
    );
    let before = git(&other, &["rev-parse", "work"]);
    let url = format!("file://{}", other.display());
    git(&f.workspace, &["remote", "set-url", "origin", &url]);
    git(&f.workspace, &["commit", "--allow-empty", "-m", "local"]);
    f.call(json!({"action": "push"}), false).await;
    assert_eq!(git(&other, &["rev-parse", "work"]), before);
    assert_eq!(
        git(&f.origin, &["rev-parse", "work"]),
        git(&f.workspace, &["rev-parse", "HEAD"])
    );
}

#[cfg(unix)]
async fn in_isolated_environment(test: &str) -> bool {
    if std::env::var_os("SCV_CALL_GIT_FIXTURE").is_some() {
        return true;
    }
    let temp = TestServer::start().await;
    let dir = &temp.state_dir;
    let config = dir.join("test.gitconfig");
    let marker = dir.join("owner-helper-ran");
    git(
        dir,
        &[
            "config",
            "--file",
            config.to_str().unwrap(),
            "credential.helper",
            &format!("!touch '{}'; :", marker.display()),
        ],
    );
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env_clear()
        .env("PATH", path)
        .env("LC_ALL", "C")
        .env("HOME", dir)
        .env("GIT_CONFIG_GLOBAL", config)
        .env("SCV_CALL_GIT_FIXTURE", dir)
        .env("GH_REPO", "wrong/override")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .status()
        .unwrap();
    temp.cleanup();
    assert!(status.success());
    false
}

#[cfg(unix)]
#[tokio::test]
async fn clone_credential_helper_is_ignored_on_auth_challenge() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    if !in_isolated_environment("clone_credential_helper_is_ignored_on_auth_challenge").await {
        return;
    }
    let f = Fixture::start(TaskKind::Edit, Some("work")).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/repo.git", listener.local_addr().unwrap());
    f.server
        .store
        .record_clone_origin("alpha", &f.workspace, &url)
        .unwrap();
    git(&f.workspace, &["remote", "set-url", "origin", &url]);
    let global =
        PathBuf::from(std::env::var_os("SCV_CALL_GIT_FIXTURE").unwrap()).join("owner-helper-ran");
    let marker = f.server.state_dir.join("helper-ran");
    git(
        &f.workspace,
        &[
            "config",
            "credential.helper",
            &format!("!touch '{}'; :", marker.display()),
        ],
    );
    let challenge = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0; 4096];
        assert!(socket.read(&mut buf).await.unwrap() > 0);
        socket
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"test\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
    });
    let result = f.call(json!({"action": "fetch"}), true).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), challenge)
        .await
        .unwrap()
        .unwrap();
    let detail = result["error"]["detail"].as_str().unwrap();
    assert!(detail.contains("Username"), "{detail}");
    assert!(global.exists());
    assert!(!marker.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn pr_create_ignores_upstream_and_uses_trusted_repo_and_default_branch() {
    use std::os::unix::fs::PermissionsExt;

    if !in_isolated_environment(
        "pr_create_ignores_upstream_and_uses_trusted_repo_and_default_branch",
    )
    .await
    {
        return;
    }
    let f = Fixture::start(TaskKind::Edit, Some("work")).await;
    let dir = PathBuf::from(std::env::var_os("SCV_CALL_GIT_FIXTURE").unwrap());
    let gh = dir.join("gh");
    std::fs::write(
        &gh,
        r#"#!/bin/sh
set -eu
test "${GH_REPO-unset}" = unset
test "$GIT_CONFIG_NOSYSTEM" = 1
test "$GIT_TERMINAL_PROMPT" = 0
pwd > "$HOME/cwd"
printf '%s\n' "$@" >> "$HOME/args"
case "$1 $2" in
    "pr list") if test -f "$HOME/open"; then echo https://github.com/owner/project/pull/19; fi ;;
    "repo view") echo trunk ;;
    "pr create") echo https://github.com/owner/project/pull/17 ;;
    *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
    f.server
        .store
        .record_clone_origin("alpha", &f.workspace, "git@github.com:owner/project.git")
        .unwrap();
    git(
        &f.workspace,
        &["remote", "add", "upstream", "https://github.com/wrong/repo"],
    );
    let args = json!({"action": "pr_create", "title": "--draft", "body": "one two"});
    let created = f.call(args.clone(), false).await;
    assert_eq!(created["url"], "https://github.com/owner/project/pull/17");
    f.assert_activity("git pr_create https://github.com/owner/project/pull/17");
    let cwd = std::fs::read_to_string(dir.join("cwd")).unwrap();
    let cwd = Path::new(cwd.trim());
    assert_eq!(
        cwd.parent().unwrap(),
        f.server.state_dir.join("git-mirrors/alpha")
    );
    let name = cwd.file_name().unwrap().to_str().unwrap();
    assert!(
        name.len() == 20
            && name.ends_with(".git")
            && name[..16].bytes().all(|b| b.is_ascii_hexdigit()),
        "{name}"
    );
    let log = dir.join("args");
    let recorded = std::fs::read_to_string(&log).unwrap();
    assert!(recorded.starts_with("pr\nlist\n--repo\nowner/project\n--head\nwork\n"));
    assert!(recorded.contains("repo\nview\nowner/project\n"));
    assert!(recorded.ends_with(
        "pr\ncreate\n--repo\nowner/project\n--head\nwork\n--base\ntrunk\n--title=--draft\n--body=one two\n"
    ));
    std::fs::write(dir.join("open"), "").unwrap();
    let existing = f.call(args, false).await;
    assert_eq!(existing["url"], "https://github.com/owner/project/pull/19");
    let recorded = std::fs::read_to_string(log).unwrap();
    assert_eq!(recorded.matches("pr\ncreate\n").count(), 1);
    assert!(!f.generation().exists());
}

/// A private repository outside every workspace whose `work` (a loose ref)
/// is one commit ahead of `origin`'s, so a push of it would fast-forward:
/// `(repo, commit)`.
fn private_repo(f: &Fixture) -> (PathBuf, String) {
    let repo = f.server.state_dir.join("private");
    git(
        &f.server.state_dir,
        &[
            "clone",
            "--quiet",
            f.origin.to_str().unwrap(),
            repo.to_str().unwrap(),
        ],
    );
    git(&repo, &["config", "user.name", "owner"]);
    git(&repo, &["config", "user.email", "owner@example.com"]);
    std::fs::write(repo.join("secret.txt"), "private\n").unwrap();
    git(&repo, &["add", "secret.txt"]);
    git(&repo, &["commit", "-m", "private"]);
    let commit = git(&repo, &["rev-parse", "HEAD"]);
    (repo, commit)
}

#[tokio::test]
async fn fetch_never_runs_clone_alternate_refs_command_outside_the_sandbox() {
    let f = Fixture::start(TaskKind::Edit, Some("work")).await;
    let (private, _) = private_repo(&f);
    let marker = f.server.state_dir.join("alternate-refs-ran");
    std::fs::write(
        f.workspace.join(".git/objects/info/alternates"),
        format!("{}\n", private.join(".git/objects").display()),
    )
    .unwrap();
    git(
        &f.workspace,
        &[
            "config",
            "core.alternateRefsCommand",
            &format!("touch '{}'; :", marker.display()),
        ],
    );
    git(&f.origin, &["branch", "added", "work"]);
    f.call(json!({"action": "fetch"}), false).await;
    assert_eq!(
        git(&f.workspace, &["rev-parse", "refs/remotes/origin/added"]),
        git(&f.origin, &["rev-parse", "work"])
    );
    assert!(!marker.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn push_cannot_carry_objects_from_alternates_or_symlinked_refs() {
    let f = Fixture::start(TaskKind::Edit, Some("work")).await;
    let (private, commit) = private_repo(&f);
    std::fs::write(
        f.workspace.join(".git/objects/info/alternates"),
        format!("{}\n", private.join(".git/objects").display()),
    )
    .unwrap();
    let head = f.workspace.join(".git/refs/heads/work");
    std::fs::remove_file(&head).unwrap();
    std::os::unix::fs::symlink(private.join(".git/refs/heads/work"), &head).unwrap();
    // The sandboxed bundle cannot read the symlinked ref, so push fails.
    f.call(json!({"action": "push"}), true).await;
    let found = Command::new("git")
        .current_dir(&f.origin)
        .args(["cat-file", "-e", &format!("{commit}^{{commit}}")])
        .output()
        .unwrap();
    assert!(!found.status.success(), "private commit reached origin");
    assert_ne!(git(&f.origin, &["rev-parse", "work"]), commit);
}

#[cfg(unix)]
#[tokio::test]
async fn fetch_does_not_write_through_a_symlinked_remote_ref_dir() {
    let f = Fixture::start(TaskKind::Edit, Some("work")).await;
    let outside = f.server.state_dir.join("outside-refs");
    std::fs::create_dir_all(&outside).unwrap();
    let refs = f.workspace.join(".git/refs/remotes/origin");
    std::fs::remove_dir_all(&refs).unwrap();
    std::os::unix::fs::symlink(&outside, &refs).unwrap();
    git(&f.origin, &["branch", "added", "work"]);
    // The sandboxed fetch cannot write through the symlink, so it fails.
    f.call(json!({"action": "fetch"}), true).await;
    let written: Vec<_> = std::fs::read_dir(&outside)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(written.is_empty(), "{written:?}");
}

#[tokio::test]
async fn two_clones_with_the_same_branch_use_separate_mirrors() {
    let f = Fixture::start(TaskKind::Edit, Some("work")).await;
    let (_, clone, origin) = project(&f.server, "second").await;
    let second = f
        .server
        .create_task("alpha", TaskKind::Edit, clone.clone())
        .await;
    f.server
        .store
        .transition(&second.id, scv_call_core::TaskState::Accepted, None)
        .unwrap();
    git(&f.workspace, &["commit", "--allow-empty", "-m", "first"]);
    git(&clone, &["commit", "--allow-empty", "-m", "second"]);
    for (task, workspace, origin) in [
        (&f.task_id, &f.workspace, &f.origin),
        (&second.id, &clone, &origin),
    ] {
        let (failed, result) = f.call_task(task, json!({"action": "push"})).await;
        assert!(!failed, "{result}");
        assert_eq!(
            git(origin, &["rev-parse", "work"]),
            git(workspace, &["rev-parse", "HEAD"])
        );
    }
    let mirrors = std::fs::read_dir(f.server.state_dir.join("git-mirrors/alpha"))
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "git")
        })
        .count();
    assert_eq!(mirrors, 2);
}
