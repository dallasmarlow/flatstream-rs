use flatstream::*;

#[test]
fn oversized_length_returns_unexpected_eof() {
    // Purpose: An in-bounds length prefix that overstates the payload makes the
    // payload read hit EOF inside the frame — exactly `UnexpectedEof`, the torn
    // signature `recover()` relies on (an over-bound length is `InvalidFrame`
    // instead; see default_bound_is_flatbuffers_max_and_wire_ceiling_is_opt_in).
    // Build a frame with claimed length larger than actual payload, using default framing
    let mut out = Vec::new();
    DefaultFramer.frame_and_write(&mut out, b"hello").unwrap();
    // Bump the 4-byte little-endian length to something larger than the payload
    let mut len = u32::from_le_bytes([out[0], out[1], out[2], out[3]]) as usize;
    len += 10;
    let len_bytes = (len as u32).to_le_bytes();
    out[0..4].copy_from_slice(&len_bytes);

    let mut reader = StreamReader::new(std::io::Cursor::new(&out), DefaultDeframer::new());
    // The declared length exceeds the bytes available: the payload read hits EOF.
    let err = reader.read_message().unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::UnexpectedEof));

    let mut slice_reader = SliceReader::new(&out, DefaultDeframer::new());
    let slice_err = slice_reader.read_message().unwrap_err();
    assert!(matches!(slice_err.kind(), ErrorKind::UnexpectedEof));
    assert_eq!(slice_reader.bytes_consumed(), reader.bytes_consumed());
    assert_eq!(slice_reader.is_poisoned(), reader.is_poisoned());
}

/// WIRE_FORMAT_SPEC.md §6, exhaustively: truncate a valid multi-frame stream at
/// EVERY byte offset. Complete frames must be yielded intact and in order; then
/// the cut is a clean EOF if and only if it falls exactly on a frame boundary,
/// otherwise `UnexpectedEof`. Never a wrong payload, never a panic. This
/// subsumes the hand-picked torn-header and torn-checksum-field cases, and runs
/// against both `StreamReader` and `SliceReader` to prove byte-for-byte parity.
fn truncation_sweep<F: Framer, D: Deframer + SliceDeframer>(
    framer: &F,
    make_deframer: impl Fn() -> D,
) {
    let payloads: [&[u8]; 3] = [b"a", b"bb-bb", b"ccc-ccc-ccc"];
    let mut wire = Vec::new();
    let mut boundaries = vec![0usize];
    for p in payloads {
        framer.frame_and_write(&mut wire, p).unwrap();
        boundaries.push(wire.len());
    }

    for cut in 0..=wire.len() {
        let mut reader = StreamReader::new(std::io::Cursor::new(&wire[..cut]), make_deframer());
        let mut slice_reader = SliceReader::new(&wire[..cut], make_deframer());
        let complete = boundaries.iter().filter(|&&b| b > 0 && b <= cut).count();
        for expected in payloads.iter().take(complete) {
            let frame = reader
                .read_message_with_receipt()
                .unwrap()
                .expect("complete frame on Read path");
            let slice_frame = slice_reader
                .read_message_with_receipt()
                .unwrap()
                .expect("complete frame on Slice path");
            assert_eq!(frame.payload, *expected, "cut at {cut}");
            assert_eq!(slice_frame.payload, *expected, "slice cut at {cut}");
            assert_eq!(
                slice_frame.receipt, frame.receipt,
                "receipt parity at {cut}"
            );
            assert_eq!(
                slice_reader.bytes_consumed(),
                reader.bytes_consumed(),
                "bytes_consumed parity at {cut}"
            );
        }
        if boundaries.contains(&cut) {
            assert!(
                reader.read_message().unwrap().is_none(),
                "cut at frame boundary {cut} must be clean EOF"
            );
            assert!(
                slice_reader.read_message().unwrap().is_none(),
                "slice cut at frame boundary {cut} must be clean EOF"
            );
            assert!(!reader.is_poisoned());
            assert!(!slice_reader.is_poisoned());
            assert_eq!(slice_reader.bytes_consumed(), reader.bytes_consumed());
        } else {
            let err = reader.read_message().unwrap_err();
            let slice_err = slice_reader.read_message().unwrap_err();
            assert!(
                matches!(err.kind(), ErrorKind::UnexpectedEof),
                "cut inside a frame at {cut} must be UnexpectedEof, got {err:?}"
            );
            assert!(
                matches!(slice_err.kind(), ErrorKind::UnexpectedEof),
                "slice cut inside a frame at {cut} must be UnexpectedEof, got {slice_err:?}"
            );
            assert!(reader.is_poisoned());
            assert!(slice_reader.is_poisoned());
            assert_eq!(
                slice_reader.bytes_consumed(),
                reader.bytes_consumed(),
                "torn bytes_consumed parity at {cut}"
            );
            assert!(matches!(
                slice_reader.read_message().unwrap_err().kind(),
                ErrorKind::Poisoned
            ));
        }
    }
}

#[test]
fn truncation_sweep_default() {
    truncation_sweep(&DefaultFramer, DefaultDeframer::new);
}

#[cfg(feature = "xxhash")]
#[test]
fn truncation_sweep_checksummed() {
    // Covers every cut inside the merged [len | checksum] header as well as
    // the payload region.
    truncation_sweep(&ChecksumFramer::new(XxHash64::new()), || {
        ChecksumDeframer::new(XxHash64::new())
    });
}

#[cfg(feature = "crc32")]
#[test]
fn truncation_sweep_crc32() {
    truncation_sweep(&ChecksumFramer::new(Crc32::new()), || {
        ChecksumDeframer::new(Crc32::new())
    });
}

#[cfg(feature = "crc16")]
#[test]
fn truncation_sweep_crc16() {
    truncation_sweep(&ChecksumFramer::new(Crc16::new()), || {
        ChecksumDeframer::new(Crc16::new())
    });
}

#[test]
fn configured_bound_rejects_hostile_length_before_allocation() {
    // Purpose: The default accepts every valid FlatBuffer (up to 2 GiB), while
    // untrusted readers normally tighten that further with
    // `with_max_frame_len`. A corrupt header demanding ~4 GiB must be rejected
    // by the configured operational bound before any allocation is sized from
    // attacker-controlled input.
    const LIMIT: usize = 64 * 1024;
    let mut data = u32::MAX.to_le_bytes().to_vec();
    data.extend_from_slice(b"short");

    let mut reader = StreamReader::new(
        std::io::Cursor::new(&data),
        DefaultDeframer::new().with_max_frame_len(LIMIT),
    );
    let err = reader.read_message().unwrap_err();
    match err.into_kind() {
        ErrorKind::InvalidFrame {
            declared_len,
            limit,
            ..
        } => {
            assert_eq!(declared_len, Some(u32::MAX as usize));
            assert_eq!(limit, Some(LIMIT));
        }
        other => panic!("expected InvalidFrame, got {other:?}"),
    }

    let mut slice_reader =
        SliceReader::new(&data, DefaultDeframer::new().with_max_frame_len(LIMIT));
    let slice_err = slice_reader.read_message().unwrap_err();
    match slice_err.into_kind() {
        ErrorKind::InvalidFrame {
            declared_len,
            limit,
            ..
        } => {
            assert_eq!(declared_len, Some(u32::MAX as usize));
            assert_eq!(limit, Some(LIMIT));
        }
        other => panic!("expected InvalidFrame on slice path, got {other:?}"),
    }
    assert_eq!(slice_reader.bytes_consumed(), reader.bytes_consumed());
    assert_eq!(slice_reader.is_poisoned(), reader.is_poisoned());
}

#[cfg(any(feature = "xxhash", feature = "crc32", feature = "crc16"))]
#[test]
fn checksum_configured_bound_rejects_hostile_length_before_allocation() {
    use flatstream::checksum::Checksum;

    fn check<C: Checksum + Copy>(checksum: C) {
        // The checksummed reader consumes the fixed-size checksum field as part
        // of its merged header, then must reject the hostile payload length
        // against the configured bound before sizing the payload buffer.
        const LIMIT: usize = 64 * 1024;
        let mut data = vec![0u8; 4 + C::SIZE];
        data[..4].copy_from_slice(&u32::MAX.to_le_bytes());

        let mut reader = StreamReader::new(
            std::io::Cursor::new(&data),
            ChecksumDeframer::new(checksum).with_max_frame_len(LIMIT),
        );
        let err = reader.read_message().unwrap_err();
        match err.into_kind() {
            ErrorKind::InvalidFrame {
                declared_len,
                limit,
                ..
            } => {
                assert_eq!(declared_len, Some(u32::MAX as usize));
                assert_eq!(limit, Some(LIMIT));
            }
            other => panic!("expected InvalidFrame, got {other:?}"),
        }

        let mut slice_reader = SliceReader::new(
            &data,
            ChecksumDeframer::new(checksum).with_max_frame_len(LIMIT),
        );
        let slice_err = slice_reader.read_message().unwrap_err();
        match slice_err.into_kind() {
            ErrorKind::InvalidFrame {
                declared_len,
                limit,
                ..
            } => {
                assert_eq!(declared_len, Some(u32::MAX as usize));
                assert_eq!(limit, Some(LIMIT));
            }
            other => panic!("expected InvalidFrame on slice path, got {other:?}"),
        }
        assert_eq!(slice_reader.bytes_consumed(), reader.bytes_consumed());
        assert_eq!(slice_reader.is_poisoned(), reader.is_poisoned());
    }

    #[cfg(feature = "xxhash")]
    check(XxHash64::new());
    #[cfg(feature = "crc32")]
    check(Crc32::new());
    #[cfg(feature = "crc16")]
    check(Crc16::new());
}

#[test]
fn default_bound_is_flatbuffers_max_and_wire_ceiling_is_opt_in() {
    // Purpose: the default accepts every valid FlatBuffer — the runtime's own
    // 2 GiB ceiling, bound by construction — and rejects declared lengths
    // above it before allocation; the wire format's full u32 envelope exists
    // only behind an explicit `with_max_frame_len(MAX_WIRE_FRAME_LEN)`.
    assert_eq!(
        DEFAULT_MAX_FRAME_LEN,
        flatbuffers::FLATBUFFERS_MAX_BUFFER_SIZE
    );
    assert_eq!(MAX_WIRE_FRAME_LEN, u32::MAX as usize);
    const { assert!(DEFAULT_MAX_FRAME_LEN < MAX_WIRE_FRAME_LEN) }

    // A declared length above the FlatBuffers maximum is rejected by the
    // default before any allocation is sized from it...
    let mut hostile = u32::MAX.to_le_bytes().to_vec();
    hostile.extend_from_slice(b"short");
    let mut reader = StreamReader::new(std::io::Cursor::new(&hostile), DefaultDeframer::new());
    let err = reader.read_message().unwrap_err();
    match err.into_kind() {
        ErrorKind::InvalidFrame {
            declared_len,
            limit,
            ..
        } => {
            assert_eq!(declared_len, Some(u32::MAX as usize));
            assert_eq!(limit, Some(DEFAULT_MAX_FRAME_LEN));
        }
        other => panic!("expected InvalidFrame, got {other:?}"),
    }

    let mut slice_reader = SliceReader::new(&hostile, DefaultDeframer::new());
    let slice_err = slice_reader.read_message().unwrap_err();
    match slice_err.into_kind() {
        ErrorKind::InvalidFrame {
            declared_len,
            limit,
            ..
        } => {
            assert_eq!(declared_len, Some(u32::MAX as usize));
            assert_eq!(limit, Some(DEFAULT_MAX_FRAME_LEN));
        }
        other => panic!("expected InvalidFrame on slice path, got {other:?}"),
    }

    // ...while a multi-MiB frame over a typical operational bound (16 MiB;
    // scaled down under Miri so the interpreter does not spend hours copying
    // 16 MiB byte-by-byte) reads back byte-identically through the default.
    #[cfg(not(miri))]
    const TIGHT: usize = 16 * 1024 * 1024;
    #[cfg(miri)]
    const TIGHT: usize = 1024;
    let payload = vec![0x5Au8; TIGHT + 1];
    let mut out = Vec::new();
    DefaultFramer.frame_and_write(&mut out, &payload).unwrap();

    let mut bounded = StreamReader::new(
        std::io::Cursor::new(&out),
        DefaultDeframer::new().with_max_frame_len(TIGHT),
    );
    let err = bounded.read_message().unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));

    let mut slice_bounded =
        SliceReader::new(&out, DefaultDeframer::new().with_max_frame_len(TIGHT));
    let slice_err = slice_bounded.read_message().unwrap_err();
    assert!(matches!(slice_err.kind(), ErrorKind::InvalidFrame { .. }));

    let mut default = StreamReader::new(std::io::Cursor::new(&out), DefaultDeframer::new());
    assert_eq!(default.read_message().unwrap().unwrap(), payload);

    let mut slice_default = SliceReader::new(&out, DefaultDeframer::new());
    assert_eq!(slice_default.read_message().unwrap().unwrap(), payload);
}

#[test]
fn high_water_mark_buffer_yields_exact_payloads() {
    // Purpose: After a large message grows the internal buffer, a smaller
    // message must be yielded as exactly its own bytes — no stale suffix from
    // the high-water mark.
    let large = vec![0xABu8; 4096];
    let small = vec![0xCDu8; 16];
    let mut out = Vec::new();
    DefaultFramer.frame_and_write(&mut out, &large).unwrap();
    DefaultFramer.frame_and_write(&mut out, &small).unwrap();

    let mut reader = StreamReader::new(std::io::Cursor::new(out), DefaultDeframer::new());
    assert_eq!(reader.read_message().unwrap().unwrap(), &large[..]);
    assert_eq!(reader.read_message().unwrap().unwrap(), &small[..]);
    assert!(reader.read_message().unwrap().is_none());
}

#[cfg(feature = "xxhash")]
#[test]
fn checksum_field_io_error_propagates_intact() {
    // Purpose: A real I/O error (EIO-like) while reading the checksum field
    // must surface as ErrorKind::Io with its kind preserved — recovery logic
    // treats "torn frame, truncate" and "device fault, fail stop" differently,
    // so collapsing the kind to UnexpectedEof destroys that decision.
    use flatstream::framing::Deframer;
    use std::io::Read;

    /// Yields `good` bytes, then fails every read with a non-EOF error.
    struct FailAfter {
        good: Vec<u8>,
        pos: usize,
    }
    impl Read for FailAfter {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos < self.good.len() {
                let n = buf.len().min(self.good.len() - self.pos);
                buf[..n].copy_from_slice(&self.good[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected device fault",
                ))
            }
        }
    }

    let mut frame = Vec::new();
    ChecksumFramer::new(XxHash64::new())
        .frame_and_write(&mut frame, b"payload")
        .unwrap();
    let deframer = ChecksumDeframer::new(XxHash64::new());

    // Merged-header path: fault lands inside the [len | checksum] header.
    let mut reader = FailAfter {
        good: frame[..5].to_vec(),
        pos: 0,
    };
    let mut buf = Vec::new();
    match deframer
        .read_and_deframe(&mut reader, &mut buf)
        .unwrap_err()
        .into_kind()
    {
        ErrorKind::Io(e) => assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied),
        other => panic!("expected ErrorKind::Io, got {other:?}"),
    }

    // read_after_length path: length already consumed, fault in the checksum field.
    let mut reader = FailAfter {
        good: frame[4..6].to_vec(),
        pos: 0,
    };
    let mut buf = Vec::new();
    match deframer
        .read_after_length(&mut reader, &mut buf, b"payload".len())
        .unwrap_err()
        .into_kind()
    {
        ErrorKind::Io(e) => assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied),
        other => panic!("expected ErrorKind::Io, got {other:?}"),
    }
}

#[cfg(feature = "xxhash")]
#[test]
fn corrupted_checksum_region_returns_mismatch() {
    // Purpose: Corrupting bytes inside the checksum region must be detected and surfaced
    // as a ChecksumMismatch when using the checksum deframer.
    // Build a valid checksummed frame
    let mut out = Vec::new();
    let framer = ChecksumFramer::new(XxHash64::new());
    framer.frame_and_write(&mut out, b"payload").unwrap();

    // Corrupt a byte in the checksum region (bytes 4..12 for xxhash64)
    if out.len() >= 12 {
        out[8] ^= 0xFF;
    }

    let mut reader = StreamReader::new(
        std::io::Cursor::new(&out),
        ChecksumDeframer::new(XxHash64::new()),
    );
    let err = reader.read_message().unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::ChecksumMismatch { .. }));

    let mut slice_reader = SliceReader::new(&out, ChecksumDeframer::new(XxHash64::new()));
    let slice_err = slice_reader.read_message().unwrap_err();
    assert!(matches!(
        slice_err.kind(),
        ErrorKind::ChecksumMismatch { .. }
    ));
    assert_eq!(slice_reader.bytes_consumed(), reader.bytes_consumed());
    assert_eq!(slice_reader.is_poisoned(), reader.is_poisoned());
}

#[test]
fn fuzz_dictionary_length_prefix_boundaries_and_table_root_edges() {
    // Purpose: Deterministic regression test for the boundary length prefixes and
    // FlatBuffers root/vtable edge patterns in `fuzz/dictionary.dict`. Verifies
    // byte-for-byte parity between `StreamReader` and `SliceReader` under both
    // plain and `TableRootValidator`-composed deframers.
    const LIMIT: usize = 1024;

    // Minimal valid 12-byte empty FlatBuffers table:
    // root offset = 8 (at 0..4), vtable = [4, 4] (at 4..8), soffset = 4 (at 8..12).
    let valid_empty_table: [u8; 12] = [
        0x08, 0x00, 0x00, 0x00, 0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x00, 0x00,
    ];
    // Out-of-bounds root offset = 12 in a 12-byte buffer (attempts to read [12..16)).
    let oob_root_table: [u8; 12] = [
        0x0c, 0x00, 0x00, 0x00, 0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x00, 0x00,
    ];
    // Unaligned root offset = 5 (fails TableRootValidator before vtable lookup).
    let unaligned_root: [u8; 8] = [0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    // Zero soffset at root = 4 (fails TableRootValidator vtable offset check).
    let zero_soffset: [u8; 8] = [0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    // Root offset = 4, soffset = -4 (points to vtable at offset 8), but payload is only 8 bytes.
    let oob_vtable: [u8; 8] = [0x04, 0x00, 0x00, 0x00, 0xfc, 0xff, 0xff, 0xff];

    let mut cases: Vec<Vec<u8>> = vec![
        // Empty stream
        Vec::new(),
        // Dictionary boundary length prefixes with empty/short trailing bytes
        0u32.to_le_bytes().to_vec(),
        1u32.to_le_bytes().to_vec(),
        4u32.to_le_bytes().to_vec(),
        8u32.to_le_bytes().to_vec(),
        12u32.to_le_bytes().to_vec(),
        28u32.to_le_bytes().to_vec(),
        64u32.to_le_bytes().to_vec(),
        (LIMIT as u32).to_le_bytes().to_vec(),
        ((LIMIT + 1) as u32).to_le_bytes().to_vec(),
        (DEFAULT_MAX_FRAME_LEN as u32).to_le_bytes().to_vec(),
        ((DEFAULT_MAX_FRAME_LEN as u32) + 1).to_le_bytes().to_vec(),
        u32::MAX.to_le_bytes().to_vec(),
    ];

    // Framed single-frame and multi-frame streams combining valid and invalid tables.
    for payload in [
        &[][..],
        &[0x00][..],
        &[0x04, 0x00, 0x00, 0x00][..],
        &valid_empty_table[..],
        &oob_root_table[..],
        &unaligned_root[..],
        &zero_soffset[..],
        &oob_vtable[..],
    ] {
        let mut framed = Vec::new();
        DefaultFramer.frame_and_write(&mut framed, payload).unwrap();
        cases.push(framed);
    }

    // Multi-frame: valid empty table followed by unaligned root, then valid empty table.
    let mut multi_validation_fail = Vec::new();
    DefaultFramer
        .frame_and_write(&mut multi_validation_fail, &valid_empty_table)
        .unwrap();
    DefaultFramer
        .frame_and_write(&mut multi_validation_fail, &unaligned_root)
        .unwrap();
    DefaultFramer
        .frame_and_write(&mut multi_validation_fail, &valid_empty_table)
        .unwrap();
    cases.push(multi_validation_fail);

    // Multi-frame: valid empty table followed by over-limit length header.
    let mut multi_over_limit = Vec::new();
    DefaultFramer
        .frame_and_write(&mut multi_over_limit, &valid_empty_table)
        .unwrap();
    multi_over_limit.extend_from_slice(&((LIMIT + 1) as u32).to_le_bytes());
    cases.push(multi_over_limit);

    for data in &cases {
        for validate in [false, true] {
            if !validate {
                let deframer = DefaultDeframer::new().with_max_frame_len(LIMIT);
                assert_reader_slice_parity(data, deframer);
            } else {
                let deframer = DefaultDeframer::new()
                    .with_max_frame_len(LIMIT)
                    .with_validator(TableRootValidator::new());
                assert_reader_slice_parity(data, deframer);
            }
        }
    }
}

#[cfg(any(feature = "xxhash", feature = "crc32", feature = "crc16"))]
#[test]
fn fuzz_promoted_checksum_and_validator_multi_frame_parity() {
    use flatstream::checksum::Checksum;

    fn run_for_checksum<C: Checksum + Copy>(checksum: C) {
        const LIMIT: usize = 512;
        let valid_empty_table: [u8; 12] = [
            0x08, 0x00, 0x00, 0x00, 0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x00, 0x00,
        ];
        let unaligned_root: [u8; 8] = [0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        let framer = ChecksumFramer::new(checksum);

        // Case 1: Frame 0 valid table, Frame 1 valid checksum but invalid table root.
        let mut s1 = Vec::new();
        framer.frame_and_write(&mut s1, &valid_empty_table).unwrap();
        let f0_end = s1.len();
        framer.frame_and_write(&mut s1, &unaligned_root).unwrap();
        let f1_end = s1.len();

        let deframer = ChecksumDeframer::new(checksum)
            .with_max_frame_len(LIMIT)
            .with_validator(TableRootValidator::new());
        let mut sr = StreamReader::new(std::io::Cursor::new(&s1), deframer);
        let mut br = SliceReader::new(&s1, deframer);
        let sf0 = sr.read_message_with_receipt().unwrap().unwrap();
        let bf0 = br.read_message_with_receipt().unwrap().unwrap();
        assert_eq!(sf0.payload, &valid_empty_table[..]);
        assert_eq!(bf0.payload, &valid_empty_table[..]);
        assert_eq!(sf0.receipt, bf0.receipt);
        assert_eq!(sr.bytes_consumed(), f0_end as u64);
        assert_eq!(br.bytes_consumed(), f0_end as u64);

        let serr = sr.read_message_with_receipt().unwrap_err();
        let berr = br.read_message_with_receipt().unwrap_err();
        assert!(matches!(serr.kind(), ErrorKind::ValidationFailed { .. }));
        assert!(matches!(berr.kind(), ErrorKind::ValidationFailed { .. }));
        assert_eq!(sr.bytes_consumed(), f1_end as u64);
        assert_eq!(br.bytes_consumed(), f1_end as u64);
        assert!(sr.is_poisoned());
        assert!(br.is_poisoned());

        // Case 2: Frame 0 valid table, Frame 1 corrupted checksum byte.
        let mut s2 = Vec::new();
        framer.frame_and_write(&mut s2, &valid_empty_table).unwrap();
        framer.frame_and_write(&mut s2, &valid_empty_table).unwrap();
        s2[f0_end + 4] ^= 0x80; // flip first checksum byte of Frame 1
        assert_reader_slice_parity(&s2, deframer);

        // Case 3: Frame 0 valid table, Frame 1 over-bound length prefix.
        let mut s3 = Vec::new();
        framer.frame_and_write(&mut s3, &valid_empty_table).unwrap();
        s3.extend_from_slice(&((LIMIT + 1) as u32).to_le_bytes());
        s3.extend(std::iter::repeat_n(0xAAu8, C::SIZE));
        assert_reader_slice_parity(&s3, deframer);
    }

    #[cfg(feature = "xxhash")]
    run_for_checksum(XxHash64::new());
    #[cfg(feature = "crc32")]
    run_for_checksum(Crc32::new());
    #[cfg(feature = "crc16")]
    run_for_checksum(Crc16::new());
}

fn assert_reader_slice_parity<D: Deframer + SliceDeframer + Copy>(data: &[u8], deframer: D) {
    let mut sr = StreamReader::new(std::io::Cursor::new(data), deframer);
    let mut br = SliceReader::new(data, deframer);
    loop {
        match (
            sr.read_message_with_receipt(),
            br.read_message_with_receipt(),
        ) {
            (Ok(Some(sf)), Ok(Some(bf))) => {
                assert_eq!(sf.payload, bf.payload);
                assert_eq!(sf.receipt, bf.receipt);
                assert_eq!(sr.bytes_consumed(), br.bytes_consumed());
                assert_eq!(sr.is_poisoned(), br.is_poisoned());
            }
            (Ok(None), Ok(None)) => {
                assert_eq!(sr.bytes_consumed(), br.bytes_consumed());
                assert_eq!(sr.is_poisoned(), br.is_poisoned());
                break;
            }
            (Err(se), Err(be)) => {
                assert_eq!(
                    std::mem::discriminant(se.kind()),
                    std::mem::discriminant(be.kind()),
                    "error mismatch: {se:?} vs {be:?}"
                );
                assert_eq!(sr.bytes_consumed(), br.bytes_consumed());
                assert_eq!(sr.is_poisoned(), br.is_poisoned());
                if sr.is_poisoned() {
                    assert!(matches!(
                        sr.read_message().unwrap_err().kind(),
                        ErrorKind::Poisoned
                    ));
                    assert!(matches!(
                        br.read_message().unwrap_err().kind(),
                        ErrorKind::Poisoned
                    ));
                }
                break;
            }
            (s, b) => panic!("parity mismatch: {s:?} vs {b:?}"),
        }
    }
}
