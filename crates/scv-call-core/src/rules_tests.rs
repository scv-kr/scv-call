use super::*;
use crate::rules::{EffectiveRules, MAX_RULE_TEXT_BYTES, RulesUpdate};

fn store() -> FileStore {
    let dir = std::env::temp_dir().join(format!("scv-call-rules-{}", random_hex(12)));
    FileStore::open(&dir).unwrap()
}

fn set(branch: Option<&str>, text: Option<&str>) -> RulesUpdate {
    RulesUpdate {
        branch: branch.map(|b| Some(b.to_owned())),
        text: text.map(|t| Some(t.to_owned())),
    }
}

#[test]
fn no_rules_means_none_for_every_assistant() {
    let store = store();
    assert_eq!(store.rules_for("dots").unwrap(), None);
    assert_eq!(store.rules().unwrap(), Default::default());
}

#[test]
fn assignment_rules_combine_default_and_own_branch_and_text() {
    let store = store();
    store
        .set_default_rules(Some("Run the full suite in CI only."))
        .unwrap();
    store
        .set_assistant_rules("dots", set(Some("dot"), Some("Open PRs to main.")))
        .unwrap();
    assert_eq!(
        store.rules_for("dots").unwrap(),
        Some(EffectiveRules {
            branch: Some("dot".into()),
            default: Some("Run the full suite in CI only.".into()),
            assistant: Some("Open PRs to main.".into()),
        })
    );
    // Another assistant only gets the default.
    assert_eq!(
        store.rules_for("muse").unwrap(),
        Some(EffectiveRules {
            branch: None,
            default: Some("Run the full suite in CI only.".into()),
            assistant: None,
        })
    );
}

#[test]
fn updating_one_field_keeps_the_other_and_clearing_both_drops_the_entry() {
    let store = store();
    store
        .set_assistant_rules("grok", set(Some("grokbot"), Some("text")))
        .unwrap();
    store
        .set_assistant_rules("grok", set(Some("grokbot-2"), None))
        .unwrap();
    let rules = store.rules().unwrap();
    assert_eq!(
        rules.assistants["grok"].branch.as_deref(),
        Some("grokbot-2")
    );
    assert_eq!(rules.assistants["grok"].text.as_deref(), Some("text"));

    let rules = store
        .set_assistant_rules(
            "grok",
            RulesUpdate {
                branch: Some(None),
                text: Some(None),
            },
        )
        .unwrap();
    assert!(!rules.assistants.contains_key("grok"));
    assert_eq!(store.rules_for("grok").unwrap(), None);
}

#[test]
fn default_text_can_be_cleared() {
    let store = store();
    store.set_default_rules(Some("x")).unwrap();
    store.set_default_rules(None).unwrap();
    assert_eq!(store.rules_for("dots").unwrap(), None);
}

#[test]
fn invalid_input_is_rejected_and_nothing_is_stored() {
    let store = store();
    for branch in [
        "", "-x", "a..b", "a//b", "x.lock", "a b", "a@{1}", "/x", "x/",
    ] {
        assert!(
            store
                .set_assistant_rules("dots", set(Some(branch), None))
                .is_err(),
            "{branch:?}"
        );
    }
    assert!(
        store
            .set_assistant_rules("Dots!", set(Some("dot"), None))
            .is_err()
    );
    assert!(store.set_default_rules(Some("   ")).is_err());
    let long = "a".repeat(MAX_RULE_TEXT_BYTES + 1);
    assert!(store.set_default_rules(Some(&long)).is_err());
    assert!(
        store
            .set_assistant_rules("dots", set(None, Some(&long)))
            .is_err()
    );
    assert_eq!(store.rules().unwrap(), Default::default());
}

#[test]
fn branch_validation_rejects_invalid_components_without_changing_rules() {
    let store = store();
    for branch in ["feat/my.fix", "feature./nested"] {
        store
            .set_assistant_rules("dots", set(Some(branch), Some("Keep existing guidance.")))
            .unwrap();
        let before = store.rules_for("dots").unwrap();
        assert_eq!(before.as_ref().unwrap().branch.as_deref(), Some(branch));
        for invalid in ["feat/.nested", "feat.lock/nested", "HEAD"] {
            assert!(
                store
                    .set_assistant_rules("dots", set(Some(invalid), Some("Do not store.")))
                    .is_err(),
                "{invalid}"
            );
            assert_eq!(store.rules_for("dots").unwrap(), before);
        }
    }
}

#[test]
fn rules_survive_reopening_the_store() {
    let dir = std::env::temp_dir().join(format!("scv-call-rules-{}", random_hex(12)));
    FileStore::open(&dir)
        .unwrap()
        .set_assistant_rules("duet", set(Some("duet"), None))
        .unwrap();
    let reopened = FileStore::open(&dir).unwrap();
    assert_eq!(
        reopened
            .rules_for("duet")
            .unwrap()
            .unwrap()
            .branch
            .as_deref(),
        Some("duet")
    );
}
