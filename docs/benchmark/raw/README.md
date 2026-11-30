# Raw benchmark output

Gitignored, machine-local Criterion output used to verify the summarized tables
in the `FINDINGS_*.md` docs. Raw `.txt` files in this directory are deliberately
excluded from release commits.

Produce them with `scripts/bench_isolated.sh`, which runs **one benchmark group
at a time** and stamps each new file with the date, toolchain, host/CPU, git
revision and dirty state, `Cargo.lock` digest, selector variables, and exact
command:

```bash
scripts/bench_isolated.sh e1_file          vectored_framing 'file/' -- --features crc32 --locked
scripts/bench_isolated.sh e1_tcp           vectored_framing 'tcp/' -- --features crc32 --locked
scripts/bench_isolated.sh e1_bufwriter     vectored_framing bufwriter -- --features crc32 --locked
scripts/bench_isolated.sh a1_write_pipeline write_pipeline_decomposition Decomposition -- --features crc32 --locked
scripts/bench_isolated.sh e3_sync_dispatch sync_policy Dispatch -- --locked
scripts/bench_isolated.sh e3_sync_file     sync_policy Cadence -- --locked
scripts/bench_isolated.sh a1_durability    write_pipeline_decomposition Durability -- --features crc32 --locked
scripts/bench_isolated.sh e4_memory_writer memory_policy_benchmarks policy_overhead -- --locked
scripts/bench_isolated.sh e4_memory_reader_recheck memory_policy_benchmarks reader_policy_overhead -- --locked
scripts/bench_isolated.sh e4_memory_reclamation memory_policy_benchmarks oscillation_reclamation -- --locked
scripts/bench_isolated.sh e5_positioned_reads positioned_reads Positioned -- --features crc32 --locked
scripts/bench_isolated.sh e5_forward_position positioned_reads Tracking -- --features crc32 --locked

# A3 / E5 read-path copy cost and SliceReader verification:
scripts/bench_isolated.sh a3_read_copy_default read_path_copy 'default/' -- --features crc32 --locked
scripts/bench_isolated.sh a3_read_copy_crc32   read_path_copy 'crc32/'   -- --features crc32 --locked
scripts/bench_isolated.sh a3_read_copy_crc32_recheck read_path_copy 'crc32/262144B' -- --features crc32 --locked
scripts/bench_isolated.sh e5_read_path_copy_default  read_path_copy 'default/' -- --features crc32 --locked
scripts/bench_isolated.sh e5_read_path_copy_crc32    read_path_copy 'crc32/'   -- --features crc32 --locked

# A6/A7/A8/A9 isolated collections:
scripts/bench_isolated.sh a6_agent_memory_pressure agent_workloads 'agent_workloads/memory_pressure' -- --features comparative_bench,all_checksums --locked
scripts/bench_isolated.sh a7_comparative_small     comparative_benchmarks 'Small Dataset' -- --features comparative_bench --locked
scripts/bench_isolated.sh a7_comparative_large     comparative_benchmarks 'Large Dataset' -- --features comparative_bench --locked
scripts/bench_isolated.sh a7_simple_numeric        simple_benchmarks      'Simple Streams \(Numeric\)' -- --features comparative_bench --locked
scripts/bench_isolated.sh a7_simple_string         simple_benchmarks      'Simple Streams \(String16\)' -- --features comparative_bench --locked
scripts/bench_isolated.sh a8_bufread_eof_probe     read_path_copy         'A8 BufRead EOF Probe' -- --features crc32 --locked
scripts/bench_isolated.sh a9_write_batch           sync_policy            'A9 Write Batch Adjudication' -- --locked

# Required rechecks recorded by the findings docs:
scripts/bench_isolated.sh a1_64b_recheck       write_pipeline_decomposition 64B -- --features crc32 --locked
scripts/bench_isolated.sh e1_file_recheck      vectored_framing 'file/default' -- --features crc32 --locked
scripts/bench_isolated.sh e1_bufwriter_recheck vectored_framing bufwriter -- --features crc32 --locked
```

Running the whole suite in one pass is not equivalent. On the development
laptop, unchanged code drifted −24% and +57% between consecutive full runs, and
that drift manufactured a 34% "win" that did not survive isolation
(`FINDINGS_VECTORED_FRAMING.md` threat T1). One group at a time, machine
otherwise idle.

Use a distinct slug when re-collecting on different hardware if both local
snapshots should be retained; each header records the producing environment.

Snapshots collected before the current stamping format do not contain every
field above. In particular, a legacy header without git/dirty/lock metadata
cannot prove the exact source revision on its own. Keep those files as the raw
historical record, apply the limitations stated in their findings document, and
do not promote them into a new or final-hardened performance claim without a
same-revision recollection.

## Expected local snapshots

| Snapshot | Cited by | State |
|---|---|---|
| `a1_write_pipeline.txt` | `FINDINGS_WRITE_PIPELINE_DECOMPOSITION.md` | complete |
| `a1_64b_recheck.txt` | `FINDINGS_WRITE_PIPELINE_DECOMPOSITION.md` threat T1 | complete; required CRC cross-check recheck |
| `e1_file.txt` | `FINDINGS_VECTORED_FRAMING.md` | complete |
| `e1_file_recheck.txt` | `FINDINGS_VECTORED_FRAMING.md` threat T1 | complete; required surprising-result recheck |
| `e1_tcp.txt` | `FINDINGS_VECTORED_FRAMING.md` | complete |
| `e1_bufwriter.txt` | `FINDINGS_VECTORED_FRAMING.md` | complete |
| `e1_bufwriter_recheck.txt` | `FINDINGS_VECTORED_FRAMING.md` threat T1 | complete; required surprising-result recheck |
| `e3_sync_dispatch.txt` | `FINDINGS_SYNC_POLICY.md` | complete |
| `e3_sync_file.txt` | `FINDINGS_SYNC_POLICY.md` | complete |
| `a1_durability.txt` | `FINDINGS_SYNC_POLICY.md` | complete |
| `e3_instruction_counts.txt` | historical E3 pre-memory-refactor snapshot | superseded by `e4_instruction_counts.txt` |
| `e4_memory_writer.txt` | `FINDINGS_STATIC_MEMORY_POLICY.md` | complete |
| `e4_memory_reader_recheck.txt` | `FINDINGS_STATIC_MEMORY_POLICY.md` | complete; required reader recheck |
| `e4_memory_reclamation.txt` | `FINDINGS_STATIC_MEMORY_POLICY.md` | complete |
| `e4_instruction_counts.txt` | `FINDINGS_STATIC_MEMORY_POLICY.md`, `FINDINGS_SYNC_POLICY.md` | historical pre-final-writer snapshot; refreshed by `a5_instruction_counts.txt` |
| `e5_positioned_reads.txt` | `FINDINGS_POSITIONED_READS.md` | complete |
| `e5_forward_position.txt` | `FINDINGS_POSITIONED_READS.md` | complete |
| `a2_position_accounting.txt` | `FINDINGS_POSITION_ACCOUNTING.md` | historical pre-final-writer snapshot; refreshed by `a5_instruction_counts.txt` |
| `a3_read_copy_default.txt` | `FINDINGS_READ_PATH_COPY.md` | complete; Apple M4 Pro |
| `a3_read_copy_crc32.txt` | `FINDINGS_READ_PATH_COPY.md` | complete; Apple M4 Pro |
| `a3_read_copy_crc32_recheck.txt` | `FINDINGS_READ_PATH_COPY.md` | complete; required CRC-32 256 KiB recheck |
| `e5_read_path_copy_default.txt` | `FINDINGS_READ_PATH_COPY.md` | complete; E5 `SliceDeframer`/`SliceReader` default verification |
| `e5_read_path_copy_crc32.txt` | `FINDINGS_READ_PATH_COPY.md` | complete; E5 `SliceDeframer`/`SliceReader` CRC-32 verification |
| `a5_instruction_counts.txt` | `FINDINGS_POSITION_ACCOUNTING.md`, `FINDINGS_SYNC_POLICY.md`, `FINDINGS_STATIC_MEMORY_POLICY.md`, `FINDINGS_READ_PATH_COPY.md` | complete; pinned `rust:1.99.0-bookworm` Linux/Gungraun (`framing_only_workloads` + `end_to_end_workloads`) |
| `b3_post_write_observer.txt` | `FINDINGS_POST_WRITE_OBSERVER.md` | historical pre-final-writer Criterion snapshot |
| `b3_instruction_counts.txt` | `FINDINGS_POST_WRITE_OBSERVER.md` | historical pre-final-writer instruction snapshot |
| `d_point_read_counted.txt` | `FINDINGS_POSITIONED_READS.md` | corrected counted point-read snapshot |
| `a4_compressible_*.txt` | `FINDINGS_COMPRESSION_FEASIBILITY.md` | complete; three sizes plus required 64 KiB recheck |
| `a4_incompressible_*.txt` | `FINDINGS_COMPRESSION_FEASIBILITY.md` | complete; three deterministic control sizes |
| `a6_agent_memory_pressure.txt` | `BENCHMARKING_GUIDE.md` | complete; consolidated `agent_workloads/memory_pressure` verification |
| `a7_comparative_small.txt` | `FINDINGS_COMPARATIVE.md` | complete; `Small Dataset (100 events)` workflow + equal-work field consumption |
| `a7_comparative_large.txt` | `FINDINGS_COMPARATIVE.md` | complete; `Large Dataset (~2.4 MiB)` workflow + equal-work field consumption |
| `a7_simple_numeric.txt` | `FINDINGS_COMPARATIVE.md` | complete; `Simple Streams (Numeric)` write+read and read-only isolation |
| `a7_simple_string.txt` | `FINDINGS_COMPARATIVE.md` | complete; `Simple Streams (String16)` write+read and read-only isolation |
| `a8_bufread_eof_probe.txt` | `FINDINGS_BUFREAD_EOF_PROBE.md` | complete; `A8 BufRead EOF Probe` 64 B and 4 KiB default/CRC-32 comparison |
| `a9_write_batch.txt` | `FINDINGS_WRITE_BATCH.md` | complete; `A9 Write Batch Adjudication` per-message vs batch sizes 8, 32, 128 |

Criterion snapshots above were collected one group at a time on macOS Apple
Silicon (`Apple M4` / `Apple M4 Pro` under Rust `1.97.1` for the `v0.2.8`
studies and `Apple M4 Pro` under Rust `1.99.0` for the `v0.2.9` `e5_read_path_copy_*`
and `a6_*`–`a9_*` studies, as stamped in each file's header). Instruction counts
(`a5_instruction_counts.txt`) use the pinned `rust:1.99.0-bookworm` aarch64
Linux container recorded in their header. Absolute values
remain environment-specific; the findings documents state where repeated runs
were inconsistent rather than selecting the favourable result.
