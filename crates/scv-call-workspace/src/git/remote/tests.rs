use super::{github_repo, redact_urls};

#[test]
fn git_output_redacts_url_credentials_even_at_the_capture_limit() {
    assert_eq!(
        redact_urls(b"From HTTPS://user:p@ss@github.com/o/r\nTo http://user@host/repo"),
        "From HTTPS://[redacted]@github.com/o/r\nTo http://[redacted]@host/repo"
    );
    assert_eq!(
        redact_urls(b"https://user:p@ss@host"),
        "https://[redacted]@host"
    );
    for partial in ["https://user:part@more", "https://token"] {
        let mut bytes = vec![b' '; super::MAX_GIT_STDERR_BYTES as usize - partial.len()];
        bytes.extend_from_slice(partial.as_bytes());
        assert_eq!(redact_urls(&bytes).trim(), "https://[redacted]@");
    }
    assert_eq!(
        redact_urls(b"https://github.com/owner/project/pull/42"),
        "https://github.com/owner/project/pull/42"
    );
}

#[test]
fn github_repo_accepts_only_a_single_trusted_github_slug() {
    for url in [
        "git@github.com:owner/project.git",
        "ssh://git@github.com/owner/project.git",
        "https://github.com/owner/project/",
        "https://user:p@ss@github.com/owner/project.git",
    ] {
        assert_eq!(github_repo(url).unwrap(), "owner/project");
    }
    for url in [
        "https://github.com@other.test/owner/project.git",
        "file:///tmp/repo.git",
        "https://github.com/owner/project/extra",
        "https://github.com/--help/project",
        "https://github.com/owner/..",
    ] {
        assert!(github_repo(url).is_err());
    }
}
