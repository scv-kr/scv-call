use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn body_can_finish_after_the_response_head_deadline() {
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = target.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = target.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.unwrap());
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
    });
    let head_deadline = Duration::from_millis(400);
    FLIGHT_TIMEOUT_OVERRIDE.with(|cell| cell.set(Some(head_deadline)));
    let (out, mut input) = tokio::sync::mpsc::channel(4);
    let control = Arc::new(FlightControl::new());
    let flight = run_flight(
        "stream".to_owned(),
        RequestFrame {
            id: "stream".to_owned(),
            method: "GET".to_owned(),
            path: "/mcp".to_owned(),
            query: String::new(),
            headers: BTreeMap::new(),
            body: String::new(),
        },
        reqwest::Client::new(),
        format!("http://{addr}"),
        out,
        Arc::clone(&control),
        Arc::new(Mutex::new(HashMap::new())),
    );
    let receive = async {
        async fn next(input: &mut tokio::sync::mpsc::Receiver<Message>) -> Frame {
            let Message::Text(frame) = input.recv().await.expect("flight frame") else {
                panic!("expected a text frame");
            };
            serde_json::from_str(&frame).expect("valid flight frame")
        }

        assert!(matches!(next(&mut input).await, Frame::Head(_)));
        assert!(matches!(next(&mut input).await, Frame::Chunk(_)));
        tokio::time::sleep(head_deadline + Duration::from_millis(150)).await;
        control.credit.send_modify(|credit| *credit += 1);
        assert_eq!(
            next(&mut input).await,
            Frame::End(EndFrame {
                id: "stream".into()
            })
        );
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(flight, receive);
    })
    .await
    .expect("flight and receiver completed");
    server.await.unwrap();
}

#[tokio::test]
async fn stalled_body_releases_the_flight_after_an_idle_deadline() {
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = target.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = target.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.unwrap());
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n")
            .await
            .unwrap();
        // Keep the socket open after the head, with no body bytes.
        let _ = stream.read_u8().await;
    });
    FLIGHT_TIMEOUT_OVERRIDE.with(|cell| cell.set(Some(Duration::from_millis(400))));
    let (out, mut input) = tokio::sync::mpsc::channel(4);
    let control = Arc::new(FlightControl::new());
    let flight = run_flight(
        "idle".to_owned(),
        RequestFrame {
            id: "idle".to_owned(),
            method: "GET".to_owned(),
            path: "/mcp".to_owned(),
            query: String::new(),
            headers: BTreeMap::new(),
            body: String::new(),
        },
        reqwest::Client::new(),
        format!("http://{addr}"),
        out,
        control,
        Arc::new(Mutex::new(HashMap::new())),
    );
    let receive = async {
        let Some(Message::Text(head)) = input.recv().await else {
            panic!("expected a head frame");
        };
        assert!(matches!(
            serde_json::from_str::<Frame>(&head).unwrap(),
            Frame::Head(_)
        ));
        let Some(Message::Text(error)) = input.recv().await else {
            panic!("expected an idle timeout error frame");
        };
        assert_eq!(
            serde_json::from_str::<Frame>(&error).unwrap(),
            Frame::Error(ErrorFrame { id: "idle".into() })
        );
        assert!(
            input.recv().await.is_none(),
            "the timed-out flight must finish"
        );
    };
    let result = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(flight, receive);
    })
    .await;
    server.abort();
    result.expect("a stalled body must release the flight");
}
