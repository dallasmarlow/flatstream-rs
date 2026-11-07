use flatstream::framing::FramerExt;
use flatstream::*;
use proptest::prelude::*;
use std::io::Cursor;

// Typed reading property tests using simple string roots
struct StrRoot;

impl<'a> StreamDeserialize<'a> for StrRoot {
    type Root = &'a str;
    fn from_payload(payload: &'a [u8]) -> Result<Self::Root> {
        flatbuffers::root::<&'a str>(payload).map_err(Error::from)
    }
}

proptest! {
    #[test]
    fn roundtrip_default_deframer(ref data in proptest::collection::vec(any::<u8>(), 0..1024)) {
        // Purpose: For arbitrary payloads up to 1 KiB, default framing + deframing roundtrips exactly.
        // frame
        let mut out = Vec::new();
        DefaultFramer.frame_and_write(&mut out, data).unwrap();
        // deframe
        let mut buf = Vec::new();
        let mut cur = Cursor::new(&out);
        let n = DefaultDeframer::new().read_and_deframe(&mut cur, &mut buf).unwrap().unwrap();
        prop_assert_eq!(&buf[..n], &data[..]);

        let mut pos = 0usize;
        let range = DefaultDeframer::new().deframe_slice(&out, &mut pos).unwrap().unwrap();
        prop_assert_eq!(&out[range], &data[..]);
        prop_assert_eq!(pos, out.len());
    }
}

const MAX_PROPTEST_PAYLOAD_SIZE: usize = 2048;

proptest! {
    #[test]
    fn bounded_roundtrip(ref data in proptest::collection::vec(any::<u8>(), 0..MAX_PROPTEST_PAYLOAD_SIZE)) {
        // Purpose: Under a shared bound, bounded framer/deframer roundtrip arbitrary data.
        let limit = MAX_PROPTEST_PAYLOAD_SIZE + 1;
        let framer = DefaultFramer.bounded(limit);
        let deframer = DefaultDeframer::new().with_max_frame_len(limit);

        // frame
        let mut out = Vec::new();
        framer.frame_and_write(&mut out, data).unwrap();

        // deframe
        let mut buf = Vec::new();
        let mut cur = Cursor::new(&out);
        let n = deframer.read_and_deframe(&mut cur, &mut buf).unwrap().unwrap();
        prop_assert_eq!(&buf[..n], &data[..]);

        let mut pos = 0usize;
        let range = deframer.deframe_slice(&out, &mut pos).unwrap().unwrap();
        prop_assert_eq!(&out[range], &data[..]);
        prop_assert_eq!(pos, out.len());
    }

    #[cfg(feature="crc32")]
    #[test]
    fn checksum_crc32_roundtrip(ref data in proptest::collection::vec(any::<u8>(), 0..MAX_PROPTEST_PAYLOAD_SIZE)) {
        // Purpose: CRC32-framed streams roundtrip arbitrary data through checksum deframing.
        let framer = ChecksumFramer::new(Crc32::new());
        let deframer = ChecksumDeframer::new(Crc32::new());

        let mut out = Vec::new();
        framer.frame_and_write(&mut out, data).unwrap();

        let mut buf = Vec::new();
        let mut cur = Cursor::new(&out);
        let n = deframer.read_and_deframe(&mut cur, &mut buf).unwrap().unwrap();
        prop_assert_eq!(&buf[..n], &data[..]);

        let mut pos = 0usize;
        let range = deframer.deframe_slice(&out, &mut pos).unwrap().unwrap();
        prop_assert_eq!(&out[range], &data[..]);
        prop_assert_eq!(pos, out.len());
    }
}

// Additional typed read properties
proptest! {
    #[test]
    fn typed_roundtrip_strings(ref s in "[a-zA-Z0-9 _-]{0,128}") {
        // Purpose: Typed reading returns the same string root as encoded, across arbitrary strings.
        // frame
        let mut out = Vec::new();
        let mut builder = flatbuffers::FlatBufferBuilder::new();
        let str_off = builder.create_string(s);
        builder.finish(str_off, None);
        DefaultFramer.frame_and_write(&mut out, builder.finished_data()).unwrap();

        // deframe and typed process
        let mut reader = StreamReader::new(Cursor::new(&out), DefaultDeframer::new());
        let mut seen = None;
        reader.process_typed::<StrRoot, _>(|root| { seen = Some(root.to_string()); Ok(()) }).unwrap();
        prop_assert_eq!(seen.as_deref(), Some(&s[..]));

        let mut slice_reader = SliceReader::new(&out, DefaultDeframer::new());
        let mut slice_seen = None;
        slice_reader.process_typed::<StrRoot, _>(|root| { slice_seen = Some(root); Ok(()) }).unwrap();
        prop_assert_eq!(slice_seen, Some(&s[..]));
    }
}

fn same_error_kind(a: &ErrorKind, b: &ErrorKind) -> bool {
    match (a, b) {
        (ErrorKind::UnexpectedEof, ErrorKind::UnexpectedEof)
        | (ErrorKind::Poisoned, ErrorKind::Poisoned) => true,
        (
            ErrorKind::InvalidFrame {
                declared_len: d1,
                limit: l1,
                ..
            },
            ErrorKind::InvalidFrame {
                declared_len: d2,
                limit: l2,
                ..
            },
        ) => d1 == d2 && l1 == l2,
        (
            ErrorKind::ChecksumMismatch {
                expected: e1,
                calculated: c1,
            },
            ErrorKind::ChecksumMismatch {
                expected: e2,
                calculated: c2,
            },
        ) => e1 == e2 && c1 == c2,
        (
            ErrorKind::ValidationFailed {
                validator: v1,
                reason: r1,
            },
            ErrorKind::ValidationFailed {
                validator: v2,
                reason: r2,
            },
        ) => v1 == v2 && r1 == r2,
        _ => false,
    }
}

fn assert_reader_parity<D: Deframer + SliceDeframer + Clone>(
    wire: &[u8],
    deframer: D,
    start_offset: u64,
) {
    let mut stream_reader = StreamReader::new(Cursor::new(wire), deframer.clone())
        .with_start_offset(start_offset)
        .unwrap();
    let mut slice_reader = SliceReader::new(wire, deframer)
        .with_start_offset(start_offset)
        .unwrap();

    loop {
        let r_res = stream_reader
            .read_message_with_receipt()
            .map(|opt| opt.map(|f| (f.payload.to_vec(), f.receipt)));
        let s_res = slice_reader
            .read_message_with_receipt()
            .map(|opt| opt.map(|f| (f.payload.to_vec(), f.receipt)));

        assert_eq!(
            slice_reader.bytes_consumed(),
            stream_reader.bytes_consumed(),
            "bytes_consumed diverged"
        );
        assert_eq!(
            slice_reader.is_poisoned(),
            stream_reader.is_poisoned(),
            "is_poisoned diverged"
        );

        match (r_res, s_res) {
            (Ok(Some((r_pay, r_rec))), Ok(Some((s_pay, s_rec)))) => {
                assert_eq!(s_pay, r_pay);
                assert_eq!(s_rec, r_rec);
            }
            (Ok(None), Ok(None)) => break,
            (Err(r_err), Err(s_err)) => {
                assert!(
                    same_error_kind(r_err.kind(), s_err.kind()),
                    "error kind diverged: Read={:?}, Slice={:?}",
                    r_err.kind(),
                    s_err.kind()
                );
                // One more step after error to verify poisoned/retry parity.
                let r_next = stream_reader.read_message().err().map(Error::into_kind);
                let s_next = slice_reader.read_message().err().map(Error::into_kind);
                assert_eq!(r_next.is_some(), s_next.is_some());
                if let (Some(rk), Some(sk)) = (r_next, s_next) {
                    assert!(same_error_kind(&rk, &sk));
                }
                assert_eq!(
                    slice_reader.bytes_consumed(),
                    stream_reader.bytes_consumed()
                );
                assert_eq!(slice_reader.is_poisoned(), stream_reader.is_poisoned());
                break;
            }
            (r_other, s_other) => {
                panic!("outcome diverged: Read={r_other:?}, Slice={s_other:?}");
            }
        }
    }
}

proptest! {
    #[test]
    fn parity_on_arbitrary_wire_bytes(
        ref wire in proptest::collection::vec(any::<u8>(), 0..512),
        limit in 1usize..128,
        start_offset in 0u64..100_000,
    ) {
        let deframer = DefaultDeframer::new().with_max_frame_len(limit);
        assert_reader_parity(wire, deframer, start_offset);
    }

    #[test]
    fn parity_on_multi_frame_with_optional_cut_and_flip(
        ref payloads in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..128), 0..8),
        cut_ratio in 0usize..=100,
        flip_idx in any::< Option<usize> >(),
        limit in 32usize..256,
        start_offset in 0u64..50_000,
    ) {
        let mut wire = Vec::new();
        for p in payloads {
            DefaultFramer.frame_and_write(&mut wire, p).unwrap();
        }
        if let Some(idx) = flip_idx {
            if !wire.is_empty() {
                let target = idx % wire.len();
                wire[target] ^= 0x5A;
            }
        }
        let cut = (wire.len() * cut_ratio) / 100;
        let deframer = DefaultDeframer::new()
            .with_max_frame_len(limit)
            .with_validator(SizeValidator::new(0, limit.min(96)));
        assert_reader_parity(&wire[..cut], deframer, start_offset);
    }

    #[cfg(feature = "crc32")]
    #[test]
    fn parity_on_crc32_multi_frame_with_optional_cut_and_flip(
        ref payloads in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..128), 0..8),
        cut_ratio in 0usize..=100,
        flip_idx in any::< Option<usize> >(),
        limit in 32usize..256,
        start_offset in 0u64..50_000,
    ) {
        let framer = ChecksumFramer::new(Crc32::new());
        let mut wire = Vec::new();
        for p in payloads {
            framer.frame_and_write(&mut wire, p).unwrap();
        }
        if let Some(idx) = flip_idx {
            if !wire.is_empty() {
                let target = idx % wire.len();
                wire[target] ^= 0x5A;
            }
        }
        let cut = (wire.len() * cut_ratio) / 100;
        let deframer = ChecksumDeframer::new(Crc32::new())
            .with_max_frame_len(limit)
            .with_validator(SizeValidator::new(0, limit.min(96)));
        assert_reader_parity(&wire[..cut], deframer, start_offset);
    }
}
