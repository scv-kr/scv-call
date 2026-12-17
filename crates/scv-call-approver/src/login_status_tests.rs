use super::*;

#[tokio::test]
async fn login_status_distinguishes_unavailable_scan_from_signed_out() {
    let fake = fake_browser(None).await;
    let port = *fake.port.lock().unwrap();
    let (state, _) = setup(
        "https://github.com/example-owner/fixture",
        port,
        PathBuf::from("/nonexistent"),
    );
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();

    *fake.login_probe.lock().unwrap() = LoginProbe::Unavailable;
    watcher.tick().await.unwrap();
    let site = &load_status(&state).unwrap().sites["muse"];
    assert!(
        site.last_error.is_some(),
        "the unavailable scan must still be reported"
    );
    assert_eq!(
        site.logged_in, None,
        "a failed scan cannot establish sign-out"
    );

    *fake.login_probe.lock().unwrap() = LoginProbe::LoginPage;
    watcher.tick().await.unwrap();
    assert_eq!(
        load_status(&state).unwrap().sites["muse"].logged_in,
        Some(false)
    );

    *fake.login_probe.lock().unwrap() = LoginProbe::Usual;
    watcher.tick().await.unwrap();
    assert_eq!(
        load_status(&state).unwrap().sites["muse"].logged_in,
        Some(true)
    );
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 0);
}
