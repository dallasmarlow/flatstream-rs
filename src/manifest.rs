//! Normative manifest contract and crash-safe persistence for headerless stream sets.
//!
//! `flatstream` wire streams carry no in-band stream header or magic bytes
//! (`docs/WIRE_FORMAT_SPEC.md`). Persistent journals and segment sets store a
//! [`Manifest`] beside their segment files as the sole source of truth for
//! framing generation ([`FRAMING_GENERATION_V2`]), checksum profile
//! ([`FramingProfile`]), application schema generation, and per-segment
//! lifecycle state ([`SegmentState::Active`] vs. [`SegmentState::Sealed`]).
//!
//! Callers must validate the manifest against their expected strategy and schema
//! generation ([`Manifest::verify_strategy`], or [`Manifest::verify_defaults`]
//! paired with per-segment [`SegmentEntry::verify_strategy`]) *before*
//! constructing a reader or running recovery on any segment file.
//!
//! ## Scope and Manifest Commit-Point Invariant
//!
//! Scope: binary manifest encoding/decoding, strategy verification, rolling
//! write-time segment digests ([`SegmentDigest`], [`DigestWriter`]), atomic
//! manifest commits ([`Manifest::write_to_dir`], [`sync_dir`]), orphan-file
//! garbage collection ([`Manifest::purge_untracked_files`]), and state-gated
//! segment recovery ([`SegmentEntry::recover_segment_file_with`]).
//!
//! The committed `MANIFEST` file is the single atomic commit point for segment
//! membership. Journals must obey three ordering rules across crashes:
//!
//! 1. **Create or rotate an active segment:** Flush, `sync_all`, and seal
//!    ([`Manifest::seal_segment`]) any outgoing segment, then create (and
//!    optionally `sync_all`) the empty new segment file on disk *before* calling
//!    [`Manifest::add_active_segment`] and [`Manifest::write_to_dir`]. Never
//!    commit a manifest that references a segment file not yet present on disk.
//! 2. **Retire an old segment:** Call [`Manifest::remove_segment`] and
//!    [`Manifest::write_to_dir`] *before* unlinking the retired segment file
//!    with `std::fs::remove_file`, followed by [`sync_dir`]. Never unlink a
//!    segment file still referenced by the committed `MANIFEST`.
//! 3. **Self-healing reopen:** Call [`Manifest::recover_dir`] (removing any
//!    uncommitted `MANIFEST.tmp`), verify strategy/schema, call
//!    [`Manifest::purge_untracked_files`] to unlink any pre-commit empty segment
//!    or post-commit unretired orphan file (ensuring `create_new` reopen safety
//!    and storage-budget reclamation), and recover/verify tracked segments in a
//!    single pass via [`SegmentEntry::recover_segment_file_with`].

use crate::checksum::Checksum;
pub use crate::checksum::ChecksumAlgoId;
use crate::durability::Durable;
use crate::error::{Error, ErrorKind, Result};
use crate::framing::{
    BoundedFramer, ChecksumDeframer, ChecksumFramer, DefaultDeframer, DefaultFramer, Deframer,
    Framer, ObserverDeframer, ObserverFramer, ValidatingDeframer, ValidatingFramer,
};
use crate::reader::ReadFrame;
use crate::recover::{recover_with, RecoveryEnd, RecoveryReport};
use crate::validation::Validator;
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, IoSlice, Read, Write};
use std::path::{Component, Path, PathBuf};

/// Default file name for a journal directory's committed manifest.
pub const MANIFEST_FILE_NAME: &str = "MANIFEST";

/// Default sibling temporary file name used during atomic manifest updates.
pub const MANIFEST_TEMP_FILE_NAME: &str = "MANIFEST.tmp";

/// Current manifest container format version (`1`).
pub const MANIFEST_VERSION_V1: u16 = 1;

/// Current headerless wire-framing generation (`2`, `docs/WIRE_FORMAT_SPEC.md`).
pub const FRAMING_GENERATION_V2: u16 = 2;

/// Domain separator fed into the manifest's header and body CRC-32/ISO-HDLC.
pub const MANIFEST_CRC_DOMAIN: &[u8] = b"flatstream.manifest.v1";

/// Defensive upper bound (64 MiB) applied before reading a manifest into memory
/// so a corrupt or foreign file cannot trigger an unbounded allocation.
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;

/// Minimum encoded v1 manifest size (0 segments): 12B header + 3B `app_id` +
/// 4B framing + 4B `schema_gen` + 2B `schema_id` + 4B `seg_count` + 4B body CRC.
const MIN_MANIFEST_BYTES: usize = 33;

/// Minimum wire bytes occupied by one encoded segment entry before field
/// validation (`8B id + 2B name_len + 4B framing + 4B schema_gen + 2B schema_id_len + 1B state + 1B flags + 4B metadata_len`).
const MIN_SEGMENT_ENTRY_WIRE_BYTES: usize = 26;

/// Buffer size (64 KiB) used for streaming segment verification and recovery reads.
const IO_BUF_BYTES: usize = 64 * 1024;

const SEGMENT_STATE_ACTIVE: u8 = 0;
const SEGMENT_STATE_SEALED_LEN_ONLY: u8 = 1;
const SEGMENT_STATE_SEALED_WITH_HASH: u8 = 2;

const ENTRY_FLAG_HAS_SEQ_RANGE: u8 = 1 << 0;
const ENTRY_FLAG_HAS_FRAME_COUNT: u8 = 1 << 1;
const ENTRY_KNOWN_FLAGS_MASK: u8 = ENTRY_FLAG_HAS_SEQ_RANGE | ENTRY_FLAG_HAS_FRAME_COUNT;

// Compile-time CRC-32/ISO-HDLC lookup table (`0xEDB8_8320`, KAT `"123456789"` ->
// `0xCBF4_3926`) used when the `crc32` feature (`crc32fast` SIMD backend) is
// disabled, and in unit tests to pin bit-exact equivalence across backends.
#[cfg(any(not(feature = "crc32"), test))]
const CRC32_ISO_HDLC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

#[cfg(any(not(feature = "crc32"), test))]
#[inline]
fn crc32_iso_hdlc_scalar(mut crc: u32, bytes: &[u8]) -> u32 {
    crc = !crc;
    for &byte in bytes {
        crc = (crc >> 8) ^ CRC32_ISO_HDLC_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize];
    }
    !crc
}

#[inline]
pub(crate) fn crc32_iso_hdlc_update(crc: u32, bytes: &[u8]) -> u32 {
    #[cfg(feature = "crc32")]
    {
        let mut hasher = crc32fast::Hasher::new_with_initial(crc);
        hasher.update(bytes);
        hasher.finalize()
    }
    #[cfg(not(feature = "crc32"))]
    {
        crc32_iso_hdlc_scalar(crc, bytes)
    }
}

#[inline]
fn compute_manifest_crc32(body: &[u8]) -> u32 {
    crc32_iso_hdlc_update(crc32_iso_hdlc_update(0, MANIFEST_CRC_DOMAIN), body)
}

/// Incremental whole-segment byte counter and CRC-32/ISO-HDLC digest accumulator
/// for `O(1)` write-time segment sealing ([`Manifest::seal_segment`]).
///
/// Pair with [`DigestWriter`] on the live append path so segment rotation never
/// re-reads a completed segment file from disk.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SegmentDigest {
    byte_len: u64,
    crc: u32,
}

impl SegmentDigest {
    /// Creates an empty digest state (`byte_len = 0`, initial CRC-32 = `0`).
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            byte_len: 0,
            crc: 0,
        }
    }

    /// Reconstructs a [`SegmentDigest`] from a previously observed `byte_len`
    /// and running CRC-32/ISO-HDLC `crc32` state (for example, after scanning
    /// an `Active` segment on reopen before resuming appends via
    /// [`DigestWriter::with_digest`]).
    #[inline]
    #[must_use]
    pub const fn from_parts(byte_len: u64, crc32: u32) -> Self {
        Self {
            byte_len,
            crc: crc32,
        }
    }

    /// Feeds `bytes` into the rolling byte count and CRC-32/ISO-HDLC state.
    ///
    /// # Panics
    ///
    /// Panics if the cumulative byte count exceeds `u64::MAX`.
    #[inline]
    pub fn update(&mut self, bytes: &[u8]) {
        self.byte_len = self
            .byte_len
            .checked_add(bytes.len() as u64)
            .expect("segment digest byte length overflowed u64");
        self.crc = crc32_iso_hdlc_update(self.crc, bytes);
    }

    #[inline]
    fn record_accepted(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        match self.byte_len.checked_add(bytes.len() as u64) {
            Some(next_len) => {
                self.byte_len = next_len;
                self.crc = crc32_iso_hdlc_update(self.crc, bytes);
                Ok(())
            }
            None => {
                let remaining = (u64::MAX - self.byte_len) as usize;
                self.byte_len = u64::MAX;
                self.crc = crc32_iso_hdlc_update(self.crc, &bytes[..remaining]);
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "segment byte length exceeds u64",
                ))
            }
        }
    }

    /// Total bytes fed into this digest so far.
    #[inline]
    #[must_use]
    pub const fn byte_len(&self) -> u64 {
        self.byte_len
    }

    /// Current running 32-bit CRC-32/ISO-HDLC digest state.
    ///
    /// Pair with [`byte_len`](Self::byte_len) and [`from_parts`](Self::from_parts)
    /// to checkpoint or reconstruct a [`SegmentDigest`] across reopen boundaries.
    #[inline]
    #[must_use]
    pub const fn crc32(&self) -> u32 {
        self.crc
    }

    /// Current whole-segment CRC-32/ISO-HDLC digest widened to `u64` for
    /// [`SegmentState::Sealed`].
    #[inline]
    #[must_use]
    pub const fn content_hash(&self) -> u64 {
        self.crc as u64
    }
}

/// [`Write`] and [`Durable`] adapter that maintains a rolling [`SegmentDigest`]
/// over every byte accepted by the inner sink, enabling zero-reread segment
/// sealing via [`Manifest::seal_segment`].
///
/// Composes cleanly in either order with [`std::io::BufWriter`]:
/// - `BufWriter<DigestWriter<File>>`: hashes flushed chunks as they reach the
///   file; call `flush()` or `sync_data()` / `sync_all()` before reading
///   [`digest`](Self::digest).
/// - `DigestWriter<BufWriter<File>>`: hashes each frame as `StreamWriter`
///   emits it (preserving single-call [`write_vectored`](Write::write_vectored)
///   framing); still call `flush()` or `sync_data()` / `sync_all()` before
///   sealing so all hashed bytes are durable on disk.
pub struct DigestWriter<W> {
    inner: W,
    digest: SegmentDigest,
}

impl<W> std::fmt::Debug for DigestWriter<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DigestWriter")
            .field("byte_len", &self.digest.byte_len())
            .field("content_hash", &self.digest.content_hash())
            .finish()
    }
}

impl<W> DigestWriter<W> {
    /// Wraps `inner` with a fresh zero-byte [`SegmentDigest`].
    #[inline]
    #[must_use]
    pub const fn new(inner: W) -> Self {
        Self {
            inner,
            digest: SegmentDigest::new(),
        }
    }

    /// Wraps `inner` starting from an existing [`SegmentDigest`] state.
    #[inline]
    #[must_use]
    pub const fn with_digest(inner: W, digest: SegmentDigest) -> Self {
        Self { inner, digest }
    }

    /// Snapshot of the rolling [`SegmentDigest`].
    #[inline]
    #[must_use]
    pub const fn digest(&self) -> SegmentDigest {
        self.digest
    }

    /// Total bytes accepted by the inner sink so far.
    #[inline]
    #[must_use]
    pub const fn byte_len(&self) -> u64 {
        self.digest.byte_len()
    }

    /// Current rolling CRC-32/ISO-HDLC digest over accepted bytes.
    #[inline]
    #[must_use]
    pub const fn content_hash(&self) -> u64 {
        self.digest.content_hash()
    }

    /// Shared reference to the underlying sink.
    ///
    /// No `get_mut` is provided because uncounted writes to `inner` would
    /// desynchronize `byte_len` and `content_hash`.
    #[inline]
    #[must_use]
    pub const fn get_ref(&self) -> &W {
        &self.inner
    }

    /// Consumes the wrapper, returning the underlying sink and final [`SegmentDigest`].
    #[inline]
    #[must_use]
    pub fn into_parts(self) -> (W, SegmentDigest) {
        (self.inner, self.digest)
    }

    /// Consumes the wrapper, returning the underlying sink.
    #[inline]
    #[must_use]
    pub fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Write> Write for DigestWriter<W> {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let remaining = usize::try_from(u64::MAX - self.digest.byte_len).unwrap_or(usize::MAX);
        if !buf.is_empty() && remaining == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "segment byte length exceeds u64",
            ));
        }
        let requested = buf.len().min(remaining);
        let n = self.inner.write(&buf[..requested])?;
        if n > requested {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "inner write reported more bytes than supplied",
            ));
        }
        self.digest.record_accepted(&buf[..n])?;
        Ok(n)
    }

    /// Overriding `write_vectored` preserves single-syscall framing while
    /// hashing the exact accepted prefix across `IoSlice` boundaries.
    ///
    /// `write_all` is intentionally *not* overridden: its default
    /// implementation loops through [`Self::write`], so any partial writes
    /// accepted before a later I/O error are hashed accurately in [`Self::digest`].
    #[inline]
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> std::io::Result<usize> {
        let remaining = u64::MAX - self.digest.byte_len;
        let requested: u128 = bufs.iter().map(|buf| buf.len() as u128).sum();
        if requested > remaining as u128 {
            if let Some(first) = bufs.iter().find(|buf| !buf.is_empty()) {
                return self.write(first);
            }
            return Ok(0);
        }
        let n = self.inner.write_vectored(bufs)?;
        if (n as u128) > requested {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "inner write_vectored reported more bytes than supplied",
            ));
        }
        let mut rem = n;
        for buf in bufs {
            if rem == 0 {
                break;
            }
            let take = rem.min(buf.len());
            self.digest.record_accepted(&buf[..take])?;
            rem -= take;
        }
        debug_assert_eq!(rem, 0);
        Ok(n)
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Durable> Durable for DigestWriter<W> {
    fn sync_data(&mut self) -> std::io::Result<()> {
        self.flush()?;
        self.inner.sync_data()
    }

    fn sync_all(&mut self) -> std::io::Result<()> {
        self.flush()?;
        self.inner.sync_all()
    }
}

/// Computes the whole-slice CRC-32/ISO-HDLC integrity digest for offline or
/// in-memory verification of a sealed segment.
///
/// For live segment rotation, prefer [`DigestWriter`] + [`Manifest::seal_segment`]
/// so sealing never re-reads segment bytes.
#[inline]
#[must_use]
pub fn compute_slice_digest(bytes: &[u8]) -> u64 {
    u64::from(crc32_iso_hdlc_update(0, bytes))
}

struct Crc32Reader<R> {
    inner: R,
    crc: u32,
    bytes_read: u64,
    overflowed: bool,
}

impl<R: Read> Crc32Reader<R> {
    #[inline]
    fn new(inner: R) -> Self {
        Self {
            inner,
            crc: 0,
            bytes_read: 0,
            overflowed: false,
        }
    }

    fn finish_to_eof(mut self) -> Result<(u64, u64)> {
        let mut buf = [0u8; IO_BUF_BYTES];
        loop {
            match self.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        if self.overflowed {
            return Err(Error::invalid_frame("segment file length overflows u64"));
        }
        Ok((self.bytes_read, u64::from(self.crc)))
    }
}

impl<R: Read> Read for Crc32Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.crc = crc32_iso_hdlc_update(self.crc, &buf[..n]);
        match self.bytes_read.checked_add(n as u64) {
            Some(total) => self.bytes_read = total,
            None => self.overflowed = true,
        }
        Ok(n)
    }
}

/// Streams a cold file on disk through a 64 KiB stack buffer and returns
/// `(byte_len, content_hash)` for offline verification, import, or repair tools.
///
/// Do **not** call this on the hot segment-rotation path: wrap the active
/// segment sink in [`DigestWriter`] and pass its [`SegmentDigest`] to
/// [`Manifest::seal_segment`] so rotation performs zero disk reads.
pub fn compute_file_digest(path: &Path) -> Result<(u64, u64)> {
    Crc32Reader::new(File::open(path)?).finish_to_eof()
}

fn verify_sealed_digest(
    expected_len: u64,
    expected_hash: u64,
    actual_len: u64,
    actual_hash: u64,
) -> Result<()> {
    if actual_len != expected_len {
        return Err(Error::invalid_frame_with(
            "sealed segment byte length does not match manifest",
            usize::try_from(actual_len).ok(),
            None,
            usize::try_from(expected_len).ok(),
        ));
    }
    if actual_hash != expected_hash {
        return Err(Error::checksum_mismatch(expected_hash, actual_hash));
    }
    Ok(())
}

/// Synchronizes directory metadata after directory creation, segment file
/// creation, atomic manifest rename, or post-retirement segment file unlinking.
///
/// Platform durability mechanics:
/// - **Unix (Linux, macOS, BSD):** Opens `dir` (or `"."` if empty) via
///   `File::open` and calls `File::sync_all()` (`fcntl(F_FULLFSYNC)` on Apple
///   platforms, `fsync` on Linux/BSD) so directory-entry mutations survive power
///   loss.
/// - **Windows (NTFS):** Returns `Ok(())` without issuing a directory flush.
///   `std::fs::File::open` cannot open a directory handle on Windows (opening a
///   directory for `FlushFileBuffers` requires Win32 `CreateFileW` with
///   `FILE_FLAG_BACKUP_SEMANTICS`, outside `#![forbid(unsafe_code)]`). Callers
///   rely on `FlushFileBuffers` (`File::sync_all()`) on the data/temp file
///   before `std::fs::rename` (`SetFileInformationByHandle` /
///   `FileRenameInfoEx` with `POSIX_SEMANTICS`) plus NTFS metadata journaling.
pub fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let target = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        File::open(target)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

// ---
// Framing Profile & Strategy Matching
// ---

/// Wire framing profile recorded in a [`Manifest`] or [`SegmentEntry`].
///
/// Derive from a concrete framer or deframer via [`HasFramingProfile::framing_profile`],
/// or construct explicitly with [`FramingProfile::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FramingProfile {
    /// Wire framing generation (`2` for headerless v0.2 framing).
    pub framing_generation: u16,
    /// Per-frame checksum algorithm identifier.
    pub checksum_algo: ChecksumAlgoId,
    /// On-wire byte width of the per-frame checksum field (`0..=8`).
    pub checksum_width: u8,
}

impl FramingProfile {
    /// Constructs a framing profile with explicit fields.
    #[inline]
    #[must_use]
    pub const fn new(
        framing_generation: u16,
        checksum_algo: ChecksumAlgoId,
        checksum_width: u8,
    ) -> Self {
        Self {
            framing_generation,
            checksum_algo,
            checksum_width,
        }
    }

    /// Validates that `framing_generation` is supported and `checksum_algo` matches `checksum_width`.
    pub fn validate(&self) -> Result<()> {
        if self.framing_generation != FRAMING_GENERATION_V2 {
            return Err(Error::invalid_frame(
                "unsupported framing generation in manifest",
            ));
        }
        self.checksum_algo.validate_width(self.checksum_width)
    }

    /// Validates both profiles and checks that `self` matches `strategy`.
    pub fn verify_strategy<S: HasFramingProfile + ?Sized>(&self, strategy: &S) -> Result<()> {
        let expected = strategy.framing_profile();
        self.validate()?;
        expected.validate()?;
        if *self != expected {
            return Err(Error::invalid_frame("manifest framing profile mismatch"));
        }
        Ok(())
    }
}

/// Implemented by framers, deframers, policy adapters, and [`FramingProfile`] itself.
pub trait HasFramingProfile {
    /// Returns the wire [`FramingProfile`] produced or expected by this strategy.
    fn framing_profile(&self) -> FramingProfile;
}

impl HasFramingProfile for FramingProfile {
    fn framing_profile(&self) -> FramingProfile {
        *self
    }
}

impl<T: HasFramingProfile + ?Sized> HasFramingProfile for &T {
    fn framing_profile(&self) -> FramingProfile {
        (**self).framing_profile()
    }
}

impl HasFramingProfile for DefaultFramer {
    fn framing_profile(&self) -> FramingProfile {
        FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::None, 0)
    }
}

impl HasFramingProfile for DefaultDeframer {
    fn framing_profile(&self) -> FramingProfile {
        FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::None, 0)
    }
}

impl<C: Checksum> HasFramingProfile for ChecksumFramer<C> {
    fn framing_profile(&self) -> FramingProfile {
        FramingProfile::new(
            FRAMING_GENERATION_V2,
            self.checksum_alg.algo_id(),
            C::SIZE as u8,
        )
    }
}

impl<C: Checksum> HasFramingProfile for ChecksumDeframer<C> {
    fn framing_profile(&self) -> FramingProfile {
        FramingProfile::new(
            FRAMING_GENERATION_V2,
            self.checksum_alg.algo_id(),
            C::SIZE as u8,
        )
    }
}

macro_rules! delegate_framing_profile {
    ($($ty:ty where [$($bounds:tt)*]),* $(,)?) => {
        $(
            impl<$($bounds)*> HasFramingProfile for $ty {
                fn framing_profile(&self) -> FramingProfile {
                    self.inner.framing_profile()
                }
            }
        )*
    };
}

delegate_framing_profile!(
    BoundedFramer<F> where [F: Framer + HasFramingProfile],
    ValidatingFramer<F, V> where [F: Framer + HasFramingProfile, V: Validator],
    ValidatingDeframer<D, V> where [D: HasFramingProfile, V: Validator],
    ObserverFramer<F, C> where [F: Framer + HasFramingProfile, C: Fn(&[u8])],
    ObserverDeframer<D, C> where [D: HasFramingProfile, C: Fn(&[u8])],
);

// ---
// Segment Entry & Lifecycle State
// ---

/// Inclusive sequence-number range `[first_seq, last_seq]` recorded for a segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SequenceRange {
    /// First sequence number present in the segment.
    pub first_seq: u64,
    /// Final sequence number present in the segment (`>= first_seq`).
    pub last_seq: u64,
}

impl SequenceRange {
    /// Creates a validated inclusive sequence range (`first_seq <= last_seq`).
    pub fn new(first_seq: u64, last_seq: u64) -> Result<Self> {
        let range = Self {
            first_seq,
            last_seq,
        };
        range.validate()?;
        Ok(range)
    }

    /// Validates that `first_seq <= last_seq`.
    pub fn validate(&self) -> Result<()> {
        if self.first_seq > self.last_seq {
            return Err(Error::invalid_frame(
                "manifest segment sequence range has first_seq > last_seq",
            ));
        }
        Ok(())
    }
}

/// Lifecycle state of a segment file tracked in a [`Manifest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SegmentState {
    /// Open for appending; recovery may truncate a [`RecoveryEnd::TornTail`].
    Active,
    /// Immutable; recovery verifies `byte_len`, `CleanEof`, optional
    /// `frame_count`, and optional `content_hash` without ever truncating.
    Sealed {
        /// Final on-disk byte length of the sealed segment file.
        byte_len: u64,
        /// Optional whole-file CRC-32/ISO-HDLC digest accumulated at write time
        /// via [`DigestWriter`] / [`SegmentDigest`] (or offline via
        /// [`compute_file_digest`]). When `None`, recovery verifies exact
        /// `byte_len`, `CleanEof`, and per-frame integrity without computing a
        /// whole-file digest; when `Some(hash)`, recovery additionally verifies
        /// the whole-file digest in the same single streaming read pass.
        content_hash: Option<u64>,
    },
}

/// Validates that `file_name` is a single relative path component within the
/// journal directory and does not collide (case-insensitively) with `MANIFEST`
/// or `MANIFEST.tmp`.
pub fn validate_segment_file_name(file_name: &str) -> Result<()> {
    if file_name.is_empty() || file_name.len() > u16::MAX as usize {
        return Err(Error::invalid_frame(
            "manifest segment file_name must be 1..=65535 bytes",
        ));
    }
    if file_name == "."
        || file_name == ".."
        || file_name.eq_ignore_ascii_case(MANIFEST_FILE_NAME)
        || file_name.eq_ignore_ascii_case(MANIFEST_TEMP_FILE_NAME)
    {
        return Err(Error::invalid_frame(
            "manifest segment file_name collides with reserved directory or manifest name",
        ));
    }
    if file_name
        .chars()
        .any(|c| matches!(c, '/' | '\\' | ':' | '\0') || c.is_control())
    {
        return Err(Error::invalid_frame(
            "manifest segment file_name contains path separator, drive colon, NUL, or control char",
        ));
    }
    let mut comps = Path::new(file_name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(Error::invalid_frame(
            "manifest segment file_name must be a single relative path component",
        )),
    }
}

fn validate_identifier_str(value: &str, msg: &'static str, allow_empty: bool) -> Result<()> {
    if (!allow_empty && value.is_empty())
        || value.len() > u16::MAX as usize
        || value.bytes().any(|b| b == 0)
    {
        return Err(Error::invalid_frame(msg));
    }
    Ok(())
}

/// Per-segment entry in a [`Manifest`].
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct SegmentEntry {
    /// Monotonic or application-assigned segment identifier.
    pub segment_id: u64,
    /// Relative file name inside the journal directory (e.g., `"00000000.seg"`).
    pub file_name: String,
    /// Framing profile (`framing_generation`, `checksum_algo`, `checksum_width`).
    pub framing: FramingProfile,
    /// Application payload schema generation (`>= 1`).
    pub schema_generation: u32,
    /// Optional application payload schema identifier.
    pub schema_id: String,
    /// Lifecycle state (`Active` vs. `Sealed { byte_len, content_hash }`).
    pub state: SegmentState,
    /// Optional inclusive application sequence range `[first_seq, last_seq]`.
    pub sequence_range: Option<SequenceRange>,
    /// Optional count of intact frames in this segment.
    pub frame_count: Option<u64>,
    /// Optional opaque application metadata bytes.
    pub metadata: Vec<u8>,
}

impl std::fmt::Debug for SegmentEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SegmentEntry")
            .field("segment_id", &self.segment_id)
            .field("file_name", &self.file_name)
            .field("framing", &self.framing)
            .field("schema_generation", &self.schema_generation)
            .field("schema_id", &self.schema_id)
            .field("state", &self.state)
            .field("sequence_range", &self.sequence_range)
            .field("frame_count", &self.frame_count)
            .field("metadata_len", &self.metadata.len())
            .finish()
    }
}

impl SegmentEntry {
    /// Creates a new [`SegmentState::Active`] segment entry.
    #[must_use]
    pub fn new_active(
        segment_id: u64,
        file_name: impl Into<String>,
        framing: FramingProfile,
        schema_generation: u32,
    ) -> Self {
        Self {
            segment_id,
            file_name: file_name.into(),
            framing,
            schema_generation,
            schema_id: String::new(),
            state: SegmentState::Active,
            sequence_range: None,
            frame_count: None,
            metadata: Vec::new(),
        }
    }

    /// Resolves this segment's path inside `dir`.
    #[must_use]
    pub fn file_path(&self, dir: &Path) -> PathBuf {
        dir.join(&self.file_name)
    }

    /// Validates all structural invariants of this segment entry.
    pub fn validate(&self) -> Result<()> {
        validate_segment_file_name(&self.file_name)?;
        self.framing.validate()?;
        if self.schema_generation == 0 {
            return Err(Error::invalid_frame(
                "manifest segment schema_generation must be >= 1",
            ));
        }
        validate_identifier_str(&self.schema_id, "invalid segment schema_id", true)?;
        if let Some(range) = &self.sequence_range {
            range.validate()?;
        }
        if self.metadata.len() > u32::MAX as usize {
            return Err(Error::invalid_frame(
                "manifest segment metadata exceeds u32::MAX bytes",
            ));
        }
        Ok(())
    }

    /// Validates this entry and checks that its framing profile and `schema_generation` match `strategy`.
    pub fn verify_strategy<S: HasFramingProfile + ?Sized>(
        &self,
        strategy: &S,
        expected_schema_generation: u32,
    ) -> Result<()> {
        self.validate()?;
        self.framing.verify_strategy(strategy)?;
        if self.schema_generation != expected_schema_generation {
            return Err(Error::invalid_frame(
                "manifest segment schema_generation mismatch",
            ));
        }
        Ok(())
    }

    /// For a [`SegmentState::Sealed`] entry, verifies the file's `byte_len` in
    /// `dir` (`O(1)` `std::fs::metadata` check when `content_hash` is `None`,
    /// or `metadata` + whole-file CRC-32/ISO-HDLC verification when
    /// `content_hash` is `Some(_)`).
    pub fn verify_sealed_file(&self, dir: &Path) -> Result<()> {
        self.validate()?;
        match self.state {
            SegmentState::Active => Ok(()),
            SegmentState::Sealed {
                byte_len,
                content_hash: None,
            } => {
                let meta_len = std::fs::metadata(self.file_path(dir))?.len();
                if meta_len != byte_len {
                    return Err(Error::invalid_frame_with(
                        "sealed segment byte length does not match manifest",
                        usize::try_from(meta_len).ok(),
                        None,
                        usize::try_from(byte_len).ok(),
                    ));
                }
                Ok(())
            }
            SegmentState::Sealed {
                byte_len,
                content_hash: Some(expected_hash),
            } => {
                let file = File::open(self.file_path(dir))?;
                let meta_len = file.metadata()?.len();
                if meta_len != byte_len {
                    return Err(Error::invalid_frame_with(
                        "sealed segment byte length does not match manifest",
                        usize::try_from(meta_len).ok(),
                        None,
                        usize::try_from(byte_len).ok(),
                    ));
                }
                let (actual_len, actual_hash) = Crc32Reader::new(file).finish_to_eof()?;
                verify_sealed_digest(byte_len, expected_hash, actual_len, actual_hash)
            }
        }
    }

    /// Single-pass visitor variant of [`recover_segment_file`](Self::recover_segment_file)
    /// reusing caller-owned `scratch` across segments so multi-segment journal
    /// reopen verifies integrity and rebuilds in-memory indexes in one read pass
    /// with one allocation.
    ///
    /// Contract:
    /// - Validates strategy and `expected_schema_generation` *before* opening the file.
    /// - **`SegmentState::Sealed { byte_len, content_hash }`:** Enforces
    ///   `metadata().len() == byte_len`, streams frames once through a 64 KiB
    ///   buffer (also computing whole-file CRC-32/ISO-HDLC when `content_hash`
    ///   is `Some(hash)`), enforces `CleanEof`, `last_good_offset == byte_len`,
    ///   and optional `frame_count`, and **never** truncates.
    /// - **`SegmentState::Active`:** Streams intact frames through a 64 KiB
    ///   buffer and, if `report.end == RecoveryEnd::TornTail`, truncates the
    ///   file to `report.last_good_offset` and calls `file.sync_all()`.
    /// - Any `Err` returned by `on_frame` propagates immediately and intact
    ///   without truncating the file. Because `on_frame` runs incrementally
    ///   during the single read pass, callers should discard partial index state
    ///   built for a segment if `recover_segment_file_with` returns `Err`.
    pub fn recover_segment_file_with<D, F>(
        &self,
        dir: &Path,
        deframer: D,
        expected_schema_generation: u32,
        scratch: &mut Vec<u8>,
        mut on_frame: F,
    ) -> Result<RecoveryReport>
    where
        D: Deframer + HasFramingProfile,
        F: FnMut(ReadFrame<'_>) -> Result<()>,
    {
        // Verify framing and schema generation before touching the file so a
        // misconfigured caller cannot mistake a valid foreign stream for a
        // torn tail and truncate it.
        self.verify_strategy(&deframer, expected_schema_generation)?;
        let path = self.file_path(dir);
        match self.state {
            SegmentState::Sealed {
                byte_len,
                content_hash: Some(expected_hash),
            } => {
                let file = File::open(&path)?;
                let meta_len = file.metadata()?.len();
                if meta_len != byte_len {
                    return Err(Error::invalid_frame_with(
                        "sealed segment byte length does not match manifest",
                        usize::try_from(meta_len).ok(),
                        None,
                        usize::try_from(byte_len).ok(),
                    ));
                }
                let mut reader = BufReader::with_capacity(IO_BUF_BYTES, Crc32Reader::new(file));
                let mut visitor_failed = false;
                let recover_res = recover_with(&mut reader, deframer, scratch, |frame| {
                    on_frame(frame).inspect_err(|_| visitor_failed = true)
                });
                if visitor_failed {
                    return recover_res;
                }
                if let Err(e) = &recover_res {
                    if matches!(e.kind(), ErrorKind::Io(_)) {
                        return recover_res;
                    }
                }
                let (actual_len, actual_hash) = reader.into_inner().finish_to_eof()?;
                verify_sealed_digest(byte_len, expected_hash, actual_len, actual_hash)?;
                let report = recover_res?;
                self.verify_sealed_report(&report, byte_len)?;
                Ok(report)
            }
            SegmentState::Sealed {
                byte_len,
                content_hash: None,
            } => {
                let file = File::open(&path)?;
                let meta_len = file.metadata()?.len();
                if meta_len != byte_len {
                    return Err(Error::invalid_frame_with(
                        "sealed segment byte length does not match manifest",
                        usize::try_from(meta_len).ok(),
                        None,
                        usize::try_from(byte_len).ok(),
                    ));
                }
                let mut reader = BufReader::with_capacity(IO_BUF_BYTES, file);
                let report = recover_with(&mut reader, deframer, scratch, on_frame)?;
                self.verify_sealed_report(&report, byte_len)?;
                Ok(report)
            }
            SegmentState::Active => {
                let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
                let report = {
                    let mut reader = BufReader::with_capacity(IO_BUF_BYTES, &mut file);
                    recover_with(&mut reader, deframer, scratch, on_frame)?
                };
                if report.end == RecoveryEnd::TornTail {
                    file.set_len(report.last_good_offset)?;
                    // Sync the truncation before returning so a torn tail on a
                    // segment that is subsequently sealed cannot resurface after power loss.
                    file.sync_all()?;
                }
                Ok(report)
            }
        }
    }

    /// Validates strategy and schema generation *before* opening the segment file, then:
    /// - for [`SegmentState::Sealed`], verifies `byte_len`, `CleanEof`, `frame_count`, and optional `content_hash` in a single streaming read pass without ever truncating;
    /// - for [`SegmentState::Active`], recovers the intact prefix and truncates + `sync_all()` on [`RecoveryEnd::TornTail`].
    pub fn recover_segment_file<D: Deframer + HasFramingProfile>(
        &self,
        dir: &Path,
        deframer: D,
        expected_schema_generation: u32,
    ) -> Result<RecoveryReport> {
        let mut scratch = Vec::new();
        self.recover_segment_file_with(
            dir,
            deframer,
            expected_schema_generation,
            &mut scratch,
            |_| Ok(()),
        )
    }

    fn verify_sealed_report(&self, report: &RecoveryReport, byte_len: u64) -> Result<()> {
        if report.end != RecoveryEnd::CleanEof || report.last_good_offset != byte_len {
            return Err(Error::invalid_frame(
                "torn frame inside sealed segment; sealed segments are never truncated",
            ));
        }
        if self.frame_count.is_some_and(|exp| report.frames != exp) {
            return Err(Error::invalid_frame(
                "sealed segment frame_count does not match manifest",
            ));
        }
        Ok(())
    }
}

// ---
// Manifest Container & Crash-Safe Persistence
// ---

/// Durable manifest describing a journal or segment-set directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Manifest format version ([`MANIFEST_VERSION_V1`] = `1`).
    pub manifest_version: u16,
    /// Application or journal-family identifier (non-empty).
    pub app_id: String,
    /// Default framing profile inherited by newly added segments.
    pub default_framing: FramingProfile,
    /// Default application payload schema generation (`>= 1`).
    pub default_schema_generation: u32,
    /// Optional default application payload schema identifier.
    pub default_schema_id: String,
    /// Ordered per-segment entries tracked by this manifest.
    pub segments: Vec<SegmentEntry>,
}

impl Manifest {
    /// Creates an empty v1 [`Manifest`] for `app_id`.
    #[must_use]
    pub fn new(
        app_id: impl Into<String>,
        default_framing: FramingProfile,
        default_schema_generation: u32,
    ) -> Self {
        Self {
            manifest_version: MANIFEST_VERSION_V1,
            app_id: app_id.into(),
            default_framing,
            default_schema_generation,
            default_schema_id: String::new(),
            segments: Vec::new(),
        }
    }

    /// Validates and appends a [`SegmentEntry`], rejecting duplicate `segment_id`s or
    /// case-insensitively colliding `file_name`s (so APFS/NTFS cannot alias two segments).
    pub fn add_segment(&mut self, entry: SegmentEntry) -> Result<&mut SegmentEntry> {
        entry.validate()?;
        if self
            .segments
            .iter()
            .any(|e| e.segment_id == entry.segment_id)
        {
            return Err(Error::invalid_frame("duplicate segment_id in manifest"));
        }
        if self.contains_file(&entry.file_name) {
            return Err(Error::invalid_frame(
                "duplicate segment file_name in manifest",
            ));
        }
        self.segments.push(entry);
        Ok(self.segments.last_mut().expect("just pushed"))
    }

    /// Registers an [`SegmentState::Active`] segment inheriting this manifest's defaults.
    ///
    /// To preserve the commit-point invariant, create the empty segment file on
    /// disk *before* calling `add_active_segment` + [`write_to_dir`](Self::write_to_dir).
    pub fn add_active_segment(
        &mut self,
        segment_id: u64,
        file_name: impl Into<String>,
    ) -> Result<&mut SegmentEntry> {
        let mut entry = SegmentEntry::new_active(
            segment_id,
            file_name,
            self.default_framing,
            self.default_schema_generation,
        );
        if !self.default_schema_id.is_empty() {
            entry.schema_id = self.default_schema_id.clone();
        }
        self.add_segment(entry)
    }

    /// Transitions `segment_id` from [`SegmentState::Active`] to
    /// [`SegmentState::Sealed`] in `O(1)` using the `byte_len` and optional
    /// `content_hash` recorded on the write path (see [`DigestWriter`] and
    /// [`SegmentDigest`]).
    ///
    /// Performs zero disk I/O. Returns [`ErrorKind::InvalidFrame`] if
    /// `segment_id` is absent or already sealed.
    pub fn seal_segment(
        &mut self,
        segment_id: u64,
        byte_len: u64,
        content_hash: Option<u64>,
    ) -> Result<&mut SegmentEntry> {
        let entry = self
            .segment_mut(segment_id)
            .ok_or_else(|| Error::invalid_frame("segment_id not found in manifest"))?;
        if !matches!(entry.state, SegmentState::Active) {
            return Err(Error::invalid_frame("manifest: segment is already sealed"));
        }
        entry.validate()?;
        entry.state = SegmentState::Sealed {
            byte_len,
            content_hash,
        };
        Ok(entry)
    }

    /// Looks up a segment entry by `segment_id`.
    #[must_use]
    pub fn segment(&self, segment_id: u64) -> Option<&SegmentEntry> {
        self.segments.iter().find(|e| e.segment_id == segment_id)
    }

    /// Mutably looks up a segment entry by `segment_id`.
    pub fn segment_mut(&mut self, segment_id: u64) -> Option<&mut SegmentEntry> {
        self.segments
            .iter_mut()
            .find(|e| e.segment_id == segment_id)
    }

    /// Returns `true` if `self.segments` tracks `file_name` (matched ASCII
    /// case-insensitively, matching APFS/NTFS collision semantics).
    #[must_use]
    pub fn contains_file(&self, file_name: &str) -> bool {
        self.segments
            .iter()
            .any(|e| e.file_name.eq_ignore_ascii_case(file_name))
    }

    /// Removes and returns the segment entry with `segment_id`, if present.
    ///
    /// To preserve the commit-point invariant, persist the updated manifest with
    /// [`write_to_dir`](Self::write_to_dir) *before* unlinking the retired file
    /// on disk and calling [`sync_dir`].
    pub fn remove_segment(&mut self, segment_id: u64) -> Option<SegmentEntry> {
        let idx = self
            .segments
            .iter()
            .position(|e| e.segment_id == segment_id)?;
        Some(self.segments.remove(idx))
    }

    /// Unlinks regular files in `dir` whose UTF-8 file name satisfies
    /// `is_managed_file(name)` and is absent from `self.segments` (matched
    /// case-insensitively), returning the sorted list of removed file names.
    ///
    /// Safety guarantees:
    /// - Non-regular entries (directories, symlinks, FIFOs, sockets) are never
    ///   followed or removed (`DirEntry::file_type()?.is_file()`).
    /// - Non-UTF-8 OS file names are skipped.
    /// - `MANIFEST` and `MANIFEST.tmp` (matched case-insensitively) are
    ///   unconditionally skipped *before* calling `is_managed_file`.
    /// - Candidate file names are sorted lexicographically *before* unlinking,
    ///   `ErrorKind::NotFound` on `remove_file` is tolerated, and [`sync_dir`]
    ///   is called once if one or more files were unlinked.
    ///
    /// Call this on reopen *after* [`recover_dir`](Self::recover_dir) and
    /// strategy verification ([`verify_strategy`](Self::verify_strategy) or
    /// [`verify_defaults`](Self::verify_defaults), confirming `app_id` before
    /// unlinking anything) to reap orphan segment files left behind by an
    /// interrupted pre-commit segment creation or an interrupted post-commit
    /// segment retirement.
    pub fn purge_untracked_files<P>(
        &self,
        dir: &Path,
        mut is_managed_file: P,
    ) -> Result<Vec<String>>
    where
        P: FnMut(&str) -> bool,
    {
        let tracked: HashSet<String> = self
            .segments
            .iter()
            .map(|e| e.file_name.to_ascii_lowercase())
            .collect();

        let mut candidates: Vec<(String, PathBuf)> = Vec::new();
        for entry_res in std::fs::read_dir(dir)? {
            let entry = entry_res?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let os_name = entry.file_name();
            let Some(name) = os_name.to_str() else {
                continue;
            };
            if name.eq_ignore_ascii_case(MANIFEST_FILE_NAME)
                || name.eq_ignore_ascii_case(MANIFEST_TEMP_FILE_NAME)
            {
                continue;
            }
            if !tracked.contains(&name.to_ascii_lowercase()) && is_managed_file(name) {
                candidates.push((name.to_owned(), entry.path()));
            }
        }

        candidates.sort_by(|a, b| a.0.cmp(&b.0));

        let mut purged = Vec::with_capacity(candidates.len());
        for (name, path) in candidates {
            match std::fs::remove_file(&path) {
                Ok(()) => purged.push(name),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }

        if !purged.is_empty() {
            sync_dir(dir)?;
        }
        Ok(purged)
    }

    /// Validates all structural invariants of this manifest and all contained segment entries.
    pub fn validate(&self) -> Result<()> {
        if self.manifest_version != MANIFEST_VERSION_V1 {
            return Err(Error::invalid_frame("unsupported manifest version"));
        }
        validate_identifier_str(&self.app_id, "invalid manifest app_id", false)?;
        self.default_framing.validate()?;
        if self.default_schema_generation == 0 {
            return Err(Error::invalid_frame(
                "manifest default_schema_generation must be >= 1",
            ));
        }
        validate_identifier_str(
            &self.default_schema_id,
            "invalid manifest default_schema_id",
            true,
        )?;

        let mut seen_ids = HashSet::with_capacity(self.segments.len());
        let mut seen_names = HashSet::with_capacity(self.segments.len());
        for entry in &self.segments {
            entry.validate()?;
            if !seen_ids.insert(entry.segment_id) {
                return Err(Error::invalid_frame("duplicate segment_id in manifest"));
            }
            if !seen_names.insert(entry.file_name.to_ascii_lowercase()) {
                return Err(Error::invalid_frame(
                    "duplicate segment file_name in manifest",
                ));
            }
        }
        Ok(())
    }

    /// Validates this manifest (including structural invariants of all contained segments)
    /// and checks that `app_id`, `default_framing`, and `default_schema_generation` match
    /// `strategy` and `expected_schema_generation`.
    ///
    /// Use this method for multi-generation segment sets where historical sealed segments
    /// retain an older `framing` or `schema_generation`; each segment must then be
    /// verified with [`SegmentEntry::verify_strategy`] or [`SegmentEntry::recover_segment_file_with`]
    /// before reading. For homogeneous segment sets, prefer [`Manifest::verify_strategy`].
    pub fn verify_defaults<S: HasFramingProfile + ?Sized>(
        &self,
        expected_app_id: &str,
        strategy: &S,
        expected_schema_generation: u32,
    ) -> Result<()> {
        self.validate()?;
        if self.app_id != expected_app_id {
            return Err(Error::invalid_frame("manifest app_id mismatch"));
        }
        self.default_framing.verify_strategy(strategy)?;
        if self.default_schema_generation != expected_schema_generation {
            return Err(Error::invalid_frame(
                "manifest default_schema_generation mismatch",
            ));
        }
        Ok(())
    }

    /// Validates this manifest and checks that `app_id`, `default_framing`,
    /// `default_schema_generation`, and every segment in `self.segments` match
    /// `strategy` and `expected_schema_generation`.
    ///
    /// For multi-generation segment sets where older sealed segments use a prior
    /// `framing` or `schema_generation`, use [`Manifest::verify_defaults`] paired
    /// with per-segment [`SegmentEntry::verify_strategy`] or [`SegmentEntry::recover_segment_file_with`].
    pub fn verify_strategy<S: HasFramingProfile + ?Sized>(
        &self,
        expected_app_id: &str,
        strategy: &S,
        expected_schema_generation: u32,
    ) -> Result<()> {
        self.verify_defaults(expected_app_id, strategy, expected_schema_generation)?;
        for entry in &self.segments {
            entry.verify_strategy(strategy, expected_schema_generation)?;
        }
        Ok(())
    }

    /// Validates and encodes this manifest into its canonical binary representation.
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        self.encode_raw(0)
    }

    #[cfg(test)]
    fn encode_unvalidated(&self) -> Result<Vec<u8>> {
        self.encode_raw(0)
    }

    fn encode_raw(&self, flags: u16) -> Result<Vec<u8>> {
        let segment_count = u32::try_from(self.segments.len())
            .map_err(|_| Error::invalid_frame("manifest segment count exceeds u32::MAX"))?;

        let mut out = Vec::with_capacity(68 + self.segments.len() * 48);
        // 12-byte header: [version: u16 LE][flags: u16 LE][total_byte_len: u32 LE][header_crc32: u32 LE]
        out.extend_from_slice(&self.manifest_version.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&[0u8; 8]); // total_byte_len and header_crc32 patched below

        write_str_u16(&mut out, &self.app_id)?;
        write_framing_profile(&mut out, self.default_framing);
        out.extend_from_slice(&self.default_schema_generation.to_le_bytes());
        write_str_u16(&mut out, &self.default_schema_id)?;
        out.extend_from_slice(&segment_count.to_le_bytes());

        for entry in &self.segments {
            let metadata_len = u32::try_from(entry.metadata.len())
                .map_err(|_| Error::invalid_frame("manifest segment metadata exceeds u32::MAX"))?;

            out.extend_from_slice(&entry.segment_id.to_le_bytes());
            write_str_u16(&mut out, &entry.file_name)?;
            write_framing_profile(&mut out, entry.framing);
            out.extend_from_slice(&entry.schema_generation.to_le_bytes());
            write_str_u16(&mut out, &entry.schema_id)?;

            match entry.state {
                SegmentState::Active => {
                    out.push(SEGMENT_STATE_ACTIVE);
                }
                SegmentState::Sealed {
                    byte_len,
                    content_hash: None,
                } => {
                    out.push(SEGMENT_STATE_SEALED_LEN_ONLY);
                    out.extend_from_slice(&byte_len.to_le_bytes());
                }
                SegmentState::Sealed {
                    byte_len,
                    content_hash: Some(hash),
                } => {
                    out.push(SEGMENT_STATE_SEALED_WITH_HASH);
                    out.extend_from_slice(&byte_len.to_le_bytes());
                    out.extend_from_slice(&hash.to_le_bytes());
                }
            }

            let entry_flags = (u8::from(entry.sequence_range.is_some()) * ENTRY_FLAG_HAS_SEQ_RANGE)
                | (u8::from(entry.frame_count.is_some()) * ENTRY_FLAG_HAS_FRAME_COUNT);
            out.push(entry_flags);

            if let Some(range) = entry.sequence_range {
                out.extend_from_slice(&range.first_seq.to_le_bytes());
                out.extend_from_slice(&range.last_seq.to_le_bytes());
            }
            if let Some(frame_count) = entry.frame_count {
                out.extend_from_slice(&frame_count.to_le_bytes());
            }
            out.extend_from_slice(&metadata_len.to_le_bytes());
            out.extend_from_slice(&entry.metadata);
        }

        let total_len = out
            .len()
            .checked_add(4)
            .ok_or_else(|| Error::invalid_frame("manifest byte length overflows usize"))?;
        if total_len > MAX_MANIFEST_BYTES {
            return Err(Error::invalid_frame_with(
                "encoded manifest exceeds MAX_MANIFEST_BYTES",
                Some(total_len),
                None,
                Some(MAX_MANIFEST_BYTES),
            ));
        }
        let total_len_u32 = u32::try_from(total_len)
            .map_err(|_| Error::invalid_frame("manifest byte length exceeds u32::MAX"))?;
        out[4..8].copy_from_slice(&total_len_u32.to_le_bytes());

        let header_crc = compute_manifest_crc32(&out[0..8]);
        out[8..12].copy_from_slice(&header_crc.to_le_bytes());

        let body_crc = compute_manifest_crc32(&out);
        out.extend_from_slice(&body_crc.to_le_bytes());
        Ok(out)
    }

    /// Decodes and validates a [`Manifest`] from its canonical binary representation.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 12 {
            return Err(Error::unexpected_eof());
        }

        // Verify the 12-byte header CRC-32 over bytes[0..8] before trusting
        // declared_total_len: a bit-flip in bytes[4..8] on a complete manifest
        // must surface as ChecksumMismatch rather than a false UnexpectedEof.
        let expected_hdr_crc = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let actual_hdr_crc = compute_manifest_crc32(&bytes[0..8]);
        if actual_hdr_crc != expected_hdr_crc {
            return Err(Error::checksum_mismatch(
                u64::from(expected_hdr_crc),
                u64::from(actual_hdr_crc),
            ));
        }

        let manifest_version = u16::from_le_bytes(bytes[0..2].try_into().unwrap());
        let flags = u16::from_le_bytes(bytes[2..4].try_into().unwrap());
        let declared_total_len = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;

        if !(MIN_MANIFEST_BYTES..=MAX_MANIFEST_BYTES).contains(&declared_total_len) {
            return Err(Error::invalid_frame_with(
                "manifest declared total_byte_len is outside valid bounds",
                Some(declared_total_len),
                Some(bytes.len()),
                Some(MAX_MANIFEST_BYTES),
            ));
        }
        if bytes.len() < declared_total_len {
            return Err(Error::unexpected_eof());
        }
        if bytes.len() != declared_total_len {
            return Err(Error::invalid_frame_with(
                "manifest declared total_byte_len does not match slice length",
                Some(declared_total_len),
                Some(bytes.len()),
                None,
            ));
        }

        // Verify the trailing domain-separated CRC-32 before trusting interior counts.
        let body = &bytes[..declared_total_len - 4];
        let expected_crc = u32::from_le_bytes(bytes[declared_total_len - 4..].try_into().unwrap());
        let actual_crc = compute_manifest_crc32(body);
        if actual_crc != expected_crc {
            return Err(Error::checksum_mismatch(
                u64::from(expected_crc),
                u64::from(actual_crc),
            ));
        }

        if manifest_version != MANIFEST_VERSION_V1 || flags != 0 {
            return Err(Error::invalid_frame(
                "unsupported manifest version or nonzero header flags",
            ));
        }

        let mut cursor = 12usize;
        let app_id = read_str_u16(body, &mut cursor)?;
        let default_framing = read_framing_profile(body, &mut cursor)?;
        let default_schema_generation = read_u32(body, &mut cursor)?;
        let default_schema_id = read_str_u16(body, &mut cursor)?;
        let segment_count = read_u32(body, &mut cursor)? as usize;

        // Bound the pre-allocation against the minimum wire size of a segment
        // record so a forged CRC-valid manifest cannot pre-allocate gigabytes.
        if segment_count > body.len().saturating_sub(cursor) / MIN_SEGMENT_ENTRY_WIRE_BYTES {
            return Err(Error::invalid_frame(
                "manifest segment_count exceeds remaining body bytes",
            ));
        }

        let mut segments = Vec::with_capacity(segment_count);
        for _ in 0..segment_count {
            let segment_id = read_u64(body, &mut cursor)?;
            let file_name = read_str_u16(body, &mut cursor)?;
            let framing = read_framing_profile(body, &mut cursor)?;
            let schema_generation = read_u32(body, &mut cursor)?;
            let schema_id = read_str_u16(body, &mut cursor)?;
            let state = match read_u8(body, &mut cursor)? {
                SEGMENT_STATE_ACTIVE => SegmentState::Active,
                SEGMENT_STATE_SEALED_LEN_ONLY => SegmentState::Sealed {
                    byte_len: read_u64(body, &mut cursor)?,
                    content_hash: None,
                },
                SEGMENT_STATE_SEALED_WITH_HASH => SegmentState::Sealed {
                    byte_len: read_u64(body, &mut cursor)?,
                    content_hash: Some(read_u64(body, &mut cursor)?),
                },
                _ => {
                    return Err(Error::invalid_frame(
                        "unknown segment state tag in manifest",
                    ))
                }
            };

            let entry_flags = read_u8(body, &mut cursor)?;
            if entry_flags & !ENTRY_KNOWN_FLAGS_MASK != 0 {
                return Err(Error::invalid_frame(
                    "manifest segment entry has unsupported nonzero flags",
                ));
            }

            let sequence_range = if entry_flags & ENTRY_FLAG_HAS_SEQ_RANGE != 0 {
                Some(SequenceRange {
                    first_seq: read_u64(body, &mut cursor)?,
                    last_seq: read_u64(body, &mut cursor)?,
                })
            } else {
                None
            };
            let frame_count = if entry_flags & ENTRY_FLAG_HAS_FRAME_COUNT != 0 {
                Some(read_u64(body, &mut cursor)?)
            } else {
                None
            };

            let metadata_len = read_u32(body, &mut cursor)? as usize;
            let metadata = read_slice(body, &mut cursor, metadata_len)?.to_vec();

            segments.push(SegmentEntry {
                segment_id,
                file_name,
                framing,
                schema_generation,
                schema_id,
                state,
                sequence_range,
                frame_count,
                metadata,
            });
        }

        if cursor != body.len() {
            return Err(Error::invalid_frame(
                "manifest contains trailing unparsed bytes before CRC trailer",
            ));
        }

        let manifest = Self {
            manifest_version,
            app_id,
            default_framing,
            default_schema_generation,
            default_schema_id,
            segments,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// Atomically commits this manifest to `dir.join("MANIFEST")`.
    ///
    /// Platform durability mechanics:
    /// - **Unix (Linux, macOS, BSD):** Encodes and validates in memory, writes
    ///   sibling `MANIFEST.tmp`, calls `File::sync_all()` (`F_FULLFSYNC` on
    ///   Apple, `fsync` on Linux/BSD), closes the handle, performs an atomic
    ///   POSIX `rename` over `MANIFEST`, and calls [`sync_dir`]
    ///   (`File::open(dir)?.sync_all()`).
    /// - **Windows (NTFS):** Encodes and validates in memory, writes
    ///   `MANIFEST.tmp`, calls `File::sync_all()` (`FlushFileBuffers`), closes
    ///   the handle (required before Windows rename), and calls `std::fs::rename`
    ///   (`SetFileInformationByHandle` / `FileRenameInfoEx` with
    ///   `POSIX_SEMANTICS`). Directory-handle or write-through rename flushing
    ///   requires Win32 FFI outside `#![forbid(unsafe_code)]`; [`sync_dir`] is
    ///   therefore a no-op on Windows.
    pub fn write_to_dir(&self, dir: &Path) -> Result<()> {
        let bytes = self.encode()?;
        let tmp_path = dir.join(MANIFEST_TEMP_FILE_NAME);
        {
            let mut tmp_file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp_path)?;
            tmp_file.write_all(&bytes)?;
            tmp_file.sync_all()?;
        }
        std::fs::rename(&tmp_path, dir.join(MANIFEST_FILE_NAME))?;
        sync_dir(dir)
    }

    /// Reads, CRC-verifies, and validates the committed manifest at `dir.join("MANIFEST")`.
    pub fn read_from_dir(dir: &Path) -> Result<Self> {
        let mut file = File::open(dir.join(MANIFEST_FILE_NAME))?;
        let file_len = file.metadata()?.len();
        if file_len > MAX_MANIFEST_BYTES as u64 {
            return Err(Error::invalid_frame_with(
                "manifest file exceeds MAX_MANIFEST_BYTES",
                usize::try_from(file_len).ok(),
                None,
                Some(MAX_MANIFEST_BYTES),
            ));
        }
        let mut bytes = Vec::with_capacity(usize::try_from(file_len).unwrap_or(0));
        file.read_to_end(&mut bytes)?;
        Self::decode(&bytes)
    }

    /// Cleans up any leftover `MANIFEST.tmp` in `dir` and reads the committed `MANIFEST`.
    pub fn recover_dir(dir: &Path) -> Result<Self> {
        match std::fs::remove_file(dir.join(MANIFEST_TEMP_FILE_NAME)) {
            Ok(()) => sync_dir(dir)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Self::read_from_dir(dir)
    }
}

fn write_str_u16(out: &mut Vec<u8>, s: &str) -> Result<()> {
    let len = u16::try_from(s.len())
        .map_err(|_| Error::invalid_frame("manifest string exceeds u16::MAX bytes"))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn write_framing_profile(out: &mut Vec<u8>, profile: FramingProfile) {
    out.extend_from_slice(&profile.framing_generation.to_le_bytes());
    out.push(profile.checksum_algo.id());
    out.push(profile.checksum_width);
}

#[inline]
fn read_slice<'a>(src: &'a [u8], cursor: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| Error::invalid_frame("manifest field length overflow"))?;
    let slice = src
        .get(*cursor..end)
        .ok_or_else(|| Error::invalid_frame("manifest field extends past manifest body"))?;
    *cursor = end;
    Ok(slice)
}

#[inline]
fn read_le<const N: usize>(src: &[u8], cursor: &mut usize) -> Result<[u8; N]> {
    Ok(read_slice(src, cursor, N)?.try_into().unwrap())
}

#[inline]
fn read_u8(src: &[u8], cursor: &mut usize) -> Result<u8> {
    Ok(read_le::<1>(src, cursor)?[0])
}

#[inline]
fn read_u16(src: &[u8], cursor: &mut usize) -> Result<u16> {
    Ok(u16::from_le_bytes(read_le(src, cursor)?))
}

#[inline]
fn read_u32(src: &[u8], cursor: &mut usize) -> Result<u32> {
    Ok(u32::from_le_bytes(read_le(src, cursor)?))
}

#[inline]
fn read_u64(src: &[u8], cursor: &mut usize) -> Result<u64> {
    Ok(u64::from_le_bytes(read_le(src, cursor)?))
}

#[inline]
fn read_str_u16(src: &[u8], cursor: &mut usize) -> Result<String> {
    let len = read_u16(src, cursor)? as usize;
    let raw = read_slice(src, cursor, len)?;
    std::str::from_utf8(raw)
        .map(str::to_owned)
        .map_err(|_| Error::invalid_frame("manifest string is not valid UTF-8"))
}

#[inline]
fn read_framing_profile(src: &[u8], cursor: &mut usize) -> Result<FramingProfile> {
    let framing_generation = read_u16(src, cursor)?;
    let checksum_algo = ChecksumAlgoId::from_id(read_u8(src, cursor)?)?;
    let checksum_width = read_u8(src, cursor)?;
    let profile = FramingProfile::new(framing_generation, checksum_algo, checksum_width);
    profile.validate()?;
    Ok(profile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;
    use crate::framing::{DeframerExt, FramerExt};
    use crate::validation::TableRootValidator;

    fn plain_profile() -> FramingProfile {
        DefaultFramer.framing_profile()
    }

    fn crc32_profile() -> FramingProfile {
        FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::Crc32, 4)
    }

    #[test]
    fn internal_crc32_matches_known_answer_vector_and_scalar_multi_chunk() {
        assert_eq!(crc32_iso_hdlc_update(0, b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_iso_hdlc_scalar(0, b"123456789"), 0xCBF4_3926);

        let part1 = crc32_iso_hdlc_update(0, b"1234");
        assert_eq!(crc32_iso_hdlc_update(part1, b"56789"), 0xCBF4_3926);

        // Multi-chunk equivalence across empty, odd prime, and SIMD-sized slices.
        let mut payload = Vec::with_capacity(9000);
        for i in 0..9000u32 {
            payload.push((i.wrapping_mul(31).wrapping_add(17) & 0xFF) as u8);
        }
        let chunk_sizes = [0usize, 1, 3, 7, 64, 509, 4096, 4320];
        let mut crc_dispatch = 0u32;
        let mut crc_scalar = 0u32;
        let mut offset = 0usize;
        for &len in &chunk_sizes {
            let slice = &payload[offset..offset + len];
            crc_dispatch = crc32_iso_hdlc_update(crc_dispatch, slice);
            crc_scalar = crc32_iso_hdlc_scalar(crc_scalar, slice);
            assert_eq!(crc_dispatch, crc_scalar);
            offset += len;
        }
        assert_eq!(offset, payload.len());
        assert_eq!(crc_dispatch, crc32_iso_hdlc_scalar(0, &payload));

        #[cfg(feature = "crc32")]
        {
            use crate::checksum::Crc32;
            assert_eq!(u64::from(crc_dispatch), Crc32::new().calculate(&payload));
        }
    }

    #[test]
    fn manifest_round_trip_truncation_bitflip_and_trailing_bytes() {
        let mut manifest = Manifest::new("palim-journal", crc32_profile(), 1);
        manifest.default_schema_id = "palim.scrollback.v1".to_owned();

        let seg0 = manifest.add_active_segment(0, "00000000.seg").unwrap();
        seg0.sequence_range = Some(SequenceRange::new(0, 255).unwrap());
        seg0.frame_count = Some(1);
        seg0.metadata = b"chunk-0".to_vec();
        manifest.seal_segment(0, 4096, Some(0xDEAD_BEEF)).unwrap();

        let seg1 = manifest.add_active_segment(1, "00000001.seg").unwrap();
        seg1.frame_count = Some(4);
        manifest.seal_segment(1, 8192, None).unwrap();

        let seg2 = manifest.add_active_segment(2, "00000002.seg").unwrap();
        seg2.sequence_range = Some(SequenceRange::new(256, 511).unwrap());

        let encoded = manifest.encode().unwrap();
        let decoded = Manifest::decode(&encoded).unwrap();
        assert_eq!(decoded, manifest);
        assert_eq!(encoded, decoded.encode().unwrap());

        for cut in 0..encoded.len() {
            assert!(matches!(
                Manifest::decode(&encoded[..cut]).unwrap_err().kind(),
                ErrorKind::UnexpectedEof
            ));
        }

        for offset in 0..encoded.len() {
            let mut corrupted = encoded.clone();
            corrupted[offset] ^= 0x01;
            assert!(matches!(
                Manifest::decode(&corrupted).unwrap_err().kind(),
                ErrorKind::ChecksumMismatch { .. }
            ));
        }

        // Trailing bytes after a valid manifest must surface as InvalidFrame,
        // not ChecksumMismatch.
        let mut with_trailing = encoded.clone();
        with_trailing.push(0xAA);
        assert!(matches!(
            Manifest::decode(&with_trailing).unwrap_err().kind(),
            ErrorKind::InvalidFrame { .. }
        ));
    }

    #[test]
    fn segment_state_wire_tags_and_reserved_entry_flags() {
        fn stamp_manifest(mut raw: Vec<u8>) -> Vec<u8> {
            raw.truncate(raw.len() - 4); // drop old body_crc
            let total_len = (raw.len() + 4) as u32;
            raw[4..8].copy_from_slice(&total_len.to_le_bytes());
            let hdr_crc = compute_manifest_crc32(&raw[0..8]);
            raw[8..12].copy_from_slice(&hdr_crc.to_le_bytes());
            let body_crc = compute_manifest_crc32(&raw);
            raw.extend_from_slice(&body_crc.to_le_bytes());
            raw
        }

        // 0 = Active (no byte_len or content_hash)
        let mut active = Manifest::new("app", plain_profile(), 1);
        active.add_active_segment(0, "00000000.seg").unwrap();
        let active_raw = active.encode().unwrap();
        let active_flags_idx = active_raw.len() - 4 - 4 - 1;
        let active_state_idx = active_flags_idx - 1;
        assert_eq!(active_raw[active_state_idx], SEGMENT_STATE_ACTIVE);
        assert_eq!(active_raw[active_flags_idx], 0);

        // 1 = Sealed (byte_len only, +8 bytes vs. Active)
        let mut sealed_len = active.clone();
        sealed_len.seal_segment(0, 4096, None).unwrap();
        let sealed_len_raw = sealed_len.encode().unwrap();
        assert_eq!(sealed_len_raw.len(), active_raw.len() + 8);
        assert_eq!(
            sealed_len_raw[active_state_idx],
            SEGMENT_STATE_SEALED_LEN_ONLY
        );
        assert_eq!(Manifest::decode(&sealed_len_raw).unwrap(), sealed_len);

        // 2 = Sealed (byte_len + content_hash, +16 bytes vs. Active)
        let mut sealed_hash = active.clone();
        sealed_hash
            .seal_segment(0, 4096, Some(0xCBF4_3926))
            .unwrap();
        let sealed_hash_raw = sealed_hash.encode().unwrap();
        assert_eq!(sealed_hash_raw.len(), active_raw.len() + 16);
        assert_eq!(
            sealed_hash_raw[active_state_idx],
            SEGMENT_STATE_SEALED_WITH_HASH
        );
        assert_eq!(Manifest::decode(&sealed_hash_raw).unwrap(), sealed_hash);

        // Unknown state tag (3) is rejected.
        let mut bad_state = active_raw.clone();
        bad_state[active_state_idx] = 3;
        assert!(matches!(
            Manifest::decode(&stamp_manifest(bad_state))
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidFrame { .. }
        ));

        // Reserved entry_flags bits 2..7 (MBZ) are rejected across all states.
        for bit in 2..8u8 {
            let mut bad_flags = active_raw.clone();
            bad_flags[active_flags_idx] = 1 << bit;
            assert!(matches!(
                Manifest::decode(&stamp_manifest(bad_flags))
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidFrame { .. }
            ));
        }
    }

    #[test]
    fn digest_writer_guards_overreport_overflow_and_partial_write_all() {
        struct OverreportingWriter {
            extra: usize,
        }
        impl Write for OverreportingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Ok(buf.len() + self.extra)
            }
            fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> std::io::Result<usize> {
                let total: usize = bufs.iter().map(|b| b.len()).sum();
                Ok(total + self.extra)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut bad_w = DigestWriter::new(OverreportingWriter { extra: 1 });
        assert_eq!(
            bad_w.write(b"abc").unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(bad_w.byte_len(), 0);
        assert_eq!(
            bad_w
                .write_vectored(&[IoSlice::new(b"ab"), IoSlice::new(b"cd")])
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(bad_w.byte_len(), 0);

        // Partial `write_all` before an error hashes exact accepted bytes because
        // `Write::write_all` is intentionally not overridden.
        struct PartialThenFail {
            steps: Vec<usize>,
            idx: usize,
        }
        impl Write for PartialThenFail {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if self.idx >= self.steps.len() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "boom after prefix",
                    ));
                }
                let take = self.steps[self.idx].min(buf.len());
                self.idx += 1;
                Ok(take)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut partial_dw = DigestWriter::new(PartialThenFail {
            steps: vec![4, 3],
            idx: 0,
        });
        assert_eq!(
            partial_dw.write_all(b"123456789").unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        assert_eq!(partial_dw.byte_len(), 7);
        assert_eq!(partial_dw.content_hash(), compute_slice_digest(b"1234567"));

        // `u64::MAX` byte-count cap and overflow rejection matching CountingWriter.
        let near_max = SegmentDigest::from_parts(u64::MAX - 2, 0);
        let mut capped = DigestWriter::with_digest(Vec::<u8>::new(), near_max);
        let n = capped
            .write_vectored(&[IoSlice::new(b"abcd"), IoSlice::new(b"ef")])
            .unwrap();
        assert_eq!(n, 2);
        assert_eq!(capped.byte_len(), u64::MAX);
        assert_eq!(capped.get_ref().as_slice(), b"ab");
        assert_eq!(
            capped.write(b"z").unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(
            capped
                .write_vectored(&[IoSlice::new(b"z")])
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(capped.write(b"").unwrap(), 0);
        assert_eq!(capped.write_vectored(&[IoSlice::new(b"")]).unwrap(), 0);
    }

    #[test]
    fn segment_digest_from_parts_and_crc32_resume_continuously() {
        const PREFIX: &[u8] = b"active-segment-prefix-before-reopen|";
        const SUFFIX: &[u8] = b"appended-tail-after-reopen";

        let mut initial = DigestWriter::new(Vec::<u8>::new());
        initial.write_all(PREFIX).unwrap();
        let (mut bytes, saved_digest) = initial.into_parts();
        assert_eq!(saved_digest.byte_len(), PREFIX.len() as u64);
        assert_eq!(saved_digest.crc32() as u64, saved_digest.content_hash());

        let reconstructed =
            SegmentDigest::from_parts(saved_digest.byte_len(), saved_digest.crc32());
        assert_eq!(reconstructed, saved_digest);

        let mut resumed = DigestWriter::with_digest(&mut bytes, reconstructed);
        resumed.write_all(SUFFIX).unwrap();
        let final_digest = resumed.digest();

        let mut full = Vec::with_capacity(PREFIX.len() + SUFFIX.len());
        full.extend_from_slice(PREFIX);
        full.extend_from_slice(SUFFIX);
        assert_eq!(final_digest.byte_len(), full.len() as u64);
        assert_eq!(final_digest.content_hash(), compute_slice_digest(&full));
        assert_eq!(final_digest.crc32() as u64, compute_slice_digest(&full));
    }

    #[test]
    fn validation_rejects_bad_versions_widths_schemas_and_filenames() {
        let mut bad_ver = Manifest::new("app", plain_profile(), 1);
        bad_ver.manifest_version = 99;
        let bad_framing = Manifest::new("app", FramingProfile::new(3, ChecksumAlgoId::None, 0), 1);
        let bad_width = Manifest::new(
            "app",
            FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::Crc32, 8),
            1,
        );
        for m in [&bad_ver, &bad_framing, &bad_width] {
            let bytes = m.encode_unvalidated().unwrap();
            assert!(matches!(
                Manifest::decode(&bytes).unwrap_err().kind(),
                ErrorKind::InvalidFrame { .. }
            ));
        }

        assert!(ChecksumAlgoId::from_id(4).is_err());
        assert!(ChecksumAlgoId::from_id(127).is_err());
        assert!(
            FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::Custom(128), 4)
                .validate()
                .is_ok()
        );
        assert!(Manifest::new("app", plain_profile(), 0).validate().is_err());

        for invalid_name in [
            "",
            ".",
            "..",
            "../00000000.seg",
            "sub/00000000.seg",
            "sub\\00000000.seg",
            "/abs.seg",
            "C:drive.seg",
            "MANIFEST",
            "manifest",
            "Manifest",
            "MANIFEST.tmp",
            "manifest.tmp",
            "Manifest.TMP",
            "bad\0.seg",
        ] {
            assert!(validate_segment_file_name(invalid_name).is_err());
        }

        let mut dup = Manifest::new("app", plain_profile(), 1);
        dup.add_active_segment(0, "00000000.seg").unwrap();
        assert!(dup.add_active_segment(0, "00000001.seg").is_err());
        assert!(dup.add_active_segment(1, "00000000.seg").is_err());
        assert!(dup.add_active_segment(1, "00000000.SEG").is_err());

        dup.segments.push(SegmentEntry::new_active(
            1,
            "00000000.SEG",
            plain_profile(),
            1,
        ));
        assert!(dup.validate().is_err());
    }

    #[test]
    fn has_framing_profile_delegates_through_adapters_and_borrows() {
        fn profile_by_val<S: HasFramingProfile>(strategy: S) -> FramingProfile {
            strategy.framing_profile()
        }

        let plain_framer = DefaultFramer
            .bounded(1024)
            .with_validator(
                crate::validation::CompositeValidator::new().add(TableRootValidator::new()),
            )
            .observed(|_| {});
        let plain_deframer = DefaultDeframer::new()
            .with_max_frame_len(1024)
            .with_validator(
                crate::validation::CompositeValidator::new().add(TableRootValidator::new()),
            )
            .observed(|_| {});
        assert_eq!(profile_by_val(&plain_framer), plain_profile());
        assert_eq!(profile_by_val(plain_framer), plain_profile());
        assert_eq!(profile_by_val(&plain_deframer), plain_profile());
        assert_eq!(profile_by_val(plain_deframer), plain_profile());

        #[cfg(feature = "crc32")]
        {
            use crate::checksum::Crc32;
            let crc_framer = ChecksumFramer::new(Crc32::new())
                .bounded(4096)
                .with_validator(TableRootValidator::new());
            let crc_deframer = ChecksumDeframer::new(Crc32::new())
                .with_max_frame_len(4096)
                .with_validator(TableRootValidator::new());
            assert_eq!(crc_framer.framing_profile(), crc32_profile());
            assert_eq!(crc_deframer.framing_profile(), crc32_profile());
            assert!(plain_profile().verify_strategy(&crc_deframer).is_err());
        }
    }
}
