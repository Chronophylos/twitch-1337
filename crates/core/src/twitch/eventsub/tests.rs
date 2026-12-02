use std::sync::Arc;

use serde_json::Value;
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};
use tokio_tungstenite::accept_async;
use twitch_irc::login::StaticLoginCredentials;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, header, method, path},
};

use super::*;

const STEP: Duration = Duration::from_secs(5);

type ServerSocket = WebSocketStream<TcpStream>;
type Client = Arc<EventSubClient<StaticLoginCredentials>>;

fn fast_timing() -> Timing {
    Timing {
        initial_backoff: Duration::from_millis(20),
        max_backoff: Duration::from_millis(100),
        refused_backoff: Duration::from_millis(50),
        keepalive_grace: Duration::from_millis(100),
        welcome_timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(5),
    }
}

struct FakeTwitch {
    listener: TcpListener,
    url: String,
}

impl FakeTwitch {
    async fn bind() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("ws://{}/ws", listener.local_addr().expect("addr"));
        Self { listener, url }
    }

    async fn accept(&self) -> ServerSocket {
        let (tcp, _) = timeout(STEP, self.listener.accept())
            .await
            .expect("client connects")
            .expect("accept");
        accept_async(tcp).await.expect("handshake")
    }
}

fn envelope(
    message_id: &str,
    message_type: &str,
    subscription_type: Option<&str>,
    payload: Value,
) -> Message {
    Message::Text(
        json!({
            "metadata": {
                "message_id": message_id,
                "message_type": message_type,
                "message_timestamp": "2026-11-28T12:00:00Z",
                "subscription_type": subscription_type,
                "subscription_version": subscription_type.map(|_| "1"),
            },
            "payload": payload,
        })
        .to_string()
        .into(),
    )
}

fn welcome(session_id: &str, keepalive_secs: u64) -> Message {
    envelope(
        &format!("welcome-{session_id}"),
        "session_welcome",
        None,
        json!({"session": {
            "id": session_id, "status": "connected",
            "keepalive_timeout_seconds": keepalive_secs, "reconnect_url": null,
            "connected_at": "2026-11-28T12:00:00Z",
        }}),
    )
}

fn whisper(message_id: &str, text: &str) -> Message {
    envelope(
        message_id,
        "notification",
        Some(WHISPER_SUBSCRIPTION),
        json!({
            "subscription": {"type": WHISPER_SUBSCRIPTION, "version": "1"},
            "event": {
                "from_user_id": "7", "from_user_login": "sender", "from_user_name": "Sender",
                "to_user_id": "42", "to_user_login": "bot", "to_user_name": "Bot",
                "whisper_id": format!("w-{message_id}"), "whisper": {"text": text},
            },
        }),
    )
}

fn reconnect(url: &str) -> Message {
    envelope(
        "reconnect",
        "session_reconnect",
        None,
        json!({"session": {
            "id": "s1", "status": "reconnecting", "keepalive_timeout_seconds": null,
            "reconnect_url": url, "connected_at": "2026-11-28T12:00:00Z",
        }}),
    )
}

/// Helix mock accepting any whisper subscription with the bot's credentials.
async fn helix(status: u16) -> MockServer {
    let server = MockServer::start().await;
    subscription_mock(status).mount(&server).await;
    server
}

fn subscription_mock(status: u16) -> Mock {
    Mock::given(method("POST"))
        .and(path("/helix/eventsub/subscriptions"))
        .and(header("Client-Id", "client"))
        .and(header("Authorization", "Bearer token"))
        .and(body_partial_json(json!({
            "type": WHISPER_SUBSCRIPTION,
            "version": "1",
            "condition": {"user_id": "42"},
            "transport": {"method": "websocket"},
        })))
        .respond_with(ResponseTemplate::new(status))
}

async fn subscribe_count(helix: &MockServer) -> usize {
    helix
        .received_requests()
        .await
        .map_or(0, |requests| requests.len())
}

fn client(fake: &FakeTwitch, helix: &MockServer) -> Client {
    client_with(fake, helix, fast_timing())
}

fn client_with(fake: &FakeTwitch, helix: &MockServer, timing: Timing) -> Client {
    crate::install_crypto_provider();
    let credentials = StaticLoginCredentials::new("bot".into(), Some("token".into()));
    Arc::new(
        EventSubClient::new(credentials, "client".into(), "42".into())
            .expect("client")
            .with_endpoints(fake.url.clone(), helix.uri())
            .with_timing(timing),
    )
}

fn spawn(
    client: &Client,
    lifecycle: &Lifecycle,
) -> (mpsc::Receiver<InboundWhisper>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel(16);
    let client = Arc::clone(client);
    let lifecycle = lifecycle.clone();
    let handle = tokio::spawn(async move { client.run(tx, lifecycle).await });
    (rx, handle)
}

async fn recv(rx: &mut mpsc::Receiver<InboundWhisper>) -> InboundWhisper {
    timeout(STEP, rx.recv())
        .await
        .expect("whisper arrives")
        .expect("channel open")
}

async fn send(socket: &mut ServerSocket, message: Message) {
    socket.send(message).await.expect("server send");
}

async fn wait_until(mut condition: impl AsyncFnMut() -> bool) {
    timeout(STEP, async {
        while !condition().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition holds in time");
}

#[test]
fn debug_prints_no_field_values() {
    let whisper = InboundWhisper {
        from_user_id: "7".into(),
        from_login: "sender".into(),
        text: "secret".into(),
        whisper_id: "w1".into(),
    };
    let printed = format!("{whisper:?}");
    assert!(!printed.contains('7') && !printed.contains("sender"));
    assert!(!printed.contains("secret") && !printed.contains("w1"));
}

#[tokio::test]
async fn welcome_subscribes_and_forwards_deduplicated_whispers() {
    let fake = FakeTwitch::bind().await;
    let helix = helix(202).await;
    let client = client(&fake, &helix);
    let lifecycle = Lifecycle::new();
    let (mut rx, handle) = spawn(&client, &lifecycle);

    let mut socket = fake.accept().await;
    send(&mut socket, welcome("s1", 10)).await;
    send(&mut socket, whisper("m1", "first")).await;
    send(&mut socket, whisper("m1", "first")).await;
    send(&mut socket, whisper("m2", "second")).await;

    let first = recv(&mut rx).await;
    assert_eq!(first.from_user_id, "7");
    assert_eq!(first.from_login, "sender");
    assert_eq!(first.text, "first");
    assert_eq!(first.whisper_id, "w-m1");
    assert!(client.connected());
    // The redelivered m1 is dropped, so m2 comes next.
    assert_eq!(recv(&mut rx).await.text, "second");

    let requests = helix.received_requests().await.expect("recording");
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_slice(&requests[0].body).expect("json body");
    assert_eq!(body["transport"]["session_id"], "s1");

    lifecycle.request_graceful_stop();
    timeout(STEP, handle)
        .await
        .expect("stops")
        .expect("no panic");
}

#[tokio::test]
async fn keepalive_silence_reconnects_and_resubscribes() {
    let fake = FakeTwitch::bind().await;
    let helix = helix(202).await;
    let client = client(&fake, &helix);
    let lifecycle = Lifecycle::new();
    let (mut rx, handle) = spawn(&client, &lifecycle);

    let mut first = fake.accept().await;
    send(&mut first, welcome("s1", 1)).await;
    wait_until(async || client.connected()).await;

    // Silence past 1 s + grace: the client gives up on `first`.
    let mut second = fake.accept().await;
    send(&mut second, welcome("s2", 10)).await;
    send(&mut second, whisper("m1", "after")).await;
    assert_eq!(recv(&mut rx).await.text, "after");
    assert_eq!(subscribe_count(&helix).await, 2);
    drop(first);

    lifecycle.request_graceful_stop();
    timeout(STEP, handle)
        .await
        .expect("stops")
        .expect("no panic");
}

/// Silence past the keepalive but inside its grace keeps the session.
#[tokio::test]
async fn late_keepalive_within_grace_keeps_the_session() {
    let fake = FakeTwitch::bind().await;
    let helix = helix(202).await;
    let timing = Timing {
        keepalive_grace: Duration::from_secs(1),
        ..fast_timing()
    };
    let client = client_with(&fake, &helix, timing);
    let lifecycle = Lifecycle::new();
    let (mut rx, handle) = spawn(&client, &lifecycle);

    let mut socket = fake.accept().await;
    send(&mut socket, welcome("s1", 1)).await;
    wait_until(async || client.connected()).await;

    // 1.5 s: past the 1 s keepalive, inside keepalive + grace.
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    send(&mut socket, whisper("m1", "late")).await;
    assert_eq!(recv(&mut rx).await.text, "late");
    assert_eq!(subscribe_count(&helix).await, 1);

    lifecycle.request_graceful_stop();
    timeout(STEP, handle)
        .await
        .expect("stops")
        .expect("no panic");
}

#[tokio::test]
async fn session_reconnect_hands_over_without_resubscribing() {
    let fake = FakeTwitch::bind().await;
    let next = FakeTwitch::bind().await;
    let helix = helix(202).await;
    let client = client(&fake, &helix);
    let lifecycle = Lifecycle::new();
    let (mut rx, handle) = spawn(&client, &lifecycle);

    let mut old = fake.accept().await;
    send(&mut old, welcome("s1", 10)).await;
    send(&mut old, reconnect(&next.url)).await;
    let mut new = next.accept().await;
    // The old socket still delivers until the new welcome arrives.
    send(&mut old, whisper("m1", "old")).await;
    assert_eq!(recv(&mut rx).await.text, "old");

    send(&mut new, welcome("s2", 10)).await;
    // Twitch may deliver the same message on both sockets.
    send(&mut new, whisper("m1", "old")).await;
    send(&mut new, whisper("m2", "new")).await;
    assert_eq!(recv(&mut rx).await.text, "new");
    assert!(client.connected());
    assert_eq!(subscribe_count(&helix).await, 1);

    // The client dropped the old socket after the handover.
    let closed = timeout(STEP, async {
        loop {
            match old.next().await {
                None | Some(Err(_) | Ok(Message::Close(_))) => break,
                Some(Ok(_)) => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "old socket closed");

    lifecycle.request_graceful_stop();
    timeout(STEP, handle)
        .await
        .expect("stops")
        .expect("no panic");
}

#[tokio::test]
async fn cancellation_returns_promptly() {
    let fake = FakeTwitch::bind().await;
    let helix = helix(202).await;
    let client = client(&fake, &helix);
    let lifecycle = Lifecycle::new();
    let (_rx, handle) = spawn(&client, &lifecycle);

    let mut socket = fake.accept().await;
    send(&mut socket, welcome("s1", 600)).await;
    wait_until(async || client.connected()).await;

    lifecycle.request_graceful_stop();
    timeout(Duration::from_millis(500), handle)
        .await
        .expect("returns promptly")
        .expect("no panic");
    assert!(!client.connected());
}

#[tokio::test]
async fn refused_subscription_backs_off_and_retries() {
    let fake = FakeTwitch::bind().await;
    let helix = MockServer::start().await;
    subscription_mock(403)
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&helix)
        .await;
    subscription_mock(202).mount(&helix).await;
    let client = client(&fake, &helix);
    let lifecycle = Lifecycle::new();
    let (mut rx, handle) = spawn(&client, &lifecycle);

    let mut refused = fake.accept().await;
    send(&mut refused, welcome("s1", 10)).await;
    // The refused session is torn down and the whole connection retried.
    let mut retried = fake.accept().await;
    assert!(!client.connected());
    send(&mut retried, welcome("s2", 10)).await;
    send(&mut retried, whisper("m1", "hi")).await;
    assert_eq!(recv(&mut rx).await.text, "hi");
    assert!(client.connected());
    assert_eq!(subscribe_count(&helix).await, 2);
    drop(refused);

    lifecycle.request_graceful_stop();
    timeout(STEP, handle)
        .await
        .expect("stops")
        .expect("no panic");
}

#[tokio::test]
async fn closed_receiver_ends_the_run() {
    let fake = FakeTwitch::bind().await;
    let helix = helix(202).await;
    let client = client(&fake, &helix);
    let lifecycle = Lifecycle::new();
    let (rx, handle) = spawn(&client, &lifecycle);

    let mut socket = fake.accept().await;
    send(&mut socket, welcome("s1", 10)).await;
    drop(rx);
    send(&mut socket, whisper("m1", "nobody")).await;
    timeout(STEP, handle)
        .await
        .expect("returns")
        .expect("no panic");
}
