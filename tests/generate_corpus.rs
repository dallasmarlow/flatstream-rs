use flatbuffers::FlatBufferBuilder;
use flatstream::*;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

/// Encodes wire bytes as lowercase hex, 32 bytes (64 chars) per line, so the
/// golden corpus stays text-only in git and diffs legibly in review.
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

/// Decodes a hex-encoded golden file (`tests/corpus/*.hex`) into raw wire bytes.
fn from_hex_file(path: &Path) -> Vec<u8> {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("failed to read golden hex file {}: {e}", path.display()));
    let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    assert!(
        digits.len().is_multiple_of(2),
        "golden hex file {} has odd digit count",
        path.display()
    );
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let hi = (pair[0] as char).to_digit(16).expect("valid hex digit");
            let lo = (pair[1] as char).to_digit(16).expect("valid hex digit");
            (hi * 16 + lo) as u8
        })
        .collect()
}

/// Builds a valid FlatBuffers telemetry payload (5-channel `f64` vector, matching
/// `examples/telemetry_agent.rs`).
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

/// Builds a valid FlatBuffers table root payload with scalar, string, and vector
/// fields so `TableRootValidator` accepts the frame and libFuzzer starts with a
/// valid vtable structure.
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

/// Extracts up to `max_frames` frames (capped at `max_bytes`) from a raw
/// `.bin` stream on disk so multi-megabyte corpus files (e.g. LOBSTER `.bin`
/// files) yield compact, frame-aligned libFuzzer seeds.
fn extract_initial_frames_from_bin(path: &Path, max_frames: usize, max_bytes: usize) -> Vec<u8> {
    use std::io::Read;
    let Ok(mut file) = fs::File::open(path) else {
        return Vec::new();
    };
    let mut buf = vec![0u8; max_bytes];
    let mut read_total = 0usize;
    while read_total < buf.len() {
        match file.read(&mut buf[read_total..]) {
            Ok(0) => break,
            Ok(n) => read_total += n,
            Err(_) => break,
        }
    }
    buf.truncate(read_total);
    let mut pos = 0usize;
    let mut frames = 0usize;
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
    if pos > 0 {
        buf.truncate(pos);
        buf
    } else {
        Vec::new()
    }
}

fn frame_multi<F: Framer>(framer: &F, payloads: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in payloads {
        framer.frame_and_write(&mut out, p).unwrap();
    }
    out
}

#[test]
fn generate_corpus_files() {
    // Purpose: Generate golden corpus files (hex-encoded wire bytes) for the
    // wire format tests. Skips by default unless GENERATE_CORPUS=1 is set, so
    // an ordinary test run never rewrites the reference files.
    if std::env::var("GENERATE_CORPUS").ok().as_deref() != Some("1") {
        eprintln!("skipping corpus generation; set GENERATE_CORPUS=1 to enable");
        return;
    }

    let dir = PathBuf::from("tests/corpus");
    fs::create_dir_all(&dir).unwrap();

    let empty: &[u8] = b"";
    let small: &[u8] = b"abc";
    let mut builder = FlatBufferBuilder::with_capacity(1024);
    builder.reset();
    let data = builder.create_vector(&vec![0u8; 1024]);
    builder.finish(data, None);
    let medium: &[u8] = builder.finished_data();

    // Default framer
    for (label, payload) in [("empty", empty), ("small", small), ("medium", medium)] {
        let mut out = Vec::new();
        DefaultFramer.frame_and_write(&mut out, payload).unwrap();
        let path = dir.join(format!("default_{label}.hex"));
        fs::write(path, to_hex(&out)).unwrap();
    }

    #[cfg(feature = "xxhash")]
    {
        for (label, payload) in [("empty", empty), ("small", small), ("medium", medium)] {
            let mut out = Vec::new();
            let framer = framing::ChecksumFramer::new(XxHash64::new());
            framer.frame_and_write(&mut out, payload).unwrap();
            let path = dir.join(format!("xxhash64_{label}.hex"));
            fs::write(path, to_hex(&out)).unwrap();
        }
    }

    #[cfg(feature = "crc32")]
    {
        for (label, payload) in [("empty", empty), ("small", small), ("medium", medium)] {
            let mut out = Vec::new();
            let framer = framing::ChecksumFramer::new(Crc32::new());
            framer.frame_and_write(&mut out, payload).unwrap();
            let path = dir.join(format!("crc32_{label}.hex"));
            fs::write(path, to_hex(&out)).unwrap();
        }
    }

    #[cfg(feature = "crc16")]
    {
        for (label, payload) in [("empty", empty), ("small", small), ("medium", medium)] {
            let mut out = Vec::new();
            let framer = framing::ChecksumFramer::new(Crc16::new());
            framer.frame_and_write(&mut out, payload).unwrap();
            let path = dir.join(format!("crc16_{label}.hex"));
            fs::write(path, to_hex(&out)).unwrap();
        }
    }
}

#[test]
fn seed_fuzz_corpus() {
    // Always construct and self-verify the seed streams in memory so `gate.sh`
    // proves the fuzz seed generator stays in sync with the library. When
    // `SEED_FUZZ_CORPUS=1` is set (invoked automatically by `scripts/fuzz.sh`),
    // also write the binary seeds into `fuzz/corpus/deframe_fuzzer/` and
    // `fuzz/corpus/deframe_checksum_fuzzer/`.
    let write_to_disk = std::env::var("SEED_FUZZ_CORPUS").ok().as_deref() == Some("1");

    let mut plain_seeds: Vec<(String, Vec<u8>)> = Vec::new();
    let mut checksum_seeds: Vec<(String, Vec<u8>)> = Vec::new();

    // 1. Golden `tests/corpus/*.hex` files decoded to raw wire bytes.
    let corpus_dir = Path::new("tests/corpus");
    for label in ["empty", "small", "medium"] {
        let p = corpus_dir.join(format!("default_{label}.hex"));
        let bytes = from_hex_file(&p);
        plain_seeds.push((format!("golden_default_{label}.bin"), bytes));

        for algo in ["xxhash64", "crc32", "crc16"] {
            let cp = corpus_dir.join(format!("{algo}_{label}.hex"));
            let cbytes = from_hex_file(&cp);
            checksum_seeds.push((format!("golden_{algo}_{label}.bin"), cbytes.clone()));
            plain_seeds.push((format!("cross_{algo}_{label}.bin"), cbytes));
        }
    }

    // 2. Telemetry f64 channel-vector and FlatBuffers table streams.
    let vec_payloads: Vec<Vec<u8>> = (0..3).map(build_telemetry_vector_payload).collect();
    let table_payloads: Vec<Vec<u8>> = vec![
        build_telemetry_table_payload(1, "imu.accel"),
        build_telemetry_table_payload(2, "gps.fix"),
        build_telemetry_table_payload(3, "bms.pack"),
    ];

    // Verify table payloads pass TableRootValidator on both StreamReader and SliceReader.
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

    // Also include a valid encoded Manifest so `Manifest::decode` fuzzing starts
    // with a valid header+body CRC seed.
    let mut manifest = Manifest::new("flatstream.fuzz.seed", FramingProfile::crc32(), 1)
        .with_default_schema_id("telemetry.v1");
    let mut seg = SegmentEntry::new_active(1, "000001.flat", FramingProfile::crc32(), 1)
        .with_schema_id("telemetry.v1")
        .with_sequence_range(SequenceRange::new(0, 2).unwrap())
        .with_frame_count(3);
    seg.seal(192, 0xCBF4_3926);
    manifest.add_segment(seg).unwrap();
    let manifest_bytes = manifest.encode().unwrap();
    assert_eq!(Manifest::decode(&manifest_bytes).unwrap(), manifest);
    plain_seeds.push(("manifest_valid_v1.bin".to_string(), manifest_bytes));

    #[cfg(feature = "xxhash")]
    {
        let framer = framing::ChecksumFramer::new(XxHash64::new());
        checksum_seeds.push((
            "telemetry_xxhash64_single.bin".to_string(),
            frame_multi(&framer, &vec_payloads[..1]),
        ));
        checksum_seeds.push((
            "telemetry_xxhash64_multi.bin".to_string(),
            frame_multi(&framer, &vec_payloads),
        ));
        checksum_seeds.push((
            "telemetry_xxhash64_table_multi.bin".to_string(),
            frame_multi(&framer, &table_payloads),
        ));
    }

    #[cfg(feature = "crc32")]
    {
        let framer = framing::ChecksumFramer::new(Crc32::new());
        checksum_seeds.push((
            "telemetry_crc32_single.bin".to_string(),
            frame_multi(&framer, &vec_payloads[..1]),
        ));
        checksum_seeds.push((
            "telemetry_crc32_multi.bin".to_string(),
            frame_multi(&framer, &vec_payloads),
        ));
        checksum_seeds.push((
            "telemetry_crc32_table_multi.bin".to_string(),
            frame_multi(&framer, &table_payloads),
        ));
    }

    #[cfg(feature = "crc16")]
    {
        let framer = framing::ChecksumFramer::new(Crc16::new());
        checksum_seeds.push((
            "telemetry_crc16_single.bin".to_string(),
            frame_multi(&framer, &vec_payloads[..1]),
        ));
        checksum_seeds.push((
            "telemetry_crc16_multi.bin".to_string(),
            frame_multi(&framer, &vec_payloads),
        ));
        checksum_seeds.push((
            "telemetry_crc16_table_multi.bin".to_string(),
            frame_multi(&framer, &table_payloads),
        ));
    }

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

    if write_to_disk {
        let deframe_dir = Path::new("fuzz/corpus/deframe_fuzzer");
        let checksum_dir = Path::new("fuzz/corpus/deframe_checksum_fuzzer");
        fs::create_dir_all(deframe_dir).unwrap();
        fs::create_dir_all(checksum_dir).unwrap();

        for (name, bytes) in &plain_seeds {
            fs::write(deframe_dir.join(name), bytes).unwrap();
        }
        for (name, bytes) in &checksum_seeds {
            fs::write(checksum_dir.join(name), bytes).unwrap();
        }
        eprintln!(
            "seeded fuzz corpus: {} files in {}, {} files in {}",
            plain_seeds.len(),
            deframe_dir.display(),
            checksum_seeds.len(),
            checksum_dir.display()
        );
    }
}
