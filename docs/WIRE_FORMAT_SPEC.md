# Wire Format Specification: flatstream-rs

**Status:** Implemented / Verified (v0.2.9)
**Author:** Dallas Marlow
**Updated:** 2026-11-10

> **Unchanged since v0.2.7.** v0.2.8 added frame receipts and moved framing to a
> single `write_vectored` call, and v0.2.9 added the borrowed-slice reader
> (`SliceReader`) and the out-of-band sibling `MANIFEST` contract (`docs/DESIGN_v2_9.md`),
> but neither release alters a byte of the frame layout below — the wire-format
> corpus tests pin this, and the vectored path is asserted byte-identical to the
> two-call form it replaced. Consumers reading this spec against a v0.2.7 or
> v0.2.8 stream need change nothing.

## 1. Overview

This document specifies the on-the-wire framing used by `flatstream-rs` and provides a compact, language-agnostic reference reader example to aid interoperability. The format is intentionally minimal: a 4-byte little-endian payload length, an optional checksum field, followed by a FlatBuffers payload.

## 2. Scope and Non-Goals

- Scope: Define binary layout, integer encodings, checksum sizes/coverage, error semantics, and a small reference reader example.
- Non-goals: This is not a general protocol. It does not define schemas, routing, negotiation, authentication, compression, or transport behavior beyond byte ordering and record boundaries.

## 3. Frame Layout (Binary)

```
[4-byte LE: payload length (u32)] [N-byte checksum (optional)] [payload bytes...]
```

- Payload length `L` is the exact number of bytes in the payload field (not including length or checksum).
- The payload is a normal FlatBuffer buffer (not FlatBuffers’ size-prefixed variant).
- All integers are encoded in little-endian (LE) byte order.

```mermaid
flowchart LR
  L["u32 length (LE)"] --> C{"checksum present?"}
  C -- "no" --> P["payload (FlatBuffer bytes)"]
  C -- "yes" --> K["checksum bytes (N)"] --> P
```

## 4. Field Encodings

- Length (4 bytes): Unsigned 32-bit little-endian value `L` (0 ≤ L ≤ 2^32-1).
- Checksum (N bytes, optional): Present only if the stream is configured to use a checksum. The algorithm is selected out-of-band by the application. The checksum is stored in exactly N bytes, little-endian.
- Payload (L bytes): A FlatBuffers buffer. The framing layer treats it as opaque bytes.

## 5. Checksum Algorithms

The writer and reader must agree out-of-band on one of the following built-in algorithms. The checksum always covers the payload bytes only (the 4-byte length is not included in the calculation).

- 0 bytes: No checksum
- 2 bytes: CRC-16/XMODEM — stored as `u16` LE
- 4 bytes: CRC-32/ISO-HDLC (the IEEE/zlib polynomial, as computed by `crc32fast`) — stored as `u32` LE
- 8 bytes: XXH3-64 — stored as `u64` LE

Known-answer vectors (input = ASCII `"123456789"`; use these to validate a foreign implementation before trusting it):

| Algorithm | KAT value |
|---|---|
| CRC-16/XMODEM | `0x31C3` |
| CRC-32/ISO-HDLC | `0xCBF43926` |
| XXH3-64 | `0x72DCB18B67A17DFF` |

When an application persists framing metadata in an out-of-band `MANIFEST` (`flatstream::ChecksumAlgoId`, re-exported at `flatstream::manifest::ChecksumAlgoId`; `docs/DESIGN_v2_9.md` §3), the canonical 1-byte algorithm identifiers and required `checksum_width` values are:

| `checksum_algo_id` | Variant | `checksum_width` (bytes) |
|---|---|---|
| `0` | `ChecksumAlgoId::None` | `0` |
| `1` | `ChecksumAlgoId::XxHash64` | `8` |
| `2` | `ChecksumAlgoId::Crc32` | `4` |
| `3` | `ChecksumAlgoId::Crc16` | `2` |
| `4..=127` | Reserved (rejected) | — |
| `128..=255` | `ChecksumAlgoId::Custom(u8)` | `0..=8` |

Notes:
- **The CRC-32 is ISO-HDLC, not CRC-32C/Castagnoli** (Castagnoli's KAT is `0xE3069283`). A previous revision of this document misnamed the algorithm and its reference reader used the Castagnoli table — a reader built from that revision cannot validate these streams. The KAT table above is normative and is pinned by `known_answer_vectors` in `src/checksum.rs`.
- In the Rust implementation, the concrete algorithms are `Crc16` (XMODEM), `Crc32` (ISO-HDLC via `crc32fast`), and `XxHash64` (XXH3-64). Values are cast to `u64` internally but written with their exact on-wire width (2/4/8 bytes, little-endian).
- Custom Rust `Checksum` implementations may declare any exact width from 0
  through 8 bytes and must explicitly report a `ChecksumAlgoId::Custom(128..=255)`
  identifier via `Checksum::algo_id`. Additional algorithms (CRC-32C, for example)
  are new out-of-band strategies, never redefinitions of an existing algorithm.

## 6. Reader State Machine (Informative)

1. Read 4 bytes → `L` (u32 LE). On clean EOF here, signal end-of-stream; on partial read, signal `UnexpectedEof`.
2. If `L` exceeds the reader's configured maximum payload length, signal `InvalidFrame` — before any allocation is sized from `L`.
3. If checksummed, read `N` checksum bytes → `C` (u16/u32/u64 LE depending on algorithm). Partial read → `UnexpectedEof`.
4. Read `L` payload bytes into a buffer. Partial read → `UnexpectedEof`.
5. If checksummed, compute `C' = checksum(payload)` and compare with `C` (after width truncation). Mismatch → `ChecksumMismatch`.
6. If an application validator is configured, validate the payload. Rejection →
   `ValidationFailed`.
7. Yield `payload` to the caller. Repeat from step 1.

```mermaid
stateDiagram-v2
  ["start"] --> FillBuffer: need more bytes
  FillBuffer --> ParseLen: read 4B LE length
  ParseLen --> CheckBounds: len <= max?
  CheckBounds --> ErrorOverLimit: no
  CheckBounds --> MaybeChecksum: yes
  state MaybeChecksum {
    [*] --> NoChecksum: DefaultDeframer
    [*] --> ReadChecksum: ChecksumDeframer<T>
  }
  NoChecksum --> YieldSlice
  ReadChecksum --> VerifyChecksum
  VerifyChecksum --> ErrorChecksumMismatch: mismatch
  VerifyChecksum --> YieldSlice: ok
  YieldSlice --> AdvanceWindow: move cursor by header + payload
  AdvanceWindow --> MoreData
  MoreData --> FillBuffer: yes
  MoreData --> EOF: no
```

## 7. Error Semantics

- `UnexpectedEof`: Not enough bytes to complete length, checksum, or payload.
- `ChecksumMismatch`: Computed checksum over the payload does not equal the on-wire checksum.
- `InvalidFrame`: Payload length exceeds configured maximum or violates application constraints.
- `ValidationFailed`: A configured application validator rejected a complete
  payload after framing and checksum checks. This is a payload/configuration
  failure, not evidence of a torn frame.

`UnexpectedEof` describes the bytes available to the current read attempt; it
does not assert that a source is permanently finalized. Recovery interprets it
as a torn tail once writing has stopped. A seekable live-file follower may wait
for more data and retry `read_frame_at` from the same absolute frame offset when
using a `RetrySafeDeframer`.

## 8. Interoperability Requirements

- Integer endianness is little-endian for all header fields.
- The checksum field width must match the configured algorithm exactly
  (2/4/8 bytes for the built-ins; 0–8 bytes for custom algorithms).
- The checksum covers only the payload bytes.
- The checksum algorithm is not self-describing; implementations must be initialized with the agreed algorithm before reading.
- No core preamble is planned. Persistent applications must version their
  framing/checksum/schema composition out of band and reject unknown
  application format generations before reading frames (see `flatstream::manifest`
  and `docs/DESIGN_v2_9.md` §3 for the built-in `MANIFEST` v1 contract).
- Frames are concatenated with no separators. Clean EOF may only occur between frames.
- Implementations should enforce a maximum payload size before allocation to avoid resource exhaustion.

## 9. Reference Reader (Go, CRC32)

The following compact Go function reads a single frame from a `bufio.Reader`.
Set `withCRC32=false` to read a stream without checksums. It applies an
application-level 16 MiB bound before allocating the payload buffer — the Rust
reader defaults to the FlatBuffers maximum buffer size (2 GiB) and expects
callers to tighten the bound the same way (§8); pick the limit that matches
your payloads.

```go
package wirefmt

import (
    "bufio"
    "encoding/binary"
    "errors"
    "fmt"
    "hash/crc32"
    "io"
)

const maxFrameLen uint32 = 16 * 1024 * 1024

func ReadFrame(r *bufio.Reader, withCRC32 bool) ([]byte, error) {
    var lenLE [4]byte
    if _, err := io.ReadFull(r, lenLE[:]); err != nil { return nil, err }
    n := binary.LittleEndian.Uint32(lenLE[:])
    if n > maxFrameLen {
        return nil, fmt.Errorf("frame length %d exceeds limit %d", n, maxFrameLen)
    }

    var exp uint32
    if withCRC32 {
        var c [4]byte
        if _, err := io.ReadFull(r, c[:]); err != nil { return nil, err }
        exp = binary.LittleEndian.Uint32(c[:])
    }

    buf := make([]byte, n)
    if _, err := io.ReadFull(r, buf); err != nil { return nil, err }

    if withCRC32 {
        // CRC-32/ISO-HDLC — Go's IEEE table (KAT: "123456789" → 0xCBF43926).
        if crc32.ChecksumIEEE(buf) != exp {
            return nil, errors.New("checksum mismatch")
        }
    }
    return buf, nil
}
```

Adaptation notes:
- `io.ReadFull` returns `io.EOF` when zero header bytes are available and
  `io.ErrUnexpectedEOF` after a partial header, preserving the clean-boundary
  versus torn-frame distinction.
- For CRC16, read/write 2 bytes (LE) and use an XMODEM polynomial implementation.
- For XXH3-64, read/write 8 bytes (LE) and use a XXH3-64 function.

## 10. Conformance Checklist

- [ ] Read 4-byte LE length and enforce a configured maximum before allocation
- [ ] Read the exact checksum width agreed for the algorithm
- [ ] Read exact `L` payload bytes
- [ ] Verify checksum over payload only (when enabled)
- [ ] Treat partial reads as `UnexpectedEof`
- [ ] Treat checksum failure as `ChecksumMismatch`
- [ ] Surface configured-validator rejection as `ValidationFailed`
- [ ] Support clean EOF only between frames
- [ ] Do not assume FlatBuffers size-prefixed payloads

## 11. Security Considerations

- Length validation: Always bound `L` before reserving or allocating buffers.
- Denial-of-service: Reject frames exceeding reasonable application limits.
- Algorithm agility: Ensure both sides agree on algorithm and width; do not auto-detect from width alone unless strictly controlled.
- Payload validity: Use FlatBuffers’ verifier on the payload when needed; the framing layer provides integrity, not schema validation.
- Authentication: The built-in checksums are non-cryptographic. They detect
  accidental corruption but do not prevent an attacker from modifying a
  payload and recomputing its checksum; use a MAC or authenticated transport
  when tampering is in scope.

## 12. Versioning and Compatibility

- The current wire format is stable for the built-in algorithms. New checksum
  algorithms can be added without changing the frame structure, provided both
  sides agree on the algorithm and exact width out-of-band.
- The on-wire representation of integers remains little-endian across platforms.

## 13. Appendix: Example Hex (Format-Level)

The framing layer treats payload as opaque bytes. The following example demonstrates the format only (payload is not a real FlatBuffer):

- No-checksum frame with payload `01 02 03` (length = 3):
  - Length (LE): `03 00 00 00`
  - Payload: `01 02 03`
  - Full frame: `03 00 00 00 01 02 03`

With CRC32 enabled, the frame inserts a 4-byte LE checksum between length and payload.

---

This document is intended to be sufficient for implementing compatible readers/writers in non-Rust languages. The normative reference is the Rust implementation in `src/framing.rs` and `src/checksum.rs`.
