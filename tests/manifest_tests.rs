//! Fault-injection, crash-recovery, and integration tests for `flatstream::manifest`.

use flatstream::{
    compute_file_digest, compute_slice_digest, read_frame_at, sync_dir, ChecksumAlgoId,
    DefaultDeframer, DefaultFramer, DeframerExt, Error, ErrorKind, FrameReceipt, Framer,
    FramingProfile, HasFramingProfile, Manifest, RecoveryEnd, SegmentEntry, SegmentState,
    SequenceRange, SizeValidator, SliceReader, StreamReader, StreamWriter, FRAMING_GENERATION_V2,
    MANIFEST_CRC_DOMAIN, MANIFEST_FILE_NAME, MANIFEST_TEMP_FILE_NAME, MANIFEST_VERSION_V1,
};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

fn domain_crc32(data: &[u8]) -> u32 {
    let mut buf = Vec::with_capacity(MANIFEST_CRC_DOMAIN.len() + data.len());
    buf.extend_from_slice(MANIFEST_CRC_DOMAIN);
    buf.extend_from_slice(data);
    compute_slice_digest(&buf) as u32
}

fn resign_manifest_bytes(mut bytes: Vec<u8>) -> Vec<u8> {
    let total_len = bytes.len() as u32;
    bytes[4..8].copy_from_slice(&total_len.to_le_bytes());
    let header_crc = domain_crc32(&bytes[0..8]);
    bytes[8..12].copy_from_slice(&header_crc.to_le_bytes());
    let body_end = bytes.len() - 4;
    let body_crc = domain_crc32(&bytes[..body_end]);
    bytes[body_end..].copy_from_slice(&body_crc.to_le_bytes());
    bytes
}

fn write_segment<F: Framer + Copy>(
    path: &Path,
    framer: F,
    messages: &[&str],
) -> (Vec<FrameReceipt>, u64) {
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut writer = StreamWriter::new(BufWriter::new(file), framer);
    let receipts: Vec<_> = messages
        .iter()
        .map(|msg| writer.write_with_receipt(msg).unwrap())
        .collect();
    let watermark = writer.sync_all().unwrap();
    assert_eq!(watermark, receipts.last().unwrap().end());
    (receipts, watermark)
}

#[test]
fn durable_manifest_round_trip_atomic_updates_and_crash_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let manifest_path = dir.join(MANIFEST_FILE_NAME);
    let tmp_path = dir.join(MANIFEST_TEMP_FILE_NAME);

    let mut manifest = Manifest::new("palim-journal", FramingProfile::plain(), 1)
        .with_default_schema_id("palim.scrollback.v1");
    let seg0 = manifest.add_active_segment_default_name(0).unwrap();
    seg0.sequence_range = Some(SequenceRange::new(0, 127).unwrap());
    seg0.frame_count = Some(4);
    seg0.metadata = b"meta-0".to_vec();

    manifest.write_to_dir(dir).unwrap();
    assert!(manifest_path.exists() && !tmp_path.exists());
    assert_eq!(Manifest::read_from_dir(dir).unwrap(), manifest);

    // Atomic update seals segment 0 and adds active segment 1.
    let updated = Manifest::update_in_dir(dir, |m| {
        m.segment_mut(0).unwrap().state = SegmentState::Sealed {
            byte_len: 2048,
            content_hash: 0x1234_5678,
        };
        let s1 = m.add_active_segment_default_name(1)?;
        s1.sequence_range = Some(SequenceRange::new(128, 255)?);
        s1.frame_count = Some(4);
        Ok(())
    })
    .unwrap();
    assert!(!tmp_path.exists());
    assert_eq!(Manifest::read_from_dir(dir).unwrap(), updated);

    // Leftover valid or corrupted MANIFEST.tmp from a crash before rename is cleaned up.
    for leftover in [
        updated.encode().unwrap(),
        b"corrupted partial tmp bytes".to_vec(),
    ] {
        std::fs::write(&tmp_path, leftover).unwrap();
        assert_eq!(Manifest::read_from_dir(dir).unwrap(), updated);
        assert_eq!(Manifest::recover_dir(dir).unwrap(), updated);
        assert!(!tmp_path.exists());
    }

    // Failed mutation callback leaves the committed manifest untouched.
    let err = Manifest::update_in_dir(dir, |m| {
        m.add_active_segment_default_name(2)?;
        Err(Error::invalid_frame("simulated abort before commit"))
    })
    .unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));
    assert_eq!(Manifest::read_from_dir(dir).unwrap(), updated);

    // Orphan MANIFEST.tmp when no committed MANIFEST exists yet.
    let fresh = tempfile::tempdir().unwrap();
    std::fs::write(fresh.path().join(MANIFEST_TEMP_FILE_NAME), b"orphan").unwrap();
    let err = Manifest::recover_dir(fresh.path()).unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::Io(e) if e.kind() == std::io::ErrorKind::NotFound));
    assert!(!fresh.path().join(MANIFEST_TEMP_FILE_NAME).exists());
}

#[test]
fn explicit_validation_rejects_wrong_framing_checksum_schema_and_filenames() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let manifest_path = dir.join(MANIFEST_FILE_NAME);

    let mut manifest = Manifest::new("palim-journal", FramingProfile::plain(), 1);
    manifest.add_active_segment_default_name(0).unwrap();
    manifest.write_to_dir(dir).unwrap();

    let loaded = Manifest::read_from_dir(dir).unwrap();
    let valid_bytes = loaded.encode().unwrap();

    for (app, prof, gen) in [
        ("other-app", FramingProfile::plain(), 1),
        ("palim-journal", FramingProfile::crc32(), 1),
        ("palim-journal", FramingProfile::plain(), 2),
    ] {
        assert!(matches!(
            loaded.verify_strategy(app, &prof, gen).unwrap_err().kind(),
            ErrorKind::InvalidFrame { .. }
        ));
    }

    // Signed on-disk manifest with unknown framing generation (offset 27..29).
    let mut future_framing = valid_bytes.clone();
    future_framing[27..29].copy_from_slice(&99u16.to_le_bytes());
    std::fs::write(&manifest_path, resign_manifest_bytes(future_framing)).unwrap();
    assert!(matches!(
        Manifest::read_from_dir(dir).unwrap_err().kind(),
        ErrorKind::InvalidFrame { .. }
    ));

    // Signed on-disk manifest with mismatched checksum_width (XXH3-64 with width 4).
    let mut bad_width = valid_bytes;
    bad_width[27..29].copy_from_slice(&FRAMING_GENERATION_V2.to_le_bytes());
    bad_width[29] = ChecksumAlgoId::XxHash64.id();
    bad_width[30] = 4;
    std::fs::write(&manifest_path, resign_manifest_bytes(bad_width)).unwrap();
    assert!(matches!(
        Manifest::read_from_dir(dir).unwrap_err().kind(),
        ErrorKind::InvalidFrame { .. }
    ));

    // Signed on-disk manifest with duplicate segment file_name (exact and case-insensitive).
    let mut two_seg = loaded.clone();
    two_seg.add_active_segment_default_name(1).unwrap();
    for dup_target in [b"00000000.seg", b"00000000.SEG"] {
        let mut raw = two_seg.encode().unwrap();
        let needle = b"00000001.seg";
        let pos = raw.windows(needle.len()).position(|w| w == needle).unwrap();
        raw[pos..pos + needle.len()].copy_from_slice(dup_target);
        std::fs::write(&manifest_path, resign_manifest_bytes(raw)).unwrap();
        assert!(matches!(
            Manifest::read_from_dir(dir).unwrap_err().kind(),
            ErrorKind::InvalidFrame { .. }
        ));
    }

    // Signed on-disk manifest with path-traversal segment file_name.
    let mut one_seg_13 = Manifest::new("palim-journal", FramingProfile::plain(), 1);
    one_seg_13.add_active_segment(0, "000000000.seg").unwrap();
    let mut raw_bad_name = one_seg_13.encode().unwrap();
    let needle = b"000000000.seg";
    let pos = raw_bad_name
        .windows(needle.len())
        .position(|w| w == needle)
        .unwrap();
    raw_bad_name[pos..pos + needle.len()].copy_from_slice(b"../escape.seg");
    std::fs::write(&manifest_path, resign_manifest_bytes(raw_bad_name)).unwrap();
    assert!(matches!(
        Manifest::read_from_dir(dir).unwrap_err().kind(),
        ErrorKind::InvalidFrame { .. }
    ));

    // Pre-open validation in seal_segment_file and case-insensitive MANIFEST collisions.
    let mut mutated = loaded;
    assert!(mutated.add_active_segment(1, "manifest").is_err());
    assert!(mutated.add_active_segment(1, "Manifest.tmp").is_err());
    assert!(mutated
        .add_segment(SegmentEntry::new_active(
            1,
            "00000000.SEG",
            FramingProfile::plain(),
            1,
        ))
        .is_err());
    mutated.segments[0].file_name = "../escape.seg".to_owned();
    assert!(matches!(
        mutated.seal_segment_file(dir, 0).unwrap_err().kind(),
        ErrorKind::InvalidFrame { .. }
    ));
}

#[test]
fn end_to_end_integration_with_writer_reader_slice_reader_and_recover_file() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();

    const APP_ID: &str = "palim-journal";
    const SCHEMA_GEN: u32 = 1;

    #[cfg(feature = "crc32")]
    let framer = flatstream::ChecksumFramer::new(flatstream::Crc32::new());
    #[cfg(not(feature = "crc32"))]
    let framer = flatstream::DefaultFramer;

    #[cfg(feature = "crc32")]
    let make_deframer = || {
        flatstream::ChecksumDeframer::new(flatstream::Crc32::new()).with_max_frame_len(64 * 1024)
    };
    #[cfg(not(feature = "crc32"))]
    let make_deframer = || flatstream::DefaultDeframer::new().with_max_frame_len(64 * 1024);

    let mut manifest = Manifest::new(APP_ID, framer.framing_profile(), SCHEMA_GEN)
        .with_default_schema_id("palim.scrollback.v1");
    let seg0_path = manifest
        .add_active_segment_default_name(0)
        .unwrap()
        .file_path(dir);
    manifest.write_to_dir(dir).unwrap();

    // Write 3 frames to segment 0 and seal it.
    let (seg0_receipts, _) = write_segment(
        &seg0_path,
        framer,
        &["0:segment-zero", "1:segment-zero", "2:segment-zero"],
    );
    let seg0 = manifest.seal_segment_file(dir, 0).unwrap();
    seg0.sequence_range = Some(SequenceRange::new(0, 2).unwrap());
    seg0.frame_count = Some(3);

    let seg1_path = manifest
        .add_active_segment_default_name(1)
        .unwrap()
        .file_path(dir);
    manifest.write_to_dir(dir).unwrap();

    // Write 2 intact frames to active segment 1, then append a torn frame and stale MANIFEST.tmp.
    let (mut seg1_receipts, seg1_intact_len) =
        write_segment(&seg1_path, framer, &["3:segment-one", "4:segment-one"]);
    {
        let mut file = OpenOptions::new().append(true).open(&seg1_path).unwrap();
        file.write_all(&[64, 0, 0, 0, 0xAA, 0xBB]).unwrap();
        file.sync_all().unwrap();
    }
    std::fs::write(
        dir.join(MANIFEST_TEMP_FILE_NAME),
        b"interrupted manifest write",
    )
    .unwrap();

    // Reopen and recover via the manifest contract.
    let mut reopened = Manifest::recover_dir(dir).unwrap();
    assert!(!dir.join(MANIFEST_TEMP_FILE_NAME).exists());
    reopened
        .verify_strategy(APP_ID, &make_deframer(), SCHEMA_GEN)
        .unwrap();
    assert!(reopened
        .segment(0)
        .unwrap()
        .recover_segment_file(dir, make_deframer(), SCHEMA_GEN + 1)
        .is_err());

    let report0 = reopened
        .segment(0)
        .unwrap()
        .recover_segment_file(dir, make_deframer(), SCHEMA_GEN)
        .unwrap();
    assert_eq!(report0.end, RecoveryEnd::CleanEof);
    assert_eq!(report0.frames, 3);
    assert_eq!(
        report0.last_good_offset,
        seg0_receipts.last().unwrap().end()
    );

    let report1 = reopened
        .segment(1)
        .unwrap()
        .recover_segment_file(dir, make_deframer(), SCHEMA_GEN)
        .unwrap();
    assert_eq!(report1.end, RecoveryEnd::TornTail);
    assert_eq!(report1.frames, 2);
    assert_eq!(report1.last_good_offset, seg1_intact_len);
    assert_eq!(
        std::fs::metadata(&seg1_path).unwrap().len(),
        seg1_intact_len
    );

    // Resume appending frame 5 to repaired segment 1, then seal it.
    {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&seg1_path)
            .unwrap();
        file.seek(SeekFrom::Start(report1.last_good_offset))
            .unwrap();
        let mut writer = StreamWriter::new(BufWriter::new(file), framer)
            .with_start_offset(report1.last_good_offset)
            .unwrap();
        let receipt = writer
            .write_with_receipt(&"5:resumed-after-recovery")
            .unwrap();
        assert_eq!(receipt.frame_start, seg1_intact_len);
        seg1_receipts.push(receipt);
        writer.sync_all().unwrap();
    }

    let seg1 = reopened.seal_segment_file(dir, 1).unwrap();
    seg1.sequence_range = Some(SequenceRange::new(3, 5).unwrap());
    seg1.frame_count = Some(3);
    reopened.write_to_dir(dir).unwrap();

    // Replay all segments through StreamReader, SliceReader, and read_frame_at.
    let final_manifest = Manifest::read_from_dir(dir).unwrap();
    let validating_deframer = make_deframer().with_validator(SizeValidator::new(4, 64 * 1024));
    let mut all_events_stream = Vec::new();
    let mut all_events_slice = Vec::new();
    let mut scratch = Vec::new();

    for (seg_idx, entry) in final_manifest.segments.iter().enumerate() {
        entry.verify_sealed_file(dir).unwrap();
        entry
            .verify_strategy(&validating_deframer, SCHEMA_GEN)
            .unwrap();
        let path = entry.file_path(dir);

        let mut stream_reader = StreamReader::new(
            BufReader::new(File::open(&path).unwrap()),
            validating_deframer,
        );
        let mut stream_receipts = Vec::new();
        while let Some(frame) = stream_reader.read_message_with_receipt().unwrap() {
            stream_receipts.push(frame.receipt);
            all_events_stream.push(flatbuffers::root::<&str>(frame.payload).unwrap().to_owned());
        }

        let raw_bytes = std::fs::read(&path).unwrap();
        let mut slice_reader = SliceReader::new(&raw_bytes, validating_deframer);
        let mut slice_receipts = Vec::new();
        while let Some(frame) = slice_reader.read_message_with_receipt().unwrap() {
            slice_receipts.push(frame.receipt);
            all_events_slice.push(flatbuffers::root::<&str>(frame.payload).unwrap().to_owned());
        }

        let expected_receipts = if seg_idx == 0 {
            &seg0_receipts
        } else {
            &seg1_receipts
        };
        assert_eq!(stream_receipts, slice_receipts);
        assert_eq!(&stream_receipts, expected_receipts);

        let mut seek_file = File::open(&path).unwrap();
        for expected in expected_receipts {
            let point = read_frame_at(
                &mut seek_file,
                &validating_deframer,
                expected.frame_start,
                &mut scratch,
            )
            .unwrap()
            .unwrap();
            assert_eq!(point.receipt, *expected);
        }
    }

    assert_eq!(all_events_stream, all_events_slice);
    assert_eq!(
        all_events_stream,
        vec![
            "0:segment-zero",
            "1:segment-zero",
            "2:segment-zero",
            "3:segment-one",
            "4:segment-one",
            "5:resumed-after-recovery",
        ]
    );

    // Damaging a SEALED segment must fail without truncating the file.
    OpenOptions::new()
        .append(true)
        .open(&seg0_path)
        .unwrap()
        .write_all(&[0xFF])
        .unwrap();
    let tampered_len = std::fs::metadata(&seg0_path).unwrap().len();
    let err = final_manifest
        .segment(0)
        .unwrap()
        .recover_segment_file(dir, make_deframer(), SCHEMA_GEN)
        .unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));
    assert_eq!(std::fs::metadata(&seg0_path).unwrap().len(), tampered_len);

    OpenOptions::new()
        .write(true)
        .open(&seg0_path)
        .unwrap()
        .set_len(tampered_len - 1)
        .unwrap();
    let mut raw = std::fs::read(&seg0_path).unwrap();
    let mid = raw.len() / 2;
    raw[mid] ^= 0x01;
    std::fs::write(&seg0_path, &raw).unwrap();
    let err = final_manifest
        .segment(0)
        .unwrap()
        .recover_segment_file(dir, make_deframer(), SCHEMA_GEN)
        .unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::ChecksumMismatch { .. }));

    // Corrupting the first frame's length header in a sealed segment (so frame
    // parsing fails early before EOF) must still surface as ChecksumMismatch
    // against the sealed segment's whole-file content_hash.
    raw[mid] ^= 0x01;
    raw[3] ^= 0x80;
    std::fs::write(&seg0_path, &raw).unwrap();
    let err = final_manifest
        .segment(0)
        .unwrap()
        .recover_segment_file(dir, make_deframer(), SCHEMA_GEN)
        .unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::ChecksumMismatch { .. }));

    let (file_len, file_hash) = compute_file_digest(&seg0_path).unwrap();
    assert_eq!(file_len, raw.len() as u64);
    assert_eq!(file_hash, compute_slice_digest(&raw));
    assert_eq!(MANIFEST_VERSION_V1, 1);
}

#[test]
fn multi_generation_segments_and_segment_removal_lifecycle() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();

    // Generation 1: write and seal segment 0 with plain framing and schema_generation = 1.
    let mut manifest = Manifest::new("palim-journal", FramingProfile::plain(), 1)
        .with_default_schema_id("palim.scrollback.v1");
    let seg0_path = manifest
        .add_active_segment_default_name(0)
        .unwrap()
        .file_path(dir);
    write_segment(&seg0_path, DefaultFramer, &["0:gen1-seg0"]);
    let seg0 = manifest.seal_segment_file(dir, 0).unwrap();
    seg0.sequence_range = Some(SequenceRange::new(0, 0).unwrap());
    seg0.frame_count = Some(1);
    // Re-sealing an already-sealed segment is rejected rather than silently re-stamping.
    let re_seal = manifest.seal_segment_file(dir, 0).unwrap_err();
    assert!(matches!(re_seal.kind(), ErrorKind::InvalidFrame { .. }));

    // Upgrade manifest defaults to schema_generation = 2 and open segment 1.
    manifest.default_schema_generation = 2;
    manifest.default_schema_id = "palim.scrollback.v2".to_owned();
    let seg1_path = manifest
        .add_active_segment_default_name(1)
        .unwrap()
        .file_path(dir);
    write_segment(&seg1_path, DefaultFramer, &["1:gen2-seg1"]);
    manifest.write_to_dir(dir).unwrap();

    // Homogeneous `verify_strategy` rejects a mixed-generation segment set so a
    // single-strategy reader cannot accidentally mis-read an older segment, while
    // `verify_defaults` + per-segment `recover_segment_file` validates each generation.
    let loaded = Manifest::read_from_dir(dir).unwrap();
    assert!(loaded
        .verify_strategy("palim-journal", &DefaultDeframer::new(), 2)
        .is_err());
    loaded
        .verify_defaults("palim-journal", &DefaultDeframer::new(), 2)
        .unwrap();
    assert!(loaded
        .segment(0)
        .unwrap()
        .recover_segment_file(dir, DefaultDeframer::new(), 2)
        .is_err());
    let r0 = loaded
        .segment(0)
        .unwrap()
        .recover_segment_file(dir, DefaultDeframer::new(), 1)
        .unwrap();
    assert_eq!(r0.frames, 1);
    let r1 = loaded
        .segment(1)
        .unwrap()
        .recover_segment_file(dir, DefaultDeframer::new(), 2)
        .unwrap();
    assert_eq!(r1.frames, 1);

    // Retire oldest sealed segment via remove_segment (budget enforcement pattern).
    let mut updated = loaded;
    let removed = updated.remove_segment(0).expect("segment 0 present");
    assert_eq!(removed.segment_id, 0);
    assert!(updated.remove_segment(0).is_none());
    updated.write_to_dir(dir).unwrap();
    std::fs::remove_file(removed.file_path(dir)).unwrap();
    sync_dir(dir).unwrap();

    let after_retire = Manifest::read_from_dir(dir).unwrap();
    assert_eq!(after_retire.segments.len(), 1);
    assert_eq!(after_retire.segments[0].segment_id, 1);
}
