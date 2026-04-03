/// Benchmark: async publish throughput through a loopback broker.
///
/// Measures how fast `AsyncClient::publish()` can enqueue messages onto the
/// request channel when the eventloop is draining them.  This is the primary
/// path affected by the flume → tokio::sync::mpsc migration: flume allocates
/// an Arc<Hook> on every send that blocks, whereas tokio mpsc integrates waker
/// registration with the scheduler at zero allocation cost.
///
/// # Design
///
/// A single TCP connection is reused across all benchmark iterations.  Opening
/// a fresh connection per iteration would exhaust the ~16 k ephemeral port
/// range (49152-65535) before the measurement phase ends, producing
/// EADDRNOTAVAILABLE errors at ~16 k iterations.
///
/// The loopback broker runs as a tokio task on the **same** single-threaded
/// runtime as the driver and publisher.  Because it is co-scheduled, it drains
/// TCP immediately whenever the driver yields — no cross-thread wakeup, no
/// scheduling jitter.  TCP never builds backpressure, making it effectively a
/// blackhole and shifting the bottleneck to the channel itself.
///
/// (Previous design ran the broker on a dedicated OS thread with its own
/// runtime.  That caused 75 % of profiled samples to land in kernel kqueue
/// wait because the cross-thread TCP drain lagged behind the driver writes.)
///
/// # Running
///
/// Standard benchmark (statistical report only):
///   cargo bench -p rumqttc --bench channel_throughput
///
/// # Flamegraph profiling
///
/// Uses samply, which uses the macOS system profiling API (no Xcode required)
/// and perf on Linux. Install once: cargo install samply
///
/// Build the bench binary with debug info and without LTO/strip, then record:
///   CARGO_PROFILE_BENCH_DEBUG=2 CARGO_PROFILE_BENCH_STRIP=none \
///   CARGO_PROFILE_BENCH_LTO=false \
///   cargo bench -p rumqttc --bench channel_throughput --no-run
///
///   samply record ./target/release/deps/channel_throughput-<hash> --bench
///
/// samply opens an interactive flamegraph in the browser when the run ends.
///
/// Note: cargo-flamegraph is not suitable on macOS without full Xcode —
/// it calls xctrace which requires Xcode even though dtrace is available.
use std::os::unix::io::AsRawFd;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    runtime::Builder as RuntimeBuilder,
    sync::oneshot,
    task,
};

/// Minimal loopback broker: accepts one connection, bumps socket buffers to
/// 4 MB so the driver can always write without blocking (TCP as a blackhole),
/// sends ConnAck, then drains until the client disconnects (EOF).
///
/// The large socket buffers ensure the driver task never stalls on a full TCP
/// send buffer during the measurement window.  At ~60 bytes/message and 1000
/// messages per iteration the driver writes at most ~60 KB per iteration, well
/// within the 4 MB headroom.  The broker's drain loop therefore only runs
/// between measurement iterations, contributing zero noise to the timings.
async fn loopback_broker(listener: TcpListener) {
    let (stream, _) = listener.accept().await.unwrap();

    // Set 4 MB send/receive buffers on both ends of the loopback connection.
    // This prevents the driver's TCP writes from ever blocking during the
    // benchmark, keeping the broker task out of the measurement hot path.
    let raw = stream.as_raw_fd();
    let buf_size: libc::c_int = 4 * 1024 * 1024;
    unsafe {
        libc::setsockopt(
            raw,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            &buf_size as *const _ as *const libc::c_void,
            std::mem::size_of_val(&buf_size) as libc::socklen_t,
        );
        libc::setsockopt(
            raw,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &buf_size as *const _ as *const libc::c_void,
            std::mem::size_of_val(&buf_size) as libc::socklen_t,
        );
    }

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

fn channel_throughput(c: &mut Criterion) {
    let rt = RuntimeBuilder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // All setup inside one block_on so the listener, broker task, driver task,
    // and client are all owned by the same runtime context.
    let (client, driver, broker) = rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // Broker as a task on the same runtime: drains TCP at the same
        // cooperative-scheduling granularity as the driver writes, so TCP
        // never becomes the bottleneck.
        let broker = task::spawn(loopback_broker(listener));

        let mut opts = MqttOptions::new("bench", "127.0.0.1", port);
        opts.set_inflight(100);
        let (client, mut eventloop) = AsyncClient::new(opts, 256);

        // Drive the EventLoop, signalling once the ConnAck is received.
        let (conn_tx, conn_rx) = oneshot::channel::<()>();
        let driver = task::spawn(async move {
            let mut conn_tx = Some(conn_tx);
            loop {
                match eventloop.poll().await {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => {
                        if let Some(tx) = conn_tx.take() {
                            let _ = tx.send(());
                        }
                    }
                    Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        conn_rx.await.unwrap();
        (client, driver, broker)
    });

    let mut group = c.benchmark_group("publish_qos0");
    group.measurement_time(Duration::from_secs(15));

    for payload_size in [32usize, 100, 1024] {
        // Precompute payload outside iter so allocation is not measured.
        let payload = vec![0xABu8; payload_size];
        group.throughput(Throughput::Elements(1000));
        group.bench_with_input(
            BenchmarkId::new("payload_bytes", payload_size),
            &payload_size,
            |b, &_size| {
                b.to_async(&rt).iter(|| {
                    let c = client.clone();
                    let p = payload.clone();
                    async move {
                        for _ in 0..1000 {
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

    // EventLoop holds its own requests_tx clone, so dropping the client alone
    // does not close the channel.  Abort the driver so its TcpStream is dropped
    // (TCP FIN sent); the broker sees EOF and exits cleanly.
    rt.block_on(async {
        drop(client);
        driver.abort();
        let _ = driver.await;
        let _ = broker.await;
    });
}

criterion_group!(benches, channel_throughput);
criterion_main!(benches);
