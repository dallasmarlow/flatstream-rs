# Design Document: flatstream-rs v2.9 — Borrowed-Slice Reader, Normative Manifest Contract, and Benchmark Adjudications

**Version:** 1.0
**Status:** Implemented (`v0.2.9`)
**Author:** Dallas Marlow
**Date:** 2026-11-09

## 1. Overview

`v0.2.9` completes the pre-`0.3.0` engineering, durability, and measurement
foundations while keeping the wire format permanently headerless and byte-for-byte
unchanged (`[u32 LE payload_len][optional checksum][payload]`,
`docs/WIRE_FORMAT_SPEC.md`):

1. **Borrowed-slice reader (`SliceDeframer`, `SliceReader`, `SliceMessages`,
   `SliceTypedMessages`)** — parses complete wire streams directly over a
   borrowed `&'src [u8]` slice (such as an `mmap` region or an already-resident
   buffer), yielding `&'src [u8]` payload subslices with zero payload copies and
   zero heap allocations from the first frame while preserving full state-machine
   parity with `StreamReader`.
2. **Normative manifest contract (`flatstream::manifest`)** — provides a
   deterministic, domain-separated CRC-32/ISO-HDLC protected `MANIFEST` format
   and crash-safe persistence lifecycle (`Manifest`, `FramingProfile`,
   `ChecksumAlgoId`, `HasFramingProfile`, `SegmentEntry`, `SegmentState`,
   `SequenceRange`) so persistent journals and segment sets never open a
   headerless stream under the wrong framing, checksum width, or schema
   generation.
3. **Writer fault-injection harness, fuzz hardening, and API hygiene** — adds
   deterministic partial-write, interrupted-write, and mid-frame error sweeps
   (`FaultyWriter` in `tests/harness/faulty_writer.rs`, exercised in
   `tests/io_fault_injection.rs`), `StreamReader` / `SliceReader` / `recover`
   parity and CRC-repaired manifest fuzzing (`fuzz/`, `fuzz/dictionary.dict`),
   crate-wide `#![warn(missing_docs)]` (enforced under `rustdoc -D warnings`),
   and MSRV `1.99.0`.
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

On an Apple M4 Pro (`rustc 1.99.0`), `SliceReader` eliminates the payload copy
across all payload sizes (`e5_read_path_copy_default.txt`,
`e5_read_path_copy_crc32.txt`; see `docs/benchmark/FINDINGS_READ_PATH_COPY.md` §E5):

| Framing | Payload Size | `Deframer::read_and_deframe` (`read_copy`) | `SliceReader` (`slice_reader`) | Speedup |
|---|---:|---:|---:|---:|
| `DefaultDeframer` | 64 B | `2.12 ns` | `0.78 ns` | `2.72×` |
| `DefaultDeframer` | 4 KiB | `64.68 ns` | `3.59 ns` | `18.0×` (`−94.5%`) |
| `DefaultDeframer` | 64 KiB | `881.42 ns` | `6.88 ns` | `128×` (`−99.2%`) |
| `DefaultDeframer` | 256 KiB | `3.64 µs` | `6.29 ns` | `579×` (`−99.8%`) |
| `ChecksumDeframer<Crc32>` | 64 B | `6.93 ns` | `3.78 ns` | `1.83×` |
| `ChecksumDeframer<Crc32>` | 4 KiB | `411.46 ns` | `351.50 ns` | `1.17×` (`−14.6%`) |
| `ChecksumDeframer<Crc32>` | 64 KiB | `7.07 µs` | `5.85 µs` | `1.21×` (`−17.3%`) |
| `ChecksumDeframer<Crc32>` | 256 KiB | `27.78 µs` | `24.82 µs` | `1.12×` (`−10.7%`) |

In the pinned Gungraun instruction-count suite (`FINDINGS_POSITION_ACCOUNTING.md`),
`SliceReader`'s single-cursor position accounting costs `+46.33`
instructions/frame (default) and `+54.34` instructions/frame (CRC-32) over bare
`SliceDeframer::deframe_slice`, roughly one-quarter of `StreamReader`'s
`CountingReader` wrapper cost (`+183.78` / `+178.83` instructions/frame).

---

## 3. Normative Manifest Contract (`src/manifest.rs`)

### 3.1 Why a Manifest Layer Instead of an In-Band Stream Header

Because `flatstream` wire streams are permanently headerless
(`docs/WIRE_FORMAT_SPEC.md`), a plain `DefaultDeframer` handed a checksummed
stream cannot distinguish checksum bytes from payload bytes and will silently
mis-frame (`tests/wire_format_corpus.rs`). Persistent journals and segment sets
solve this out-of-band by storing a normative `MANIFEST` file beside their
segment files (`src/manifest.rs`).

### 3.2 Binary Layout and Integrity

Every encoded v1 `Manifest` is deterministic (no timestamps, hostnames, or
random bytes) and protected by two unconditional, domain-separated
CRC-32/ISO-HDLC (`0xEDB8_8320`, domain `"flatstream.manifest.v1"`) checks
compiled into the crate regardless of optional cargo features:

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
  segments[segment_count]:
    segment_id:              u64 LE
    file_name:               [u16 LE len][UTF-8 bytes] (single safe relative path component)
    framing:                 [framing_generation: u16 LE][checksum_algo: u8][checksum_width: u8]
    schema_generation:       u32 LE (>= 1)
    schema_id:               [u16 LE len][UTF-8 bytes]
    state:                   u8 (0 = Active, 1 = Sealed)
    [if state == Sealed]     byte_len: u64 LE, content_hash: u64 LE (whole-file CRC-32/ISO-HDLC)
    entry_flags:             u8 (bit 0 = has_seq_range, bit 1 = has_frame_count; bits 2..7 MBZ)
    [if has_seq_range]       first_seq: u64 LE, last_seq: u64 LE (first_seq <= last_seq)
    [if has_frame_count]     frame_count: u64 LE
    metadata:                [u32 LE len][opaque bytes]

Trailer (4 bytes):
  total_byte_len - 4 .. total_byte_len:
    body_crc32:              u32 LE (CRC-32/ISO-HDLC over "flatstream.manifest.v1" || bytes[0..total_byte_len - 4])
```

- **Header CRC before length trust:** `Manifest::decode` verifies `header_crc32`
  over `bytes[0..8]` *before* trusting `total_byte_len`. A single-bit flip in
  `total_byte_len` on a complete manifest is caught immediately as
  `ErrorKind::ChecksumMismatch` rather than misclassified as a truncated file
  (`UnexpectedEof`) or allowed to size an allocation.
- **Canonical `ChecksumAlgoId` numbering:** `0 = None (0 B)`, `1 = XxHash64 (8 B)`,
  `2 = Crc32 (4 B)`, `3 = Crc16 (2 B)`, `4..=127` reserved (rejected), and
  `128..=255 = Custom (0..=8 B)`.

### 3.3 Strategy Verification, Per-Segment Evolution, and Recovery Boundary

- **Pre-open strategy verification (`HasFramingProfile`):** `DefaultFramer`,
  `ChecksumFramer<C>`, `DefaultDeframer`, `ChecksumDeframer<C>`, and all
  adapters (`BoundedFramer`, `ValidatingFramer`, `ValidatingDeframer`,
  `ObserverFramer`, `ObserverDeframer`) implement `HasFramingProfile`.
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
    `SegmentEntry::recover_segment_file`.
- **Segment sealing and retirement:**
  - `Manifest::seal_segment_file(dir, segment_id)` streams the segment file on
    disk to compute its final `byte_len` and whole-file CRC-32/ISO-HDLC
    `content_hash` (`compute_file_digest`) and transitions the entry from
    `SegmentState::Active` to `SegmentState::Sealed { byte_len, content_hash }`.
  - `Manifest::remove_segment(segment_id)` retires and returns a segment entry
    from the manifest (for example, during storage-budget enforcement before
    unlinking the retired segment file).
- **Single-pass sealed segment verification vs. active torn-tail repair:**
  `SegmentEntry::recover_segment_file(dir, deframer, expected_schema_generation)`
  verifies the segment's framing profile and schema generation *before* opening
  the segment file:
  - **`SegmentState::Sealed { byte_len, content_hash }`:** Verifies
    `metadata().len() == byte_len` up front, then streams the file once through
    a 64 KiB buffered `Crc32Reader` into `recover`, verifying `actual_len == byte_len`,
    `actual_hash == content_hash`, `RecoveryEnd::CleanEof`, and any recorded
    `frame_count` in a single read pass without ever truncating a sealed segment.
  - **`SegmentState::Active`:** Opens the segment read/write, runs `recover_file`,
    and if `report.end == RecoveryEnd::TornTail`, truncates the file to
    `report.last_good_offset` and calls `file.sync_all()` before returning.
- **Crash-safe atomic persistence:** `Manifest::write_to_dir` and
  `Manifest::update_in_dir` validate and encode in memory, write to sibling
  `MANIFEST.tmp`, call `tmp_file.sync_all()`, close the handle, atomically
  rename `MANIFEST.tmp` over `MANIFEST`, and call `sync_dir(dir)` (which issues
  `File::open(dir)?.sync_all()` on Unix and is a documented best-effort no-op
  after file-level `sync_all` + `rename` on non-Unix platforms).

---

## 4. Benchmark Consolidations and API Adjudications

1. **Equal-work comparative benchmarks (`FINDINGS_COMPARATIVE.md`):**
   `benches/comparative_benchmarks.rs` and `benches/simple_benchmarks.rs` now
   separate `borrowed_frame_only`, `borrowed_fields_consumed` (verified
   FlatBuffers vector and table field reads over both `StreamReader` and
   `SliceReader`), and `owned_fields_consumed` (`bincode`, `bincode_reused_buf`,
   `serde_json`). On 16-byte UTF-8 string payloads (`MinimalString`),
   `SliceReader` with verified table access (`49.05 ns/msg` write+read,
   `19.16 ns/msg` read-only) beats standard `bincode` (`52.86 ns/msg`) because
   FlatBuffers borrows `&str` zero-copy without allocating a heap `String` per
   message.
2. **`BufRead::fill_buf()` EOF probe — Declined (`FINDINGS_BUFREAD_EOF_PROBE.md`):**
   Replacing the two-call `read_exact` header probe with a `BufRead::fill_buf()`
   fast path saves only `0.67–1.14 ns/frame` at 64 B and `< 1.3%` at 4 KiB,
   while `SliceReader` (`3.07–4.21 ns/frame` default) is faster at every frame
   size without duplicating the `Deframer` / `StreamReader` trait hierarchy.
3. **`StreamWriter::write_batch` — Declined (`FINDINGS_WRITE_BATCH.md`):**
   Batching static counter-based policies (`AdaptiveWatermarkPolicy`,
   `SyncEveryNFrames`) saves `< 0.5 ns/frame` at `B = 32..128` while
   complicating mid-batch fail-stop error reporting.
