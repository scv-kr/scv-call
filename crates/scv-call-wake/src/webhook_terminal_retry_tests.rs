use super::*;

#[tokio::test]
async fn terminal_callback_configuration_rejection_is_not_retried() {
    let dir = temp_dir("terminal-callback-config");
    let workspace = workspace(&dir);
    let store = Arc::new(FileStore::open(&dir).unwrap());
    store
        .register_assistant("terminal-callback", WakeMode::McpEvents)
        .unwrap();
    let url = mock_url("terminal-callback");
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&attempts);
    webhook::install_responder(&url, move |request| {
        let calls = Arc::clone(&calls);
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
            calls.fetch_add(1, Ordering::SeqCst);
            Err(anyhow::anyhow!("callback configuration rejected"))
        })
    });
    subscribe(&store, "terminal-callback", &url, &secret(8), None)
        .await
        .unwrap();
    let task = create_task(
        &store,
        &workspace,
        "terminal-callback",
        TaskState::WakeRequested,
    );
    let (outcome, report) = mcp_events::dispatch_reported(&store, &task).await.unwrap();
    assert!(matches!(outcome, WakeOutcome::Failed { .. }));
    let report = report.unwrap();
    assert_eq!(report.error, Some("destination_rejected"));
    assert_eq!(report.attempts, 1);
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    std::fs::remove_dir_all(dir).unwrap();
}
