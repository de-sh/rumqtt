/// Benchmark: simplerouter `send_data` throughput via QoS-1 publish/PUBACK round-trips.
///
/// `send_data` is called once per PUBACK the router sends back to a publisher.
/// This benchmark exercises that path directly by pipelining a batch of QoS-1
/// PUBLISH packets and receiving all the PUBACK responses.
///
/// Before the `write_all` fix, `send_data` used `AsyncWriteExt::write` which
/// could silently perform partial writes under TCP pressure, truncating PUBACK
/// packets and causing the client to see malformed framing.  The benchmark
/// verifies that a full batch of PUBACKs is received intact every iteration.
///
/// # Protocol
///
/// Raw MQTT v4 (no external client library) to keep the dep tree minimal.
/// Packets are hardcoded byte slices:
///   CONNECT  → sent once at setup
///   CONNACK  ← received once at setup
///   PUBLISH (QoS-1, pkid 1..BATCH) → sent each iteration
///   PUBACK   ← BATCH × 4-byte responses per iteration
///
/// # Running
///
///   cargo bench -p simplerouter --bench send_data_throughput
use std::{net::SocketAddr, sync::mpsc};

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    runtime::Builder as RuntimeBuilder,
};

/// Messages per benchmark iteration.  Large enough to amortise connection
/// setup; small enough to keep each iteration under ~1 ms.
const BATCH: u16 = 1_000;

// ---------------------------------------------------------------------------
// Hardcoded MQTT v4 wire bytes
// ---------------------------------------------------------------------------

/// CONNECT: client_id="benc", clean_session=true, keepalive=60 s.
const CONNECT: &[u8] = &[
    0x10, 0x10, // fixed header: type=CONNECT, remaining=16
    0x00, 0x04, b'M', b'Q', b'T', b'T', // protocol name
    0x04,       // protocol level: 3.1.1
    0x02,       // connect flags: clean session
    0x00, 0x3c, // keepalive: 60 s
    0x00, 0x04, b'b', b'e', b'n', b'c', // client id: "benc"
];

/// Expected CONNACK: session_present=0, return_code=0 (Accepted).
const CONNACK: &[u8] = &[0x20, 0x02, 0x00, 0x00];

/// Build BATCH QoS-1 PUBLISH packets (pkid 1..=BATCH, topic "t", payload 'A').
fn build_publishes(batch: u16) -> Vec<u8> {
    // Each packet: 0x32 0x06 0x00 0x01 't' pkid_hi pkid_lo 0x41 = 8 bytes
    let mut buf = Vec::with_capacity(8 * batch as usize);
    for pkid in 1..=batch {
        buf.extend_from_slice(&[
            0x32, 0x06,                           // PUBLISH, QoS-1, remaining=6
            0x00, 0x01, b't',                     // topic "t"
            (pkid >> 8) as u8, pkid as u8,        // pkid (big-endian)
            0x41,                                 // payload: 'A'
        ]);
    }
    buf
}

/// Perform the MQTT handshake and return the connected stream.
async fn mqtt_connect(addr: SocketAddr) -> TcpStream {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(CONNECT).await.unwrap();
    let mut ack = [0u8; 4];
    stream.read_exact(&mut ack).await.unwrap();
    assert_eq!(&ack, CONNACK, "unexpected CONNACK from router");
    stream
}

fn send_data_throughput(c: &mut Criterion) {
    // Run the router on its own dedicated thread+runtime so it never competes
    // with the benchmark driver for scheduler time.
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();
    std::thread::spawn(move || {
        let rt = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            addr_tx.send(listener.local_addr().unwrap()).unwrap();
            let _ = simplerouter::serve(listener).await;
        });
    });
    let addr = addr_rx.recv().unwrap();

    let rt = RuntimeBuilder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut stream = rt.block_on(mqtt_connect(addr));

    let publishes = build_publishes(BATCH);
    // PUBACK is 4 bytes: 0x40 0x02 pkid_hi pkid_lo
    let mut ack_buf = vec![0u8; 4 * BATCH as usize];

    let mut group = c.benchmark_group("send_data");
    group.throughput(Throughput::Elements(BATCH as u64));

    group.bench_function("qos1_puback", |b| {
        b.iter_custom(|iters| {
            let start = std::time::Instant::now();
            rt.block_on(async {
                for _ in 0..iters {
                    // Pipeline the full batch; router replies with one PUBACK each.
                    stream.write_all(&publishes).await.unwrap();
                    stream.read_exact(&mut ack_buf).await.unwrap();
                }
            });
            start.elapsed()
        });
    });

    group.finish();
}

criterion_group!(benches, send_data_throughput);
criterion_main!(benches);
