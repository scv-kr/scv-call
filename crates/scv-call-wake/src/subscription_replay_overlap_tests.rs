use super::*;

#[tokio::test]
async fn new_subscription_replay_and_live_dispatch_share_one_delivery() {
    let dir = temp_dir("subscription-replay-overlap");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    let assistant = "replay-overlap";
    store
        .register_assistant(assistant, WakeMode::McpEvents)
        .unwrap();
    let task = create_task(&store, &workspace, assistant, TaskState::WakeRequested);
    let (old_event, _) = mcp_events::queue_event_for_test(&store, &task)
        .await
        .unwrap();
    let url = mock_url(assistant);
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let sends = Arc::new(AtomicUsize::new(0));
    let notify = Arc::clone(&entered);
    let gate = Arc::clone(&release);
    let count = Arc::clone(&sends);
    webhook::install_responder(&url, move |request| {
        let notify = Arc::clone(&notify);
        let gate = Arc::clone(&gate);
        let count = Arc::clone(&count);
        let old_event = old_event.clone();
        Box::pin(async move {
            let body: Value = serde_json::from_str(&request.body).unwrap();
            if body["type"] == "verification" {
                return Ok(SendResponse {
                    status: 200,
                    body: json!({"challenge": body["challenge"]})
                        .to_string()
                        .into_bytes(),
                    body_too_large: false,
                });
            }
            count.fetch_add(1, Ordering::SeqCst);
            if body["eventId"] == old_event {
                notify.notify_one();
                gate.notified().await;
            }
            Ok(SendResponse {
                status: 200,
                body: Vec::new(),
                body_too_large: false,
            })
        })
    });

    tokio::time::timeout(Duration::from_secs(5), async {
        subscribe(&store, assistant, &url, &secret(8), None)
            .await
            .unwrap();
        entered.notified().await;
        let outcome = mcp_events::dispatch(&store, &task).await.unwrap();
        release.notify_one();
        assert_eq!(
            sends.load(Ordering::SeqCst),
            1,
            "one target must not receive both events"
        );
        assert!(matches!(outcome, WakeOutcome::Pending { .. }));
        while store.get(&task.id).unwrap().state != TaskState::WakeDelivered {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("subscription replay completed");
    std::fs::remove_dir_all(dir).unwrap();
}
