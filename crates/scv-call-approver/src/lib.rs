//! Browser approver: watches an assistant's own chat page in a Chrome
//! profile the owner logged in to, and clicks Allow on approval cards the
//! policy accepts. Muse (muse.ai) only for now.

pub mod card;
pub mod cdp;
pub mod muse;

use std::collections::{BTreeMap, BTreeSet, HashMap, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use scv_call_core::activity::{ActivityKind, record_activity, truncate_chars};
use scv_call_core::{FileStore, StoreError, Task};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use card::{AllowRule, Card, Decision, card_from_page, decide, github_repo_of_remote};

pub const DEFAULT_PORT: u16 = 9333;
pub const POLL: Duration = Duration::from_secs(4);
/// A task finished this recently still counts: assistants often do their
/// own GitHub writes right after submitting.
const RECENT: Duration = Duration::from_secs(30 * 60);
const RELAUNCH_EVERY: Duration = Duration::from_secs(60);
const GIT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RECENT: usize = 50;
const COLLAPSED_RETRIES: u8 = 3;
/// Further passes that re-attempt an allowed card whose click script
/// returned before clicking, so a transient page change cannot leave the
/// card pending forever. Results that are uncertain (CDP send/receive
/// errors, timeouts) are never retried: the click may already have run.
const CLICK_RETRIES: u8 = 3;

pub const SITES: &[&str] = &["muse"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteConfig {
    pub site: String,
    pub port: u16,
    pub profile: PathBuf,
    pub url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub assistants: BTreeMap<String, SiteConfig>,
    #[serde(default)]
    pub rules: Vec<AllowRule>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SiteStatus {
    pub browser: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logged_in: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub checked_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Handled {
    pub at: String,
    pub assistant: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    pub decision: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub sites: BTreeMap<String, SiteStatus>,
    #[serde(default)]
    pub recent: Vec<Handled>,
}

fn dir(state_dir: &Path) -> PathBuf {
    state_dir.join("approver")
}

fn read_json<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> Result<T> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("corrupt approver file {}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(err) => Err(err.into()),
    }
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let parent = path.parent().context("approver path has no parent")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = parent.join(format!(
        ".{}.{}.{nanos}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    let write_result = (|| -> Result<()> {
        file.write_all(&serde_json::to_vec_pretty(value)?)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

pub fn load_config(state_dir: &Path) -> Result<Config> {
    read_json(&dir(state_dir).join("config.json"))
}

fn save_config(state_dir: &Path, config: &Config) -> Result<()> {
    write_json(&dir(state_dir).join("config.json"), config)
}

/// Takes the exclusive advisory lock for config updates. The lock is
/// released when the returned file handle is dropped.
fn lock_config(state_dir: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = dir(state_dir);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("config.lock"))?;
    file.lock()?;
    Ok(file)
}

/// Serializes every config.json update: the load, modification and save run
/// while holding the exclusive lock on `<state>/approver/config.lock`.
fn update_config<T>(state_dir: &Path, f: impl FnOnce(&mut Config) -> Result<T>) -> Result<T> {
    let _lock = lock_config(state_dir)?;
    let mut config = load_config(state_dir)?;
    let value = f(&mut config)?;
    save_config(state_dir, &config)?;
    Ok(value)
}

/// Status is a derived report: a corrupt file starts over instead of
/// stopping the watcher. Configuration still fails closed.
pub fn load_status(state_dir: &Path) -> Result<Status> {
    Ok(read_json(&dir(state_dir).join("status.json")).unwrap_or_default())
}

fn save_status(state_dir: &Path, status: &Status) -> Result<()> {
    write_json(&dir(state_dir).join("status.json"), status)
}

fn display_name(site: &str) -> &str {
    match site {
        "muse" => "Muse",
        other => other,
    }
}

fn site_url(site: &str) -> Result<&'static str> {
    match site {
        "muse" => Ok("https://muse.ai/"),
        other => bail!(StoreError::Invalid(format!(
            "unsupported approver site: {other} (supported: muse)"
        ))),
    }
}

/// Starts the browser. Injected so tests never launch a real one.
pub trait Launcher: Send + Sync {
    fn launch(&self, site: &SiteConfig, headless: bool) -> Result<()>;
}

pub struct ChromeLauncher;

pub fn find_chrome() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("SCV_CALL_CHROME") {
        return Some(PathBuf::from(path));
    }
    let path = std::env::var_os("PATH")?;
    for name in [
        "google-chrome-stable",
        "google-chrome",
        "chromium",
        "chromium-browser",
    ] {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

impl Launcher for ChromeLauncher {
    fn launch(&self, site: &SiteConfig, headless: bool) -> Result<()> {
        use std::os::unix::process::CommandExt;
        let chrome = find_chrome().context(
            "Chrome not found: install google-chrome-stable or chromium, or set SCV_CALL_CHROME",
        )?;
        let mut command = std::process::Command::new(chrome);
        command
            .arg(format!("--user-data-dir={}", site.profile.display()))
            .arg(format!("--remote-debugging-port={}", site.port))
            .arg("--remote-debugging-address=127.0.0.1")
            .arg("--no-first-run")
            .arg("--no-default-browser-check");
        if headless {
            command.arg("--headless=new");
        }
        command
            .arg(&site.url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0);
        let mut child = command.spawn().context("failed to start Chrome")?;
        // Reap the child so an exiting Chrome never lingers as a zombie.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

pub struct LoginOptions {
    pub site: String,
    pub url: Option<String>,
    pub port: Option<u16>,
    pub profile: Option<PathBuf>,
}

/// Register `assistant` for approval watching and open its site in a
/// visible browser for the owner's one-time login.
pub async fn login(
    state_dir: &Path,
    assistant: &str,
    opts: LoginOptions,
    launcher: &dyn Launcher,
) -> Result<Value> {
    let store = FileStore::open(state_dir)?;
    if !store
        .list_assistants()?
        .iter()
        .any(|a| a.id.as_str() == assistant)
    {
        bail!(StoreError::Invalid(format!(
            "unknown assistant: {assistant}"
        )));
    }
    let default_url = site_url(&opts.site)?;
    let url = opts.url.unwrap_or_else(|| default_url.to_string());
    if !muse::is_site_url(&url) {
        bail!(StoreError::Invalid(
            "url must be an https://muse.ai page".into()
        ));
    }
    let config = load_config(state_dir)?;
    let used: BTreeSet<u16> = config
        .assistants
        .iter()
        .filter(|(id, _)| id.as_str() != assistant)
        .map(|(_, s)| s.port)
        .collect();
    let port = match opts.port {
        Some(port) if used.contains(&port) => {
            bail!(StoreError::Invalid(format!(
                "port {port} is already used by another approver assistant"
            )))
        }
        Some(port) => port,
        None => {
            // A free port: neither registered nor answering as a debugger.
            let mut found = None;
            for port in DEFAULT_PORT..DEFAULT_PORT.saturating_add(100) {
                if used.contains(&port) {
                    continue;
                }
                if config.assistants.get(assistant).map(|s| s.port) == Some(port)
                    || cdp::list_pages(port).await.is_err()
                {
                    found = Some(port);
                    break;
                }
            }
            found.context("no free debugging port in 9333..9433")?
        }
    };
    let profile = opts
        .profile
        .unwrap_or_else(|| dir(state_dir).join("profiles").join(assistant));
    let site = SiteConfig {
        site: opts.site,
        port,
        profile,
        url,
    };
    let running = cdp::list_pages(port).await.is_ok();
    if !running {
        launcher.launch(&site, false)?;
    }
    update_config(state_dir, |config| {
        let used: BTreeSet<u16> = config
            .assistants
            .iter()
            .filter(|(id, _)| id.as_str() != assistant)
            .map(|(_, s)| s.port)
            .collect();
        if used.contains(&site.port) {
            bail!(StoreError::Invalid(format!(
                "port {} is already used by another approver assistant",
                site.port
            )));
        }
        config
            .assistants
            .insert(assistant.to_string(), site.clone());
        Ok(())
    })?;
    Ok(json!({
        "assistant": assistant,
        "site": site.site,
        "port": site.port,
        "profile": site.profile,
        "url": site.url,
        "launched": !running,
        "next_step": if running {
            "A browser already listens on this port; make sure it is logged in to the site."
        } else {
            "Log in to the site in the opened browser window once; leave the window open."
        },
    }))
}

pub fn status(state_dir: &Path) -> Result<Value> {
    let config = load_config(state_dir)?;
    let status = load_status(state_dir)?;
    Ok(json!({
        "assistants": config.assistants,
        "rules": config.rules,
        "sites": status.sites,
        "recent": status.recent.iter().rev().take(10).collect::<Vec<_>>(),
    }))
}

pub fn allow(state_dir: &Path, rule: AllowRule) -> Result<Value> {
    if rule.action_contains.trim().is_empty() {
        bail!(StoreError::Invalid(
            "action_contains must not be empty".into()
        ));
    }
    if let Some(repo) = &rule.repo {
        let parts: Vec<&str> = repo.split('/').collect();
        if parts.len() != 2 || parts.iter().any(|p| p.is_empty()) {
            bail!(StoreError::Invalid("repo must be owner/repo".into()));
        }
    }
    let rule = AllowRule {
        repo: rule.repo.map(|r| r.to_ascii_lowercase()),
        ..rule
    };
    let (rule, count) = update_config(state_dir, |config| {
        if !config.rules.contains(&rule) {
            config.rules.push(rule.clone());
        }
        Ok((rule, config.rules.len()))
    })?;
    Ok(json!({"rule": rule, "rules": count}))
}

fn relevant_tasks(store: &FileStore, assistant: &str) -> Result<Vec<Task>> {
    let cutoff = scv_call_core::rfc3339_at(SystemTime::now() - RECENT);
    let mut tasks: Vec<Task> = store
        .list(Some(assistant))?
        .into_iter()
        .filter(|t| !t.state.is_terminal() || t.updated_at >= cutoff)
        .collect();
    tasks.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(tasks)
}

async fn workspace_repos(tasks: &[Task]) -> BTreeSet<String> {
    let mut repos = BTreeSet::new();
    let workspaces: BTreeSet<&PathBuf> = tasks.iter().map(|t| &t.workspace).collect();
    for workspace in workspaces {
        let output = tokio::process::Command::new("git")
            .arg("-C")
            .arg(workspace)
            .args(["remote", "get-url", "origin"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        if let Ok(Ok(output)) = tokio::time::timeout(GIT_TIMEOUT, output).await
            && let Some(repo) = github_repo_of_remote(&String::from_utf8_lossy(&output.stdout))
        {
            repos.insert(repo);
        }
    }
    repos
}

fn hash_of(value: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

#[derive(Deserialize)]
struct Scan {
    #[serde(default)]
    login: bool,
    #[serde(default)]
    cards: Vec<ScanCard>,
}

#[derive(Deserialize)]
struct ScanCard {
    index: i64,
    text: String,
    #[serde(default)]
    fields: Vec<(String, Option<String>)>,
}

/// A card is identified by page and full content, not by position, so a
/// card inserted above it does not cause a second decision.
fn card_key(assistant: &str, page: &str, card: &ScanCard) -> String {
    format!(
        "{assistant}\n{page}\n{:016x}",
        hash_of(&(&card.text, &card.fields))
    )
}

fn assistant_key_prefix(assistant: &str) -> String {
    format!("{assistant}\n")
}

fn page_key_prefix(assistant: &str, page: &str) -> String {
    format!("{assistant}\n{page}\n")
}

fn retain_seen(
    previous: &HashMap<String, Seen>,
    current: &mut HashMap<String, Seen>,
    prefix: &str,
) {
    for (key, seen) in previous {
        if key.starts_with(prefix) {
            current.insert(key.clone(), *seen);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// Details still hidden; scans used so far.
    Retry(u8),
    /// Decided. A card that waited is judged again when the rules change; a
    /// card whose Allow click script returned before clicking is attempted
    /// again `retry` more times.
    Done { waited: bool, rules: u64, retry: u8 },
}

/// True when `result` proves the click script returned before `target.click()`
/// (`muse::click_script`): `gone` (index missing), `changed` (text mismatch),
/// `no_button` (no Allow button), or `unexpected_button:<label>` (label check
/// failed). Anything else that is not `clicked:<label>` — `error: ...` from a
/// failed CDP send/receive or timeout, or an unexpected payload — may have
/// run the click already, so it must not be retried.
fn click_never_ran(result: &str) -> bool {
    matches!(result, "gone" | "changed" | "no_button") || result.starts_with("unexpected_button:")
}

/// Whether `next` should replace `existing` for the same card key within one
/// scan. Cards are keyed by page and content, not by position
/// (`card_key`), so two cards with the same content share one key while each
/// reads the previous pass decision from `pass.previous`. A terminal result
/// already stored this scan (a success, or an uncertain click that may have
/// run) must not be overwritten by a retryable one: success beats uncertain,
/// and uncertain beats retryable.
fn replace_same_scan(existing: &Seen, next: &Seen) -> bool {
    match (existing, next) {
        (
            Seen::Done {
                waited: ew,
                retry: er,
                ..
            },
            Seen::Done {
                waited: nw,
                retry: nr,
                ..
            },
        ) => {
            if *er == 0 && *nr > 0 {
                false
            } else if *er > 0 && *nr == 0 {
                true
            } else if *er == 0 && *nr == 0 {
                // Both terminal: success (`waited: false`) wins; a tie keeps
                // the first card's result.
                !nw && *ew
            } else {
                // Both retryable: same budget, keep the first card's result.
                false
            }
        }
        // Collapsed-detail retries carry no decision; a decision wins.
        (Seen::Retry(_), Seen::Done { .. }) => true,
        (Seen::Done { .. }, Seen::Retry(_)) => false,
        (Seen::Retry(_), Seen::Retry(_)) => false,
    }
}

/// One assistant's inputs for a pass.
struct Pass<'a> {
    assistant: &'a str,
    site: &'a SiteConfig,
    tasks: &'a [Task],
    rules: &'a [AllowRule],
    rules_hash: u64,
    previous: &'a HashMap<String, Seen>,
}

pub struct Watcher {
    state_dir: PathBuf,
    store: FileStore,
    launcher: Arc<dyn Launcher>,
    seen: HashMap<String, Seen>,
    last_launch: HashMap<String, Instant>,
    last_open: HashMap<String, Instant>,
}

impl Watcher {
    pub fn new(state_dir: &Path, launcher: Arc<dyn Launcher>) -> Result<Self> {
        Ok(Self {
            state_dir: state_dir.to_path_buf(),
            store: FileStore::open(state_dir)?,
            launcher,
            seen: HashMap::new(),
            last_launch: HashMap::new(),
            last_open: HashMap::new(),
        })
    }

    /// One pass over every registered assistant.
    pub async fn tick(&mut self) -> Result<()> {
        let config = load_config(&self.state_dir)?;
        if config.assistants.is_empty() {
            self.seen.clear();
            return Ok(());
        }
        let mut status = load_status(&self.state_dir)?;
        let rules_hash = hash_of(&serde_json::to_string(&config.rules)?);
        let mut current = HashMap::new();
        let mut work = Vec::new();
        for (assistant, site) in &config.assistants {
            let tasks = relevant_tasks(&self.store, assistant)?;
            if tasks.is_empty() {
                retain_seen(&self.seen, &mut current, &assistant_key_prefix(assistant));
                continue;
            }
            work.push((assistant, site, tasks));
        }
        let previous = std::mem::take(&mut self.seen);
        for (assistant, site, tasks) in work {
            let mut site_status = SiteStatus {
                checked_at: scv_call_core::now_rfc3339(),
                ..SiteStatus::default()
            };
            let pass = Pass {
                assistant,
                site,
                tasks: &tasks,
                rules: &config.rules,
                rules_hash,
                previous: &previous,
            };
            if let Err(err) = self
                .scan_site(&pass, &mut current, &mut site_status, &mut status)
                .await
            {
                site_status.last_error = Some(truncate_chars(&format!("{err:#}"), 300));
            }
            status.sites.insert(assistant.clone(), site_status);
        }
        if status.recent.len() > MAX_RECENT {
            let excess = status.recent.len() - MAX_RECENT;
            status.recent.drain(..excess);
        }
        // Keep only cards still on a page: a vanished card cannot be
        // clicked, so memory stays bounded by what is on screen.
        self.seen = current;
        save_status(&self.state_dir, &status)
    }

    async fn scan_site(
        &mut self,
        pass: &Pass<'_>,
        current: &mut HashMap<String, Seen>,
        site_status: &mut SiteStatus,
        status: &mut Status,
    ) -> Result<()> {
        let (assistant, site) = (pass.assistant, pass.site);
        let due = |map: &HashMap<String, Instant>| {
            map.get(assistant)
                .is_none_or(|at| at.elapsed() >= RELAUNCH_EVERY)
        };
        let pages = match cdp::list_pages(site.port).await {
            Ok(pages) => pages,
            Err(err) => {
                retain_seen(
                    pass.previous,
                    &mut *current,
                    &assistant_key_prefix(assistant),
                );
                if site.profile.is_dir() && due(&self.last_launch) {
                    self.last_launch
                        .insert(assistant.to_string(), Instant::now());
                    self.launcher.launch(site, true)?;
                    site_status.browser = "launched_headless".into();
                } else {
                    site_status.browser = "not_running".into();
                    site_status.last_error = Some(truncate_chars(&format!("{err:#}"), 300));
                }
                return Ok(());
            }
        };
        site_status.browser = "connected".into();
        let (site_pages, off_site_pages): (Vec<_>, Vec<_>) =
            pages.into_iter().partition(|p| muse::is_site_url(&p.url));
        for page in off_site_pages {
            retain_seen(
                pass.previous,
                &mut *current,
                &page_key_prefix(assistant, &page.id),
            );
        }
        if site_pages.is_empty() {
            if due(&self.last_open) {
                self.last_open.insert(assistant.to_string(), Instant::now());
                cdp::open_page(site.port, &site.url).await?;
            }
            return Ok(());
        }
        let repos = workspace_repos(pass.tasks).await;
        let mut logged_in = false;
        let mut all_scans_succeeded = true;
        let mut errors = Vec::new();
        for page in site_pages {
            let Some(ws) = page.ws_url.as_deref() else {
                retain_seen(
                    pass.previous,
                    &mut *current,
                    &page_key_prefix(assistant, &page.id),
                );
                all_scans_succeeded = false;
                continue;
            };
            let found: Scan = match cdp::evaluate(ws, &muse::scan_script())
                .await
                .and_then(|value| Ok(serde_json::from_value(value)?))
            {
                Ok(found) => found,
                Err(err) => {
                    // One broken tab never hides the others.
                    retain_seen(
                        pass.previous,
                        &mut *current,
                        &page_key_prefix(assistant, &page.id),
                    );
                    all_scans_succeeded = false;
                    errors.push(format!("page {}: {err:#}", page.id));
                    continue;
                }
            };
            if found.login {
                retain_seen(
                    pass.previous,
                    &mut *current,
                    &page_key_prefix(assistant, &page.id),
                );
                continue;
            }
            logged_in = true;
            for item in found.cards {
                let key = card_key(assistant, &page.id, &item);
                let before = pass.previous.get(&key).copied();
                let (tries, retry_left) = match before {
                    Some(Seen::Done {
                        waited,
                        rules,
                        retry,
                    }) if !waited || (retry == 0 && rules == pass.rules_hash) => {
                        current.insert(
                            key,
                            Seen::Done {
                                waited,
                                rules,
                                retry,
                            },
                        );
                        continue;
                    }
                    Some(Seen::Retry(tries)) => (tries, 0),
                    Some(Seen::Done { retry, .. }) => (0, retry),
                    None => (0, 0),
                };
                let Some(card) = card_from_page(&item.text, &item.fields) else {
                    current.insert(
                        key,
                        Seen::Done {
                            waited: false,
                            rules: pass.rules_hash,
                            retry: 0,
                        },
                    );
                    continue;
                };
                if card.fields.is_empty() && tries < COLLAPSED_RETRIES {
                    // Details were just expanded; judge on a later scan.
                    current.insert(key, Seen::Retry(tries + 1));
                    continue;
                }
                let rejudged = matches!(before, Some(Seen::Done { .. }));
                let (outcome, reason, waited, retry) =
                    match decide(assistant, &card, &repos, pass.rules) {
                        Decision::Allow(reason) => {
                            let clicked =
                                cdp::evaluate(ws, &muse::click_script(item.index, &item.text))
                                    .await
                                    .map(|v| v.as_str().unwrap_or_default().to_string())
                                    .unwrap_or_else(|err| format!("error: {err:#}"));
                            if clicked.starts_with("clicked:") {
                                ("allowed".to_string(), reason, false, 0)
                            } else if click_never_ran(&clicked) {
                                // The script answered before clicking, so
                                // nothing ran: try again on a later pass, a
                                // bounded number of times.
                                let retry = match retry_left {
                                    0 => CLICK_RETRIES,
                                    left => left.saturating_sub(1),
                                };
                                (format!("not clicked ({clicked})"), reason, true, retry)
                            } else {
                                // Uncertain (CDP send/receive error, timeout,
                                // unexpected payload): the click may already
                                // have run, so never retry in the same rules.
                                (format!("not clicked ({clicked})"), reason, true, 0)
                            }
                        }
                        Decision::Wait(reason) => {
                            ("waiting for owner".to_string(), reason, true, 0)
                        }
                    };
                let next = Seen::Done {
                    waited,
                    rules: pass.rules_hash,
                    retry,
                };
                // Same content shares one key, and every card in this scan
                // read the previous pass: keep the stronger result already
                // stored instead of letting a later card overwrite it.
                if current
                    .get(&key)
                    .is_none_or(|existing| replace_same_scan(existing, &next))
                {
                    current.insert(key.clone(), next);
                }
                if rejudged && waited {
                    // Still waiting after a rule change: already reported.
                    continue;
                }
                self.record(pass, &card, outcome, reason, status);
            }
        }
        // One inspected signed-in page is enough to confirm sign-in. Only
        // report sign-out when every candidate page was inspected.
        site_status.logged_in = if logged_in {
            Some(true)
        } else if all_scans_succeeded {
            Some(false)
        } else {
            None
        };
        if !errors.is_empty() {
            site_status.last_error = Some(truncate_chars(&errors.join("; "), 300));
        }
        Ok(())
    }

    fn record(
        &self,
        pass: &Pass<'_>,
        card: &Card,
        outcome: String,
        reason: String,
        status: &mut Status,
    ) {
        let action = card.action().map(|a| truncate_chars(a, 120));
        let repo = card.repo();
        let task_id = pass.tasks.first().map(|t| t.id.to_string());
        let what = match (&action, &repo) {
            (Some(action), Some(repo)) => format!("{action} {repo}"),
            (Some(action), None) => action.clone(),
            _ => card.title.clone(),
        };
        let line = truncate_chars(
            &format!(
                "{} approval: {what} -> {outcome} ({reason})",
                display_name(&pass.site.site)
            ),
            400,
        );
        if let Some(task_id) = &task_id
            && let Err(err) = record_activity(
                &self.state_dir,
                task_id,
                pass.assistant,
                ActivityKind::State,
                &line,
            )
        {
            eprintln!("scv-call approver: cannot record activity for {task_id}: {err}");
        }
        status.recent.push(Handled {
            at: scv_call_core::now_rfc3339(),
            assistant: pass.assistant.to_string(),
            task_id,
            title: card.title.clone(),
            action,
            repo,
            decision: outcome,
            reason,
        });
    }
}

/// Run the watcher forever in the resident service. A failing or panicking
/// pass is logged and the loop continues.
pub fn spawn(state_dir: PathBuf) -> Option<tokio::task::JoinHandle<()>> {
    use futures_util::FutureExt;
    let mut watcher = match Watcher::new(&state_dir, Arc::new(ChromeLauncher)) {
        Ok(watcher) => watcher,
        Err(err) => {
            eprintln!("scv-call approver: disabled: {err:#}");
            return None;
        }
    };
    Some(tokio::spawn(async move {
        loop {
            match std::panic::AssertUnwindSafe(watcher.tick())
                .catch_unwind()
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => eprintln!("scv-call approver: {err:#}"),
                Err(_) => eprintln!("scv-call approver: watcher pass panicked; continuing"),
            }
            tokio::time::sleep(POLL).await;
        }
    }))
}

#[cfg(test)]
#[path = "write_json_tests.rs"]
mod write_json_tests;

#[cfg(test)]
mod tests;
