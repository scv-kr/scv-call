//! `scv-call --version`: the crate version plus the git commit the binary
//! was built from, when the build knew it (see build.rs).

use std::sync::OnceLock;

/// Short commit hash embedded by build.rs; empty when unknown.
pub(crate) const GIT_COMMIT: &str = env!("SCV_CALL_GIT_COMMIT");

/// `0.1.0` without a commit, `0.1.0 (1a2b3c4d5e6f)` with one.
pub(crate) fn version_line(version: &str, commit: &str) -> String {
    let commit = commit.trim();
    if commit.is_empty() {
        version.to_string()
    } else {
        format!("{version} ({commit})")
    }
}

/// The version clap prints after the binary name.
pub(crate) fn version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| version_line(env!("CARGO_PKG_VERSION"), GIT_COMMIT))
}
