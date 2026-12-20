use super::*;
use crate::agents::domain::{AgentSessionId, AgentSessionStatus, WorktreeState};
use crate::tasks::events::TaskDomainEvent;
use crate::*;

use futures::{SinkExt as _, StreamExt as _};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest as _};
use tower_http::compression::{predicate::Predicate as _, CompressionLayer};

const TOKEN: &str = "device-token";

fn status_event(asid: &str, seq: u64) -> AgentDomainEvent {
    AgentDomainEvent::StatusChanged {
        asid: AgentSessionId(asid.to_owned()),
        status: AgentSessionStatus::Busy,
        error: None,
        seq,
    }
}

// ---------------------------------------------------------------------------
// Frames, codec, subscriptions, registry
// ---------------------------------------------------------------------------

#[test]
fn client_frames_parse_and_anything_else_is_refused() {
    assert_eq!(
        ClientFrame::parse(r#"{"t":"subscribe","asid":"ses_1"}"#),
        Ok(ClientFrame::Subscribe("ses_1".into()))
    );
    assert_eq!(
        ClientFrame::parse(r#"{"t":"unsubscribe","asid":"ses_1","extra":1}"#),
        Ok(ClientFrame::Unsubscribe("ses_1".into()))
    );
    assert_eq!(
        ClientFrame::parse(r#"{"t":"subscribe_all"}"#),
        Ok(ClientFrame::SubscribeAll)
    );
    assert_eq!(
        ClientFrame::parse(r#"{"t":"subscribe_tasks"}"#),
        Ok(ClientFrame::SubscribeTasks)
    );
    assert_eq!(ClientFrame::parse(r#"{"t":"ping"}"#), Ok(ClientFrame::Ping));

    assert_eq!(
        ClientFrame::parse(r#"{"t":"request","path":"/api"}"#),
        Err(FrameError::UnknownType)
    );
    assert_eq!(
        ClientFrame::parse("not json"),
        Err(FrameError::InvalidFrame)
    );
    assert_eq!(
        ClientFrame::parse(r#"{"asid":"x"}"#),
        Err(FrameError::InvalidFrame)
    );
    assert_eq!(
        ClientFrame::parse(r#"{"t":"subscribe"}"#),
        Err(FrameError::InvalidFrame)
    );
    assert_eq!(
        ClientFrame::parse(r#"{"t":"subscribe","asid":""}"#),
        Err(FrameError::InvalidAsid)
    );
    let long = format!(
        r#"{{"t":"subscribe","asid":"{}"}}"#,
        "a".repeat(MAX_ASID_BYTES + 1)
    );
    assert_eq!(ClientFrame::parse(&long), Err(FrameError::InvalidAsid));
    assert_eq!(
        ClientFrame::parse(r#"{"t":"subscribe","asid":"a\nb"}"#),
        Err(FrameError::InvalidAsid)
    );
}

#[test]
fn server_frames_are_the_documented_strings() {
    assert_eq!(
        hello_frame("c-1", "gen-1"),
        r#"{"t":"hello","connection_id":"c-1","protocol":1,"generation":"gen-1"}"#
    );
    assert_eq!(resync_frame("ses_1"), r#"{"t":"resync","asid":"ses_1"}"#);
    assert_eq!(
        task_resync_frame(),
        r#"{"t":"resync","asid":"","tasks":true}"#
    );
    assert_eq!(
        subscribed_frame(Some("ses_1"), false),
        r#"{"t":"subscribed","asid":"ses_1"}"#
    );
    assert_eq!(
        subscribed_frame(None, false),
        r#"{"t":"subscribed","all":true}"#
    );
    assert_eq!(
        subscribed_tasks_frame(),
        r#"{"t":"subscribed","tasks":true}"#
    );
    assert_eq!(
        error_frame(FrameError::OutOfOrder),
        r#"{"t":"error","code":"out_of_order"}"#
    );
    assert_eq!(PONG_FRAME, r#"{"t":"pong"}"#);
}

/// `event` and `data` are the SSE record's own, byte for byte: `data` is
/// embedded as the JSON it is rather than parsed and re-serialized.
#[test]
fn an_event_frame_carries_the_sse_name_and_data_verbatim() {
    let event = status_event("ses_1", 7);
    let (name, data) = agent_event_record(&event);
    let frame = event_frame(&event);
    assert_eq!(
        frame,
        format!(r#"{{"t":"event","asid":"ses_1","seq":7,"event":"{name}","data":{data}}}"#)
    );
    let parsed: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(parsed["event"], "agent.status.changed");
    assert_eq!(parsed["data"]["type"], "agent.status.changed");
}

fn sealed_pair() -> (FrameCodec, [u8; 32], [u8; 32]) {
    let material = [5_u8; 32];
    let codec = FrameCodec::Sealed(Box::new(
        SealedCodec::new(&material, "GET /api/ws", "nonce-1", "conn-1").unwrap(),
    ));
    let server = transport::derive_ws_server_key(&material, "conn-1", "nonce-1").unwrap();
    let client = transport::derive_ws_client_key(&material, "conn-1", "nonce-1").unwrap();
    (codec, server, client)
}

fn client_frame(client_key: &[u8; 32], seq: u64, plaintext: &str) -> String {
    let aad = format!("GET /api/ws\nconn-1\n{seq}");
    let c = transport::seal_stream_event(client_key, seq, aad.as_bytes(), plaintext.as_bytes())
        .unwrap();
    format!(r#"{{"seq":{seq},"c":"{c}"}}"#)
}

#[test]
fn sealed_frames_carry_seq_and_the_first_names_the_connection() {
    let (mut codec, server_key, _) = sealed_pair();
    let first: Value = serde_json::from_str(&codec.encode("{\"t\":\"a\"}").unwrap()).unwrap();
    let second: Value = serde_json::from_str(&codec.encode("{\"t\":\"b\"}").unwrap()).unwrap();
    assert_eq!(first["seq"], 0);
    assert_eq!(first["cid"], "conn-1");
    assert_eq!(second["seq"], 1);
    assert!(second.get("cid").is_none());
    let opened = transport::open_stream_event(
        &server_key,
        1,
        b"GET /api/ws\nconn-1\n1",
        second["c"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(opened, b"{\"t\":\"b\"}");

    let mut plain = FrameCodec::Plain;
    assert_eq!(plain.encode("{\"t\":\"a\"}").unwrap(), "{\"t\":\"a\"}");
}

#[test]
fn a_client_frame_must_be_the_next_seq_and_sealed_under_the_client_key() {
    let (mut codec, server_key, client_key) = sealed_pair();
    // A gap is refused before anything is decrypted.
    assert_eq!(
        codec.decode(&client_frame(&client_key, 1, r#"{"t":"ping"}"#)),
        Err(FrameError::OutOfOrder)
    );
    assert_eq!(
        codec
            .decode(&client_frame(&client_key, 0, r#"{"t":"ping"}"#))
            .unwrap(),
        r#"{"t":"ping"}"#
    );
    // A replay of seq 0 is now out of order too.
    assert_eq!(
        codec.decode(&client_frame(&client_key, 0, r#"{"t":"ping"}"#)),
        Err(FrameError::OutOfOrder)
    );
    // The right seq under the server's key -- a reflected frame -- fails.
    assert_eq!(
        codec.decode(&client_frame(&server_key, 1, r#"{"t":"ping"}"#)),
        Err(FrameError::InvalidFrame)
    );
    // A plaintext frame on a sealed connection is not a frame.
    assert_eq!(
        codec.decode(r#"{"t":"ping"}"#),
        Err(FrameError::InvalidFrame)
    );
}

#[test]
fn subscriptions_filter_bound_and_resync() {
    let mut subs = Subscriptions::default();
    assert!(!subs.wants("ses_1"));
    assert!(!subs.wants(""), "a socket watching nothing gets nothing");

    subs.apply(&ClientFrame::Subscribe("ses_1".into())).unwrap();
    assert!(subs.wants("ses_1"));
    assert!(!subs.wants("ses_2"));
    assert!(subs.wants(""), "a sessionless event reaches every watcher");
    assert_eq!(subs.resync_targets(), vec!["ses_1".to_string()]);

    subs.apply(&ClientFrame::Unsubscribe("ses_1".into()))
        .unwrap();
    assert!(!subs.wants("ses_1"));

    for i in 0..MAX_SUBSCRIPTIONS {
        subs.apply(&ClientFrame::Subscribe(format!("ses_{i}")))
            .unwrap();
    }
    assert_eq!(
        subs.apply(&ClientFrame::Subscribe("one_more".into())),
        Err(FrameError::TooManySubscriptions)
    );
    // Re-subscribing to one already held is not growth.
    assert!(subs.apply(&ClientFrame::Subscribe("ses_0".into())).is_ok());

    subs.apply(&ClientFrame::SubscribeAll).unwrap();
    assert!(subs.wants("anything"));
    assert_eq!(subs.resync_targets(), vec![String::new()]);
    assert_eq!(
        subs.apply(&ClientFrame::Ping).unwrap().as_deref(),
        Some(PONG_FRAME)
    );
}

#[test]
fn the_newest_socket_of_a_device_supersedes_its_oldest() {
    let registry = Arc::new(WsRegistry::default());
    let mut slots: Vec<WsSlot> = (0..MAX_CONNECTIONS_PER_DEVICE)
        .map(|_| registry.admit("phone-1").unwrap())
        .collect();
    let newest = registry.admit("phone-1").unwrap();
    assert_eq!(registry.open_count(), MAX_CONNECTIONS_PER_DEVICE);
    assert!(
        slots[0].evicted.try_recv().is_ok(),
        "the oldest socket is told to go"
    );
    assert!(slots[1].evicted.try_recv().is_err());
    drop(newest);
    assert_eq!(registry.open_count(), MAX_CONNECTIONS_PER_DEVICE - 1);
}

#[test]
fn the_gateway_wide_cap_refuses_rather_than_evicting_another_device() {
    let registry = Arc::new(WsRegistry::default());
    let _held: Vec<WsSlot> = (0..MAX_CONNECTIONS_TOTAL)
        .map(|i| {
            registry
                .admit(&format!("phone-{}", i / MAX_CONNECTIONS_PER_DEVICE))
                .unwrap()
        })
        .collect();
    assert!(registry.admit("another-phone").is_none());
    // A device already at its own cap still replaces its own oldest.
    assert!(registry.admit("phone-0").is_some());
}

// ---------------------------------------------------------------------------
// The route, over a real socket
// ---------------------------------------------------------------------------

type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The route behind the same transport middleware the gateway runs.
async fn serve(state: AppState) -> std::net::SocketAddr {
    let app = super::mount(Router::new())
        .route(
            "/api/capabilities",
            axum::routing::get(crate::platform::routes::api_capabilities),
        )
        .layer(
            CompressionLayer::new()
                .compress_when(DefaultPredicate::new().and(SizeAbove::new(COMPRESSION_MIN_BYTES))),
        )
        .layer(middleware::from_fn(envelope_compression_gate))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            encrypted_transport,
        ))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn connect(
    addr: std::net::SocketAddr,
    headers: &[(&'static str, String)],
) -> Result<(Client, tungstenite::handshake::client::Response), tungstenite::Error> {
    let mut request = format!("ws://{addr}{WS_PATH}")
        .into_client_request()
        .unwrap();
    // Asked for, so the compression layer has a reason to touch the 101 and
    // the test would see it if it did.
    request
        .headers_mut()
        .insert("accept-encoding", "gzip".parse().unwrap());
    for (name, value) in headers {
        request.headers_mut().insert(*name, value.parse().unwrap());
    }
    tokio_tungstenite::connect_async(request).await
}

fn bearer() -> Vec<(&'static str, String)> {
    vec![("authorization", format!("Bearer {TOKEN}"))]
}

/// The next text frame, skipping control frames. `None` when the socket
/// closed first.
async fn next_text(client: &mut Client) -> Option<String> {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), client.next())
            .await
            .expect("the gateway said nothing for five seconds")?;
        match message.ok()? {
            tungstenite::Message::Text(text) => return Some(text.to_string()),
            tungstenite::Message::Close(_) => return None,
            _ => continue,
        }
    }
}

async fn next_json(client: &mut Client) -> Value {
    serde_json::from_str(&next_text(client).await.expect("socket closed")).unwrap()
}

async fn send_text(client: &mut Client, text: &str) {
    client
        .send(tungstenite::Message::Text(text.to_owned().into()))
        .await
        .unwrap();
}

/// Waits for the socket to end, however it ends.
async fn closes(client: &mut Client) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(message)) = client.next().await {
            if matches!(message, tungstenite::Message::Close(_)) {
                return;
            }
        }
    })
    .await
    .is_ok()
}

#[tokio::test]
async fn a_plaintext_device_gets_a_plaintext_hello() {
    let state = test_state("admin", vec![test_device("phone-1", TOKEN)]);
    let generation = state.generation.to_string();
    let addr = serve(state).await;
    let (mut client, response) = connect(addr, &bearer()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert!(response.headers().get(TRANSPORT_HEADER).is_none());
    assert!(response.headers().get("content-encoding").is_none());
    let hello = next_json(&mut client).await;
    assert_eq!(hello["t"], "hello");
    assert_eq!(hello["protocol"], 1);
    assert_eq!(hello["generation"], generation.as_str());
    assert!(uuid::Uuid::parse_str(hello["connection_id"].as_str().unwrap()).is_ok());
}

#[tokio::test]
async fn an_unpaired_or_missing_token_never_upgrades() {
    let state = test_state("admin", vec![test_device("phone-1", TOKEN)]);
    let addr = serve(state).await;
    for (headers, status) in [
        (
            vec![("authorization", String::from("Bearer wrong-token"))],
            StatusCode::FORBIDDEN,
        ),
        (Vec::new(), StatusCode::UNAUTHORIZED),
    ] {
        match connect(addr, &headers).await {
            Err(tungstenite::Error::Http(response)) => assert_eq!(response.status(), status),
            other => panic!(
                "expected {status}, got {:?}",
                other.map(|(_, r)| r.status())
            ),
        }
    }
}

/// An encrypted device, and the headers of its sealed empty GET.
fn encrypted_device() -> (DeviceRecord, Vec<u8>) {
    let transport_key = generate_token();
    let material = transport::decode_key(&transport_key).unwrap();
    let mut device = test_device("phone-1", TOKEN);
    device.transport_key = Some(transport_key);
    (device, material)
}

fn sealed_upgrade_headers(material: &[u8]) -> (Vec<(&'static str, String)>, String) {
    let payload = EncryptedRequestPayload {
        token: TOKEN.into(),
        content_type: None,
        body: String::new(),
    };
    let envelope = transport::seal(
        material,
        transport::Direction::Request,
        b"GET /api/ws",
        &serde_json::to_vec(&payload).unwrap(),
        now_unix_ms(),
    )
    .unwrap();
    let nonce = envelope.nonce.clone();
    let headers = vec![
        (TRANSPORT_HEADER, String::from("1")),
        (TRANSPORT_DEVICE_HEADER, String::from("phone-1")),
        (
            TRANSPORT_ENVELOPE_HEADER,
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(serde_json::to_vec(&envelope).unwrap()),
        ),
    ];
    (headers, nonce)
}

/// The App's side of a sealed socket, written from the documented
/// derivation rather than from the server's codec.
struct AppCodec {
    server_key: [u8; 32],
    client_key: [u8; 32],
    connection_id: String,
    recv_seq: u64,
    send_seq: u64,
}

impl AppCodec {
    /// Reads the sealed hello: the connection id from the clear `cid`, then
    /// the key it names, then the frame.
    async fn open(client: &mut Client, material: &[u8], request_nonce: &str) -> Self {
        let first = next_json(client).await;
        assert_eq!(first["seq"], 0);
        let connection_id = first["cid"].as_str().unwrap().to_owned();
        let mut codec = Self {
            server_key: transport::derive_ws_server_key(material, &connection_id, request_nonce)
                .unwrap(),
            client_key: transport::derive_ws_client_key(material, &connection_id, request_nonce)
                .unwrap(),
            connection_id,
            recv_seq: 0,
            send_seq: 0,
        };
        let hello: Value = serde_json::from_str(&codec.open_frame(&first)).unwrap();
        assert_eq!(hello["t"], "hello");
        assert_eq!(hello["connection_id"], codec.connection_id.as_str());
        codec
    }

    fn open_frame(&mut self, frame: &Value) -> String {
        let seq = frame["seq"].as_u64().unwrap();
        assert_eq!(seq, self.recv_seq, "server frames arrive in order");
        let aad = format!("GET /api/ws\n{}\n{seq}", self.connection_id);
        let plaintext = transport::open_stream_event(
            &self.server_key,
            seq,
            aad.as_bytes(),
            frame["c"].as_str().unwrap(),
        )
        .unwrap();
        self.recv_seq += 1;
        String::from_utf8(plaintext).unwrap()
    }

    async fn recv(&mut self, client: &mut Client) -> Value {
        let frame = next_json(client).await;
        serde_json::from_str(&self.open_frame(&frame)).unwrap()
    }

    fn seal_at(&self, seq: u64, plaintext: &str) -> String {
        let aad = format!("GET /api/ws\n{}\n{seq}", self.connection_id);
        let c = transport::seal_stream_event(
            &self.client_key,
            seq,
            aad.as_bytes(),
            plaintext.as_bytes(),
        )
        .unwrap();
        format!(r#"{{"seq":{seq},"c":"{c}"}}"#)
    }

    async fn send(&mut self, client: &mut Client, plaintext: &str) {
        let frame = self.seal_at(self.send_seq, plaintext);
        self.send_seq += 1;
        send_text(client, &frame).await;
    }
}

#[tokio::test]
async fn a_sealed_device_upgrades_through_its_envelope_and_every_frame_is_sealed() {
    let (device, material) = encrypted_device();
    let state = test_state("admin", vec![device]);
    let runtime = state.agent_runtime.clone();
    let addr = serve(state).await;

    let (headers, nonce) = sealed_upgrade_headers(&material);
    let (mut client, response) = connect(addr, &headers).await.unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(response.headers().get(TRANSPORT_HEADER).unwrap(), "1");
    assert!(response.headers().get("content-encoding").is_none());

    let mut app = AppCodec::open(&mut client, &material, &nonce).await;
    app.send(&mut client, r#"{"t":"subscribe","asid":"ses_1"}"#)
        .await;
    assert_eq!(
        app.recv(&mut client).await,
        json!({ "t": "subscribed", "asid": "ses_1" })
    );

    let event = status_event("ses_1", 9);
    runtime.publish_for_test(event.clone());
    let frame = app.recv(&mut client).await;
    let (name, data) = agent_event_record(&event);
    assert_eq!(frame["event"], name);
    assert_eq!(frame["data"], serde_json::from_str::<Value>(&data).unwrap());
    assert_eq!(frame["seq"], 9);

    app.send(&mut client, r#"{"t":"ping"}"#).await;
    assert_eq!(app.recv(&mut client).await, json!({ "t": "pong" }));
}

/// The device's token alone, without the envelope, is not how an encrypted
/// device opens anything -- the socket included.
#[tokio::test]
async fn a_sealed_device_cannot_upgrade_with_its_bare_token() {
    let (device, _) = encrypted_device();
    let addr = serve(required_test_state("admin", vec![device])).await;
    match connect(addr, &bearer()).await {
        Err(tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), StatusCode::FORBIDDEN)
        }
        other => panic!("expected 403, got {:?}", other.map(|(_, r)| r.status())),
    }
}

#[tokio::test]
async fn a_client_frame_out_of_sequence_closes_the_socket() {
    let (device, material) = encrypted_device();
    let addr = serve(test_state("admin", vec![device])).await;
    let (headers, nonce) = sealed_upgrade_headers(&material);
    let (mut client, _) = connect(addr, &headers).await.unwrap();
    let mut app = AppCodec::open(&mut client, &material, &nonce).await;

    // Validly sealed, but seq 1 where 0 is due.
    let skipped = app.seal_at(1, r#"{"t":"ping"}"#);
    send_text(&mut client, &skipped).await;
    assert_eq!(
        app.recv(&mut client).await,
        json!({ "t": "error", "code": "out_of_order" })
    );
    assert!(closes(&mut client).await);
}

#[tokio::test]
async fn only_subscribed_sessions_arrive_with_the_sse_name_and_data() {
    let state = test_state("admin", vec![test_device("phone-1", TOKEN)]);
    let runtime = state.agent_runtime.clone();
    let addr = serve(state).await;
    let (mut client, _) = connect(addr, &bearer()).await.unwrap();
    assert_eq!(next_json(&mut client).await["t"], "hello");

    send_text(&mut client, r#"{"t":"subscribe","asid":"ses_1"}"#).await;
    assert_eq!(next_json(&mut client).await["t"], "subscribed");

    runtime.publish_for_test(status_event("ses_other", 1));
    let wanted = status_event("ses_1", 2);
    runtime.publish_for_test(wanted.clone());

    let text = next_text(&mut client).await.unwrap();
    let (name, data) = agent_event_record(&wanted);
    // Byte for byte: the SSE `data:` line is a substring of the frame.
    assert_eq!(
        text,
        format!(r#"{{"t":"event","asid":"ses_1","seq":2,"event":"{name}","data":{data}}}"#)
    );
}

#[tokio::test]
async fn subscribe_all_delivers_every_session() {
    let state = test_state("admin", vec![test_device("phone-1", TOKEN)]);
    let runtime = state.agent_runtime.clone();
    let addr = serve(state).await;
    let (mut client, _) = connect(addr, &bearer()).await.unwrap();
    next_json(&mut client).await;

    send_text(&mut client, r#"{"t":"subscribe_all"}"#).await;
    assert_eq!(
        next_json(&mut client).await,
        json!({ "t": "subscribed", "all": true })
    );
    runtime.publish_for_test(status_event("ses_a", 1));
    runtime.publish_for_test(status_event("ses_b", 1));
    assert_eq!(next_json(&mut client).await["asid"], "ses_a");
    assert_eq!(next_json(&mut client).await["asid"], "ses_b");
}

fn task_update(seq: u64) -> TaskDomainEvent {
    TaskDomainEvent::Updated {
        task: Box::new(crate::tasks::service::TaskView {
            task_id: "task-1".into(),
            seq: 1,
            state: crate::tasks::domain::TaskState::Working,
            kind: crate::tasks::domain::TaskKind::Command,
            goal: "make test".into(),
            summary: None,
            exit_code: None,
            binding: crate::tasks::domain::TaskBinding::None,
            created_ms: 5,
            updated_ms: 5,
            reopened_ms: None,
            reopen_count: 0,
            parent_task_id: None,
            origin: Default::default(),
            label: None,
            title: "t".into(),
            requested_by: None,
            children: Default::default(),
            progress: None,
            progress_updated_ms: None,
            peer_reachable: None,
            peer_last_seen_ms: None,
            mentions: Vec::new(),
            client_ref: None,
            model: None,
            variant: None,
            reason: None,
        }),
        seq,
    }
}

#[tokio::test]
async fn subscribe_tasks_delivers_task_views_without_session_events() {
    let state = test_state("admin", vec![test_device("phone-1", TOKEN)]);
    let tasks = state.task_events.clone();
    let runtime = state.agent_runtime.clone();
    let addr = serve(state).await;
    let (mut client, _) = connect(addr, &bearer()).await.unwrap();
    assert_eq!(next_json(&mut client).await["t"], "hello");
    send_text(&mut client, r#"{"t":"subscribe_tasks"}"#).await;
    assert_eq!(
        next_json(&mut client).await,
        json!({ "t": "subscribed", "tasks": true })
    );
    // Where a task the device opens without `cwd` runs: no task yet, home.
    assert_eq!(
        next_json(&mut client).await,
        json!({ "t": "defaults", "default_cwd": "~" })
    );

    runtime.publish_for_test(status_event("ses_1", 1));
    runtime.publish_for_test(AgentDomainEvent::WorktreeChanged {
        asid: AgentSessionId(String::new()),
        state: WorktreeState::Updated,
        directory: None,
        project_id: None,
        name: None,
        branch: None,
        error: None,
    });
    tasks.send(task_update(3)).unwrap();
    let frame = next_json(&mut client).await;
    assert_eq!(frame["t"], "task");
    assert_eq!(frame["asid"], Value::Null);
    assert_eq!(frame["seq"], 3);
    assert_eq!(frame["event"], "task.updated");
    assert_eq!(frame["data"]["task_id"], "task-1");
    assert_eq!(frame["data"]["state"], "working");

    runtime.publish_for_test(status_event("ses_1", 2));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), next_text(&mut client))
            .await
            .is_err(),
        "session events must not reach a task-only socket"
    );

    for (subscribe, expected) in [
        (
            r#"{"t":"subscribe","asid":"ses_1"}"#,
            json!({ "t": "subscribed", "asid": "ses_1", "tasks": false }),
        ),
        (
            r#"{"t":"subscribe_all"}"#,
            json!({ "t": "subscribed", "all": true, "tasks": false }),
        ),
    ] {
        send_text(&mut client, r#"{"t":"subscribe_tasks"}"#).await;
        next_json(&mut client).await;
        assert_eq!(next_json(&mut client).await["t"], "defaults");
        send_text(&mut client, subscribe).await;
        assert_eq!(next_json(&mut client).await, expected);
    }
}

#[tokio::test]
async fn a_subscribe_all_socket_gets_task_updates_and_a_session_socket_does_not() {
    let state = test_state("admin", vec![test_device("phone-1", TOKEN)]);
    let tasks = state.task_events.clone();
    let runtime = state.agent_runtime.clone();
    let addr = serve(state).await;
    let (mut all, _) = connect(addr, &bearer()).await.unwrap();
    let (mut one, _) = connect(addr, &bearer()).await.unwrap();
    next_json(&mut all).await;
    next_json(&mut one).await;
    send_text(&mut all, r#"{"t":"subscribe_all"}"#).await;
    assert_eq!(next_json(&mut all).await["t"], "subscribed");
    send_text(&mut one, r#"{"t":"subscribe","asid":"ses_1"}"#).await;
    assert_eq!(next_json(&mut one).await["t"], "subscribed");

    tasks.send(task_update(3)).unwrap();
    assert_eq!(
        next_text(&mut all).await.unwrap(),
        r#"{"t":"event","asid":null,"seq":3,"event":"task.updated","data":{"task_id":"task-1","state":"working","kind":"command","goal":"make test","summary":null,"exit_code":null,"binding":{"kind":"none"},"created_ms":5,"updated_ms":5,"reopened_ms":null,"reopen_count":0,"parent_task_id":null,"origin":"mcp","label":null,"title":"t","requested_by":null,"children":{"total":0,"active":0,"waiting":0,"failed":0}}}"#
    );

    // The session socket's next frame is the agent event, not the task one.
    runtime.publish_for_test(status_event("ses_1", 1));
    assert_eq!(next_json(&mut one).await["event"], "agent.status.changed");
}

#[tokio::test]
async fn a_socket_that_falls_behind_the_task_events_is_told_to_refetch_them() {
    // Either subscription that carries task events: what it is sent with.
    for (subscribe, frame) in [("subscribe_all", "event"), ("subscribe_tasks", "task")] {
        let state = test_state("admin", vec![test_device("phone-1", TOKEN)]);
        let tasks = state.task_events.clone();
        let addr = serve(state).await;
        let (mut client, _) = connect(addr, &bearer()).await.unwrap();
        next_json(&mut client).await;
        send_text(&mut client, &format!(r#"{{"t":"{subscribe}"}}"#)).await;
        assert_eq!(next_json(&mut client).await["t"], "subscribed");
        let tasks_only = subscribe == "subscribe_tasks";
        if tasks_only {
            assert_eq!(next_json(&mut client).await["t"], "defaults");
        }

        // Sent without yielding, so the socket's receiver overflows before it
        // reads anything.
        let overflow = crate::tasks::events::TASK_EVENT_CAPACITY as u64 + 8;
        for seq in 1..=overflow {
            tasks.send(task_update(seq)).unwrap();
        }
        assert_eq!(
            next_json(&mut client).await,
            json!({ "t": "resync", "asid": "", "tasks": true }),
            "{subscribe}"
        );
        // A task-only socket is told its defaults again with the refetch.
        if tasks_only {
            assert_eq!(next_json(&mut client).await["t"], "defaults");
        }
        // What is still buffered follows, oldest first.
        let next = next_json(&mut client).await;
        assert_eq!(next["t"], frame, "{subscribe}");
        assert_eq!(next["event"], "task.updated");
        assert!(next["seq"].as_u64().unwrap() > 8);
    }
}

#[tokio::test]
async fn an_unknown_frame_type_is_an_error_and_a_close() {
    let state = test_state("admin", vec![test_device("phone-1", TOKEN)]);
    let addr = serve(state).await;
    let (mut client, _) = connect(addr, &bearer()).await.unwrap();
    next_json(&mut client).await;

    send_text(&mut client, r#"{"t":"request","path":"/api/health"}"#).await;
    assert_eq!(
        next_json(&mut client).await,
        json!({ "t": "error", "code": "unknown_type" })
    );
    assert!(closes(&mut client).await);
}

/// Whether every socket slot is released within a generous bound, so a slow
/// CI machine does not turn a timer into a flake.
async fn slot_freed(state: &AppState) -> bool {
    for _ in 0..100 {
        if state.ws_connections.open_count() == 0 {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

fn fast_timings() -> WsTimings {
    WsTimings {
        heartbeat: Duration::from_millis(60),
        device_recheck: Duration::from_millis(50),
        send_timeout: Duration::from_secs(2),
    }
}

/// The socket twin of `revoking_a_device_closes_the_event_stream_it_already_had`:
/// revocation closes a socket the device already had, without a word.
#[tokio::test]
async fn revoking_a_device_closes_the_socket_it_already_had() {
    let mut state = test_state("admin", vec![test_device("phone-1", TOKEN)]);
    state.ws_connections = Arc::new(WsRegistry::with_timings(WsTimings {
        heartbeat: Duration::from_secs(60),
        ..fast_timings()
    }));
    let addr = serve(state.clone()).await;
    let (mut client, _) = connect(addr, &bearer()).await.unwrap();
    next_json(&mut client).await;

    state
        .devices
        .lock()
        .unwrap()
        .retain(|device| device.id != "phone-1");
    assert_eq!(
        next_text(&mut client).await,
        None,
        "a revoked device is closed without an error frame"
    );
    assert!(slot_freed(&state).await);
}

/// A client that stops answering pings is dropped after two of them.
#[tokio::test]
async fn a_peer_that_never_answers_pings_is_dropped() {
    let mut state = test_state("admin", vec![test_device("phone-1", TOKEN)]);
    state.ws_connections = Arc::new(WsRegistry::with_timings(fast_timings()));
    let addr = serve(state.clone()).await;
    let (mut client, _) = connect(addr, &bearer()).await.unwrap();
    next_json(&mut client).await;
    // Not reading means not answering: tungstenite only pongs while polled.
    assert!(
        slot_freed(&state).await,
        "the silent peer was never dropped"
    );
    assert!(closes(&mut client).await);
}

#[tokio::test]
async fn an_oversized_client_frame_is_refused_and_ends_the_socket() {
    let state = test_state("admin", vec![test_device("phone-1", TOKEN)]);
    let addr = serve(state.clone()).await;
    let (mut client, _) = connect(addr, &bearer()).await.unwrap();
    next_json(&mut client).await;
    let huge = format!(
        r#"{{"t":"ping","pad":"{}"}}"#,
        "x".repeat(MAX_INBOUND_FRAME_BYTES)
    );
    let _ = client.send(tungstenite::Message::Text(huge.into())).await;
    assert_eq!(
        next_text(&mut client).await.as_deref(),
        Some(r#"{"t":"error","code":"frame_too_large"}"#)
    );
    assert!(closes(&mut client).await);
}

/// Another computer's token follows tasks and nothing else (spec §10.3): a
/// session subscription ends its socket with `peer_forbidden`.
#[tokio::test]
async fn a_peer_socket_may_follow_tasks_and_ping_only() {
    let state = test_state(
        "admin",
        vec![crate::test_support::test_peer_device("coding-1", TOKEN)],
    );
    let addr = serve(state).await;
    let forbidden = json!({ "t": "error", "code": "peer_forbidden" });
    for (frame, answer) in [
        (r#"{"t":"ping"}"#, json!({ "t": "pong" })),
        (
            r#"{"t":"subscribe_tasks"}"#,
            json!({ "t": "subscribed", "tasks": true }),
        ),
        (r#"{"t":"subscribe","asid":"ses_1"}"#, forbidden.clone()),
        (r#"{"t":"unsubscribe","asid":"ses_1"}"#, forbidden.clone()),
        (r#"{"t":"subscribe_all"}"#, forbidden.clone()),
    ] {
        let (mut client, _) = connect(addr, &bearer()).await.unwrap();
        assert_eq!(next_json(&mut client).await["t"], "hello");
        send_text(&mut client, frame).await;
        assert_eq!(next_json(&mut client).await, answer, "{frame}");
        if answer == forbidden {
            assert!(closes(&mut client).await, "{frame}");
        } else {
            // Still open, and no `defaults` frame: a peer gets none.
            send_text(&mut client, r#"{"t":"ping"}"#).await;
            assert_eq!(
                next_json(&mut client).await,
                json!({ "t": "pong" }),
                "{frame}"
            );
        }
    }
}

#[tokio::test]
async fn a_peer_receives_only_its_tasks_in_snapshots_updates_and_reconnected_history() {
    use crate::tasks::domain::{Task, TaskBinding, TaskChange, TaskKind, TaskOrigin};

    let state = test_state(
        "admin",
        vec![
            test_device("phone", "phone-token"),
            crate::test_support::test_peer_device("peer-a", TOKEN),
            crate::test_support::test_peer_device("peer-b", "peer-b-token"),
        ],
    );
    let mut tasks = Vec::new();
    // The peer's own task is last, so receiving it also proves earlier
    // unrelated updates were filtered, without depending on a quiet timeout.
    for (kind, owner) in [
        (PrincipalKind::Device, "phone"),
        (PrincipalKind::Gateway, "peer-b"),
        (PrincipalKind::Gateway, "peer-a"),
    ] {
        let task = Task {
            id: TaskId::new(),
            kind: TaskKind::Command,
            goal: format!("private command for {owner}"),
            cwd: None,
            binding: TaskBinding::None,
            state: TaskState::Working,
            summary: None,
            exit_code: None,
            created_by: TaskPrincipal {
                kind,
                id: owner.into(),
            },
            created_ms: 1,
            updated_ms: 1,
            seq: 0,
            parent: None,
            origin: if kind == PrincipalKind::Gateway {
                TaskOrigin::Peer
            } else {
                TaskOrigin::Device
            },
            label: None,
            // Legacy records may have no display attribution. The stored
            // principal still decides which peer can receive the task.
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        };
        tasks.push(state.tasks.record(&task).await.unwrap());
    }
    let base = crate::test_support::serve(crate::test_support::peer_router(state.clone())).await;
    let addr = base.strip_prefix("http://").unwrap().parse().unwrap();
    let http = reqwest::Client::new();
    let (mut app, _) = connect(addr, &[("authorization", "Bearer phone-token".into())])
        .await
        .unwrap();
    next_json(&mut app).await;
    send_text(&mut app, r#"{"t":"subscribe_all"}"#).await;
    assert_eq!(next_json(&mut app).await["t"], "subscribed");

    for expected_state in ["working", "done"] {
        let (mut peer, _) = connect(addr, &bearer()).await.unwrap();
        assert_eq!(next_json(&mut peer).await["t"], "hello");
        send_text(&mut peer, r#"{"t":"subscribe_tasks"}"#).await;
        assert_eq!(
            next_json(&mut peer).await,
            json!({"t":"subscribed", "tasks":true})
        );

        // The snapshot/refetch after a subscribe, resync or reconnect is the
        // authenticated HTTP list; history reads use the same ownership.
        let snapshot: Value = http
            .get(format!("{base}/api/tasks"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(snapshot["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["tasks"][0]["task_id"], tasks[2].id.0);
        assert_eq!(snapshot["tasks"][0]["state"], expected_state);
        let all: Value = http
            .get(format!("{base}/api/tasks"))
            .bearer_auth("phone-token")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(all["tasks"].as_array().unwrap().len(), 3);
        for (index, task) in tasks.iter().enumerate() {
            let history = http
                .get(format!("{base}/api/tasks/{}", task.id.0))
                .bearer_auth(TOKEN)
                .send()
                .await
                .unwrap();
            assert_eq!(
                history.status(),
                if index == 2 {
                    StatusCode::OK
                } else {
                    StatusCode::NOT_FOUND
                }
            );
            state.tasks.republish(task).await;
            assert_eq!(next_json(&mut app).await["data"]["task_id"], task.id.0);
        }
        let received = next_json(&mut peer).await;
        assert_eq!(received["t"], "task");
        assert_eq!(received["data"]["task_id"], tasks[2].id.0);
        assert_eq!(received["data"]["state"], expected_state);
        peer.close(None).await.unwrap();

        if expected_state == "working" {
            for task in &tasks {
                state
                    .tasks
                    .move_to(
                        &task.id,
                        TaskChange {
                            to: TaskState::Done,
                            summary: Some("private completed output".into()),
                            source: "test".into(),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
                assert_eq!(next_json(&mut app).await["data"]["state"], "done");
            }
        }
    }
}

#[tokio::test]
async fn home_summary_is_sealed_bounded_and_does_not_replace_session_subscriptions() {
    let (device, material) = encrypted_device();
    let state = test_state("admin", vec![device]);
    let tasks = state.task_events.clone();
    let runtime = state.agent_runtime.clone();
    let addr = serve(state).await;
    let (headers, nonce) = sealed_upgrade_headers(&material);
    let (mut client, _) = connect(addr, &headers).await.unwrap();
    let mut app = AppCodec::open(&mut client, &material, &nonce).await;
    app.send(&mut client, r#"{"t":"subscribe","asid":"session"}"#)
        .await;
    assert_eq!(app.recv(&mut client).await["t"], "subscribed");
    app.send(&mut client, r#"{"t":"subscribe_home","home":{}}"#)
        .await;
    assert_eq!(app.recv(&mut client).await["home"], true);
    let snapshot = app.recv(&mut client).await;
    assert_eq!(snapshot["t"], "home");
    assert_eq!(snapshot["snapshot"], true);
    assert_eq!(snapshot["tasks"], json!([]));
    assert!(snapshot.get("overview").is_none());
    tasks.send(task_update(1)).unwrap();
    let delta = app.recv(&mut client).await;
    assert_eq!(delta["snapshot"], false);
    assert_eq!(delta["revision"], 2);
    assert_eq!(delta["tasks"][0]["title"], "t");
    assert!(delta["tasks"][0].get("goal").is_none());
    assert!(delta["tasks"][0].get("stdout_tail").is_none());
    // Non-running states all remove their Home row; resuming shows it again.
    use crate::tasks::domain::TaskState;
    for state in [
        TaskState::Waiting,
        TaskState::IdleUnconfirmed,
        TaskState::Done,
        TaskState::Failed,
        TaskState::Cancelled,
    ] {
        let mut settled = task_update(2);
        if let TaskDomainEvent::Updated { task, .. } = &mut settled {
            task.state = state;
        }
        tasks.send(settled).unwrap();
        let delta = app.recv(&mut client).await;
        assert_eq!(delta["tasks"], json!([]));
        assert_eq!(delta["removed"], json!(["task-1"]));
        tasks.send(task_update(3)).unwrap();
        assert_eq!(app.recv(&mut client).await["tasks"][0]["state"], "working");
    }
    app.send(&mut client, r#"{"t":"unsubscribe_home"}"#).await;
    runtime.publish_for_test(status_event("session", 1));
    // Worker shutdown may report source status, but never ends the session subscription.
    loop {
        let frame = app.recv(&mut client).await;
        if frame["t"] == "event" {
            assert_eq!(frame["asid"], "session");
            break;
        }
    }
}

#[tokio::test]
async fn home_summary_peer_grants_are_audience_bound_and_revocation_stops_delivery() {
    let mut state = test_state(
        "admin",
        vec![
            test_device("owner", "owner-token"),
            test_peer_device("reader", TOKEN),
        ],
    );
    state.ws_connections = Arc::new(WsRegistry::with_timings(WsTimings {
        device_recheck: Duration::from_millis(10),
        ..Default::default()
    }));
    state
        .db
        .call(|db| {
            db.execute(
                "INSERT INTO home_summary_grants VALUES ('grant','owner','reader','audience')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let addr = serve(state.clone()).await;
    let (mut denied, _) = connect(addr, &bearer()).await.unwrap();
    next_json(&mut denied).await;
    send_text(
        &mut denied,
        r#"{"t":"subscribe_home","home":{"grant_id":"grant","audience":"other"}}"#,
    )
    .await;
    assert_eq!(next_json(&mut denied).await["code"], "peer_forbidden");
    let (mut client, _) = connect(addr, &bearer()).await.unwrap();
    next_json(&mut client).await;
    send_text(
        &mut client,
        r#"{"t":"subscribe_home","home":{"grant_id":"grant","audience":"audience"}}"#,
    )
    .await;
    assert_eq!(next_json(&mut client).await["home"], true);
    assert_eq!(next_json(&mut client).await["snapshot"], true);
    state
        .db
        .call(|db| {
            db.execute("DELETE FROM home_summary_grants", [])?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(closes(&mut client).await);
}

#[tokio::test]
async fn home_collector_combines_local_and_remote_sources_on_one_app_socket() {
    let source = named(
        test_state(
            "admin",
            vec![
                test_device("owner", "owner-token"),
                test_peer_device("collector-login", "peer-token"),
            ],
        ),
        "source",
        "Source",
    );
    source.db.call(|db| { db.execute("INSERT INTO home_summary_grants VALUES ('grant','owner','collector-login','phone')", [])?; Ok(()) }).await.unwrap();
    let source_addr = serve(source.clone()).await;
    source
        .db
        .call(|db| {
            db.execute("INSERT INTO home_overview_grants VALUES ('grant')", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let collector = named(
        test_state("admin", vec![test_device("phone", TOKEN)]),
        "collector",
        "Collector",
    );
    collector
        .peers
        .store_for_test(crate::fleet::peers::Peer {
            peer_id: "linked-source".into(),
            server_id: "source".into(),
            name: "Source".into(),
            url: format!("http://{source_addr}"),
            token: "peer-token".into(),
            device_id: "collector-login".into(),
            transport_key: None,
            transport_min_version: 1,
            added_ms: 1,
            last_seen_ms: Some(crate::tasks::domain::now_ms()),
            // Simulate a healthy link whose capability cache predates the upgrade.
            capabilities: vec![crate::fleet::home::CAPABILITY.into()],
            manifest: None,
            unauthorized: false,
        })
        .await;
    let addr = serve(collector).await;
    let (mut client, _) = connect(addr, &bearer()).await.unwrap();
    next_json(&mut client).await;
    send_text(&mut client, r#"{"t":"subscribe_home","home":{"overview":true,"sources":[{"peer_id":"linked-source","grant_id":"grant"}]}}"#).await;
    assert_eq!(next_json(&mut client).await["home"], true);
    let mut topics = BTreeSet::new();
    for _ in 0..4 {
        let frame = next_json(&mut client).await;
        let topic = frame["t"].as_str().unwrap().to_owned();
        let source = frame["source_id"].as_str().unwrap().to_owned();
        assert_eq!(frame["snapshot"], true);
        if topic == "home_overview" {
            assert!(frame.get("overview").is_some());
            assert!(frame.get("fresh").is_some());
            assert!(frame.get("tasks").is_none());
        } else {
            assert_eq!(topic, "home");
            assert!(frame.get("overview").is_none());
        }
        topics.insert((source, topic));
    }
    assert_eq!(
        topics,
        BTreeSet::from([
            ("source".into(), "home".into()),
            ("collector".into(), "home".into()),
            ("source".into(), "home_overview".into()),
            ("collector".into(), "home_overview".into()),
        ])
    );
    source.task_events.send(task_update(1)).unwrap();
    let delta = next_json(&mut client).await;
    assert_eq!(delta["source_id"], "source");
    assert_eq!(delta["tasks"][0]["task_id"], "task-1");
    assert_eq!(delta["snapshot"], false);
}

#[tokio::test]
async fn history_rpc_returns_scoped_errors_and_keeps_the_socket_alive() {
    let state = test_state("admin", vec![test_device("phone", TOKEN)]);
    let source_id = state.config.server_id.clone();
    let addr = serve(state).await;
    let (mut client, _) = connect(addr, &bearer()).await.unwrap();
    next_json(&mut client).await;
    send_text(&mut client, r#"{"t":"history_request","request":{"request_id":"read-1","asid":"missing","operation":"snapshot"}}"#).await;
    let frame = next_json(&mut client).await;
    assert_eq!(frame["t"], "history_response");
    assert_eq!(frame["request_id"], "read-1");
    assert_eq!(frame["source_id"], source_id);
    assert_eq!(frame["asid"], "missing");
    assert!(frame["status"].as_u64().unwrap() >= 400);
    send_text(&mut client, r#"{"t":"ping"}"#).await;
    assert_eq!(next_json(&mut client).await["t"], "pong");
}

#[tokio::test]
async fn peer_cannot_use_history_rpc_to_read_private_conversations() {
    let state = test_state("admin", vec![test_peer_device("reader", TOKEN)]);
    let addr = serve(state).await;
    let (mut client, _) = connect(addr, &bearer()).await.unwrap();
    next_json(&mut client).await;
    send_text(&mut client, r#"{"t":"history_request","request":{"request_id":"read-1","asid":"private","operation":"earlier"}}"#).await;
    assert_eq!(next_json(&mut client).await["code"], "peer_forbidden");
}

#[tokio::test]
async fn overview_resync_replays_only_its_snapshot_without_restarting_tasks() {
    let state = test_state("admin", vec![test_device("phone", TOKEN)]);
    let source_id = state.config.server_id.clone();
    let addr = serve(state).await;
    let (mut client, _) = connect(addr, &bearer()).await.unwrap();
    next_json(&mut client).await;
    send_text(
        &mut client,
        r#"{"t":"subscribe_home","home":{"overview":true,"overview_sections":true}}"#,
    )
    .await;
    assert_eq!(next_json(&mut client).await["home"], true);
    let mut original = Value::Null;
    for _ in 0..2 {
        let frame = next_json(&mut client).await;
        if frame["t"] == "home_overview" {
            original = frame;
        }
    }
    assert!(!original.is_null());
    send_text(
        &mut client,
        &json!({"t":"resync_home_overview","source_id":source_id}).to_string(),
    )
    .await;
    let replay = next_json(&mut client).await;
    assert_eq!(replay, original);
    send_text(&mut client, r#"{"t":"ping"}"#).await;
    assert_eq!(next_json(&mut client).await["t"], "pong");
}

#[test]
fn composite_provider_child_identity_survives_socket_frames() {
    let id = format!("thread:provider:cursor:{}%3Atask%0Achild", "a".repeat(160));
    for frame in [
        serde_json::json!({"t":"subscribe","asid":id}),
        serde_json::json!({"t":"history_request","request":{"request_id":"read-child","asid":id,"operation":"window"}}),
    ] {
        assert!(ClientFrame::parse(&frame.to_string()).is_ok());
    }
    assert!(validate_asid(&"x".repeat(MAX_ASID_BYTES + 1)).is_err());
    assert!(validate_asid("child\ncontrol").is_err());
}

fn orchestration_update(rev: u64) -> crate::orchestration::events::OrchestrationEvent {
    crate::orchestration::events::OrchestrationEvent::Updated(
        crate::orchestration::events::OrchestrationUpdated {
            run_id: "o_1".into(),
            rev,
            view: json!({ "rev": rev, "mao_phase": "coding" }),
        },
    )
}

const ORCHESTRATION_RESYNC: &str = r#"{"t":"resync","asid":"","orchestrations":true}"#;

/// Subscribes an App socket to everything plus orchestrations, reading the
/// acknowledgements: `subscribed`, then the resync that has it read the runs.
async fn subscribe_orchestrations(client: &mut Client) {
    assert_eq!(next_json(client).await["t"], "hello");
    send_text(client, r#"{"t":"subscribe_all"}"#).await;
    assert_eq!(next_json(client).await["t"], "subscribed");
    send_text(client, r#"{"t":"subscribe_orchestrations"}"#).await;
    assert_eq!(next_text(client).await.unwrap(), ORCHESTRATION_RESYNC);
}

#[tokio::test]
async fn orchestration_frames_reach_only_connections_that_subscribed() {
    let state = test_state(
        "admin",
        vec![
            test_device("phone-1", TOKEN),
            crate::test_support::test_peer_device("coding-1", "peer-token"),
        ],
    );
    let events = state.orchestration_events.clone();
    let addr = serve(state).await;
    let (mut a, _) = connect(addr, &bearer()).await.unwrap();
    assert_eq!(next_json(&mut a).await["t"], "hello");
    send_text(&mut a, r#"{"t":"subscribe_all"}"#).await;
    assert_eq!(next_json(&mut a).await["t"], "subscribed");
    let (mut b, _) = connect(addr, &bearer()).await.unwrap();
    subscribe_orchestrations(&mut b).await;
    // A peer may not subscribe to everything; it asks for tasks and runs.
    let peer_bearer = vec![("authorization", "Bearer peer-token".to_owned())];
    let (mut peer, _) = connect(addr, &peer_bearer).await.unwrap();
    assert_eq!(next_json(&mut peer).await["t"], "hello");
    send_text(&mut peer, r#"{"t":"subscribe_tasks"}"#).await;
    assert_eq!(next_json(&mut peer).await["t"], "subscribed");
    send_text(&mut peer, r#"{"t":"subscribe_orchestrations"}"#).await;
    send_text(&mut peer, r#"{"t":"ping"}"#).await;
    // No acknowledgement, no close: the pong is the peer's next frame.
    assert_eq!(next_json(&mut peer).await, json!({ "t": "pong" }));

    events.send(orchestration_update(7)).unwrap();
    assert_eq!(
        next_text(&mut b).await.unwrap(),
        r#"{"t":"orchestration","seq":7,"event":"orchestration.updated","data":{"run_id":"o_1","rev":7,"view":{"mao_phase":"coding","rev":7}}}"#
    );
    for (name, client) in [("subscribe_all only", &mut a), ("peer", &mut peer)] {
        assert!(
            tokio::time::timeout(Duration::from_millis(200), next_text(client))
                .await
                .is_err(),
            "{name} must not receive orchestration frames"
        );
    }
}

#[tokio::test]
async fn a_lagging_orchestration_subscriber_is_told_to_resync() {
    let state = test_state("admin", vec![test_device("phone-1", TOKEN)]);
    let events = state.orchestration_events.clone();
    let addr = serve(state).await;
    let (mut client, _) = connect(addr, &bearer()).await.unwrap();
    subscribe_orchestrations(&mut client).await;

    // Sent without yielding, so the socket's receiver overflows before it
    // reads anything.
    let overflow = crate::orchestration::events::CAPACITY as u64 + 8;
    for rev in 1..=overflow {
        events.send(orchestration_update(rev)).unwrap();
    }
    assert_eq!(next_text(&mut client).await.unwrap(), ORCHESTRATION_RESYNC);
    // What is still buffered follows, oldest first.
    let next = next_json(&mut client).await;
    assert_eq!(next["t"], "orchestration");
    assert!(next["seq"].as_u64().unwrap() > 8);
}

#[tokio::test]
async fn settings_change_reaches_subscribed_connections() {
    use tower::ServiceExt as _;
    let state = test_state("admin", vec![test_device("phone-1", TOKEN)]);
    let addr = serve(state.clone()).await;
    let (mut client, _) = connect(addr, &bearer()).await.unwrap();
    subscribe_orchestrations(&mut client).await;

    let put = |body: Value| {
        let state = state.clone();
        async move {
            let request = axum::http::Request::builder()
                .method("PUT")
                .uri("/api/orchestrations/settings")
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap();
            let response = crate::orchestration::mount(Router::new())
                .with_state(state)
                .oneshot(request)
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
    };
    put(json!({"enabled": true, "agent_pool": [{"agent": "codex"}]})).await;
    assert_eq!(
        next_text(&mut client).await.unwrap(),
        r#"{"t":"orchestration","seq":1,"event":"orchestration.settings","data":{"rev":1,"enabled":true,"shepherd_pool":[],"agent_pool":[{"agent":"codex"}]}}"#
    );

    // Nothing changes, so nothing is sent: the pong is the next frame.
    put(json!({"enabled": true})).await;
    send_text(&mut client, r#"{"t":"ping"}"#).await;
    assert_eq!(next_json(&mut client).await, json!({ "t": "pong" }));
}
