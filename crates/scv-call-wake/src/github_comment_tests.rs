use super::*;
use std::{fs, os::unix::fs::PermissionsExt};

struct Fixture {
    root: PathBuf,
    store: Arc<FileStore>,
}

impl Fixture {
    fn new(script: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "scv-call-doorbell-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let state = root.join("state");
        let store = Arc::new(FileStore::open(&state).unwrap());
        let gh = root.join("gh");
        fs::write(
            &gh,
            format!("#!/bin/sh\n[ \"$1 $2 $3 $4\" = 'auth status --hostname github.com' ] && exit 0\n{script}\n"),
        ).unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o700)).unwrap();
        let config = serde_json::from_value(serde_json::json!({
            "target": {"repo": "fixture-org/doorbell", "number": 7}, "gh": gh
        }))
        .unwrap();
        store
            .register_assistant("claude", scv_call_core::WakeMode::GithubComment)
            .unwrap();
        store.set_wake_pr("claude", config).unwrap();
        Self { root, store }
    }
    fn doorbell(&self) -> Doorbell {
        Doorbell {
            interval_ms: 80,
            debounce: Duration::from_millis(5),
        }
    }
    fn log(&self) -> String {
        fs::read_to_string(self.root.join("comments")).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn github_comment_coalesces_sends_and_keeps_payload_constant() {
    let fixture = Fixture::new(
        r#"
[ "$*" = "pr comment 7 --repo fixture-org/doorbell --body-file -" ] || exit 3
cat >> "$(dirname "$0")/comments"
"#,
    );
    let doorbell = fixture.doorbell();
    let (a, b, duplicate) = tokio::join!(
        doorbell.dispatch(&fixture.store, "claude", "private task one"),
        doorbell.dispatch(&fixture.store, "claude", "private task two"),
        doorbell.dispatch(&fixture.store, "claude", "private task one"),
    );
    let expected = WakeOutcome::Delivered { subscriptions: 1 };
    assert_eq!(a, expected);
    assert_eq!(b, expected);
    assert_eq!(duplicate, expected);
    assert_eq!(fixture.log().as_bytes(), MESSAGE);

    let lock = fixture
        .store
        .try_wake_pr_delivery("claude")
        .unwrap()
        .unwrap();
    let mut state = lock.read().unwrap();
    // Simulate a freshly persisted attempt; the next worker must respect it
    // even if the state was produced by a different process.
    let first_attempt_ms = now_ms();
    state.last_attempt_ms = Some(first_attempt_ms);
    lock.write(&state).unwrap();
    drop(lock);
    assert_eq!(
        doorbell.dispatch(&fixture.store, "claude", "third").await,
        expected
    );
    let lock = fixture
        .store
        .try_wake_pr_delivery("claude")
        .unwrap()
        .unwrap();
    assert!(
        lock.read().unwrap().last_attempt_ms.unwrap() >= first_attempt_ms + doorbell.interval_ms
    );
    assert_eq!(fixture.log().as_bytes(), [MESSAGE, MESSAGE].concat());
}

#[tokio::test]
async fn github_comment_nonzero_or_missing_gh_is_actionable() {
    let fixture = Fixture::new(r#"cat >> "$(dirname "$0")/comments"; exit 1"#);
    let doorbell = fixture.doorbell();
    let rejected = doorbell
        .dispatch(&fixture.store, "claude", "never disclose this")
        .await;
    assert!(
        matches!(rejected, WakeOutcome::Failed { reason } if reason.contains("gh pr comment failed"))
    );
    assert_eq!(
        fixture.log().as_bytes(),
        MESSAGE,
        "ambiguous errors must not post twice"
    );
    fs::remove_file(fixture.root.join("gh")).unwrap();
    let missing = doorbell.dispatch(&fixture.store, "claude", "next").await;
    assert!(
        matches!(missing, WakeOutcome::Failed { reason } if reason.contains("rerun scv-call assistant wake-pr set"))
    );
}

#[tokio::test]
async fn github_comment_non_executable_gh_is_not_an_authentication_failure() {
    let fixture = Fixture::new("exit 0");
    fs::set_permissions(fixture.root.join("gh"), fs::Permissions::from_mode(0o600)).unwrap();
    let outcome = fixture
        .doorbell()
        .dispatch(&fixture.store, "claude", "fixture")
        .await;
    let WakeOutcome::Failed { reason } = outcome else {
        panic!("expected a failure to launch gh");
    };
    assert!(!reason.contains("gh auth login"), "{reason}");
}

#[tokio::test]
async fn github_comment_retries_only_explicit_rate_limit() {
    let fixture = Fixture::new(
        r#"
log="$(dirname "$0")/comments"
if [ ! -e "$log" ]; then
  cat >> "$log"
  echo 'HTTP 429: rate limit' >&2
  exit 1
fi
cat >> "$log"
"#,
    );
    let outcome = fixture
        .doorbell()
        .dispatch(&fixture.store, "claude", "fixture")
        .await;
    assert_eq!(outcome, WakeOutcome::Delivered { subscriptions: 1 });
    assert_eq!(fixture.log().as_bytes(), [MESSAGE, MESSAGE].concat());
}

#[tokio::test]
async fn github_comment_repeated_rate_limit_reports_rate_limit() {
    let fixture = Fixture::new(
        r#"
cat >> "$(dirname "$0")/comments"
echo 'HTTP 429: rate limit' >&2
exit 1
"#,
    );
    let outcome = fixture
        .doorbell()
        .dispatch(&fixture.store, "claude", "fixture")
        .await;
    assert!(
        matches!(&outcome, WakeOutcome::Failed { reason } if reason.contains("rate limited")),
        "{outcome:?}"
    );
    assert_eq!(fixture.log().as_bytes(), [MESSAGE, MESSAGE].concat());
}

#[tokio::test]
async fn github_comment_graphql_rate_limit_is_not_reported_as_an_auth_failure() {
    // Real gh stderr for a primary or secondary limit is a 403 body naming
    // the rate limit, not "HTTP 429:". It still posted nothing, so it is an
    // explicit rejection, not the ambiguous failure the guidance describes.
    let fixture = Fixture::new(
        r#"
cat >> "$(dirname "$0")/comments"
echo 'GraphQL: API rate limit exceeded for user ID 1. (repository)' >&2
echo 'gh: API rate limit exceeded for user ID 1.' >&2
exit 1
"#,
    );
    let outcome = fixture
        .doorbell()
        .dispatch(&fixture.store, "claude", "fixture")
        .await;
    assert!(
        matches!(&outcome, WakeOutcome::Failed { reason } if reason.contains("rate limited")),
        "{outcome:?}"
    );
    assert_eq!(fixture.log().as_bytes(), [MESSAGE, MESSAGE].concat());
}

#[tokio::test]
async fn github_comment_secondary_rate_limit_is_retried_once() {
    let fixture = Fixture::new(
        r#"
log="$(dirname "$0")/comments"
if [ ! -e "$log" ]; then
  cat >> "$log"
  echo 'HTTP 403: You have exceeded a secondary rate limit. Please wait a few minutes before you try again. (https://api.github.com/graphql)' >&2
  exit 1
fi
cat >> "$log"
"#,
    );
    let outcome = fixture
        .doorbell()
        .dispatch(&fixture.store, "claude", "fixture")
        .await;
    assert_eq!(outcome, WakeOutcome::Delivered { subscriptions: 1 });
    assert_eq!(fixture.log().as_bytes(), [MESSAGE, MESSAGE].concat());
}

#[tokio::test]
async fn github_comment_rate_limit_mention_outside_an_api_error_is_not_retried() {
    // Only gh's API error line (`HTTP 4xx:` or `GraphQL:`) proves the comment
    // was refused. Other text that mentions a rate limit is ambiguous: the
    // comment may have been posted, so it must not be sent twice.
    let fixture = Fixture::new(
        r#"
cat >> "$(dirname "$0")/comments"
echo 'warning: no secondary rate limit detected' >&2
echo 'unexpected EOF' >&2
exit 1
"#,
    );
    let outcome = fixture
        .doorbell()
        .dispatch(&fixture.store, "claude", "fixture")
        .await;
    assert!(
        matches!(&outcome, WakeOutcome::Failed { .. }),
        "{outcome:?}"
    );
    assert_eq!(fixture.log().as_bytes(), MESSAGE);
}

#[tokio::test]
async fn github_comment_rewake_of_a_delivered_task_posts_again() {
    // A rewake from WakeDelivered sends again (spec 007). The persisted
    // timestamp only spaces attempts; a comment posted before this wake
    // was requested does not cover it.
    let fixture = Fixture::new(r#"cat >> "$(dirname "$0")/comments""#);
    let doorbell = Doorbell {
        interval_ms: 1000,
        debounce: Duration::from_millis(5),
    };
    let expected = WakeOutcome::Delivered { subscriptions: 1 };
    assert_eq!(
        doorbell.dispatch(&fixture.store, "claude", "task-x").await,
        expected
    );
    assert_eq!(
        doorbell.dispatch(&fixture.store, "claude", "task-x").await,
        expected
    );
    assert_eq!(fixture.log().as_bytes(), [MESSAGE, MESSAGE].concat());
}
