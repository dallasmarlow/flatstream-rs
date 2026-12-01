#![no_main]

use flatstream::manifest::{
    compute_slice_digest, validate_segment_file_name, DigestWriter, SegmentDigest,
    FRAMING_GENERATION_V2, MANIFEST_CRC_DOMAIN, MANIFEST_FILE_NAME, MANIFEST_TEMP_FILE_NAME,
    MANIFEST_VERSION_V1,
};
use flatstream::{
    ChecksumAlgoId, ChecksumDeframer, Crc16, Crc32, DefaultDeframer, ErrorKind, FramingProfile,
    HasFramingProfile, Manifest, SegmentEntry, XxHash64,
};
use libfuzzer_sys::fuzz_target;
use std::io::{IoSlice, Write};
use std::path::{Component, Path};

fn manifest_crc32(body: &[u8]) -> u32 {
    let mut digest = SegmentDigest::new();
    digest.update(MANIFEST_CRC_DOMAIN);
    digest.update(body);
    digest.crc32()
}

fn stamp_manifest(buf: &mut [u8]) {
    let len = buf.len();
    buf[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    let hdr_crc = manifest_crc32(&buf[0..8]);
    buf[8..12].copy_from_slice(&hdr_crc.to_le_bytes());
    let body_crc = manifest_crc32(&buf[0..len - 4]);
    buf[len - 4..len].copy_from_slice(&body_crc.to_le_bytes());
}

fn assert_strategy_parity<S: HasFramingProfile>(manifest: &Manifest, strategy: &S) {
    let expected_profile = strategy.framing_profile();
    let defaults_match = manifest.default_framing == expected_profile;
    let defaults_res = manifest.verify_defaults(
        &manifest.app_id,
        strategy,
        manifest.default_schema_generation,
    );
    assert_eq!(defaults_res.is_ok(), defaults_match);

    let all_segments_match = defaults_match
        && manifest.segments.iter().all(|seg| {
            seg.framing == expected_profile
                && seg.schema_generation == manifest.default_schema_generation
        });
    let strategy_res = manifest.verify_strategy(
        &manifest.app_id,
        strategy,
        manifest.default_schema_generation,
    );
    assert_eq!(strategy_res.is_ok(), all_segments_match);
}

fn exercise_decoded_manifest(manifest: &Manifest, raw: &[u8], probe_byte: u8) {
    assert!(manifest.validate().is_ok());

    // Canonical encode/decode roundtrip.
    let reencoded = manifest.encode().unwrap();
    assert_eq!(reencoded, raw);
    let redecoded = Manifest::decode(&reencoded).unwrap();
    assert_eq!(*manifest, redecoded);

    // O(1) corruption probes: 1-byte truncation -> UnexpectedEof, 1-bit flip ->
    // ChecksumMismatch, trailing byte -> InvalidFrame.
    assert!(matches!(
        Manifest::decode(&reencoded[..reencoded.len() - 1])
            .unwrap_err()
            .kind(),
        ErrorKind::UnexpectedEof
    ));
    let mut flipped = reencoded.clone();
    let flip_idx = usize::from(probe_byte) % flipped.len();
    flipped[flip_idx] ^= 0x01;
    assert!(matches!(
        Manifest::decode(&flipped).unwrap_err().kind(),
        ErrorKind::ChecksumMismatch { .. }
    ));
    let mut with_trailing = reencoded;
    with_trailing.push(0xAA);
    assert!(matches!(
        Manifest::decode(&with_trailing).unwrap_err().kind(),
        ErrorKind::InvalidFrame { .. }
    ));

    // Strategy verification parity across manifest defaults and all built-in deframers.
    assert_strategy_parity(manifest, &manifest.default_framing);
    assert_strategy_parity(manifest, &DefaultDeframer::new());
    assert_strategy_parity(manifest, &ChecksumDeframer::new(XxHash64::new()));
    assert_strategy_parity(manifest, &ChecksumDeframer::new(Crc32::new()));
    assert_strategy_parity(manifest, &ChecksumDeframer::new(Crc16::new()));

    // Mismatched app_id, schema_generation, and framing profile must be rejected
    // by both verify_defaults and verify_strategy.
    let wrong_app = format!("{}_mismatch", manifest.app_id);
    assert!(matches!(
        manifest
            .verify_defaults(
                &wrong_app,
                &manifest.default_framing,
                manifest.default_schema_generation,
            )
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidFrame { .. }
    ));
    assert!(matches!(
        manifest
            .verify_strategy(
                &wrong_app,
                &manifest.default_framing,
                manifest.default_schema_generation,
            )
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidFrame { .. }
    ));

    let wrong_gen = manifest.default_schema_generation.wrapping_add(1);
    assert!(matches!(
        manifest
            .verify_defaults(&manifest.app_id, &manifest.default_framing, wrong_gen)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidFrame { .. }
    ));
    assert!(matches!(
        manifest
            .verify_strategy(&manifest.app_id, &manifest.default_framing, wrong_gen)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidFrame { .. }
    ));

    let mismatched_profile = if manifest.default_framing.checksum_algo == ChecksumAlgoId::None {
        FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::Crc32, 4)
    } else {
        FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::None, 0)
    };
    assert!(matches!(
        manifest
            .verify_defaults(
                &manifest.app_id,
                &mismatched_profile,
                manifest.default_schema_generation,
            )
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidFrame { .. }
    ));
    assert!(matches!(
        manifest
            .verify_strategy(
                &manifest.app_id,
                &mismatched_profile,
                manifest.default_schema_generation,
            )
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidFrame { .. }
    ));

    // Per-segment consistency: file_name validation, per-segment verify_strategy,
    // lookup by segment_id, and ASCII case-insensitive contains_file.
    for seg in &manifest.segments {
        assert!(validate_segment_file_name(&seg.file_name).is_ok());
        assert!(seg
            .verify_strategy(&seg.framing, seg.schema_generation)
            .is_ok());
        assert!(seg
            .verify_strategy(&seg.framing, seg.schema_generation.wrapping_add(1))
            .is_err());
        assert_eq!(manifest.segment(seg.segment_id), Some(seg));
        assert!(manifest.contains_file(&seg.file_name));
        assert!(manifest.contains_file(&seg.file_name.to_ascii_lowercase()));
        assert!(manifest.contains_file(&seg.file_name.to_ascii_uppercase()));
    }
}

fn exercise_segment_file_name(name: &str) {
    let must_reject = name.is_empty()
        || name.len() > u16::MAX as usize
        || name == "."
        || name == ".."
        || name.eq_ignore_ascii_case(MANIFEST_FILE_NAME)
        || name.eq_ignore_ascii_case(MANIFEST_TEMP_FILE_NAME)
        || name
            .chars()
            .any(|c| matches!(c, '/' | '\\' | ':' | '\0') || c.is_control());

    match validate_segment_file_name(name) {
        Ok(()) => {
            assert!(
                !must_reject,
                "validate_segment_file_name accepted forbidden name: {:?}",
                name
            );
            let mut comps = Path::new(name).components();
            assert!(matches!(
                (comps.next(), comps.next()),
                (Some(Component::Normal(_)), None)
            ));
            let plain = FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::None, 0);
            let entry = SegmentEntry::new_active(1, name, plain, 1);
            assert!(entry.validate().is_ok());
            if name.len() <= 4096 {
                let mut m = Manifest::new("app", plain, 1);
                m.add_segment(entry).unwrap();
                let enc = m.encode().unwrap();
                let dec = Manifest::decode(&enc).unwrap();
                assert_eq!(dec, m);
            }
        }
        Err(e) => {
            assert!(matches!(e.kind(), ErrorKind::InvalidFrame { .. }));
        }
    }
}

struct PartialVec {
    inner: Vec<u8>,
    limit: usize,
}

impl Write for PartialVec {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.limit);
        self.inner.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> std::io::Result<usize> {
        let mut budget = self.limit;
        let mut total = 0usize;
        for buf in bufs {
            if budget == 0 {
                break;
            }
            let take = buf.len().min(budget);
            self.inner.extend_from_slice(&buf[..take]);
            budget -= take;
            total += take;
        }
        Ok(total)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_vectored_splits<W: Write>(dw: &mut DigestWriter<W>, data: &[u8]) {
    assert_eq!(dw.write_vectored(&[]).unwrap(), 0);
    assert_eq!(
        dw.write_vectored(&[IoSlice::new(&[]), IoSlice::new(&[])])
            .unwrap(),
        0
    );

    let mut pos = 0usize;
    let mut idx = 0usize;
    let mut batch: Vec<IoSlice<'_>> = Vec::with_capacity(16);
    while pos < data.len() {
        batch.clear();
        let target_slices = (usize::from(data[idx % data.len()]) % 7) + 1;
        idx += 1;
        for _ in 0..target_slices {
            if pos >= data.len() {
                break;
            }
            let b = usize::from(data[idx % data.len()]);
            idx += 1;
            if b & 0x07 == 0 {
                batch.push(IoSlice::new(&[]));
            }
            let len = if b & 0x80 != 0 {
                ((b & 0x7f) * 8 + 1).min(data.len() - pos)
            } else {
                ((b & 0x3f) + 1).min(data.len() - pos)
            };
            batch.push(IoSlice::new(&data[pos..pos + len]));
            pos += len;
        }
        if idx & 0x03 == 0 {
            batch.push(IoSlice::new(&[]));
        }
        let expected_batch_len: usize = batch.iter().map(|s| s.len()).sum();
        let mut rest = batch.as_mut_slice();
        let mut written_batch = 0usize;
        while written_batch < expected_batch_len {
            let n = dw.write_vectored(rest).unwrap();
            assert!(n > 0);
            written_batch += n;
            IoSlice::advance_slices(&mut rest, n);
        }
        assert_eq!(written_batch, expected_batch_len);
    }
    dw.flush().unwrap();
}

fn exercise_digest_parity(data: &[u8]) {
    let whole = compute_slice_digest(data);
    assert_eq!(whole.byte_len(), data.len() as u64);
    assert_eq!(whole.content_hash(), u64::from(whole.crc32()));

    // 1. compute_slice_digest vs SegmentDigest::update chunking parity.
    let mut rolling = SegmentDigest::new();
    if data.is_empty() {
        rolling.update(&[]);
    } else {
        let mut pos = 0usize;
        let mut idx = 0usize;
        while pos < data.len() {
            let b = usize::from(data[idx % data.len()]);
            idx += 1;
            if b & 0x03 == 0 {
                rolling.update(&[]);
            }
            let len = if b & 0x80 != 0 {
                ((b & 0x7f) * 8 + 1).min(data.len() - pos)
            } else {
                ((b & 0x3f) + 1).min(data.len() - pos)
            };
            rolling.update(&data[pos..pos + len]);
            pos += len;
        }
    }
    assert_eq!(rolling, whole);

    // 2. SegmentDigest::from_parts split-and-resume parity.
    let split = if data.is_empty() {
        0
    } else {
        usize::from(data[0]) % (data.len() + 1)
    };
    let mut first_half = SegmentDigest::new();
    first_half.update(&data[..split]);
    let mut resumed = SegmentDigest::from_parts(first_half.byte_len(), first_half.crc32());
    resumed.update(&data[split..]);
    assert_eq!(resumed, whole);

    // 3. DigestWriter<Vec<u8>> vectored-write parity on arbitrary splits.
    let mut dw = DigestWriter::new(Vec::<u8>::with_capacity(data.len()));
    write_vectored_splits(&mut dw, data);
    let (written, vec_digest) = dw.into_parts();
    assert_eq!(written, data);
    assert_eq!(vec_digest, whole);

    // 4. DigestWriter::with_digest resume across write_all + write_vectored.
    let mut prefix_dw = DigestWriter::new(Vec::<u8>::with_capacity(data.len()));
    prefix_dw.write_all(&data[..split]).unwrap();
    let (prefix_buf, prefix_digest) = prefix_dw.into_parts();
    let mut resumed_dw = DigestWriter::with_digest(prefix_buf, prefix_digest);
    write_vectored_splits(&mut resumed_dw, &data[split..]);
    let (resumed_buf, resumed_digest) = resumed_dw.into_parts();
    assert_eq!(resumed_buf, data);
    assert_eq!(resumed_digest, whole);

    // 5. Partial vectored-write digest parity across IoSlice boundaries.
    let bounded = &data[..data.len().min(4096)];
    let limit = data.first().map_or(1, |&b| (usize::from(b) % 32) + 1);
    let mut partial_dw = DigestWriter::new(PartialVec {
        inner: Vec::with_capacity(bounded.len()),
        limit,
    });
    write_vectored_splits(&mut partial_dw, bounded);
    let (partial_sink, partial_digest) = partial_dw.into_parts();
    assert_eq!(partial_sink.inner, bounded);
    assert_eq!(partial_digest, compute_slice_digest(bounded));
}

fuzz_target!(|data: &[u8]| {
    let probe = data.first().copied().unwrap_or(0);

    // Raw Manifest::decode + canonical roundtrip + strategy verification.
    if let Ok(manifest) = Manifest::decode(data) {
        exercise_decoded_manifest(&manifest, data, probe);
    }

    // Stamp valid length + header/body CRCs onto bounded inputs so libFuzzer
    // mutations penetrate past the CRC guards into interior manifest parsing.
    if (33..=4096).contains(&data.len()) {
        let mut stamped = data.to_vec();
        stamp_manifest(&mut stamped);
        if let Ok(manifest) = Manifest::decode(&stamped) {
            exercise_decoded_manifest(&manifest, &stamped, probe);
        }

        // Also stamp valid v1 version + zero flags so random mutations reach
        // segment-table parsing directly.
        let v1_hdr = [
            MANIFEST_VERSION_V1.to_le_bytes()[0],
            MANIFEST_VERSION_V1.to_le_bytes()[1],
            0,
            0,
        ];
        if stamped[0..4] != v1_hdr {
            stamped[0..4].copy_from_slice(&v1_hdr);
            stamp_manifest(&mut stamped);
            if let Ok(manifest) = Manifest::decode(&stamped) {
                exercise_decoded_manifest(&manifest, &stamped, probe);
            }
        }
    }

    // Segment filename validation invariants on arbitrary UTF-8 / lossy strings.
    if let Ok(s) = std::str::from_utf8(data) {
        exercise_segment_file_name(s);
    } else {
        let lossy_prefix = String::from_utf8_lossy(&data[..data.len().min(256)]);
        exercise_segment_file_name(&lossy_prefix);
    }

    // SegmentDigest chunking and DigestWriter<Vec<u8>> vectored-write parity.
    exercise_digest_parity(data);
});
