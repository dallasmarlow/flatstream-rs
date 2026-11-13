//! Fault-injection, crash-recovery, and integration tests for `flatstream::manifest`.

use flatstream::manifest::{
    compute_file_digest, compute_slice_digest, sync_dir, DigestWriter, SegmentDigest,
    FRAMING_GENERATION_V2, MANIFEST_CRC_DOMAIN, MANIFEST_FILE_NAME, MANIFEST_TEMP_FILE_NAME,
    MANIFEST_VERSION_V1,
};
use flatstream::{
    read_frame_at, ChecksumAlgoId, CompositeValidator, DefaultDeframer, DefaultFramer, DeframerExt,
    Error, ErrorKind, FrameReceipt, Framer, FramerExt, FramingProfile, HasFramingProfile, Manifest,
    RecoveryEnd, SegmentEntry, SequenceRange, SizeValidator, SliceReader, StreamReader,
    StreamWriter,
};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, IoSlice, Seek, SeekFrom, Write};
use std::path::Path;

fn plain_profile() -> FramingProfile {
    FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::None, 0)
}

fn crc32_profile() -> FramingProfile {
    FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::Crc32, 4)
}

fn seg_name(id: u64) -> String {
    format!("{id:08}.seg")
}

fn is_managed_seg_file(name: &str) -> bool {
    name.len() == 12 && name.ends_with(".seg") && name[..8].bytes().all(|b| b.is_ascii_hexdigit())
}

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

fn create_empty_segment(dir: &Path, id: u64) -> (String, std::path::PathBuf, File) {
    let name = seg_name(id);
    let path = dir.join(&name);
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .unwrap();
    file.sync_all().unwrap();
    (name, path, file)
}

fn write_segment_with_digest<F: Framer>(
    file: File,
    framer: F,
    messages: &[&str],
) -> (Vec<FrameReceipt>, u64, u64) {
    let mut writer = StreamWriter::new(BufWriter::new(DigestWriter::new(file)), framer);
    let receipts: Vec<_> = messages
        .iter()
        .map(|msg| writer.write_with_receipt(msg).unwrap())
        .collect();
    let watermark = writer.sync_all().unwrap();
    assert_eq!(watermark, receipts.last().unwrap().end());
    let buf_writer = writer.into_inner();
    let digest_writer = buf_writer.into_inner().unwrap();
    let (_, digest) = digest_writer.into_parts();
    assert_eq!(digest.byte_len(), watermark);
    (receipts, digest.byte_len(), digest.content_hash())
}

#[test]
fn durable_manifest_round_trip_atomic_updates_and_crash_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let manifest_path = dir.join(MANIFEST_FILE_NAME);
    let tmp_path = dir.join(MANIFEST_TEMP_FILE_NAME);

    let mut manifest = Manifest::new("palim-journal", plain_profile(), 1);
    manifest.default_schema_id = "palim.scrollback.v1".to_owned();
    let seg0 = manifest.add_active_segment(0, seg_name(0)).unwrap();
    seg0.sequence_range = Some(SequenceRange::new(0, 127).unwrap());
    seg0.frame_count = Some(4);
    seg0.metadata = b"meta-0".to_vec();

    manifest.write_to_dir(dir).unwrap();
    assert!(manifest_path.exists() && !tmp_path.exists());
    assert_eq!(Manifest::read_from_dir(dir).unwrap(), manifest);

    // Atomic RMW: seal segment 0 with content_hash, add segment 1 sealed without
    // content_hash, and add active segment 2.
    let mut updated = Manifest::read_from_dir(dir).unwrap();
    updated.seal_segment(0, 2048, Some(0x1234_5678)).unwrap();
    {
        let s1 = updated.add_active_segment(1, seg_name(1)).unwrap();
        s1.sequence_range = Some(SequenceRange::new(128, 255).unwrap());
        s1.frame_count = Some(4);
    }
    updated.seal_segment(1, 1024, None).unwrap();
    updated.add_active_segment(2, seg_name(2)).unwrap();
    updated.write_to_dir(dir).unwrap();

    assert!(!tmp_path.exists());
    let reread = Manifest::read_from_dir(dir).unwrap();
    assert_eq!(reread, updated);
    assert_eq!(reread.encode().unwrap(), updated.encode().unwrap());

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

    let mut manifest = Manifest::new("palim-journal", plain_profile(), 1);
    manifest.add_active_segment(0, seg_name(0)).unwrap();
    manifest.write_to_dir(dir).unwrap();

    let loaded = Manifest::read_from_dir(dir).unwrap();
    let valid_bytes = loaded.encode().unwrap();

    for (app, prof, gen) in [
        ("other-app", plain_profile(), 1),
        ("palim-journal", crc32_profile(), 1),
        ("palim-journal", plain_profile(), 2),
    ] {
        assert!(matches!(
            loaded.verify_strategy(app, &prof, gen).unwrap_err().kind(),
            ErrorKind::InvalidFrame { .. }
        ));
    }

    // Trailing bytes after declared `total_len` must surface as InvalidFrame
    // (length mismatch), not ChecksumMismatch.
    let mut trailing = valid_bytes.clone();
    trailing.push(0xAA);
    assert!(matches!(
        Manifest::decode(&trailing).unwrap_err().kind(),
        ErrorKind::InvalidFrame { .. }
    ));

    // Signed on-disk manifest with unknown framing generation (offset 27..29).
    let mut future_framing = valid_bytes.clone();
    future_framing[27..29].copy_from_slice(&99u16.to_le_bytes());
    std::fs::write(&manifest_path, resign_manifest_bytes(future_framing)).unwrap();
    assert!(matches!(
        Manifest::read_from_dir(dir).unwrap_err().kind(),
        ErrorKind::InvalidFrame { .. }
    ));

    // Signed on-disk manifest with mismatched checksum_width (XXH3-64 with width 4).
    let mut bad_width = valid_bytes.clone();
    bad_width[27..29].copy_from_slice(&FRAMING_GENERATION_V2.to_le_bytes());
    bad_width[29] = ChecksumAlgoId::XxHash64.id();
    bad_width[30] = 4;
    std::fs::write(&manifest_path, resign_manifest_bytes(bad_width)).unwrap();
    assert!(matches!(
        Manifest::read_from_dir(dir).unwrap_err().kind(),
        ErrorKind::InvalidFrame { .. }
    ));

    // Signed on-disk manifests testing `SegmentState` wire tags (`0 = Active`,
    // `1 = Sealed` len-only, `2 = Sealed` len + hash), unknown state tag `3`,
    // and reserved `entry_flags` bits `2..7` (MBZ).
    {
        let meta_offset = valid_bytes.len() - 8;
        let flags_offset = meta_offset - 1;
        let state_offset = flags_offset - 1;
        assert_eq!(valid_bytes[state_offset], 0);
        assert_eq!(valid_bytes[flags_offset], 0);

        let mut sealed_tag1 = loaded.clone();
        sealed_tag1.seal_segment(0, 512, None).unwrap();
        let tag1_bytes = sealed_tag1.encode().unwrap();
        assert_eq!(tag1_bytes[state_offset], 1);
        assert_eq!(tag1_bytes.len(), valid_bytes.len() + 8);
        assert_eq!(Manifest::decode(&tag1_bytes).unwrap(), sealed_tag1);

        let mut sealed_tag2 = loaded.clone();
        sealed_tag2.seal_segment(0, 512, Some(0xCBF4_3926)).unwrap();
        let tag2_bytes = sealed_tag2.encode().unwrap();
        assert_eq!(tag2_bytes[state_offset], 2);
        assert_eq!(tag2_bytes.len(), valid_bytes.len() + 16);
        assert_eq!(Manifest::decode(&tag2_bytes).unwrap(), sealed_tag2);

        let mut bad_state = valid_bytes.clone();
        bad_state[state_offset] = 3;
        assert!(matches!(
            Manifest::decode(&resign_manifest_bytes(bad_state))
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidFrame { .. }
        ));

        let mut bad_flags = valid_bytes.clone();
        bad_flags[flags_offset] = 1 << 2;
        assert!(matches!(
            Manifest::decode(&resign_manifest_bytes(bad_flags))
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidFrame { .. }
        ));
    }

    // Signed on-disk manifest with duplicate segment file_name (exact and case-insensitive).
    let mut two_seg = loaded.clone();
    two_seg.add_active_segment(1, seg_name(1)).unwrap();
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
    let mut one_seg_13 = Manifest::new("palim-journal", plain_profile(), 1);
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

    // Pre-open filename validation and case-insensitive MANIFEST collisions.
    let mut mutated = loaded;
    assert!(mutated.add_active_segment(1, "manifest").is_err());
    assert!(mutated.add_active_segment(1, "Manifest.tmp").is_err());
    assert!(mutated
        .add_segment(SegmentEntry::new_active(
            1,
            "00000000.SEG",
            plain_profile(),
            1
        ))
        .is_err());
    mutated.seal_segment(0, 0, Some(0)).unwrap();
    mutated.segments[0].file_name = "../escape.seg".to_owned();
    assert!(matches!(
        mutated.segments[0]
            .verify_sealed_file(dir)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidFrame { .. }
    ));
}

#[test]
fn digest_writer_rolling_hash_vectored_partial_writes_and_durable_stacking() {
    // 1. Single-call vectored write preservation through DigestWriter.
    struct OneCallVectoringSink {
        buf: Vec<u8>,
        scalar_calls: usize,
        vectored_calls: usize,
    }
    impl Write for OneCallVectoringSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.scalar_calls += 1;
            self.buf.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> std::io::Result<usize> {
            self.vectored_calls += 1;
            let mut n = 0;
            for b in bufs {
                self.buf.extend_from_slice(b);
                n += b.len();
            }
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let sink = OneCallVectoringSink {
        buf: Vec::new(),
        scalar_calls: 0,
        vectored_calls: 0,
    };
    let mut writer = StreamWriter::new(DigestWriter::new(sink), DefaultFramer);
    writer.write(&"vectored-0").unwrap();
    writer.write(&"vectored-1").unwrap();
    let dw = writer.into_inner();
    let (sink, digest) = dw.into_parts();
    assert_eq!(sink.scalar_calls, 0, "must not degrade to scalar writes");
    assert_eq!(sink.vectored_calls, 2, "one writev call per frame");
    assert_eq!(digest.byte_len(), sink.buf.len() as u64);
    assert_eq!(digest.content_hash(), compute_slice_digest(&sink.buf));

    // 2. Partial vectored writes across IoSlice boundaries hash exact accepted bytes.
    struct PartialVectoringSink {
        buf: Vec<u8>,
        max_step: usize,
    }
    impl Write for PartialVectoringSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let take = buf.len().min(self.max_step);
            self.buf.extend_from_slice(&buf[..take]);
            Ok(take)
        }
        fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> std::io::Result<usize> {
            let mut rem = self.max_step;
            let mut taken = 0usize;
            for slice in bufs {
                if rem == 0 {
                    break;
                }
                let n = slice.len().min(rem);
                self.buf.extend_from_slice(&slice[..n]);
                rem -= n;
                taken += n;
            }
            Ok(taken)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut dw = DigestWriter::new(PartialVectoringSink {
        buf: Vec::new(),
        max_step: 3,
    });
    let chunks: [&[u8]; 3] = [b"header", b"", b"-payload-across-boundaries"];
    let total_expected: usize = chunks.iter().map(|c| c.len()).sum();
    let mut written = 0usize;
    while written < total_expected {
        // Rebuild remaining IoSlices manually to force multiple partial write_vectored calls.
        let mut skip = written;
        let mut slices = Vec::new();
        for c in chunks {
            if skip >= c.len() {
                skip -= c.len();
            } else {
                slices.push(IoSlice::new(&c[skip..]));
                skip = 0;
            }
        }
        let n = dw.write_vectored(&slices).unwrap();
        assert!(n > 0 && n <= 3);
        written += n;
    }
    let (partial_sink, partial_digest) = dw.into_parts();
    assert_eq!(partial_sink.buf, b"header-payload-across-boundaries");
    assert_eq!(partial_digest.byte_len(), total_expected as u64);
    assert_eq!(
        partial_digest.content_hash(),
        compute_slice_digest(&partial_sink.buf)
    );

    // 3. Both BufWriter<DigestWriter<File>> and DigestWriter<BufWriter<File>>
    // forward Durable::{sync_data, sync_all} and yield identical file digests.
    let temp = tempfile::tempdir().unwrap();
    let path_a = temp.path().join("buf_over_digest.seg");
    let path_b = temp.path().join("digest_over_buf.seg");

    let digest_a = {
        let f = File::create(&path_a).unwrap();
        let mut w = StreamWriter::new(BufWriter::new(DigestWriter::new(f)), DefaultFramer);
        w.write(&"alpha").unwrap();
        w.sync_data().unwrap();
        w.write(&"beta").unwrap();
        w.sync_all().unwrap();
        let bw = w.into_inner();
        bw.into_inner().unwrap().into_parts().1
    };
    let digest_b = {
        let f = File::create(&path_b).unwrap();
        let mut w = StreamWriter::new(DigestWriter::new(BufWriter::new(f)), DefaultFramer);
        w.write(&"alpha").unwrap();
        w.sync_data().unwrap();
        w.write(&"beta").unwrap();
        w.sync_all().unwrap();
        let dw = w.into_inner();
        dw.into_parts().1
    };

    assert_eq!(digest_a, digest_b);
    assert_eq!(
        compute_file_digest(&path_a).unwrap(),
        (digest_a.byte_len(), digest_a.content_hash())
    );
    assert_eq!(
        compute_file_digest(&path_b).unwrap(),
        (digest_b.byte_len(), digest_b.content_hash())
    );

    // External caller resuming an Active segment via `SegmentDigest::from_parts` + `crc32()`.
    let resumed_seed = SegmentDigest::from_parts(digest_a.byte_len(), digest_a.crc32());
    assert_eq!(resumed_seed, digest_a);
    let f_append = OpenOptions::new().append(true).open(&path_a).unwrap();
    let mut resumed_writer = StreamWriter::new(
        DigestWriter::with_digest(BufWriter::new(f_append), resumed_seed),
        DefaultFramer,
    );
    resumed_writer.write(&"gamma").unwrap();
    resumed_writer.sync_all().unwrap();
    let resumed_digest = resumed_writer.into_inner().into_parts().1;
    assert_eq!(
        compute_file_digest(&path_a).unwrap(),
        (resumed_digest.byte_len(), resumed_digest.content_hash())
    );
    assert_eq!(resumed_digest.crc32() as u64, resumed_digest.content_hash());
}

#[test]
fn end_to_end_integration_with_digest_seal_optional_hash_and_single_pass_recovery() {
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

    let mut manifest = Manifest::new(APP_ID, framer.framing_profile(), SCHEMA_GEN);
    manifest.default_schema_id = "palim.scrollback.v1".to_owned();

    // Segment 0: Commit-Point Rule 1 (create empty file before publishing MANIFEST),
    // write 3 frames via DigestWriter, then seal with `Some(content_hash)`.
    let (seg0_name, seg0_path, seg0_file) = create_empty_segment(dir, 0);
    manifest.add_active_segment(0, seg0_name).unwrap();
    manifest.write_to_dir(dir).unwrap();
    let (seg0_receipts, seg0_len, seg0_hash) = write_segment_with_digest(
        seg0_file,
        framer,
        &["0:segment-zero", "1:segment-zero", "2:segment-zero"],
    );

    // Segment 1: rotate — create empty segment 1 on disk first, seal segment 0 with
    // `Some(seg0_hash)`, register segment 1, commit MANIFEST, write 2 frames, then
    // seal segment 1 with `content_hash: None` (fast length-only sealed contract).
    let (seg1_name, seg1_path, seg1_file) = create_empty_segment(dir, 1);
    {
        let seg0 = manifest.seal_segment(0, seg0_len, Some(seg0_hash)).unwrap();
        seg0.sequence_range = Some(SequenceRange::new(0, 2).unwrap());
        seg0.frame_count = Some(3);
    }
    manifest.add_active_segment(1, seg1_name).unwrap();
    manifest.write_to_dir(dir).unwrap();
    let (seg1_receipts, seg1_len, _) =
        write_segment_with_digest(seg1_file, framer, &["3:segment-one", "4:segment-one"]);

    // Segment 2: rotate — create empty segment 2 on disk, seal segment 1 with `None`,
    // register active segment 2, commit MANIFEST, write 2 intact frames + torn tail + stale MANIFEST.tmp.
    let (seg2_name, seg2_path, seg2_file) = create_empty_segment(dir, 2);
    {
        let seg1 = manifest.seal_segment(1, seg1_len, None).unwrap();
        seg1.sequence_range = Some(SequenceRange::new(3, 4).unwrap());
        seg1.frame_count = Some(2);
    }
    manifest.add_active_segment(2, seg2_name).unwrap();
    manifest.write_to_dir(dir).unwrap();

    let (mut seg2_receipts, seg2_intact_len, _) =
        write_segment_with_digest(seg2_file, framer, &["5:segment-two", "6:segment-two"]);
    {
        let mut file = OpenOptions::new().append(true).open(&seg2_path).unwrap();
        file.write_all(&[64, 0, 0, 0, 0xAA, 0xBB]).unwrap();
        file.sync_all().unwrap();
    }
    let seg2_torn_len = std::fs::metadata(&seg2_path).unwrap().len();
    std::fs::write(
        dir.join(MANIFEST_TEMP_FILE_NAME),
        b"interrupted manifest write",
    )
    .unwrap();

    // Reopen and verify strategy.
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

    // Visitor error propagation:
    // 1. On Sealed segment 0, visitor Err propagates immediately.
    let mut scratch = Vec::new();
    let sealed_visitor_err = reopened
        .segment(0)
        .unwrap()
        .recover_segment_file_with(dir, make_deframer(), SCHEMA_GEN, &mut scratch, |_| {
            Err(Error::from(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "sealed visitor abort",
            )))
        })
        .unwrap_err();
    assert!(
        matches!(sealed_visitor_err.kind(), ErrorKind::Io(e) if e.to_string().contains("sealed visitor abort"))
    );

    // 2. On Active segment 2 (which has a torn tail!), visitor Err — including
    // both `io::ErrorKind::UnexpectedEof` AND `flatstream::Error::unexpected_eof()` —
    // propagates intact and NEVER authorizes truncation of the segment file.
    let active_visitor_err = reopened
        .segment(2)
        .unwrap()
        .recover_segment_file_with(dir, make_deframer(), SCHEMA_GEN, &mut scratch, |_| {
            Err(Error::from(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "active visitor abort",
            )))
        })
        .unwrap_err();
    assert!(
        matches!(active_visitor_err.kind(), ErrorKind::Io(e) if e.to_string().contains("active visitor abort"))
    );
    let direct_eof_err = reopened
        .segment(2)
        .unwrap()
        .recover_segment_file_with(dir, make_deframer(), SCHEMA_GEN, &mut scratch, |_| {
            Err(Error::unexpected_eof())
        })
        .unwrap_err();
    assert!(matches!(direct_eof_err.kind(), ErrorKind::UnexpectedEof));
    assert_eq!(
        std::fs::metadata(&seg2_path).unwrap().len(),
        seg2_torn_len,
        "visitor error must never truncate an active segment"
    );

    // Single-pass recovery across all 3 segments reusing one scratch buffer.
    let mut recovered_events = Vec::new();
    let mut recovered_receipts: Vec<Vec<FrameReceipt>> = Vec::new();
    let mut scratch_cap_after_seg0 = 0usize;

    for entry in &reopened.segments {
        let mut seg_receipts = Vec::new();
        let report = entry
            .recover_segment_file_with(dir, make_deframer(), SCHEMA_GEN, &mut scratch, |frame| {
                seg_receipts.push(frame.receipt);
                recovered_events.push(flatbuffers::root::<&str>(frame.payload).unwrap().to_owned());
                Ok(())
            })
            .unwrap();
        match entry.segment_id {
            0 => {
                assert_eq!(report.end, RecoveryEnd::CleanEof);
                assert_eq!(report.frames, 3);
                assert_eq!(report.last_good_offset, seg0_len);
                scratch_cap_after_seg0 = scratch.capacity();
            }
            1 => {
                assert_eq!(report.end, RecoveryEnd::CleanEof);
                assert_eq!(report.frames, 2);
                assert_eq!(report.last_good_offset, seg1_len);
                assert_eq!(
                    scratch.capacity(),
                    scratch_cap_after_seg0,
                    "reused scratch must not reallocate on equal-sized frames"
                );
            }
            2 => {
                assert_eq!(report.end, RecoveryEnd::TornTail);
                assert_eq!(report.frames, 2);
                assert_eq!(report.last_good_offset, seg2_intact_len);
                assert_eq!(
                    std::fs::metadata(&seg2_path).unwrap().len(),
                    seg2_intact_len
                );
            }
            other => panic!("unexpected segment_id {other}"),
        }
        recovered_receipts.push(seg_receipts);
    }

    assert_eq!(recovered_receipts[0], seg0_receipts);
    assert_eq!(recovered_receipts[1], seg1_receipts);
    assert_eq!(recovered_receipts[2], seg2_receipts);

    // Resume appending frame 7 to repaired segment 2 via DigestWriter, then seal it.
    let seg2_final_len;
    {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&seg2_path)
            .unwrap();
        file.seek(SeekFrom::Start(seg2_intact_len)).unwrap();
        let mut writer = StreamWriter::new(BufWriter::new(file), &framer)
            .with_start_offset(seg2_intact_len)
            .unwrap();
        let receipt = writer
            .write_with_receipt(&"7:resumed-after-recovery")
            .unwrap();
        assert_eq!(receipt.frame_start, seg2_intact_len);
        seg2_receipts.push(receipt);
        seg2_final_len = writer.sync_all().unwrap();
    }
    let (_, seg2_full_hash) = compute_file_digest(&seg2_path).unwrap();
    {
        let seg2 = reopened
            .seal_segment(2, seg2_final_len, Some(seg2_full_hash))
            .unwrap();
        seg2.sequence_range = Some(SequenceRange::new(5, 7).unwrap());
        seg2.frame_count = Some(3);
    }
    reopened.write_to_dir(dir).unwrap();

    // Replay all segments through StreamReader, SliceReader, and read_frame_at using `&deframer`.
    let final_manifest = Manifest::read_from_dir(dir).unwrap();
    let validating_deframer = make_deframer().with_validator(SizeValidator::new(4, 64 * 1024));
    let mut all_events_stream = Vec::new();
    let mut all_events_slice = Vec::new();

    for entry in &final_manifest.segments {
        entry.verify_sealed_file(dir).unwrap();
        entry
            .verify_strategy(&validating_deframer, SCHEMA_GEN)
            .unwrap();
        let path = entry.file_path(dir);

        let mut stream_reader = StreamReader::new(
            BufReader::new(File::open(&path).unwrap()),
            &validating_deframer,
        );
        let mut stream_receipts = Vec::new();
        while let Some(frame) = stream_reader.read_message_with_receipt().unwrap() {
            stream_receipts.push(frame.receipt);
            all_events_stream.push(flatbuffers::root::<&str>(frame.payload).unwrap().to_owned());
        }

        let raw_bytes = std::fs::read(&path).unwrap();
        let mut slice_reader = SliceReader::new(&raw_bytes, &validating_deframer);
        let mut slice_receipts = Vec::new();
        while let Some(frame) = slice_reader.read_message_with_receipt().unwrap() {
            slice_receipts.push(frame.receipt);
            all_events_slice.push(flatbuffers::root::<&str>(frame.payload).unwrap().to_owned());
        }

        let expected_receipts = match entry.segment_id {
            0 => &seg0_receipts,
            1 => &seg1_receipts,
            2 => &seg2_receipts,
            _ => unreachable!(),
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
            "5:segment-two",
            "6:segment-two",
            "7:resumed-after-recovery",
        ]
    );

    // Damaging SEALED segment 1 (`content_hash: None`):
    // - `verify_sealed_file` performs an O(1) `metadata().len() == byte_len` check
    //   without reading file contents (so same-length corruption passes `verify_sealed_file`
    //   and is caught by single-pass `recover_segment_file`, while length mismatch fails both).
    {
        let orig_seg1 = std::fs::read(&seg1_path).unwrap();
        let mut header_corrupted = orig_seg1.clone();
        header_corrupted[3] = 0x7F; // corrupt first frame length while keeping file byte_len identical
        std::fs::write(&seg1_path, &header_corrupted).unwrap();
        final_manifest
            .segment(1)
            .unwrap()
            .verify_sealed_file(dir)
            .unwrap();
        let err = final_manifest
            .segment(1)
            .unwrap()
            .recover_segment_file(dir, make_deframer(), SCHEMA_GEN)
            .unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));
        std::fs::write(&seg1_path, &orig_seg1).unwrap();

        OpenOptions::new()
            .append(true)
            .open(&seg1_path)
            .unwrap()
            .write_all(&[0xFF])
            .unwrap();
        let tampered_len = std::fs::metadata(&seg1_path).unwrap().len();
        assert!(matches!(
            final_manifest
                .segment(1)
                .unwrap()
                .verify_sealed_file(dir)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidFrame { .. }
        ));
        let err = final_manifest
            .segment(1)
            .unwrap()
            .recover_segment_file(dir, make_deframer(), SCHEMA_GEN)
            .unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));
        assert_eq!(std::fs::metadata(&seg1_path).unwrap().len(), tampered_len);
        OpenOptions::new()
            .write(true)
            .open(&seg1_path)
            .unwrap()
            .set_len(seg1_len)
            .unwrap();
    }

    // Damaging SEALED segment 0 (`content_hash: Some(...)`): length mismatch,
    // mid-payload bit flip, and header-length corruption are all caught without truncating.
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
    assert_eq!(MANIFEST_VERSION_V1, 1);
}

#[test]
fn commit_point_invariant_and_purge_untracked_files_reopen_gc() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();

    // Commit segment 0 and segment 1.
    let mut manifest = Manifest::new("palim-journal", plain_profile(), 1);
    let (s0_name, _, s0_file) = create_empty_segment(dir, 0);
    let (s1_name, _, s1_file) = create_empty_segment(dir, 1);
    let (_, s0_len, s0_hash) = write_segment_with_digest(s0_file, DefaultFramer, &["0:s0"]);
    let (_, s1_len, _) = write_segment_with_digest(s1_file, DefaultFramer, &["1:s1"]);
    manifest.add_active_segment(0, &s0_name).unwrap();
    manifest.seal_segment(0, s0_len, Some(s0_hash)).unwrap();
    manifest.add_active_segment(1, &s1_name).unwrap();
    assert!(s1_len > 0);
    manifest.write_to_dir(dir).unwrap();

    // Case-insensitive `contains_file`.
    assert!(manifest.contains_file("00000000.seg"));
    assert!(manifest.contains_file("00000000.SEG"));
    assert!(!manifest.contains_file("00000002.seg"));

    // Crash window A (interrupted retire): remove segment 0 from MANIFEST and
    // commit MANIFEST, then crash BEFORE `remove_file("00000000.seg")`.
    let removed = manifest.remove_segment(0).unwrap();
    assert_eq!(removed.file_name, "00000000.seg");
    manifest.write_to_dir(dir).unwrap();
    assert!(dir.join("00000000.seg").exists());

    // Crash window B (interrupted create/rotate): materialize `00000002.seg` on
    // disk via `create_new(true)`, then crash BEFORE `write_to_dir`.
    let (_, s2_path, _) = create_empty_segment(dir, 2);
    assert!(s2_path.exists());

    // Sibling non-segment artifacts that must NEVER be deleted:
    std::fs::write(dir.join("LOCK"), b"pid=1234").unwrap();
    std::fs::create_dir(dir.join("subdir.seg")).unwrap();
    std::fs::write(dir.join(MANIFEST_TEMP_FILE_NAME), b"stale tmp").unwrap();

    // Even before recover_dir removes MANIFEST.tmp, a maximally permissive
    // `|_| true` predicate on a test clone must never see or touch MANIFEST,
    // MANIFEST.tmp (case-insensitively), directories, symlinks, or non-UTF-8 names.
    {
        let scratch_dir = tempfile::tempdir().unwrap();
        let sd = scratch_dir.path();
        manifest.write_to_dir(sd).unwrap();
        std::fs::write(sd.join("00000001.seg"), b"tracked").unwrap();
        std::fs::write(sd.join("manifest.TMP"), b"tmp").unwrap();
        std::fs::write(sd.join("z_orphan.seg"), b"untracked-z").unwrap();
        std::fs::write(sd.join("a_orphan.seg"), b"untracked-a").unwrap();
        std::fs::create_dir(sd.join("nested")).unwrap();

        #[cfg(unix)]
        let symlink_target = {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;
            let outside = tempfile::tempdir().unwrap();
            let target = outside.path().join("protected.txt");
            std::fs::write(&target, b"do-not-unlink").unwrap();
            std::os::unix::fs::symlink(&target, sd.join("00000009.seg")).unwrap();
            // Non-UTF-8 regular file name (may fail with EINVAL on macOS APFS, which
            // enforces valid UTF-8 at the filesystem layer; succeeds on Linux ext4/tmpfs).
            let bad_os = OsString::from_vec(b"bad-\xff.seg".to_vec());
            let _ = std::fs::write(sd.join(&bad_os), b"non-utf8");
            (outside, target, bad_os)
        };

        let mut seen_by_predicate = Vec::new();
        let purged = manifest
            .purge_untracked_files(sd, |name| {
                assert!(
                    !name.eq_ignore_ascii_case(MANIFEST_FILE_NAME)
                        && !name.eq_ignore_ascii_case(MANIFEST_TEMP_FILE_NAME),
                    "MANIFEST / MANIFEST.tmp must be skipped before calling is_managed_file: {name}"
                );
                seen_by_predicate.push(name.to_owned());
                true
            })
            .unwrap();
        assert_eq!(
            purged,
            vec!["a_orphan.seg".to_string(), "z_orphan.seg".to_string()]
        );
        assert!(sd.join(MANIFEST_FILE_NAME).exists());
        assert!(sd.join("manifest.TMP").exists());
        assert!(sd.join("00000001.seg").exists());
        assert!(sd.join("nested").is_dir());

        #[cfg(unix)]
        {
            let (_outside, target, bad_os) = symlink_target;
            assert!(
                sd.join("00000009.seg")
                    .symlink_metadata()
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "symlinks must never be followed or unlinked"
            );
            assert!(target.exists(), "symlink target must remain intact");
            if sd.join(&bad_os).exists() {
                assert!(sd.join(&bad_os).is_file());
            }
        }
    }

    // Reopen directory: recover_dir cleans MANIFEST.tmp, verify_strategy confirms
    // `app_id` before unlinking anything, and purge_untracked_files removes both
    // the retired `00000000.seg` and the uncommitted `00000002.seg` while leaving
    // `00000001.seg`, `LOCK`, and `subdir.seg/` untouched.
    let reopened = Manifest::recover_dir(dir).unwrap();
    reopened
        .verify_strategy("palim-journal", &DefaultDeframer::new(), 1)
        .unwrap();
    let purged = reopened
        .purge_untracked_files(dir, is_managed_seg_file)
        .unwrap();
    assert_eq!(
        purged,
        vec!["00000000.seg".to_string(), "00000002.seg".to_string()]
    );
    assert!(!dir.join("00000000.seg").exists());
    assert!(!dir.join("00000002.seg").exists());
    assert!(dir.join("00000001.seg").exists());
    assert!(dir.join("LOCK").exists());
    assert!(dir.join("subdir.seg").is_dir());

    // Idempotent second call removes nothing, and `create_new(true)` on segment 2
    // succeeds cleanly without `AlreadyExists`!
    assert!(reopened
        .purge_untracked_files(dir, is_managed_seg_file)
        .unwrap()
        .is_empty());
    let (_, _, reopened_s2) = create_empty_segment(dir, 2);
    drop(reopened_s2);
}

#[test]
fn multi_generation_segments_borrowed_strategies_and_o1_debug() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();

    // Generation 1: write and seal segment 0 with plain framing (via non-Copy borrowed
    // `&Framer` blanket impl) and schema_generation = 1.
    let non_copy_framer =
        DefaultFramer.with_validator(CompositeValidator::new().add(SizeValidator::new(1, 4096)));
    let mut manifest = Manifest::new("palim-journal", non_copy_framer.framing_profile(), 1);
    manifest.default_schema_id = "palim.scrollback.v1".to_owned();
    let (seg0_name, _, seg0_file) = create_empty_segment(dir, 0);
    manifest.add_active_segment(0, seg0_name).unwrap();
    let (_, seg0_len, seg0_hash) =
        write_segment_with_digest(seg0_file, &non_copy_framer, &["0:g1"]);
    {
        let seg0 = manifest.seal_segment(0, seg0_len, Some(seg0_hash)).unwrap();
        seg0.sequence_range = Some(SequenceRange::new(0, 0).unwrap());
        seg0.frame_count = Some(1);
        seg0.metadata = vec![0xAB; 65_536];
    }
    // Re-sealing an already-sealed segment is rejected rather than silently re-stamping.
    let re_seal = manifest.seal_segment(0, seg0_len, None).unwrap_err();
    assert!(matches!(re_seal.kind(), ErrorKind::InvalidFrame { .. }));

    // O(1) Debug on SegmentEntry, DigestWriter, and StreamWriter must never dump
    // large metadata or builder buffers.
    let entry_dbg = format!("{:?}", manifest.segment(0).unwrap());
    assert!(entry_dbg.contains("metadata_len: 65536"), "{entry_dbg}");
    assert!(
        entry_dbg.len() < 512,
        "SegmentEntry Debug must be O(1): {}",
        entry_dbg.len()
    );

    let dw = DigestWriter::new(vec![0u8; 65_536]);
    let dw_dbg = format!("{dw:?}");
    assert!(
        dw_dbg.contains("DigestWriter") && dw_dbg.len() < 256,
        "{dw_dbg}"
    );

    // Upgrade manifest defaults to schema_generation = 2 and open segment 1, reusing
    // the same non-Copy `non_copy_framer` by shared reference `&non_copy_framer`.
    manifest.default_schema_generation = 2;
    manifest.default_schema_id = "palim.scrollback.v2".to_owned();
    let (seg1_name, _, seg1_file) = create_empty_segment(dir, 1);
    manifest.add_active_segment(1, seg1_name).unwrap();
    write_segment_with_digest(seg1_file, &non_copy_framer, &["1:g2"]);
    manifest.write_to_dir(dir).unwrap();

    // Non-Copy CompositeValidator deframer borrowed via `&deframer` across multiple segments.
    let non_copy_deframer = DefaultDeframer::new()
        .with_validator(CompositeValidator::new().add(SizeValidator::new(1, 4096)));

    let loaded = Manifest::read_from_dir(dir).unwrap();
    assert!(loaded
        .verify_strategy("palim-journal", &non_copy_deframer, 2)
        .is_err());
    loaded
        .verify_defaults("palim-journal", &non_copy_deframer, 2)
        .unwrap();
    assert!(loaded
        .segment(0)
        .unwrap()
        .recover_segment_file(dir, &non_copy_deframer, 2)
        .is_err());

    let mut scratch = Vec::new();
    let r0 = loaded
        .segment(0)
        .unwrap()
        .recover_segment_file_with(dir, &non_copy_deframer, 1, &mut scratch, |_| Ok(()))
        .unwrap();
    assert_eq!(r0.frames, 1);
    let r1 = loaded
        .segment(1)
        .unwrap()
        .recover_segment_file_with(dir, &non_copy_deframer, 2, &mut scratch, |_| Ok(()))
        .unwrap();
    assert_eq!(r1.frames, 1);

    // Retire oldest sealed segment via Commit-Point Rule 2:
    // `remove_segment` + `write_to_dir` BEFORE `remove_file` + `sync_dir`.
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
