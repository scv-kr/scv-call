#[path = "idle_seen_tests.rs"]
mod idle_seen_tests;

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::get;
use scv_call_core::{NewTask, TaskKind, WakeMode};

use super::*;

const CARD: &str = "Allow Muse to perform this action on your GitHub account?\n\nsummary line\n\nHide details\nAction\nCreate a GitHub branch\nRepository owner\nexample-owner\nRepository\nscv-call\nAllow\nDeny";

fn card_fields() -> Value {
    json!([
        ["Action", "Create a GitHub branch"],
        ["Branch or ref", "muse/fix"],
        ["Repository owner", "example-owner"],
        ["Repository", "scv-call"],
    ])
}

#[derive(Default)]
struct Fake {
    card: Mutex<Option<String>>,
    clicks: AtomicUsize,
    scans: AtomicUsize,
    opens: AtomicUsize,
    /// Serve no muse.ai page at all.
    no_site_page: std::sync::atomic::AtomicBool,
    /// Fields returned with the card (`null` means none).
    fields: Mutex<Value>,
    port: Mutex<u16>,
    login_probe: Mutex<LoginProbe>,
    keep_card: std::sync::atomic::AtomicBool,
    fail_next_scan: std::sync::atomic::AtomicBool,
    omit_next_ws_url: std::sync::atomic::AtomicBool,
    page_url: Mutex<Option<String>>,
    /// Let this many click attempts report a page that did not accept them.
    click_failures: AtomicUsize,
    /// Let this many click attempts run on the page and then lose the CDP
    /// reply, so the watcher sees an `error: ...` result.
    click_response_losses: AtomicUsize,
    /// Extra copies of the same card (same text and fields, next indexes).
    /// They share one card key, like two identical cards on one page.
    dup_cards: AtomicUsize,
}

/// Remove one displayed card, modelling an approval the click consumed.
fn remove_one_card(fake: &Fake) {
    if fake.dup_cards.load(Ordering::SeqCst) > 0 {
        fake.dup_cards.fetch_sub(1, Ordering::SeqCst);
    } else {
        *fake.card.lock().unwrap() = None;
    }
}

#[derive(Clone, Copy, Default)]
enum LoginProbe {
    #[default]
    Usual,
    Unavailable,
    LoginPage,
}

#[path = "login_status_tests.rs"]
mod login_status_tests;

async fn json_list(State(fake): State<Arc<Fake>>) -> impl IntoResponse {
    let port = *fake.port.lock().unwrap();
    if fake.no_site_page.load(Ordering::SeqCst) {
        return axum::Json(json!([]));
    }
    let p1_url = fake
        .page_url
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| "https://muse.ai/thread/x".to_string());
    let mut p1 = json!({"id": "P1", "type": "page", "url": p1_url});
    if !fake.omit_next_ws_url.swap(false, Ordering::SeqCst) {
        p1["webSocketDebuggerUrl"] = json!(format!("ws://127.0.0.1:{port}/devtools/page/P1"));
    }
    let mut pages = vec![
        json!({"id": "P0", "type": "page", "url": "https://muse.ai/broken",
         "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/broken/P0")}),
        p1,
        json!({"id": "P2", "type": "page", "url": "https://example.com/",
         "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/P2")}),
    ];
    match *fake.login_probe.lock().unwrap() {
        LoginProbe::Usual => {}
        LoginProbe::Unavailable => pages.truncate(1),
        LoginProbe::LoginPage => {
            pages.remove(0);
        }
    }
    axum::Json(json!(pages))
}

async fn ws(State(fake): State<Arc<Fake>>, upgrade: WebSocketUpgrade) -> impl IntoResponse {
    upgrade.on_upgrade(move |socket| serve_ws(fake, socket))
}

async fn serve_ws(fake: Arc<Fake>, mut socket: WebSocket) {
    while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
        let request: Value = serde_json::from_str(&text).unwrap();
        let expression = request["params"]["expression"]
            .as_str()
            .unwrap()
            .to_string();
        // A response loss is routed before a page-change failure so a test
        // can script the first click attempt as lost and the next one as
        // changed.
        if expression.contains("'clicked:'")
            && fake.click_response_losses.load(Ordering::SeqCst) > 0
        {
            // The click script ran on the page, but the CDP reply was lost
            // (send/receive are separate in `cdp::evaluate`). The click
            // consumed one approval; the duplicate card is left on screen
            // so a retry would double-click.
            fake.click_response_losses.fetch_sub(1, Ordering::SeqCst);
            fake.clicks.fetch_add(1, Ordering::SeqCst);
            if !fake.keep_card.load(Ordering::SeqCst) {
                remove_one_card(&fake);
            }
            let reply =
                json!({"id": request["id"], "error": {"code": -32000, "message": "response lost"}});
            let _ = socket.send(WsMessage::Text(reply.to_string().into())).await;
            continue;
        }
        if expression.contains("'clicked:'") && fake.click_failures.load(Ordering::SeqCst) > 0 {
            // The page re-rendered under the scan, so the click did not
            // happen; the card is still displayed.
            fake.click_failures.fetch_sub(1, Ordering::SeqCst);
            fake.clicks.fetch_add(1, Ordering::SeqCst);
            let value = json!("changed");
            let reply = json!({"id": request["id"], "result": {"result": {"type": "object", "value": value}}});
            let _ = socket.send(WsMessage::Text(reply.to_string().into())).await;
            continue;
        }
        let card = fake.card.lock().unwrap().clone();
        let value = if expression.contains("'clicked:'") {
            fake.clicks.fetch_add(1, Ordering::SeqCst);
            if !fake.keep_card.load(Ordering::SeqCst) {
                remove_one_card(&fake);
            }
            json!("clicked:Allow")
        } else {
            fake.scans.fetch_add(1, Ordering::SeqCst);
            if fake.fail_next_scan.swap(false, Ordering::SeqCst) {
                json!("scan unavailable")
            } else {
                let dup = fake.dup_cards.load(Ordering::SeqCst);
                let cards: Vec<Value> = card
                    .into_iter()
                    .flat_map(|text| {
                        let fields = fake.fields.lock().unwrap().clone();
                        (0..=dup).map(move |index| {
                            json!({"index": index, "text": text, "fields": fields.clone()})
                        })
                    })
                    .collect();
                let login = matches!(*fake.login_probe.lock().unwrap(), LoginProbe::LoginPage);
                json!({"url": "https://muse.ai/thread/x", "login": login, "cards": cards})
            }
        };
        let reply =
            json!({"id": request["id"], "result": {"result": {"type": "object", "value": value}}});
        let _ = socket.send(WsMessage::Text(reply.to_string().into())).await;
    }
}

async fn fake_browser(card: Option<&str>) -> Arc<Fake> {
    let fake = Arc::new(Fake::default());
    *fake.card.lock().unwrap() = card.map(str::to_string);
    *fake.fields.lock().unwrap() = card_fields();
    let app = Router::new()
        .route("/json/list", get(json_list))
        .route(
            "/json/new",
            axum::routing::put(|State(fake): State<Arc<Fake>>| async move {
                fake.opens.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({"id": "N", "type": "page", "url": "https://muse.ai/"}))
            }),
        )
        .route("/devtools/page/{id}", get(ws))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    *fake.port.lock().unwrap() = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    fake
}

#[derive(Default)]
struct CountingLauncher {
    launches: Mutex<Vec<bool>>,
}

impl Launcher for CountingLauncher {
    fn launch(&self, _site: &SiteConfig, headless: bool) -> Result<()> {
        self.launches.lock().unwrap().push(headless);
        Ok(())
    }
}

fn temp_dir(name: &str) -> PathBuf {
    // A process-wide counter keeps parallel tests apart even when the clock
    // does not advance between two `SystemTime::now()` calls.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "scv-call-approver-{name}-{}-{:?}-{}",
        std::process::id(),
        SystemTime::now(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// State dir with assistant `muse` and one open task on a workspace whose
/// origin is `origin`.
fn setup(origin: &str, port: u16, profile: PathBuf) -> (PathBuf, String) {
    let state = temp_dir("state");
    let workspace = temp_dir("ws");
    let git = |args: &[&str]| {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&workspace)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        )
    };
    git(&["init", "-q"]);
    git(&["remote", "add", "origin", origin]);
    let store = FileStore::open(&state).unwrap();
    store
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    let task = store
        .create(NewTask {
            assistant: "muse".into(),
            kind: TaskKind::Review,
            workspace,
            instructions: "review".into(),
        })
        .unwrap();
    let mut config = Config::default();
    config.assistants.insert(
        "muse".into(),
        SiteConfig {
            site: "muse".into(),
            port,
            profile,
            url: "https://muse.ai/".into(),
        },
    );
    update_config(&state, |saved| {
        *saved = config;
        Ok(())
    })
    .unwrap();
    (state, task.id.to_string())
}

fn activity(state: &Path, task: &str) -> Vec<String> {
    scv_call_core::activity::read_activity_all(state, task, 0)
        .unwrap()
        .into_iter()
        .map(|e| e.text)
        .collect()
}

#[tokio::test]
async fn allows_workspace_repo_card_once_and_records_it() {
    let fake = fake_browser(Some(CARD)).await;
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup(
        "git@github.com:example-owner/scv-call.git",
        port,
        PathBuf::from("/nonexistent"),
    );
    let launcher = Arc::new(CountingLauncher::default());
    let mut watcher = Watcher::new(&state, launcher.clone()).unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);
    // The same card text seen again is not clicked twice.
    *fake.card.lock().unwrap() = Some(CARD.to_string());
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);
    let lines = activity(&state, &task);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0]
            .starts_with("Muse approval: Create a GitHub branch example-owner/scv-call -> allowed")
    );
    let status = load_status(&state).unwrap();
    assert_eq!(status.sites["muse"].browser, "connected");
    assert_eq!(status.sites["muse"].logged_in, Some(true));
    assert_eq!(status.recent.len(), 1);
    assert!(launcher.launches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn other_repo_card_waits_without_click() {
    let fake = fake_browser(Some(CARD)).await;
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup(
        "https://github.com/someone/else",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 0);
    let lines = activity(&state, &task);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("-> waiting for owner"), "{lines:?}");
}

#[tokio::test]
async fn a_card_whose_allow_click_did_not_happen_is_clicked_again() {
    // The page re-rendered between the scan and the click (another card was
    // approved, or the primary button appeared late), so the click script
    // answers `changed` and nothing was clicked. The card is still there and
    // still allowed, so a later pass must try it again.
    let fake = fake_browser(Some(CARD)).await;
    fake.keep_card.store(true, Ordering::SeqCst);
    fake.click_failures.store(1, Ordering::SeqCst);
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1, "one click attempt");
    let lines = activity(&state, &task);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("not clicked (changed)"), "{lines:?}");
    watcher.tick().await.unwrap();
    assert_eq!(
        fake.clicks.load(Ordering::SeqCst),
        2,
        "a failed click is attempted again instead of being treated as decided"
    );
    let lines = activity(&state, &task);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[1].contains("-> allowed"), "{lines:?}");
    // Once clicked, the card is not clicked again.
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_click_whose_response_is_lost_is_not_clicked_again() {
    // The click script ran (`target.click()` executed) but the CDP reply was
    // lost on the way back (`cdp::evaluate` sends the request and waits for
    // the reply separately). Retrying would press the same Allow button
    // twice, so an uncertain `error: ...` result is never retried even
    // though the card is still on screen.
    let fake = fake_browser(Some(CARD)).await;
    fake.keep_card.store(true, Ordering::SeqCst);
    fake.click_response_losses.store(1, Ordering::SeqCst);
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1, "one click ran");
    let lines = activity(&state, &task);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("not clicked (error:"), "{lines:?}");
    // The card is still visible, but the click may already have happened.
    watcher.tick().await.unwrap();
    assert_eq!(
        fake.clicks.load(Ordering::SeqCst),
        1,
        "an uncertain click result must not be retried"
    );
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);
    assert_eq!(activity(&state, &task).len(), 1, "{lines:?}");
}

#[tokio::test]
async fn same_content_cards_do_not_let_a_retryable_result_overwrite_uncertain() {
    // Two cards with the same content share one key (`card_key` ignores the
    // index). The first card's click runs but its CDP reply is lost
    // (uncertain, `retry: 0`); the second card's script answers `changed`
    // (retryable). Both read the previous pass, so without a same-scan merge
    // the second result overwrites the first and the next scan clicks a
    // third time.
    let fake = fake_browser(Some(CARD)).await;
    fake.dup_cards.store(1, Ordering::SeqCst);
    fake.click_response_losses.store(1, Ordering::SeqCst);
    fake.click_failures.store(1, Ordering::SeqCst);
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(
        fake.clicks.load(Ordering::SeqCst),
        2,
        "both same-content cards are attempted once"
    );
    // The uncertain result wins: the next scan must not click again while
    // the rules are stable.
    watcher.tick().await.unwrap();
    assert_eq!(
        fake.clicks.load(Ordering::SeqCst),
        2,
        "a retryable same-scan result must not overwrite the uncertain one"
    );
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 2);
    assert_eq!(activity(&state, &task).len(), 2);
}

#[tokio::test]
async fn changed_clicks_stop_after_a_bounded_number_of_attempts() {
    // Even when every attempt answers `changed`, the same stable rules only
    // get one first attempt plus 3 retries (CLICK_RETRIES in lib.rs).
    let fake = fake_browser(Some(CARD)).await;
    fake.keep_card.store(true, Ordering::SeqCst);
    fake.click_failures.store(10, Ordering::SeqCst);
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    for _ in 0..6 {
        watcher.tick().await.unwrap();
    }
    assert_eq!(
        fake.clicks.load(Ordering::SeqCst),
        4,
        "retries stay bounded while the rules are stable"
    );
    assert_eq!(
        activity(&state, &task).len(),
        1,
        "only the first failure is reported"
    );
    // A rule change re-judges the waiting card (spec 84-101), so one more
    // stable interval gets its own bounded budget.
    allow(
        &state,
        AllowRule {
            assistant: "muse".into(),
            action_contains: "github branch".into(),
            repo: Some("example-owner/scv-call".into()),
        },
    )
    .unwrap();
    for _ in 0..6 {
        watcher.tick().await.unwrap();
    }
    assert_eq!(
        fake.clicks.load(Ordering::SeqCst),
        8,
        "each stable rules interval is bounded"
    );
}

#[tokio::test]
async fn collapsed_card_is_retried_before_recording() {
    let collapsed = "Allow Muse to perform this action on your GitHub account?\nsummary\nShow details\nAllow\nDeny";
    let fake = fake_browser(Some(collapsed)).await;
    *fake.fields.lock().unwrap() = json!([]);
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    for _ in 0..COLLAPSED_RETRIES {
        watcher.tick().await.unwrap();
        assert!(activity(&state, &task).is_empty());
    }
    watcher.tick().await.unwrap();
    let lines = activity(&state, &task);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("waiting for owner"));
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn unreachable_browser_relaunches_headless_only_with_profile() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let launcher = Arc::new(CountingLauncher::default());
    let (state, _) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, launcher.clone()).unwrap();
    watcher.tick().await.unwrap();
    assert!(launcher.launches.lock().unwrap().is_empty());
    assert_eq!(
        load_status(&state).unwrap().sites["muse"].browser,
        "not_running"
    );

    let profile = temp_dir("profile");
    let (state, _) = setup("https://github.com/example-owner/scv-call", port, profile);
    let mut watcher = Watcher::new(&state, launcher.clone()).unwrap();
    watcher.tick().await.unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(*launcher.launches.lock().unwrap(), vec![true]);
}

#[tokio::test]
async fn no_relevant_task_means_no_browser_contact() {
    let fake = fake_browser(Some(CARD)).await;
    let port = *fake.port.lock().unwrap();
    let (state, _) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    // "dots" has no tasks at all, so the watcher never touches its browser.
    update_config(&state, |config| {
        let site = config.assistants.remove("muse").unwrap();
        config.assistants.insert("dots".into(), site);
        Ok(())
    })
    .unwrap();
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.scans.load(Ordering::SeqCst), 0);
}

#[test]
fn concurrent_allow_calls_keep_every_rule() {
    let state = temp_dir("concurrent-allow");
    let threads = 8;
    let barrier = std::sync::Barrier::new(threads);
    std::thread::scope(|scope| {
        for i in 0..threads {
            let state = &state;
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                allow(
                    state,
                    AllowRule {
                        assistant: "muse".into(),
                        action_contains: format!("rule {i}"),
                        repo: None,
                    },
                )
                .unwrap();
            });
        }
    });
    let config = load_config(&state).unwrap();
    assert_eq!(config.rules.len(), threads);
    for i in 0..threads {
        let expected = format!("rule {i}");
        assert!(
            config.rules.iter().any(|r| r.action_contains == expected),
            "missing {expected}"
        );
    }
}

#[tokio::test]
async fn allow_rules_validate_and_dedupe() {
    let state = temp_dir("rules");
    let rule = AllowRule {
        assistant: "muse".into(),
        action_contains: "Create a GitHub".into(),
        repo: Some("Example-Owner/Scv-call".into()),
    };
    allow(&state, rule.clone()).unwrap();
    allow(&state, rule.clone()).unwrap();
    let config = load_config(&state).unwrap();
    assert_eq!(config.rules.len(), 1);
    assert_eq!(
        config.rules[0].repo.as_deref(),
        Some("example-owner/scv-call")
    );
    assert!(
        allow(
            &state,
            AllowRule {
                action_contains: " ".into(),
                ..rule.clone()
            }
        )
        .is_err()
    );
    assert!(
        allow(
            &state,
            AllowRule {
                repo: Some("nope".into()),
                ..rule
            }
        )
        .is_err()
    );
}

#[tokio::test]
async fn login_rejects_unknown_assistant_and_foreign_url() {
    let state = temp_dir("login");
    FileStore::open(&state)
        .unwrap()
        .register_assistant("muse", WakeMode::PresenceHook)
        .unwrap();
    let launcher = CountingLauncher::default();
    let opts = |url: Option<&str>| LoginOptions {
        site: "muse".into(),
        url: url.map(str::to_string),
        port: Some(1),
        profile: None,
    };
    assert!(
        login(&state, "nobody", opts(None), &launcher)
            .await
            .is_err()
    );
    assert!(
        login(
            &state,
            "muse",
            opts(Some("https://evil.example/")),
            &launcher
        )
        .await
        .is_err()
    );
    let value = login(&state, "muse", opts(None), &launcher).await.unwrap();
    assert_eq!(value["launched"], json!(true));
    assert_eq!(*launcher.launches.lock().unwrap(), vec![false]);
    assert_eq!(load_config(&state).unwrap().assistants["muse"].port, 1);
    FileStore::open(&state)
        .unwrap()
        .register_assistant("dots", WakeMode::McpEvents)
        .unwrap();
    let err = login(&state, "dots", opts(None), &launcher)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already used"), "{err}");
}

#[tokio::test]
async fn waiting_card_is_rejudged_after_a_rule_change() {
    let fake = fake_browser(Some(CARD)).await;
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup(
        "https://github.com/someone/else",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    watcher.tick().await.unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 0);
    assert_eq!(activity(&state, &task).len(), 1);
    allow(
        &state,
        AllowRule {
            assistant: "muse".into(),
            action_contains: "github branch".into(),
            repo: Some("example-owner/scv-call".into()),
        },
    )
    .unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);
    let lines = activity(&state, &task);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[1].contains("-> allowed (owner rule"));
}

#[tokio::test]
async fn a_broken_tab_does_not_hide_other_tabs() {
    // P0 is a muse.ai page whose debugger endpoint is not a websocket.
    let fake = fake_browser(Some(CARD)).await;
    let port = *fake.port.lock().unwrap();
    let (state, _) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);
    let site = &load_status(&state).unwrap().sites["muse"];
    assert!(site.last_error.as_deref().unwrap().contains("page P0"));
}

#[test]
fn debugger_url_must_be_loopback_without_credentials() {
    for allowed in [
        "ws://127.0.0.1:9222/devtools/page/P1",
        "ws://localhost:9333/devtools/page/P1",
    ] {
        assert!(cdp::loopback_debugger_url(allowed), "{allowed}");
    }
    for refused in [
        "ws://127.0.0.1:9222@example.com/devtools/page/P1",
        "ws://localhost:1@example.com/devtools/page/P1",
        "wss://127.0.0.1:9222/devtools/page/P1",
        "ws://127.0.0.2:9222/devtools/page/P1",
        "ws://[::1]:9222/devtools/page/P1",
        "http://127.0.0.1:9222/devtools/page/P1",
    ] {
        assert!(!cdp::loopback_debugger_url(refused), "{refused}");
    }
}

#[tokio::test]
async fn a_transient_scan_failure_does_not_forget_seen_cards() {
    let fake = fake_browser(Some(CARD)).await;
    fake.keep_card.store(true, Ordering::SeqCst);
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);

    fake.fail_next_scan.store(true, Ordering::SeqCst);
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);

    watcher.tick().await.unwrap();
    assert_eq!(
        fake.clicks.load(Ordering::SeqCst),
        1,
        "a card still on the page must not be clicked again after a failed scan"
    );
    let lines = activity(&state, &task);
    assert_eq!(lines.len(), 1, "{lines:?}");
}

#[tokio::test]
async fn list_pages_failure_keeps_seen_cards() {
    let fake = fake_browser(Some(CARD)).await;
    fake.keep_card.store(true, Ordering::SeqCst);
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);

    let set_port = |port| {
        update_config(&state, |config| {
            config.assistants.get_mut("muse").unwrap().port = port;
            Ok(())
        })
        .unwrap();
    };
    let closed = tokio::net::TcpSocket::new_v4().unwrap();
    closed.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    set_port(closed.local_addr().unwrap().port());
    watcher.tick().await.unwrap();
    assert_eq!(
        load_status(&state).unwrap().sites["muse"].browser,
        "not_running"
    );

    let scans = fake.scans.load(Ordering::SeqCst);
    set_port(port);
    watcher.tick().await.unwrap();
    assert!(fake.scans.load(Ordering::SeqCst) > scans);
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);
    let lines = activity(&state, &task);
    assert_eq!(lines.len(), 1, "{lines:?}");
}

#[tokio::test]
async fn relevant_tasks_failure_keeps_seen_cards() {
    let fake = fake_browser(Some(CARD)).await;
    fake.keep_card.store(true, Ordering::SeqCst);
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);

    let tasks_dir = state.join("tasks");
    let saved = state.join("tasks.saved");
    std::fs::rename(&tasks_dir, &saved).unwrap();
    std::fs::write(&tasks_dir, "not a directory").unwrap();
    assert!(watcher.tick().await.is_err());
    std::fs::remove_file(&tasks_dir).unwrap();
    std::fs::rename(&saved, &tasks_dir).unwrap();

    watcher.tick().await.unwrap();
    assert_eq!(
        fake.clicks.load(Ordering::SeqCst),
        1,
        "a card must not be clicked again after relevant_tasks fails"
    );
    let lines = activity(&state, &task);
    assert_eq!(lines.len(), 1, "{lines:?}");
}

#[tokio::test]
async fn missing_websocket_debugger_url_keeps_seen_cards() {
    let fake = fake_browser(Some(CARD)).await;
    fake.keep_card.store(true, Ordering::SeqCst);
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);

    let scans = fake.scans.load(Ordering::SeqCst);
    fake.omit_next_ws_url.store(true, Ordering::SeqCst);
    watcher.tick().await.unwrap();
    assert_eq!(fake.scans.load(Ordering::SeqCst), scans);

    watcher.tick().await.unwrap();
    assert!(fake.scans.load(Ordering::SeqCst) > scans);
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);
    let lines = activity(&state, &task);
    assert_eq!(lines.len(), 1, "{lines:?}");
}

#[tokio::test]
async fn transient_login_form_keeps_seen_card_on_same_page() {
    let fake = fake_browser(Some(CARD)).await;
    fake.keep_card.store(true, Ordering::SeqCst);
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);
    *fake.login_probe.lock().unwrap() = LoginProbe::LoginPage;
    watcher.tick().await.unwrap();
    assert_eq!(
        load_status(&state).unwrap().sites["muse"].logged_in,
        Some(false)
    );
    *fake.login_probe.lock().unwrap() = LoginProbe::Usual;
    watcher.tick().await.unwrap();
    assert_eq!(fake.scans.load(Ordering::SeqCst), 3);
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);
    assert_eq!(activity(&state, &task).len(), 1);
}

#[tokio::test]
async fn page_url_temporarily_filtered_out_keeps_seen_cards() {
    let fake = fake_browser(Some(CARD)).await;
    fake.keep_card.store(true, Ordering::SeqCst);
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);

    *fake.page_url.lock().unwrap() = Some("chrome-error://chromewebdata/".into());
    watcher.tick().await.unwrap();
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 1);

    *fake.page_url.lock().unwrap() = None;
    watcher.tick().await.unwrap();
    assert_eq!(
        fake.clicks.load(Ordering::SeqCst),
        1,
        "a card must not be clicked again after its page URL was temporarily filtered out"
    );
    let lines = activity(&state, &task);
    assert_eq!(lines.len(), 1, "{lines:?}");
}

#[tokio::test]
async fn missing_site_page_is_opened_at_most_once_a_minute() {
    let fake = fake_browser(None).await;
    fake.no_site_page.store(true, Ordering::SeqCst);
    let port = *fake.port.lock().unwrap();
    let (state, _) = setup(
        "https://github.com/example-owner/scv-call",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    for _ in 0..3 {
        watcher.tick().await.unwrap();
    }
    assert_eq!(fake.opens.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn corrupt_status_starts_over() {
    let state = temp_dir("corrupt");
    std::fs::create_dir_all(state.join("approver")).unwrap();
    std::fs::write(state.join("approver/status.json"), b"{not json").unwrap();
    assert!(load_status(&state).unwrap().recent.is_empty());
    std::fs::write(state.join("approver/config.json"), b"{not json").unwrap();
    assert!(load_config(&state).is_err());
}
