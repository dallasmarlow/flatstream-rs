# Findings: does a `BufRead::fill_buf()` fast path for the 1-byte EOF probe repay its API/trait cost?

**Author:** Dallas Marlow
**Date:** 2026-11-09
**Status:** complete — isolated raw snapshot retained locally under `docs/benchmark/raw/a8_bufread_eof_probe.txt`

## Hypothesis

To distinguish a clean stream-end (0 bytes available at frame boundary → `Ok(None)`) from a truncated header (1..N bytes available → `Err(ErrorKind::UnexpectedEof)`), `read_header` in `src/framing.rs` issues two `Read::read_exact` calls per frame:

1. `reader.read_exact(&mut header[..1])` — 1-byte EOF probe.
2. `reader.read_exact(&mut header[1..])` — remaining 3 bytes (`DefaultDeframer`) or 3+K bytes (`ChecksumDeframer<C>`).

When the caller wraps a source in `std::io::BufReader<R>`, each `read_exact` call checks the `BufReader` cursor, copies bytes out, and advances `pos`. A `BufRead::fill_buf()` fast path could inspect the internal buffer slice directly (`buf.is_empty()` → clean EOF; `buf.len() >= HEADER_LEN` → single slice load + `consume(HEADER_LEN)`), collapsing the two calls into one when the header does not straddle a buffer refill boundary.

Predictions under test:

1. **At 64 B payload size, replacing the two-call `read_exact` header probe with a `BufRead::fill_buf()` header probe (`bufread_header_probe`) will save at most ~1 ns/frame.** Against an in-memory `BufReader`, `read_exact` over 1 byte and 3/7 bytes already compiles to small constant-length loads from the `BufReader` buffer.
2. **At ≥ 4 KiB payload size, the header probe delta will vanish into noise (< 1.5% of frame read time),** because payload `memcpy` (and CRC verification when enabled) dominates.
3. **For callers whose wire bytes already sit in memory or `mmap`, `SliceReader` (`SliceDeframer`) will outperform any `BufRead` probe** because it eliminates both the `BufReader` staging buffer and the payload copy into `buffer[..len]` (`bufread_full_probe` still copies out of `BufReader`'s 8 KiB internal buffer and can only coalesce the header+payload consume when an entire frame sits contiguously inside the current `BufReader` chunk).

## Methodology

The `"A8 BufRead EOF Probe"` benchmark group in `benches/read_path_copy.rs` compares four arms over identical pre-built wire streams (`64 B` payload × 104,857 frames and `4096 B` payload × 2,040 frames, for both `default` and `crc32` framing):

| Arm | Source / Reader | Header / EOF Probe | Payload Handling |
|---|---|---|---|
| `read_two_call_probe` | `BufReader::new(Cursor<&[u8]>)` (default 8 KiB buffer) via `Deframer::read_and_deframe` | Shipped 2-call `read_exact(&mut hdr[..1])` + `read_exact(&mut hdr[1..])` | `read_exact(&mut buffer[..len])` |
| `bufread_header_probe` | `BufReader::new(Cursor<&[u8]>)` (default 8 KiB buffer) | Prototype `BufRead::fill_buf()` single-slice header load when `avail >= HEADER_LEN` (fallback to `read_header` across buffer boundary) | `read_exact(&mut buffer[..len])` |
| `bufread_full_probe` | `BufReader::new(Cursor<&[u8]>)` (default 8 KiB buffer) | Prototype `BufRead::fill_buf()` inspecting contiguous `HEADER_LEN + payload_len` inside `BufReader` | Single `copy_from_slice` into `buffer[..len]` + single `consume(total)` when contiguous; falls back to `prototype_bufread_header_probe` across chunk boundary |
| `slice_reader` | `SliceReader::new(&wire, ...)` | Shipped `SliceDeframer::deframe_slice` | Zero-copy `&'src [u8]` slice borrow |

### Environment

- rustc: `rustc 1.99.0 (b940084d7 2026-09-28) (Homebrew)` — the declared MSRV
- OS / arch: `Darwin 25.6.0 arm64` (macOS)
- CPU: Apple M4 Pro (`Mac16,7`)
- Relevant dependency versions (`Cargo.lock`): `crc32fast 1.5.0`
- Tool: Criterion `0.5.1` via `scripts/bench_isolated.sh`
- Feature flags: `--features crc32`
- Baseline compared against: within-run A-vs-B comparison inside the isolated `"A8 BufRead EOF Probe"` run

### Steps

```bash
./scripts/bench_isolated.sh a8_bufread_eof_probe read_path_copy 'A8 BufRead EOF Probe' -- --features crc32 --locked
```

Per-frame latency is computed from Criterion's per-pass median divided by the exact frame count (`104,857` frames at `64 B`; `2,040` frames at `4096 B`).

## Findings

| Framing / Size | Frames | `read_two_call_probe` Median `[95% CI]` (per frame) | `bufread_header_probe` Median `[95% CI]` (per frame) | Header Probe Δ vs `read_two_call_probe` | `bufread_full_probe` Median `[95% CI]` (per frame) | `slice_reader` Median `[95% CI]` (per frame) |
|---|---:|---:|---:|---:|---:|---:|
| `default/64B` | 104,857 | `693.82 µs` `[689.22, 700.13]` (`6.62 ns`) | `623.21 µs` `[621.17, 625.49]` (`5.94 ns`) | **`−0.67 ns/frame` (`−10.2%`)** | `445.25 µs` `[444.09, 446.67]` (`4.25 ns`) | **`322.36 µs`** `[321.61, 323.14]` (**`3.07 ns`**) |
| `default/4096B` | 2,040 | `215.06 µs` `[214.53, 215.59]` (`105.42 ns`) | `213.70 µs` `[213.22, 214.23]` (`104.75 ns`) | **`−0.67 ns/frame` (`−0.63%`)** | `216.18 µs` `[215.33, 217.36]` (`105.97 ns`) | **`8.59 µs`** `[8.51, 8.69]` (**`4.21 ns`**) |
| `crc32/64B` | 104,857 | `938.31 µs` `[936.29, 940.64]` (`8.95 ns`) | `819.21 µs` `[815.94, 822.89]` (`7.81 ns`) | **`−1.14 ns/frame` (`−12.7%`)** | `705.02 µs` `[701.97, 709.49]` (`6.72 ns`) | **`542.11 µs`** `[537.77, 547.25]` (**`5.17 ns`**) |
| `crc32/4096B` | 2,040 | `941.66 µs` `[937.32, 947.31]` (`461.60 ns`) | `929.74 µs` `[926.61, 933.22]` (`455.75 ns`) | **`−5.84 ns/frame` (`−1.27%`)** | `936.72 µs` `[931.81, 942.18]` (`459.18 ns`) | **`728.33 µs`** `[725.92, 730.83]` (**`357.02 ns`**) |

1. **The `BufRead::fill_buf()` header probe (`bufread_header_probe`) saves only `0.67–1.14 ns/frame` on 64 B frames and `0.63–1.27%` on 4 KiB frames.**
2. **Even when `BufRead::fill_buf()` is extended to consume the entire frame in one step when contiguous (`bufread_full_probe`), it offers no gain at 4 KiB (`105.97 ns` vs `105.42 ns` default; `459.18 ns` vs `461.60 ns` CRC-32)** because `BufReader` still refills its 8 KiB staging buffer from the underlying `Read` source and copies the payload into `buffer[..len]`, and because a `4,096 B` payload frame (`4,100 B` default / `4,104 B` CRC-32 on the wire) leaves only `4,092 B` / `4,088 B` in the 8 KiB `BufReader` buffer after the first frame, causing every second frame to straddle the chunk boundary and fall back to `prototype_bufread_header_probe`.
3. **`SliceReader` (`slice_reader`) is strictly faster across every configuration (`3.07 ns` vs `5.94 ns` at `default/64B`; `4.21 ns` vs `104.75 ns` at `default/4096B`; `5.17 ns` vs `7.81 ns` at `crc32/64B`; `357.02 ns` vs `455.75 ns` at `crc32/4096B`)** without any chunk-straddling fallback or `BufReader` staging copy.

## Conclusion

**Declined — do not add a `BufRead` specialization or parallel `BufRead` deframer/reader API.**

- `Deframer` and `StreamReader<R, D, M>` are generic over `R: Read` (with `StreamReader` wrapping `R` in `CountingReader<R>`). Because stable Rust does not support trait specialization, using `BufRead::fill_buf()` inside `Deframer` would require either narrowing `Deframer` / `StreamReader` from `Read` to `BufRead` (breaking unbuffered `Read` callers) or adding a duplicate `BufReadDeframer` / `BufStreamReader` surface across all deframers and adapters (`DefaultDeframer`, `ChecksumDeframer`, `ValidatingDeframer`, `ObserverDeframer`).
- Paying that permanent API and adapter duplication cost for `~0.67–1.14 ns/frame` on tiny 64 B frames (`< 1.3%` at 4 KiB) is not justified, especially since `SliceReader` (`SliceDeframer`) already provides a clean, zero-copy fast path (`3.07–4.21 ns/frame` default) for in-memory and `mmap`-backed slices.

## Threats to validity

1. **In-memory `Cursor<&[u8]>` beneath `BufReader`:** The underlying `Read` source in this benchmark is `Cursor<&[u8]>`, so `BufReader` refills are in-memory `memcpy`s rather than OS `read(2)` syscalls. Over a real `File` or socket wrapped in `BufReader`, syscall and page-cache costs are larger still, making a `~0.7–1.1 ns/frame` header-probe difference an even smaller fraction of total read time.
2. **Default 8 KiB `BufReader` chunk size:** `std::io::BufReader::new` uses an 8 KiB (`8,192 B`) buffer, so `64 B` frames (`68 B` / `72 B` on the wire) hit the contiguous fast path ~99% of the time (~120 frames per refill), whereas `4,096 B` frames (`4,100 B` / `4,104 B` on the wire) straddle the buffer boundary on every second frame. Even with a larger `BufReader` capacity, `BufReader` still performs two copies (source → `BufReader` buffer → `Deframer` payload buffer), whereas `SliceReader` performs zero copies.
