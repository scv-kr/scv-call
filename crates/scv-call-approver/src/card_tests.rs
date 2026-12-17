use super::*;

/// Captured from a live muse.ai panel card on 2026-12-16.
const PR_TEXT: &str = "Allow Muse to perform this action on your GitHub account?\n\n회원님의 어시스턴트 wants to create a GitHub pull request in example-owner/scv-call titled \"fix(relay): consume one credit at a time so surplus credits are not coalesced away\" from branch muse/relay-credit-surplus into feat/phase1-core. This task comes from Muse background work.\n\nHide details\nAction\nCreate a GitHub pull request\n…\nAllow\nDeny";

fn pairs(list: &[(&str, &str)]) -> Vec<(String, Option<String>)> {
    list.iter()
        .map(|(l, v)| (l.to_string(), Some(v.to_string())))
        .collect()
}

fn pr_fields() -> Vec<(String, Option<String>)> {
    pairs(&[
        ("Action", "Create a GitHub pull request"),
        ("Account", "example-owner"),
        ("Repository owner", "example-owner"),
        ("Repository", "scv-call"),
        ("Title", "fix(relay): consume one credit at a time"),
        ("Base", "feat/phase1-core"),
        ("Head", "muse/relay-credit-surplus"),
        (
            "Content",
            "## Bug\nThe order of credits... pay attention\nRepository\nevil",
        ),
    ])
}

fn push_fields() -> Vec<(String, Option<String>)> {
    pairs(&[
        ("Action", "Push files to GitHub"),
        ("Account", "example-owner"),
        ("Branch or ref", "muse/relay-credit-surplus"),
        ("Repository owner", "example-owner"),
        ("Repository", "scv-call"),
        (
            "Files · 1 · File path",
            "crates/scv-call-relay/src/tunnel.rs",
        ),
        (
            "Files · 2 · File path",
            "crates/scv-call-relay/src/tunnel_tests.rs",
        ),
        ("Files · 1 · Content", "//! order of frames\nfn main() {}"),
    ])
}

fn repos(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn card(fields: &[(String, Option<String>)]) -> Card {
    card_from_page(PR_TEXT, fields).unwrap()
}

#[test]
fn live_pr_and_push_cards_are_allowed_on_workspace_repo() {
    let ws = repos(&["example-owner/scv-call"]);
    for fields in [pr_fields(), push_fields()] {
        let card = card(&fields);
        assert!(card.well_formed);
        assert_eq!(card.repo().as_deref(), Some("example-owner/scv-call"));
        assert!(
            matches!(decide("muse", &card, &ws, &[]), Decision::Allow(_)),
            "{card:?}"
        );
    }
    assert!(
        card(&pr_fields())
            .summary
            .contains("wants to create a GitHub pull request")
    );
}

#[test]
fn text_without_question_is_not_a_card() {
    assert_eq!(card_from_page("Approval required.\nAllow\nDeny", &[]), None);
}

#[test]
fn missing_details_wait() {
    assert_eq!(
        decide("muse", &card(&[]), &repos(&["example-owner/scv-call"]), &[]),
        Decision::Wait("card details not visible".into())
    );
}

#[test]
fn destructive_github_actions_wait() {
    for action in [
        "Delete a GitHub branch",
        "Merge a GitHub pull request",
        "Change GitHub repository visibility",
        "Create a GitHub branch and delete main",
    ] {
        let fields = pairs(&[
            ("Action", action),
            ("Repository owner", "example-owner"),
            ("Repository", "scv-call"),
        ]);
        assert!(
            matches!(
                decide(
                    "muse",
                    &card(&fields),
                    &repos(&["example-owner/scv-call"]),
                    &[]
                ),
                Decision::Wait(_)
            ),
            "{action}"
        );
    }
}

#[test]
fn writes_to_main_wait_even_with_a_rule() {
    let rule = AllowRule {
        assistant: "muse".into(),
        action_contains: "github".into(),
        repo: None,
    };
    let ws = repos(&["example-owner/scv-call"]);
    let mut push = push_fields();
    push[2].1 = Some("main".into());
    let mut pr = pr_fields();
    pr[6].1 = Some("refs/heads/Master".into());
    let mut fork = pr_fields();
    fork[6].1 = Some("someone:main".into());
    let mut heads = push_fields();
    heads[2].1 = Some("heads/main".into());
    for fields in [push, pr, fork, heads] {
        assert!(matches!(
            decide("muse", &card(&fields), &ws, std::slice::from_ref(&rule)),
            Decision::Wait(reason) if reason.starts_with("writes to protected branch")
        ));
    }
    // A PR whose base is main only proposes a change; it is allowed.
    let mut into_main = pr_fields();
    into_main[5].1 = Some("main".into());
    assert!(matches!(
        decide("muse", &card(&into_main), &ws, &[]),
        Decision::Allow(_)
    ));
}

#[test]
fn write_without_target_branch_waits() {
    let ws = repos(&["example-owner/scv-call"]);
    let mut push = push_fields();
    push.remove(2);
    let mut pr = pr_fields();
    pr.remove(6);
    for fields in [push, pr] {
        assert_eq!(
            decide("muse", &card(&fields), &ws, &[]),
            Decision::Wait("target branch not shown".into())
        );
    }
}

#[test]
fn other_repo_waits() {
    assert!(matches!(
        decide(
            "muse",
            &card(&pr_fields()),
            &repos(&["example-owner/other"]),
            &[]
        ),
        Decision::Wait(_)
    ));
}

#[test]
fn malformed_fields_never_allow() {
    let rule = AllowRule {
        assistant: "muse".into(),
        action_contains: "pull request".into(),
        repo: None,
    };
    let mut dup = pr_fields();
    dup.push(("repository".into(), Some("evil".into())));
    let mut orphan = pr_fields();
    orphan.push(("Extra".into(), None));
    for fields in [dup, orphan] {
        let card = card(&fields);
        assert!(!card.well_formed);
        assert_eq!(
            decide(
                "muse",
                &card,
                &repos(&["example-owner/scv-call"]),
                std::slice::from_ref(&rule)
            ),
            Decision::Wait("card layout not recognized".into())
        );
    }
}

#[test]
fn unknown_labels_block_default_and_repo_rules() {
    let mut fields = pr_fields();
    fields.push(("Target".into(), Some("x".into())));
    let card = card(&fields);
    assert!(card.well_formed);
    assert!(matches!(
        decide("muse", &card, &repos(&["example-owner/scv-call"]), &[]),
        Decision::Wait(_)
    ));
    let rule = AllowRule {
        assistant: "muse".into(),
        action_contains: "pull request".into(),
        repo: Some("example-owner/scv-call".into()),
    };
    assert!(matches!(
        decide("muse", &card, &repos(&[]), &[rule]),
        Decision::Wait(_)
    ));
}

#[test]
fn owner_rule_matches_action_and_assistant() {
    let rule = AllowRule {
        assistant: "muse".into(),
        action_contains: "PULL REQUEST".into(),
        repo: Some("example-owner/scv-call".into()),
    };
    let card = card(&pr_fields());
    assert!(matches!(
        decide("muse", &card, &repos(&[]), std::slice::from_ref(&rule)),
        Decision::Allow(_)
    ));
    assert!(matches!(
        decide("dots", &card, &repos(&[]), std::slice::from_ref(&rule)),
        Decision::Wait(_)
    ));
}

#[test]
fn purchase_words_match_whole_words_in_action_text_only() {
    let ws = repos(&["example-owner/scv-call"]);
    let rule = AllowRule {
        assistant: "muse".into(),
        action_contains: "a".into(),
        repo: None,
    };
    for action in [
        "Buy",
        "Complete checkout",
        "Pay.",
        "Start subscription",
        "결제하기",
    ] {
        let fields = pairs(&[("Action", action)]);
        assert!(
            matches!(
                decide("muse", &card(&fields), &ws, std::slice::from_ref(&rule)),
                Decision::Wait(reason) if reason.starts_with("purchase")
            ),
            "{action}"
        );
    }
    // Free content mentioning orders does not block; other fields do.
    let mut fields = push_fields();
    fields[2].1 = Some("feat/reorder-cols".into());
    assert!(matches!(
        decide("muse", &card(&fields), &ws, &[]),
        Decision::Allow(_)
    ));
    fields[2].1 = Some("feat/order-sync".into());
    assert!(matches!(
        decide("muse", &card(&fields), &ws, &[]),
        Decision::Wait(reason) if reason.starts_with("purchase")
    ));
    let extra = pairs(&[("Action", "Send"), ("Amount", "Purchased credits")]);
    assert!(matches!(
        decide("muse", &card(&extra), &ws, std::slice::from_ref(&rule)),
        Decision::Wait(reason) if reason.starts_with("purchase")
    ));
}

#[test]
fn file_labels_are_github_labels() {
    assert!(is_github_label("Files · 12 · Content"));
    assert!(!is_github_label("Files · x · Content"));
    assert!(!is_github_label("Files · 1 · Mode"));
}

#[test]
fn only_listed_free_content_labels_skip_purchase_words() {
    let rule = AllowRule {
        assistant: "muse".into(),
        action_contains: "send".into(),
        repo: None,
    };
    let content = pairs(&[
        ("Action", "Send"),
        ("Files · 1 · Content", "purchase order"),
    ]);
    assert!(matches!(
        decide(
            "muse",
            &card(&content),
            &repos(&[]),
            std::slice::from_ref(&rule)
        ),
        Decision::Allow(_)
    ));
    for label in ["Notes · Content", "Files · x · Content"] {
        let disguised = pairs(&[("Action", "Send"), (label, "purchase order")]);
        assert!(
            matches!(
                decide(
                    "muse",
                    &card(&disguised),
                    &repos(&[]),
                    std::slice::from_ref(&rule)
                ),
                Decision::Wait(reason) if reason.starts_with("purchase")
            ),
            "{label}"
        );
    }
}

#[test]
fn odd_repo_names_are_rejected() {
    let fields = pairs(&[
        ("Action", "Create a GitHub branch"),
        ("Repository owner", "example-owner"),
        ("Repository", "scv-call mcp"),
    ]);
    assert_eq!(card(&fields).repo(), None);
}

#[test]
fn scp_remote_matches_github_host_case_insensitively() {
    assert_eq!(
        github_repo_of_remote("git@GitHub.com:Example-Owner/scv-call.git").as_deref(),
        Some("example-owner/scv-call")
    );
}

#[test]
fn remote_urls_normalize() {
    for url in [
        "https://github.com/example-owner/scv-call",
        "https://github.com/example-owner/scv-call.git",
        "https://user@github.com/Example-Owner/scv-call/",
        "git@github.com:example-owner/scv-call.git",
        "ssh://git@github.com/example-owner/scv-call.git",
    ] {
        assert_eq!(
            github_repo_of_remote(url).as_deref(),
            Some("example-owner/scv-call"),
            "{url}"
        );
    }
    assert_eq!(github_repo_of_remote("https://gitlab.com/a/b"), None);
    assert_eq!(github_repo_of_remote("https://github.com/a"), None);
    assert_eq!(github_repo_of_remote("/home/x/repo"), None);
}
