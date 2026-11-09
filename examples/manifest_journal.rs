// examples/manifest_journal.rs
//
// Self-asserting end-to-end demonstration of `flatstream::manifest`:
// - Headerless wire streams paired with a crash-safe sibling `MANIFEST` file
// - Pre-read validation of framing generation, checksum profile, and schema generation
// - Segment rotation (sealing segment 0 with byte length, whole-file digest, and sequence range)
// - Simulated crash recovery (leftover corrupted `MANIFEST.tmp` + torn tail on active segment 1)
// - Verification of sealed segments and truncation of active torn tails via `recover_segment_file`
// - Zero-copy replay across recovered segments with `SliceReader`

use flatbuffers::FlatBufferBuilder;
use flatstream::{
    compute_file_digest, DefaultDeframer, DefaultFramer, Deframer, ErrorKind, Framer,
    FramingProfile, HasFramingProfile, Manifest, RecoveryEnd, Result, SegmentState, SequenceRange,
    SliceDeframer, SliceReader, StreamWriter, MANIFEST_TEMP_FILE_NAME,
};
#[cfg(feature = "crc32")]
use flatstream::{ChecksumDeframer, ChecksumFramer, Crc32};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::PathBuf;

const APP_ID: &str = "palimpsest-journal";
const SCHEMA_ID: &str = "palimpsest.scrollback.v1";
const SCHEMA_GENERATION: u32 = 1;
const MAX_FRAME_LEN: usize = 1 << 20; // 1 MiB operational bound

fn encode_chunk<'a>(builder: &'a mut FlatBufferBuilder<'static>, seq: u64, text: &str) -> &'a [u8] {
    builder.reset();
    let formatted = format!("{seq}:{text}");
    let text_off = builder.create_string(&formatted);
    builder.finish(text_off, None);
    builder.finished_data()
}

fn decode_chunk(payload: &[u8]) -> Result<(u64, &str)> {
    let s = flatbuffers::root::<&str>(payload).map_err(flatstream::Error::from)?;
    let (seq_str, text) = s.split_once(':').expect("seq:text format");
    let seq = seq_str.parse::<u64>().expect("valid u64 sequence");
    Ok((seq, text))
}

fn run_journal_scenario<F, D>(
    label: &str,
    framer: F,
    deframer: D,
    mismatched_profile: FramingProfile,
) -> Result<()>
where
    F: Framer + HasFramingProfile + Copy,
    D: Deframer + SliceDeframer + HasFramingProfile + Copy,
{
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "flatstream-manifest-example-{}-{label}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;

    let mut builder = FlatBufferBuilder::new();

    // -------------------------------------------------------------------------
    // 1. Initialize journal manifest and active segment 0
    // -------------------------------------------------------------------------
    let mut manifest = Manifest::new(APP_ID, framer.framing_profile(), SCHEMA_GENERATION)
        .with_default_schema_id(SCHEMA_ID);

    let seg0_name = "00000000.seg";
    let seg0_path = dir.join(seg0_name);
    manifest
        .add_active_segment(0, seg0_name)?
        .set_metadata(b"session=example-01".to_vec());
    manifest.write_to_dir(&dir)?;

    // Write 3 frames (seq 0..=2) into segment 0.
    let seg0_bytes_written = {
        let file = File::create(&seg0_path)?;
        let mut writer = StreamWriter::new(BufWriter::new(file), framer);
        let mut expected_start = 0u64;
        for seq in 0..3u64 {
            let msg = format!("seg0-row-{seq}");
            let _ = encode_chunk(&mut builder, seq, &msg);
            let receipt = writer.write_finished_with_receipt(&mut builder)?;
            assert_eq!(receipt.frame_start, expected_start);
            expected_start = receipt.end();
        }
        writer.sync_all()?
    };

    // -------------------------------------------------------------------------
    // 2. Seal segment 0 and rotate to active segment 1
    // -------------------------------------------------------------------------
    manifest
        .seal_segment_file(&dir, 0)?
        .set_sequence_range(0, 2)?
        .set_frame_count(3)
        .set_metadata(b"sealed-cleanly".to_vec());

    let seg0_entry = manifest.segment(0).expect("segment 0 present");
    assert_eq!(
        seg0_entry.state,
        SegmentState::Sealed {
            byte_len: seg0_bytes_written,
            content_hash: compute_file_digest(&seg0_path)?.1,
        }
    );
    assert_eq!(seg0_entry.sequence_range, Some(SequenceRange::new(0, 2)?));
    assert_eq!(seg0_entry.frame_count, Some(3));

    let seg1_name = "00000001.seg";
    let seg1_path = dir.join(seg1_name);
    manifest.add_active_segment(1, seg1_name)?;
    manifest.write_to_dir(&dir)?;

    // Write 2 complete frames (seq 3..=4) into segment 1.
    let seg1_good_len = {
        let file = File::create(&seg1_path)?;
        let mut writer = StreamWriter::new(BufWriter::new(file), framer);
        for seq in 3..5u64 {
            let msg = format!("seg1-row-{seq}");
            let _ = encode_chunk(&mut builder, seq, &msg);
            writer.write_finished(&mut builder)?;
        }
        writer.sync_all()?
    };

    // -------------------------------------------------------------------------
    // 3. Simulate an unclean crash during both segment append and manifest update
    // -------------------------------------------------------------------------
    // (a) Append a 3-byte torn length header to active segment 1.
    {
        let mut f = OpenOptions::new().append(true).open(&seg1_path)?;
        f.write_all(&[0x2A, 0x00, 0x00])?;
        f.sync_all()?;
    }
    assert_eq!(fs::metadata(&seg1_path)?.len(), seg1_good_len + 3);

    // (b) Leave behind a half-written `MANIFEST.tmp` in the journal directory.
    let tmp_path = dir.join(MANIFEST_TEMP_FILE_NAME);
    fs::write(&tmp_path, b"unfinished-manifest-temp-bytes")?;
    assert!(tmp_path.exists());

    // -------------------------------------------------------------------------
    // 4. Cold-start reopen: recover manifest, validate profile/schema, recover segments
    // -------------------------------------------------------------------------
    let reopened = Manifest::recover_dir(&dir)?;
    assert!(
        !tmp_path.exists(),
        "recover_dir must remove stale MANIFEST.tmp"
    );
    assert_eq!(reopened, manifest);

    // Mismatched checksum profile or schema generation is rejected before touching segment files.
    let wrong_profile_err = reopened
        .validate_for(APP_ID, mismatched_profile, SCHEMA_GENERATION)
        .expect_err("checksum profile mismatch must fail");
    assert!(matches!(
        wrong_profile_err.kind(),
        ErrorKind::InvalidFrame { .. }
    ));

    let wrong_schema_err = reopened
        .verify_strategy(APP_ID, &deframer, SCHEMA_GENERATION + 1)
        .expect_err("schema mismatch must fail");
    assert!(matches!(
        wrong_schema_err.kind(),
        ErrorKind::InvalidFrame { .. }
    ));

    reopened.verify_strategy(APP_ID, &deframer, SCHEMA_GENERATION)?;

    let mut replayed = Vec::new();
    for entry in &reopened.segments {
        let report = entry.recover_segment_file(&dir, deframer, SCHEMA_GENERATION)?;
        match entry.segment_id {
            0 => {
                assert_eq!(report.end, RecoveryEnd::CleanEof);
                assert_eq!(report.frames, 3);
                assert_eq!(report.last_good_offset, seg0_bytes_written);
            }
            1 => {
                assert_eq!(report.end, RecoveryEnd::TornTail);
                assert_eq!(report.frames, 2);
                assert_eq!(report.last_good_offset, seg1_good_len);
                // Active segment 1 was truncated back to the last intact frame boundary.
                assert_eq!(fs::metadata(entry.file_path(&dir))?.len(), seg1_good_len);
            }
            other => panic!("unexpected segment_id {other}"),
        }

        // Replay recovered segment via SliceReader.
        let bytes = fs::read(entry.file_path(&dir))?;
        let mut reader = SliceReader::new(&bytes, deframer);
        reader.process_all(|payload| {
            let (seq, text) = decode_chunk(payload)?;
            replayed.push((seq, text.to_owned()));
            Ok(())
        })?;
    }

    assert_eq!(
        replayed,
        vec![
            (0, "seg0-row-0".to_string()),
            (1, "seg0-row-1".to_string()),
            (2, "seg0-row-2".to_string()),
            (3, "seg1-row-3".to_string()),
            (4, "seg1-row-4".to_string()),
        ]
    );

    fs::remove_dir_all(&dir)?;
    println!(
        "[{label}] manifest_journal scenario passed: 2 segments, 5 frames recovered and verified"
    );
    Ok(())
}

fn main() -> Result<()> {
    run_journal_scenario(
        "plain",
        DefaultFramer,
        DefaultDeframer::new().with_max_frame_len(MAX_FRAME_LEN),
        FramingProfile::crc32(),
    )?;

    #[cfg(feature = "crc32")]
    run_journal_scenario(
        "crc32",
        ChecksumFramer::new(Crc32::new()),
        ChecksumDeframer::new(Crc32::new()).with_max_frame_len(MAX_FRAME_LEN),
        FramingProfile::plain(),
    )?;

    Ok(())
}
