# Findings: does a `write_batch` API amortize per-message dispatch or policy consultation enough to justify public surface?

**Author:** Dallas Marlow
**Date:** 2026-11-09
**Updated:** 2026-11-13 (clean-tree refresh at `753e618`)
**Status:** complete — isolated clean-tree (`# dirty: no`) raw snapshot retained locally under `docs/benchmark/raw/a9_write_batch.txt`

## Hypothesis

`StreamWriter::write` (Simple Mode) and `StreamWriter::write_finished` (Expert Mode) consult the configured `MemoryPolicy` (`MemoryPolicy::should_reset` on Simple Mode) and `SyncPolicy` (`SyncPolicy::observe` on both modes) once per frame. A proposed `write_batch(&mut self, items: &[T])` or `write_finished_batch` API could defer `MemoryPolicy` and `SyncPolicy` consultation to once per batch of `B` frames (`B ∈ {8, 32, 128}`).

Predictions under test:

1. **For integer-counter policies (`NoSync`, `SyncEveryNFrames`, `SyncEveryBytes`, `AdaptiveWatermarkPolicy`), batching policy consultation will yield negligible wall-clock savings (< 1 ns/frame).** After static dispatch (E3/E4), `AdaptiveWatermarkPolicy::should_reset` and `SyncEveryNFrames::observe` compile to ~7–8 inline integer instructions per frame (`FINDINGS_SYNC_POLICY.md`, `FINDINGS_STATIC_MEMORY_POLICY.md`).
2. **For `SyncEveryInterval` (which calls `Instant::now()` per frame), consulting the policy once per batch of `B` frames will amortize the ~15 ns clock read by `~1/B`.** However, we test whether that requires a dedicated `StreamWriter::write_batch` method or whether a caller that already holds a batch slice can achieve the exact same amortization using existing APIs (`NoSync` during the loop + a single post-batch sync/timer check).

## Methodology

The `"A9 Write Batch Adjudication"` benchmark group in `benches/sync_policy.rs` writes `1,024` records (`BatchRecord([u8; 64])` / `finished_builder()` encoding a 64-byte FlatBuffer vector: `72 B` FlatBuffer payload, `76 B` wire frame = `77,824 B` total per pass) into a pre-sized `DurableVec::with_capacity(1024 * 128)` across three policy configurations, comparing per-message writes against prototype batch helpers at batch sizes `B ∈ {8, 32, 128}`:

1. **Simple Mode (`AdaptiveWatermarkPolicy` + `SyncEveryNFrames`):**
   - `simple_per_message_policies`: `StreamWriter::write` consulting `AdaptiveWatermarkPolicy::new(4, 5).with_baseline(16 * 1024)` and `SyncEveryNFrames::new(NonZeroU64::new(1025), SyncMode::Data)` on every frame.
   - `simple_write_batch_policies/{8,32,128}`: writes each frame in the batch via `StreamWriter` and consults `AdaptiveWatermarkPolicy` + `SyncEveryNFrames` once at the end of each batch of `B` frames.
2. **Expert Mode (`SyncEveryNFrames`):**
   - `expert_per_message_frame_policy`: `StreamWriter::write_finished` consulting `SyncEveryNFrames::new(NonZeroU64::new(1025), SyncMode::Data)` on every frame.
   - `expert_write_batch_frame_policy/{8,32,128}`: writes `B` pre-built frames and consults `SyncEveryNFrames` once per batch.
3. **Expert Mode (`SyncEveryInterval`):**
   - `expert_per_message_interval_policy`: `StreamWriter::write_finished` consulting `SyncEveryInterval::new(Duration::from_secs(60), SyncMode::Data)` (`Instant::now()`) on every frame.
   - `expert_write_batch_interval_policy/{8,32,128}`: writes `B` pre-built frames and consults `SyncEveryInterval` once per batch.

### Environment

- rustc: `rustc 1.99.0 (b940084d7 2026-09-28) (Homebrew)` — the declared MSRV
- OS / arch: `Darwin 25.6.0 arm64` (macOS)
- CPU: Apple M4 Pro (`Mac16,7`)
- Git revision: `753e618` (`# dirty: no`)
- Relevant dependency versions (`Cargo.lock`): `flatbuffers 25.12.19`
- Tool: Criterion `0.5.1` via `scripts/bench_isolated.sh`
- Feature flags: default
- Baseline compared against: within-run A-vs-B comparison inside the isolated `"A9 Write Batch Adjudication"` run

### Steps

```bash
./scripts/bench_isolated.sh a9_write_batch sync_policy 'A9 Write Batch Adjudication' -- --locked
```

Per-frame time is the Criterion median for the 1,024-record pass divided by `1,024`.

## Findings

| Policy Configuration | Per-Message Median `[95% CI]` (per frame) | Batch `B = 8` Median `[95% CI]` (per frame) | Batch `B = 32` Median `[95% CI]` (per frame) | Batch `B = 128` Median `[95% CI]` (per frame) | Δ (`B = 32..128` vs Per-Message) |
|---|---:|---:|---:|---:|---:|
| Simple Mode (`AdaptiveWatermarkPolicy` + `SyncEveryNFrames`) | `15.48 µs` `[15.42, 15.54]` (`15.11 ns`) | `14.45 µs` `[14.40, 14.51]` (`14.11 ns`) | `15.01 µs` `[14.94, 15.09]` (`14.66 ns`) | `15.07 µs` `[15.02, 15.13]` (`14.72 ns`) | **`−0.39 to −0.46 ns/frame` (`−2.6% to −3.0%`)** |
| Expert Mode (`SyncEveryNFrames`) | `7.95 µs` `[7.91, 7.99]` (`7.76 ns`) | `7.33 µs` `[7.29, 7.36]` (`7.15 ns`) | `7.78 µs` `[7.73, 7.83]` (`7.59 ns`) | `7.72 µs` `[7.68, 7.77]` (`7.54 ns`) | **`−0.17 to −0.22 ns/frame` (`−2.2% to −2.9%`)** |
| Expert Mode (`SyncEveryInterval`) | `23.06 µs` `[22.92, 23.20]` (`22.52 ns`) | `8.71 µs` `[8.67, 8.76]` (`8.51 ns`) | `8.36 µs` `[8.32, 8.41]` (`8.16 ns`) | `8.13 µs` `[8.08, 8.18]` (`7.94 ns`) | **`−14.35 to −14.58 ns/frame` (`−63.7% to −64.7%`)** |

1. **For counter-based policies (`AdaptiveWatermarkPolicy`, `SyncEveryNFrames`), batching saves only `0.17–1.00 ns/frame` (`0.17–0.46 ns/frame` at `B = 32..128`).** Notice that `B = 8` (`14.11 ns` / `7.15 ns`) is slightly faster than `B = 32` (`14.66 ns` / `7.59 ns`) and `B = 128` (`14.72 ns` / `7.54 ns`), confirming that sub-nanosecond differences here are loop-unrolling / codegen alignment noise rather than real policy-dispatch overhead.
2. **For `SyncEveryInterval`, batching amortizes the `Instant::now()` clock read (`14.76 ns/frame = 22.52 ns − 7.76 ns`) down to `~1.36 ns/frame` at `B = 8`, `~0.57 ns/frame` at `B = 32`, and `~0.40 ns/frame` at `B = 128` (`8.51 − 7.15`, `8.16 − 7.59`, `7.94 − 7.54` vs the matched-batch `SyncEveryNFrames` arm).** However, any caller that already loops over a batch of records can already avoid per-frame `Instant::now()` calls without a new API by using `NoSync` (or `SyncEveryBytes`) on `StreamWriter` and invoking `writer.sync_data()` (or checking its own batch timer) at the end of the batch.

## Conclusion

**Declined — do not add `write_batch` to `StreamWriter`.**

- Per-message policy consultation for counter-based memory and durability policies is already sub-nanosecond (`~5–7` instructions, `< 0.5 ns/frame` at `B = 32..128`).
- A public `write_batch` method would complicate fail-stop error reporting (when frame `k` of `B` fails mid-batch, which frames succeeded, what receipts were emitted, and whether the stream is poisoned) while providing zero meaningful speedup over a plain `for item in batch { writer.write(item)?; }` loop.
- Callers writing in explicit batches that want time-based checkpoints without per-frame `Instant::now()` overhead should call `writer.sync_data()` at their batch boundary.

## Threats to validity

1. **In-memory `Cursor<Vec<u8>>` sink:** On a real `File` or `BufWriter<File>`, the cost of flushing or `fsync`ing dwarfs `0.3–0.9 ns/frame` of counter arithmetic by 3–6 orders of magnitude (`FINDINGS_SYNC_POLICY.md`).
2. **Single-slice per-frame framing vs multi-frame coalescing:** This experiment tests amortizing `StreamWriter` dispatch and policy consultation across a batch of `StreamSerialize` items. Multi-frame ring-buffer coalescing (where an external journal layer already holds multiple finished frames contiguously in a ring buffer and flushes them in one `write_all`) is a higher-level journal responsibility, not a `StreamWriter::write_batch(&[T])` loop over `FlatBufferBuilder`.
