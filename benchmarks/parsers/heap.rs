/// Heap-allocation profile for the v4 packet codec.
///
/// Build and run with dhat enabled:
///
///   cargo run --release --bin heap-profile --features dhat-heap
///
/// This writes `dhat-heap.json` which can be loaded at https://nnethercote.github.io/dh_view/dh_view.html
///
/// Without the feature flag the binary runs as a plain throughput check.

#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

use bytes::{Buf, BytesMut};
use rumqttc_v4::mqttbytes::{v4, QoS};
use rumqttc_v4::Packet;

mod common;

fn main() {
    #[cfg(feature = "dhat-heap")]
    let _profiler = dhat::Profiler::new_heap();

    let count = 100_000;
    let payload_size = 256;

    // --- encode ---
    let packets = generate_packets(count, payload_size);
    let mut buf = BytesMut::with_capacity(count * (payload_size + 64));
    for p in &packets {
        p.write(&mut buf).unwrap();
    }

    // --- decode ---
    let mut decoded = 0usize;
    while buf.has_remaining() {
        let _ = Packet::read(&mut buf, 64 * 1024).unwrap();
        decoded += 1;
    }
    std::hint::black_box(decoded);

    println!("encode+decode: {} packets × {}B payload", count, payload_size);
}

fn generate_packets(count: usize, payload_size: usize) -> Vec<v4::Publish> {
    (0..count)
        .map(|i| {
            let mut p = v4::Publish::new("sensor/temp", QoS::AtLeastOnce, vec![0xAB; payload_size]);
            p.pkid = u16::try_from(i % 65535 + 1).unwrap();
            p
        })
        .collect()
}
