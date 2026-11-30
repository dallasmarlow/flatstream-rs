# Findings: how does FlatStream compare to `bincode` and `serde_json` under equal field-consumption work?

**Author:** Dallas Marlow
**Date:** 2026-11-09
**Updated:** 2026-11-13 (clean-tree refresh at `753e618`)
**Status:** complete — four isolated clean-tree (`# dirty: no`) raw snapshots retained locally under `docs/benchmark/raw/a7_*.txt`

## Hypothesis

Prior revisions of `benches/comparative_benchmarks.rs` and `benches/simple_benchmarks.rs` compared FlatStream's **borrowed-frame** workflow (`borrowed_frame_only`: deframing `&[u8]` without decoding fields) against `bincode` and `serde_json`'s **owned-materialization** workflow (`owned_fields_consumed`: allocating and deserializing a Rust struct). In addition, `TelemetryEvent::serialize` and `MinimalNumeric::serialize` allocated a temporary `Vec::with_capacity(24)` on every message before calling `builder.create_vector`, and `benches/simple_benchmarks.rs` omitted `black_box(payload)` in its `process_all` closures, allowing LLVM to dead-store-eliminate the read-side payload copy into `StreamReader`'s internal buffer.

We test four specific predictions once the comparison is made equal-work:

1. **Eliminating the incidental per-message `Vec::with_capacity(24)` in `TelemetryEvent::serialize` should measurably speed up the FlatStream write path.** Staging the 24 input bytes on the stack (`[0u8; 24]`) removes one heap allocation + free per message (`100` or `100,000` allocations per iteration).
2. **On tiny fixed-width scalar records (`3 × u64` = 24 logical bytes), full FlatBuffers table construction + structural verification (`Verifier::visit_table`) + vtable field access will cost more per message than raw `bincode` struct copying.** A FlatBuffers table writes a vtable + table with backward slot indirection (48 B payload) and runs bounds-checked vtable verification on read, whereas `bincode` emits 24 raw little-endian bytes and copies them directly into three 8-byte scalars (`bincode_reused_buf` should be the fastest arm on pure fixed-width scalars).
3. **When `bincode` allocates a fresh per-message `Vec<u8>` on write and read (`bincode` default workflow), FlatStream's zero-allocation vector/frame path (`flatstream_default` and `flatstream_default_fields_vector`) should match or edge `bincode` even on 24-byte scalar payloads.**
4. **On variable-length/string payloads (`MinimalString`, 16-byte UTF-8), owned deserialization (`bincode` and `serde_json`) must allocate a heap `String` on every decoded message, whereas FlatStream's verified table path (`flatstream_slice_table_verified_fields`) borrows `&str` zero-copy from the wire slice with zero heap allocations.** Consequently, the gap between `bincode` and FlatStream verified table access should narrow sharply on string payloads, and `flatstream_slice_table_verified_fields` should beat standard `bincode`.

## Methodology

### Consumption Models and Payload Sizes

Every benchmark arm in `benches/comparative_benchmarks.rs` and `benches/simple_benchmarks.rs` is explicitly labeled with its consumption model and byte sizes:

1. **`borrowed_frame_only` (workflow baseline):** Writes each message into a length-prefixed stream and reads every frame back as a borrowed `&[u8]` slice (`black_box(payload)`) without decoding individual fields. This models log shipping, replication, filtering, or routing stages that forward or inspect raw frames.
2. **`borrowed_fields_consumed` (equal-work zero-copy field access):** Verifies the FlatBuffer payload (`flatbuffers::root::<T>` via `StreamDeserialize`), traverses all logical fields (`device_id`, `timestamp`, `value`; or `a`, `b`, `c`; or `s: &str`), and folds them into a `black_box`-verified accumulator identical to the `bincode` and `serde_json` arms. Measured across:
   - `flatstream_default_fields_vector`: verifies the 24-byte `Vector<u8>` root and reads `device_id`, `timestamp`, and `value`.
   - `flatstream_table_verified_fields`: builds a generated-schema FlatBuffers table (`TelemetryEventTable`, `MinimalNumericTable`, `MinimalStringTable`), reads via `StreamReader::process_typed`, runs `flatbuffers::Verifier` table/field checks, and reads all fields via vtable offsets.
   - `flatstream_slice_table_verified_fields`: same generated-schema FlatBuffers table and `Verifier` pass, read zero-copy over `&[u8]` via `SliceReader::process_typed`.
   - `flatstream_crc32_table_verified_fields`: `ChecksumFramer<Crc32>` + `ChecksumDeframer<Crc32>` + `StreamReader::process_typed` over `TelemetryEventTable`.
3. **`owned_fields_consumed` (equal-work owned struct materialization):** Serializes and deserializes an owned Rust struct (`TelemetryEvent`, `MinimalNumeric`, `MinimalString`) with a 4-byte little-endian length prefix, then folds all fields into the same accumulator:
   - `bincode`: `bincode::serialize` (per-message `Vec<u8>`) + `vec![0u8; len]` + `bincode::deserialize`.
   - `bincode_reused_buf`: `bincode::serialize_into` + `bincode::deserialize` reusing a single pre-allocated scratch `Vec<u8>` across all messages (still allocates an owned `String` per message on `MinimalString`).
   - `serde_json`: `serde_json::to_vec` + `serde_json::from_slice`.

| Workload | Arm | Consumption Model | Logical Bytes | Serialized Payload | Wire Frame |
|---|---|---|---:|---:|---:|
| `TelemetryEvent` (`u64, u64, f64`) | `bincode` / `bincode_reused_buf` | `owned_fields_consumed` | 24 B | 24 B | 28 B |
| `TelemetryEvent` (`u64, u64, f64`) | `flatstream_default` / `builder_reuse` / `default_fields_vector` | `borrowed_frame_only` / `borrowed_fields_consumed` | 24 B | 32 B (vector) | 36 B |
| `TelemetryEvent` (`u64, u64, f64`) | `flatstream_xxhash64` / `crc32` / `crc16` | `borrowed_frame_only` | 24 B | 32 B (vector) | 44 B / 40 B / 38 B |
| `TelemetryEvent` (`u64, u64, f64`) | `flatstream_table_verified_fields` / `slice_table_verified_fields` | `borrowed_fields_consumed` | 24 B | 48 B (table) | 52 B |
| `TelemetryEvent` (`u64, u64, f64`) | `flatstream_crc32_table_verified_fields` | `borrowed_fields_consumed` | 24 B | 48 B (table) | 56 B |
| `TelemetryEvent` (`u64, u64, f64`) | `serde_json` | `owned_fields_consumed` | 24 B | ~58–65 B | ~62–69 B |
| `MinimalNumeric` (`3 × u64`) | `bincode` / `bincode_reused_buf` | `owned_fields_consumed` | 24 B | 24 B | 28 B |
| `MinimalNumeric` (`3 × u64`) | `flatstream_default` / `flatstream_bounded` | `borrowed_frame_only` | 24 B | 32 B (vector) | 36 B |
| `MinimalNumeric` (`3 × u64`) | `flatstream_table_verified_fields` / `slice_table_verified_fields` | `borrowed_fields_consumed` | 24 B | 48 B (table) | 52 B |
| `MinimalNumeric` (`3 × u64`) | `serde_json` | `owned_fields_consumed` | 24 B | ~29–35 B | ~33–39 B |
| `MinimalString` (`16 B` UTF-8) | `bincode` / `bincode_reused_buf` | `owned_fields_consumed` | 16 B | 24 B (`u64` len + UTF-8) | 28 B |
| `MinimalString` (`16 B` UTF-8) | `flatstream_default` / `flatstream_bounded` | `borrowed_frame_only` | 16 B | 24 B (string root) | 28 B |
| `MinimalString` (`16 B` UTF-8) | `flatstream_table_verified_fields` / `slice_table_verified_fields` | `borrowed_fields_consumed` | 16 B | 36 B (table) | 40 B |
| `MinimalString` (`16 B` UTF-8) | `serde_json` | `owned_fields_consumed` | 16 B | 24 B (`{"s":"..."}`) | 28 B |

### Environment

- rustc: `rustc 1.99.0 (b940084d7 2026-09-28) (Homebrew)` — the declared MSRV
- OS / arch: `Darwin 25.6.0 arm64` (macOS)
- CPU: Apple M4 Pro (`Mac16,7`)
- Git revision: `753e618` (`# dirty: no`)
- Relevant dependency versions (`Cargo.lock`): `flatbuffers 25.12.19`, `bincode 1.3.3`, `serde 1.0.219`, `serde_json 1.0.140`, `crc32fast 1.5.0`, `xxhash-rust 0.8.15`, `crc16 0.4.0`
- Tool: Criterion `0.5.1` via `scripts/bench_isolated.sh`
- Feature flags: `--features comparative_bench` (which enables `serde`, `bincode`, `serde_json`, and `all_checksums`)
- Baseline compared against: within-run A-vs-B comparison across arms collected inside the same isolated Criterion group run

### Steps

```bash
# Run each benchmark group in isolation on an otherwise idle machine:
./scripts/bench_isolated.sh a7_comparative_small comparative_benchmarks 'Small Dataset' -- --features comparative_bench --locked
./scripts/bench_isolated.sh a7_comparative_large comparative_benchmarks 'Large Dataset' -- --features comparative_bench --locked
./scripts/bench_isolated.sh a7_simple_numeric    simple_benchmarks      'Simple Streams \(Numeric\)' -- --features comparative_bench --locked
./scripts/bench_isolated.sh a7_simple_string     simple_benchmarks      'Simple Streams \(String16\)' -- --features comparative_bench --locked
```

## Findings

All figures below are Criterion medians with 95% confidence intervals `[low, median, high]` from the isolated clean-tree raw files (`docs/benchmark/raw/a7_*.txt`, commit `753e618`, `# dirty: no`). Cross-run `change:` lines against older baselines are ignored.

### F1. `comparative_benchmarks.rs` — Simulated Telemetry Streams (`TelemetryEvent`: `u64, u64, f64`)

| Arm | Consumption Model | Wire Frame | Small (100 events) Median `[95% CI]` | Small Per-Event (`Throughput`) | Large (100,000 events) Median `[95% CI]` | Large Per-Event (`Throughput`) |
|---|---|---:|---:|---:|---:|---:|
| `flatstream_default` | `borrowed_frame_only` | 36 B | `3.088 µs` `[3.077, 3.099]` | `30.88 ns` (`32.39 M/s`) | `2.746 ms` `[2.739, 2.754]` | `27.46 ns` (`36.42 M/s`) |
| `flatstream_builder_reuse` | `borrowed_frame_only` | 36 B | `3.055 µs` `[3.046, 3.066]` | `30.55 ns` (`32.73 M/s`) | `2.774 ms` `[2.765, 2.786]` | `27.74 ns` (`36.05 M/s`) |
| `flatstream_xxhash64` | `borrowed_frame_only` | 44 B | `3.376 µs` `[3.362, 3.396]` | `33.76 ns` (`29.62 M/s`) | `3.127 ms` `[3.116, 3.140]` | `31.27 ns` (`31.98 M/s`) |
| `flatstream_crc32` | `borrowed_frame_only` | 40 B | `3.796 µs` `[3.786, 3.808]` | `37.96 ns` (`26.34 M/s`) | `3.655 ms` `[3.640, 3.674]` | `36.55 ns` (`27.36 M/s`) |
| `flatstream_crc16` | `borrowed_frame_only` | 38 B | `8.547 µs` `[8.509, 8.591]` | `85.47 ns` (`11.70 M/s`) | `8.273 ms` `[8.250, 8.300]` | `82.73 ns` (`12.09 M/s`) |
| `flatstream_default_fields_vector` | `borrowed_fields_consumed` (vector) | 36 B | `3.094 µs` `[3.081, 3.110]` | `30.94 ns` (`32.32 M/s`) | `2.769 ms` `[2.758, 2.783]` | `27.69 ns` (`36.11 M/s`) |
| `flatstream_slice_table_verified_fields` | `borrowed_fields_consumed` (`SliceReader` + table) | 52 B | `4.893 µs` `[4.878, 4.913]` | `48.93 ns` (`20.44 M/s`) | `4.566 ms` `[4.552, 4.585]` | `45.66 ns` (`21.90 M/s`) |
| `flatstream_table_verified_fields` | `borrowed_fields_consumed` (`StreamReader` + table) | 52 B | `6.186 µs` `[6.176, 6.196]` | `61.86 ns` (`16.17 M/s`) | `5.726 ms` `[5.709, 5.750]` | `57.26 ns` (`17.46 M/s`) |
| `flatstream_crc32_table_verified_fields` | `borrowed_fields_consumed` (`StreamReader` + CRC-32 + table) | 56 B | `6.805 µs` `[6.798, 6.813]` | `68.05 ns` (`14.70 M/s`) | `6.620 ms` `[6.599, 6.644]` | `66.20 ns` (`15.11 M/s`) |
| `bincode` | `owned_fields_consumed` (per-msg `Vec`) | 28 B | `3.186 µs` `[3.176, 3.199]` | `31.86 ns` (`31.39 M/s`) | `2.832 ms` `[2.825, 2.839]` | `28.32 ns` (`35.32 M/s`) |
| `bincode_reused_buf` | `owned_fields_consumed` (reused `Vec`) | 28 B | `1.007 µs` `[1.004, 1.011]` | `10.07 ns` (`99.30 M/s`) | `680.4 µs` `[678.1, 683.3]` | `6.80 ns` (`146.97 M/s`) |
| `serde_json` | `owned_fields_consumed` | ~62–69 B | `14.65 µs` `[14.60, 14.70]` | `146.46 ns` (`6.83 M/s`) | `13.99 ms` `[13.95, 14.04]` | `139.89 ns` (`7.15 M/s`) |

**Key observations from F1:**

1. **Stack-staging `[0u8; 24]` eliminated the artificial allocation tax on `flatstream_default`.** Without the per-message `Vec::with_capacity(24)` in `TelemetryEvent::serialize`, `flatstream_default` (`30.88 ns` small, `27.46 ns` large) edges standard `bincode` (`31.86 ns` small, `28.32 ns` large) in both isolated runs.
2. **Reading and verifying the 24-byte `Vector<u8>` root (`flatstream_default_fields_vector`) adds only `0.07–0.23 ns/event`** (`30.94 ns` small, `27.69 ns` large), also edging standard `bincode` (`31.86 ns` small, `28.32 ns` large).
3. **Full FlatBuffers table construction + `Verifier` + 3 vtable reads (`flatstream_table_verified_fields`) costs `57.26–61.86 ns/event` (`StreamReader`) or `45.66–48.93 ns/event` (`SliceReader`).** About `~18.1–18.2 ns/event` over `flatstream_default` is the FlatBuffers table builder + `Verifier::visit_table` + 3 vtable field lookups (`45.66 ns − 27.46 ns = 18.20 ns/event` large; `48.93 ns − 30.88 ns = 18.05 ns/event` small), and `~11.6–12.9 ns/event` is the `StreamReader` copy and `CountingReader` wrapper vs `SliceReader` zero-copy slice borrow (`57.26 ns − 45.66 ns = 11.60 ns/event` large; `61.86 ns − 48.93 ns = 12.93 ns/event` small).
4. **When `bincode` reuses a scratch buffer (`bincode_reused_buf`), raw 24-byte scalar struct serialization + deserialization takes only `6.80–10.07 ns/event`.** Standard `bincode` spends ~68–76% of its time (`~21.5–21.8 ns/event`) in the allocator (`bincode::serialize` allocating a 24 B `Vec<u8>` on write and `vec![0u8; len]` on read). On fixed-width scalar structs where every field is always materialized into an owned struct and schema evolution/structural verification are not needed, buffer-reusing `bincode` is `4.9–6.7×` faster than `SliceReader` verified table access (`6.1–8.4×` vs `StreamReader`).

### F2. `simple_benchmarks.rs` — `MinimalNumeric` (`a: u64, b: u64, c: u64`, 100 messages)

| Group | Arm | Consumption Model | Wire Frame | Median `[95% CI]` (100 msgs) | Per-Message (`Throughput`) |
|---|---|---|---:|---:|---:|
| `write_read_cycle_100` | `flatstream_default` | `borrowed_frame_only` | 36 B | `3.233 µs` `[3.223, 3.246]` | `32.33 ns` (`30.93 M/s`) |
| `write_read_cycle_100` | `flatstream_bounded` | `borrowed_frame_only` | 36 B | `3.240 µs` `[3.230, 3.251]` | `32.40 ns` (`30.87 M/s`) |
| `write_read_cycle_100` | `flatstream_slice_table_verified_fields` | `borrowed_fields_consumed` (`SliceReader` + table) | 52 B | `5.284 µs` `[5.272, 5.297]` | `52.84 ns` (`18.93 M/s`) |
| `write_read_cycle_100` | `flatstream_table_verified_fields` | `borrowed_fields_consumed` (`StreamReader` + table) | 52 B | `6.189 µs` `[6.178, 6.206]` | `61.89 ns` (`16.16 M/s`) |
| `write_read_cycle_100` | `bincode` | `owned_fields_consumed` (per-msg `Vec`) | 28 B | `3.789 µs` `[3.764, 3.817]` | `37.89 ns` (`26.39 M/s`) |
| `write_read_cycle_100` | `bincode_reused_buf` | `owned_fields_consumed` (reused `Vec`) | 28 B | `994.5 ns` `[992.4, 996.6]` | `9.94 ns` (`100.56 M/s`) |
| `write_read_cycle_100` | `serde_json` | `owned_fields_consumed` | ~33–39 B | `9.356 µs` `[9.323, 9.393]` | `93.56 ns` (`10.69 M/s`) |
| `read_only_100` | `default_deframer` | `borrowed_frame_only` (`StreamReader`) | 36 B | `1.350 µs` `[1.346, 1.354]` | `13.50 ns` (`74.07 M/s`) |
| `read_only_100` | `bounded_deframer` | `borrowed_frame_only` (`StreamReader`) | 36 B | `1.348 µs` `[1.344, 1.351]` | `13.48 ns` (`74.20 M/s`) |
| `read_only_100` | `slice_table_verified_fields` | `borrowed_fields_consumed` (`SliceReader` + table) | 52 B | `2.445 µs` `[2.441, 2.450]` | `24.45 ns` (`40.89 M/s`) |
| `read_only_100` | `table_verified_fields` | `borrowed_fields_consumed` (`StreamReader` + table) | 52 B | `3.397 µs` `[3.390, 3.403]` | `33.97 ns` (`29.44 M/s`) |

### F3. `simple_benchmarks.rs` — `MinimalString` (`16 B` ASCII UTF-8 string, 100 messages)

| Group | Arm | Consumption Model | Wire Frame | Median `[95% CI]` (100 msgs) | Per-Message (`Throughput`) |
|---|---|---|---:|---:|---:|
| `write_read_cycle_100` | `flatstream_default` | `borrowed_frame_only` | 28 B | `3.622 µs` `[3.600, 3.646]` | `36.22 ns` (`27.61 M/s`) |
| `write_read_cycle_100` | `flatstream_bounded` | `borrowed_frame_only` | 28 B | `3.563 µs` `[3.537, 3.592]` | `35.63 ns` (`28.06 M/s`) |
| `write_read_cycle_100` | `flatstream_slice_table_verified_fields` | `borrowed_fields_consumed` (`SliceReader`, zero-copy `&str`) | 40 B | `4.714 µs` `[4.687, 4.743]` | `47.14 ns` (`21.21 M/s`) |
| `write_read_cycle_100` | `flatstream_table_verified_fields` | `borrowed_fields_consumed` (`StreamReader`, zero-copy `&str`) | 40 B | `5.550 µs` `[5.526, 5.578]` | `55.50 ns` (`18.02 M/s`) |
| `write_read_cycle_100` | `bincode` | `owned_fields_consumed` (allocates `String` per decode) | 28 B | `5.412 µs` `[5.369, 5.458]` | `54.12 ns` (`18.48 M/s`) |
| `write_read_cycle_100` | `bincode_reused_buf` | `owned_fields_consumed` (reused wire buf; still allocates `String` per decode) | 28 B | `2.619 µs` `[2.600, 2.639]` | `26.19 ns` (`38.19 M/s`) |
| `write_read_cycle_100` | `serde_json` | `owned_fields_consumed` (allocates `String` per decode) | 28 B | `8.363 µs` `[8.319, 8.412]` | `83.63 ns` (`11.96 M/s`) |
| `read_only_100` | `default_deframer` | `borrowed_frame_only` (`StreamReader`) | 28 B | `1.319 µs` `[1.311, 1.327]` | `13.19 ns` (`75.83 M/s`) |
| `read_only_100` | `bounded_deframer` | `borrowed_frame_only` (`StreamReader`) | 28 B | `1.317 µs` `[1.310, 1.324]` | `13.17 ns` (`75.94 M/s`) |
| `read_only_100` | `slice_table_verified_fields` | `borrowed_fields_consumed` (`SliceReader`, zero-copy `&str`) | 40 B | `1.846 µs` `[1.833, 1.861]` | `18.46 ns` (`54.18 M/s`) |
| `read_only_100` | `table_verified_fields` | `borrowed_fields_consumed` (`StreamReader`, zero-copy `&str`) | 40 B | `2.616 µs` `[2.606, 2.627]` | `26.16 ns` (`38.23 M/s`) |

**Key observations from F2 & F3:**

1. **On string/variable-length payloads (`MinimalString`), FlatStream's verified table path with `SliceReader` (`47.14 ns/msg`) beats standard `bincode` (`54.12 ns/msg`) on the full write+read cycle and achieves `18.46 ns/msg` (`54.18 M msgs/s`) on read-only verified `&str` access.** Even `bincode_reused_buf` slows from `9.94 ns/msg` (numeric) to `26.19 ns/msg` (string) because `bincode::deserialize::<MinimalString>` must allocate a heap `String` on every message (`+16.3 ns/msg` allocation tax), whereas FlatBuffers verifies the UTF-8 string in-place and returns a borrowed `&str` with zero heap allocations.
2. **Adding `black_box(payload)` in `benches/simple_benchmarks.rs` closed a dead-store-elimination artifact in the older `read_only_100` numbers.** Previously, `read_only_100` passed `|_payload| { count += 1; Ok(()) }` without observing `_payload`. Because `Cursor<&Vec<u8>>` is inlined into `StreamReader::process_all`, LLVM dead-store-eliminated the payload `memcpy` into `StreamReader`'s internal buffer, reporting an artificial `~494–502 ns` (`~5 ns/msg`) that measured only header-length advancement. With `black_box(payload)` present, `StreamReader` performs the actual 24–32 B copy (`13.17–13.50 ns/msg`).

## Conclusion

1. **No unqualified "FlatStream is faster than `bincode`" claim should be made in public documentation.** The honest engineering comparison depends on payload shape and consumption model:
   - **Tiny fixed-width scalar structs (`3 × u64`) materialized in full:** `bincode` with a reused scratch buffer (`bincode_reused_buf`, `6.80–10.07 ns/msg`) is faster than FlatBuffers table construction + verification (`45.66–61.89 ns/msg`), because `bincode` copies 24 raw bytes without vtable construction or structural `Verifier` bounds checks.
   - **Standard per-message `bincode::serialize` / `deserialize` vs FlatStream vector/frame paths:** FlatStream's zero-allocation builder-reuse write + borrowed-read path (`27.46–32.33 ns/msg` frame-only, `27.69–30.94 ns/msg` verified vector fields) slightly beats standard `bincode` (`28.32–37.89 ns/msg`).
   - **Variable-length / string / vector payloads and selective field access:** Whenever owned deserialization must allocate heap containers (`String`, `Vec`) per message, or when readers inspect a subset of fields or skip frames, FlatStream's zero-copy borrowed access (`SliceReader` at `18.46 ns/msg` read-only and `47.14 ns/msg` write+read on `MinimalString`) avoids per-message heap allocations while still enforcing structural `Verifier` bounds and UTF-8 validity.
   - **vs `serde_json`:** FlatStream is `1.5–5.1×` faster than `serde_json` across all tested workloads and consumption models (`2.2–5.1×` on `TelemetryEvent`; `1.5–2.9×` on `MinimalNumeric` / `MinimalString`).
2. **Public documentation update (`README.md`):** The comparative benchmark section in `README.md` is updated in the same commit to report both the workflow (`borrowed_frame_only`) and equal-work (`borrowed_fields_consumed` vs `owned_fields_consumed`) numbers from this isolated collection and to explain the dead-store-elimination fix on `simple_benchmarks.rs`.

## Threats to validity

1. **In-memory `Cursor<Vec<u8>>` vs real I/O sinks:** All arms in `comparative_benchmarks.rs` and `simple_benchmarks.rs` write to and read from in-memory `Vec<u8>` buffers so serialization and framing CPU cost are isolated from syscall latency. On raw `File` or `TcpStream` sinks, FlatStream's single-`write_vectored` framing (`FINDINGS_VECTORED_FRAMING.md`) and `StreamReader` buffering dominate small-message throughput.
2. **Hand-written generated-schema table vs `flatc` codegen:** `TelemetryEventTable`, `MinimalNumericTable`, and `MinimalStringTable` use the exact `flatbuffers::Table`, `VOffsetT`, `WIPOffset`, `ForwardsUOffset`, and `Verifier::visit_table` calls emitted by `flatc --rust`, kept inline so the benchmark target compiles without an external `flatc` binary.
3. **Single-machine wall-clock measurements:** Numbers were collected on a single Apple M4 Pro under `rustc 1.99.0`. Relative rankings between `bincode_reused_buf`, `flatstream_default`, `flatstream_slice_table_verified_fields`, `flatstream_table_verified_fields`, and `serde_json` are separated by large multiples (`1.5×–20×`), well outside Criterion's `<1–2%` confidence intervals, whereas the `~1–6%` differences between `flatstream_default`, `flatstream_default_fields_vector`, and standard `bincode` on `TelemetryEvent` are close enough to be treated as rough parity across machines.
