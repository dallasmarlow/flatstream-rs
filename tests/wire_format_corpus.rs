//! Golden-file tests: the wire format must stay byte-stable across versions.
//!
//! The corpus files are checked in as hex-encoded text (`tests/corpus/*.hex`)
//! so the repository stays free of binary files while the exact wire bytes
//! remain pinned; a MISSING file is a failure, not a skip — a silently-skipping
//! golden test is how wire breaks ship. After an *intentional* format change,
//! regenerate deliberately and commit the new bytes:
//!
//!   GENERATE_CORPUS=1 cargo test --features all_checksums --test generate_corpus
//!
//! Each test asserts two things per payload: framing the canonical payload
//! today reproduces the committed bytes exactly (byte-golden), and the
//! committed bytes still roundtrip through today's reader.

#[path = "harness/common.rs"]
mod common;

use common::{golden_corpus_payloads, read_hex_corpus};
use flatstream::*;
use std::io::Cursor;
use std::path::Path;

fn assert_golden<F: Framer, D: Deframer + SliceDeframer>(
    prefix: &str,
    framer: &F,
    make_deframer: impl Fn() -> D,
) {
    for (label, payload) in golden_corpus_payloads() {
        let bytes = read_hex_corpus(Path::new(&format!("tests/corpus/{prefix}_{label}.hex")));

        // Byte-golden: today's framer must reproduce the committed bytes.
        let mut reframed = Vec::new();
        framer.frame_and_write(&mut reframed, &payload).unwrap();
        assert_eq!(bytes, reframed, "wire format drift for {prefix}/{label}");

        // The committed bytes still roundtrip through both StreamReader and SliceReader.
        let mut reader = StreamReader::new(Cursor::new(&bytes), make_deframer());
        let mut slice_reader = SliceReader::new(&bytes, make_deframer());
        let s_frame = reader
            .read_message_with_receipt()
            .unwrap()
            .expect("one frame");
        let b_frame = slice_reader
            .read_message_with_receipt()
            .unwrap()
            .expect("one frame");
        assert_eq!(
            s_frame.payload,
            &payload[..],
            "payload drift for {prefix}/{label}"
        );
        assert_eq!(
            b_frame.payload,
            &payload[..],
            "slice payload drift for {prefix}/{label}"
        );
        assert_eq!(s_frame.receipt, b_frame.receipt);
        assert!(reader.read_message().unwrap().is_none());
        assert!(slice_reader.read_message().unwrap().is_none());
        assert_eq!(reader.bytes_consumed(), slice_reader.bytes_consumed());
    }
}

/// Reading a checksummed stream with the plain deframer yields a frame of the
/// declared length whose bytes are wrong (checksum prefix + truncated payload)
/// — silent mis-framing, not an error.
#[cfg(any(feature = "xxhash", feature = "crc32", feature = "crc16"))]
fn assert_cross_strategy_misframe(prefix: &str) {
    let bytes = read_hex_corpus(Path::new(&format!("tests/corpus/{prefix}_medium.hex")));
    let (_, payload) = golden_corpus_payloads().pop().expect("medium is last");
    let mut r = StreamReader::new(Cursor::new(&bytes), DefaultDeframer::new());
    let mut sr = SliceReader::new(&bytes, DefaultDeframer::new());
    let got = r.read_message().unwrap().expect("mis-framed but parseable");
    let got_slice = sr
        .read_message()
        .unwrap()
        .expect("mis-framed but parseable");
    assert_eq!(got.len(), payload.len(), "length field is honored");
    assert_eq!(got, got_slice, "StreamReader and SliceReader must agree");
    assert_ne!(got, &payload[..], "bytes are silently wrong for {prefix}");
    assert_eq!(r.bytes_consumed(), sr.bytes_consumed());
}

#[test]
fn corpus_default_golden() {
    assert_golden("default", &DefaultFramer, DefaultDeframer::new);
}

#[cfg(feature = "xxhash")]
#[test]
fn corpus_xxhash64_golden() {
    assert_golden(
        "xxhash64",
        &framing::ChecksumFramer::new(XxHash64::new()),
        || framing::ChecksumDeframer::new(XxHash64::new()),
    );
    // Mismatched strategies do NOT fail — they silently mis-frame: the default
    // deframer reads the length, then consumes [checksum | payload-prefix] as a
    // structurally valid frame of the right size with the wrong bytes. (The
    // original version of this test asserted `is_err()` and "passed" for years
    // because the corpus files were gitignored and the test silently skipped;
    // the first real run disproved it.) This is exactly why strategy agreement
    // is out-of-band and why integrity requires the checksum to be enabled.
    assert_cross_strategy_misframe("xxhash64");
}

#[cfg(feature = "crc32")]
#[test]
fn corpus_crc32_golden() {
    assert_golden("crc32", &framing::ChecksumFramer::new(Crc32::new()), || {
        framing::ChecksumDeframer::new(Crc32::new())
    });
    assert_cross_strategy_misframe("crc32");
}

#[cfg(feature = "crc16")]
#[test]
fn corpus_crc16_golden() {
    assert_golden("crc16", &framing::ChecksumFramer::new(Crc16::new()), || {
        framing::ChecksumDeframer::new(Crc16::new())
    });
    assert_cross_strategy_misframe("crc16");
}
