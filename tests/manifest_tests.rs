//! Fault-injection, crash-recovery, and integration tests for `flatstream::manifest`.

use flatbuffers::FlatBufferBuilder;
use flatstream::{
    compute_file_digest, compute_slice_digest, read_frame_at, ChecksumAlgoId, DeframerExt, Error,
    ErrorKind, FrameReceipt, FramingProfile, HasFramingProfile, Manifest, RecoveryEnd, Result,
    SegmentEntry, SegmentState, SliceReader, StreamReader, StreamSerialize, StreamWriter,
    TableRootValidator, Validator, FRAMING_GENERATION_V2, MANIFEST_CRC_DOMAIN, MANIFEST_FILE_NAME,
    MANIFEST_TEMP_FILE_NAME, MANIFEST_VERSION_V1,
};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Seek, SeekFrom, Write};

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

struct JournalEvent<'a> {
    seq: u64,
    text: &'a str,
}

impl StreamSerialize for JournalEvent<'_> {
    fn serialize<A: flatbuffers::Allocator>(
        &self,
        builder: &mut FlatBufferBuilder<A>,
    ) -> Result<()> {
        let s = builder.create_string(&format!("{}:{}", self.seq, self.text));
        let start = builder.start_table();
        builder.push_slot_always(4, s);
        let root = builder.end_table(start);
        builder.finish(root, None);
        Ok(())
    }
}

fn decode_event_text(payload: &[u8]) -> String {
    TableRootValidator::new().validate(payload).unwrap();
    let root = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
    let vtable = (root as isize
        - i32::from_le_bytes(payload[root..root + 4].try_into().unwrap()) as isize)
        as usize;
    let field_off =
        u16::from_le_bytes(payload[vtable + 4..vtable + 6].try_into().unwrap()) as usize;
    let str_ref = root + field_off;
    let str_pos =
        str_ref + u32::from_le_bytes(payload[str_ref..str_ref + 4].try_into().unwrap()) as usize;
    let str_len = u32::from_le_bytes(payload[str_pos..str_pos + 4].try_into().unwrap()) as usize;
    std::str::from_utf8(&payload[str_pos + 4..str_pos + 4 + str_len])
        .unwrap()
        .to_owned()
}

#[test]
fn durable_manifest_round_trip_and_atomic_updates() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();

    let mut manifest = Manifest::new("palim-journal", FramingProfile::plain(), 1)
        .with_default_schema_id("palim.scrollback.v1");
    manifest
        .add_active_segment_default_name(0)
        .unwrap()
        .set_sequence_range(0, 127)
        .unwrap()
        .set_frame_count(4)
        .set_metadata(b"meta-0".to_vec());

    manifest.write_to_dir(dir).unwrap();
    assert!(dir.join(MANIFEST_FILE_NAME).exists());
    assert!(!dir.join(MANIFEST_TEMP_FILE_NAME).exists());
    assert_eq!(Manifest::read_from_dir(dir).unwrap(), manifest);

    let updated = Manifest::update_in_dir(dir, |m| {
        m.seal_segment(0, 2048, 0x1234_5678)?;
        m.add_active_segment_default_name(1)?
            .set_sequence_range(128, 255)?
            .set_frame_count(4);
        Ok(())
    })
    .unwrap();

    assert!(!dir.join(MANIFEST_TEMP_FILE_NAME).exists());
    assert_eq!(updated.segments.len(), 2);
    assert_eq!(
        updated.segment(0).unwrap().state,
        SegmentState::Sealed {
            byte_len: 2048,
            content_hash: 0x1234_5678,
        }
    );
    assert!(updated.segment(1).unwrap().is_active());
    assert_eq!(
        updated.segment(1).unwrap().sequence_range.unwrap().count(),
        Some(128)
    );
    assert_eq!(Manifest::read_from_dir(dir).unwrap(), updated);
}

#[test]
fn simulated_crash_with_leftover_or_corrupted_temp_file_preserves_committed_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();

    let mut committed = Manifest::new("telemetry-journal", FramingProfile::plain(), 1);
    committed.add_active_segment_default_name(0).unwrap();
    committed.write_to_dir(dir).unwrap();

    // Case 1: Leftover valid MANIFEST.tmp from a crash before rename.
    let mut uncommitted = committed.clone();
    uncommitted.add_active_segment_default_name(1).unwrap();
    std::fs::write(Manifest::temp_path(dir), uncommitted.encode().unwrap()).unwrap();
    assert_eq!(Manifest::read_from_dir(dir).unwrap(), committed);
    assert_eq!(Manifest::recover_dir(dir).unwrap(), committed);
    assert!(!Manifest::temp_path(dir).exists());

    // Case 2: Corrupted MANIFEST.tmp alongside intact MANIFEST.
    std::fs::write(Manifest::temp_path(dir), b"corrupted partial tmp bytes").unwrap();
    assert_eq!(Manifest::read_from_dir(dir).unwrap(), committed);

    let after_update = Manifest::update_in_dir(dir, |m| {
        m.add_active_segment_default_name(1)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(after_update.segments.len(), 2);
    assert!(!Manifest::temp_path(dir).exists());

    // Case 3: Failed mutation callback leaves committed manifest untouched.
    let err = Manifest::update_in_dir(dir, |m| {
        m.add_active_segment_default_name(2)?;
        Err(Error::invalid_frame("simulated abort before commit"))
    })
    .unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));
    assert_eq!(Manifest::read_from_dir(dir).unwrap(), after_update);
    assert!(!Manifest::temp_path(dir).exists());

    // Case 4: Orphan MANIFEST.tmp when no committed MANIFEST exists yet.
    let fresh = tempfile::tempdir().unwrap();
    std::fs::write(Manifest::temp_path(fresh.path()), b"uncommitted tmp").unwrap();
    let err = Manifest::recover_dir(fresh.path()).unwrap_err();
    assert!(
        matches!(err.kind(), ErrorKind::Io(io_err) if io_err.kind() == std::io::ErrorKind::NotFound)
    );
    assert!(!Manifest::temp_path(fresh.path()).exists());
}

#[test]
fn truncated_and_corrupted_on_disk_manifests_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let manifest_path = Manifest::manifest_path(dir);

    let mut manifest = Manifest::new("journal-app", FramingProfile::plain(), 2)
        .with_default_schema_id("events.v2");
    manifest
        .add_active_segment_default_name(0)
        .unwrap()
        .set_sequence_range(10, 20)
        .unwrap()
        .set_metadata(vec![1, 2, 3, 4]);
    let full_bytes = manifest.encode().unwrap();

    for cut in 0..full_bytes.len() {
        std::fs::write(&manifest_path, &full_bytes[..cut]).unwrap();
        assert!(matches!(
            Manifest::read_from_dir(dir).unwrap_err().kind(),
            ErrorKind::UnexpectedEof
        ));
    }

    for pos in [
        0usize,
        2,
        4,
        5,
        8,
        11,
        12,
        full_bytes.len() / 2,
        full_bytes.len() - 1,
    ] {
        let mut bad = full_bytes.clone();
        bad[pos] ^= 0x01;
        std::fs::write(&manifest_path, &bad).unwrap();
        assert!(matches!(
            Manifest::read_from_dir(dir).unwrap_err().kind(),
            ErrorKind::ChecksumMismatch { .. }
        ));
    }
}

#[test]
fn explicit_validation_rejects_wrong_framing_checksum_schema_and_filenames() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();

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
            loaded.validate_for(app, prof, gen).unwrap_err().kind(),
            ErrorKind::InvalidFrame { .. }
        ));
    }

    // Signed on-disk manifest with unknown framing generation (offset 27..29).
    let mut future_framing = valid_bytes.clone();
    future_framing[27..29].copy_from_slice(&99u16.to_le_bytes());
    std::fs::write(
        Manifest::manifest_path(dir),
        resign_manifest_bytes(future_framing),
    )
    .unwrap();
    assert!(matches!(
        Manifest::read_from_dir(dir).unwrap_err().kind(),
        ErrorKind::InvalidFrame { .. }
    ));

    // Signed on-disk manifest with mismatched checksum_width (XXH3-64 with width 4).
    let mut bad_width = valid_bytes;
    bad_width[27..29].copy_from_slice(&FRAMING_GENERATION_V2.to_le_bytes());
    bad_width[29] = ChecksumAlgoId::XxHash64.id();
    bad_width[30] = 4;
    std::fs::write(
        Manifest::manifest_path(dir),
        resign_manifest_bytes(bad_width),
    )
    .unwrap();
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
        std::fs::write(Manifest::manifest_path(dir), resign_manifest_bytes(raw)).unwrap();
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
    std::fs::write(
        Manifest::manifest_path(dir),
        resign_manifest_bytes(raw_bad_name),
    )
    .unwrap();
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
    let mut seg0_receipts: Vec<FrameReceipt> = Vec::new();
    {
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&seg0_path)
            .unwrap();
        let mut writer = StreamWriter::new(BufWriter::new(file), framer);
        for seq in 0..3u64 {
            seg0_receipts.push(
                writer
                    .write_with_receipt(&JournalEvent {
                        seq,
                        text: "segment-zero",
                    })
                    .unwrap(),
            );
        }
        assert_eq!(
            writer.sync_all().unwrap(),
            seg0_receipts.last().unwrap().end()
        );
    }

    manifest
        .seal_segment_file(dir, 0)
        .unwrap()
        .set_sequence_range(0, 2)
        .unwrap()
        .set_frame_count(3);
    let seg1_path = manifest
        .add_active_segment_default_name(1)
        .unwrap()
        .file_path(dir);
    manifest.write_to_dir(dir).unwrap();

    // Write 2 intact frames to active segment 1, then append a torn frame and stale MANIFEST.tmp.
    let mut seg1_receipts: Vec<FrameReceipt> = Vec::new();
    let seg1_intact_len = {
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&seg1_path)
            .unwrap();
        let mut writer = StreamWriter::new(BufWriter::new(file), framer);
        for seq in 3..5u64 {
            seg1_receipts.push(
                writer
                    .write_with_receipt(&JournalEvent {
                        seq,
                        text: "segment-one",
                    })
                    .unwrap(),
            );
        }
        writer.sync_all().unwrap()
    };
    {
        let mut file = OpenOptions::new().append(true).open(&seg1_path).unwrap();
        file.write_all(&[64, 0, 0, 0, 0xAA, 0xBB]).unwrap();
        file.sync_all().unwrap();
    }
    std::fs::write(Manifest::temp_path(dir), b"interrupted manifest write").unwrap();

    // Reopen and recover via the manifest contract.
    let mut reopened = Manifest::recover_dir(dir).unwrap();
    assert!(!Manifest::temp_path(dir).exists());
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
            .write_with_receipt(&JournalEvent {
                seq: 5,
                text: "resumed-after-recovery",
            })
            .unwrap();
        assert_eq!(receipt.frame_start, seg1_intact_len);
        seg1_receipts.push(receipt);
        writer.sync_all().unwrap();
    }

    reopened
        .seal_segment_file(dir, 1)
        .unwrap()
        .set_sequence_range(3, 5)
        .unwrap()
        .set_frame_count(3);
    reopened.write_to_dir(dir).unwrap();

    // Replay all segments through StreamReader, SliceReader, and read_frame_at.
    let final_manifest = Manifest::read_from_dir(dir).unwrap();
    final_manifest.verify_sealed_files(dir).unwrap();

    let validating_deframer = make_deframer().with_validator(TableRootValidator::new());
    let mut all_events_stream = Vec::new();
    let mut all_events_slice = Vec::new();
    let mut scratch = Vec::new();

    for (seg_idx, entry) in final_manifest.segments.iter().enumerate() {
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
            all_events_stream.push(decode_event_text(frame.payload));
        }

        let raw_bytes = std::fs::read(&path).unwrap();
        entry.verify_sealed_bytes(&raw_bytes).unwrap();
        let mut slice_reader = SliceReader::new(&raw_bytes, validating_deframer);
        let mut slice_receipts = Vec::new();
        while let Some(frame) = slice_reader.read_message_with_receipt().unwrap() {
            slice_receipts.push(frame.receipt);
            all_events_slice.push(decode_event_text(frame.payload));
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

    let (file_len, file_hash) = compute_file_digest(&seg0_path).unwrap();
    assert_eq!(file_len, raw.len() as u64);
    assert_eq!(file_hash, compute_slice_digest(&raw));
    assert_eq!(MANIFEST_VERSION_V1, 1);
}
