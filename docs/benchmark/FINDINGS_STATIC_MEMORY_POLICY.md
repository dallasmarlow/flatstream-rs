# Findings: static memory-policy dispatch

**Author:** maintainer-directed memory-policy refactor (instruction counts refreshed in A5)
**Date:** 2026-07-25
**Updated:** 2026-11-12 (clean-tree A5 refresh at `753e618`)
**Status:** complete — writer instruction counts refreshed in A5 with split
`framing_only_workloads` and `end_to_end_workloads` Gungraun groups on
`rustc 1.99.0` at clean commit `753e618`
(`docs/benchmark/raw/a5_instruction_counts.txt`); Criterion and historical
`e3`/`e4` snapshots retained locally.

## Hypothesis

Replacing `Option<Box<dyn MemoryPolicy>>` and the boxed writer builder factory
with generic policy state should:

1. remove all memory-policy work from the default `NoMemoryPolicy` path;
2. make installed policy calls monomorphized and inlineable;
3. preserve the real algorithmic cost of an installed adaptive policy; and
4. preserve zero-allocation steady state and reclamation behavior.

“Dispatch-free” does not mean an installed policy does no work. Capacity reads,
the baseline gate, and adaptive counters still execute when configured.

## Methodology

### Wall clock

Collected one Criterion group at a time on the Apple M4 / macOS / Rust 1.97.1
environment stamped in the raw files:

```bash
scripts/bench_isolated.sh e4_memory_writer \
  memory_policy_benchmarks policy_overhead -- --locked
scripts/bench_isolated.sh e4_memory_reader_recheck \
  memory_policy_benchmarks reader_policy_overhead -- --locked
```

`GateOpenNoOp` sets a one-byte baseline so the installed-policy backend must
read capacity, pass the baseline gate, and invoke a statically known no-op
decision. The adaptive arm keeps the same open gate but runs its real
bookkeeping without reclaiming.

### Instruction counts

`scripts/instruction_counts.sh` runs the 100-frame writer workloads in the
pinned aarch64 Linux container (`rust:1.99.0-bookworm`, `rustc 1.99.0
(b940084d7 2026-09-28)`, LLVM `23.1.1`, `aarch64-unknown-linux-gnu`,
`valgrind-3.19.0`, `gungraun-runner 0.19.4`, `flatbuffers 25.12.19`,
`crc32fast 1.5.0`). Raw output: `docs/benchmark/raw/a5_instruction_counts.txt`.
The initial E4 refactor transition (`e3_instruction_counts.txt` →
`e4_instruction_counts.txt` on `rustc 1.97.1`) is also retained locally for the
historical `Option`-removal comparison in §F1.

## Findings

### F1. Default writer (initial `Option<Box<dyn MemoryPolicy>>` removal)

In the initial E4 transition (`rustc 1.97.1`), the pinned default writer fell
from 27,592 to 26,771 instructions per 100 frames after removing the `Option`
check:

- **−821 instructions / 100 frames**
- **−8.21 instructions/frame**
- **−2.98 %**

This is the categorical goal: the default type now carries the zero-sized
`NoMemoryPolicy`, and its backend call inlines away.

### F2. Installed writer policy

| Configuration | Criterion ns/write | Delta from default |
|---|---:|---:|
| `NoMemoryPolicy` default | 8.329 | — |
| static gate-open no-op | 8.353 | +0.024 ns (+0.29%; confidence intervals overlap) |
| static adaptive, inactive | 10.826 | +2.498 ns (+30.0 %) |

Criterion cannot resolve a cost for the static no-op policy. In the A5
refreshed pinned instruction-count run at clean commit `753e618`
(`docs/benchmark/raw/a5_instruction_counts.txt`, `rustc 1.99.0` / LLVM `23.1.1`),
the matched-sink `framing_only_workloads` group compares `NoMemoryPolicy`
against `GateOpenNoOp` (1-byte baseline) over an identical pre-warmed
`FlatBufferBuilder` and preallocated 8 KiB `CountedDurable` sink:

| Group | Configuration | Instructions / 100 frames | Delta |
|---|---|---:|---:|
| `framing_only_workloads` | `framing_write_default_warmed` (`NoMemoryPolicy`) | 34,943 | — |
| `framing_only_workloads` | `framing_write_static_memory_policy_not_due` (`GateOpenNoOp`) | 34,940 | **−3 (−0.01%; −0.03/frame)** |
| `end_to_end_workloads` | `write_default` (`NoMemoryPolicy`, `Cursor<&mut Vec<u8>>`) | 38,858 | — |
| `end_to_end_workloads` | `write_static_memory_policy_not_due` (`GateOpenNoOp`, `Cursor<Vec<u8>>`) | 38,336 | −522 (sink-wrapper difference; see note) |

Under `rustc 1.99.0` (LLVM 23.1.1), when the internal builder is pre-warmed and
`GateOpenNoOp::should_reset` returns `None` unconditionally, LLVM inlines
`WriterMemoryPolicy::after_write` and optimizes the baseline comparison +
no-op decision down to **zero measurable instruction overhead** (−3 instructions
across 100 frames in `framing_only_workloads`). (In `end_to_end_workloads`,
`write_default` writes to `Cursor<&mut Vec<u8>>` while
`write_static_memory_policy_not_due` writes to `Cursor<Vec<u8>>` and calls
`into_inner()`, so the −522 delta there reflects sink construction rather than
policy dispatch; the matched-sink `framing_only_workloads` pair is the
authoritative arbiter.) The adaptive policy's larger wall-clock delta (+2.498
ns/write) is its actual ratio/counter logic.

### F3. Reader policy

The required reader recheck measured 5.380 µs per 1,000 frames without a policy
and 5.289 µs with the static gate-open no-op. The apparent 1.7 % improvement is
not attributed to the policy; it is a code-layout/codegen effect. What survives
the recheck is narrower: installing the static no-op policy produced **no
reader regression detectable by this harness**.

### F4. Correctness and allocation

The existing writer/reader reclamation suite passes unchanged, including custom
builder factories and deferred reader shrink. The default marker, policy state,
and custom factory are all concrete generic types; no policy/factory `Box` or
vtable remains. Allocation tests continue to report exactly zero allocations
and reallocations in warmed steady-state loops.

The explicit oscillation workload (`e4_memory_reclamation.txt`) remains an
intentional cost/footprint trade: ten grow-shrink cycles take 1.167 ms with
adaptive reclamation versus 0.427 ms while retaining the high-water allocation
(2.73× CPU). Static dispatch removes indirection; it does not make allocator
churn free.

## Conclusion

Memory policies are statically dispatched on both writer and reader. Removing
the `Option<Box<dyn MemoryPolicy>>` indirection eliminated 8.21
instructions/frame from the default writer path. Under `rustc 1.99.0` (LLVM
23.1.1), an installed gate-open no-op policy adds **zero measurable
instructions/frame** (−0.03/frame in `framing_only_workloads`) and no
resolvable wall-clock time in the writer microbenchmark; adaptive policy
bookkeeping remains measurable (+2.498 ns/write) because it is real policy work
rather than dispatch.

## Threats to validity

- Wall-clock deltas at hundredths of a nanosecond are below this workstation's
  stable resolution; instruction counts are the deciding instrument.
- The reader's apparent speedup is not a supported causal claim.
- Instruction deltas are valid only in the recorded pinned environment.
- Reclamation costs intentionally allocate when a policy fires; zero-allocation
  claims apply to warmed steady state, not the opt-in reclaim event.
