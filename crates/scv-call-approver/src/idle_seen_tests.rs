use super::*;
use std::fs;

#[tokio::test]
async fn idle_tick_keeps_waiting_card_reported_once() {
    let fake = fake_browser(Some(CARD)).await;
    let port = *fake.port.lock().unwrap();
    let (state, task) = setup("https://github.com/someone/else", port, PathBuf::new());
    let mut watcher = Watcher::new(&state, Arc::new(CountingLauncher::default())).unwrap();
    watcher.tick().await.unwrap();
    let before = activity(&state, &task);
    assert_eq!(before.len(), 1);
    assert!(before[0].contains("waiting for owner"));
    let scans = fake.scans.load(Ordering::SeqCst);
    let tasks = state.join("tasks");
    let saved = state.join("tasks.saved");
    fs::rename(&tasks, &saved).unwrap();
    fs::create_dir(&tasks).unwrap();
    watcher.tick().await.unwrap();
    assert_eq!(fake.scans.load(Ordering::SeqCst), scans);
    fs::remove_dir(&tasks).unwrap();
    fs::rename(saved, tasks).unwrap();
    watcher.tick().await.unwrap();
    assert!(fake.scans.load(Ordering::SeqCst) > scans);
    assert_eq!(fake.clicks.load(Ordering::SeqCst), 0);
    let after = activity(&state, &task);
    assert_eq!(after, before);
    update_config(&state, |config| {
        config.assistants.remove("muse");
        Ok(())
    })
    .unwrap();
    watcher.tick().await.unwrap();
    assert!(watcher.seen.is_empty());
    fs::remove_dir_all(state).unwrap();
}
