//! Per-frame checksum strategies ([`Checksum`]) and manifest algorithm
//! identifiers ([`ChecksumAlgoId`]).
//!
//! Scope: pure byte-slice hashing, little-endian field serialization up to 8
//! bytes, and canonical algorithm identity. Unlike [`Validator`](crate::Validator)
//! (which requires `Send + Sync` so dynamic [`CompositeValidator`](crate::CompositeValidator)
//! chains can share across threads), `Checksum` carries no thread-safety
//! supertrait because built-in checksums are stateless zero-sized types and
//! `ChecksumFramer` / `ChecksumDeframer` inherit `Send + Sync` automatically
//! whenever `C` does.

use crate::error::{Error, Result};

/// Per-frame checksum algorithm identifier recorded in a [`Manifest`](crate::Manifest).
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

/// A trait for checksum algorithms.
///
/// The on-wire width is the associated `SIZE` constant, so the width dispatch
/// in the framing layer constant-folds by construction and a nonstandard
/// width can never silently widen to 8 bytes. Serialization is centralized in
/// [`write_bytes`](Self::write_bytes)/[`read_bytes`](Self::read_bytes) —
/// pure over byte slices, little-endian, byte-exact for any `SIZE ≤ 8`
/// (I/O stays in the deframer, where the error handling lives).
pub trait Checksum {
    /// Width in bytes of the checksum field on the wire. Must be ≤ 8: values
    /// travel as the low `SIZE` little-endian bytes of the `u64` this trait
    /// works in (enforced at compile time where framers are constructed).
    const SIZE: usize;

    /// Calculates the checksum for the given payload.
    fn calculate(&self, payload: &[u8]) -> u64;

    /// Verifies the checksum. Returns `Ok(())` if it matches.
    ///
    /// The comparison is modulo the wire width: only the low `SIZE` bytes
    /// travel, so a `calculate` wider than `SIZE` (legal for custom
    /// implementations) must not fail verification against its own truncated
    /// wire form. For the built-ins the mask is the identity and folds away.
    fn verify(&self, expected: u64, payload: &[u8]) -> Result<()> {
        let calculated = self.calculate(payload);
        let mask = width_mask(Self::SIZE);
        if calculated & mask == expected & mask {
            Ok(())
        } else {
            Err(Error::checksum_mismatch(expected & mask, calculated & mask))
        }
    }

    /// Serializes `value` into its exact on-wire form: the low `SIZE` bytes,
    /// little-endian, staged in `out`. Returns the wire bytes.
    #[inline]
    fn write_bytes<'a>(&self, value: u64, out: &'a mut [u8; 8]) -> &'a [u8] {
        // Copy all 8 bytes into `out` and slice `&out[..Self::SIZE]`: the fixed-8
        // copy has a statically known length so its bounds check folds away and it
        // compiles to a single 64-bit store.
        out.copy_from_slice(&value.to_le_bytes());
        &out[..Self::SIZE]
    }

    /// Parses the `SIZE`-byte little-endian wire field back into a `u64`.
    /// `bytes` must hold at least `SIZE` bytes.
    ///
    /// # Panics
    ///
    /// Panics if `bytes` contains fewer than [`SIZE`](Self::SIZE) bytes.
    /// Deframers should first read the exact checksum width from the source.
    #[inline]
    fn read_bytes(&self, bytes: &[u8]) -> u64 {
        let mut buf = [0u8; 8];
        buf[..Self::SIZE].copy_from_slice(&bytes[..Self::SIZE]);
        u64::from_le_bytes(buf)
    }

    /// Returns the manifest algorithm identifier for this checksum strategy.
    ///
    /// Built-in algorithms return their normative [`ChecksumAlgoId`]
    /// (`None`, `XxHash64`, `Crc32`, `Crc16`). Custom implementations must
    /// explicitly choose an application-private identifier in
    /// `ChecksumAlgoId::Custom(128..=255)` so two distinct custom algorithms
    /// never silently share a default manifest tag.
    fn algo_id(&self) -> ChecksumAlgoId;
}

/// The value mask a `size`-byte wire field can carry: low `8 * size` bits.
///
/// Branches on `size >= 8` because `1u64 << 64` overflows a `u64` shift.
const fn width_mask(size: usize) -> u64 {
    if size >= 8 {
        u64::MAX
    } else {
        (1u64 << (8 * size)) - 1
    }
}

/// Provides an implementation of the XXH3 64-bit hash algorithm.
#[cfg(feature = "xxhash")]
#[derive(Debug, Default, Clone, Copy)]
pub struct XxHash64;

#[cfg(feature = "xxhash")]
impl XxHash64 {
    /// Stateless const constructor (equivalent to the unit literal `XxHash64`).
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(feature = "xxhash")]
impl Checksum for XxHash64 {
    /// XXH3 produces a 64-bit (8-byte) hash.
    const SIZE: usize = 8;

    fn calculate(&self, payload: &[u8]) -> u64 {
        xxhash_rust::xxh3::xxh3_64(payload)
    }

    #[inline]
    fn algo_id(&self) -> ChecksumAlgoId {
        ChecksumAlgoId::XxHash64
    }
}

/// Provides an implementation of the CRC-32 (ISO-HDLC/IEEE, the zlib
/// polynomial) checksum algorithm, as computed by `crc32fast`.
///
/// NOT CRC-32C (Castagnoli). An earlier doc comment misnamed this; the
/// implementation — and therefore the wire format — has always been
/// ISO-HDLC (`"123456789"` → `0xCBF43926`), and the known-answer test below
/// pins it. If Castagnoli (hardware `crc32c` instructions) is ever wanted,
/// it must be a new algorithm, not a silent swap: the bytes differ.
#[cfg(feature = "crc32")]
#[derive(Debug, Default, Clone, Copy)]
pub struct Crc32;

#[cfg(feature = "crc32")]
impl Crc32 {
    /// Stateless const constructor (equivalent to the unit literal `Crc32`).
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(feature = "crc32")]
impl Checksum for Crc32 {
    /// CRC32 produces a 32-bit (4-byte) hash.
    const SIZE: usize = 4;

    fn calculate(&self, payload: &[u8]) -> u64 {
        crc32fast::hash(payload) as u64
    }

    #[inline]
    fn algo_id(&self) -> ChecksumAlgoId {
        ChecksumAlgoId::Crc32
    }
}

/// Provides an implementation of the CRC-16/XMODEM checksum algorithm
/// (polynomial 0x1021, init 0x0000; `"123456789"` → `0x31C3`, pinned by the
/// known-answer test). Note: this is the XMODEM variant, not CRC-16/CCITT-FALSE
/// (init 0xFFFF, KAT 0x29B1) — the two share a polynomial and are often
/// conflated. Ideal for extremely small packets where every byte counts.
#[cfg(feature = "crc16")]
#[derive(Debug, Default, Clone, Copy)]
pub struct Crc16;

#[cfg(feature = "crc16")]
impl Crc16 {
    /// Stateless const constructor (equivalent to the unit literal `Crc16`).
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(feature = "crc16")]
impl Checksum for Crc16 {
    /// CRC16 produces a 16-bit (2-byte) hash.
    const SIZE: usize = 2;

    fn calculate(&self, payload: &[u8]) -> u64 {
        crc16::State::<crc16::XMODEM>::calculate(payload) as u64
    }

    #[inline]
    fn algo_id(&self) -> ChecksumAlgoId {
        ChecksumAlgoId::Crc16
    }
}

/// A no-op checksum implementation (`SIZE = 0`) for when checksums are not needed.
///
/// `ChecksumFramer<NoChecksum>` emits `[4-byte LE length][payload]` with zero
/// checksum bytes — byte-identical on the wire to [`DefaultFramer`](crate::DefaultFramer)
/// and readable by [`DefaultDeframer`](crate::DefaultDeframer).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoChecksum;

impl NoChecksum {
    /// Stateless const constructor (equivalent to the unit literal `NoChecksum`).
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Checksum for NoChecksum {
    /// No checksum bytes are written.
    const SIZE: usize = 0;

    fn calculate(&self, _payload: &[u8]) -> u64 {
        0
    }

    fn verify(&self, _expected: u64, _payload: &[u8]) -> Result<()> {
        Ok(())
    }

    #[inline]
    fn algo_id(&self) -> ChecksumAlgoId {
        ChecksumAlgoId::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "xxhash")]
    #[test]
    fn test_xxhash64_checksum() {
        let checksum = XxHash64::new();
        let payload = b"test data";
        let result = checksum.calculate(payload);
        assert_ne!(result, 0);
        assert!(checksum.verify(result, payload).is_ok());
        assert!(checksum.verify(result + 1, payload).is_err());
    }

    #[test]
    fn test_no_checksum() {
        let checksum = NoChecksum::new();
        let payload = b"test data";
        let result = checksum.calculate(payload);
        assert_eq!(result, 0);
        assert!(checksum.verify(0, payload).is_ok());
        assert!(checksum.verify(123, payload).is_ok()); // Always succeeds
    }

    #[cfg(feature = "xxhash")]
    #[test]
    fn test_checksum_consistency() {
        let checksum = XxHash64::new();
        let payload = b"consistent test data";
        let result1 = checksum.calculate(payload);
        let result2 = checksum.calculate(payload);
        assert_eq!(result1, result2);
    }

    #[cfg(feature = "crc32")]
    #[test]
    fn test_crc32_checksum() {
        let checksum = Crc32::new();
        let payload = b"test data";
        let result = checksum.calculate(payload);
        assert_ne!(result, 0);
        assert!(checksum.verify(result, payload).is_ok());
        assert!(checksum.verify(result + 1, payload).is_err());
        assert_eq!(Crc32::SIZE, 4);
    }

    #[cfg(feature = "crc16")]
    #[test]
    fn test_crc16_checksum() {
        let checksum = Crc16::new();
        let payload = b"test data";
        let result = checksum.calculate(payload);
        assert_ne!(result, 0);
        assert!(checksum.verify(result, payload).is_ok());
        assert!(checksum.verify(result + 1, payload).is_err());
        assert_eq!(Crc16::SIZE, 2);
    }

    #[test]
    fn test_checksum_sizes() {
        assert_eq!(NoChecksum::SIZE, 0);

        #[cfg(feature = "xxhash")]
        assert_eq!(XxHash64::SIZE, 8);

        #[cfg(feature = "crc32")]
        assert_eq!(Crc32::SIZE, 4);

        #[cfg(feature = "crc16")]
        assert_eq!(Crc16::SIZE, 2);
    }

    #[test]
    fn known_answer_vectors() {
        // Standard KAT input "123456789" — pins each algorithm's identity so a
        // dependency swap or misnamed algorithm can never change the wire
        // bytes silently. These values are normative for WIRE_FORMAT_SPEC.md §5.
        #[cfg(feature = "crc32")]
        assert_eq!(
            Crc32::new().calculate(b"123456789"),
            0xCBF4_3926,
            "CRC-32/ISO-HDLC (NOT Castagnoli, which is 0xE3069283)"
        );
        #[cfg(feature = "crc16")]
        assert_eq!(
            Crc16::new().calculate(b"123456789"),
            0x31C3,
            "CRC-16/XMODEM"
        );
        #[cfg(feature = "xxhash")]
        assert_eq!(
            XxHash64::new().calculate(b"123456789"),
            0x72DC_B18B_67A1_7DFF,
            "XXH3-64"
        );
    }

    #[test]
    fn test_write_read_bytes_roundtrip_and_width() {
        // The default helpers must be byte-exact for every width: exactly
        // SIZE little-endian bytes on the wire, value recovered modulo the
        // width's truncation.
        fn roundtrip<C: Checksum>(alg: &C, value: u64) {
            let mut out = [0u8; 8];
            let wire = alg.write_bytes(value, &mut out);
            assert_eq!(wire.len(), C::SIZE);
            assert_eq!(wire, &value.to_le_bytes()[..C::SIZE]);
            let mask = if C::SIZE == 8 {
                u64::MAX
            } else {
                (1u64 << (8 * C::SIZE as u32)) - 1
            };
            assert_eq!(alg.read_bytes(wire), value & mask);
        }

        let probe = 0x1122_3344_5566_7788u64;
        roundtrip(&NoChecksum::new(), probe);
        #[cfg(feature = "xxhash")]
        roundtrip(&XxHash64::new(), probe);
        #[cfg(feature = "crc32")]
        roundtrip(&Crc32::new(), probe);
        #[cfg(feature = "crc16")]
        roundtrip(&Crc16::new(), probe);
    }

    #[test]
    fn mismatch_diagnostics_are_limited_to_wire_width() {
        struct Sum8;

        impl Checksum for Sum8 {
            const SIZE: usize = 1;

            fn calculate(&self, payload: &[u8]) -> u64 {
                0xABCD_0000 | payload.iter().map(|&byte| byte as u64).sum::<u64>()
            }

            fn algo_id(&self) -> ChecksumAlgoId {
                ChecksumAlgoId::Custom(128)
            }
        }

        let err = Sum8.verify(0, b"abc").unwrap_err();
        match err.into_kind() {
            crate::error::ErrorKind::ChecksumMismatch {
                expected,
                calculated,
            } => {
                assert_eq!(expected, 0);
                assert_eq!(calculated, (b'a' as u64 + b'b' as u64 + b'c' as u64) & 0xFF);
            }
            other => panic!("expected ChecksumMismatch, got {other:?}"),
        }
    }

    #[test]
    fn read_bytes_panics_on_short_input_as_documented() {
        struct Sum16;

        impl Checksum for Sum16 {
            const SIZE: usize = 2;

            fn calculate(&self, payload: &[u8]) -> u64 {
                payload.iter().map(|&byte| byte as u64).sum()
            }

            fn algo_id(&self) -> ChecksumAlgoId {
                ChecksumAlgoId::Custom(129)
            }
        }

        assert!(std::panic::catch_unwind(|| Sum16.read_bytes(&[0])).is_err());
    }
}
