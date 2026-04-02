# Heap profiling guide for rumqttc

This guide explains how to measure per-message heap allocation cost in rumqttc,
how to read and interpret the output, and what patterns to look for when
identifying performance opportunities.  It was written from the experience of
the April 2026 profiling round documented in `perf-2026-04.md`.

---

## Overview

The goal of heap profiling is to answer: **how many bytes and how many heap
allocations does each MQTT publish require?**

Rather than measuring total throughput (msg/s), heap profiling counts every
individual `malloc` call and attributes it to the exact line of source code
that triggered it.  This makes it possible to find allocations that happen
once per message, distinguish them from one-time setup costs, and evaluate
fixes precisely.

The tool used here is **dhat** (Dynamic Heap Analysis Tool), which instruments
every allocation via a custom global allocator.  Unlike valgrind/massif, dhat
runs natively at near-release speed and produces structured JSON that can be
explored interactively in a browser.

---

## 1. Build setup

### Why `--profile profiling`?

`--release` sets `strip = true` by default, which removes symbol names from
the binary.  dhat's output would then show raw addresses instead of function
names, making the output unreadable.

A dedicated profile preserves debug symbols while keeping all release
optimisations:

```toml
# Cargo.toml (workspace root)
[profile.profiling]
inherits = "release"
debug = 1        # line-level debug info
strip = false    # keep symbol names
```

Always build with `--profile profiling` for any profiling work.  The `debug`
and `release` profiles both produce misleading results (too slow or no symbols).

### Enabling dhat

dhat is installed as the **global allocator**, which means it intercepts every
`malloc` / `free` in the entire process.  The benchmark binary does this at the
top of `main`:

```rust
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;
```

And creates a `Profiler` guard that writes the output file on drop:

```rust
let profiler = dhat::Profiler::builder()
    .file_name("dhat-heap-qos1_fresh.json")
    .build();

// ... run the benchmark ...

drop(profiler); // writes the JSON
```

The profiler guard must be dropped **after** all the work is done, or the
output will be incomplete.

---

## 2. The broker (simplerouter)

The benchmark needs a running MQTT broker.  We use `simplerouter`, a minimal
in-process loopback broker in `benchmarks/simplerouter/`.  It is kept
intentionally simple: it accepts connections, responds to CONNECT with CONNACK,
and returns PUBACK for every QoS-1 PUBLISH.

**Known limitation:** simplerouter used to send PUBACK for QoS-0 publishes
(pkid = 0), which caused the client to error and reconnect, inflating QoS-0
numbers.  This was fixed in April 2026 — see `perf-2026-04.md` Finding 5.

Start it before running any benchmark:

```sh
cargo build --profile profiling -p simplerouter
./target/profiling/simplerouter &
```

It listens on `localhost:1883` by default.

---

## 3. Running the benchmark

The benchmark binary is `benchmarks/clients/heap_profile.rs`.  It selects a
scenario via the `SCENARIO` environment variable:

```sh
cargo build --profile profiling -p benchmarks --bin heap_profile

# run one scenario
SCENARIO=qos1_fresh ./target/profiling/heap_profile

# run all scenarios back-to-back
for s in qos1_fresh qos1_reused qos0_fresh qos0_reused backpressure; do
  SCENARIO=$s ./target/profiling/heap_profile
done
```

Each run writes a separate `dhat-heap-<scenario>.json` in the current directory.

### The five scenarios

| Scenario | Description |
|---|---|
| `qos1_fresh` | New `Vec<u8>` payload + `&str` topic per message — worst case / original baseline |
| `qos1_reused` | Pre-built arc-backed `Bytes` payload + `ValidatedTopic` — realistic reuse pattern |
| `qos0_fresh` | QoS-0, new `Vec<u8>` per message — no inflight table |
| `qos0_reused` | QoS-0, reused `Bytes` — steady-state API floor |
| `backpressure` | QoS-1 reused, `cap=10` < `inflight=100` — tests async channel wait cost |

The `qos1_reused` scenario is the most useful baseline: it represents a real
application that publishes the same logical payload to many topics (e.g. IoT
broadcast).

---

## 4. Reading dhat output

Open the JSON file at **<https://nnethercote.github.io/dh_view/dh_view.html>**
(the dhat viewer).  Upload the file using the button on the page.

### The summary line

The terminal prints a summary immediately after the benchmark:

```
dhat: Total:     492,639 bytes in 20,042 blocks
dhat: At t-gmax:  74,836 bytes in    175 blocks
dhat: At t-end:   14,405 bytes in     16 blocks
```

| Field | Meaning |
|---|---|
| `Total` | Cumulative bytes and allocations for the whole run |
| `At t-gmax` | Live bytes at the point of peak heap usage |
| `At t-end` | Still-live bytes when the profiler dropped (leaked or long-lived) |

**The `Total` line is the primary metric.**  Dividing by the message count (10 000)
gives bytes per message.  Comparing `Total` across scenarios shows how much each
code change or usage pattern contributes.

### The dhat viewer — tree view

The left panel shows all allocation sites as a tree of call stacks.  Click any
node to expand it.  By default sites are sorted by **Total bytes** (highest
first) — this is usually the right starting point.

The top-bar tabs switch between:

| Tab | Shows |
|---|---|
| Total bytes | All bytes ever allocated (best for hot-path analysis) |
| Total blocks | All allocations ever made (identifies high-frequency small allocs) |
| At t-gmax | Peak live allocation (identifies memory footprint) |
| At t-end | Live at exit (identifies leaks or long-lived objects) |

For per-message analysis, **Total bytes** and **Total blocks** are the most
useful.

### Reading an allocation entry

Each leaf in the tree shows:

```
[100B × 10,000 blocks]  heap_profile::run::{closure}
                         vec::from_elem  ← vec![0u8; 100]
```

The `100B × 10,000` pattern immediately flags a **per-message** allocation: the
benchmark sends 10 000 messages, so any site with exactly 10 000 blocks is hot.

Sites with 1–4 blocks are one-time setup costs (channel init, connection buffers,
state machine pre-allocation, etc.).

### Identifying per-message vs setup

Rule of thumb:

| Block count | Category |
|---|---|
| == 10 000 | Hot path — one allocation per message |
| 1–20 | One-time setup cost |
| 2–5 × inflight (100–500) | Inflight tracking (grows with message rate) |
| ≈ connection count | Reconnect overhead (should be 1 for stable benchmarks) |

---

## 5. What to look for

### Pattern 1 — Large per-message blocks (user-space data)

```
100B × 10,000   vec![0u8; PAYLOAD_SIZE]
```

This is the application allocating the payload buffer every iteration.  It is
not a library bug, but it inflates all metrics.  The fix at the application
level is to pre-allocate a `Bytes` once, promote it to arc-backed with one
clone, then clone cheaply per message.

**How to tell it's user-space:** the call stack goes through the benchmark's
inner loop (`heap_profile::run::{closure}`) rather than through rumqttc.

### Pattern 2 — `Box<Shared>` per message (Bytes promotion)

```
24B × 10,000   bytes::shallow_clone_vec
               Bytes::clone
               Publish::clone
               outgoing_publish_with_notice  ← state.rs:572
```

`Bytes` lazily promotes from vec-backed to arc-backed on the **first** `.clone()`
call.  In the inflight table, `publish.clone()` triggers this for both the topic
and payload fields.

The fix:
- For the **payload**: pass a `Bytes` via `publish_bytes` that is already
  arc-backed (see Scenario B above).
- For the **topic**: requires a new `publish_raw_bytes(Bytes, QoS, bool, Bytes)`
  API that stores the topic `Bytes` directly, skipping the `String → Bytes`
  conversion in `Publish::from_bytes`.  Not yet implemented.

**How to tell:** the call stack always passes through `bytes::shallow_clone_vec`
and then `Publish::clone` inside `state.rs`.

### Pattern 3 — String allocation per message (topic conversion)

```
18B × 10,000   str::to_owned
               PublishTopic::from::<&str>
               client::handle_publish::{closure}
```

Every call to `client.publish("topic/string", ...)` with a `&str` allocates a
new `String` (18 bytes for `"hello/heap/profile"`).  Use `ValidatedTopic::new()`
once before the loop, then `.clone()` it — each clone is still a `String::clone()`
(same 18B), but you avoid re-validation.

The true fix (zero per-message cost for the topic) requires the raw-Bytes API
described in Pattern 2.

### Pattern 4 — Channel block growth

```
2848B × 4 blocks   tokio::sync::mpsc::block::Block::new
                   find_block
                   Tx::push
```

Tokio's bounded mpsc channel uses a linked list of fixed-size blocks.  It
allocates a new block when the current one is full.  With 10 000 messages and
a typical block capacity of ~100 slots, expect 4–10 block allocations total.
This is not per-message — it grows at O(messages / block_size).

Under backpressure (cap < inflight), the number of block allocations may
increase slightly if the list grows further.  This is acceptable.

### Pattern 5 — Per-reconnect setup overhead

```
8192B × N blocks   BytesMut::with_capacity (write buffer)
8192B × N blocks   BytesMut::with_capacity (read buffer)
256B  × N blocks   tokio::runtime::io::scheduled_io::ScheduledIo
```

If `N` is large (> 2–3), the benchmark experienced repeated reconnects.
Common causes:
- Broker bugs (e.g., the old simplerouter PUBACK-for-QoS-0 issue)
- Inflight table collision with `cap < 1`
- Network timeout too short for the host

Each reconnect allocates two 8192-byte `BytesMut` buffers (codec read + write
frames), a `ScheduledIo` for the TCP socket, and a DNS task.  In a healthy run,
you should see exactly **1** of each.

### Pattern 6 — `Box<Sleep>` per poll (Finding 1)

```
112B × N   Box<Sleep>::pin
           EventLoop::poll::{closure}
```

Before Finding 1 was applied, the eventloop re-allocated `Pin<Box<Sleep>>` on
every call to `poll()` for the network timeout.  The fix caches the `Sleep`
across polls.

If you see this pattern with a large N equal to the number of poll() calls,
the cache is not working as expected.  The 75 instances in QoS-0 drain
scenarios come from the post-completion polling loop and are benchmark overhead,
not production code.

---

## 6. Comparing scenarios — the spreadsheet approach

After running all scenarios, extract the summary numbers:

```sh
for s in qos1_fresh qos1_reused qos0_fresh qos0_reused backpressure; do
  echo -n "$s: "
  SCENARIO=$s ./target/profiling/heap_profile 2>&1 | grep "dhat: Total"
done
```

Build a table:

| Scenario | Total bytes | Total blocks | Bytes/msg | Blocks/msg |
|---|---:|---:|---:|---:|
| `qos1_fresh` | 1,731,441 | 40,037 | 173 | 4.0 |
| `qos1_reused` | 492,639 | 20,042 | 49 | 2.0 |
| `backpressure` | 484,253 | 20,043 | 48 | 2.0 |

Interpretation:
- `qos1_fresh` vs `qos1_reused`: how much is user-space allocation vs library
  overhead
- `qos1_reused` vs `backpressure`: whether the blocked-send path allocates
- `qos0_reused` per-message sites: the absolute floor with the current API

The "setup cost" (one-time allocations for the connection, state machine, etc.)
can be estimated from the `qos0_reused` total minus `18B × 10,000` (the only
known per-message allocation in that scenario).

---

## 7. Scripted extraction from JSON

When the totals alone are not enough, parse the raw JSON to rank allocation
sites by bytes:

```python
import json

with open("dhat-heap-qos1_reused.json") as f:
    d = json.load(f)

ftbl = d["ftbl"]
entries = []
for p in d["pps"]:
    tb = p.get("tb", 0)          # total bytes
    tbk = p.get("tbk", 0)        # total blocks
    frames = [ftbl[i] for i in p.get("fs", [])[:5]]
    entries.append((tb, tbk, frames))

entries.sort(reverse=True)
for tb, tbk, frames in entries[:10]:
    bpm = tb // max(tbk, 1)
    print(f"{tb:>10,} B  {tbk:>7,} blocks  ({bpm} B/block)")
    for f in frames[1:4]:          # skip the alloc::alloc frame
        print(f"    {f.split(': ', 1)[-1][:90]}")
    print()
```

Key fields in the JSON:

| Field | Type | Meaning |
|---|---|---|
| `tb` | int | Total bytes allocated at this site (lifetime sum) |
| `tbk` | int | Total blocks (allocation count) |
| `mb` | int | Max live bytes (peak simultaneously-live at this site) |
| `eb` | int | End bytes (still live at program exit) |
| `fs` | int[] | Frame indices into `ftbl` (innermost first) |
| `ftbl` | str[] | Frame table: `"0xADDR: function (file:line)"` |

---

## 8. Common mistakes

**Forgetting to set channel capacity = inflight.**
With the old `AsyncClient::new(opts, 10)` (cap=10) and `inflight=100`, the
channel fills up instantly.  Every `send().await` for flume allocated
`Arc<Hook> + Box<Mutex>` (~68 bytes) per blocked send.  This made the channel
look like the hottest site in the profile, obscuring every other finding.
Always set `cap >= inflight` when the goal is to measure the publish path
rather than backpressure.

**Allocating inside the hot loop in the benchmark.**
`vec![0u8; N]` and `"topic".to_owned()` inside the publish loop add per-message
allocations that have nothing to do with the library.  Use the `qos1_reused`
scenario (or mirror it in your own test) to isolate library cost.

**Comparing total bytes across different payload sizes.**
If payload is 4096 bytes and you allocate a new `Vec` each loop, the total is
dominated by the payload.  To compare fairly, always use the same payload size
and the same `PAYLOAD_SIZE` constant, or use pre-built `Bytes` to eliminate
the payload cost from the comparison.

**Using `--release` instead of `--profile profiling`.**
Release binaries have stripped symbols.  The dhat output will show hex
addresses (`0x1001a2b34`) rather than function names, making the call stacks
unreadable.

**Running without a broker.**
Without simplerouter running, the eventloop immediately errors and reconnects
in a tight loop.  The dhat output is then dominated by connection setup
allocations (BytesMut buffers, DNS tasks, etc.) rather than publish-path
allocations.

---

## 9. Workflow summary

```
1. Start simplerouter
   ./target/profiling/simplerouter &

2. Build
   cargo build --profile profiling -p benchmarks --bin heap_profile

3. Run scenarios
   for s in qos1_fresh qos1_reused backpressure; do
     SCENARIO=$s ./target/profiling/heap_profile
   done

4. Quick scan — read terminal summary
   Total bytes / 10,000 = bytes per message
   Total blocks / 10,000 = allocations per message

5. Deep dive — open JSON in viewer
   https://nnethercote.github.io/dh_view/dh_view.html
   Sort by "Total bytes", expand call stacks
   Look for: block count == 10,000 → per-message hot path

6. Extract top sites with Python script (section 7)
   Look for:
   - 10,000-block sites  → per-message allocations
   - 1–5 block sites     → setup costs
   - N-block sites N > 1 → reconnect overhead (investigate if N > 2)

7. Identify the allocation category (section 5)
   and record in perf-2026-04.md
```
