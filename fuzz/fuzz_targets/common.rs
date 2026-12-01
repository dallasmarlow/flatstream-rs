use flatstream::{
    read_frame_at, recover_with, Deframer, ErrorKind, FrameReceipt, RecoveryEnd, RetrySafeDeframer,
    SliceDeframer, SliceReader, StreamReader,
};
use std::io::Cursor;

// The deframers default to the FlatBuffers maximum (2 GiB), so untrusted input
// is read through an explicitly tightened bound (the recommended setup).
// Arbitrary bytes must never panic, hang, or allocate past that bound; every
// yielded payload respects it, and StreamReader, SliceReader, recover_with, and
// read_frame_at must exhibit byte-for-byte parity on frames, receipts, error
// kinds, bytes_consumed(), and fail-stop poisoning.
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

pub fn same_error_kind(a: &ErrorKind, b: &ErrorKind) -> bool {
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

pub fn assert_parity<D: Deframer + SliceDeframer + RetrySafeDeframer + Copy>(
    data: &[u8],
    deframer: D,
) {
    let mut stream_reader = StreamReader::new(Cursor::new(data), deframer);
    let mut slice_reader = SliceReader::new(data, deframer);
    let mut expected_frames: Vec<FrameReceipt> = Vec::new();
    let mut last_good_offset = 0u64;

    let terminal_err = loop {
        let s_res = stream_reader.read_message_with_receipt();
        let b_res = slice_reader.read_message_with_receipt();

        match (s_res, b_res) {
            (Ok(Some(sf)), Ok(Some(bf))) => {
                assert!(sf.payload.len() <= MAX_FRAME_LEN);
                assert_eq!(sf.payload, bf.payload);
                assert_eq!(sf.receipt, bf.receipt);
                let receipt = sf.receipt;
                assert_eq!(
                    stream_reader.bytes_consumed(),
                    slice_reader.bytes_consumed()
                );
                assert_eq!(stream_reader.is_poisoned(), slice_reader.is_poisoned());
                expected_frames.push(receipt);
                last_good_offset = slice_reader.bytes_consumed();
            }
            (Ok(None), Ok(None)) => {
                assert_eq!(
                    stream_reader.bytes_consumed(),
                    slice_reader.bytes_consumed()
                );
                assert_eq!(stream_reader.is_poisoned(), slice_reader.is_poisoned());
                break None;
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
                break Some(se.into_kind());
            }
            (s, b) => panic!("parity mismatch: {:?} vs {:?}", s, b),
        }
    };

    let mut scratch = Vec::new();
    let mut recovered_receipts = Vec::new();
    let rec_res = recover_with(Cursor::new(data), deframer, &mut scratch, |frame| {
        let start = usize::try_from(frame.receipt.frame_start).unwrap();
        let end = usize::try_from(frame.receipt.end()).unwrap();
        assert_eq!(frame.payload, &data[end - frame.payload.len()..end]);
        assert!(start < end);
        recovered_receipts.push(frame.receipt);
        Ok(())
    });

    match (&terminal_err, &rec_res) {
        (None, Ok(report)) => {
            assert_eq!(report.end, RecoveryEnd::CleanEof);
            assert_eq!(report.frames, expected_frames.len() as u64);
            assert_eq!(recovered_receipts, expected_frames);
            assert_eq!(report.last_good_offset, data.len() as u64);
            assert_eq!(report.last_good_offset, last_good_offset);
        }
        (Some(ErrorKind::UnexpectedEof), Ok(report)) => {
            assert_eq!(report.end, RecoveryEnd::TornTail);
            assert_eq!(report.frames, expected_frames.len() as u64);
            assert_eq!(recovered_receipts, expected_frames);
            assert_eq!(report.last_good_offset, last_good_offset);
        }
        (Some(reader_kind), Err(rec_err)) => {
            assert_eq!(recovered_receipts, expected_frames);
            assert!(
                same_error_kind(reader_kind, rec_err.kind()),
                "Reader vs recover error mismatch: {:?} vs {:?}",
                reader_kind,
                rec_err
            );
        }
        (r, rec) => panic!("Reader vs recover divergence: {:?} vs {:?}", r, rec),
    }

    // Stateless positioned lookup parity: every recovered receipt must roundtrip
    // identically through `read_frame_at` while reusing `scratch`.
    for &receipt in &expected_frames {
        let rf = read_frame_at(
            &mut Cursor::new(data),
            &deframer,
            receipt.frame_start,
            &mut scratch,
        )
        .unwrap()
        .unwrap();
        assert_eq!(rf.receipt, receipt);
        let end = usize::try_from(receipt.end()).unwrap();
        assert_eq!(rf.payload, &data[end - rf.payload.len()..end]);
    }

    // Terminal boundary parity at `last_good_offset`.
    let tail_res = read_frame_at(
        &mut Cursor::new(data),
        &deframer,
        last_good_offset,
        &mut scratch,
    );
    match (&terminal_err, tail_res) {
        (None, Ok(None)) => {}
        (Some(ErrorKind::UnexpectedEof), Err(tail_err)) => {
            assert!(
                matches!(tail_err.kind(), ErrorKind::UnexpectedEof),
                "expected UnexpectedEof from read_frame_at at TornTail, got {:?}",
                tail_err
            );
        }
        (Some(reader_kind), Err(tail_err)) => {
            assert!(
                same_error_kind(reader_kind, tail_err.kind()),
                "Reader vs read_frame_at error mismatch: {:?} vs {:?}",
                reader_kind,
                tail_err
            );
        }
        (expected, actual) => panic!(
            "Reader vs read_frame_at tail divergence: {:?} vs {:?}",
            expected, actual
        ),
    }
}
