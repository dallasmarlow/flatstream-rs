#[path = "harness/common.rs"]
mod common;

use common::{golden_corpus_payloads, read_hex_corpus};
use flatbuffers::FlatBufferBuilder;
use flatstream::manifest::FRAMING_GENERATION_V2;
use flatstream::*;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2 + bytes.len() / 32 + 1);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 && i % 32 == 0 {
            out.push('\n');
        }
        out.push_str(&format!("{b:02x}"));
    }
    out.push('\n');
    out
}

fn build_telemetry_vector_payload(tick: usize) -> Vec<u8> {
    let mut builder = FlatBufferBuilder::with_capacity(128);
    let channels = [
        tick as f64 * 0.01,
        (tick % 200) as f64 * 0.5,
        800.0 + tick as f64,
        20.0 + (tick % 40) as f64,
        100.0 - tick as f64 * 0.045,
    ];
    let vec_off = builder.create_vector(&channels);
    builder.finish(vec_off, None);
    builder.finished_data().to_vec()
}

fn build_telemetry_table_payload(seq: u64, label: &str) -> Vec<u8> {
    let mut builder = FlatBufferBuilder::with_capacity(128);
    let name = builder.create_string(label);
    let readings = builder.create_vector(&[12.5f64, 37.25f64, 99.875f64]);
    let start = builder.start_table();
    builder.push_slot::<u64>(4, seq, 0);
    builder.push_slot_always(6, name);
    builder.push_slot_always(8, readings);
    let root = builder.end_table(start);
    builder.finish_minimal(root);
    builder.finished_data().to_vec()
}

fn extract_initial_frames_from_bin(path: &Path, max_frames: usize, max_bytes: usize) -> Vec<u8> {
    let Ok(mut file) = fs::File::open(path) else {
        return Vec::new();
    };
    let mut buf = vec![0u8; max_bytes];
    let mut read_total = 0usize;
    while read_total < buf.len() {
        match file.read(&mut buf[read_total..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => read_total += n,
        }
    }
    buf.truncate(read_total);
    let (mut pos, mut frames) = (0usize, 0usize);
    while frames < max_frames && pos + 4 <= buf.len() {
        let len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        let Some(next_pos) = pos.checked_add(4).and_then(|p| p.checked_add(len)) else {
            break;
        };
        if next_pos > buf.len() {
            break;
        }
        pos = next_pos;
        frames += 1;
    }
    buf.truncate(pos);
    buf
}

fn frame_multi<F: Framer>(framer: &F, payloads: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in payloads {
        framer.frame_and_write(&mut out, p).unwrap();
    }
    out
}

fn write_golden_set<F: Framer>(dir: &Path, prefix: &str, framer: &F, cases: &[(&str, Vec<u8>)]) {
    for (label, payload) in cases {
        let mut out = Vec::new();
        framer.frame_and_write(&mut out, payload).unwrap();
        fs::write(dir.join(format!("{prefix}_{label}.hex")), to_hex(&out)).unwrap();
    }
}

#[cfg(any(feature = "xxhash", feature = "crc32", feature = "crc16"))]
fn push_checksum_telemetry_seeds<C: flatstream::checksum::Checksum>(
    seeds: &mut Vec<(String, Vec<u8>)>,
    algo: &str,
    checksum: C,
    vec_payloads: &[Vec<u8>],
    table_payloads: &[Vec<u8>],
) {
    let framer = ChecksumFramer::new(checksum);
    for (suffix, items) in [
        ("single", &vec_payloads[..1]),
        ("multi", vec_payloads),
        ("table_multi", table_payloads),
    ] {
        seeds.push((
            format!("telemetry_{algo}_{suffix}.bin"),
            frame_multi(&framer, items),
        ));
    }
}

#[test]
fn generate_corpus_files() {
    if std::env::var("GENERATE_CORPUS").ok().as_deref() != Some("1") {
        eprintln!("skipping corpus generation; set GENERATE_CORPUS=1 to enable");
        return;
    }

    let dir = PathBuf::from("tests/corpus");
    fs::create_dir_all(&dir).unwrap();

    let cases = golden_corpus_payloads();

    write_golden_set(&dir, "default", &DefaultFramer, &cases);
    #[cfg(feature = "xxhash")]
    write_golden_set(
        &dir,
        "xxhash64",
        &ChecksumFramer::new(XxHash64::new()),
        &cases,
    );
    #[cfg(feature = "crc32")]
    write_golden_set(&dir, "crc32", &ChecksumFramer::new(Crc32::new()), &cases);
    #[cfg(feature = "crc16")]
    write_golden_set(&dir, "crc16", &ChecksumFramer::new(Crc16::new()), &cases);
}

#[test]
fn seed_fuzz_corpus() {
    let write_to_disk = std::env::var("SEED_FUZZ_CORPUS").ok().as_deref() == Some("1");
    let mut plain_seeds: Vec<(String, Vec<u8>)> = Vec::new();
    let mut checksum_seeds: Vec<(String, Vec<u8>)> = Vec::new();
    let mut manifest_seeds: Vec<(String, Vec<u8>)> = Vec::new();

    // 1. Golden `tests/corpus/*.hex` files decoded to raw wire bytes.
    let corpus_dir = Path::new("tests/corpus");
    for label in ["empty", "small", "medium"] {
        let bytes = read_hex_corpus(&corpus_dir.join(format!("default_{label}.hex")));
        plain_seeds.push((format!("golden_default_{label}.bin"), bytes));

        for algo in ["xxhash64", "crc32", "crc16"] {
            let cbytes = read_hex_corpus(&corpus_dir.join(format!("{algo}_{label}.hex")));
            checksum_seeds.push((format!("golden_{algo}_{label}.bin"), cbytes.clone()));
            plain_seeds.push((format!("cross_{algo}_{label}.bin"), cbytes));
        }
    }

    // 2. Telemetry f64 channel-vector and FlatBuffers table streams.
    let vec_payloads: Vec<Vec<u8>> = (0..3).map(build_telemetry_vector_payload).collect();
    let table_payloads = vec![
        build_telemetry_table_payload(1, "imu.accel"),
        build_telemetry_table_payload(2, "gps.fix"),
        build_telemetry_table_payload(3, "bms.pack"),
    ];

    let plain_table_stream = frame_multi(&DefaultFramer, &table_payloads);
    {
        let deframer = DefaultDeframer::new().with_validator(TableRootValidator::new());
        let mut sr = StreamReader::new(Cursor::new(&plain_table_stream), deframer);
        let mut br = SliceReader::new(&plain_table_stream, deframer);
        for expected in &table_payloads {
            assert_eq!(sr.read_message().unwrap().unwrap(), &expected[..]);
            assert_eq!(br.read_message().unwrap().unwrap(), &expected[..]);
        }
        assert!(sr.read_message().unwrap().is_none());
        assert!(br.read_message().unwrap().is_none());
    }

    plain_seeds.push((
        "telemetry_default_single.bin".to_string(),
        frame_multi(&DefaultFramer, &vec_payloads[..1]),
    ));
    plain_seeds.push((
        "telemetry_default_multi.bin".to_string(),
        frame_multi(&DefaultFramer, &vec_payloads),
    ));
    plain_seeds.push((
        "telemetry_default_table_multi.bin".to_string(),
        plain_table_stream,
    ));

    // Valid encoded Manifest seeds (empty, active, sealed len-only, sealed with
    // content_hash, multi-segment with sequence_range/frame_count/metadata, and
    // multi-generation heterogeneous profiles).
    let plain_profile = FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::None, 0);
    let xxh64_profile = FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::XxHash64, 8);
    let crc32_profile = FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::Crc32, 4);
    let crc16_profile = FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::Crc16, 2);
    let custom_profile = FramingProfile::new(FRAMING_GENERATION_V2, ChecksumAlgoId::Custom(128), 4);

    let mut manifest = Manifest::new("flatstream.fuzz.seed", crc32_profile, 1);
    manifest.default_schema_id = "telemetry.v1".to_owned();
    manifest.add_active_segment(1, "00000001.seg").unwrap();
    {
        let seg1 = manifest.seal_segment(1, 192, Some(0xCBF4_3926)).unwrap();
        seg1.sequence_range = Some(SequenceRange::new(0, 2).unwrap());
        seg1.frame_count = Some(3);
    }
    manifest.add_active_segment(2, "00000002.seg").unwrap();
    {
        let seg2 = manifest.seal_segment(2, 96, None).unwrap();
        seg2.sequence_range = Some(SequenceRange::new(3, 4).unwrap());
        seg2.frame_count = Some(2);
    }
    manifest.add_active_segment(3, "00000003.seg").unwrap();
    let manifest_bytes = manifest.encode().unwrap();
    assert_eq!(Manifest::decode(&manifest_bytes).unwrap(), manifest);
    plain_seeds.push(("manifest_valid_v1.bin".to_string(), manifest_bytes.clone()));
    manifest_seeds.push(("manifest_valid_v1.bin".to_string(), manifest_bytes));

    let empty_manifest = Manifest::new("app", plain_profile, 1);
    let empty_manifest_bytes = empty_manifest.encode().unwrap();
    assert_eq!(
        Manifest::decode(&empty_manifest_bytes).unwrap(),
        empty_manifest
    );
    manifest_seeds.push(("manifest_empty.bin".to_string(), empty_manifest_bytes));

    let mut active_manifest = Manifest::new("app.active", xxh64_profile, 1);
    active_manifest.default_schema_id = "telemetry.v1".to_owned();
    active_manifest
        .add_active_segment(0, "00000000.seg")
        .unwrap();
    let active_manifest_bytes = active_manifest.encode().unwrap();
    assert_eq!(
        Manifest::decode(&active_manifest_bytes).unwrap(),
        active_manifest
    );
    manifest_seeds.push((
        "manifest_active_single.bin".to_string(),
        active_manifest_bytes,
    ));

    let mut tag1_manifest = Manifest::new("app", crc32_profile, 1);
    tag1_manifest.add_active_segment(1, "00000001.seg").unwrap();
    tag1_manifest.seal_segment(1, 64, None).unwrap();
    let tag1_bytes = tag1_manifest.encode().unwrap();
    assert_eq!(Manifest::decode(&tag1_bytes).unwrap(), tag1_manifest);
    plain_seeds.push(("manifest_sealed_tag1.bin".to_string(), tag1_bytes.clone()));
    manifest_seeds.push(("manifest_sealed_len_only.bin".to_string(), tag1_bytes));

    let mut tag2_manifest = Manifest::new("app", crc32_profile, 1);
    tag2_manifest.add_active_segment(1, "00000001.seg").unwrap();
    tag2_manifest
        .seal_segment(1, 64, Some(0xCBF4_3926))
        .unwrap();
    let tag2_bytes = tag2_manifest.encode().unwrap();
    assert_eq!(Manifest::decode(&tag2_bytes).unwrap(), tag2_manifest);
    plain_seeds.push(("manifest_sealed_tag2.bin".to_string(), tag2_bytes.clone()));
    manifest_seeds.push(("manifest_sealed_with_hash.bin".to_string(), tag2_bytes));

    let mut full_multi = Manifest::new("flatstream.journal", crc32_profile, 2);
    full_multi.default_schema_id = "telemetry.v2".to_owned();
    {
        let seg0 = full_multi.add_active_segment(10, "00000010.seg").unwrap();
        seg0.sequence_range = Some(SequenceRange::new(0, 99).unwrap());
        seg0.frame_count = Some(100);
        seg0.metadata = b"sealed-hash-meta".to_vec();
        full_multi
            .seal_segment(10, 4096, Some(0xDEAD_BEEF))
            .unwrap();
    }
    {
        let seg1 = full_multi.add_active_segment(11, "00000011.seg").unwrap();
        seg1.frame_count = Some(42);
        seg1.metadata = b"sealed-len-meta".to_vec();
        full_multi.seal_segment(11, 2048, None).unwrap();
    }
    {
        let seg2 = full_multi.add_active_segment(12, "00000012.seg").unwrap();
        seg2.sequence_range = Some(SequenceRange::new(100, 125).unwrap());
        seg2.metadata = b"active-meta".to_vec();
    }
    let full_multi_bytes = full_multi.encode().unwrap();
    assert_eq!(Manifest::decode(&full_multi_bytes).unwrap(), full_multi);
    manifest_seeds.push(("manifest_multi_full.bin".to_string(), full_multi_bytes));

    let mut multi_gen = Manifest::new("flatstream.multigen", crc32_profile, 2);
    multi_gen.default_schema_id = "schema.v2".to_owned();
    {
        let mut legacy = SegmentEntry::new_active(1, "00000001.seg", crc16_profile, 1);
        legacy.schema_id = "schema.v1".to_owned();
        legacy.state = SegmentState::Sealed {
            byte_len: 512,
            content_hash: Some(0x1234_5678),
        };
        legacy.sequence_range = Some(SequenceRange::new(0, 7).unwrap());
        legacy.frame_count = Some(8);
        legacy.metadata = b"legacy-crc16".to_vec();
        multi_gen.add_segment(legacy).unwrap();
    }
    {
        let mut custom = SegmentEntry::new_active(2, "00000002.seg", custom_profile, 1);
        custom.state = SegmentState::Sealed {
            byte_len: 1024,
            content_hash: None,
        };
        custom.metadata = b"custom-algo".to_vec();
        multi_gen.add_segment(custom).unwrap();
    }
    multi_gen.add_active_segment(3, "00000003.seg").unwrap();
    let multi_gen_bytes = multi_gen.encode().unwrap();
    assert_eq!(Manifest::decode(&multi_gen_bytes).unwrap(), multi_gen);
    manifest_seeds.push(("manifest_multi_generation.bin".to_string(), multi_gen_bytes));

    #[cfg(feature = "xxhash")]
    push_checksum_telemetry_seeds(
        &mut checksum_seeds,
        "xxhash64",
        XxHash64::new(),
        &vec_payloads,
        &table_payloads,
    );
    #[cfg(feature = "crc32")]
    push_checksum_telemetry_seeds(
        &mut checksum_seeds,
        "crc32",
        Crc32::new(),
        &vec_payloads,
        &table_payloads,
    );
    #[cfg(feature = "crc16")]
    push_checksum_telemetry_seeds(
        &mut checksum_seeds,
        "crc16",
        Crc16::new(),
        &vec_payloads,
        &table_payloads,
    );

    // 3. Any `tests/corpus/*.bin` or `tests/corpus/lobster/*.bin` files present on disk.
    for search_dir in [Path::new("tests/corpus"), Path::new("tests/corpus/lobster")] {
        if let Ok(entries) = fs::read_dir(search_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) == Some("bin") {
                    let prefix = extract_initial_frames_from_bin(&path, 4, 4096);
                    if !prefix.is_empty() {
                        let stem = path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("corpus");
                        let seed_name = format!("corpus_bin_{stem}.bin");
                        plain_seeds.push((seed_name.clone(), prefix.clone()));
                        checksum_seeds.push((seed_name, prefix));
                    }
                }
            }
        }
    }

    assert!(!plain_seeds.is_empty());
    assert!(!checksum_seeds.is_empty());
    assert!(!manifest_seeds.is_empty());

    if write_to_disk {
        let deframe_dir = Path::new("fuzz/corpus/deframe_fuzzer");
        let checksum_dir = Path::new("fuzz/corpus/deframe_checksum_fuzzer");
        let manifest_dir = Path::new("fuzz/corpus/manifest_fuzzer");
        fs::create_dir_all(deframe_dir).unwrap();
        fs::create_dir_all(checksum_dir).unwrap();
        fs::create_dir_all(manifest_dir).unwrap();
        for (name, bytes) in &plain_seeds {
            fs::write(deframe_dir.join(name), bytes).unwrap();
        }
        for (name, bytes) in &checksum_seeds {
            fs::write(checksum_dir.join(name), bytes).unwrap();
        }
        for (name, bytes) in &manifest_seeds {
            fs::write(manifest_dir.join(name), bytes).unwrap();
        }
    }
}
