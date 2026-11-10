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
//! Scope, lifecycle, and recovery boundary:
//! - [`Manifest::seal_segment_file`] computes a segment's final `byte_len` and
//!   whole-file CRC-32/ISO-HDLC `content_hash` and transitions it from
//!   [`SegmentState::Active`] to [`SegmentState::Sealed`];
//!   [`Manifest::remove_segment`] retires old segments (for example during
//!   storage-budget enforcement).
//! - [`Manifest::write_to_dir`] and [`Manifest::update_in_dir`] persist updates
//!   crash-safely via sibling `MANIFEST.tmp` → `File::sync_all()` → atomic
//!   `rename` → [`sync_dir`] (which calls `File::open(dir)?.sync_all()` on Unix
//!   and is a documented best-effort no-op on non-Unix after file-level
//!   `sync_all` + `rename`).
//! - [`SegmentEntry::recover_segment_file`] verifies the entry's strategy and
//!   schema generation before opening the segment file. Only an
//!   [`SegmentState::Active`] segment runs [`recover_file`] and may truncate a
//!   [`RecoveryEnd::TornTail`] (calling `File::sync_all()` before returning). A
//!   [`SegmentState::Sealed`] segment is immutable: its on-disk `byte_len`,
//!   `content_hash`, `CleanEof`, and optional `frame_count` are verified in a
//!   single streaming read pass, and a torn or mismatched file is rejected
//!   without ever truncating.

use crate::checksum::Checksum;
use crate::error::{Error, ErrorKind, Result};
use crate::framing::{
    BoundedFramer, ChecksumDeframer, ChecksumFramer, DefaultDeframer, DefaultFramer, Deframer,
    Framer, ObserverDeframer, ObserverFramer, ValidatingDeframer, ValidatingFramer,
};
use crate::recover::{recover, recover_file, RecoveryEnd, RecoveryReport};
use crate::validation::Validator;
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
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

/// Minimum encoded v1 manifest size: 12B header + 3B `app_id` + 4B framing +
/// 4B `schema_gen` + 2B `schema_id` + 4B `seg_count` + 4B body CRC.
const MIN_MANIFEST_BYTES: usize = 33;

const ENTRY_FLAG_HAS_SEQ_RANGE: u8 = 1 << 0;
const ENTRY_FLAG_HAS_FRAME_COUNT: u8 = 1 << 1;
const ENTRY_KNOWN_FLAGS_MASK: u8 = ENTRY_FLAG_HAS_SEQ_RANGE | ENTRY_FLAG_HAS_FRAME_COUNT;

// Unconditional compile-time CRC-32/ISO-HDLC lookup table (`0xEDB8_8320`,
// KAT `"123456789"` -> `0xCBF4_3926`) so manifest and sealed-segment digests
// remain available in `--no-default-features` builds without `crc32fast`.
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

#[inline]
pub(crate) fn crc32_iso_hdlc_update(mut crc: u32, bytes: &[u8]) -> u32 {
    crc = !crc;
    for &byte in bytes {
        crc = (crc >> 8) ^ CRC32_ISO_HDLC_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize];
    }
    !crc
}

#[inline]
fn compute_manifest_crc32(body: &[u8]) -> u32 {
    crc32_iso_hdlc_update(crc32_iso_hdlc_update(0, MANIFEST_CRC_DOMAIN), body)
}

/// Computes the whole-slice CRC-32/ISO-HDLC integrity digest used for sealed segments.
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
        let mut buf = [0u8; 64 * 1024];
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

/// Streams `path` through a stack buffer and returns `(byte_len, content_hash)`.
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

/// Synchronizes directory entries on Unix (`File::open(dir)?.sync_all()`) so
/// file creation, deletion, and rename within `dir` survive power loss.
///
/// On non-Unix platforms (including Windows, where directory handles cannot be
/// opened via `File::open` for `FlushFileBuffers`), this is a no-op after
/// file-level `File::sync_all()` and `std::fs::rename`.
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

/// Per-frame checksum algorithm identifier recorded in a [`Manifest`].
///
/// Canonical identifier table (`docs/WIRE_FORMAT_SPEC.md` §5):
/// - `0` = [`ChecksumAlgoId::None`] (`checksum_width = 0`)
/// - `1` = [`ChecksumAlgoId::XxHash64`] (`checksum_width = 8`)
/// - `2` = [`ChecksumAlgoId::Crc32`] (`checksum_width = 4`)
/// - `3` = [`ChecksumAlgoId::Crc16`] (`checksum_width = 2`)
/// - `4..=127` = reserved (rejected on decode and validation)
/// - `128..=255` = [`ChecksumAlgoId::Custom`] (application-private, `checksum_width <= 8`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChecksumAlgoId {
    /// No per-frame checksum (`width = 0`).
    None,
    /// XXH3-64 (`width = 8`).
    XxHash64,
    /// CRC-32/ISO-HDLC (`width = 4`).
    Crc32,
    /// CRC-16/XMODEM (`width = 2`).
    Crc16,
    /// Application-private algorithm identifier (`128..=255`).
    Custom(u8),
}

impl ChecksumAlgoId {
    /// Numeric wire/manifest identifier for this algorithm.
    #[inline]
    #[must_use]
    pub const fn id(self) -> u8 {
        match self {
            Self::None => 0,
            Self::XxHash64 => 1,
            Self::Crc32 => 2,
            Self::Crc16 => 3,
            Self::Custom(id) => id,
        }
    }

    /// Parses a numeric algorithm identifier, rejecting reserved IDs (`4..=127`).
    pub fn from_id(id: u8) -> Result<Self> {
        match id {
            0 => Ok(Self::None),
            1 => Ok(Self::XxHash64),
            2 => Ok(Self::Crc32),
            3 => Ok(Self::Crc16),
            128..=255 => Ok(Self::Custom(id)),
            4..=127 => Err(Error::invalid_frame(
                "reserved checksum algorithm id in manifest (4..=127)",
            )),
        }
    }

    /// Normative on-wire byte width for built-in algorithms, or `None` for `Custom`.
    #[inline]
    #[must_use]
    pub const fn expected_width(self) -> Option<u8> {
        match self {
            Self::None => Some(0),
            Self::XxHash64 => Some(8),
            Self::Crc32 => Some(4),
            Self::Crc16 => Some(2),
            Self::Custom(_) => None,
        }
    }

    /// Validates that `checksum_width <= 8` and matches the algorithm's normative width.
    pub fn validate_width(self, checksum_width: u8) -> Result<()> {
        if checksum_width > 8 {
            return Err(Error::invalid_frame(
                "manifest checksum_width exceeds 8-byte maximum",
            ));
        }
        if matches!(self, Self::Custom(id) if id < 128) {
            return Err(Error::invalid_frame(
                "custom checksum algorithm id must be in 128..=255",
            ));
        }
        if self.expected_width().is_some_and(|w| checksum_width != w) {
            return Err(Error::invalid_frame(
                "manifest checksum_width does not match built-in checksum algorithm",
            ));
        }
        Ok(())
    }
}

/// Wire framing profile recorded in a [`Manifest`] or [`SegmentEntry`].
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

    /// Profile for plain framing without checksums (`DefaultFramer` / `DefaultDeframer`).
    #[inline]
    #[must_use]
    pub const fn plain() -> Self {
        Self::new(FRAMING_GENERATION_V2, ChecksumAlgoId::None, 0)
    }

    /// Profile for XXH3-64 checksummed framing (`checksum_width = 8`).
    #[inline]
    #[must_use]
    pub const fn xxhash64() -> Self {
        Self::new(FRAMING_GENERATION_V2, ChecksumAlgoId::XxHash64, 8)
    }

    /// Profile for CRC-32/ISO-HDLC checksummed framing (`checksum_width = 4`).
    #[inline]
    #[must_use]
    pub const fn crc32() -> Self {
        Self::new(FRAMING_GENERATION_V2, ChecksumAlgoId::Crc32, 4)
    }

    /// Profile for CRC-16/XMODEM checksummed framing (`checksum_width = 2`).
    #[inline]
    #[must_use]
    pub const fn crc16() -> Self {
        Self::new(FRAMING_GENERATION_V2, ChecksumAlgoId::Crc16, 2)
    }

    /// Constructs and validates an application-private profile (`algo_id` in `128..=255`).
    pub fn custom(algo_id: u8, checksum_width: u8) -> Result<Self> {
        let profile = Self::new(
            FRAMING_GENERATION_V2,
            ChecksumAlgoId::Custom(algo_id),
            checksum_width,
        );
        profile.validate()?;
        Ok(profile)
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
        FramingProfile::plain()
    }
}

impl HasFramingProfile for DefaultDeframer {
    fn framing_profile(&self) -> FramingProfile {
        FramingProfile::plain()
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
    /// Immutable; recovery verifies `byte_len` and `content_hash` and never truncates.
    Sealed {
        /// Final on-disk byte length of the sealed segment file.
        byte_len: u64,
        /// Whole-file integrity digest ([`compute_file_digest`] / [`compute_slice_digest`]).
        content_hash: u64,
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
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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

    /// Canonical 8-digit segment file name (`"{segment_id:08}.seg"`).
    #[must_use]
    pub fn default_file_name(segment_id: u64) -> String {
        format!("{segment_id:08}.seg")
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

    /// For a [`SegmentState::Sealed`] entry, verifies the file in `dir` against `byte_len` and `content_hash`.
    pub fn verify_sealed_file(&self, dir: &Path) -> Result<()> {
        self.validate()?;
        if let SegmentState::Sealed {
            byte_len,
            content_hash,
        } = self.state
        {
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
            verify_sealed_digest(byte_len, content_hash, actual_len, actual_hash)?;
        }
        Ok(())
    }

    /// Validates strategy and schema generation *before* opening the segment file, then:
    /// - for [`SegmentState::Sealed`], verifies `byte_len`, `content_hash`, `CleanEof`, and `frame_count` in a single streaming read pass without ever truncating;
    /// - for [`SegmentState::Active`], runs [`recover_file`] and truncates + `sync_all()` on [`RecoveryEnd::TornTail`].
    pub fn recover_segment_file<D: Deframer + HasFramingProfile>(
        &self,
        dir: &Path,
        deframer: D,
        expected_schema_generation: u32,
    ) -> Result<RecoveryReport> {
        // Verify framing and schema generation before touching the file so a
        // misconfigured caller cannot mistake a valid foreign stream for a
        // torn tail and truncate it.
        self.verify_strategy(&deframer, expected_schema_generation)?;
        let path = self.file_path(dir);
        match self.state {
            SegmentState::Sealed {
                byte_len,
                content_hash,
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
                let mut reader = BufReader::with_capacity(64 * 1024, Crc32Reader::new(file));
                let recover_res = match recover(&mut reader, deframer) {
                    Err(e) if matches!(e.kind(), ErrorKind::Io(_)) => return Err(e),
                    other => other,
                };
                let (actual_len, actual_hash) = reader.into_inner().finish_to_eof()?;
                verify_sealed_digest(byte_len, content_hash, actual_len, actual_hash)?;
                let report = recover_res?;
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
                Ok(report)
            }
            SegmentState::Active => {
                let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
                let report = recover_file(&mut file, deframer)?;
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

    /// Sets the default application schema identifier inherited by newly added active segments.
    #[must_use]
    pub fn with_default_schema_id(mut self, schema_id: impl Into<String>) -> Self {
        self.default_schema_id = schema_id.into();
        self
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
        if self
            .segments
            .iter()
            .any(|e| e.file_name.eq_ignore_ascii_case(&entry.file_name))
        {
            return Err(Error::invalid_frame(
                "duplicate segment file_name in manifest",
            ));
        }
        self.segments.push(entry);
        Ok(self.segments.last_mut().expect("just pushed"))
    }

    /// Registers an [`SegmentState::Active`] segment inheriting this manifest's defaults.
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

    /// Registers an [`SegmentState::Active`] segment using `"{segment_id:08}.seg"`.
    pub fn add_active_segment_default_name(
        &mut self,
        segment_id: u64,
    ) -> Result<&mut SegmentEntry> {
        self.add_active_segment(segment_id, SegmentEntry::default_file_name(segment_id))
    }

    /// Validates `segment_id`'s entry, computes `(byte_len, content_hash)` from its file in `dir`, and seals it.
    ///
    /// Returns [`ErrorKind::InvalidFrame`] if `segment_id` is not present or is already [`SegmentState::Sealed`].
    pub fn seal_segment_file(&mut self, dir: &Path, segment_id: u64) -> Result<&mut SegmentEntry> {
        let entry = self
            .segment_mut(segment_id)
            .ok_or_else(|| Error::invalid_frame("segment_id not found in manifest"))?;
        if !matches!(entry.state, SegmentState::Active) {
            return Err(Error::invalid_frame("manifest: segment is already sealed"));
        }
        entry.validate()?;
        let (byte_len, content_hash) = compute_file_digest(&entry.file_path(dir))?;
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

    /// Removes and returns the segment entry with `segment_id`, if present.
    pub fn remove_segment(&mut self, segment_id: u64) -> Option<SegmentEntry> {
        let idx = self
            .segments
            .iter()
            .position(|e| e.segment_id == segment_id)?;
        Some(self.segments.remove(idx))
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
    /// verified with [`SegmentEntry::verify_strategy`] or [`SegmentEntry::recover_segment_file`]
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
    /// with per-segment [`SegmentEntry::verify_strategy`] or [`SegmentEntry::recover_segment_file`].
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
                SegmentState::Active => out.push(0),
                SegmentState::Sealed {
                    byte_len,
                    content_hash,
                } => {
                    out.push(1);
                    out.extend_from_slice(&byte_len.to_le_bytes());
                    out.extend_from_slice(&content_hash.to_le_bytes());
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
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(Error::invalid_frame_with(
                "manifest exceeds MAX_MANIFEST_BYTES",
                Some(bytes.len()),
                None,
                Some(MAX_MANIFEST_BYTES),
            ));
        }

        // Verify the trailing domain-separated CRC-32 before trusting interior counts.
        let body = &bytes[..bytes.len() - 4];
        let expected_crc = u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap());
        let actual_crc = compute_manifest_crc32(body);
        if actual_crc != expected_crc {
            return Err(Error::checksum_mismatch(
                u64::from(expected_crc),
                u64::from(actual_crc),
            ));
        }

        if declared_total_len != bytes.len() {
            return Err(Error::invalid_frame(
                "manifest declared total_byte_len does not match slice length",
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

        // Each segment record occupies at least 21 bytes on the wire; bound the
        // pre-allocation so a forged CRC-valid manifest cannot pre-allocate gigabytes.
        if segment_count > body.len().saturating_sub(cursor) / 21 {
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
                0 => SegmentState::Active,
                1 => SegmentState::Sealed {
                    byte_len: read_u64(body, &mut cursor)?,
                    content_hash: read_u64(body, &mut cursor)?,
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

    /// Durably writes this manifest to `dir.join("MANIFEST")` via sibling `MANIFEST.tmp`,
    /// `File::sync_all()`, atomic `std::fs::rename`, and parent directory `sync_dir`.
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

    /// Atomically reads, mutates, validates, and durably writes `dir.join("MANIFEST")`.
    pub fn update_in_dir<F>(dir: &Path, mutate: F) -> Result<Self>
    where
        F: FnOnce(&mut Self) -> Result<()>,
    {
        let mut manifest = Self::read_from_dir(dir)?;
        mutate(&mut manifest)?;
        manifest.write_to_dir(dir)?;
        Ok(manifest)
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

    #[test]
    fn internal_crc32_matches_known_answer_vector() {
        assert_eq!(crc32_iso_hdlc_update(0, b"123456789"), 0xCBF4_3926);
        let part1 = crc32_iso_hdlc_update(0, b"1234");
        assert_eq!(crc32_iso_hdlc_update(part1, b"56789"), 0xCBF4_3926);

        #[cfg(feature = "crc32")]
        {
            use crate::checksum::Crc32;
            let sample = b"flatstream manifest crc32 cross-check payload";
            assert_eq!(
                u64::from(crc32_iso_hdlc_update(0, sample)),
                Crc32::new().calculate(sample)
            );
        }
    }

    #[test]
    fn manifest_round_trip_and_truncation_and_bitflip_sweeps() {
        let mut manifest = Manifest::new("palim-journal", FramingProfile::crc32(), 1)
            .with_default_schema_id("palim.scrollback.v1");
        let seg0 = manifest.add_active_segment_default_name(0).unwrap();
        seg0.sequence_range = Some(SequenceRange::new(0, 255).unwrap());
        seg0.frame_count = Some(1);
        seg0.metadata = b"chunk-0".to_vec();
        seg0.state = SegmentState::Sealed {
            byte_len: 4096,
            content_hash: 0xDEAD_BEEF,
        };
        let seg1 = manifest.add_active_segment_default_name(1).unwrap();
        seg1.sequence_range = Some(SequenceRange::new(256, 511).unwrap());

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
    }

    #[test]
    fn validation_rejects_bad_versions_widths_schemas_and_filenames() {
        let mut bad_ver = Manifest::new("app", FramingProfile::plain(), 1);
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
        assert!(FramingProfile::custom(128, 4).is_ok());
        assert!(Manifest::new("app", FramingProfile::plain(), 0)
            .validate()
            .is_err());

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

        let mut dup = Manifest::new("app", FramingProfile::plain(), 1);
        dup.add_active_segment(0, "00000000.seg").unwrap();
        assert!(dup.add_active_segment(0, "00000001.seg").is_err());
        assert!(dup.add_active_segment(1, "00000000.seg").is_err());
        assert!(dup.add_active_segment(1, "00000000.SEG").is_err());

        dup.segments.push(SegmentEntry::new_active(
            1,
            "00000000.SEG",
            FramingProfile::plain(),
            1,
        ));
        assert!(dup.validate().is_err());
    }

    #[test]
    fn has_framing_profile_delegates_through_adapters() {
        let plain_framer = DefaultFramer
            .bounded(1024)
            .with_validator(TableRootValidator::new())
            .observed(|_| {});
        let plain_deframer = DefaultDeframer::new()
            .with_max_frame_len(1024)
            .with_validator(TableRootValidator::new())
            .observed(|_| {});
        assert_eq!(plain_framer.framing_profile(), FramingProfile::plain());
        assert_eq!(plain_deframer.framing_profile(), FramingProfile::plain());

        #[cfg(feature = "crc32")]
        {
            use crate::checksum::Crc32;
            let crc_framer = ChecksumFramer::new(Crc32::new())
                .bounded(4096)
                .with_validator(TableRootValidator::new());
            let crc_deframer = ChecksumDeframer::new(Crc32::new())
                .with_max_frame_len(4096)
                .with_validator(TableRootValidator::new());
            assert_eq!(crc_framer.framing_profile(), FramingProfile::crc32());
            assert_eq!(crc_deframer.framing_profile(), FramingProfile::crc32());
            assert!(FramingProfile::plain()
                .verify_strategy(&crc_deframer)
                .is_err());
        }
    }
}
