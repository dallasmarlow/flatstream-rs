use flatstream::framing::{DeframerExt, FramerExt};
use flatstream::*;
use std::cell::Cell;

#[test]
fn bounded_observed_framer_works() {
    // Purpose: The fluent-composed framer (bounded + observed) should invoke the
    // observer on valid payloads and reject oversized payloads with InvalidFrame.
    let seen = Cell::new(false);
    let framer = DefaultFramer.bounded(128).observed(|p| {
        seen.set(true);
        assert!(!p.is_empty());
    });

    // Valid payload
    let mut ok = Vec::new();
    framer.frame_and_write(&mut ok, b"valid").unwrap();
    assert!(seen.get());

    // Invalid payload
    let mut sink = Vec::new();
    let err = framer.frame_and_write(&mut sink, &[0u8; 200]).unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidFrame { .. }));
}

#[test]
fn bounded_observed_deframer_works() {
    // Purpose: The fluent-composed deframer (bounded + observed) should enforce the
    // max length and invoke the observer with a payload that fits the bound.
    let seen = Cell::new(false);
    let deframer = DefaultDeframer::new()
        .with_max_frame_len(128)
        .observed(|p| {
            seen.set(true);
            assert!(p.len() <= 128);
        });

    // Frame a valid payload
    let mut out = Vec::new();
    DefaultFramer.frame_and_write(&mut out, b"valid").unwrap();

    // Read it back
    let mut buf = Vec::new();
    let mut cur = std::io::Cursor::new(&out);
    deframer
        .read_and_deframe(&mut cur, &mut buf)
        .unwrap()
        .unwrap();
    assert!(seen.get());

    // And via SliceReader / SliceDeframer
    seen.set(false);
    let mut slice_reader = SliceReader::new(&out, deframer);
    assert_eq!(slice_reader.read_message().unwrap().unwrap(), b"valid");
    assert!(seen.get());
    assert!(slice_reader.read_message().unwrap().is_none());
}

#[test]
fn slice_reader_adapter_composition_matches_stream_reader_order_and_failures() {
    let mut wire = Vec::new();
    DefaultFramer.frame_and_write(&mut wire, b"ok").unwrap();
    DefaultFramer
        .frame_and_write(&mut wire, b"too-long-for-validator")
        .unwrap();

    // Validator inside observer: observer must NOT fire on the rejected frame.
    let stream_obs = Cell::new(0usize);
    let slice_obs = Cell::new(0usize);
    let mut stream_reader = StreamReader::new(
        std::io::Cursor::new(&wire),
        DefaultDeframer::new()
            .with_max_frame_len(64)
            .with_validator(SizeValidator::new(1, 4))
            .observed(|_| stream_obs.set(stream_obs.get() + 1)),
    );
    let mut slice_reader = SliceReader::new(
        &wire,
        DefaultDeframer::new()
            .with_max_frame_len(64)
            .with_validator(SizeValidator::new(1, 4))
            .observed(|_| slice_obs.set(slice_obs.get() + 1)),
    );

    assert_eq!(stream_reader.read_message().unwrap().unwrap(), b"ok");
    assert_eq!(slice_reader.read_message().unwrap().unwrap(), b"ok");
    assert_eq!(stream_obs.get(), 1);
    assert_eq!(slice_obs.get(), 1);

    let r_err = stream_reader.read_message().unwrap_err();
    let s_err = slice_reader.read_message().unwrap_err();
    assert!(matches!(r_err.kind(), ErrorKind::ValidationFailed { .. }));
    assert!(matches!(s_err.kind(), ErrorKind::ValidationFailed { .. }));
    assert_eq!(stream_obs.get(), 1, "observer must not see failed frame");
    assert_eq!(
        slice_obs.get(),
        1,
        "slice observer must not see failed frame"
    );
    assert_eq!(
        slice_reader.bytes_consumed(),
        stream_reader.bytes_consumed()
    );
    assert!(slice_reader.is_poisoned());
    assert!(stream_reader.is_poisoned());
}

#[cfg(feature = "crc32")]
#[test]
fn slice_reader_checksummed_validating_observed_pipeline() {
    let mut wire = Vec::new();
    let framer = ChecksumFramer::new(Crc32::new());
    framer.frame_and_write(&mut wire, b"alpha").unwrap();
    framer.frame_and_write(&mut wire, b"beta").unwrap();

    let observed = Cell::new(0usize);
    let deframer = ChecksumDeframer::new(Crc32::new())
        .with_max_frame_len(64)
        .with_validator(SizeValidator::new(1, 16))
        .observed(|_| observed.set(observed.get() + 1));

    let mut reader = SliceReader::new(&wire, deframer);
    let f1 = reader.read_message_with_receipt().unwrap().unwrap();
    let f2 = reader.read_message_with_receipt().unwrap().unwrap();
    assert!(reader.read_message().unwrap().is_none());
    assert_eq!(f1.payload, b"alpha");
    assert_eq!(f2.payload, b"beta");
    assert_eq!(observed.get(), 2);
}
