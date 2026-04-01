use pprof::{ProfilerGuard, protos::Message};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Write;

/// Write a pprof protobuf file (viewable with `go tool pprof`) and an SVG
/// flamegraph next to it.  `name` should end in `.pb`, e.g. `"bench.pb"`.
pub fn profile(name: &str, guard: &ProfilerGuard) {
    if let Ok(report) = guard.report().build() {
        // pprof protobuf — open with: go tool pprof <binary> bench.pb
        let mut file = File::create(name).unwrap();
        let profile = report.pprof().unwrap();
        let mut content = Vec::new();
        profile.encode(&mut content).unwrap();
        file.write_all(&content).unwrap();

        // SVG flamegraph — open directly in a browser
        let svg_name = name.replace(".pb", ".svg");
        let svg_file = File::create(&svg_name).unwrap();
        report.flamegraph(svg_file).unwrap();
        println!("CPU flamegraph  → {svg_name}");
        println!("pprof protobuf  → {name}  (go tool pprof <binary> {name})");
    }
}

#[derive(Serialize, Deserialize)]
pub struct Print {
    pub id: String,
    pub messages: usize,
    pub payload_size: usize,
    pub throughput: usize,
}
