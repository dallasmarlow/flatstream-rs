# Findings: static durability-policy cost and checkpoint cadence

**Author:** maintainer-directed E3 implementation (instruction counts refreshed in A5)
**Date:** 2026-11-09 (initial E3 collection: 2026-07-24)
**Status:** complete — per-frame policy dispatch instruction counts refreshed in
A5 with split `framing_only_workloads` and `end_to_end_workloads` Gungraun
groups on `rustc 1.99.0` (`docs/benchmark/raw/a5_instruction_counts.txt`);
Criterion cadence runs and earlier snapshots retained locally.

## Hypothesis

The zero-sized `NoSync` specialization should preserve the pre-policy write
path. Installing a static policy that does not fire adds a small monomorphized
counter/compare cost but no allocation or dynamic dispatch. Once a policy
fires, storage checkpoint latency should dominate and scale with the chosen
cadence; there is no cadence-independent “fsync cost per record.”

## Methodology

### Environment

Record the exact `rustc`, dependency lock, host, and filesystem in each raw
snapshot. Wall-clock results are machine-specific. Instruction counts are
comparable only inside the pinned `scripts/instruction_counts.sh` environment.

### Commands

Run one group at a time on an otherwise idle machine:

```bash
scripts/bench_isolated.sh e3_sync_dispatch sync_policy Dispatch -- --locked
scripts/bench_isolated.sh e3_sync_file sync_policy Cadence -- --locked
scripts/bench_isolated.sh a1_durability write_pipeline_decomposition \
  Durability -- --features crc32 --locked
scripts/instruction_counts.sh
```

`Sync Policy Dispatch` compares the default writer, an installed policy that is
not due, and one mock checkpoint after 1,000 frames. The mock sink isolates
policy machinery; it is not evidence about storage durability latency.

`Sync Policy File Cadence` uses `BufWriter<File>` and real `sync_data` calls at
different frame cadences. `A1 Durability Cadence` repeats the comparison inside
the terminal-journaling workload with framing, CRC-32, index updates, and an
identical record stream.

Allocation behavior is categorical rather than timed:
`tests/allocation.rs` requires both simple-mode writes and a policy-enabled loop
containing a checkpoint to allocate and reallocate exactly zero times in steady
state.

## Findings

### F1. Static policy decision cost

`docs/benchmark/raw/e3_sync_dispatch.txt` measures 1,000 frames per Criterion
iteration:

| Configuration | ns/frame | Delta from default |
|---|---:|---:|
| default `NoSync` | 2.141 | — |
| installed frame-count policy, not due | 2.423 | **+0.281 ns (+13.1%)** |
| installed policy, one mock checkpoint | 2.439 | **+0.298 ns (+13.9%)** |

The selected design achieves zero overhead only for the default type
specialization. Installing a policy is cheap in absolute terms but is not
“free”: its counter and comparison are visible on this extremely small mock
sink workload. One mock checkpoint adds only ~0.017 ns/frame beyond observing
the policy; that number says nothing about real storage.

Both simple mode and the policy-enabled checkpoint loop allocate and reallocate
exactly zero times in the armed steady-state tests.

### F2. Real file checkpoint cadence

`docs/benchmark/raw/e3_sync_file.txt` writes 100 frames through
`BufWriter<File>`:

| Policy | Batch time | Amortized ns/frame | Approx. ms/checkpoint |
|---|---:|---:|---:|
| sync every frame | 372.49 ms | 3 724 900 | 3.72 |
| sync every 10 frames | 39.953 ms | 399 530 | 4.00 |
| sync every 100 frames | 4.389 ms | 43 890 | 4.39 |

Checkpoint count, not policy dispatch, determines elapsed time. The roughly
3.7–4.4 ms/checkpoint range is this filesystem/device only.

### F3. Cadence inside the journaling workload

`docs/benchmark/raw/a1_durability.txt` repeats the terminal-journaling shape
over 16 records:

| Policy | 16-record time | Amortized ms/record |
|---|---:|---:|
| sync every frame | 55.617 ms | 3.476 |
| sync every 4 frames | 14.400 ms | 0.900 |
| sync every 16 frames | 4.342 ms | 0.271 |

The near-linear cadence response is the result A1's original single
once-per-1,000 rung could not establish. “Durability dominates” is meaningful
only after naming the checkpoint policy.

### F4. Instruction counts

The A5 pinned aarch64 Linux Gungraun run
(`docs/benchmark/raw/a5_instruction_counts.txt`; `rustc 1.99.0 (b940084d7
2026-09-28)`, LLVM `23.1.1`, `aarch64-unknown-linux-gnu` in
`rust:1.99.0-bookworm`, `valgrind-3.19.0`, `gungraun-runner 0.19.4`,
`flatbuffers 25.12.19`, `crc32fast 1.5.0`) counted 100 default writes across
both the isolated `framing_only_workloads` group (pre-warmed internal
`FlatBufferBuilder` and preallocated 8 KiB `CountedDurable` sink, returning the
writer outside Callgrind's measured section) and the `end_to_end_workloads`
continuity group:

| Group | Configuration | Instructions / 100 frames | Delta |
|---|---|---:|---:|
| `framing_only_workloads` | `framing_write_default_warmed` (`NoSync`) | 34,943 | — |
| `framing_only_workloads` | `framing_write_static_sync_policy_not_due` (`SyncEveryNFrames(101)`) | 35,645 | **+702 (+2.01%; +7.02/frame)** |
| `framing_only_workloads` | `framing_write_static_sync_policy_once` (`SyncEveryNFrames(100)`) | 35,654 | **+711 (+2.03%; +7.11/frame)** |
| `end_to_end_workloads` | `write_default` (`NoSync`) | 38,859 | — |
| `end_to_end_workloads` | `write_static_sync_policy_not_due` (`SyncEveryNFrames(101)`) | 39,353 | **+494 (+1.27%; +4.94/frame)** |
| `end_to_end_workloads` | `write_static_sync_policy_once` (`SyncEveryNFrames(100)`) | 39,363 | **+504 (+1.30%; +5.04/frame)** |

The instruction result confirms the wall-clock mechanism: an installed
`SyncEveryNFrames` policy has a small, predictable counter/decision cost
(**7.02 instructions/frame** in `framing_only_workloads` and **4.94
instructions/frame** in `end_to_end_workloads`), while executing the single mock
checkpoint adds only **9–10 instructions** across the 100-frame workload.

## Conclusion

The default writer remains a zero-sized, statically dispatched `NoSync`
specialization. An installed non-triggering `SyncEveryNFrames` policy costs
about 0.281 ns and **4.94–7.02 instructions per frame** in the mock-sink
workloads and zero allocations; real durability latency is orders of magnitude
larger and scales with checkpoint count. Every latency claim must name cadence,
filesystem, device, OS, and sync mode.

`SyncEveryInterval` was restored by owner direction. Its per-accepted-frame
monotonic clock check is deliberately opt-in and is not measured here.
Applications may alternatively schedule manual syncs externally.

## Threats to validity

- A mock `Durable` sink measures policy instructions, not persistence.
- Checkpoints delegate to the standard library, which on Apple platforms
  issues `fcntl(F_FULLFSYNC)` for both sync modes (verified in the Rust 1.97.1
  sources; this bullet previously claimed plain `fsync`). Measured sync
  latencies therefore include a full drive-write-cache flush.
- SSD/filesystem cache behavior can move absolute sync latency substantially.
- A cadence measured at 16 or 100 records must not be extrapolated to every
  application batching policy.
