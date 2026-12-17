//! Embeds the git commit the binary is built from as SCV_CALL_GIT_COMMIT,
//! shown by `scv-call --version`. A SCV_CALL_GIT_COMMIT set in the build
//! environment wins (release builds set it); otherwise `git rev-parse` runs in
//! the source tree. Without git or a repository the commit is empty and only
//! the crate version is printed.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Keeps the first line and only characters that are safe in a cargo
/// directive and in a version line.
fn sanitize(commit: &str) -> String {
    commit
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(40)
        .collect()
}

fn watch_git_path(dir: &Path, name: &str) {
    if let Some(path) = git(dir, &["rev-parse", "--git-path", name]) {
        let path = dir.join(path);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=SCV_CALL_GIT_COMMIT");
    let dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let commit = match std::env::var("SCV_CALL_GIT_COMMIT") {
        Ok(value) => sanitize(&value),
        Err(_) => {
            watch_git_path(&dir, "HEAD");
            watch_git_path(&dir, "packed-refs");
            if let Some(head_ref) = git(&dir, &["symbolic-ref", "-q", "HEAD"]) {
                watch_git_path(&dir, &head_ref);
            }
            git(&dir, &["rev-parse", "--short=12", "HEAD"])
                .map(|c| sanitize(&c))
                .unwrap_or_default()
        }
    };
    println!("cargo:rustc-env=SCV_CALL_GIT_COMMIT={commit}");
}
