//! Approval card model and the default approval policy. Pure functions.
//!
//! Detail fields come from the card's `<dl><dt>label</dt><dd>value</dd>`
//! structure (read in the page), never from flattened text, so a multi-line
//! value such as file content or a PR body cannot forge a label.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// Purchase or payment words, matched as whole words (ASCII) or substrings
/// (Korean). Such a card is never approved automatically, whatever the
/// rules say.
const PURCHASE_WORDS: &[&str] = &[
    "buy",
    "purchase",
    "purchases",
    "checkout",
    "pay",
    "payment",
    "payments",
    "order",
    "orders",
    "invoice",
    "billing",
    "charge",
    "charges",
    "charged",
    "transfer",
];
/// Word prefixes that mark purchases in any inflection.
const PURCHASE_STEMS: &[&str] = &[
    "purchas", "checkout", "payment", "invoic", "subscri", "donat", "billing",
];
/// Fields holding free content the assistant wrote (file bodies, PR text).
/// They are not checked for purchase words, so a PR about orders is not
/// blocked; every other field and the card prose are.
fn is_free_content(label: &str) -> bool {
    if label == "Content" || label == "Title" {
        return true;
    }
    let parts: Vec<&str> = label.split(" · ").collect();
    matches!(parts.as_slice(), ["Files", n, "Content"] if n.parse::<u32>().is_ok())
}
const PURCHASE_WORDS_KO: &[&str] = &["결제", "구매", "주문", "송금", "지불", "구독", "충전"];
/// GitHub actions approved by default on a workspace repository. Exact
/// Action text as muse.ai shows it (captured 2026-12-16). Anything else,
/// such as deleting a branch, merging or changing visibility, waits.
const GITHUB_DEFAULT_ACTIONS: &[&str] = &[
    "Create a GitHub branch",
    "Push files to GitHub",
    "Create a GitHub pull request",
];
/// Detail labels of GitHub cards. The GitHub default and repo-scoped rules
/// trust only cards whose labels are all known.
const GITHUB_LABELS: &[&str] = &[
    "Action",
    "Account",
    "Branch or ref",
    "Repository owner",
    "Repository",
    "From branch",
    "Title",
    "Base",
    "Head",
    "Content",
];
const MAX_TEXT: usize = 300;
/// Branches the default never writes to (owner, 2026-12-16: "main만 아니면
/// 해도 된다"). A push to them, or a branch or PR head named like them,
/// waits for the owner.
const PROTECTED_BRANCHES: &[&str] = &["main", "master"];
/// The field that names the branch each default action writes to. The
/// field must be present; a card without it waits.
const WRITE_BRANCH_FIELD: &[(&str, &str)] = &[
    ("Create a GitHub branch", "Branch or ref"),
    ("Push files to GitHub", "Branch or ref"),
    ("Create a GitHub pull request", "Head"),
];

/// Branch name without `refs/heads/`, `heads/` or an `owner:` prefix.
fn branch_name(value: &str) -> &str {
    let value = value.trim();
    let value = value.rsplit_once(':').map_or(value, |(_, b)| b);
    let value = value.strip_prefix("refs/heads/").unwrap_or(value);
    value.strip_prefix("heads/").unwrap_or(value)
}

fn is_protected(value: &str) -> bool {
    let branch = branch_name(value);
    PROTECTED_BRANCHES
        .iter()
        .any(|p| p.eq_ignore_ascii_case(branch))
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Card {
    /// The question line, for example "Allow Muse to perform this action on
    /// your GitHub account?".
    pub title: String,
    /// The first prose line under the title.
    pub summary: String,
    /// `dt`/`dd` pairs in page order. Values may span lines.
    pub fields: Vec<(String, String)>,
    /// Every `dt` had a following `dd` and no label repeats (ignoring case).
    pub well_formed: bool,
}

fn is_github_label(label: &str) -> bool {
    if GITHUB_LABELS.contains(&label) {
        return true;
    }
    // "Files · 2 · File path", "Files · 2 · Content"
    let parts: Vec<&str> = label.split(" · ").collect();
    matches!(parts.as_slice(), ["Files", n, "File path" | "Content"] if n.parse::<u32>().is_ok())
}

impl Card {
    pub fn field(&self, label: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(name, _)| name == label)
            .map(|(_, value)| value.as_str())
    }

    pub fn action(&self) -> Option<&str> {
        self.field("Action")
    }

    /// `owner/repo`, lowercased, from "Repository owner" + "Repository" or
    /// a "Repository" value that already holds both.
    pub fn repo(&self) -> Option<String> {
        let repo = self.field("Repository")?.trim();
        let full = match self.field("Repository owner") {
            Some(owner) if !repo.contains('/') => format!("{}/{}", owner.trim(), repo),
            _ => repo.to_string(),
        };
        let full = full.to_ascii_lowercase();
        let ok = full.split('/').count() == 2
            && full.split('/').all(|p| {
                !p.is_empty()
                    && p.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            });
        ok.then_some(full)
    }

    fn has_github_labels_only(&self) -> bool {
        self.fields.iter().all(|(label, _)| is_github_label(label))
    }

    /// The purchase check covers what describes the action, not free
    /// content such as file bodies or PR descriptions.
    fn purchase_word(&self) -> Option<&'static str> {
        let mut text = format!("{}\n{}", self.title, self.summary);
        for (label, value) in &self.fields {
            text.push('\n');
            text.push_str(label);
            if !is_free_content(label) {
                text.push('\n');
                text.push_str(value);
            }
        }
        let text = text.to_lowercase();
        if let Some(word) = PURCHASE_WORDS_KO.iter().find(|w| text.contains(*w)) {
            return Some(word);
        }
        text.split(|c: char| !c.is_ascii_alphanumeric())
            .find_map(|token| {
                PURCHASE_WORDS
                    .iter()
                    .find(|w| **w == token)
                    .or_else(|| PURCHASE_STEMS.iter().find(|stem| token.starts_with(*stem)))
                    .copied()
            })
    }
}

fn clip(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() <= MAX_TEXT {
        return text.to_string();
    }
    let mut out: String = text.chars().take(MAX_TEXT).collect();
    out.push('…');
    out
}

fn is_title(line: &str) -> bool {
    (line.starts_with("Allow ") && line.ends_with('?')) || line.ends_with("허용하시겠어요?")
}

/// Build a card from its `innerText` (title and summary) and its `dt`/`dd`
/// pairs (`None` value: a `dt` without a following `dd`). Returns `None`
/// when the text has no approval question.
pub fn card_from_page(text: &str, fields: &[(String, Option<String>)]) -> Option<Card> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let title_at = lines.iter().position(|line| is_title(line))?;
    let mut card = Card {
        title: clip(lines[title_at]),
        summary: lines.get(title_at + 1).map(|s| clip(s)).unwrap_or_default(),
        ..Card::default()
    };
    let mut seen = BTreeSet::new();
    let mut well_formed = true;
    for (label, value) in fields {
        let label = label.trim();
        well_formed &= value.is_some() && !label.is_empty() && seen.insert(label.to_lowercase());
        // Values stay whole for matching; only display text is clipped.
        card.fields
            .push((label.to_string(), value.clone().unwrap_or_default()));
    }
    card.well_formed = well_formed;
    Some(card)
}

/// Owner-added approval rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowRule {
    pub assistant: String,
    /// Case-insensitive substring of the card's Action.
    pub action_contains: String,
    /// When set, the card's repository must equal it (`owner/repo`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow(String),
    Wait(String),
}

/// Default policy: never a purchase; listed GitHub actions on a repository
/// that is the origin of an scv-call workspace of this assistant; owner rules.
pub fn decide(
    assistant: &str,
    card: &Card,
    workspace_repos: &BTreeSet<String>,
    rules: &[AllowRule],
) -> Decision {
    if let Some(word) = card.purchase_word() {
        return Decision::Wait(format!("purchase-like card ({word})"));
    }
    let Some(action) = card.action() else {
        return Decision::Wait("card details not visible".into());
    };
    if !card.well_formed {
        return Decision::Wait("card layout not recognized".into());
    }
    let repo = card.repo();
    let github_schema = card.has_github_labels_only();
    // No rule overrides a write to main or master.
    for label in ["Branch or ref", "Head"] {
        if let Some(value) = card.field(label).filter(|v| is_protected(v)) {
            return Decision::Wait(format!("writes to protected branch {}", branch_name(value)));
        }
    }
    let write_branch = WRITE_BRANCH_FIELD
        .iter()
        .find(|(name, _)| *name == action)
        .map(|(_, label)| card.field(label).map(branch_name).unwrap_or_default());
    if write_branch == Some("") {
        return Decision::Wait("target branch not shown".into());
    }
    if github_schema
        && GITHUB_DEFAULT_ACTIONS.contains(&action)
        && let Some(repo) = &repo
        && workspace_repos.contains(repo)
    {
        return Decision::Allow(format!("{action} on workspace repo {repo}"));
    }
    for rule in rules.iter().filter(|rule| rule.assistant == assistant) {
        let action_ok = action
            .to_lowercase()
            .contains(&rule.action_contains.to_lowercase());
        let repo_ok = match &rule.repo {
            Some(want) => {
                github_schema && repo.as_deref() == Some(want.to_ascii_lowercase().as_str())
            }
            None => true,
        };
        if action_ok && repo_ok {
            return Decision::Allow(format!("owner rule \"{}\"", rule.action_contains));
        }
    }
    Decision::Wait(match repo {
        Some(repo) => format!("no rule for {} on {repo}", clip(action)),
        None => format!("no rule for {}", clip(action)),
    })
}

/// `owner/repo` (lowercase) of a github.com remote URL.
pub fn github_repo_of_remote(url: &str) -> Option<String> {
    let url = url.trim();
    let (host, path) = if let Some(rest) = url.strip_prefix("git@") {
        rest.split_once(':')?
    } else {
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .or_else(|| url.strip_prefix("ssh://"))
            .or_else(|| url.strip_prefix("git://"))?;
        let (host, path) = rest.split_once('/')?;
        let host = host.rsplit('@').next()?;
        let host = host.split(':').next()?;
        (host, path)
    };
    if !host.eq_ignore_ascii_case("github.com") {
        return None;
    }
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    if parts.next().is_some() || owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(format!("{owner}/{repo}").to_ascii_lowercase())
}

#[cfg(test)]
#[path = "card_tests.rs"]
mod tests;
