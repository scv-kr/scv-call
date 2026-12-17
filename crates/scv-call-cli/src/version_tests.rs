use crate::version::{GIT_COMMIT, version, version_line};

#[test]
fn version_line_without_commit_is_the_crate_version() {
    assert_eq!(version_line("0.1.0", ""), "0.1.0");
    assert_eq!(version_line("0.1.0", "  \n"), "0.1.0");
}

#[test]
fn version_line_with_commit_appends_it_in_parentheses() {
    assert_eq!(
        version_line("0.1.0", "1a2b3c4d5e6f"),
        "0.1.0 (1a2b3c4d5e6f)"
    );
    assert_eq!(version_line("0.1.0", " abc123\n"), "0.1.0 (abc123)");
}

#[test]
fn version_uses_the_package_version_and_embedded_commit() {
    assert_eq!(
        version(),
        version_line(env!("CARGO_PKG_VERSION"), GIT_COMMIT)
    );
    assert!(version().starts_with(env!("CARGO_PKG_VERSION")));
}

#[test]
fn embedded_commit_is_directive_safe() {
    assert!(
        GIT_COMMIT
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')),
        "{GIT_COMMIT:?}"
    );
}

#[test]
fn cli_command_has_a_version_flag() {
    let err = crate::cli_command()
        .try_get_matches_from(["scv-call", "--version"])
        .unwrap_err();
    assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
    assert!(err.to_string().contains(version()));
}
