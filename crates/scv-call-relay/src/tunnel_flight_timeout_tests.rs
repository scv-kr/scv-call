//! Regression test for #51: when a flight hits its timeout while the
//! outbound queue is full, the `error` frame must still reach the relay
//! (bounded wait) instead of being dropped.

use super::*;

#[tokio::test]
async fn timed_out_flight_error_waits_for_room_in_a_full_queue() {
    // A local target that accepts connections and never answers.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind silent target");
    let addr = listener.local_addr().expect("silent target addr");
    let silent = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    FLIGHT_TIMEOUT_OVERRIDE.with(|cell| cell.set(Some(Duration::from_millis(200))));

    // Queue of one, already full when the flight times out.
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Message>(1);
    out_tx
        .try_send(Message::Text("filler".to_owned()))
        .expect("fill the queue");
    let control = Arc::new(FlightControl::new());
    let flights = Arc::new(Mutex::new(HashMap::new()));
    let request = RequestFrame {
        id: "f1".to_owned(),
        method: "GET".to_owned(),
        path: "/".to_owned(),
        query: String::new(),
        headers: BTreeMap::new(),
        body: String::new(),
    };
    let flight = run_flight(
        "f1".to_owned(),
        request,
        reqwest::Client::new(),
        format!("http://{addr}"),
        out_tx,
        control,
        flights,
    );
    let drain = async {
        // Let the flight time out while the queue is still full, then make room.
        tokio::time::sleep(Duration::from_millis(600)).await;
        let filler = out_rx.recv().await.expect("filler message");
        assert!(matches!(&filler, Message::Text(text) if text == "filler"));
        tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("the error frame arrives in time")
    };
    let ((), next) = tokio::join!(flight, drain);
    silent.abort();

    let Some(Message::Text(json)) = next else {
        panic!("timed-out flight sent no error frame: {next:?}");
    };
    let frame: Frame = serde_json::from_str(&json).expect("frame json");
    assert_eq!(
        frame,
        Frame::Error(ErrorFrame {
            id: "f1".to_owned()
        })
    );
}
