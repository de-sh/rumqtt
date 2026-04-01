use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task;

mod broker;

use broker::Broker as TestBroker;
use bytes::Bytes;
use rumqttc::mqttbytes::QoS;
use rumqttc::mqttbytes::v4::Packet;
use rumqttc::{AsyncClient, ConnectAuth, Event, EventLoop, LastWill, MqttOptions};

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

// ── publish_tracked ──────────────────────────────────────────────────────────

#[tokio::test]
async fn publish_tracked_notice_resolves_after_puback() {
    let (listener, port) = reserve_listener().await;

    task::spawn(async move {
        let mut broker = TestBroker::from_listener(listener, 0, false).await;
        let publish = broker.read_publish().await.unwrap();
        broker.ack(publish.pkid).await;
    });

    let mut opts = MqttOptions::new("tracked-pub", ("127.0.0.1", port));
    opts.set_keep_alive(60u16);
    let (client, eventloop) = AsyncClient::new(opts, 10);
    let _handle = drive(eventloop);

    let notice = client
        .publish_tracked("hello/world", QoS::AtLeastOnce, false, b"ping".as_ref())
        .await
        .unwrap();

    tokio::time::timeout(ACK_TIMEOUT, notice.wait_async())
        .await
        .expect("notice should resolve before timeout")
        .expect("notice should be Ok");
}

// ── publish_bytes ────────────────────────────────────────────────────────────

#[tokio::test]
async fn publish_bytes_is_received_by_broker() {
    let (listener, port) = reserve_listener().await;
    let (tx, rx) = tokio::sync::oneshot::channel::<Vec<u8>>();

    task::spawn(async move {
        let mut broker = TestBroker::from_listener(listener, 0, false).await;
        if let Some(publish) = broker.read_publish().await {
            let _ = tx.send(publish.payload.to_vec());
        }
    });

    let mut opts = MqttOptions::new("bytes-pub", ("127.0.0.1", port));
    opts.set_keep_alive(60u16);
    let (client, eventloop) = AsyncClient::new(opts, 10);
    let _handle = drive(eventloop);

    client
        .publish_bytes(
            "hello/bytes",
            QoS::AtMostOnce,
            false,
            Bytes::from_static(b"bytes-payload"),
        )
        .await
        .unwrap();

    let payload = tokio::time::timeout(ACK_TIMEOUT, rx)
        .await
        .expect("broker should receive publish before timeout")
        .unwrap();
    assert_eq!(payload, b"bytes-payload");
}

#[tokio::test]
async fn publish_bytes_tracked_notice_resolves_after_puback() {
    let (listener, port) = reserve_listener().await;

    task::spawn(async move {
        let mut broker = TestBroker::from_listener(listener, 0, false).await;
        let publish = broker.read_publish().await.unwrap();
        broker.ack(publish.pkid).await;
    });

    let mut opts = MqttOptions::new("bytes-tracked", ("127.0.0.1", port));
    opts.set_keep_alive(60u16);
    let (client, eventloop) = AsyncClient::new(opts, 10);
    let _handle = drive(eventloop);

    let notice = client
        .publish_bytes_tracked(
            "hello/bytes",
            QoS::AtLeastOnce,
            false,
            Bytes::from_static(b"tracked-bytes"),
        )
        .await
        .unwrap();

    tokio::time::timeout(ACK_TIMEOUT, notice.wait_async())
        .await
        .expect("notice should resolve before timeout")
        .expect("notice should be Ok");
}

// ── broker → client publish flow ─────────────────────────────────────────────

#[tokio::test]
async fn client_receives_qos1_publishes_from_broker() {
    let (listener, port) = reserve_listener().await;

    let opts = MqttOptions::new("recv-qos1", ("127.0.0.1", port));
    let (_client, mut eventloop) = AsyncClient::new(opts, 10);

    // spawn broker: use tick() to drive outgoing publishes to the client
    task::spawn(async move {
        let mut broker = TestBroker::from_listener(listener, 0, false).await;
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

    let mut opts = MqttOptions::new("manual-ack", ("127.0.0.1", port));
    opts.set_manual_acks(true);
    let (client, mut eventloop) = AsyncClient::new(opts, 10);

    // Broker: use tick() to push the publish, then wait for PUBACK
    task::spawn(async move {
        let mut broker = TestBroker::from_listener(listener, 0, false).await;
        broker.spawn_publishes(1, QoS::AtLeastOnce, 0);
        // tick until we see the PUBACK come in from the client
        loop {
            use rumqttc::Event;
            let event = broker.tick().await;
            if let Event::Incoming(Packet::PubAck(puback)) = event {
                let _ = puback_tx.lock().unwrap().take().unwrap().send(puback.pkid);
                break;
            }
        }
    });

    // Client: drive eventloop until we receive the Publish, then ack it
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
    // keep driving so the PUBACK is flushed to the broker
    let _handle = drive(eventloop);

    let pkid = tokio::time::timeout(ACK_TIMEOUT, puback_rx)
        .await
        .expect("PUBACK should arrive before timeout")
        .unwrap();
    assert_eq!(pkid, 1);
}

// ── bad credentials ──────────────────────────────────────────────────────────

#[tokio::test]
async fn bad_credentials_return_connection_refused_error() {
    let (listener, port) = reserve_listener().await;

    task::spawn(async move {
        // connack code 1 = BadUserNamePassword
        let _broker = TestBroker::from_listener(listener, 1, false).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let mut opts = MqttOptions::new("bad-creds", ("127.0.0.1", port));
    opts.set_credentials("user", "wrongpassword");
    let (_client, mut eventloop) = AsyncClient::new(opts, 10);

    let result = tokio::time::timeout(Duration::from_secs(3), eventloop.poll()).await;
    assert!(
        matches!(result, Ok(Err(_))),
        "expected a connection error, got {result:?}"
    );
}

// ── clean_session=false reports session_present ───────────────────────────────

#[tokio::test]
async fn clean_session_false_sees_session_present_in_connack() {
    let (listener, port) = reserve_listener().await;

    task::spawn(async move {
        // session_saved=true → CONNACK with session_present when clean_session=false
        let _broker = TestBroker::from_listener(listener, 0, true).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let mut opts = MqttOptions::new("persistent", ("127.0.0.1", port));
    opts.set_clean_session(false);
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

// ── MqttOptions setters/getters ───────────────────────────────────────────────

#[test]
fn mqttoptions_keep_alive_roundtrip() {
    let mut opts = MqttOptions::new("ka", "localhost");
    opts.set_keep_alive(30u16);
    assert_eq!(opts.keep_alive(), Duration::from_secs(30));
}

#[test]
fn mqttoptions_inflight_roundtrip() {
    let mut opts = MqttOptions::new("inf", "localhost");
    opts.set_inflight(5);
    assert_eq!(opts.inflight(), 5);
}

#[test]
fn mqttoptions_clean_session_roundtrip() {
    let mut opts = MqttOptions::new("cs", "localhost");
    opts.set_clean_session(false);
    assert!(!opts.clean_session());
    opts.set_clean_session(true);
    assert!(opts.clean_session());
}

#[test]
fn mqttoptions_last_will_roundtrip() {
    let mut opts = MqttOptions::new("lwt", "localhost");
    assert!(opts.last_will().is_none());
    let will = LastWill::new("goodbye", b"bye".as_ref(), QoS::AtMostOnce, false);
    opts.set_last_will(will.clone());
    assert_eq!(opts.last_will(), Some(will));
}

#[test]
fn mqttoptions_manual_acks_roundtrip() {
    let mut opts = MqttOptions::new("ma", "localhost");
    assert!(!opts.manual_acks());
    opts.set_manual_acks(true);
    assert!(opts.manual_acks());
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
fn mqttoptions_set_max_packet_size() {
    let mut opts = MqttOptions::new("pkt", "localhost");
    opts.set_max_packet_size(512 * 1024, 512 * 1024);
    assert_eq!(opts.max_packet_size(), 512 * 1024);
}

#[test]
fn mqttoptions_request_channel_capacity_roundtrip() {
    let mut opts = MqttOptions::new("cap", "localhost");
    opts.set_request_channel_capacity(50);
    assert_eq!(opts.request_channel_capacity(), 50);
}
