use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task;

mod broker;

use broker::{Broker as TestBroker, ConnectBehavior};
use bytes::Bytes;
use rumqttc::mqttbytes::QoS;
use rumqttc::mqttbytes::v5::{ConnectProperties, DisconnectProperties, DisconnectReasonCode, LastWill, Packet, PublishProperties};
use rumqttc::{AsyncClient, ConnectAuth, Event, EventLoop, MqttOptions};

const ACK_TIMEOUT: Duration = Duration::from_secs(5);

async fn reserve_listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn drive(mut eventloop: EventLoop) -> task::JoinHandle<()> {
    task::spawn(async move {
        loop {
            if eventloop.poll().await.is_err() {
                return;
            }
        }
    })
}

fn accept() -> ConnectBehavior {
    ConnectBehavior::Accept { session_saved: false }
}

// ── publish_with_properties ──────────────────────────────────────────────────

#[tokio::test]
async fn publish_with_properties_is_received_by_broker() {
    let (listener, port) = reserve_listener().await;
    let (tx, rx) = tokio::sync::oneshot::channel::<Vec<u8>>();

    task::spawn(async move {
        let mut broker = TestBroker::from_listener(listener, accept()).await;
        if let Some(publish) = broker.read_publish().await {
            let _ = tx.send(publish.payload.to_vec());
        }
    });

    let mut opts = MqttOptions::new("pub-props", ("127.0.0.1", port));
    opts.set_keep_alive(60u16);
    let (client, eventloop) = AsyncClient::new(opts, 10);
    let _handle = drive(eventloop);

    let mut props = PublishProperties::default();
    props.content_type = Some("application/json".to_string());

    client
        .publish_with_properties(
            "hello/v5",
            QoS::AtMostOnce,
            false,
            b"v5-payload".as_ref(),
            props,
        )
        .await
        .unwrap();

    let payload = tokio::time::timeout(ACK_TIMEOUT, rx)
        .await
        .expect("broker should receive publish")
        .unwrap();
    assert_eq!(payload, b"v5-payload");
}

// ── publish_with_properties_tracked ─────────────────────────────────────────

#[tokio::test]
async fn publish_with_properties_tracked_resolves_after_puback() {
    let (listener, port) = reserve_listener().await;

    task::spawn(async move {
        let mut broker = TestBroker::from_listener(listener, accept()).await;
        let publish = broker.read_publish().await.unwrap();
        broker.ack(publish.pkid).await;
    });

    let mut opts = MqttOptions::new("pub-props-tracked", ("127.0.0.1", port));
    opts.set_keep_alive(60u16);
    let (client, eventloop) = AsyncClient::new(opts, 10);
    let _handle = drive(eventloop);

    let notice = client
        .publish_with_properties_tracked(
            "hello/tracked",
            QoS::AtLeastOnce,
            false,
            b"tracked".as_ref(),
            PublishProperties::default(),
        )
        .await
        .unwrap();

    tokio::time::timeout(ACK_TIMEOUT, notice.wait_async())
        .await
        .expect("notice should resolve")
        .expect("notice should be Ok");
}

// ── publish_bytes_with_properties ────────────────────────────────────────────

#[tokio::test]
async fn publish_bytes_with_properties_is_received_by_broker() {
    let (listener, port) = reserve_listener().await;
    let (tx, rx) = tokio::sync::oneshot::channel::<Vec<u8>>();

    task::spawn(async move {
        let mut broker = TestBroker::from_listener(listener, accept()).await;
        if let Some(publish) = broker.read_publish().await {
            let _ = tx.send(publish.payload.to_vec());
        }
    });

    let mut opts = MqttOptions::new("bytes-props", ("127.0.0.1", port));
    opts.set_keep_alive(60u16);
    let (client, eventloop) = AsyncClient::new(opts, 10);
    let _handle = drive(eventloop);

    client
        .publish_bytes_with_properties(
            "hello/bytes",
            QoS::AtMostOnce,
            false,
            Bytes::from_static(b"bytes-v5"),
            PublishProperties::default(),
        )
        .await
        .unwrap();

    let payload = tokio::time::timeout(ACK_TIMEOUT, rx)
        .await
        .expect("broker should receive publish")
        .unwrap();
    assert_eq!(payload, b"bytes-v5");
}

// ── broker sends QoS1 → client receives ─────────────────────────────────────

#[tokio::test]
async fn client_receives_qos1_publishes_from_broker() {
    let (listener, port) = reserve_listener().await;

    let opts = MqttOptions::new("recv-v5", ("127.0.0.1", port));
    let (_client, mut eventloop) = AsyncClient::new(opts, 10);

    task::spawn(async move {
        let mut broker = TestBroker::from_listener(listener, accept()).await;
        broker.spawn_publishes(3, QoS::AtLeastOnce, 0);
        for _ in 0..10 {
            broker.tick().await;
        }
    });

    let mut received = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let Ok(event) = tokio::time::timeout_at(deadline, eventloop.poll()).await else {
            break;
        };
        if let Ok(Event::Incoming(Packet::Publish(_))) = event {
            received += 1;
            if received >= 3 {
                break;
            }
        }
    }
    assert_eq!(received, 3);
}

// ── manual_ack ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn manual_ack_sends_puback_to_broker() {
    let (listener, port) = reserve_listener().await;
    let (puback_tx, puback_rx) = tokio::sync::oneshot::channel::<u16>();
    let puback_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(puback_tx)));

    let mut opts = MqttOptions::new("manual-ack-v5", ("127.0.0.1", port));
    opts.set_manual_acks(true);
    let (client, mut eventloop) = AsyncClient::new(opts, 10);

    task::spawn(async move {
        let mut broker = TestBroker::from_listener(listener, accept()).await;
        broker.spawn_publishes(1, QoS::AtLeastOnce, 0);
        loop {
            let event = broker.tick().await;
            if let Event::Incoming(Packet::PubAck(puback)) = event {
                let _ = puback_tx.lock().unwrap().take().unwrap().send(puback.pkid);
                break;
            }
        }
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let Ok(event) = tokio::time::timeout_at(deadline, eventloop.poll()).await else {
            panic!("timed out waiting for incoming publish");
        };
        if let Ok(Event::Incoming(Packet::Publish(publish))) = event {
            client.ack(&publish).await.unwrap();
            break;
        }
    }
    let _handle = drive(eventloop);

    let pkid = tokio::time::timeout(ACK_TIMEOUT, puback_rx)
        .await
        .expect("PUBACK should arrive before timeout")
        .unwrap();
    assert_eq!(pkid, 1);
}

// ── bad credentials ──────────────────────────────────────────────────────────

#[tokio::test]
async fn bad_credentials_return_connection_error() {
    let (listener, port) = reserve_listener().await;

    task::spawn(async move {
        let _broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::RefuseBadUserNamePassword,
        )
        .await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let mut opts = MqttOptions::new("bad-creds-v5", ("127.0.0.1", port));
    opts.set_credentials("user", "wrong");
    let (_client, mut eventloop) = AsyncClient::new(opts, 10);

    let result = tokio::time::timeout(Duration::from_secs(3), eventloop.poll()).await;
    assert!(
        matches!(result, Ok(Err(_))),
        "expected connection error, got {result:?}"
    );
}

// ── clean_start=false with session_present ───────────────────────────────────

#[tokio::test]
async fn clean_start_false_sees_session_present_in_connack() {
    let (listener, port) = reserve_listener().await;

    task::spawn(async move {
        let _broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept { session_saved: true },
        )
        .await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let mut opts = MqttOptions::new("persistent-v5", ("127.0.0.1", port));
    opts.set_clean_start(false);
    let (_client, mut eventloop) = AsyncClient::new(opts, 10);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let Ok(event) = tokio::time::timeout_at(deadline, eventloop.poll()).await else {
            panic!("timed out waiting for CONNACK");
        };
        if let Ok(Event::Incoming(Packet::ConnAck(connack))) = event {
            assert!(connack.session_present, "server should report session present");
            break;
        }
    }
}

// ── disconnect_with_properties ───────────────────────────────────────────────

#[tokio::test]
async fn disconnect_with_properties_closes_connection() {
    let (listener, port) = reserve_listener().await;

    task::spawn(async move {
        let _broker = TestBroker::from_listener(listener, accept()).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let opts = MqttOptions::new("disc-props", ("127.0.0.1", port));
    let (client, eventloop) = AsyncClient::new(opts, 10);
    let _handle = drive(eventloop);

    // Wait briefly for connection to establish then disconnect
    tokio::time::sleep(Duration::from_millis(100)).await;

    client
        .disconnect_with_properties(
            DisconnectReasonCode::NormalDisconnection,
            DisconnectProperties {
                session_expiry_interval: None,
                reason_string: None,
                user_properties: vec![],
                server_reference: None,
            },
        )
        .await
        .unwrap();
}

// ── MqttOptions v5 setters/getters ───────────────────────────────────────────

#[test]
fn mqttoptions_keep_alive_roundtrip() {
    let mut opts = MqttOptions::new("ka", "localhost");
    opts.set_keep_alive(45u16);
    assert_eq!(opts.keep_alive(), Duration::from_secs(45));
}

#[test]
fn mqttoptions_last_will_roundtrip() {
    let mut opts = MqttOptions::new("lwt", "localhost");
    assert!(opts.last_will().is_none());
    let will = LastWill::new("goodbye", b"bye".as_ref(), QoS::AtMostOnce, false, None);
    opts.set_last_will(will.clone());
    assert_eq!(opts.last_will(), Some(will));
}

#[test]
fn mqttoptions_clean_start_roundtrip() {
    let mut opts = MqttOptions::new("cs", "localhost");
    opts.set_clean_start(false);
    assert!(!opts.clean_start());
    opts.set_clean_start(true);
    assert!(opts.clean_start());
}

#[test]
fn mqttoptions_set_credentials_stores_auth() {
    let mut opts = MqttOptions::new("auth", "localhost");
    opts.set_credentials("alice", "secret");
    match opts.auth() {
        ConnectAuth::UsernamePassword { username, password } => {
            assert_eq!(username, "alice");
            assert_eq!(password.as_ref(), b"secret");
        }
        other => panic!("unexpected auth: {other:?}"),
    }
}

#[test]
fn mqttoptions_set_username_stores_auth() {
    let mut opts = MqttOptions::new("auth-u", "localhost");
    opts.set_username("bob");
    assert!(matches!(
        opts.auth(),
        ConnectAuth::Username { username } if username == "bob"
    ));
}

#[test]
fn mqttoptions_clear_auth_removes_credentials() {
    let mut opts = MqttOptions::new("auth-clear", "localhost");
    opts.set_credentials("alice", "secret");
    opts.clear_auth();
    assert!(matches!(opts.auth(), ConnectAuth::None));
}

#[test]
fn mqttoptions_manual_acks_roundtrip() {
    let mut opts = MqttOptions::new("ma", "localhost");
    assert!(!opts.manual_acks());
    opts.set_manual_acks(true);
    assert!(opts.manual_acks());
}

#[test]
fn mqttoptions_connect_properties_roundtrip() {
    let mut opts = MqttOptions::new("conn-props", "localhost");
    assert!(opts.connect_properties().is_none());
    let mut props = ConnectProperties::new();
    props.session_expiry_interval = Some(300);
    opts.set_connect_properties(props.clone());
    let stored = opts.connect_properties().unwrap();
    assert_eq!(stored.session_expiry_interval, Some(300));
}

#[test]
fn mqttoptions_set_session_expiry_interval() {
    let mut opts = MqttOptions::new("sei", "localhost");
    opts.set_session_expiry_interval(Some(600));
    let props = opts.connect_properties().unwrap();
    assert_eq!(props.session_expiry_interval, Some(600));
    // clear it
    opts.set_session_expiry_interval(None);
    let props = opts.connect_properties().unwrap();
    assert_eq!(props.session_expiry_interval, None);
}

#[test]
fn mqttoptions_set_receive_maximum() {
    let mut opts = MqttOptions::new("recv-max", "localhost");
    opts.set_receive_maximum(Some(100));
    let props = opts.connect_properties().unwrap();
    assert_eq!(props.receive_maximum, Some(100));
}

#[test]
fn mqttoptions_set_topic_alias_max() {
    let mut opts = MqttOptions::new("topic-alias", "localhost");
    opts.set_topic_alias_max(Some(10));
    let props = opts.connect_properties().unwrap();
    assert_eq!(props.topic_alias_max, Some(10));
}
