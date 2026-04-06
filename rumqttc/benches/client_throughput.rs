/// Benchmark: async publish throughput and per-message heap allocations.
///
/// # Throughput (`publish_qos0`)
///
/// Measures how fast `AsyncClient::publish()` can enqueue messages onto the
/// request channel when the eventloop is draining them.
///
/// # Heap allocations (`heap_alloc`)
///
/// Uses dhat as the global allocator to count every heap allocation during a
/// fixed 10 000-message run.  The dhat `Profiler` is scoped tightly around
/// the publish loop, so criterion setup and warmup allocations are excluded.
///
/// Run:
///   cargo bench -p rumqttc --bench client_throughput -- heap_alloc
///
/// Output: `dhat-heap-<scenario>.json` in the current directory.
/// Open at: https://nnethercote.github.io/dh_view/dh_view.html
///
/// Key signal: look for call stacks with exactly 10 000 blocks — those are
/// per-message allocations.  1–5 block entries are one-time setup costs.
///
/// # Design
///
/// A single TCP connection is reused across all benchmark iterations. Opening
/// a fresh connection per iteration would exhaust the ~16 k ephemeral port
/// range before the measurement phase ends.
///
/// The loopback broker runs as a tokio task on the **same** single-threaded
/// runtime as the driver and publisher. It drains TCP immediately whenever
/// the driver yields — no cross-thread wakeup, no scheduling jitter — making
/// TCP effectively a blackhole and shifting the bottleneck to the eventloop.
///
/// # Running
///
///   cargo bench -p rumqttc --bench client_throughput
///
/// # Flamegraph profiling
///
/// Uses samply (macOS system profiler, no Xcode required); install once:
///   cargo install samply
///
///   CARGO_PROFILE_BENCH_DEBUG=2 CARGO_PROFILE_BENCH_STRIP=none \
///   CARGO_PROFILE_BENCH_LTO=false \
///   cargo bench -p rumqttc --bench client_throughput --no-run
///
///   samply record ./target/release/deps/client_throughput-<hash> --bench
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

use std::{os::unix::io::AsRawFd, time::Duration};

use bytes::{Buf, BytesMut};
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    runtime::Builder as RuntimeBuilder,
    sync::{mpsc, oneshot, watch},
    task,
};

const HEAP_MSGS: u64 = 10_000;
const BATCH: u64 = 1_000;

// ---- MQTT helpers ---------------------------------------------------------

/// Decode MQTT variable-length remaining-length field.
/// Returns `(length, bytes_consumed)` or `None` if the buffer is too short.
fn decode_remaining_len(buf: &[u8]) -> Option<(usize, usize)> {
    let mut multiplier = 1usize;
    let mut value = 0usize;
    for (i, &byte) in buf.iter().take(4).enumerate() {
        value += (byte as usize & 0x7F) * multiplier;
        multiplier *= 128;
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

/// Encode MQTT variable-length remaining-length into a 4-byte stack buffer.
/// Returns `(buf, bytes_used)`.
fn encode_remaining_len(mut len: usize) -> ([u8; 4], usize) {
    let mut buf = [0u8; 4];
    let mut i = 0;
    loop {
        let mut byte = (len & 0x7F) as u8;
        len >>= 7;
        if len > 0 {
            byte |= 0x80;
        }
        buf[i] = byte;
        i += 1;
        if len == 0 {
            break;
        }
    }
    (buf, i)
}

/// Build a raw MQTT v4 QoS-0 PUBLISH packet with a 1-byte topic "b".
fn make_qos0_publish(payload_size: usize) -> Vec<u8> {
    let topic = b"b";
    let remaining = 2 + topic.len() + payload_size;
    let (rem_bytes, rem_len) = encode_remaining_len(remaining);
    let mut pkt = Vec::with_capacity(1 + rem_len + remaining);
    pkt.push(0x30); // PUBLISH, QoS 0
    pkt.extend_from_slice(&rem_bytes[..rem_len]);
    pkt.extend_from_slice(&(topic.len() as u16).to_be_bytes());
    pkt.extend_from_slice(topic);
    pkt.extend(std::iter::repeat(0xABu8).take(payload_size));
    pkt
}

// ---- Socket helpers -------------------------------------------------------

fn set_socket_buffers(fd: std::os::unix::io::RawFd) {
    let buf_size: libc::c_int = 4 * 1024 * 1024;
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            &buf_size as *const _ as *const libc::c_void,
            std::mem::size_of_val(&buf_size) as libc::socklen_t,
        );
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &buf_size as *const _ as *const libc::c_void,
            std::mem::size_of_val(&buf_size) as libc::socklen_t,
        );
    }
}

// ---- Broker implementations -----------------------------------------------

/// QoS-0 loopback broker: sends CONNACK, then drains all TCP bytes.
async fn loopback_broker(listener: TcpListener) {
    let (stream, _) = listener.accept().await.unwrap();
    set_socket_buffers(stream.as_raw_fd());

    let mut stream = stream;
    let mut buf = [0u8; 256];
    stream.read(&mut buf).await.unwrap();
    stream.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();

    let mut drain = [0u8; 65536];
    loop {
        match stream.read(&mut drain).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

/// QoS-1 loopback broker: parses incoming PUBLISH packets and sends PUBACKs.
///
/// Processes a stream of MQTT v4 PUBLISH QoS-1 packets, extracts each packet
/// identifier, and immediately returns a PUBACK so the eventloop's inflight
/// window keeps advancing.  PUBACKs are batched per read to reduce write syscalls.
async fn loopback_broker_qos1(listener: TcpListener) {
    let (stream, _) = listener.accept().await.unwrap();
    set_socket_buffers(stream.as_raw_fd());

    let (mut reader, mut writer) = stream.into_split();

    // Read CONNECT packet (fits in 256 bytes for our bench client-id)
    let mut connect_buf = [0u8; 256];
    reader.read(&mut connect_buf).await.unwrap();
    writer.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();

    let mut rbuf = BytesMut::with_capacity(65536);
    let mut wbuf = BytesMut::with_capacity(4096);

    loop {
        let n = reader.read_buf(&mut rbuf).await.unwrap_or(0);
        if n == 0 {
            break;
        }

        // Process all complete packets in the buffer
        loop {
            if rbuf.len() < 2 {
                break;
            }
            let header = rbuf[0];
            let packet_type = (header & 0xF0) >> 4;
            let qos = (header >> 1) & 0x03;

            let Some((rem_len, varint_len)) = decode_remaining_len(&rbuf[1..]) else {
                break;
            };
            let total = 1 + varint_len + rem_len;
            if rbuf.len() < total {
                break;
            }

            if packet_type == 3 && qos == 1 {
                // PUBLISH QoS 1 — variable header: topic_len(2) + topic + pkid(2)
                let vh = 1 + varint_len;
                let topic_len = u16::from_be_bytes([rbuf[vh], rbuf[vh + 1]]) as usize;
                let pkid_off = vh + 2 + topic_len;
                let pkid = u16::from_be_bytes([rbuf[pkid_off], rbuf[pkid_off + 1]]);
                // PUBACK: type=4, remaining=2, pkid
                wbuf.extend_from_slice(&[0x40, 0x02, (pkid >> 8) as u8, (pkid & 0xFF) as u8]);
            }

            rbuf.advance(total);
        }

        if !wbuf.is_empty() {
            if writer.write_all(&wbuf).await.is_err() {
                break;
            }
            wbuf.clear();
        }
    }
}

/// MQTT v5 QoS-0 loopback broker: sends a v5-format CONNACK, then drains.
///
/// v5 CONNACK differs from v4 by having a properties-length byte (0 = no props).
async fn loopback_broker_v5(listener: TcpListener) {
    let (stream, _) = listener.accept().await.unwrap();
    set_socket_buffers(stream.as_raw_fd());

    let mut stream = stream;
    let mut buf = [0u8; 256];
    stream.read(&mut buf).await.unwrap();
    // v5 CONNACK: [0x20, remaining=3, session_present=0, reason_code=0, props_len=0]
    stream.write_all(&[0x20, 0x03, 0x00, 0x00, 0x00]).await.unwrap();

    let mut drain = [0u8; 65536];
    loop {
        match stream.read(&mut drain).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

/// Receive-path loopback broker: on each trigger sends N pre-built QoS-0 PUBLISH packets.
async fn loopback_broker_receive(
    listener: TcpListener,
    mut start_rx: mpsc::UnboundedReceiver<(Vec<u8>, u64)>,
) {
    let (stream, _) = listener.accept().await.unwrap();
    set_socket_buffers(stream.as_raw_fd());

    let (mut reader, mut writer) = stream.into_split();
    let mut buf = [0u8; 256];
    reader.read(&mut buf).await.unwrap();
    writer.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();

    // Drain any incoming bytes from the client (PINGs, etc.)
    task::spawn(async move {
        let mut drain = [0u8; 65536];
        loop {
            match reader.read(&mut drain).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });

    while let Some((pkt, n)) = start_rx.recv().await {
        for _ in 0..n {
            if writer.write_all(&pkt).await.is_err() {
                return;
            }
        }
    }
}

// ---- Setup / teardown helpers ---------------------------------------------

fn setup_loopback(
    rt: &tokio::runtime::Runtime,
) -> (AsyncClient, task::JoinHandle<()>, task::JoinHandle<()>) {
    rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let broker = task::spawn(loopback_broker(listener));

        let mut opts = MqttOptions::new("bench", "127.0.0.1", port);
        opts.set_inflight(100);
        let (client, mut eventloop) = AsyncClient::new(opts, 256);

        let (conn_tx, conn_rx) = oneshot::channel::<()>();
        let driver = task::spawn(async move {
            let mut conn_tx = Some(conn_tx);
            loop {
                let Ok(event) = eventloop.poll().await else {
                    break;
                };
                if let Event::Incoming(Packet::ConnAck(_)) = event {
                    if let Some(tx) = conn_tx.take() {
                        let _ = tx.send(());
                    }
                }
            }
        });

        conn_rx.await.unwrap();
        (client, driver, broker)
    })
}

fn setup_loopback_qos1(
    rt: &tokio::runtime::Runtime,
) -> (AsyncClient, task::JoinHandle<()>, task::JoinHandle<()>) {
    rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let broker = task::spawn(loopback_broker_qos1(listener));

        let mut opts = MqttOptions::new("bench-qos1", "127.0.0.1", port);
        opts.set_inflight(100);
        let (client, mut eventloop) = AsyncClient::new(opts, 256);

        let (conn_tx, conn_rx) = oneshot::channel::<()>();
        let driver = task::spawn(async move {
            let mut conn_tx = Some(conn_tx);
            loop {
                let Ok(event) = eventloop.poll().await else {
                    break;
                };
                if let Event::Incoming(Packet::ConnAck(_)) = event {
                    if let Some(tx) = conn_tx.take() {
                        let _ = tx.send(());
                    }
                }
            }
        });

        conn_rx.await.unwrap();
        (client, driver, broker)
    })
}

fn setup_loopback_v5(
    rt: &tokio::runtime::Runtime,
) -> (
    rumqttc::v5::AsyncClient,
    task::JoinHandle<()>,
    task::JoinHandle<()>,
) {
    rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let broker = task::spawn(loopback_broker_v5(listener));

        let opts = rumqttc::v5::MqttOptions::new("bench-v5", "127.0.0.1", port);
        let (client, mut eventloop) = rumqttc::v5::AsyncClient::new(opts, 256);

        let (conn_tx, conn_rx) = oneshot::channel::<()>();
        let driver = task::spawn(async move {
            let mut conn_tx = Some(conn_tx);
            loop {
                match eventloop.poll().await {
                    Ok(_) => {
                        // First successful event is always ConnAck
                        if let Some(tx) = conn_tx.take() {
                            let _ = tx.send(());
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        conn_rx.await.unwrap();
        (client, driver, broker)
    })
}

/// Holds handles for the receive-path loopback.
struct ReceiveLoopback {
    /// Keep alive to prevent the request channel from closing (which would stop the eventloop).
    _client: AsyncClient,
    /// Send `(packet_bytes, count)` to trigger a burst from the broker.
    start_tx: mpsc::UnboundedSender<(Vec<u8>, u64)>,
    /// Cumulative count of `Event::Incoming(Publish)` seen by the driver.
    count_rx: watch::Receiver<u64>,
    driver: task::JoinHandle<()>,
    broker: task::JoinHandle<()>,
}

fn setup_loopback_receive(rt: &tokio::runtime::Runtime) -> ReceiveLoopback {
    rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let (start_tx, start_rx) = mpsc::unbounded_channel::<(Vec<u8>, u64)>();
        let broker = task::spawn(loopback_broker_receive(listener, start_rx));

        let opts = MqttOptions::new("bench-rx", "127.0.0.1", port);
        let (client, mut eventloop) = AsyncClient::new(opts, 256);

        let (count_tx, count_rx) = watch::channel(0u64);
        let (conn_tx, conn_rx) = oneshot::channel::<()>();

        let driver = task::spawn(async move {
            let mut conn_tx = Some(conn_tx);
            let mut n = 0u64;
            loop {
                let Ok(event) = eventloop.poll().await else {
                    break;
                };
                match event {
                    Event::Incoming(Packet::ConnAck(_)) => {
                        if let Some(tx) = conn_tx.take() {
                            let _ = tx.send(());
                        }
                    }
                    Event::Incoming(Packet::Publish(_)) => {
                        n += 1;
                        let _ = count_tx.send(n);
                    }
                    _ => {}
                }
            }
        });

        conn_rx.await.unwrap();
        ReceiveLoopback {
            _client: client,
            start_tx,
            count_rx,
            driver,
            broker,
        }
    })
}

fn teardown_loopback(
    rt: &tokio::runtime::Runtime,
    client: AsyncClient,
    driver: task::JoinHandle<()>,
    broker: task::JoinHandle<()>,
) {
    rt.block_on(async {
        drop(client);
        driver.abort();
        let _ = driver.await;
        let _ = broker.await;
    });
}

fn teardown_loopback_v5(
    rt: &tokio::runtime::Runtime,
    client: rumqttc::v5::AsyncClient,
    driver: task::JoinHandle<()>,
    broker: task::JoinHandle<()>,
) {
    rt.block_on(async {
        drop(client);
        driver.abort();
        let _ = driver.await;
        let _ = broker.await;
    });
}

// ---- Benchmark functions --------------------------------------------------

fn client_throughput(c: &mut Criterion) {
    let rt = RuntimeBuilder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let (client, driver, broker) = setup_loopback(&rt);

    let mut group = c.benchmark_group("publish_qos0");
    group.measurement_time(Duration::from_secs(15));

    for payload_size in [32usize, 100, 1024] {
        let payload = vec![0xABu8; payload_size];
        group.throughput(Throughput::Elements(BATCH));
        group.bench_with_input(
            BenchmarkId::new("payload_bytes", payload_size),
            &payload_size,
            |b, &_size| {
                b.to_async(&rt).iter(|| {
                    let c = client.clone();
                    let p = payload.clone();
                    async move {
                        for _ in 0..BATCH {
                            c.publish("bench/topic", QoS::AtMostOnce, false, p.clone())
                                .await
                                .unwrap();
                        }
                    }
                });
            },
        );
    }

    group.finish();
    teardown_loopback(&rt, client, driver, broker);
}

/// Heap allocation benchmark (QoS-0 and QoS-1, fresh payload and reused Bytes).
///
/// Uses dhat to count every heap allocation during a 10 000-message run.
/// Each scenario writes its own JSON file.  Run a single scenario with:
///   cargo bench -p rumqttc --bench client_throughput -- "heap_alloc/<name>"
///
/// Scenarios:
///   fresh       — QoS 0, new Vec<u8> payload per message (user-space worst case)
///   reused      — QoS 0, Bytes::clone per message (library floor)
///   qos1_fresh  — QoS 1, new Vec<u8> payload per message
///   qos1_reused — QoS 1, Bytes::clone per message
///
/// fresh vs reused     → isolates library overhead per QoS level
/// qos0 vs qos1        → shows inflight-table bookkeeping cost
fn heap_alloc(c: &mut Criterion) {
    let rt = RuntimeBuilder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Two persistent connections on the same runtime
    let (client_q0, driver_q0, broker_q0) = setup_loopback(&rt);
    let (client_q1, driver_q1, broker_q1) = setup_loopback_qos1(&rt);

    let mut group = c.benchmark_group("heap_alloc");
    // One sample: the dhat JSON is the artifact; timing here is secondary.
    group
        .warm_up_time(Duration::from_millis(1))
        .sample_size(10);
    group.throughput(Throughput::Elements(HEAP_MSGS));

    group.bench_function("fresh", |b| {
        b.iter_custom(|_iters| {
            let profiler = dhat::Profiler::builder()
                .file_name("dhat-heap-fresh.json")
                .build();
            let start = std::time::Instant::now();
            rt.block_on(async {
                for _ in 0..HEAP_MSGS {
                    client_q0
                        .publish("bench/topic", QoS::AtMostOnce, false, vec![0xABu8; 100])
                        .await
                        .unwrap();
                }
            });
            let elapsed = start.elapsed();
            drop(profiler);
            elapsed
        });
    });

    group.bench_function("reused", |b| {
        use bytes::Bytes;
        let payload = Bytes::from(vec![0xABu8; 100]);
        b.iter_custom(|_iters| {
            let profiler = dhat::Profiler::builder()
                .file_name("dhat-heap-reused.json")
                .build();
            let start = std::time::Instant::now();
            rt.block_on(async {
                for _ in 0..HEAP_MSGS {
                    client_q0
                        .publish("bench/topic", QoS::AtMostOnce, false, payload.clone())
                        .await
                        .unwrap();
                }
            });
            let elapsed = start.elapsed();
            drop(profiler);
            elapsed
        });
    });

    // QoS-1 scenarios: broker returns PUBACKs so the inflight window stays open.
    // The delta vs QoS-0 shows the per-message cost of pkid allocation and
    // insertion/removal from the inflight table.
    group.bench_function("qos1_fresh", |b| {
        b.iter_custom(|_iters| {
            let profiler = dhat::Profiler::builder()
                .file_name("dhat-heap-qos1-fresh.json")
                .build();
            let start = std::time::Instant::now();
            rt.block_on(async {
                for _ in 0..HEAP_MSGS {
                    client_q1
                        .publish("bench/topic", QoS::AtLeastOnce, false, vec![0xABu8; 100])
                        .await
                        .unwrap();
                }
            });
            let elapsed = start.elapsed();
            drop(profiler);
            elapsed
        });
    });

    group.bench_function("qos1_reused", |b| {
        use bytes::Bytes;
        let payload = Bytes::from(vec![0xABu8; 100]);
        b.iter_custom(|_iters| {
            let profiler = dhat::Profiler::builder()
                .file_name("dhat-heap-qos1-reused.json")
                .build();
            let start = std::time::Instant::now();
            rt.block_on(async {
                for _ in 0..HEAP_MSGS {
                    client_q1
                        .publish("bench/topic", QoS::AtLeastOnce, false, payload.clone())
                        .await
                        .unwrap();
                }
            });
            let elapsed = start.elapsed();
            drop(profiler);
            elapsed
        });
    });

    group.finish();
    teardown_loopback(&rt, client_q0, driver_q0, broker_q0);
    teardown_loopback(&rt, client_q1, driver_q1, broker_q1);
}

/// QoS-1 publish throughput: exercises inflight-window management and PUBACK handling.
///
/// The broker parses each PUBLISH, extracts the packet identifier, and returns
/// a PUBACK.  This measures the round-trip cost of the state machine that manages
/// the in-flight table — a codepath absent from the QoS-0 benchmark.
fn publish_qos1(c: &mut Criterion) {
    let rt = RuntimeBuilder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let (client, driver, broker) = setup_loopback_qos1(&rt);

    let mut group = c.benchmark_group("publish_qos1");
    group.measurement_time(Duration::from_secs(15));

    for payload_size in [32usize, 100, 1024] {
        let payload = vec![0xABu8; payload_size];
        group.throughput(Throughput::Elements(BATCH));
        group.bench_with_input(
            BenchmarkId::new("payload_bytes", payload_size),
            &payload_size,
            |b, &_size| {
                b.to_async(&rt).iter(|| {
                    let c = client.clone();
                    let p = payload.clone();
                    async move {
                        for _ in 0..BATCH {
                            c.publish("bench/topic", QoS::AtLeastOnce, false, p.clone())
                                .await
                                .unwrap();
                        }
                    }
                });
            },
        );
    }

    group.finish();
    teardown_loopback(&rt, client, driver, broker);
}

/// MQTT v5 QoS-0 publish throughput: isolates the v5 serialisation path.
///
/// Useful for comparing v5 vs v4 encoding overhead (e.g. properties header,
/// reason codes).  The broker sends a v5-format CONNACK and drains TCP.
fn v5_publish_qos0(c: &mut Criterion) {
    let rt = RuntimeBuilder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let (client, driver, broker) = setup_loopback_v5(&rt);

    let mut group = c.benchmark_group("v5_publish_qos0");
    group.measurement_time(Duration::from_secs(15));

    for payload_size in [32usize, 100, 1024] {
        let payload = vec![0xABu8; payload_size];
        group.throughput(Throughput::Elements(BATCH));
        group.bench_with_input(
            BenchmarkId::new("payload_bytes", payload_size),
            &payload_size,
            |b, &_size| {
                b.to_async(&rt).iter(|| {
                    let c = client.clone();
                    let p = payload.clone();
                    async move {
                        use rumqttc::v5::mqttbytes::QoS as QoSV5;
                        for _ in 0..BATCH {
                            c.publish("bench/topic", QoSV5::AtMostOnce, false, p.clone())
                                .await
                                .unwrap();
                        }
                    }
                });
            },
        );
    }

    group.finish();
    teardown_loopback_v5(&rt, client, driver, broker);
}

/// Receive-path throughput: measures how fast the eventloop delivers incoming PUBLISH events.
///
/// The broker blasts `BATCH` pre-built QoS-0 PUBLISH packets at the client per
/// iteration.  The driver counts `Event::Incoming(Packet::Publish)` events via a
/// watch channel.  Timing spans from trigger send to the final event receipt.
///
/// This is the first benchmark to exercise the inbound path:
///   TCP read → frame parser → event delivery
fn receive_qos0(c: &mut Criterion) {
    let rt = RuntimeBuilder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let mut loopback = setup_loopback_receive(&rt);

    let mut group = c.benchmark_group("receive_qos0");
    group.measurement_time(Duration::from_secs(15));

    for payload_size in [32usize, 100, 1024] {
        let pkt = make_qos0_publish(payload_size);
        group.throughput(Throughput::Elements(BATCH));
        group.bench_with_input(
            BenchmarkId::new("payload_bytes", payload_size),
            &payload_size,
            |b, &_| {
                b.iter_custom(|iters| {
                    // iter_custom must perform `iters` iterations and return total time.
                    // Each iteration = one BATCH of PUBLISH messages received.
                    let mut elapsed = std::time::Duration::ZERO;
                    for _ in 0..iters {
                        let pkt_clone = pkt.clone();
                        let base = *loopback.count_rx.borrow();
                        let target = base + BATCH;

                        let start = std::time::Instant::now();
                        rt.block_on(async {
                            loopback.start_tx.send((pkt_clone, BATCH)).unwrap();
                            loopback
                                .count_rx
                                .wait_for(|&n| n >= target)
                                .await
                                .unwrap();
                        });
                        elapsed += start.elapsed();
                    }
                    elapsed
                });
            },
        );
    }

    group.finish();

    rt.block_on(async {
        drop(loopback.start_tx);
        loopback.driver.abort();
        let _ = loopback.driver.await;
        let _ = loopback.broker.await;
    });
}

criterion_group!(
    benches,
    client_throughput,
    publish_qos1,
    v5_publish_qos0,
    receive_qos0,
    heap_alloc
);
criterion_main!(benches);
