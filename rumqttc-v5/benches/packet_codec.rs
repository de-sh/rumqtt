/// Micro-benchmarks for the MQTT 5.0 packet encode/decode hot path.
///
/// Run with:
///   cargo bench -p rumqttc-v5-next --bench packet_codec
///
/// Compare two revisions:
///   cargo bench -p rumqttc-v5-next --bench packet_codec -- --save-baseline before
///   # make changes
///   cargo bench -p rumqttc-v5-next --bench packet_codec -- --baseline before
use bytes::{Buf, Bytes, BytesMut};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use rumqttc::mqttbytes::QoS;
use rumqttc::mqttbytes::v5::{Filter, Packet, Publish, PublishProperties, Subscribe};

// ── helpers ───────────────────────────────────────────────────────────────────

fn encoded_publishes(count: usize, payload_size: usize) -> BytesMut {
    let mut buf = BytesMut::with_capacity(count * (payload_size + 48));
    for i in 0..count {
        let mut p = Publish::new("sensor/temperature/zone1", QoS::AtLeastOnce, vec![0xAB_u8; payload_size], None);
        p.pkid = u16::try_from(i % 65535 + 1).unwrap();
        p.write(&mut buf).unwrap();
    }
    buf
}

// ── publish encode (no properties) ───────────────────────────────────────────

fn bench_publish_encode(c: &mut Criterion) {
    let mut group = c.benchmark_group("v5/publish_encode");

    for payload_size in [64usize, 256, 1024, 4096] {
        group.throughput(Throughput::Bytes(payload_size as u64));
        group.bench_with_input(
            BenchmarkId::from_parameter(format!("{payload_size}B")),
            &payload_size,
            |b, &sz| {
                let payload = Bytes::from(vec![0xAB_u8; sz]);
                let mut buf = BytesMut::with_capacity(sz + 64);
                b.iter(|| {
                    buf.clear();
                    let mut p = Publish::new("sensor/temperature/zone1", QoS::AtLeastOnce, payload.clone(), None);
                    p.pkid = 1;
                    p.write(&mut buf).unwrap();
                    std::hint::black_box(buf.len());
                });
            },
        );
    }
    group.finish();
}

// ── publish encode with properties ───────────────────────────────────────────

fn bench_publish_encode_with_properties(c: &mut Criterion) {
    let mut group = c.benchmark_group("v5/publish_encode_with_props");
    let payload_size = 256;
    group.throughput(Throughput::Bytes(payload_size as u64));

    group.bench_function("256B_content_type", |b| {
        let payload = Bytes::from(vec![0xAB_u8; payload_size]);
        let props = PublishProperties {
            content_type: Some("application/json".to_string()),
            ..Default::default()
        };
        let mut buf = BytesMut::with_capacity(payload_size + 64);
        b.iter(|| {
            buf.clear();
            let mut p = Publish::new("sensor/temperature/zone1", QoS::AtLeastOnce, payload.clone(), None);
            p.pkid = 1;
            p.properties = Some(props.clone());
            p.write(&mut buf).unwrap();
            std::hint::black_box(buf.len());
        });
    });
    group.finish();
}

// ── publish decode ────────────────────────────────────────────────────────────

fn bench_publish_decode(c: &mut Criterion) {
    let mut group = c.benchmark_group("v5/publish_decode");

    for payload_size in [64usize, 256, 1024, 4096] {
        group.throughput(Throughput::Bytes(payload_size as u64));
        let wire = {
            let mut buf = BytesMut::with_capacity(payload_size + 64);
            let mut p = Publish::new("sensor/temperature/zone1", QoS::AtLeastOnce, vec![0xAB_u8; payload_size], None);
            p.pkid = 42;
            p.write(&mut buf).unwrap();
            buf
        };

        group.bench_with_input(
            BenchmarkId::from_parameter(format!("{payload_size}B")),
            &wire,
            |b, wire| {
                b.iter(|| {
                    let mut buf = wire.clone();
                    let pkt = Packet::read(&mut buf, None).unwrap();
                    std::hint::black_box(pkt);
                });
            },
        );
    }
    group.finish();
}

// ── batch decode throughput ───────────────────────────────────────────────────

fn bench_batch_decode(c: &mut Criterion) {
    let mut group = c.benchmark_group("v5/batch_decode");
    let count = 1_000;

    for payload_size in [64usize, 1024] {
        let encoded = encoded_publishes(count, payload_size);
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(
            BenchmarkId::from_parameter(format!("{count}pkts_{payload_size}B")),
            &encoded,
            |b, encoded| {
                b.iter(|| {
                    let mut buf = encoded.clone();
                    let mut decoded = 0usize;
                    while buf.has_remaining() {
                        let _ = Packet::read(&mut buf, None).unwrap();
                        decoded += 1;
                    }
                    std::hint::black_box(decoded);
                });
            },
        );
    }
    group.finish();
}

// ── subscribe encode ──────────────────────────────────────────────────────────

fn bench_subscribe_encode(c: &mut Criterion) {
    let mut group = c.benchmark_group("v5/subscribe_encode");
    group.throughput(Throughput::Elements(1));

    for topic_count in [1usize, 5, 20] {
        group.bench_with_input(
            BenchmarkId::from_parameter(format!("{topic_count}_topics")),
            &topic_count,
            |b, &n| {
                let filters: Vec<Filter> = (0..n)
                    .map(|i| Filter::new(format!("sensor/{i}"), QoS::AtLeastOnce))
                    .collect();
                let mut sub = Subscribe::new_many(filters, None);
                sub.pkid = 1;
                let mut buf = BytesMut::new();
                b.iter(|| {
                    buf.clear();
                    sub.write(&mut buf).unwrap();
                    std::hint::black_box(buf.len());
                });
            },
        );
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_publish_encode,
    bench_publish_encode_with_properties,
    bench_publish_decode,
    bench_batch_decode,
    bench_subscribe_encode,
);
criterion_main!(benches);
