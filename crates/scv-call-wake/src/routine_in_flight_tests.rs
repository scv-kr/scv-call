use super::*;
use std::task::Poll;

#[test]
fn a_second_waiter_for_the_same_in_flight_task_shares_the_first_send() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _env = AllowlistGuard::new("8.8.8.8");
    let (tmp, store, time, sender, logs) = setup();
    let dispatcher = dispatcher_for(&sender, &time, &logs);
    let task = make_task(&store, &tmp.path.join("workspace"), "grok");
    let gate = Arc::new(tokio::sync::Notify::new());
    *sender.gate.lock().unwrap() = Some(Arc::clone(&gate));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            let first = dispatcher.wake_task_reported(&store, &task);
            let second = async {
                while sender.requests.lock().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
                // Register the duplicate waiter while the first send is blocked.
                let mut duplicate = Box::pin(dispatcher.wake_task_reported(&store, &task));
                std::future::poll_fn(|cx| {
                    assert!(duplicate.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                // A subsequent request, if erroneously queued, won't block.
                *sender.gate.lock().unwrap() = None;
                gate.notify_one();
                duplicate.await
            };
            let (first, second) = tokio::join!(first, second);
            let (first, first_report) = first.unwrap();
            let (second, second_report) = second.unwrap();
            assert_eq!(first, WakeOutcome::Delivered { subscriptions: 1 });
            assert_eq!(first, second);
            assert_eq!(first_report.unwrap().status, second_report.unwrap().status);
            assert_eq!(sender.requests().len(), 1, "duplicate was sent again");
        })
        .await
        .expect("both waiters completed");
    });
}
