//! Fault-injection, crash-recovery, and integration tests for `flatstream::manifest`.

use flatbuffers::FlatBufferBuilder;
use flatstream::{
    compute_file_digest, compute_slice_digest, read_frame_at, ChecksumAlgoId, DeframerExt, Error,
    ErrorKind, FrameReceipt, FramingProfile, Manifest, RecoveryEnd, Result, SegmentEntry,
    SegmentState, SliceReader, StreamReader, StreamSerialize, StreamWriter, TableRootValidator,
    Validator, FRAMING_GENERATION_V2, MANIFEST_CRC_DOMAIN, MANIFEST_FILE_NAME,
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
        let payload_text = format!("{}:{}", self.seq, self.text);
        let s = builder.create_string(&payload_text);
        let start = builder.start_table();
        builder.push_slot_always(4, s);
        let root = builder.end_table(start);
        builder.finish(root, None);
        Ok(())
    }
}

fn decode_event_text(payload: &[u8]) -> String {
    TableRootValidator::new()
        .validate(payload)
        .expect("verified table");
    // Read root table slot 4 string:
    let root_offset = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
    let vtable_rel = i32::from_le_bytes(payload[root_offset..root_offset + 4].try_into().unwrap());
    let vtable_pos = (root_offset as isize - vtable_rel as isize) as usize;
    let field_off =
        u16::from_le_bytes(payload[vtable_pos + 4..vtable_pos + 6].try_into().unwrap()) as usize;
    let str_ref_pos = root_offset + field_off;
    let str_rel =
        u32::from_le_bytes(payload[str_ref_pos..str_ref_pos + 4].try_into().unwrap()) as usize;
    let str_pos = str_ref_pos + str_rel;
    let str_len = u32::from_le_bytes(payload[str_pos..str_pos + 4].try_into().unwrap()) as usize;
    std::str::from_utf8(&payload[str_pos + 4..str_pos + 4 + str_len])
        .expect("utf8")
        .to_owned()
}

#[test]
fn durable_manifest_round_trip_and_atomic_updates() {
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path();

    let mut manifest = Manifest::new("palim-journal", FramingProfile::plain(), 1)
        .with_default_schema_id("palim.scrollback.v1");
    manifest
        .add_active_segment_default_name(0)
        .expect("add seg 0")
        .set_sequence_range(0, 127)
        .expect("seq range")
        .set_frame_count(4)
        .set_metadata(b"meta-0".to_vec());

    manifest.write_to_dir(dir).expect("write_to_dir");
    assert!(dir.join(MANIFEST_FILE_NAME).exists());
    assert!(
        !dir.join(MANIFEST_TEMP_FILE_NAME).exists(),
        "atomic rename must consume MANIFEST.tmp"
    );

    let loaded = Manifest::read_from_dir(dir).expect("read_from_dir");
    assert_eq!(loaded, manifest);

    // Atomic in-place update: seal segment 0 and add active segment 1.
    let updated = Manifest::update_in_dir(dir, |m| {
        m.seal_segment(0, 2048, 0x1234_5678)?;
        m.add_active_segment_default_name(1)?
            .set_sequence_range(128, 255)?
            .set_frame_count(4);
        Ok(())
    })
    .expect("update_in_dir");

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
    assert_eq!(Manifest::read_from_dir(dir).expect("re-read"), updated);
}

#[test]
fn simulated_crash_with_leftover_or_corrupted_temp_file_preserves_committed_manifest() {
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path();

    let mut committed = Manifest::new("telemetry-journal", FramingProfile::plain(), 1);
    committed
        .add_active_segment_default_name(0)
        .expect("add seg 0");
    committed
        .write_to_dir(dir)
        .expect("commit initial manifest");

    // Case 1: Leftover valid MANIFEST.tmp from a crash after tmp sync_all but
    // before std::fs::rename.
    let mut uncommitted = committed.clone();
    uncommitted
        .add_active_segment_default_name(1)
        .expect("add seg 1");
    std::fs::write(
        Manifest::temp_path(dir),
        uncommitted.encode().expect("encode uncommitted"),
    )
    .expect("write leftover tmp");
    assert!(Manifest::temp_path(dir).exists());

    // Reading directly must observe the committed manifest, not MANIFEST.tmp.
    assert_eq!(
        Manifest::read_from_dir(dir).expect("read committed"),
        committed
    );

    // Recovery cleans up MANIFEST.tmp and returns the committed manifest.
    let recovered = Manifest::recover_dir(dir).expect("recover_dir");
    assert_eq!(recovered, committed);
    assert!(
        !Manifest::temp_path(dir).exists(),
        "recover_dir must remove stale MANIFEST.tmp"
    );

    // Case 2: Corrupted / truncated MANIFEST.tmp alongside intact MANIFEST.
    std::fs::write(Manifest::temp_path(dir), b"corrupted partial tmp bytes")
        .expect("write corrupt tmp");
    assert_eq!(
        Manifest::read_from_dir(dir).expect("read committed ignoring corrupt tmp"),
        committed
    );

    // A subsequent durable update overwrites the corrupted temp file cleanly.
    let after_update = Manifest::update_in_dir(dir, |m| {
        m.add_active_segment_default_name(1)?;
        Ok(())
    })
    .expect("update overwrites corrupt tmp");
    assert_eq!(after_update.segments.len(), 2);
    assert!(!Manifest::temp_path(dir).exists());

    // Case 3: Failed mutation callback or validation error in update_in_dir
    // must leave the committed manifest untouched on disk.
    let err = Manifest::update_in_dir(dir, |m| {
        m.add_active_segment_default_name(2)?;
        Err(Error::invalid_frame("simulated abort before commit"))
    })
    .unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));
    assert_eq!(
        Manifest::read_from_dir(dir).expect("committed state intact"),
        after_update
    );
    assert!(!Manifest::temp_path(dir).exists());

    // Case 4: Crash during initial journal creation before any MANIFEST was
    // ever renamed into place (only MANIFEST.tmp exists).
    let fresh = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        Manifest::temp_path(fresh.path()),
        b"uncommitted initial tmp",
    )
    .expect("write orphan tmp");
    let err = Manifest::recover_dir(fresh.path()).unwrap_err();
    assert!(
        matches!(err.kind(), ErrorKind::Io(io_err) if io_err.kind() == std::io::ErrorKind::NotFound)
    );
    assert!(
        !Manifest::temp_path(fresh.path()).exists(),
        "orphan MANIFEST.tmp must be cleaned up"
    );
}

#[test]
fn truncated_and_corrupted_on_disk_manifests_are_rejected() {
    let temp = tempfile::tempdir().expect("tempdir");
    let manifest_path = Manifest::manifest_path(temp.path());

    let mut manifest = Manifest::new("journal-app", FramingProfile::plain(), 2)
        .with_default_schema_id("events.v2");
    manifest
        .add_active_segment_default_name(0)
        .expect("seg 0")
        .set_sequence_range(10, 20)
        .expect("range")
        .set_metadata(vec![1, 2, 3, 4]);
    let full_bytes = manifest.encode().expect("encode");

    // Every truncation length 0..full_bytes.len() on disk must fail with UnexpectedEof.
    for cut in 0..full_bytes.len() {
        std::fs::write(&manifest_path, &full_bytes[..cut]).expect("write truncated");
        let err = Manifest::read_from(&manifest_path).unwrap_err();
        assert!(
            matches!(err.kind(), ErrorKind::UnexpectedEof),
            "on-disk truncation at {cut}/{} returned {:?}, expected UnexpectedEof",
            full_bytes.len(),
            err.kind()
        );
    }

    // Corrupting any header, total_byte_len (4..8), header CRC (8..12), body,
    // or trailing CRC byte on disk must fail with ChecksumMismatch.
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
        std::fs::write(&manifest_path, &bad).expect("write corrupted");
        let err = Manifest::read_from(&manifest_path).unwrap_err();
        assert!(
            matches!(err.kind(), ErrorKind::ChecksumMismatch { .. }),
            "on-disk corruption at {pos} returned {:?}, expected ChecksumMismatch",
            err.kind()
        );
    }
}

#[test]
fn explicit_validation_rejects_wrong_framing_checksum_schema_and_filenames() {
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path();

    let mut manifest = Manifest::new("palim-journal", FramingProfile::plain(), 1);
    manifest.add_active_segment_default_name(0).expect("seg 0");
    manifest.write_to_dir(dir).expect("write");

    let loaded = Manifest::read_from_dir(dir).expect("read");
    let valid_bytes = loaded.encode().expect("encode valid");

    // 1. Wrong application id -> rejected before constructing any reader.
    let err = loaded
        .validate_for("other-app", FramingProfile::plain(), 1)
        .unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));

    // 2. Wrong framing/checksum profile (expecting CRC-32 on a plain stream) -> rejected.
    let err = loaded
        .validate_for("palim-journal", FramingProfile::crc32(), 1)
        .unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));

    // 3. Wrong schema generation -> rejected.
    let err = loaded
        .validate_for("palim-journal", FramingProfile::plain(), 2)
        .unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));

    // 4. Signed on-disk manifest with unknown framing generation (e.g. v99).
    // Header is 12B, app_id_len is 2B (13), app_id is 13B -> default_framing starts at offset 27.
    let mut future_framing = valid_bytes.clone();
    future_framing[27..29].copy_from_slice(&99u16.to_le_bytes());
    std::fs::write(
        Manifest::manifest_path(dir),
        resign_manifest_bytes(future_framing),
    )
    .expect("write future framing");
    let err = Manifest::read_from_dir(dir).unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));

    // 5. Signed on-disk manifest with mismatched checksum_width (e.g. XXH3-64 with width 4).
    let mut bad_width = valid_bytes.clone();
    bad_width[27..29].copy_from_slice(&FRAMING_GENERATION_V2.to_le_bytes());
    bad_width[29] = ChecksumAlgoId::XxHash64.id();
    bad_width[30] = 4;
    std::fs::write(
        Manifest::manifest_path(dir),
        resign_manifest_bytes(bad_width),
    )
    .expect("write bad width");
    let err = Manifest::read_from_dir(dir).unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));

    // 6. Signed on-disk manifest with duplicate segment file_name (exact and case-insensitive).
    let mut two_seg = loaded.clone();
    two_seg.add_active_segment_default_name(1).expect("seg 1");
    for dup_target in [b"00000000.seg", b"00000000.SEG"] {
        let mut raw = two_seg.encode().expect("encode two_seg");
        let needle = b"00000001.seg";
        let pos = raw
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("find second segment name");
        raw[pos..pos + needle.len()].copy_from_slice(dup_target);
        std::fs::write(Manifest::manifest_path(dir), resign_manifest_bytes(raw))
            .expect("write dup_files");
        let err = Manifest::read_from_dir(dir).unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));
    }

    // 7. Signed on-disk manifest with path-traversal segment file_name.
    let mut one_seg_13 = Manifest::new("palim-journal", FramingProfile::plain(), 1);
    one_seg_13
        .add_active_segment(0, "000000000.seg")
        .expect("13-char name");
    let mut raw_bad_name = one_seg_13.encode().expect("encode one_seg_13");
    let needle = b"000000000.seg";
    let pos = raw_bad_name
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("find segment name");
    raw_bad_name[pos..pos + needle.len()].copy_from_slice(b"../escape.seg");
    std::fs::write(
        Manifest::manifest_path(dir),
        resign_manifest_bytes(raw_bad_name),
    )
    .expect("write bad_name");
    let err = Manifest::read_from_dir(dir).unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));

    // 8. Pre-open validation in seal_segment_file rejects an invalid mutated file_name
    //    before opening any path on disk, and case-insensitive MANIFEST collisions are rejected.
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
    let err = mutated.seal_segment_file(dir, 0).unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));
}

#[test]
fn end_to_end_integration_with_writer_reader_slice_reader_and_recover_file() {
    let temp = tempfile::tempdir().expect("tempdir");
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

    let profile = FramingProfile::from_strategy(&framer);

    // 1. Initialize manifest with active segment 0.
    let mut manifest =
        Manifest::new(APP_ID, profile, SCHEMA_GEN).with_default_schema_id("palim.scrollback.v1");
    let seg0_path = manifest
        .add_active_segment_default_name(0)
        .expect("add seg 0")
        .file_path(dir);
    manifest.write_to_dir(dir).expect("write initial manifest");

    // 2. Write 3 frames to segment 0 and seal it.
    let mut seg0_receipts: Vec<FrameReceipt> = Vec::new();
    {
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&seg0_path)
            .expect("create seg 0");
        let mut writer = StreamWriter::new(BufWriter::new(file), framer);
        for seq in 0..3u64 {
            let receipt = writer
                .write_with_receipt(&JournalEvent {
                    seq,
                    text: "segment-zero",
                })
                .expect("write seg 0 frame");
            seg0_receipts.push(receipt);
        }
        let watermark = writer.sync_all().expect("sync_all seg 0");
        assert_eq!(watermark, seg0_receipts.last().unwrap().end());
    }

    // Seal segment 0 and open active segment 1 in one atomic manifest update.
    manifest
        .seal_segment_file(dir, 0)
        .expect("seal seg 0")
        .set_sequence_range(0, 2)
        .expect("seq 0..=2")
        .set_frame_count(3);
    let seg1_path = manifest
        .add_active_segment_default_name(1)
        .expect("add seg 1")
        .file_path(dir);
    manifest
        .write_to_dir(dir)
        .expect("commit sealed seg 0 + active seg 1");

    // 3. Write 2 intact frames to active segment 1, then append a torn frame
    //    AND leave a stale MANIFEST.tmp to simulate a mid-append crash.
    let mut seg1_receipts: Vec<FrameReceipt> = Vec::new();
    let seg1_intact_len: u64;
    {
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&seg1_path)
            .expect("create seg 1");
        let mut writer = StreamWriter::new(BufWriter::new(file), framer);
        for seq in 3..5u64 {
            let receipt = writer
                .write_with_receipt(&JournalEvent {
                    seq,
                    text: "segment-one",
                })
                .expect("write seg 1 frame");
            seg1_receipts.push(receipt);
        }
        seg1_intact_len = writer.sync_all().expect("sync_all seg 1");
    }
    {
        let mut file = OpenOptions::new()
            .append(true)
            .open(&seg1_path)
            .expect("open seg 1 for torn tail");
        // Write a 4-byte length declaring 64 bytes, followed by only 2 bytes.
        file.write_all(&[64, 0, 0, 0, 0xAA, 0xBB])
            .expect("write torn frame");
        file.sync_all().expect("sync torn tail");
    }
    std::fs::write(Manifest::temp_path(dir), b"interrupted manifest write")
        .expect("write stale tmp");

    // 4. Reopen and recover via the manifest contract.
    let mut reopened = Manifest::recover_dir(dir).expect("recover_dir");
    assert!(!Manifest::temp_path(dir).exists());
    reopened
        .verify_strategy(APP_ID, &make_deframer(), SCHEMA_GEN)
        .expect("verify_strategy before reading");

    // Wrong deframer or wrong schema_generation is rejected before touching any file.
    assert!(reopened
        .segment(0)
        .unwrap()
        .recover_segment_file(dir, make_deframer(), SCHEMA_GEN + 1)
        .is_err());

    let report0 = reopened
        .segment(0)
        .unwrap()
        .recover_segment_file(dir, make_deframer(), SCHEMA_GEN)
        .expect("recover sealed seg 0");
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
        .expect("recover active seg 1");
    assert_eq!(report1.end, RecoveryEnd::TornTail);
    assert_eq!(report1.frames, 2);
    assert_eq!(report1.last_good_offset, seg1_intact_len);
    assert_eq!(
        std::fs::metadata(&seg1_path).expect("meta").len(),
        seg1_intact_len,
        "active segment torn tail must be truncated to last_good_offset"
    );

    // Resume appending frame 5 to repaired segment 1 at report1.last_good_offset,
    // then seal segment 1 in the manifest.
    {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&seg1_path)
            .expect("reopen repaired seg 1");
        file.seek(SeekFrom::Start(report1.last_good_offset))
            .expect("seek to repaired end");
        let mut writer = StreamWriter::new(BufWriter::new(file), framer)
            .with_start_offset(report1.last_good_offset)
            .expect("with_start_offset");
        let receipt = writer
            .write_with_receipt(&JournalEvent {
                seq: 5,
                text: "resumed-after-recovery",
            })
            .expect("append frame 5");
        assert_eq!(receipt.frame_start, seg1_intact_len);
        seg1_receipts.push(receipt);
        writer.sync_all().expect("sync_all");
    }

    reopened
        .seal_segment_file(dir, 1)
        .expect("seal seg 1")
        .set_sequence_range(3, 5)
        .expect("seq 3..=5")
        .set_frame_count(3);
    reopened.write_to_dir(dir).expect("commit sealed seg 1");

    // 5. Replay all segments through both StreamReader (Read) and SliceReader (&[u8]),
    //    plus point lookup via read_frame_at, asserting exact parity.
    let final_manifest = Manifest::read_from_dir(dir).expect("read final manifest");
    final_manifest
        .verify_sealed_files(dir)
        .expect("both sealed segments pass byte-length and content-hash checks");

    let validating_deframer = make_deframer().with_validator(TableRootValidator::new());
    let mut all_events_stream = Vec::new();
    let mut all_events_slice = Vec::new();
    let mut scratch = Vec::new();

    for (seg_idx, entry) in final_manifest.segments.iter().enumerate() {
        entry
            .verify_strategy(&validating_deframer, SCHEMA_GEN)
            .expect("verify validating deframer");
        let path = entry.file_path(dir);

        // StreamReader path
        let file = File::open(&path).expect("open seg");
        let mut stream_reader = StreamReader::new(BufReader::new(file), validating_deframer);
        let mut stream_receipts = Vec::new();
        while let Some(frame) = stream_reader.read_message_with_receipt().expect("read") {
            stream_receipts.push(frame.receipt);
            all_events_stream.push(decode_event_text(frame.payload));
        }

        // SliceReader path
        let raw_bytes = std::fs::read(&path).expect("read seg bytes");
        entry
            .verify_sealed_bytes(&raw_bytes)
            .expect("verify_sealed_bytes");
        let mut slice_reader = SliceReader::new(&raw_bytes, validating_deframer);
        let mut slice_receipts = Vec::new();
        while let Some(frame) = slice_reader
            .read_message_with_receipt()
            .expect("slice read")
        {
            slice_receipts.push(frame.receipt);
            all_events_slice.push(decode_event_text(frame.payload));
        }

        assert_eq!(stream_receipts, slice_receipts);
        let expected_receipts = if seg_idx == 0 {
            &seg0_receipts
        } else {
            &seg1_receipts
        };
        assert_eq!(&stream_receipts, expected_receipts);

        // Point lookup via read_frame_at for each indexed receipt
        let mut seek_file = File::open(&path).expect("open for point read");
        for expected in expected_receipts {
            let point = read_frame_at(
                &mut seek_file,
                &validating_deframer,
                expected.frame_start,
                &mut scratch,
            )
            .expect("read_frame_at")
            .expect("frame present");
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

    // 6. Damaging a SEALED segment (either appending a torn byte or flipping an
    //    interior byte) must be rejected and must NEVER truncate the sealed file.
    {
        let mut f = OpenOptions::new().append(true).open(&seg0_path).unwrap();
        f.write_all(&[0xFF]).unwrap();
    }
    let tampered_len = std::fs::metadata(&seg0_path).unwrap().len();
    let err = final_manifest
        .segment(0)
        .unwrap()
        .recover_segment_file(dir, make_deframer(), SCHEMA_GEN)
        .unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));
    assert_eq!(
        std::fs::metadata(&seg0_path).unwrap().len(),
        tampered_len,
        "sealed segment must never be truncated on failure"
    );

    // Restore length, then flip one byte inside sealed segment 0 -> ChecksumMismatch.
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

    // Verify compute_file_digest and compute_slice_digest agree.
    let (file_len, file_hash) = compute_file_digest(&seg0_path).unwrap();
    assert_eq!(file_len, raw.len() as u64);
    assert_eq!(file_hash, compute_slice_digest(&raw));
    assert_eq!(MANIFEST_VERSION_V1, 1);
}
