#![no_main]
use flatstream::checksum::Checksum;
use flatstream::{
    ChecksumDeframer, ChecksumFramer, Crc16, Crc32, Deframer, DeframerExt, ErrorKind, Framer,
    SliceDeframer, SliceReader, StreamReader, TableRootValidator, XxHash64,
};
use libfuzzer_sys::fuzz_target;
use std::io::Cursor;

// The deframers default to the FlatBuffers maximum (2 GiB), so untrusted input
// is read through an explicitly tightened bound (the recommended setup).
const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

fn same_error_kind(a: &ErrorKind, b: &ErrorKind) -> bool {
    match (a, b) {
        (ErrorKind::UnexpectedEof, ErrorKind::UnexpectedEof)
        | (ErrorKind::Poisoned, ErrorKind::Poisoned) => true,
        (
            ErrorKind::InvalidFrame {
                message: ma,
                declared_len: da,
                buffer_len: ba,
                limit: la,
            },
            ErrorKind::InvalidFrame {
                message: mb,
                declared_len: db,
                buffer_len: bb,
                limit: lb,
            },
        ) => ma == mb && da == db && ba == bb && la == lb,
        (
            ErrorKind::ChecksumMismatch {
                expected: ea,
                calculated: ca,
            },
            ErrorKind::ChecksumMismatch {
                expected: eb,
                calculated: cb,
            },
        ) => ea == eb && ca == cb,
        (
            ErrorKind::ValidationFailed {
                validator: va,
                reason: ra,
            },
            ErrorKind::ValidationFailed {
                validator: vb,
                reason: rb,
            },
        ) => va == vb && ra == rb,
        (ErrorKind::Io(ia), ErrorKind::Io(ib)) => ia.kind() == ib.kind(),
        _ => false,
    }
}

fn assert_parity<D: Deframer + SliceDeframer + Copy>(data: &[u8], deframer: D) {
    let mut stream_reader = StreamReader::new(Cursor::new(data), deframer);
    let mut slice_reader = SliceReader::new(data, deframer);

    loop {
        let s_res = stream_reader.read_message_with_receipt();
        let b_res = slice_reader.read_message_with_receipt();

        match (s_res, b_res) {
            (Ok(Some(sf)), Ok(Some(bf))) => {
                assert!(sf.payload.len() <= MAX_FRAME_LEN);
                assert_eq!(sf.payload, bf.payload);
                assert_eq!(sf.receipt, bf.receipt);
                assert_eq!(
                    stream_reader.bytes_consumed(),
                    slice_reader.bytes_consumed()
                );
                assert_eq!(stream_reader.is_poisoned(), slice_reader.is_poisoned());
            }
            (Ok(None), Ok(None)) => {
                assert_eq!(
                    stream_reader.bytes_consumed(),
                    slice_reader.bytes_consumed()
                );
                assert_eq!(stream_reader.is_poisoned(), slice_reader.is_poisoned());
                break;
            }
            (Err(se), Err(be)) => {
                assert!(
                    same_error_kind(se.kind(), be.kind()),
                    "error mismatch: {:?} vs {:?}",
                    se,
                    be
                );
                assert_eq!(
                    stream_reader.bytes_consumed(),
                    slice_reader.bytes_consumed()
                );
                assert_eq!(stream_reader.is_poisoned(), slice_reader.is_poisoned());
                if stream_reader.is_poisoned() {
                    let s_after = stream_reader.read_message_with_receipt().unwrap_err();
                    let b_after = slice_reader.read_message_with_receipt().unwrap_err();
                    assert!(matches!(s_after.kind(), ErrorKind::Poisoned));
                    assert!(matches!(b_after.kind(), ErrorKind::Poisoned));
                    assert_eq!(
                        stream_reader.bytes_consumed(),
                        slice_reader.bytes_consumed()
                    );
                }
                break;
            }
            (s, b) => panic!("parity mismatch: {:?} vs {:?}", s, b),
        }
    }
}

fn exercise_checksum<C: Checksum + Copy>(data: &[u8], checksum: C) {
    // Arbitrary bytes must never panic, any yielded payload must respect the
    // configured allocation bound, and StreamReader and SliceReader must exhibit
    // byte-for-byte parity on frames, receipts, error kinds, bytes_consumed(),
    // and fail-stop poisoning.
    let deframer = ChecksumDeframer::new(checksum).with_max_frame_len(MAX_FRAME_LEN);
    assert_parity(data, deframer);

    let validating = deframer.with_validator(TableRootValidator::new());
    assert_parity(data, validating);

    // Any payload framed with the matching algorithm must read back identically
    // on both StreamReader and SliceReader.
    if data.len() <= MAX_FRAME_LEN {
        let mut framed = Vec::new();
        ChecksumFramer::new(checksum)
            .frame_and_write(&mut framed, data)
            .unwrap();
        let deframer = ChecksumDeframer::new(checksum).with_max_frame_len(MAX_FRAME_LEN);
        let mut s_reader = StreamReader::new(Cursor::new(&framed), deframer);
        let mut b_reader = SliceReader::new(&framed, deframer);

        let sf = s_reader.read_message_with_receipt().unwrap().unwrap();
        let bf = b_reader.read_message_with_receipt().unwrap().unwrap();
        assert_eq!(sf.payload, data);
        assert_eq!(bf.payload, data);
        assert_eq!(sf.receipt, bf.receipt);
        assert!(s_reader.read_message().unwrap().is_none());
        assert!(b_reader.read_message().unwrap().is_none());
    }
}

// Exercise every built-in checksum width and implementation for each input.
fuzz_target!(|data: &[u8]| {
    exercise_checksum(data, XxHash64::new());
    exercise_checksum(data, Crc32::new());
    exercise_checksum(data, Crc16::new());
});
