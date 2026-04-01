#!/usr/bin/env bash
# Run all profiling scenarios and collect output.
#
# Prerequisites:
#   - A running MQTT broker on localhost:1883 (start simplerouter first)
#   - Rust toolchain with the workspace built
#
# Usage:
#   # 1. Start the simple broker in another terminal:
#   #    cargo run --profile profiling -p simplerouter --bin simplerouter
#   #
#   # 2. Run this script:
#   #    bash benchmarks/scripts/profile.sh
#
# Output (in benchmarks/profiles/):
#   bench-*.svg       — CPU flamegraphs (open in browser)
#   bench-*.pb        — pprof protobuf  (go tool pprof <bin> bench.pb)
#   dhat-heap.json    — heap profile    (open at https://nnethercote.github.io/dh_view/dh_view.html)

set -euo pipefail

ROOT=$(git rev-parse --show-toplevel)
cd "$ROOT"

OUT="$ROOT/benchmarks/profiles"
mkdir -p "$OUT"

PROFILE="profiling"

echo "==> Building benchmarks with profile=$PROFILE ..."
cargo build --profile "$PROFILE" -p benchmarks 2>&1 | tail -5

BIN_DIR="$ROOT/target/$PROFILE"

run_bench() {
    local bin=$1
    local label=$2
    echo ""
    echo "--- Running $label ---"
    "$BIN_DIR/$bin" && {
        # Move any profile output produced by the binary into $OUT
        for f in bench*.pb bench*.svg dhat-heap.json; do
            [ -f "$ROOT/$f" ] && mv "$ROOT/$f" "$OUT/${bin}-${f}" && \
                echo "  Saved $OUT/${bin}-${f}"
        done
    }
}

run_bench rumqttsync   "sync client (QoS 1, 1M msgs)"
run_bench rumqttasync  "async client (QoS 1, 1M msgs)"
run_bench rumqttasyncqos0 "async client (QoS 0, 1M msgs)"
run_bench rumqttv5bench   "v5 async client (QoS 1, 1M msgs)"

echo ""
echo "==> CPU Flamegraphs"
ls "$OUT"/*.svg 2>/dev/null && echo "  Open the .svg files above in a browser."

echo ""
echo "==> Heap profile"
if [ -f "$OUT/heap_profile-dhat-heap.json" ]; then
    echo "  Open $OUT/heap_profile-dhat-heap.json at:"
    echo "  https://nnethercote.github.io/dh_view/dh_view.html"
else
    echo "  Run heap_profile separately (requires broker on localhost:1883):"
    echo "    $BIN_DIR/heap_profile"
    echo "  Then open the resulting dhat-heap.json in the dhat viewer."
fi
