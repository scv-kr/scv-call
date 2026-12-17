//! Owner-set working rules that every assignment carries to the assistant:
//! one default text for all assistants plus, per assistant, a working branch
//! and a text. Stored in `rules.json` in the state directory.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    FileStore, StoreError, read_checks_unlocked, valid_assistant_id, write_checks_unlocked,
};

const RULES_FILE: &str = "rules.json";
/// Upper bound for one rule text; rules travel in every assignment reply.
pub const MAX_RULE_TEXT_BYTES: usize = 8 * 1024;
const MAX_BRANCH_LEN: usize = 100;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantRules {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl AssistantRules {
    fn is_empty(&self) -> bool {
        self.branch.is_none() && self.text.is_none()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulesConfig {
    /// Applies to every assistant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default)]
    pub assistants: BTreeMap<String, AssistantRules>,
}

/// What one assignment carries: the default text and the assistant's own
/// branch and text. `None` from [`FileStore::rules_for`] when nothing is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EffectiveRules {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assistant: Option<String>,
}

/// A change to stored rules. `Some(None)` clears a field, `None` keeps it.
#[derive(Debug, Clone, Default)]
pub struct RulesUpdate {
    pub branch: Option<Option<String>>,
    pub text: Option<Option<String>>,
}

pub fn validate_branch(branch: &str) -> Result<(), StoreError> {
    let ok = !branch.is_empty()
        && branch.len() <= MAX_BRANCH_LEN
        && branch != "HEAD"
        && !branch.starts_with('-')
        && !branch.ends_with('.')
        && !branch.contains("..")
        && branch
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
        && !branch.contains("@{")
        && branch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'));
    if ok {
        Ok(())
    } else {
        Err(StoreError::Invalid(format!(
            "invalid branch name: {branch}"
        )))
    }
}

fn validate_text(text: &str) -> Result<(), StoreError> {
    if text.trim().is_empty() {
        return Err(StoreError::Invalid("rule text is empty".into()));
    }
    if text.len() > MAX_RULE_TEXT_BYTES {
        return Err(StoreError::Invalid(format!(
            "rule text is over {MAX_RULE_TEXT_BYTES} bytes"
        )));
    }
    Ok(())
}

fn check_assistant_id(id: &str) -> Result<(), StoreError> {
    if valid_assistant_id(id) {
        Ok(())
    } else {
        Err(StoreError::Invalid(format!("invalid assistant id: {id}")))
    }
}

impl FileStore {
    pub fn rules(&self) -> Result<RulesConfig, StoreError> {
        let _guard = self.acquire_lock()?;
        read_checks_unlocked(&self.state_dir().join(RULES_FILE))
    }

    /// Set or clear the default rule text for every assistant.
    pub fn set_default_rules(&self, text: Option<&str>) -> Result<RulesConfig, StoreError> {
        if let Some(text) = text {
            validate_text(text)?;
        }
        self.update_rules(|rules| rules.default = text.map(str::to_owned))
    }

    /// Change one assistant's branch and/or text. The assistant does not have
    /// to be registered yet, so rules can be prepared before connecting.
    pub fn set_assistant_rules(
        &self,
        id: &str,
        update: RulesUpdate,
    ) -> Result<RulesConfig, StoreError> {
        check_assistant_id(id)?;
        if let Some(Some(branch)) = &update.branch {
            validate_branch(branch)?;
        }
        if let Some(Some(text)) = &update.text {
            validate_text(text)?;
        }
        self.update_rules(|rules| {
            let entry = rules.assistants.entry(id.to_owned()).or_default();
            if let Some(branch) = update.branch {
                entry.branch = branch;
            }
            if let Some(text) = update.text {
                entry.text = text;
            }
            if entry.is_empty() {
                rules.assistants.remove(id);
            }
        })
    }

    /// The rules an assignment for `id` carries, or `None` when none apply.
    pub fn rules_for(&self, id: &str) -> Result<Option<EffectiveRules>, StoreError> {
        let mut rules = self.rules()?;
        let own = rules.assistants.remove(id).unwrap_or_default();
        if rules.default.is_none() && own.is_empty() {
            return Ok(None);
        }
        Ok(Some(EffectiveRules {
            branch: own.branch,
            default: rules.default,
            assistant: own.text,
        }))
    }

    fn update_rules(
        &self,
        change: impl FnOnce(&mut RulesConfig),
    ) -> Result<RulesConfig, StoreError> {
        let _guard = self.acquire_lock()?;
        let path = self.state_dir().join(RULES_FILE);
        let mut rules: RulesConfig = read_checks_unlocked(&path)?;
        change(&mut rules);
        write_checks_unlocked(&path, &rules)?;
        Ok(rules)
    }
}
