// examples/manifest_journal.rs
//
// Self-asserting end-to-end demonstration of `flatstream::manifest`:
// - Headerless wire streams paired with a crash-safe sibling `MANIFEST` file
// - Manifest Commit-Point Invariant across create, zero-reread `DigestWriter`
//   rotation (`Manifest::seal_segment`), and budget retirement (`remove_segment`
//   + `write_to_dir` before `remove_file` + `manifest::sync_dir`)
// - Simulated crash recovery: leftover `MANIFEST.tmp`, interrupted-create and
//   interrupted-retire orphan `.seg` files, and a torn tail on the active segment
// - Self-healing reopen via `Manifest::recover_dir`, `verify_strategy`,
//   `purge_untracked_files`, and single-pass `recover_segment_file_with` reusing
//   one `scratch` buffer across segments (plus zero-copy `SliceReader` access)

use flatbuffers::FlatBufferBuilder;
use flatstream::manifest::{
    compute_file_digest, sync_dir, DigestWriter, FRAMING_GENERATION_V2, MANIFEST_TEMP_FILE_NAME,
};
use flatstream::{
    ChecksumAlgoId, DefaultDeframer, DefaultFramer, Deframer, ErrorKind, FrameReceipt, Framer,
    FramingProfile, HasFramingProfile, Manifest, RecoveryEnd, Result, SegmentState, SequenceRange,
    SliceDeframer, SliceReader, StreamWriter,
};
#[cfg(feature = "crc32")]
use flatstream::{
    ChecksumDeframer, ChecksumFramer, CompositeValidator, Crc32, DeframerExt, SizeValidator,
};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

const APP_ID: &str = "palimpsest-journal";
const SCHEMA_ID: &str = "palimpsest.scrollback.v1";
const SCHEMA_GENERATION: u32 = 1;
const MAX_FRAME_LEN: usize = 1 << 20;

fn segment_file_name(segment_id: u64) -> String {
    format!("{segment_id:08}.seg")
}

fn is_managed_segment_file(name: &str) -> bool {
    name.len() == 12 && name.ends_with(".seg") && name[..8].bytes().all(|b| b.is_ascii_hexdigit())
}

/// Commit-Point Rule 1: materialize and sync the empty segment file on disk
/// *before* registering it in `MANIFEST` and calling `write_to_dir`.
fn create_active_segment_file(dir: &Path, segment_id: u64) -> Result<(String, PathBuf, File)> {
    let name = segment_file_name(segment_id);
    let path = dir.join(&name);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    file.sync_all()?;
    Ok((name, path, file))
}

fn encode_chunk(builder: &mut FlatBufferBuilder<'static>, seq: u64, text: &str) {
    builder.reset();
    let text_off = builder.create_string(&format!("{seq}:{text}"));
    builder.finish(text_off, None);
}

fn decode_chunk(payload: &[u8]) -> Result<(u64, &str)> {
    let s = flatbuffers::root::<&str>(payload).map_err(flatstream::Error::from)?;
    let (seq_str, text) = s.split_once(':').expect("seq:text format");
    Ok((seq_str.parse::<u64>().expect("valid u64 sequence"), text))
}

fn run_journal_scenario<F, D>(
    label: &str,
    framer: F,
    deframer: D,
    mismatched_profile: FramingProfile,
) -> Result<()>
where
    F: Framer + HasFramingProfile,
    D: Deframer + SliceDeframer + HasFramingProfile,
{
    let dir = std::env::temp_dir().join(format!(
        "flatstream-manifest-example-{}-{label}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    sync_dir(&dir)?;

    let mut builder = FlatBufferBuilder::new();

    // 1. Initialize journal manifest and active segment 0 (file created BEFORE manifest commit).
    let mut manifest = Manifest::new(APP_ID, framer.framing_profile(), SCHEMA_GENERATION);
    manifest.default_schema_id = SCHEMA_ID.to_owned();

    let (seg0_name, seg0_path, seg0_file) = create_active_segment_file(&dir, 0)?;
    manifest.add_active_segment(0, seg0_name)?;
    manifest.write_to_dir(&dir)?;

    let seg0_digest = {
        let mut writer = StreamWriter::new(DigestWriter::new(BufWriter::new(seg0_file)), &framer);
        for seq in 0..2u64 {
            encode_chunk(&mut builder, seq, &format!("seg0-row-{seq}"));
            writer.write_finished(&mut builder)?;
        }
        writer.sync_all()?;
        writer.into_inner().digest()
    };

    // 2. Rotate 0 -> 1 in O(1) using rolling DigestWriter state (zero disk re-read),
    //    creating `00000001.seg` on disk BEFORE committing the manifest update.
    let (seg1_name, seg1_path, seg1_file) = create_active_segment_file(&dir, 1)?;
    {
        let seg0 =
            manifest.seal_segment(0, seg0_digest.byte_len(), Some(seg0_digest.content_hash()))?;
        seg0.sequence_range = Some(SequenceRange::new(0, 1)?);
        seg0.frame_count = Some(2);
    }
    manifest.add_active_segment(1, seg1_name)?;
    manifest.write_to_dir(&dir)?;

    // Cross-check rolling write-time digest against cold offline file verification.
    assert_eq!(
        (seg0_digest.byte_len(), seg0_digest.content_hash()),
        compute_file_digest(&seg0_path)?
    );

    let seg1_digest = {
        let mut writer = StreamWriter::new(DigestWriter::new(BufWriter::new(seg1_file)), &framer);
        let mut expected_start = 0u64;
        for seq in 2..5u64 {
            encode_chunk(&mut builder, seq, &format!("seg1-row-{seq}"));
            let receipt = writer.write_finished_with_receipt(&mut builder)?;
            assert_eq!(receipt.frame_start, expected_start);
            expected_start = receipt.end();
        }
        writer.sync_all()?;
        writer.into_inner().digest()
    };

    // 3. Rotate 1 -> 2, then retire segment 0 under Commit-Point Rule 2
    //    (`remove_segment` + `write_to_dir` BEFORE unlinking `00000000.seg`).
    let (seg2_name, seg2_path, seg2_file) = create_active_segment_file(&dir, 2)?;
    {
        let seg1 =
            manifest.seal_segment(1, seg1_digest.byte_len(), Some(seg1_digest.content_hash()))?;
        seg1.sequence_range = Some(SequenceRange::new(2, 4)?);
        seg1.frame_count = Some(3);
        seg1.metadata = b"sealed-via-digest-writer".to_vec();
    }
    manifest.add_active_segment(2, seg2_name)?;
    let retired_seg0 = manifest.remove_segment(0).expect("segment 0 present");
    manifest.write_to_dir(&dir)?;

    let seg2_good_len = {
        let mut writer = StreamWriter::new(DigestWriter::new(BufWriter::new(seg2_file)), &framer);
        for seq in 5..7u64 {
            encode_chunk(&mut builder, seq, &format!("seg2-row-{seq}"));
            writer.write_finished(&mut builder)?;
        }
        writer.sync_all()?
    };

    // 4. Simulate crashes across every crash window:
    //    (a) Crash after `MANIFEST` retired `00000000.seg` but BEFORE `remove_file` unlinked it;
    //    (b) Crash after creating `00000003.seg` on disk for the next rotation BEFORE `MANIFEST` committed;
    //    (c) Uncommitted `MANIFEST.tmp` + 3-byte torn length header on active `00000002.seg`.
    assert!(retired_seg0.file_path(&dir).exists());
    let orphan_next_path = dir.join(segment_file_name(3));
    File::create(&orphan_next_path)?.sync_all()?;
    {
        let mut f = OpenOptions::new().append(true).open(&seg2_path)?;
        f.write_all(&[0x2A, 0x00, 0x00])?;
        f.sync_all()?;
    }
    let tmp_path = dir.join(MANIFEST_TEMP_FILE_NAME);
    fs::write(&tmp_path, b"unfinished-manifest-temp-bytes")?;

    // 5. Reopen: recover manifest, verify strategy (confirming `app_id`, framing,
    //    and schema generation BEFORE unlinking anything), purge orphan segment
    //    files, and recover + replay all tracked segments in a single pass with
    //    one scratch buffer.
    let reopened = Manifest::recover_dir(&dir)?;
    assert!(!tmp_path.exists());
    assert_eq!(reopened, manifest);

    for bad_check in [
        reopened.verify_strategy("wrong-app-id", &deframer, SCHEMA_GENERATION),
        reopened.verify_strategy(APP_ID, &mismatched_profile, SCHEMA_GENERATION),
        reopened.verify_strategy(APP_ID, &deframer, SCHEMA_GENERATION + 1),
    ] {
        assert!(matches!(
            bad_check.unwrap_err().kind(),
            ErrorKind::InvalidFrame { .. }
        ));
    }
    // Untracked files remain untouched until `verify_strategy` succeeds.
    assert!(seg0_path.exists() && orphan_next_path.exists());

    reopened.verify_strategy(APP_ID, &deframer, SCHEMA_GENERATION)?;

    let purged = reopened.purge_untracked_files(&dir, is_managed_segment_file)?;
    assert_eq!(purged, vec!["00000000.seg", "00000003.seg"]);
    assert!(!seg0_path.exists());
    assert!(!orphan_next_path.exists());
    // `create_new` for segment 3 now succeeds cleanly because the pre-commit orphan was reaped.
    let (_, recreated_seg3, _) = create_active_segment_file(&dir, 3)?;
    fs::remove_file(&recreated_seg3)?;
    sync_dir(&dir)?;

    let mut scratch = Vec::with_capacity(256);
    let mut indexed_rows: Vec<(u64, FrameReceipt, u64, String)> = Vec::new();
    for entry in &reopened.segments {
        let seg_id = entry.segment_id;
        let report = entry.recover_segment_file_with(
            &dir,
            &deframer,
            SCHEMA_GENERATION,
            &mut scratch,
            |frame| {
                let (seq, text) = decode_chunk(frame.payload)?;
                indexed_rows.push((seg_id, frame.receipt, seq, text.to_owned()));
                Ok(())
            },
        )?;
        match seg_id {
            1 => {
                assert_eq!(report.end, RecoveryEnd::CleanEof);
                assert_eq!(report.frames, 3);
                assert_eq!(report.last_good_offset, seg1_digest.byte_len());
                assert_eq!(
                    entry.state,
                    SegmentState::Sealed {
                        byte_len: seg1_digest.byte_len(),
                        content_hash: Some(seg1_digest.content_hash()),
                    }
                );
            }
            2 => {
                assert_eq!(report.end, RecoveryEnd::TornTail);
                assert_eq!(report.frames, 2);
                assert_eq!(report.last_good_offset, seg2_good_len);
                assert_eq!(fs::metadata(&seg2_path)?.len(), seg2_good_len);
            }
            other => panic!("unexpected segment_id {other}"),
        }
    }

    let replayed: Vec<(u64, String)> = indexed_rows
        .iter()
        .map(|(_, _, seq, text)| (*seq, text.clone()))
        .collect();
    assert_eq!(
        replayed,
        vec![
            (2, "seg1-row-2".to_string()),
            (3, "seg1-row-3".to_string()),
            (4, "seg1-row-4".to_string()),
            (5, "seg2-row-5".to_string()),
            (6, "seg2-row-6".to_string()),
        ]
    );

    // Seal repaired segment 2 without a whole-file hash (`state = 1` wire tag,
    // `O(1)` `verify_sealed_file` length check) alongside segment 1 (`state = 2`).
    let mut sealed_reopened = reopened;
    sealed_reopened
        .seal_segment(2, seg2_good_len, None)?
        .frame_count = Some(2);
    sealed_reopened.write_to_dir(&dir)?;
    let final_manifest = Manifest::read_from_dir(&dir)?;
    for entry in &final_manifest.segments {
        entry.verify_sealed_file(&dir)?;
    }

    // Zero-copy read of sealed segment 1 over a borrowed wire slice (`SliceReader` + `&deframer`).
    let seg1_bytes = fs::read(&seg1_path)?;
    let mut slice_reader = SliceReader::new(&seg1_bytes, &deframer);
    let mut sealed_seqs = Vec::new();
    slice_reader.process_all(|payload| {
        let (seq, _) = decode_chunk(payload)?;
        sealed_seqs.push(seq);
        Ok(())
    })?;
    assert_eq!(sealed_seqs, vec![2, 3, 4]);

    fs::remove_dir_all(&dir)?;
    println!(
        "[{label}] manifest_journal scenario passed: zero-reread DigestWriter seal, orphan GC, and single-pass recovery verified"
    );
    Ok(())
}

fn main() -> Result<()> {
    let crc32_profile = FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::Crc32, 4);

    run_journal_scenario(
        "plain",
        DefaultFramer,
        DefaultDeframer::new().with_max_frame_len(MAX_FRAME_LEN),
        crc32_profile,
    )?;

    #[cfg(feature = "crc32")]
    {
        let plain_profile = FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::None, 0);
        run_journal_scenario(
            "crc32",
            ChecksumFramer::new(Crc32::new()),
            ChecksumDeframer::new(Crc32::new())
                .with_max_frame_len(MAX_FRAME_LEN)
                .with_validator(
                    CompositeValidator::new().add(SizeValidator::new(4, MAX_FRAME_LEN)),
                ),
            plain_profile,
        )?;
    }

    Ok(())
}
