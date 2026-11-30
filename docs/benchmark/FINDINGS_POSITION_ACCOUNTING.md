# Findings: what does per-frame position accounting cost?

**Author:** A2 position-accounting characterization (refreshed in A5)
**Date:** 2026-07-25
**Updated:** 2026-11-12 (clean-tree A5 refresh at `753e618`)
**Status:** complete — refreshed in A5 with split `framing_only_workloads` and
`end_to_end_workloads` Gungraun groups on `rustc 1.99.0` at clean commit
`753e618` after final writer fail-stop poisoning, exact partial-write
accounting, and `SliceReader` (E5) landed. Pinned raw output is retained locally
as `docs/benchmark/raw/a5_instruction_counts.txt` (pre-hardening prototype
snapshot retained as `docs/benchmark/raw/a2_position_accounting.txt`).

## Hypothesis

`StreamWriter` and `StreamReader` layer position accounting on top of the raw
framing work: a `CountingWriter`/`CountingReader` that adds every byte the sink
accepts or the source returns, `bytes_written`/`bytes_consumed` arithmetic, and
the construction of a `FrameReceipt`/`ReadFrame` per frame. v0.2.8's wall-clock
runs resolved *no* forward-read regression from this (see
`FINDINGS_POSITIONED_READS.md`), but wall-clock cannot resolve a per-frame cost
of a few instructions — it sits inside the documented −24%/+57% drift band.
This experiment upgrades that null result to a *counted* one.

The claims to prove or falsify, per frame, in the pinned environment:

1. The byte counter and receipt arithmetic add a small, **nonzero** instruction
   count over a framing-only baseline that does no accounting.
2. The cost a caller *ignoring* receipts pays (`write_finished` /
   `process_all`) is at or below the cost of consuming them
   (`*_with_receipt`), because the
   discarded receipt's arithmetic is a dead-code-elimination candidate while the
   byte counter's increments are not.
3. The accounting cost is roughly constant across framing schemes (default vs
   CRC-32) — it is per-I/O-call bookkeeping, independent of checksum width — so
   it is a *smaller fraction* of a CRC-32 frame than of a default frame.

If accounting turns out to be free (fully elided even when the receipt is
consumed) or, conversely, expensive enough to matter against real framing, that
falsifies (1)/(2) and is the finding.

## Methodology

Instruction counts (Gungraun/callgrind), not wall-clock: a per-frame delta of a
handful of instructions is exactly what wall-clock on this workstation cannot
resolve, and what callgrind can. Counts are comparable **only** within one
pinned toolchain/dependency/target/flags environment; the container in
`scripts/instruction_counts.sh` pins it and its `rustc -Vv` / valgrind /
gungraun-runner fingerprint is recorded in the raw snapshot header.

### Isolation design

`benches/instruction_count.rs` runs two benchmark groups in a single invocation:

1. **`framing_only_workloads` (primary arbiter for per-frame accounting deltas):**
   excludes `FlatBufferBuilder` serialization, buffer growth, and teardown from
   Callgrind's measured region. Writer arms iterate over 100 prebuilt
   `FlatBufferBuilder` payloads and write into preallocated 8 KiB
   `Cursor<Vec<u8>>` sinks (returning the sink so `Vec` deallocation happens
   outside the measured function). Reader `StreamReader` arms reuse a
   pre-warmed 64 B scratch buffer or pre-warmed `StreamReader` (returning the
   reader/buffer outside the measured section); `SliceDeframer` and
   `SliceReader` arms parse a prebuilt wire `Vec<u8>` in place and return the
   owned `Vec<u8>` alongside the accumulator.
2. **`end_to_end_workloads` (broad continuity baseline):** measures
   `FlatBufferBuilder` construction/serialization, buffer growth on frame 0,
   framing, and accounting together inside the benchmark function.

Each accounted path is paired against a `*_direct` twin that does
byte-identical frame/checksum work over the same sink or source — no
`CountingWriter`/`CountingReader`, no `bytes_*` arithmetic, no
`FrameReceipt`/`ReadFrame`. The instruction delta between a twin and its
accounted sibling is the accounting and fail-stop wrapper cost alone.

Three arms per framing scheme, per direction and reader family:

| Arm | Path | What it isolates |
|---|---|---|
| `*_direct` | `Framer::frame_and_write` / `Deframer::read_and_deframe` / `SliceDeframer::deframe_slice` | framing only — accounting-free baseline |
| `*_accounted` / `*_crc32` | `write_finished` / `process_all` | common accounted path: fail-stop guard + counter increments, receipt discarded (DCE candidate) |
| `*_receipt` | `write_finished_with_receipt` / `process_all_with_receipt`, receipt `black_box`ed | full accounting: fail-stop guard + counter **and** un-elidable receipt math |

Both schemes are covered across writers, `StreamReader`, and `SliceReader`:
**default** (`DefaultFramer` / `DefaultDeframer`) and **CRC-32**
(`ChecksumFramer<Crc32>` / `ChecksumDeframer<Crc32>`).

CRC-32 is used for the checksummed scheme rather than XXH3-64 so the accounting
delta is read against a checksum whose own per-frame cost is well characterized
elsewhere; the `write_xxhash64`/`read_xxhash64` arms are retained unchanged in
`end_to_end_workloads` as the E3/E4 continuity baseline.

All arms process the same 100 `TelemetryEvent` frames (24-byte payloads).
Writer setup constructs direct and accounted default/CRC-32 streams and asserts
byte-for-byte equality before any measured arm runs. Reader arms all call the
same non-inlined payload consumer (`consume_payload`) in helper functions
defined outside the `#[library_benchmark]` entry points (so Callgrind's
`--toggle-collect` wildcard never matches a monomorphized closure symbol inside
`process_all`). Receipt arms additionally fold receipt fields into an opaque
return tuple (`consume_receipt`), preventing LLVM from erasing either payload
reads or receipt arithmetic.

### Environment

- rustc: `rustc 1.99.0 (b940084d7 2026-09-28)` (`LLVM version: 23.1.1`)
- OS / arch: Linux / `aarch64-unknown-linux-gnu` (`rust:1.99.0-bookworm` container)
- CPU: aarch64 host (Apple M4 Pro running the pinned Linux container)
- Relevant dependency versions (`Cargo.lock`): `flatbuffers 25.12.19`,
  `crc32fast 1.5.0`, `xxhash-rust 0.8.15`, `crc16 0.4.0`, `gungraun 0.19.4`
- Tool: `valgrind-3.19.0`, `gungraun-runner 0.19.4` via `scripts/instruction_counts.sh`
- Feature flags: `--features instruction_bench,all_checksums`
- Baseline compared against: within-run `*_direct` twins (not a prior run)

### Steps

```bash
# One pinned run produces every arm across both framing_only_workloads and
# end_to_end_workloads; paired deltas come from a single run, never across runs.
scripts/instruction_counts.sh | tee docs/benchmark/raw/a5_instruction_counts.txt
```

## Findings

All counts below are from the same pinned run
(`docs/benchmark/raw/a5_instruction_counts.txt`). Per-frame deltas divide the
100-frame difference by 100.

### F1. Writer accounting — `framing_only_workloads` (primary arbiter)

| Framing | Arm | Instructions / 100 frames | Δ vs `*_direct` | Per frame |
|---|---|---:|---:|---:|
| default | `framing_write_direct` (baseline) | 10,637 | — | — |
| default | `framing_write_accounted` (counter + fail-stop, receipt discarded) | 17,564 | +6,927 | **+69.27** |
| default | `framing_write_receipt` (full receipt) | 17,767 | +7,130 | **+71.30** |
| CRC-32 | `framing_write_crc32_direct` (baseline) | 21,546 | — | — |
| CRC-32 | `framing_write_crc32` (counter + fail-stop, receipt discarded) | 28,473 | +6,927 | **+69.27** |
| CRC-32 | `framing_write_crc32_receipt` (full receipt) | 28,675 | +7,129 | **+71.29** |

- **Scheme-invariant writer accounting:** Once `FlatBufferBuilder` construction
  and `Vec` growth are excluded, the writer accounting + fail-stop wrapper costs
  **+69.27 instructions/frame** on default framing and **+69.27
  instructions/frame** on CRC-32 framing — identical to the instruction,
  confirming Hypothesis 3 on the writer path.
- **Why the writer delta is ~69 instructions/frame (vs ~1–2 in the pre-hardening
  A2 prototype):** Final writer hardening added `reject_if_poisoned()` on entry,
  `CountingWriter` remaining-bytes clamping (`u64::MAX - self.count`) before
  forwarding scalar/vectored writes, checked `record_accepted` byte accounting,
  partial-write and overflow poisoning checks (`bytes_accepted != 0 || self.writer.position_overflowed`),
  and static `NoSync`/`NoPostWriteObserver` completion hooks.
- **Incremental receipt consumption cost:** Consuming `FrameReceipt` adds 203
  instructions (**+2.03/frame**) on default framing and 202 instructions
  (**+2.02/frame**) on CRC-32 framing beyond the discarded-receipt path,
  confirming Hypothesis 2.

### F2. Reader accounting — `StreamReader` (`framing_only_workloads`)

| Framing | Arm | Instructions / 100 frames | Δ vs `*_direct` | Per frame |
|---|---|---:|---:|---:|
| default | `framing_read_direct` (baseline) | 22,879 | — | — |
| default | `framing_read_accounted` (counter + fail-stop, receipt discarded) | 40,655 | +17,776 | **+177.76** |
| default | `framing_read_receipt` (full receipt) | 40,962 | +18,083 | **+180.83** |
| CRC-32 | `framing_read_crc32_direct` (baseline) | 34,079 | — | — |
| CRC-32 | `framing_read_crc32` (counter + fail-stop, receipt discarded) | 51,359 | +17,280 | **+172.80** |
| CRC-32 | `framing_read_crc32_receipt` (full receipt) | 51,462 | +17,383 | **+173.83** |

- With pre-warmed buffers, `StreamReader`'s `CountingReader` wrapper,
  fail-stop checks, and `process_all` loop add **+177.76 instructions/frame**
  (default) and **+172.80 instructions/frame** (CRC-32) over calling
  `Deframer::read_and_deframe` directly on a bare `Cursor`.
- Consuming `ReadFrame` adds **+3.07 instructions/frame** (default) and
  **+1.03 instructions/frame** (CRC-32) beyond discarding the receipt.

### F3. Reader accounting — `SliceReader` (`framing_only_workloads`)

| Framing | Arm | Instructions / 100 frames | Δ vs `*_slice_direct` | Per frame |
|---|---|---:|---:|---:|
| default | `framing_read_slice_direct` (`SliceDeframer`, baseline) | 14,844 | — | — |
| default | `framing_read_slice_accounted` (`SliceReader::process_all`) | 19,578 | +4,734 | **+47.34** |
| default | `framing_read_slice_receipt` (`SliceReader::process_all_with_receipt`) | 19,883 | +5,039 | **+50.39** |
| CRC-32 | `framing_read_crc32_slice_direct` (`SliceDeframer`, baseline) | 25,848 | — | — |
| CRC-32 | `framing_read_crc32_slice_accounted` (`SliceReader::process_all`) | 31,282 | +5,434 | **+54.34** |
| CRC-32 | `framing_read_crc32_slice_receipt` (`SliceReader::process_all_with_receipt`) | 31,587 | +5,739 | **+57.39** |

- Because `SliceReader` advances a single `pos: usize` cursor over `&[u8]`
  rather than wrapping two `Read::read_exact` calls per frame in
  `CountingReader`, its accounting and fail-stop wrapper costs only **+47.34
  instructions/frame** (default) and **+54.34 instructions/frame** (CRC-32) —
  roughly one-quarter of `StreamReader`'s wrapper delta.
- Consuming `ReadFrame` on `SliceReader` adds **+3.05 instructions/frame** in
  both schemes.

### F4. End-to-end continuity group (`end_to_end_workloads`)

For continuity with earlier runs that included `FlatBufferBuilder` allocation,
per-frame serialization, and first-frame buffer growth inside the measured
function, the same-run `end_to_end_workloads` counts are:

| Direction / Family | Baseline (`*_direct`) | Accounted (receipt discarded) | Δ / frame | Full receipt (`*_receipt`) | Δ / frame |
|---|---:|---:|---:|---:|---:|
| Writer default | 26,145 | 39,083 | +129.38 | 38,983 | +128.38 |
| Writer CRC-32 | 41,824 | 49,484 | +76.60 | 49,581 | +77.57 |
| `StreamReader` default | 19,513 | 41,320 | +218.07 | 41,626 | +221.13 |
| `StreamReader` CRC-32 | 34,646 | 51,823 | +171.77 | 51,927 | +172.81 |
| `SliceReader` default | 15,012 | 19,744 | +47.32 | 20,049 | +50.37 |
| `SliceReader` CRC-32 | 26,016 | 31,448 | +54.32 | 31,753 | +57.37 |

In `end_to_end_workloads`, `write_accounted` vs `write_direct` includes
`StreamWriter`'s internal `FlatBufferBuilder` ownership and first-call `Vec`
growth interactions, which inflate the apparent default writer delta (+129.38 vs
+76.60 on CRC-32). Similarly, on the `StreamReader` side,
`framing_only_workloads` drives `Cursor<Vec<u8>>` (which invokes `Vec::as_slice`
on every `read_exact` call, adding ~16–17 instructions per `read_exact` compared
to `Cursor<&[u8]>`) so the owned `Vec<u8>` can be returned outside Callgrind's
measured region, whereas `end_to_end_workloads` drives `Cursor<&[u8]>`. Within
each group, direct and accounted arms use the exact same `Cursor` type, so
within-group deltas remain properly paired; `framing_only_workloads` is the
authoritative per-frame accounting measurement.

## Conclusion

In the isolated `framing_only_workloads` group on `rustc 1.99.0` (`753e618`):

- **Writer position accounting + fail-stop checks** cost **69.27
  instructions/frame** when receipts are discarded and **71.29–71.30
  instructions/frame** when consumed (**+2.02–2.03 instructions/frame** for the
  receipt itself).
- **`StreamReader` position accounting + fail-stop checks** cost **172.80–177.76
  instructions/frame** when receipts are discarded and **173.83–180.83
  instructions/frame** when consumed (**+1.03–3.07 instructions/frame** for the
  receipt itself).
- **`SliceReader` position accounting + fail-stop checks** cost **47.34–54.34
  instructions/frame** when receipts are discarded and **50.39–57.39
  instructions/frame** when consumed (**+3.05 instructions/frame** for the
  receipt itself).

Hypotheses 1, 2, and 3 all hold in `framing_only_workloads`: accounting +
fail-stop bookkeeping is nonzero, discarding the receipt costs strictly less
than consuming it (by ~1–3 instructions/frame across all six pairs), and the
per-frame accounting cost is virtually invariant between default and CRC-32
framing (`+69.27` vs `+69.27` on writes; `+177.76` vs `+172.80` on
`StreamReader`; `+47.34` vs `+54.34` on `SliceReader`).

Nothing changes in the public API. The wall-clock positioned-read benchmark
resolved no forward regression, and receipts eliminate application wire
arithmetic and per-lookup allocation. A separate uncounted reader or writer type
is not justified by these counts.

## Threats to validity

- **Single pinned environment.** Instruction counts are valid only in the
  recorded container/toolchain; a different `rustc`/LLVM shifts absolute values.
  Only the within-run paired deltas are portable in meaning, not the absolutes.
- **`*_direct` is a modelled baseline, not a shipped path.** It reuses one
  builder and one `Cursor<&mut Vec<u8>>` sink to mirror the accounted arms as
  closely as possible, but it is bench code; if it drifts from what the
  `StreamWriter`/`StreamReader` actually do around framing, the isolated delta
  absorbs that drift. Writer setup asserts direct/accounted byte parity before
  measurement, and all read arms use the same non-inlined payload consumer, but
  function-boundary codegen can still differ.
- **DCE is compiler-dependent.** The claim that the discarded-receipt path costs
  ≤ the consumed-receipt path relies on LLVM eliminating dead receipt
  arithmetic; a different optimizer might not, which would itself be the finding
  rather than an error.
- **Mock sink, not a syscall.** Framing writes into an in-memory `Cursor`, so
  these counts are the library's own accounting instructions, not I/O. Do not
  infer a production percentage from them — that is A1's job, and this doc makes
  no end-to-end attribution.
- **24-byte uniform payloads.** Accounting is per-frame and per-I/O-call, so it
  is largely payload-size-independent; but a workload with wildly varying sizes
  exercises buffer growth the steady-state loop here does not.
