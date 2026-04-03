/// Benchmark: async publish throughput through a loopback broker.
///
/// Measures how fast `AsyncClient::publish()` can enqueue messages onto the
/// request channel when the eventloop is draining them.  This is the primary
/// path affected by the flume → tokio::sync::mpsc migration: flume allocates
/// an Arc<Hook> on every send that blocks, whereas tokio mpsc integrates waker
/// registration with the scheduler at zero allocation cost.
///
/// Run with:
///   cargo bench -p rumqttc --bench channel_throughput
use std::time::Duration;

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use rumqttc::{AsyncClient, MqttOptions, QoS};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::oneshot,
    task,
    time::sleep,
};

/// Minimal loopback broker: binds on an OS-assigned port, sends ConnAck, then
/// drains all incoming data until the client disconnects.
async fn loopback_broker(ready_tx: oneshot::Sender<u16>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let _ = ready_tx.send(port);

    let (mut stream, _) = listener.accept().await.unwrap();

    let mut buf = [0u8; 256];
    stream.read(&mut buf).await.unwrap();
    stream.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();

    let mut drain = [0u8; 8192];
    loop {
        match stream.read(&mut drain).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

async fn bench_publish(messages: usize, payload_size: usize) {
    let (ready_tx, ready_rx) = oneshot::channel();
    let _broker = task::spawn(loopback_broker(ready_tx));
    let port = ready_rx.await.unwrap();

    let mut opts = MqttOptions::new("bench", "127.0.0.1", port);
    opts.set_inflight(100);
    let (client, mut eventloop) = AsyncClient::new(opts, 256);

    let _driver = task::spawn(async move {
        loop {
            if eventloop.poll().await.is_err() {
                break;
            }
        }
    });

    // Wait for connection
    sleep(Duration::from_millis(100)).await;

    let payload = vec![0xABu8; payload_size];
    for _ in 0..messages {
        client
            .publish("bench/topic", QoS::AtMostOnce, false, payload.clone())
            .await
            .unwrap();
    }
}

fn channel_throughput(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let mut group = c.benchmark_group("publish_qos0");

    for payload_size in [32usize, 100, 1024] {
        group.throughput(Throughput::Elements(1000));
        group.bench_with_input(
            BenchmarkId::new("payload_bytes", payload_size),
            &payload_size,
            |b, &size| {
                b.to_async(&rt).iter(|| bench_publish(1000, size));
            },
        );
    }

    group.finish();
}

criterion_group!(benches, channel_throughput);
criterion_main!(benches);
