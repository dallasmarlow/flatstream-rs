//! Normative manifest contract and crash-safe durable persistence for headerless stream sets.
//!
//! `flatstream` wire streams carry no in-band stream header, preamble, or magic
//! bytes (`docs/WIRE_FORMAT_SPEC.md`). Persistent journals and segment sets
//! instead store a [`Manifest`] file beside their segment files as the sole
//! source of truth for:
//!
//! - **Framing generation** ([`FRAMING_GENERATION_V2`] = `2` for `[u32 LE len][optional checksum][payload]`);
//! - **Checksum algorithm and on-wire byte width** ([`ChecksumAlgoId`] and `checksum_width`);
//! - **Application schema generation and identifier** (`schema_generation` and `schema_id`);
//! - **Per-segment lifecycle state** ([`SegmentState::Active`] for segments open for appending vs.
//!   [`SegmentState::Sealed`] with pinned final `byte_len` and whole-file `content_hash`, plus
//!   optional [`SequenceRange`], `frame_count`, and opaque application `metadata`).
//!
//! ## Validation Before Deframer Construction
//!
//! Applications must load and validate the manifest *before* constructing a
//! [`StreamReader`](crate::StreamReader), [`SliceReader`](crate::SliceReader),
//! or recovery deframer over any segment file. Reading a checksummed stream
//! with a plain [`DefaultDeframer`] cannot be detected
//! from the wire bytes alone (`docs/WIRE_FORMAT_SPEC.md` §12); validating the
//! manifest via [`Manifest::validate_for`], [`Manifest::verify_strategy`], or
//! [`SegmentEntry::verify_strategy`] turns framing, checksum, or schema drift
//! into an immediate [`ErrorKind::InvalidFrame`](crate::ErrorKind::InvalidFrame)
//! before a single frame byte is read.
//!
//! ## Crash-Safe Durable Update Protocol
//!
//! [`Manifest::write_durable`] and [`Manifest::write_to_dir`] persist the
//! manifest atomically so a process crash or power loss never exposes a
//! half-written manifest:
//!
//! 1. Validate all manifest and segment invariants in memory (`self.validate()?`)
//!    and encode the deterministic binary payload with its domain-separated
//!    CRC-32/ISO-HDLC trailer (`"flatstream.manifest.v1"`).
//! 2. Write the encoded bytes to a sibling temporary file in the same directory
//!    ([`MANIFEST_TEMP_FILE_NAME`], `"MANIFEST.tmp"`).
//! 3. Flush and synchronize the temporary file (`File::sync_all()`).
//! 4. Close the temporary file handle and atomically replace the target
//!    manifest file (`std::fs::rename`, which maps to POSIX `rename(2)` on Unix
//!    and `SetFileInformationByHandle` / `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`
//!    on Windows).
//! 5. Synchronize the parent directory (`sync_dir`, issuing `File::open(dir)?.sync_all()`
//!    on Unix) so the directory entry survives power loss.

use crate::checksum::Checksum;
use crate::error::{Error, Result};
use crate::framing::{
    BoundedFramer, ChecksumDeframer, ChecksumFramer, DefaultDeframer, DefaultFramer, Deframer,
    Framer, ObserverDeframer, ObserverFramer, ValidatingDeframer, ValidatingFramer,
};
use crate::recover::{recover_file, RecoveryEnd, RecoveryReport};
use crate::validation::Validator;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

/// Default file name for a journal directory's committed manifest.
pub const MANIFEST_FILE_NAME: &str = "MANIFEST";

/// Default sibling temporary file name used during atomic manifest updates.
pub const MANIFEST_TEMP_FILE_NAME: &str = "MANIFEST.tmp";

/// Current manifest container format version (`1`).
pub const MANIFEST_VERSION_V1: u16 = 1;

/// Current headerless wire-framing generation (`2`, `docs/WIRE_FORMAT_SPEC.md`).
pub const FRAMING_GENERATION_V2: u16 = 2;

/// Domain separator fed into the manifest's trailing CRC-32/ISO-HDLC calculation
/// before the encoded manifest body bytes. Never stored on disk; binds the CRC
/// specifically to the `flatstream` manifest v1 structure.
pub const MANIFEST_CRC_DOMAIN: &[u8] = b"flatstream.manifest.v1";

/// Defensive upper bound (64 MiB) applied before reading a manifest file into memory.
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;

/// Minimum byte length of a valid encoded v1 manifest:
/// 12B header + 3B min `app_id` + 4B framing + 4B schema_gen + 2B `schema_id` + 4B seg_count + 4B CRC.
const MIN_MANIFEST_BYTES: usize = 33;

const ENTRY_FLAG_HAS_SEQ_RANGE: u8 = 1 << 0;
const ENTRY_FLAG_HAS_FRAME_COUNT: u8 = 1 << 1;
const ENTRY_KNOWN_FLAGS_MASK: u8 = ENTRY_FLAG_HAS_SEQ_RANGE | ENTRY_FLAG_HAS_FRAME_COUNT;

/// Compile-time generated 256-entry lookup table for CRC-32/ISO-HDLC
/// (polynomial `0xEDB8_8320`, KAT `"123456789"` -> `0xCBF4_3926`).
///
/// Kept unconditional and dependency-free so manifest verification and sealed
/// segment digests work identically in `--no-default-features` builds.
const CRC32_ISO_HDLC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Updates a running CRC-32/ISO-HDLC state over `bytes`. Pass `0` as `crc` for
/// the initial chunk.
#[inline]
pub(crate) fn crc32_iso_hdlc_update(mut crc: u32, bytes: &[u8]) -> u32 {
    crc = !crc;
    for &byte in bytes {
        let idx = ((crc ^ u32::from(byte)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_ISO_HDLC_TABLE[idx];
    }
    !crc
}

/// Computes the domain-separated CRC-32/ISO-HDLC over an encoded manifest body.
#[inline]
fn compute_manifest_crc32(body: &[u8]) -> u32 {
    let crc = crc32_iso_hdlc_update(0, MANIFEST_CRC_DOMAIN);
    crc32_iso_hdlc_update(crc, body)
}

/// Computes the whole-slice CRC-32/ISO-HDLC integrity digest used for sealed
/// segments (`SegmentState::Sealed::content_hash`).
#[inline]
#[must_use]
pub fn compute_slice_digest(bytes: &[u8]) -> u64 {
    u64::from(crc32_iso_hdlc_update(0, bytes))
}

/// Streams `path` through a fixed stack buffer and returns `(byte_len, content_hash)`
/// using the unconditional CRC-32/ISO-HDLC digest.
pub fn compute_file_digest(path: &Path) -> Result<(u64, u64)> {
    let mut file = File::open(path)?;
    let mut buf = [0u8; 64 * 1024];
    let mut crc = 0u32;
    let mut total_bytes = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                crc = crc32_iso_hdlc_update(crc, &buf[..n]);
                total_bytes = total_bytes
                    .checked_add(n as u64)
                    .ok_or_else(|| Error::invalid_frame("segment file length overflows u64"))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok((total_bytes, u64::from(crc)))
}

/// Synchronizes a directory's entries so file creations, deletions, and atomic
/// renames within it survive power loss.
///
/// On Unix, opens `dir` as a [`File`] and invokes [`File::sync_all`] (`fsync`
/// on Linux, `fcntl(F_FULLFSYNC)` on macOS). On non-Unix targets where opening
/// a directory handle through `File::open` is unsupported by the OS, this
/// function is a documented no-op returning `Ok(())`.
pub fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let target = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        File::open(target)?.sync_all()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Identifier for the per-frame checksum algorithm recorded in a [`Manifest`].
///
/// Built-in identifiers (`0..=3`) have fixed normative byte widths defined in
/// `docs/WIRE_FORMAT_SPEC.md` §5. Identifiers `4..=127` are reserved for future
/// standard algorithms and rejected during validation. Identifiers `128..=255`
/// are application-private (`Custom(id)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChecksumAlgoId {
    /// No per-frame checksum (`DefaultFramer` / `DefaultDeframer` / `NoChecksum`), width = 0.
    None,
    /// XXH3-64 (`XxHash64`), width = 8.
    XxHash64,
    /// CRC-32/ISO-HDLC (`Crc32`), width = 4.
    Crc32,
    /// CRC-16/XMODEM (`Crc16`), width = 2.
    Crc16,
    /// Application-private algorithm identifier (`128..=255`).
    Custom(u8),
}

impl ChecksumAlgoId {
    /// Returns the numeric wire/manifest identifier for this algorithm.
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

    /// Returns the normative on-wire byte width for built-in algorithms, or
    /// `None` for application-private (`Custom`) algorithms.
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

    /// Validates that `checksum_width` is legal (`<= 8`) and matches the
    /// algorithm's normative width.
    pub fn validate_width(self, checksum_width: u8) -> Result<()> {
        if checksum_width > 8 {
            return Err(Error::invalid_frame_with(
                "manifest checksum_width exceeds 8-byte maximum",
                Some(checksum_width as usize),
                None,
                Some(8),
            ));
        }
        if let Self::Custom(id) = self {
            if id < 128 {
                return Err(Error::invalid_frame(
                    "custom checksum algorithm id must be in 128..=255",
                ));
            }
        }
        if let Some(expected) = self.expected_width() {
            if checksum_width != expected {
                return Err(Error::invalid_frame_with(
                    "manifest checksum_width does not match built-in checksum algorithm",
                    Some(checksum_width as usize),
                    None,
                    Some(expected as usize),
                ));
            }
        }
        Ok(())
    }
}

/// Wire framing profile recorded in a [`Manifest`] or [`SegmentEntry`].
///
/// Captures the framing generation ([`FRAMING_GENERATION_V2`] = `2`), the
/// per-frame checksum algorithm identifier, and the exact on-wire
/// `checksum_width` (`0..=8`).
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

    /// Profile for plain headerless framing without checksums
    /// ([`DefaultFramer`] / [`DefaultDeframer`]).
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

    /// Constructs and validates a profile for an application-private checksum
    /// algorithm (`algo_id` in `128..=255`, `checksum_width` in `0..=8`).
    pub fn custom(algo_id: u8, checksum_width: u8) -> Result<Self> {
        let profile = Self::new(
            FRAMING_GENERATION_V2,
            ChecksumAlgoId::Custom(algo_id),
            checksum_width,
        );
        profile.validate()?;
        Ok(profile)
    }

    /// Derives the [`FramingProfile`] from a concrete framer or deframer strategy.
    #[inline]
    #[must_use]
    pub fn from_strategy<S: HasFramingProfile + ?Sized>(strategy: &S) -> Self {
        strategy.framing_profile()
    }

    /// Total per-frame wire header length in bytes (`4 + checksum_width`).
    #[inline]
    #[must_use]
    pub const fn frame_header_len(&self) -> usize {
        4 + self.checksum_width as usize
    }

    /// Validates that `framing_generation` is supported and `checksum_algo`
    /// agrees with `checksum_width`.
    pub fn validate(&self) -> Result<()> {
        if self.framing_generation != FRAMING_GENERATION_V2 {
            return Err(Error::invalid_frame_with(
                "unsupported framing generation in manifest",
                Some(self.framing_generation as usize),
                None,
                Some(FRAMING_GENERATION_V2 as usize),
            ));
        }
        self.checksum_algo.validate_width(self.checksum_width)
    }

    /// Validates this profile and checks that it matches `expected` exactly.
    pub fn verify_matches(&self, expected: &Self) -> Result<()> {
        self.validate()?;
        expected.validate()?;
        if self.framing_generation != expected.framing_generation {
            return Err(Error::invalid_frame_with(
                "manifest framing generation mismatch",
                Some(self.framing_generation as usize),
                None,
                Some(expected.framing_generation as usize),
            ));
        }
        if self.checksum_algo != expected.checksum_algo
            || self.checksum_width != expected.checksum_width
        {
            return Err(Error::invalid_frame_with(
                "manifest checksum profile mismatch",
                Some(self.checksum_width as usize),
                None,
                Some(expected.checksum_width as usize),
            ));
        }
        Ok(())
    }

    /// Validates this profile and verifies that it matches a concrete framer or
    /// deframer strategy.
    pub fn verify_strategy<S: HasFramingProfile + ?Sized>(&self, strategy: &S) -> Result<()> {
        self.verify_matches(&strategy.framing_profile())
    }
}

/// Trait implemented by framers, deframers, and their adapters so callers can
/// derive or cross-check a [`FramingProfile`] directly against a statically
/// composed strategy before reading or writing frames.
///
/// Policy-only wrappers (`BoundedFramer`, `ValidatingFramer`,
/// `ValidatingDeframer`, `ObserverFramer`, `ObserverDeframer`) delegate to
/// their inner strategy because they do not alter on-wire framing bytes.
pub trait HasFramingProfile {
    /// Returns the wire [`FramingProfile`] produced or expected by this strategy.
    fn framing_profile(&self) -> FramingProfile;
}

impl<T: HasFramingProfile + ?Sized> HasFramingProfile for &T {
    #[inline]
    fn framing_profile(&self) -> FramingProfile {
        (**self).framing_profile()
    }
}

impl HasFramingProfile for DefaultFramer {
    #[inline]
    fn framing_profile(&self) -> FramingProfile {
        FramingProfile::plain()
    }
}

impl HasFramingProfile for DefaultDeframer {
    #[inline]
    fn framing_profile(&self) -> FramingProfile {
        FramingProfile::plain()
    }
}

impl<C: Checksum> HasFramingProfile for ChecksumFramer<C> {
    #[inline]
    fn framing_profile(&self) -> FramingProfile {
        FramingProfile::new(
            FRAMING_GENERATION_V2,
            self.checksum_alg.algo_id(),
            C::SIZE as u8,
        )
    }
}

impl<C: Checksum> HasFramingProfile for ChecksumDeframer<C> {
    #[inline]
    fn framing_profile(&self) -> FramingProfile {
        FramingProfile::new(
            FRAMING_GENERATION_V2,
            self.checksum_alg.algo_id(),
            C::SIZE as u8,
        )
    }
}

impl<F: Framer + HasFramingProfile> HasFramingProfile for BoundedFramer<F> {
    #[inline]
    fn framing_profile(&self) -> FramingProfile {
        self.inner.framing_profile()
    }
}

impl<F: Framer + HasFramingProfile, V: Validator> HasFramingProfile for ValidatingFramer<F, V> {
    #[inline]
    fn framing_profile(&self) -> FramingProfile {
        self.inner.framing_profile()
    }
}

impl<D: HasFramingProfile, V: Validator> HasFramingProfile for ValidatingDeframer<D, V> {
    #[inline]
    fn framing_profile(&self) -> FramingProfile {
        self.inner.framing_profile()
    }
}

impl<F: Framer + HasFramingProfile, C: Fn(&[u8])> HasFramingProfile for ObserverFramer<F, C> {
    #[inline]
    fn framing_profile(&self) -> FramingProfile {
        self.inner.framing_profile()
    }
}

impl<D: HasFramingProfile, C: Fn(&[u8])> HasFramingProfile for ObserverDeframer<D, C> {
    #[inline]
    fn framing_profile(&self) -> FramingProfile {
        self.inner.framing_profile()
    }
}

/// Inclusive sequence-number range `[first_seq, last_seq]` recorded for a segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SequenceRange {
    /// First sequence number present in the segment.
    pub first_seq: u64,
    /// Final sequence number present in the segment (inclusive; must be `>= first_seq`).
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

    /// Returns the number of sequence items in this inclusive range, or `None`
    /// if `last_seq - first_seq + 1` overflows `u64`.
    #[inline]
    #[must_use]
    pub const fn count(&self) -> Option<u64> {
        match self.last_seq.checked_sub(self.first_seq) {
            Some(delta) => delta.checked_add(1),
            None => None,
        }
    }
}

/// Lifecycle state of a segment file tracked in a [`Manifest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SegmentState {
    /// Segment is currently open for appending (or was active at the last write).
    /// Crash recovery ([`recover_file`]) is permitted to truncate a torn tail
    /// (`RecoveryEnd::TornTail`) on an `Active` segment.
    Active,
    /// Segment is sealed and immutable. Crash recovery must never truncate a
    /// `Sealed` segment; its on-disk byte length and whole-file integrity
    /// digest must match `byte_len` and `content_hash`.
    Sealed {
        /// Final on-disk byte length of the sealed segment file.
        byte_len: u64,
        /// Whole-file integrity digest (by default, the CRC-32/ISO-HDLC digest
        /// computed by [`compute_file_digest`] or [`compute_slice_digest`]).
        content_hash: u64,
    },
}

impl SegmentState {
    /// Returns `true` if the segment is [`SegmentState::Active`].
    #[inline]
    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Active)
    }

    /// Returns `true` if the segment is [`SegmentState::Sealed`].
    #[inline]
    #[must_use]
    pub const fn is_sealed(&self) -> bool {
        matches!(self, Self::Sealed { .. })
    }
}

/// Validates that a segment `file_name` is a single safe relative file name
/// within the journal directory (no path separators, traversal components,
/// control characters, NUL bytes, or collisions with the manifest file names).
pub fn validate_segment_file_name(file_name: &str) -> Result<()> {
    if file_name.is_empty() {
        return Err(Error::invalid_frame(
            "manifest segment file_name must not be empty",
        ));
    }
    if file_name.len() > u16::MAX as usize {
        return Err(Error::invalid_frame_with(
            "manifest segment file_name exceeds u16::MAX bytes",
            Some(file_name.len()),
            None,
            Some(u16::MAX as usize),
        ));
    }
    if file_name == "." || file_name == ".." {
        return Err(Error::invalid_frame(
            "manifest segment file_name must not be '.' or '..'",
        ));
    }
    if file_name.eq_ignore_ascii_case(MANIFEST_FILE_NAME)
        || file_name.eq_ignore_ascii_case(MANIFEST_TEMP_FILE_NAME)
    {
        return Err(Error::invalid_frame(
            "manifest segment file_name must not collide with MANIFEST or MANIFEST.tmp",
        ));
    }
    if file_name
        .chars()
        .any(|c| c == '/' || c == '\\' || c == ':' || c == '\0' || c.is_control())
    {
        return Err(Error::invalid_frame(
            "manifest segment file_name contains path separator, drive colon, NUL, or control character",
        ));
    }
    let mut components = Path::new(file_name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(Error::invalid_frame(
            "manifest segment file_name must be a single relative file name component",
        )),
    }
}

fn validate_identifier_str(value: &str, field_name: &'static str, allow_empty: bool) -> Result<()> {
    if !allow_empty && value.is_empty() {
        return Err(Error::invalid_frame(field_name));
    }
    if value.len() > u16::MAX as usize {
        return Err(Error::invalid_frame_with(
            field_name,
            Some(value.len()),
            None,
            Some(u16::MAX as usize),
        ));
    }
    if value.bytes().any(|b| b == 0) {
        return Err(Error::invalid_frame(field_name));
    }
    Ok(())
}

/// Per-file / per-segment entry in a [`Manifest`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SegmentEntry {
    /// Monotonic or application-assigned segment identifier.
    pub segment_id: u64,
    /// Relative file name inside the journal directory (e.g., `"00000000.seg"`).
    pub file_name: String,
    /// Framing profile (`framing_generation`, `checksum_algo`, `checksum_width`) for this segment.
    pub framing: FramingProfile,
    /// Application payload schema generation (`>= 1`).
    pub schema_generation: u32,
    /// Optional application payload schema identifier (e.g., `"palim.scrollback.v1"`).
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

    /// Creates a new [`SegmentState::Sealed`] segment entry with final byte
    /// length and whole-file integrity hash/checksum.
    #[must_use]
    pub fn new_sealed(
        segment_id: u64,
        file_name: impl Into<String>,
        framing: FramingProfile,
        schema_generation: u32,
        byte_len: u64,
        content_hash: u64,
    ) -> Self {
        Self {
            segment_id,
            file_name: file_name.into(),
            framing,
            schema_generation,
            schema_id: String::new(),
            state: SegmentState::Sealed {
                byte_len,
                content_hash,
            },
            sequence_range: None,
            frame_count: None,
            metadata: Vec::new(),
        }
    }

    /// Formats the canonical 8-digit segment file name (`"{segment_id:08}.seg"`).
    #[must_use]
    pub fn default_file_name(segment_id: u64) -> String {
        format!("{segment_id:08}.seg")
    }

    /// Sets the application schema identifier on this segment entry.
    #[must_use]
    pub fn with_schema_id(mut self, schema_id: impl Into<String>) -> Self {
        self.schema_id = schema_id.into();
        self
    }

    /// Sets the inclusive sequence range on this segment entry.
    #[must_use]
    pub fn with_sequence_range(mut self, range: SequenceRange) -> Self {
        self.sequence_range = Some(range);
        self
    }

    /// Sets the frame count on this segment entry.
    #[must_use]
    pub fn with_frame_count(mut self, frame_count: u64) -> Self {
        self.frame_count = Some(frame_count);
        self
    }

    /// Sets opaque application metadata bytes on this segment entry.
    #[must_use]
    pub fn with_metadata(mut self, metadata: impl Into<Vec<u8>>) -> Self {
        self.metadata = metadata.into();
        self
    }

    /// Mutably sets the inclusive sequence range `[first_seq, last_seq]`,
    /// validating `first_seq <= last_seq`.
    pub fn set_sequence_range(&mut self, first_seq: u64, last_seq: u64) -> Result<&mut Self> {
        self.sequence_range = Some(SequenceRange::new(first_seq, last_seq)?);
        Ok(self)
    }

    /// Mutably sets the frame count on this entry.
    pub fn set_frame_count(&mut self, frame_count: u64) -> &mut Self {
        self.frame_count = Some(frame_count);
        self
    }

    /// Mutably sets the opaque application metadata bytes on this entry.
    pub fn set_metadata(&mut self, metadata: impl Into<Vec<u8>>) -> &mut Self {
        self.metadata = metadata.into();
        self
    }

    /// Transitions this entry to [`SegmentState::Sealed`] with the given final
    /// `byte_len` and `content_hash`.
    pub fn seal(&mut self, byte_len: u64, content_hash: u64) -> &mut Self {
        self.state = SegmentState::Sealed {
            byte_len,
            content_hash,
        };
        self
    }

    /// Returns `true` if this segment is [`SegmentState::Active`].
    #[inline]
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.state.is_active()
    }

    /// Returns `true` if this segment is [`SegmentState::Sealed`].
    #[inline]
    #[must_use]
    pub const fn is_sealed(&self) -> bool {
        self.state.is_sealed()
    }

    /// Returns the on-wire per-frame checksum byte width (`0..=8`) declared for
    /// this segment.
    #[inline]
    #[must_use]
    pub const fn checksum_width(&self) -> u8 {
        self.framing.checksum_width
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
        validate_identifier_str(
            &self.schema_id,
            "manifest segment schema_id contains NUL or exceeds u16::MAX bytes",
            true,
        )?;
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

    /// Validates this entry and verifies that its framing profile and
    /// `schema_generation` match the caller's expectations before a reader or
    /// writer is constructed.
    pub fn validate_for(
        &self,
        expected_framing: FramingProfile,
        expected_schema_generation: u32,
    ) -> Result<()> {
        self.validate()?;
        self.framing.verify_matches(&expected_framing)?;
        if self.schema_generation != expected_schema_generation {
            return Err(Error::invalid_frame_with(
                "manifest segment schema_generation mismatch",
                Some(self.schema_generation as usize),
                None,
                Some(expected_schema_generation as usize),
            ));
        }
        Ok(())
    }

    /// Validates this entry and verifies that its framing profile matches a
    /// concrete framer or deframer strategy and `expected_schema_generation`.
    pub fn verify_strategy<S: HasFramingProfile + ?Sized>(
        &self,
        strategy: &S,
        expected_schema_generation: u32,
    ) -> Result<()> {
        self.validate_for(strategy.framing_profile(), expected_schema_generation)
    }

    /// If this entry is [`SegmentState::Sealed`], verifies that `bytes` has the
    /// exact recorded `byte_len` and `content_hash`. Returns `Ok(())` for
    /// [`SegmentState::Active`] entries.
    pub fn verify_sealed_bytes(&self, bytes: &[u8]) -> Result<()> {
        self.validate()?;
        if let SegmentState::Sealed {
            byte_len,
            content_hash,
        } = self.state
        {
            if bytes.len() as u64 != byte_len {
                return Err(Error::invalid_frame_with(
                    "sealed segment byte length does not match manifest",
                    Some(bytes.len()),
                    None,
                    usize::try_from(byte_len).ok(),
                ));
            }
            let calculated = compute_slice_digest(bytes);
            if calculated != content_hash {
                return Err(Error::checksum_mismatch(content_hash, calculated));
            }
        }
        Ok(())
    }

    /// If this entry is [`SegmentState::Sealed`], verifies that the segment
    /// file on disk inside `dir` has the exact recorded `byte_len` and
    /// `content_hash`. Returns `Ok(())` for [`SegmentState::Active`] entries.
    pub fn verify_sealed_file(&self, dir: &Path) -> Result<()> {
        self.validate()?;
        if let SegmentState::Sealed {
            byte_len,
            content_hash,
        } = self.state
        {
            let path = self.file_path(dir);
            let (actual_len, calculated_hash) = compute_file_digest(&path)?;
            if actual_len != byte_len {
                return Err(Error::invalid_frame_with(
                    "sealed segment file length does not match manifest",
                    usize::try_from(actual_len).ok(),
                    None,
                    usize::try_from(byte_len).ok(),
                ));
            }
            if calculated_hash != content_hash {
                return Err(Error::checksum_mismatch(content_hash, calculated_hash));
            }
        }
        Ok(())
    }

    /// Applies the manifest-governed segment recovery contract to this segment's
    /// file in `dir`:
    ///
    /// 1. Validates this entry and verifies that `deframer` and
    ///    `expected_schema_generation` match the entry *before* touching the
    ///    segment file.
    /// 2. For a [`SegmentState::Sealed`] segment: verifies the on-disk byte
    ///    length and whole-file `content_hash`, scans frames with
    ///    [`recover_file`], and refuses any [`RecoveryEnd::TornTail`] or
    ///    frame-count mismatch with [`ErrorKind::InvalidFrame`](crate::ErrorKind::InvalidFrame)
    ///    (sealed segments are never truncated).
    /// 3. For a [`SegmentState::Active`] segment: scans frames with
    ///    [`recover_file`] and, on [`RecoveryEnd::TornTail`], truncates the file
    ///    to `report.last_good_offset` and calls `File::sync_all()` so the
    ///    repair is durable before any subsequent segment rotation or manifest
    ///    update.
    pub fn recover_segment_file<D: Deframer + HasFramingProfile>(
        &self,
        dir: &Path,
        deframer: D,
        expected_schema_generation: u32,
    ) -> Result<RecoveryReport> {
        self.verify_strategy(&deframer, expected_schema_generation)?;
        let path = self.file_path(dir);
        match self.state {
            SegmentState::Sealed { byte_len, .. } => {
                self.verify_sealed_file(dir)?;
                let mut file = File::open(&path)?;
                let report = recover_file(&mut file, deframer)?;
                if report.end != RecoveryEnd::CleanEof || report.last_good_offset != byte_len {
                    return Err(Error::invalid_frame(
                        "torn frame inside sealed segment; sealed segments are never truncated",
                    ));
                }
                if let Some(expected_frames) = self.frame_count {
                    if report.frames != expected_frames {
                        return Err(Error::invalid_frame_with(
                            "sealed segment frame_count does not match manifest",
                            usize::try_from(report.frames).ok(),
                            None,
                            usize::try_from(expected_frames).ok(),
                        ));
                    }
                }
                Ok(report)
            }
            SegmentState::Active => {
                let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
                let report = recover_file(&mut file, deframer)?;
                if report.end == RecoveryEnd::TornTail {
                    file.set_len(report.last_good_offset)?;
                    file.sync_all()?;
                }
                Ok(report)
            }
        }
    }
}

/// Durable manifest describing a journal or segment-set directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Manifest format version ([`MANIFEST_VERSION_V1`] = `1`).
    pub manifest_version: u16,
    /// Application or journal-family identifier (must be non-empty).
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
    /// Creates a new empty v1 [`Manifest`] for `app_id` with the given default
    /// framing profile and `default_schema_generation` (`>= 1`).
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

    /// Sets the default application schema identifier inherited by newly added
    /// active segments.
    #[must_use]
    pub fn with_default_schema_id(mut self, schema_id: impl Into<String>) -> Self {
        self.default_schema_id = schema_id.into();
        self
    }

    /// Validates and appends a [`SegmentEntry`], rejecting duplicate
    /// `segment_id`s or duplicate `file_name`s.
    pub fn add_segment(&mut self, entry: SegmentEntry) -> Result<&mut SegmentEntry> {
        entry.validate()?;
        if self
            .segments
            .iter()
            .any(|existing| existing.segment_id == entry.segment_id)
        {
            return Err(Error::invalid_frame_with(
                "duplicate segment_id in manifest",
                usize::try_from(entry.segment_id).ok(),
                None,
                None,
            ));
        }
        if self
            .segments
            .iter()
            .any(|existing| existing.file_name.eq_ignore_ascii_case(&entry.file_name))
        {
            return Err(Error::invalid_frame(
                "duplicate segment file_name in manifest",
            ));
        }
        self.segments.push(entry);
        Ok(self.segments.last_mut().expect("just pushed"))
    }

    /// Registers a new [`SegmentState::Active`] segment inheriting this
    /// manifest's `default_framing`, `default_schema_generation`, and
    /// `default_schema_id`.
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

    /// Registers a new [`SegmentState::Active`] segment using the canonical
    /// `"{segment_id:08}.seg"` file name.
    pub fn add_active_segment_default_name(
        &mut self,
        segment_id: u64,
    ) -> Result<&mut SegmentEntry> {
        let file_name = SegmentEntry::default_file_name(segment_id);
        self.add_active_segment(segment_id, file_name)
    }

    /// Marks `segment_id` as [`SegmentState::Sealed`] with the given `byte_len`
    /// and `content_hash`.
    pub fn seal_segment(
        &mut self,
        segment_id: u64,
        byte_len: u64,
        content_hash: u64,
    ) -> Result<&mut SegmentEntry> {
        let entry = self
            .segment_mut(segment_id)
            .ok_or_else(|| Error::invalid_frame("segment_id not found in manifest"))?;
        entry.seal(byte_len, content_hash);
        Ok(entry)
    }

    /// Computes `(byte_len, content_hash)` over in-memory segment `bytes` and
    /// marks `segment_id` as [`SegmentState::Sealed`].
    pub fn seal_segment_bytes(
        &mut self,
        segment_id: u64,
        bytes: &[u8],
    ) -> Result<&mut SegmentEntry> {
        let byte_len = bytes.len() as u64;
        let content_hash = compute_slice_digest(bytes);
        self.seal_segment(segment_id, byte_len, content_hash)
    }

    /// Computes `(byte_len, content_hash)` from the segment file on disk inside
    /// `dir` and marks `segment_id` as [`SegmentState::Sealed`].
    pub fn seal_segment_file(&mut self, dir: &Path, segment_id: u64) -> Result<&mut SegmentEntry> {
        let entry = self
            .segment(segment_id)
            .ok_or_else(|| Error::invalid_frame("segment_id not found in manifest"))?;
        entry.validate()?;
        let path = entry.file_path(dir);
        let (byte_len, content_hash) = compute_file_digest(&path)?;
        self.seal_segment(segment_id, byte_len, content_hash)
    }

    /// Removes and returns the entry for `segment_id`, if present (for example,
    /// when retiring the oldest sealed segment under a disk budget).
    pub fn remove_segment(&mut self, segment_id: u64) -> Option<SegmentEntry> {
        let pos = self
            .segments
            .iter()
            .position(|entry| entry.segment_id == segment_id)?;
        Some(self.segments.remove(pos))
    }

    /// Looks up a segment entry by `segment_id`.
    #[must_use]
    pub fn segment(&self, segment_id: u64) -> Option<&SegmentEntry> {
        self.segments
            .iter()
            .find(|entry| entry.segment_id == segment_id)
    }

    /// Mutably looks up a segment entry by `segment_id`.
    pub fn segment_mut(&mut self, segment_id: u64) -> Option<&mut SegmentEntry> {
        self.segments
            .iter_mut()
            .find(|entry| entry.segment_id == segment_id)
    }

    /// Looks up a segment entry by its relative `file_name` (matched
    /// ASCII-case-insensitively to match uniqueness enforcement on
    /// case-insensitive filesystems).
    #[must_use]
    pub fn segment_by_file_name(&self, file_name: &str) -> Option<&SegmentEntry> {
        self.segments
            .iter()
            .find(|entry| entry.file_name.eq_ignore_ascii_case(file_name))
    }

    /// Iterates over all [`SegmentState::Active`] segment entries.
    pub fn active_segments(&self) -> impl Iterator<Item = &SegmentEntry> {
        self.segments.iter().filter(|entry| entry.is_active())
    }

    /// Iterates over all [`SegmentState::Sealed`] segment entries.
    pub fn sealed_segments(&self) -> impl Iterator<Item = &SegmentEntry> {
        self.segments.iter().filter(|entry| entry.is_sealed())
    }

    /// Validates all structural invariants of this manifest and all contained
    /// segment entries.
    pub fn validate(&self) -> Result<()> {
        if self.manifest_version != MANIFEST_VERSION_V1 {
            return Err(Error::invalid_frame_with(
                "unsupported manifest version",
                Some(self.manifest_version as usize),
                None,
                Some(MANIFEST_VERSION_V1 as usize),
            ));
        }
        validate_identifier_str(
            &self.app_id,
            "manifest app_id must be non-empty, contain no NUL bytes, and fit in u16::MAX bytes",
            false,
        )?;
        self.default_framing.validate()?;
        if self.default_schema_generation == 0 {
            return Err(Error::invalid_frame(
                "manifest default_schema_generation must be >= 1",
            ));
        }
        validate_identifier_str(
            &self.default_schema_id,
            "manifest default_schema_id contains NUL or exceeds u16::MAX bytes",
            true,
        )?;

        let mut seen_ids = HashSet::with_capacity(self.segments.len());
        let mut seen_names = HashSet::with_capacity(self.segments.len());
        for entry in &self.segments {
            entry.validate()?;
            if !seen_ids.insert(entry.segment_id) {
                return Err(Error::invalid_frame_with(
                    "duplicate segment_id in manifest",
                    usize::try_from(entry.segment_id).ok(),
                    None,
                    None,
                ));
            }
            if !seen_names.insert(entry.file_name.to_ascii_lowercase()) {
                return Err(Error::invalid_frame(
                    "duplicate segment file_name in manifest",
                ));
            }
        }
        Ok(())
    }

    /// Validates this manifest and checks that `app_id`, `default_framing`,
    /// `default_schema_generation`, and every segment entry match the caller's
    /// expected profile and schema generation before any stream reader or
    /// deframer is constructed.
    pub fn validate_for(
        &self,
        expected_app_id: &str,
        expected_framing: FramingProfile,
        expected_schema_generation: u32,
    ) -> Result<()> {
        self.validate()?;
        if self.app_id != expected_app_id {
            return Err(Error::invalid_frame("manifest app_id mismatch"));
        }
        self.default_framing.verify_matches(&expected_framing)?;
        if self.default_schema_generation != expected_schema_generation {
            return Err(Error::invalid_frame_with(
                "manifest default_schema_generation mismatch",
                Some(self.default_schema_generation as usize),
                None,
                Some(expected_schema_generation as usize),
            ));
        }
        for entry in &self.segments {
            entry.validate_for(expected_framing, expected_schema_generation)?;
        }
        Ok(())
    }

    /// Validates this manifest and verifies that its default and per-segment
    /// framing profiles match a concrete framer or deframer strategy.
    pub fn verify_strategy<S: HasFramingProfile + ?Sized>(
        &self,
        expected_app_id: &str,
        strategy: &S,
        expected_schema_generation: u32,
    ) -> Result<()> {
        self.validate_for(
            expected_app_id,
            strategy.framing_profile(),
            expected_schema_generation,
        )
    }

    /// Verifies the on-disk byte length and whole-file integrity digest of
    /// every [`SegmentState::Sealed`] segment in `dir`.
    pub fn verify_sealed_files(&self, dir: &Path) -> Result<()> {
        self.validate()?;
        for entry in &self.segments {
            entry.verify_sealed_file(dir)?;
        }
        Ok(())
    }

    /// Validates this manifest and encodes it into its canonical deterministic
    /// binary representation with a domain-separated header CRC-32/ISO-HDLC and
    /// trailing body CRC-32/ISO-HDLC checksum.
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        self.encode_raw_with_flags(0)
    }

    #[cfg(test)]
    fn encode_unvalidated(&self) -> Result<Vec<u8>> {
        self.encode_raw_with_flags(0)
    }

    fn encode_raw_with_flags(&self, flags: u16) -> Result<Vec<u8>> {
        let app_id_len = u16::try_from(self.app_id.len()).map_err(|_| {
            Error::invalid_frame("manifest app_id exceeds u16::MAX bytes during encode")
        })?;
        let default_schema_id_len = u16::try_from(self.default_schema_id.len()).map_err(|_| {
            Error::invalid_frame("manifest default_schema_id exceeds u16::MAX bytes during encode")
        })?;
        let segment_count = u32::try_from(self.segments.len()).map_err(|_| {
            Error::invalid_frame("manifest segment count exceeds u32::MAX during encode")
        })?;

        let mut out = Vec::with_capacity(68 + self.segments.len() * 48);
        // 12-byte header:
        // [manifest_version: u16 LE][flags: u16 LE][total_byte_len: u32 LE][header_crc32: u32 LE]
        out.extend_from_slice(&self.manifest_version.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // total_byte_len patched below
        out.extend_from_slice(&0u32.to_le_bytes()); // header_crc32 patched below

        // Manifest-level fields
        out.extend_from_slice(&app_id_len.to_le_bytes());
        out.extend_from_slice(self.app_id.as_bytes());
        out.extend_from_slice(&self.default_framing.framing_generation.to_le_bytes());
        out.push(self.default_framing.checksum_algo.id());
        out.push(self.default_framing.checksum_width);
        out.extend_from_slice(&self.default_schema_generation.to_le_bytes());
        out.extend_from_slice(&default_schema_id_len.to_le_bytes());
        out.extend_from_slice(self.default_schema_id.as_bytes());
        out.extend_from_slice(&segment_count.to_le_bytes());

        // Per-segment records
        for entry in &self.segments {
            let file_name_len = u16::try_from(entry.file_name.len()).map_err(|_| {
                Error::invalid_frame("manifest segment file_name exceeds u16::MAX bytes")
            })?;
            let schema_id_len = u16::try_from(entry.schema_id.len()).map_err(|_| {
                Error::invalid_frame("manifest segment schema_id exceeds u16::MAX bytes")
            })?;
            let metadata_len = u32::try_from(entry.metadata.len()).map_err(|_| {
                Error::invalid_frame("manifest segment metadata exceeds u32::MAX bytes")
            })?;

            out.extend_from_slice(&entry.segment_id.to_le_bytes());
            out.extend_from_slice(&file_name_len.to_le_bytes());
            out.extend_from_slice(entry.file_name.as_bytes());
            out.extend_from_slice(&entry.framing.framing_generation.to_le_bytes());
            out.push(entry.framing.checksum_algo.id());
            out.push(entry.framing.checksum_width);
            out.extend_from_slice(&entry.schema_generation.to_le_bytes());
            out.extend_from_slice(&schema_id_len.to_le_bytes());
            out.extend_from_slice(entry.schema_id.as_bytes());

            match entry.state {
                SegmentState::Active => {
                    out.push(0);
                }
                SegmentState::Sealed {
                    byte_len,
                    content_hash,
                } => {
                    out.push(1);
                    out.extend_from_slice(&byte_len.to_le_bytes());
                    out.extend_from_slice(&content_hash.to_le_bytes());
                }
            }

            let mut entry_flags = 0u8;
            if entry.sequence_range.is_some() {
                entry_flags |= ENTRY_FLAG_HAS_SEQ_RANGE;
            }
            if entry.frame_count.is_some() {
                entry_flags |= ENTRY_FLAG_HAS_FRAME_COUNT;
            }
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

        let crc = compute_manifest_crc32(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        Ok(out)
    }

    /// Decodes and validates a [`Manifest`] from its canonical binary
    /// representation.
    ///
    /// - Any truncated prefix of a valid manifest returns
    ///   [`ErrorKind::UnexpectedEof`](crate::ErrorKind::UnexpectedEof).
    /// - Any bit-flip or byte corruption in a complete manifest (including in
    ///   `total_byte_len` or header fields) is caught by the domain-separated
    ///   header or body CRC-32/ISO-HDLC check before body allocations and
    ///   returns [`ErrorKind::ChecksumMismatch`](crate::ErrorKind::ChecksumMismatch).
    /// - Unsupported versions, nonzero reserved flags, unknown framing
    ///   generations, mismatched checksum widths, or invalid/duplicate file
    ///   names return [`ErrorKind::InvalidFrame`](crate::ErrorKind::InvalidFrame).
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 12 {
            return Err(Error::unexpected_eof());
        }

        // Verify the 12-byte header CRC-32 over bytes[0..8] before trusting
        // `declared_total_len` or any other header field.
        let expected_header_crc = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let calculated_header_crc = compute_manifest_crc32(&bytes[0..8]);
        if calculated_header_crc != expected_header_crc {
            return Err(Error::checksum_mismatch(
                u64::from(expected_header_crc),
                u64::from(calculated_header_crc),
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

        // Verify the trailing domain-separated CRC-32 over the entire body
        // before trusting any interior counts or sizing allocations from them.
        let body_end = bytes.len() - 4;
        let body = &bytes[..body_end];
        let expected_crc = u32::from_le_bytes(bytes[body_end..].try_into().unwrap());
        let calculated_crc = compute_manifest_crc32(body);
        if calculated_crc != expected_crc {
            return Err(Error::checksum_mismatch(
                u64::from(expected_crc),
                u64::from(calculated_crc),
            ));
        }

        if declared_total_len != bytes.len() {
            return Err(Error::invalid_frame_with(
                "manifest declared total_byte_len does not match slice length",
                Some(declared_total_len),
                Some(bytes.len()),
                None,
            ));
        }
        if manifest_version != MANIFEST_VERSION_V1 {
            return Err(Error::invalid_frame_with(
                "unsupported manifest version",
                Some(manifest_version as usize),
                None,
                Some(MANIFEST_VERSION_V1 as usize),
            ));
        }
        if flags != 0 {
            return Err(Error::invalid_frame(
                "manifest has unsupported nonzero header flags",
            ));
        }

        let mut cursor = 12usize;
        let app_id = read_str_u16(body, &mut cursor, "manifest app_id is not valid UTF-8")?;
        let default_framing = read_framing_profile(body, &mut cursor)?;
        let default_schema_generation = read_u32(body, &mut cursor)?;
        let default_schema_id = read_str_u16(
            body,
            &mut cursor,
            "manifest default_schema_id is not valid UTF-8",
        )?;
        let segment_count = read_u32(body, &mut cursor)? as usize;

        // Even after CRC verification, bound initial capacity by remaining bytes
        // (each segment entry requires at least 21 bytes on the wire).
        let max_possible_segments = (body.len().saturating_sub(cursor)) / 21;
        if segment_count > max_possible_segments {
            return Err(Error::invalid_frame_with(
                "manifest segment_count exceeds remaining body bytes",
                Some(segment_count),
                Some(body.len().saturating_sub(cursor)),
                Some(max_possible_segments),
            ));
        }

        let mut segments = Vec::with_capacity(segment_count);
        for _ in 0..segment_count {
            let segment_id = read_u64(body, &mut cursor)?;
            let file_name = read_str_u16(
                body,
                &mut cursor,
                "manifest segment file_name is not valid UTF-8",
            )?;
            let framing = read_framing_profile(body, &mut cursor)?;
            let schema_generation = read_u32(body, &mut cursor)?;
            let schema_id = read_str_u16(
                body,
                &mut cursor,
                "manifest segment schema_id is not valid UTF-8",
            )?;
            let state_tag = read_u8(body, &mut cursor)?;
            let state = match state_tag {
                0 => SegmentState::Active,
                1 => {
                    let byte_len = read_u64(body, &mut cursor)?;
                    let content_hash = read_u64(body, &mut cursor)?;
                    SegmentState::Sealed {
                        byte_len,
                        content_hash,
                    }
                }
                _ => {
                    return Err(Error::invalid_frame_with(
                        "unknown segment state tag in manifest",
                        Some(state_tag as usize),
                        None,
                        Some(1),
                    ));
                }
            };

            let entry_flags = read_u8(body, &mut cursor)?;
            if entry_flags & !ENTRY_KNOWN_FLAGS_MASK != 0 {
                return Err(Error::invalid_frame(
                    "manifest segment entry has unsupported nonzero flags",
                ));
            }
            let sequence_range = if entry_flags & ENTRY_FLAG_HAS_SEQ_RANGE != 0 {
                let first_seq = read_u64(body, &mut cursor)?;
                let last_seq = read_u64(body, &mut cursor)?;
                Some(SequenceRange {
                    first_seq,
                    last_seq,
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
            let metadata_slice = read_slice(body, &mut cursor, metadata_len)?;
            segments.push(SegmentEntry {
                segment_id,
                file_name,
                framing,
                schema_generation,
                schema_id,
                state,
                sequence_range,
                frame_count,
                metadata: metadata_slice.to_vec(),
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

    /// Returns the canonical manifest file path inside `dir` (`dir.join("MANIFEST")`).
    #[must_use]
    pub fn manifest_path(dir: &Path) -> PathBuf {
        dir.join(MANIFEST_FILE_NAME)
    }

    /// Returns the canonical temporary manifest file path inside `dir`
    /// (`dir.join("MANIFEST.tmp")`).
    #[must_use]
    pub fn temp_path(dir: &Path) -> PathBuf {
        dir.join(MANIFEST_TEMP_FILE_NAME)
    }

    /// Computes the sibling temporary path (`<file_name>.tmp`) in the same
    /// directory as `manifest_path`.
    pub fn temp_path_for(manifest_path: &Path) -> Result<PathBuf> {
        let Some(file_name) = manifest_path.file_name() else {
            return Err(Error::invalid_frame(
                "manifest_path must name a file, not a root or directory traversal",
            ));
        };
        let mut tmp_name = OsString::from(file_name);
        tmp_name.push(".tmp");
        Ok(manifest_path.with_file_name(tmp_name))
    }

    /// Durably writes this manifest to `manifest_path` using the crash-safe
    /// update protocol:
    ///
    /// 1. Validate and encode the manifest in memory (`self.encode()?`).
    /// 2. Write the complete bytes to the sibling temporary file
    ///    ([`Self::temp_path_for`]) in the same parent directory.
    /// 3. Call `File::sync_all()` on the temporary file and close its handle.
    /// 4. Atomically replace `manifest_path` with the temporary file via
    ///    `std::fs::rename` (POSIX `rename(2)` on Unix;
    ///    `SetFileInformationByHandle` / `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`
    ///    on Windows).
    /// 5. Synchronize the parent directory via [`sync_dir`].
    pub fn write_durable(&self, manifest_path: &Path) -> Result<()> {
        let bytes = self.encode()?;
        let tmp_path = Self::temp_path_for(manifest_path)?;
        {
            let mut tmp_file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp_path)?;
            tmp_file.write_all(&bytes)?;
            tmp_file.sync_all()?;
        }
        std::fs::rename(&tmp_path, manifest_path)?;
        if let Some(parent) = manifest_path.parent() {
            sync_dir(parent)?;
        }
        Ok(())
    }

    /// Durably writes this manifest to `dir.join("MANIFEST")`.
    pub fn write_to_dir(&self, dir: &Path) -> Result<()> {
        self.write_durable(&Self::manifest_path(dir))
    }

    /// Reads, CRC-verifies, and validates a [`Manifest`] from `manifest_path`.
    ///
    /// Any leftover or corrupted sibling temporary file (`MANIFEST.tmp`) is
    /// ignored because only the atomically renamed `manifest_path` represents
    /// committed state. Use [`Self::recover_path`] or [`Self::recover_dir`] on
    /// journal reopen to also clean up a stale temporary file left by an
    /// interrupted update.
    pub fn read_from(manifest_path: &Path) -> Result<Self> {
        let mut file = File::open(manifest_path)?;
        let metadata = file.metadata()?;
        let file_len = metadata.len();
        if file_len > MAX_MANIFEST_BYTES as u64 {
            return Err(Error::invalid_frame_with(
                "manifest file exceeds MAX_MANIFEST_BYTES",
                usize::try_from(file_len).ok(),
                None,
                Some(MAX_MANIFEST_BYTES),
            ));
        }
        let cap = usize::try_from(file_len).unwrap_or(0);
        let mut bytes = Vec::with_capacity(cap);
        file.read_to_end(&mut bytes)?;
        Self::decode(&bytes)
    }

    /// Reads, CRC-verifies, and validates the committed manifest at
    /// `dir.join("MANIFEST")`.
    pub fn read_from_dir(dir: &Path) -> Result<Self> {
        Self::read_from(&Self::manifest_path(dir))
    }

    /// Removes a leftover sibling temporary file (`<manifest_path>.tmp`) if
    /// one exists from a crash prior to atomic rename, and synchronizes the
    /// parent directory. Returns `Ok(true)` if a stale temporary file was
    /// removed.
    pub fn cleanup_stale_temp(manifest_path: &Path) -> Result<bool> {
        let tmp_path = Self::temp_path_for(manifest_path)?;
        match std::fs::remove_file(&tmp_path) {
            Ok(()) => {
                if let Some(parent) = manifest_path.parent() {
                    sync_dir(parent)?;
                }
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Removes `dir.join("MANIFEST.tmp")` if present and synchronizes `dir`.
    pub fn cleanup_stale_temp_in_dir(dir: &Path) -> Result<bool> {
        Self::cleanup_stale_temp(&Self::manifest_path(dir))
    }

    /// Reopens a committed manifest at `manifest_path`, first cleaning up any
    /// leftover or corrupted sibling temporary file from an interrupted update.
    pub fn recover_path(manifest_path: &Path) -> Result<Self> {
        let _ = Self::cleanup_stale_temp(manifest_path)?;
        Self::read_from(manifest_path)
    }

    /// Reopens a committed manifest at `dir.join("MANIFEST")`, first cleaning
    /// up any leftover or corrupted `MANIFEST.tmp` from an interrupted update.
    pub fn recover_dir(dir: &Path) -> Result<Self> {
        Self::recover_path(&Self::manifest_path(dir))
    }

    /// Atomically reads, mutates, validates, and durably writes the manifest at
    /// `manifest_path`. If `mutate` or validation fails, the on-disk manifest
    /// remains untouched.
    pub fn update_durable<F>(manifest_path: &Path, mutate: F) -> Result<Self>
    where
        F: FnOnce(&mut Self) -> Result<()>,
    {
        let mut manifest = Self::read_from(manifest_path)?;
        mutate(&mut manifest)?;
        manifest.write_durable(manifest_path)?;
        Ok(manifest)
    }

    /// Atomically reads, mutates, validates, and durably writes the manifest at
    /// `dir.join("MANIFEST")`.
    pub fn update_in_dir<F>(dir: &Path, mutate: F) -> Result<Self>
    where
        F: FnOnce(&mut Self) -> Result<()>,
    {
        Self::update_durable(&Self::manifest_path(dir), mutate)
    }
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
fn read_u8(src: &[u8], cursor: &mut usize) -> Result<u8> {
    let bytes = read_slice(src, cursor, 1)?;
    Ok(bytes[0])
}

#[inline]
fn read_u16(src: &[u8], cursor: &mut usize) -> Result<u16> {
    let bytes = read_slice(src, cursor, 2)?;
    Ok(u16::from_le_bytes(bytes.try_into().unwrap()))
}

#[inline]
fn read_u32(src: &[u8], cursor: &mut usize) -> Result<u32> {
    let bytes = read_slice(src, cursor, 4)?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

#[inline]
fn read_u64(src: &[u8], cursor: &mut usize) -> Result<u64> {
    let bytes = read_slice(src, cursor, 8)?;
    Ok(u64::from_le_bytes(bytes.try_into().unwrap()))
}

#[inline]
fn read_str_u16(src: &[u8], cursor: &mut usize, err_msg: &'static str) -> Result<String> {
    let len = read_u16(src, cursor)? as usize;
    let raw = read_slice(src, cursor, len)?;
    let s = std::str::from_utf8(raw).map_err(|_| Error::invalid_frame(err_msg))?;
    Ok(s.to_owned())
}

#[inline]
fn read_framing_profile(src: &[u8], cursor: &mut usize) -> Result<FramingProfile> {
    let framing_generation = read_u16(src, cursor)?;
    let algo_byte = read_u8(src, cursor)?;
    let checksum_width = read_u8(src, cursor)?;
    let checksum_algo = ChecksumAlgoId::from_id(algo_byte)?;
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
        assert_eq!(
            crc32_iso_hdlc_update(0, b"123456789"),
            0xCBF4_3926,
            "internal CRC-32/ISO-HDLC must match the normative KAT"
        );
        // Chunked incremental update must equal single-slice calculation.
        let part1 = crc32_iso_hdlc_update(0, b"1234");
        let part2 = crc32_iso_hdlc_update(part1, b"56789");
        assert_eq!(part2, 0xCBF4_3926);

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
        manifest
            .add_active_segment_default_name(0)
            .unwrap()
            .set_sequence_range(0, 255)
            .unwrap()
            .set_frame_count(1)
            .set_metadata(b"chunk-0".to_vec());
        manifest.seal_segment(0, 4096, 0xDEAD_BEEF).unwrap();
        manifest
            .add_active_segment_default_name(1)
            .unwrap()
            .set_sequence_range(256, 511)
            .unwrap();

        let encoded = manifest.encode().unwrap();
        let decoded = Manifest::decode(&encoded).unwrap();
        assert_eq!(decoded, manifest);

        // Determinism: encoding twice produces byte-identical output.
        assert_eq!(encoded, decoded.encode().unwrap());

        // Exhaustive every-offset truncation sweep: every prefix 0..encoded.len()
        // must fail with ErrorKind::UnexpectedEof.
        for cut in 0..encoded.len() {
            let err = Manifest::decode(&encoded[..cut]).unwrap_err();
            assert!(
                matches!(err.kind(), ErrorKind::UnexpectedEof),
                "cut {cut}/{} produced {:?}, expected UnexpectedEof",
                encoded.len(),
                err.kind()
            );
        }

        // Exhaustive every-byte corruption sweep across the entire manifest
        // (including header fields, total_byte_len, header CRC, body, and trailing CRC).
        for offset in 0..encoded.len() {
            let mut corrupted = encoded.clone();
            corrupted[offset] ^= 0x01;
            let err = Manifest::decode(&corrupted).unwrap_err();
            assert!(
                matches!(err.kind(), ErrorKind::ChecksumMismatch { .. }),
                "bit flip at byte {offset} produced {:?}, expected ChecksumMismatch",
                err.kind()
            );
        }
    }

    #[test]
    fn validation_rejects_bad_versions_widths_schemas_and_filenames() {
        // Unknown manifest_version
        let mut bad_ver = Manifest::new("app", FramingProfile::plain(), 1);
        bad_ver.manifest_version = 99;
        let bytes = bad_ver.encode_unvalidated().unwrap();
        assert!(matches!(
            Manifest::decode(&bytes).unwrap_err().kind(),
            ErrorKind::InvalidFrame { .. }
        ));

        // Unknown framing_generation
        let bad_framing = Manifest::new("app", FramingProfile::new(3, ChecksumAlgoId::None, 0), 1);
        let bytes = bad_framing.encode_unvalidated().unwrap();
        assert!(matches!(
            Manifest::decode(&bytes).unwrap_err().kind(),
            ErrorKind::InvalidFrame { .. }
        ));

        // Mismatched checksum_width for built-in algorithm
        let bad_width = Manifest::new(
            "app",
            FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::Crc32, 8),
            1,
        );
        let bytes = bad_width.encode_unvalidated().unwrap();
        assert!(matches!(
            Manifest::decode(&bytes).unwrap_err().kind(),
            ErrorKind::InvalidFrame { .. }
        ));

        // Reserved checksum algorithm id (4..=127)
        assert!(ChecksumAlgoId::from_id(4).is_err());
        assert!(ChecksumAlgoId::from_id(127).is_err());
        assert!(FramingProfile::custom(128, 4).is_ok());

        // Zero schema_generation
        let bad_schema = Manifest::new("app", FramingProfile::plain(), 0);
        assert!(matches!(
            bad_schema.validate().unwrap_err().kind(),
            ErrorKind::InvalidFrame { .. }
        ));

        // Invalid segment file names (including case-insensitive MANIFEST / MANIFEST.tmp collisions)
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
            assert!(
                validate_segment_file_name(invalid_name).is_err(),
                "expected {invalid_name:?} to be rejected"
            );
        }

        // Duplicate segment_id and duplicate file_name (including case-insensitive collision)
        let mut dup = Manifest::new("app", FramingProfile::plain(), 1);
        dup.add_active_segment(0, "00000000.seg").unwrap();
        assert_eq!(
            dup.segment_by_file_name("00000000.SEG")
                .map(|s| s.segment_id),
            Some(0)
        );
        assert!(dup.add_active_segment(0, "00000001.seg").is_err());
        assert!(dup.add_active_segment(1, "00000000.seg").is_err());
        assert!(dup.add_active_segment(1, "00000000.SEG").is_err());

        dup.segments.push(SegmentEntry::new_active(
            1,
            "00000000.SEG",
            FramingProfile::plain(),
            1,
        ));
        assert!(matches!(
            dup.validate().unwrap_err().kind(),
            ErrorKind::InvalidFrame { .. }
        ));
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
