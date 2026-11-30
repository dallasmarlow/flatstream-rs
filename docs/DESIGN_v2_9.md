# Design Document: flatstream-rs v2.9 — Borrowed-Slice Reader, Normative Manifest Contract, and Benchmark Adjudications

**Version:** 1.1
**Status:** Implemented (`v0.2.9` release)
**Author:** Dallas Marlow
**Date:** 2026-11-09
**Updated:** 2026-11-13

## 1. Overview

`v0.2.9` completes the pre-`0.3.0` engineering, durability, and measurement
foundations while keeping the wire format permanently headerless and byte-for-byte
unchanged (`[u32 LE payload_len][optional checksum][payload]`,
`docs/WIRE_FORMAT_SPEC.md`):

1. **Borrowed-slice reader (`SliceDeframer`, `SliceReader`, `SliceMessages`,
   `SliceTypedMessages`) and shared `&T` strategy impls** — parses complete wire
   streams directly over a borrowed `&'src [u8]` slice (such as an `mmap` region
   or an already-resident buffer), yielding `&'src [u8]` payload subslices with
   zero payload copies and zero heap allocations from the first frame while
   preserving full state-machine parity with `StreamReader`. Blanket `&T` impls
   on `Framer`, `Deframer`, `RetrySafeDeframer`, and `SliceDeframer` let callers
   share non-`Copy` composed strategies across readers, writers, and recovery.
2. **Normative manifest contract (`flatstream::manifest`) and single-pass
   recovery (`recover_with`, `recover_file_with`)** — provides a deterministic,
   domain-separated CRC-32/ISO-HDLC protected `MANIFEST` v1 format, rolling
   write-time segment hashing (`SegmentDigest`, `DigestWriter`), `O(1)` segment
   sealing (`Manifest::seal_segment` with optional `content_hash`), single-pass
   visitor recovery reusing caller `&mut Vec<u8>` scratch
   (`SegmentEntry::recover_segment_file_with`), and self-healing reopen orphan
   reconciliation (`Manifest::contains_file`, `Manifest::purge_untracked_files`)
   so persistent journals and segment sets never open a headerless stream under
   the wrong framing, checksum width, or schema generation.
3. **Writer fault-injection harness, fuzz hardening, and API hygiene** — adds
   deterministic partial-write, interrupted-write, and mid-frame error sweeps
   (`FaultyWriter` in `tests/harness/faulty_writer.rs`, exercised in
   `tests/io_fault_injection.rs`), `StreamReader` / `SliceReader` / `recover` /
   `recover_with` parity and canonical CRC-repaired manifest fuzzing (`fuzz/`,
   `fuzz/dictionary.dict`), `O(1)` scalar `Debug` across `StreamWriter`,
   `SegmentEntry`, and `DigestWriter`, crate-wide `#![warn(missing_docs)]`
   (enforced under `rustdoc -D warnings`), and MSRV `1.99.0`.
4. **Empirical baseline refresh and API adjudications** — refreshes pinned
   Gungraun instruction counts (`FINDINGS_POSITION_ACCOUNTING.md`,
   `FINDINGS_SYNC_POLICY.md`, `FINDINGS_STATIC_MEMORY_POLICY.md`), measures
   `SliceReader` against `StreamReader` (`FINDINGS_READ_PATH_COPY.md`),
   consolidates the agent mixed-size workload benchmarks
   (`benches/agent_workloads.rs`), completes equal-work comparative benchmarks
   (`FINDINGS_COMPARATIVE.md`), and formally adjudicates and declines both a
   `BufRead::fill_buf()` header probe (`FINDINGS_BUFREAD_EOF_PROBE.md`) and a
   `StreamWriter::write_batch` API (`FINDINGS_WRITE_BATCH.md`).

---

## 2. Borrowed-Slice Reader (`SliceDeframer` and `SliceReader`)

### 2.1 Motivation and Copy-Free Scope

`StreamReader<R, D, M>` reads from an arbitrary `std::io::Read` source, which
requires copying each frame's payload once into the reader's reusable `Vec<u8>`
buffer (`FINDINGS_READ_PATH_COPY.md`). When a caller already holds the wire
bytes in memory (for example, via a read-only `mmap` of a sealed segment or an
in-memory buffer), that staging copy and `Vec<u8>` allocation are unnecessary.

`SliceDeframer` (`src/framing.rs`) and `SliceReader<'src, D>` (`src/reader.rs`)
provide the borrowed-slice fast path:

- `SliceDeframer::deframe_slice(&self, src: &[u8], pos: &mut usize) -> Result<Option<Range<usize>>>`
  parses one frame starting at `*pos`, validates bounds, checksums, and any
  configured `Validator`, invokes any `ObserverDeframer` callback, advances
  `*pos`, and returns the `Range<usize>` of the payload inside `src`.
- `SliceReader<'src, D>` wraps `&'src [u8]` and a `SliceDeframer` strategy `D`,
  yielding `&'src [u8]` payload slices whose lifetime `'src` is tied to the
  source slice rather than the reader's mutable borrow (`&mut self`).
- Built-in implementations cover `DefaultDeframer`, `ChecksumDeframer<C>`,
  `ValidatingDeframer<D, V>`, and `ObserverDeframer<D, C>`.

**Honest scope:** `SliceReader` is end-to-end copy-free when `src` is already
resident in borrowed memory (such as an `mmap` or in-memory buffer). Calling
`std::fs::read` to load a file into a `Vec<u8>` before constructing a
`SliceReader` still copies the file once during `std::fs::read`, and checksummed
deframers still scan payload bytes to compute the checksum.

### 2.2 State-Machine Parity with `StreamReader`

`SliceReader` enforces byte-for-byte state-machine parity with `StreamReader`:

- **Clean EOF vs. torn frame:** `pos == src.len()` at a frame boundary returns
  `Ok(None)` without poisoning. Any fewer bytes than a complete header or
  declared payload returns `Err(ErrorKind::UnexpectedEof)` and poisons the
  reader.
- **Advance-before-verify accounting:** `pos` advances as header and payload
  bytes are consumed and *before* checksum verification or payload validation,
  matching `CountingReader` on `StreamReader`.
- **Fail-stop poisoning and `u64::MAX` overflow:** Any error that consumed one
  or more bytes (`UnexpectedEof`, `InvalidFrame`, `ChecksumMismatch`,
  `ValidationFailed` on the built-in deframers, or stream-position overflow past
  `u64::MAX` when configured with `with_start_offset`) poisons the reader so
  subsequent reads return `Err(ErrorKind::Poisoned)`; a zero-byte error from a
  custom `SliceDeframer` leaves `is_poisoned() == false` (matching `StreamReader`).

### 2.3 Measured Performance (`FINDINGS_READ_PATH_COPY.md`)

On an Apple M4 Pro (`rustc 1.99.0`, clean commit `753e618`), `SliceDeframer` and
`SliceReader` eliminate the payload copy across all payload sizes
(`e5_read_path_copy_default.txt`, `e5_read_path_copy_crc32.txt`; see
`docs/benchmark/FINDINGS_READ_PATH_COPY.md` §E5):

| Framing | Payload Size | `Deframer::read_and_deframe` (`read_copy`, uncounted) | `SliceDeframer` (`deframe_slice`, uncounted) | `SliceReader` (`slice_reader`, accounted) | `SliceReader` vs `read_copy` |
|---|---:|---:|---:|---:|---:|
| `DefaultDeframer` | 64 B | `2.12 ns` | `0.64 ns` | `3.08 ns` | `0.69×` (`+45.5%`; `+47.34` insns accounting vs uncounted `read_copy`) |
| `DefaultDeframer` | 4 KiB | `60.29 ns` | `3.61 ns` | `3.99 ns` | `15.1×` (`−93.4%`) |
| `DefaultDeframer` | 64 KiB | `803.62 ns` | `8.29 ns` | `5.57 ns` | `144×` (`−99.3%`) |
| `DefaultDeframer` | 256 KiB | `3.32 µs` | `5.83 ns` | `6.75 ns` | `491×` (`−99.8%`) |
| `ChecksumDeframer<Crc32>` | 64 B | `6.86 ns` | `3.56 ns` | `4.87 ns` | `1.41×` (`−29.0%`) |
| `ChecksumDeframer<Crc32>` | 4 KiB | `397.83 ns` | `336.51 ns` | `338.13 ns` | `1.18×` (`−15.0%`) |
| `ChecksumDeframer<Crc32>` | 64 KiB | `6.69 µs` | `5.63 µs` | `5.64 µs` | `1.19×` (`−15.8%`) |
| `ChecksumDeframer<Crc32>` | 256 KiB | `26.19 µs` | `22.64 µs` | `22.65 µs` | `1.16×` (`−13.5%`) |

In the pinned Gungraun instruction-count suite (`FINDINGS_POSITION_ACCOUNTING.md`),
`SliceReader`'s single-cursor position accounting costs `+47.34`
instructions/frame (default) and `+54.34` instructions/frame (CRC-32) over bare
`SliceDeframer::deframe_slice`, roughly one-quarter of `StreamReader`'s
`CountingReader` wrapper cost (`+177.76` / `+172.80` instructions/frame).

---

## 3. Normative Manifest Contract (`src/manifest.rs`) and Single-Pass Recovery (`src/recover.rs`)

### 3.1 Why a Manifest Layer Instead of an In-Band Stream Header

Because `flatstream` wire streams are permanently headerless
(`docs/WIRE_FORMAT_SPEC.md`), a plain `DefaultDeframer` handed a checksummed
stream cannot distinguish checksum bytes from payload bytes and will silently
mis-frame (`tests/wire_format_corpus.rs`). Persistent journals and segment sets
solve this out-of-band by storing a normative `MANIFEST` file beside their
segment files (`src/manifest.rs`).

To keep the crate root focused and module dependencies strictly acyclic:
- `ChecksumAlgoId` lives in `src/checksum.rs` (re-exported at crate root and in
  `flatstream::manifest`), and `Checksum::algo_id(&self) -> ChecksumAlgoId` has
  no default body so custom `Checksum` implementations must explicitly choose
  `ChecksumAlgoId::Custom(128..=255)`.
- Crate root (`src/lib.rs`) re-exports from `manifest` only the six core domain
  types (`Manifest`, `SegmentEntry`, `SegmentState`, `SequenceRange`,
  `FramingProfile`, `HasFramingProfile`); operational primitives (`DigestWriter`,
  `SegmentDigest`, `sync_dir`, `compute_file_digest`, `compute_slice_digest`,
  `validate_segment_file_name`) and format constants stay scoped under
  `flatstream::manifest`.

### 3.2 Binary Layout and Integrity

Every encoded v1 `Manifest` is deterministic (no timestamps, hostnames, or
random bytes; minimum valid encoded size `MIN_MANIFEST_BYTES = 33` for a 1-byte
`app_id`, empty `default_schema_id`, and 0 segments) and protected by two
unconditional, domain-separated CRC-32/ISO-HDLC (`0xEDB8_8320`, domain
`"flatstream.manifest.v1"`) checks. When the `crc32` feature is enabled
(default), CRC-32/ISO-HDLC updates dispatch to SIMD-accelerated
`crc32fast::Hasher`; under `--no-default-features`, an unconditional `const`
lookup table produces identical digests:

```text
Header (12 bytes):
  0..2   manifest_version: u16 LE (= 1)
  2..4   flags:            u16 LE (= 0, must be zero)
  4..8   total_byte_len:   u32 LE (total encoded byte length, including trailing CRC)
  8..12  header_crc32:     u32 LE (CRC-32/ISO-HDLC over "flatstream.manifest.v1" || bytes[0..8])

Body:
  app_id:                    [u16 LE len][UTF-8 bytes] (non-empty)
  default_framing:           [framing_generation: u16 LE (= 2)][checksum_algo: u8][checksum_width: u8]
  default_schema_generation: u32 LE (>= 1)
  default_schema_id:         [u16 LE len][UTF-8 bytes]
  segment_count:             u32 LE
  segments[segment_count] (min 26 bytes each):
    segment_id:              u64 LE
    file_name:               [u16 LE len][UTF-8 bytes] (single safe relative path component)
    framing:                 [framing_generation: u16 LE][checksum_algo: u8][checksum_width: u8]
    schema_generation:       u32 LE (>= 1)
    schema_id:               [u16 LE len][UTF-8 bytes]
    state:                   u8 (0 = Active, 1 = Sealed len-only, 2 = Sealed len + content_hash)
    [if state == 1 or 2]     byte_len: u64 LE
    [if state == 2]          content_hash: u64 LE (whole-file CRC-32/ISO-HDLC zero-extended to u64)
    entry_flags:             u8 (bit 0 = has_seq_range, bit 1 = has_frame_count; bits 2..7 MBZ)
    [if has_seq_range]       first_seq: u64 LE, last_seq: u64 LE (first_seq <= last_seq)
    [if has_frame_count]     frame_count: u64 LE
    metadata:                [u32 LE len][opaque bytes]

Trailer (4 bytes):
  total_byte_len - 4 .. total_byte_len:
    body_crc32:              u32 LE (CRC-32/ISO-HDLC over "flatstream.manifest.v1" || bytes[0..total_byte_len - 4])
```

- **Header CRC before length trust, exact length before body CRC:**
  `Manifest::decode` verifies `header_crc32` over `bytes[0..8]` *before* trusting
  `total_byte_len` (so a single-bit flip in `total_byte_len` fails immediately as
  `ErrorKind::ChecksumMismatch` rather than `UnexpectedEof` or an oversized
  allocation), checks `bytes.len() < declared_total_len` (`UnexpectedEof`) and
  `bytes.len() != declared_total_len` (`InvalidFrame` on trailing bytes), and
  then verifies `body_crc32`. Encoding `SegmentState` directly as `0` (`Active`),
  `1` (`Sealed` with `byte_len` only), and `2` (`Sealed` with `byte_len` +
  `content_hash`) makes `Active + content_hash` unrepresentable on the wire so
  every valid `Manifest` has a unique canonical byte encoding
  (`decoded.encode()? == bytes`).
- **Canonical `ChecksumAlgoId` numbering:** `0 = None (0 B)`, `1 = XxHash64 (8 B)`,
  `2 = Crc32 (4 B)`, `3 = Crc16 (2 B)`, `4..=127` reserved (rejected), and
  `128..=255 = Custom (0..=8 B)`.

### 3.3 Strategy Verification, Rolling Write-Time Sealing, and Single-Pass Recovery

- **Pre-open strategy verification (`HasFramingProfile`):** `DefaultFramer`,
  `ChecksumFramer<C>`, `DefaultDeframer`, `ChecksumDeframer<C>`, and all
  adapters (`BoundedFramer`, `ValidatingFramer`, `ValidatingDeframer`,
  `ObserverFramer`, `ObserverDeframer`, plus `&T`) implement `HasFramingProfile`.
  - `Manifest::verify_strategy(expected_app_id, &strategy, expected_schema_generation)`
    validates all structural invariants of the manifest, checks `app_id`,
    `default_framing`, and `default_schema_generation`, **and** verifies that
    every segment in `self.segments` matches `strategy` and
    `expected_schema_generation` (the safe default for homogeneous journals).
  - `Manifest::verify_defaults(expected_app_id, &strategy, expected_schema_generation)`
    validates structural invariants and checks `app_id`, `default_framing`, and
    `default_schema_generation` without requiring historical sealed segments to
    match the current defaults; multi-generation callers pair `verify_defaults`
    with per-segment `SegmentEntry::verify_strategy` or
    `SegmentEntry::recover_segment_file_with`.
- **Zero-reread segment sealing (`SegmentDigest`, `DigestWriter`, `Manifest::seal_segment`):**
  - Wrapping an active segment writer in `DigestWriter<W>` (`BufWriter<DigestWriter<File>>`
    or `DigestWriter<BufWriter<File>>`) accumulates `byte_len` and the rolling
    CRC-32/ISO-HDLC `content_hash` inline as frames are written — including an
    explicit `Write::write_vectored` override that hashes the exact accepted byte
    count so single-`writev` framing never degrades, plus `Durable` forwarding.
  - At rotation time, `Manifest::seal_segment(segment_id, byte_len, content_hash)`
    transitions `SegmentState::Active` to `SegmentState::Sealed { byte_len, content_hash }`
    in `O(1)` memory without re-reading the segment file from disk (`content_hash`
    is `Some(digest.content_hash())` when whole-file digest verification is
    desired, or `None` when per-frame checksums + exact `byte_len` suffice).
    `compute_file_digest` and `compute_slice_digest` remain available for
    offline/cold-file verification.
- **Single-pass visitor recovery (`recover_with`, `recover_file_with`,
  `SegmentEntry::recover_segment_file_with`):**
  - `recover_with(&mut reader, deframer, &mut scratch, on_frame)` and
    `recover_file_with(&mut file, deframer, &mut scratch, on_frame)` scan frames
    into caller-owned `scratch` and invoke `on_frame(ReadFrame<'_>)` for each
    valid frame in a single read pass. Any `Err` returned by `on_frame`
    propagates intact and never authorizes torn-tail classification or file
    truncation.
  - `SegmentEntry::recover_segment_file_with(dir, deframer, expected_schema_generation, &mut scratch, on_frame)`
    verifies framing and schema generation *before* opening the file:
    - **`SegmentState::Sealed { byte_len, content_hash }`:** Enforces
      `metadata().len() == byte_len`, `RecoveryEnd::CleanEof`,
      `report.last_good_offset == byte_len`, and any recorded `frame_count`
      without ever truncating a sealed segment; when `content_hash` is
      `Some(hash)`, verifies the whole-file CRC-32/ISO-HDLC digest in the same
      single read pass (bypassing `Crc32Reader` when `None`, while
      `SegmentEntry::verify_sealed_file` becomes an `O(1)`
      `metadata().len() == byte_len` check).
    - **`SegmentState::Active`:** Opens the segment read/write, runs
      `recover_file_with`, and only when `report.end == RecoveryEnd::TornTail`
      truncates the file to `report.last_good_offset` and calls `file.sync_all()`.
- **Crash-window commit-point contract and atomic persistence:**
  - `Manifest::write_to_dir(dir)` validates and encodes in memory, writes to
    sibling `MANIFEST.tmp`, calls `tmp_file.sync_all()` (`F_FULLFSYNC`/`fsync`
    on Unix; `FlushFileBuffers` on Windows), closes the handle, atomically
    renames `MANIFEST.tmp` over `MANIFEST` (POSIX `rename` on Unix;
    `FileRenameInfoEx` with `POSIX_SEMANTICS` on Windows NTFS), and calls
    `manifest::sync_dir(dir)` (`File::open(dir)?.sync_all()` on Unix; no-op in
    pure safe `std` on Windows where directory-handle/write-through rename flush
    requires Win32 FFI outside `#![forbid(unsafe_code)]`).
  - `MANIFEST` is the sole atomic commit point for multi-file lifecycles:
    (1) **Create/rotate:** materialize and `sync_all` the new segment file on
    disk *before* `add_active_segment` + `write_to_dir`; (2) **Retire:**
    `remove_segment` + `write_to_dir` *before* `std::fs::remove_file` +
    `manifest::sync_dir`; (3) **Reopen reconciliation:** after
    `Manifest::recover_dir` and strategy verification (`verify_strategy` or
    `verify_defaults`, confirming `app_id` before unlinking anything), call
    `Manifest::purge_untracked_files(dir, is_managed_file)` (backed by
    case-insensitive `Manifest::contains_file`) to unlink orphan segment files
    left by crashes in either window before opening new segments with
    `create_new(true)`.

---

## 4. Benchmark Consolidations and API Adjudications

1. **Equal-work comparative benchmarks (`FINDINGS_COMPARATIVE.md`):**
   `benches/comparative_benchmarks.rs` and `benches/simple_benchmarks.rs` now
   separate `borrowed_frame_only`, `borrowed_fields_consumed` (verified
   FlatBuffers vector and table field reads over both `StreamReader` and
   `SliceReader`), and `owned_fields_consumed` (`bincode`, `bincode_reused_buf`,
   `serde_json`). On 16-byte UTF-8 string payloads (`MinimalString`),
   `SliceReader` with verified table access (`47.14 ns/msg` write+read,
   `18.46 ns/msg` read-only) beats standard `bincode` (`54.12 ns/msg`) because
   FlatBuffers borrows `&str` zero-copy without allocating a heap `String` per
   message.
2. **`BufRead::fill_buf()` EOF probe — Declined (`FINDINGS_BUFREAD_EOF_PROBE.md`):**
   Replacing the two-call `read_exact` header probe with a `BufRead::fill_buf()`
   fast path saves only `0.56–1.18 ns/frame` at 64 B and `< 1%` (`−0.87%` to
   `−0.14%`) at 4 KiB, while `SliceReader` (`3.02–4.03 ns/frame` default) is
   faster at every frame size without duplicating the `Deframer` /
   `StreamReader` trait hierarchy.
3. **`StreamWriter::write_batch` — Declined (`FINDINGS_WRITE_BATCH.md`):**
   Batching static counter-based policies (`AdaptiveWatermarkPolicy`,
   `SyncEveryNFrames`) saves `0.17–0.46 ns/frame` (`< 0.5 ns/frame`) at
   `B = 32..128` while complicating mid-batch fail-stop error reporting.
