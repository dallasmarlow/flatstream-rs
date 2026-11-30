//! Crash recovery: scan a journal, count the intact prefix, report the
//! truncation point.
//!
//! A journal that stopped mid-append — a crash, a kill, a full disk — ends in
//! a torn frame: a partial length header, a partial checksum field, or a
//! partial payload. The reader detects that as `UnexpectedEof` (spec §6);
//! this module turns that one case into the recovery contract the journaling
//! use case needs: a torn tail is a **result** with a safe truncation point.
//!
//! Only `UnexpectedEof` authorizes truncation. Everything else the deframer
//! can report means the file is *not* a cleanly torn journal, and truncating
//! on it would destroy data that a corrupted prefix may still make
//! recoverable — or destroy a perfectly good file read with the wrong
//! configuration:
//!
//! - `ChecksumMismatch` is corruption inside a fully present frame, not a
//!   torn append — or a mismatched checksum configuration;
//! - `InvalidFrame` can mean a wrong format, a configured bound smaller than
//!   the stream's real frames, or a corrupt header;
//! - `ValidationFailed` can mean schema or validator drift, not bad bytes.
//!
//! All of those return `Err` with the stop reason intact; the caller — not
//! this function — decides what a corrupted or misread file deserves. Run
//! recovery with the deframer that matches the wire format (plain, matching
//! checksum, no validators). A prefix-salvage API that truncates *through*
//! corruption would be a separate, explicitly destructive operation; it does
//! not exist today by design.
//!
//! Scope: this contract is designed for **append-only journals whose
//! expected failure mode is a crash during the final write**. It is not a
//! general repair tool for arbitrarily damaged files, and it must not be
//! pointed at sealed segments or container files (for manifest-managed segment
//! sets, [`crate::manifest::SegmentEntry::recover_segment_file`] and
//! [`crate::manifest::SegmentEntry::recover_segment_file_with`] enforce that
//! boundary automatically, verifying [`crate::manifest::SegmentState::Sealed`]
//! segments in a single streaming read pass without ever truncating).

use crate::error::{Error, ErrorKind, Result};
use crate::framing::Deframer;
use crate::reader::ReadFrame;
use crate::writer::FrameReceipt;
use std::io::{Read, Seek, SeekFrom};

/// How a recovery scan ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryEnd {
    /// The stream ended exactly on a frame boundary: nothing to truncate.
    CleanEof,
    /// The stream ends in a torn frame (partial header, checksum field, or
    /// payload — the crash-mid-append signature). Truncating to
    /// `last_good_offset` is safe.
    TornTail,
}

/// Outcome of scanning a stream with [`recover`], [`recover_with`],
/// [`recover_file`], or [`recover_file_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Number of intact frames before the scan stopped.
    pub frames: u64,
    /// Byte offset one past the last intact frame. For [`recover_file`] and
    /// [`recover_file_with`] this is an absolute file offset; for [`recover`]
    /// and [`recover_with`] it is relative to the reader's position when the
    /// scan began. Zero when no frame is intact.
    pub last_good_offset: u64,
    /// How the scan ended.
    pub end: RecoveryEnd,
}

/// Tracks how many bytes the deframer has consumed. A recovery-compatible
/// deframer must consume exactly one frame and never read ahead; the built-in
/// deframers and their adapters satisfy that contract. The count after a
/// successful frame is therefore precisely that frame's end offset.
///
/// Unlike the reader's counting wrapper (`src/reader.rs`), this intentionally
/// does *not* override `read_vectored`. Recovery is a one-time cold scan, so the
/// single vectored syscall the reader path optimizes for is not worth the extra
/// method here — and correctness does not depend on it: `Read`'s provided
/// `read_vectored` forwards to `self.read`, so a custom deframer that reads
/// vectored is still counted exactly (its reads merely fall back to scalar on
/// this path). `recover_counts_a_vectored_deframer_exactly` pins that.
struct CountingReader<R> {
    inner: R,
    count: u64,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > buf.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "inner read reported more bytes than buffer length",
            ));
        }
        self.count = self.count.checked_add(n as u64).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "stream position exceeds u64",
            )
        })?;
        Ok(n)
    }
}

/// Single-pass visitor variant of [`recover`]: scans from `reader`'s current
/// position using caller-owned `scratch`, invoking `on_frame` for each intact
/// frame with its borrowed payload and stream-relative [`FrameReceipt`].
///
/// `scratch` is reused as a high-water-mark buffer across frames and across
/// multiple `recover_with` calls without clearing or reallocating once warmed.
///
/// Error contract:
/// - Only [`ErrorKind::UnexpectedEof`] returned by `deframer` (or `Ok(None)`
///   after `deframer` already consumed `> 0` bytes of an incomplete frame)
///   produces `Ok(RecoveryReport { end: RecoveryEnd::TornTail, .. })`.
/// - Any `Err` returned by `on_frame` propagates immediately and intact (even
///   if its kind is `UnexpectedEof`) and **never** authorizes truncation.
pub fn recover_with<R, D, F>(
    reader: R,
    deframer: D,
    scratch: &mut Vec<u8>,
    mut on_frame: F,
) -> Result<RecoveryReport>
where
    R: Read,
    D: Deframer,
    F: FnMut(ReadFrame<'_>) -> Result<()>,
{
    let mut reader = CountingReader {
        inner: reader,
        count: 0,
    };
    let mut report = RecoveryReport {
        frames: 0,
        last_good_offset: 0,
        end: RecoveryEnd::TornTail,
    };
    loop {
        let frame_start = reader.count;
        let payload_len = match deframer.read_and_deframe(&mut reader, scratch) {
            Ok(Some(n)) => n,
            Ok(None) => {
                if reader.count > frame_start {
                    report.last_good_offset = frame_start;
                    report.end = RecoveryEnd::TornTail;
                } else {
                    report.end = RecoveryEnd::CleanEof;
                }
                return Ok(report);
            }
            Err(e) => {
                return match e.kind() {
                    // The crash-mid-append signature — and only it.
                    ErrorKind::UnexpectedEof => {
                        report.end = RecoveryEnd::TornTail;
                        Ok(report)
                    }
                    // Corruption, misconfiguration, and device faults all
                    // surface intact: none of them authorize truncation.
                    _ => Err(e),
                };
            }
        };

        if reader.count == frame_start {
            return Err(Error::invalid_frame(
                "deframer returned a frame without consuming any bytes",
            ));
        }
        if payload_len > scratch.len() {
            return Err(Error::invalid_frame(
                "deframer returned a payload length beyond its scratch buffer",
            ));
        }
        let wire_len = reader.count - frame_start;
        let receipt = FrameReceipt {
            frame_start,
            wire_len,
        };
        on_frame(ReadFrame {
            payload: &scratch[..payload_len],
            receipt,
        })?;
        report.frames += 1;
        report.last_good_offset = reader.count;
    }
}

/// Scans a stream from the reader's **current position** and reports the
/// intact prefix. Offsets in the report are relative to that starting
/// position; for scanning a file from its beginning with absolute offsets,
/// use [`recover_file`] (or [`recover_with`] / [`recover_file_with`] to inspect
/// frames and rebuild indexes in the same single pass).
///
/// The contract, exactly:
///
/// - clean EOF at a frame boundary → `Ok` with [`RecoveryEnd::CleanEof`];
/// - `UnexpectedEof` inside a frame (the crash-mid-append signature) → `Ok`
///   with [`RecoveryEnd::TornTail`] and a safe truncation point;
/// - **anything else** — `ChecksumMismatch`, `InvalidFrame`,
///   `ValidationFailed`, or a genuine device fault — → `Err` with the stop
///   reason intact. Corruption and misconfiguration never authorize
///   truncation.
///
/// A complete but corrupted length header can declare a large in-bounds
/// payload and cause a wasted allocation before EOF is detected (the report
/// stays correct). A genuinely torn 1–3 byte length header is rejected before
/// a length is parsed. When scanning files that may be arbitrarily corrupt,
/// pass a deframer tightened with `with_max_frame_len` to the size your
/// application actually writes.
///
/// Recovery-compatible deframers must consume exactly one frame per call and
/// never read ahead — the offset accounting depends on it. The built-in
/// deframers and their adapters satisfy this; a custom `Deframer` that
/// buffers or reads speculatively would misreport `last_good_offset`.
pub fn recover<R: Read, D: Deframer>(reader: R, deframer: D) -> Result<RecoveryReport> {
    let mut scratch = Vec::new();
    recover_with(reader, deframer, &mut scratch, |_| Ok(()))
}

/// Single-pass visitor variant of [`recover_file`]: seeks to offset 0, scans
/// with caller-owned `scratch` and `on_frame` (yielding absolute file offsets
/// in each [`FrameReceipt`]), and leaves `reader` positioned at
/// `report.last_good_offset` on `Ok`.
///
/// Any `Err` returned by `on_frame` propagates intact without seeking to a
/// truncation point and never authorizes truncation.
pub fn recover_file_with<R, D, F>(
    reader: &mut R,
    deframer: D,
    scratch: &mut Vec<u8>,
    on_frame: F,
) -> Result<RecoveryReport>
where
    R: Read + Seek,
    D: Deframer,
    F: FnMut(ReadFrame<'_>) -> Result<()>,
{
    reader.seek(SeekFrom::Start(0))?;
    let report = recover_with(&mut *reader, deframer, scratch, on_frame)?;
    reader.seek(SeekFrom::Start(report.last_good_offset))?;
    Ok(report)
}

/// Scans a seekable stream (typically a journal file) from its **beginning**
/// and reports the intact prefix with **absolute** offsets.
///
/// Seeks to offset 0, scans with the same contract as [`recover`], and
/// returns with the cursor positioned at `last_good_offset` — after a
/// [`RecoveryEnd::TornTail`] report the caller truncates to that offset
/// (e.g. `File::set_len`) and can resume appending from the current cursor.
/// If scanning or the final seek returns `Err`, the cursor position is
/// unspecified and the caller must not append through that handle.
///
/// ```
/// use flatstream::{recover_file, DefaultDeframer, DefaultFramer, Framer, RecoveryEnd, Result};
/// use std::io::{Cursor, Seek};
///
/// # fn main() -> Result<()> {
/// // A journal with two intact frames and a torn tail (crash mid-append).
/// let mut journal = Vec::new();
/// DefaultFramer.frame_and_write(&mut journal, b"frame one")?;
/// DefaultFramer.frame_and_write(&mut journal, b"frame two")?;
/// let intact = journal.len() as u64;
/// journal.extend_from_slice(&[7, 0, 0, 0, b'x']); // declares 7 bytes, has 1
///
/// let mut file = Cursor::new(journal);
/// file.seek(std::io::SeekFrom::End(0))?; // recover_file seeks for itself
///
/// let report = recover_file(&mut file, DefaultDeframer::new())?;
/// assert_eq!(report.frames, 2);
/// assert_eq!(report.last_good_offset, intact);
/// assert_eq!(report.end, RecoveryEnd::TornTail);
///
/// // Truncate ONLY on a torn tail, then append from the repaired end.
/// if report.end == RecoveryEnd::TornTail {
///     let offset = usize::try_from(report.last_good_offset)
///         .expect("in-memory journal offset fits usize");
///     file.get_mut().truncate(offset);
/// }
/// assert_eq!(file.stream_position()?, report.last_good_offset);
/// DefaultFramer.frame_and_write(&mut file, b"frame three")?;
/// # Ok(())
/// # }
/// ```
pub fn recover_file<R: Read + Seek, D: Deframer>(
    reader: &mut R,
    deframer: D,
) -> Result<RecoveryReport> {
    let mut scratch = Vec::new();
    recover_file_with(reader, deframer, &mut scratch, |_| Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::framing::{DefaultDeframer, DefaultFramer, Framer};
    use std::io::{Cursor, IoSliceMut};

    /// A `[4-byte length | payload]` deframer whose payload read is driven
    /// through [`Read::read_vectored`] rather than `read_exact`. Its only reason
    /// to exist here is to prove that `recover`'s byte accounting stays exact for
    /// a vectored deframer even though its `CountingReader` does not special-case
    /// the vectored path — the guard behind the doc note above.
    struct VectoredDeframer;

    impl Deframer for VectoredDeframer {
        fn read_after_length<R: Read>(
            &self,
            reader: &mut R,
            buffer: &mut Vec<u8>,
            payload_len: usize,
        ) -> Result<Option<usize>> {
            if payload_len > buffer.len() {
                buffer.resize(payload_len, 0);
            }
            let mut filled = 0;
            while filled < payload_len {
                let remaining = &mut buffer[filled..payload_len];
                let mid = remaining.len() / 2;
                let (head, tail) = remaining.split_at_mut(mid);
                let mut slices = [IoSliceMut::new(head), IoSliceMut::new(tail)];
                match reader.read_vectored(&mut slices) {
                    Ok(0) => return Err(Error::unexpected_eof()),
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                        return Err(Error::unexpected_eof())
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Ok(Some(payload_len))
        }
    }

    #[test]
    fn recover_counts_a_vectored_deframer_exactly() {
        // Two intact frames then a torn tail (declares 7 payload bytes, has 1).
        // The recovered offset can only equal the intact prefix if the vectored
        // payload reads of the first two frames were counted byte-for-byte.
        let mut journal = Vec::new();
        DefaultFramer
            .frame_and_write(&mut journal, b"frame one")
            .unwrap();
        DefaultFramer
            .frame_and_write(&mut journal, b"frame two")
            .unwrap();
        let intact = journal.len() as u64;
        journal.extend_from_slice(&[7, 0, 0, 0, b'x']);

        let report = recover(Cursor::new(&journal), VectoredDeframer).unwrap();
        assert_eq!(report.frames, 2);
        assert_eq!(
            report.last_good_offset, intact,
            "vectored reads must be counted exactly through recover's CountingReader"
        );
        assert_eq!(report.end, RecoveryEnd::TornTail);
    }

    #[test]
    fn recover_with_yields_exact_receipts_reuses_scratch_and_propagates_visitor_err() {
        let mut journal = Vec::new();
        DefaultFramer
            .frame_and_write(&mut journal, b"alpha")
            .unwrap();
        let f0_end = journal.len() as u64;
        DefaultFramer
            .frame_and_write(&mut journal, b"bravo-charlie")
            .unwrap();
        let f1_end = journal.len() as u64;
        journal.extend_from_slice(&[9, 0, 0, 0, b'!']); // torn tail

        let mut scratch = Vec::with_capacity(64);
        let initial_ptr = scratch.as_ptr();
        let mut seen = Vec::new();
        let mut cursor = Cursor::new(&journal);
        cursor.seek(SeekFrom::End(0)).unwrap();

        let report =
            recover_file_with(&mut cursor, DefaultDeframer::new(), &mut scratch, |frame| {
                seen.push((frame.payload.to_vec(), frame.receipt));
                Ok(())
            })
            .unwrap();
        assert_eq!(report.frames, 2);
        assert_eq!(report.last_good_offset, f1_end);
        assert_eq!(report.end, RecoveryEnd::TornTail);
        assert_eq!(cursor.position(), f1_end);
        assert_eq!(scratch.as_ptr(), initial_ptr, "scratch must not reallocate");
        assert_eq!(
            seen,
            vec![
                (
                    b"alpha".to_vec(),
                    FrameReceipt {
                        frame_start: 0,
                        wire_len: f0_end,
                    }
                ),
                (
                    b"bravo-charlie".to_vec(),
                    FrameReceipt {
                        frame_start: f0_end,
                        wire_len: f1_end - f0_end,
                    }
                ),
            ]
        );

        // Even an `UnexpectedEof` constructed by the visitor must propagate as
        // `Err` and NEVER be misclassified as `Ok(RecoveryReport { end: TornTail })`.
        let err = recover_with(
            Cursor::new(&journal),
            DefaultDeframer::new(),
            &mut scratch,
            |_| Err(Error::unexpected_eof()),
        )
        .unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::UnexpectedEof));
    }

    #[test]
    fn recover_with_guards_custom_deframer_and_counter_edge_cases() {
        // 1. Custom deframer returning `Ok(None)` after consuming > 0 bytes is
        //    classified as `TornTail` at `frame_start` (not `CleanEof`, not `Err`).
        struct PartialNoneDeframer;
        impl Deframer for PartialNoneDeframer {
            fn read_and_deframe<R: Read>(
                &self,
                reader: &mut R,
                buffer: &mut Vec<u8>,
            ) -> Result<Option<usize>> {
                let mut header = [0u8; 4];
                match reader.read(&mut header)? {
                    0 => Ok(None),
                    1..=3 => Ok(None), // consumed partial bytes then returned Ok(None)
                    4 => {
                        let len = u32::from_le_bytes(header) as usize;
                        buffer.resize(len, 0);
                        reader
                            .read_exact(&mut buffer[..len])
                            .map_err(|e| match e.kind() {
                                std::io::ErrorKind::UnexpectedEof => Error::unexpected_eof(),
                                _ => Error::from(e),
                            })?;
                        Ok(Some(len))
                    }
                    _ => unreachable!(),
                }
            }

            fn read_after_length<R: Read>(
                &self,
                _reader: &mut R,
                _buffer: &mut Vec<u8>,
                _payload_len: usize,
            ) -> Result<Option<usize>> {
                unreachable!()
            }
        }

        let mut wire = Vec::new();
        DefaultFramer.frame_and_write(&mut wire, b"ok").unwrap();
        let intact = wire.len() as u64;
        wire.extend_from_slice(&[0x05, 0x00]); // 2-byte torn header

        let mut scratch = Vec::new();
        let report = recover_with(
            Cursor::new(&wire),
            PartialNoneDeframer,
            &mut scratch,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(report.frames, 1);
        assert_eq!(report.last_good_offset, intact);
        assert_eq!(report.end, RecoveryEnd::TornTail);

        // 2. Buggy custom deframer claiming `payload_len > scratch.len()` fails
        //    loudly with `InvalidFrame` instead of panicking on slice bounds.
        struct OverreportingDeframer;
        impl Deframer for OverreportingDeframer {
            fn read_after_length<R: Read>(
                &self,
                _reader: &mut R,
                buffer: &mut Vec<u8>,
                _payload_len: usize,
            ) -> Result<Option<usize>> {
                buffer.clear();
                Ok(Some(8))
            }
        }
        let err = recover_with(
            Cursor::new(&wire),
            OverreportingDeframer,
            &mut scratch,
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));

        // 3. Buggy custom deframer returning `Ok(Some(0))` without consuming any
        //    bytes fails loudly with `InvalidFrame` before invoking `on_frame`
        //    rather than looping forever (matching `SliceReader`).
        struct ZeroProgressDeframer;
        impl Deframer for ZeroProgressDeframer {
            fn read_and_deframe<R: Read>(
                &self,
                _reader: &mut R,
                _buffer: &mut Vec<u8>,
            ) -> Result<Option<usize>> {
                Ok(Some(0))
            }

            fn read_after_length<R: Read>(
                &self,
                _reader: &mut R,
                _buffer: &mut Vec<u8>,
                _payload_len: usize,
            ) -> Result<Option<usize>> {
                unreachable!()
            }
        }
        let mut visited = 0usize;
        let zero_err = recover_with(
            Cursor::new(&wire),
            ZeroProgressDeframer,
            &mut scratch,
            |_| {
                visited += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(matches!(zero_err.kind(), ErrorKind::InvalidFrame { .. }));
        assert_eq!(visited, 0);

        // 4. `CountingReader` u64 overflow surfaces `ErrorKind::Io(InvalidData)`
        //    rather than wrapping `last_good_offset`.
        struct DummyZeroReader;
        impl Read for DummyZeroReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                buf.fill(0);
                Ok(buf.len())
            }
        }
        let mut counting = CountingReader {
            inner: DummyZeroReader,
            count: u64::MAX - 2,
        };
        let mut tmp = [0u8; 4];
        let ovf_err = counting.read(&mut tmp).unwrap_err();
        assert_eq!(ovf_err.kind(), std::io::ErrorKind::InvalidData);
    }
}
