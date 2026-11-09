use flatbuffers::FlatBufferBuilder;
use flatstream::*;
use std::io::Cursor;

struct StrRoot;

impl<'a> StreamDeserialize<'a> for StrRoot {
    type Root = &'a str;

    fn from_payload(payload: &'a [u8]) -> Result<Self::Root> {
        flatbuffers::root::<&'a str>(payload).map_err(Error::from)
    }
}

fn build_string_messages(count: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let framer = DefaultFramer;
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), framer);
    let mut builder = FlatBufferBuilder::new();
    for i in 0..count {
        builder.reset();
        let s = builder.create_string(&format!("message {i}"));
        builder.finish(s, None);
        writer.write_finished(&mut builder).unwrap();
    }
    buf
}

#[test]
fn typed_read_default_deframer() {
    // Purpose: Typed processing with DefaultDeframer yields expected roots and counts.
    let data = build_string_messages(3);
    let mut reader = StreamReader::new(Cursor::new(&data), DefaultDeframer::new());
    let mut count = 0;
    reader
        .process_typed::<StrRoot, _>(|root| {
            assert!(root.starts_with("message "));
            count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(count, 3);
}

#[test]
fn typed_messages_iterator_default() {
    // Purpose: The typed iterator yields the same number of roots with expected content.
    let data = build_string_messages(3);
    let mut reader = StreamReader::new(Cursor::new(&data), DefaultDeframer::new());
    let mut it = reader.typed_messages::<StrRoot>();
    let mut count = 0;
    while let Some(root) = it.next().unwrap() {
        assert!(root.starts_with("message "));
        count += 1;
    }
    assert_eq!(count, 3);
}

#[test]
fn process_typed_with_payload_passes_both() {
    // Purpose: process_typed_with_payload passes both the typed root and the raw payload slice.
    let data = build_string_messages(1);
    let mut reader = StreamReader::new(Cursor::new(&data), DefaultDeframer::new());
    let mut saw = false;
    reader
        .process_typed_with_payload::<StrRoot, _>(|root, payload| {
            assert_eq!(root, flatbuffers::root::<&str>(payload).unwrap());
            saw = true;
            Ok(())
        })
        .unwrap();
    assert!(saw);
}

#[cfg(feature = "unsafe_typed")]
#[test]
fn process_typed_unchecked_skips_verification() {
    // Purpose: Unchecked typed processing skips verification but still iterates the same count.
    let data = build_string_messages(2);
    let mut reader = StreamReader::new(Cursor::new(&data), DefaultDeframer::new());
    let mut count = 0;
    // SAFETY: `build_string_messages` constructs every payload with a
    // FlatBufferBuilder as the `&str` root expected by `StrRoot`.
    unsafe {
        reader
            .process_typed_unchecked::<StrRoot, _>(|_root| {
                count += 1;
                Ok(())
            })
            .unwrap();
    }
    assert_eq!(count, 2);
}

#[test]
fn typed_read_bounded_deframer() {
    // Purpose: Typed reading works equivalently through a tightened max_frame_len.
    let data = build_string_messages(3);
    let deframer = DefaultDeframer::new().with_max_frame_len(1 << 20);
    let mut reader = StreamReader::new(Cursor::new(&data), deframer);
    let mut count = 0;
    reader
        .process_typed::<StrRoot, _>(|_| {
            count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(count, 3);
}

#[cfg(feature = "xxhash")]
#[test]
fn typed_read_checksum_xxhash64() {
    // Purpose: Typed reading works with checksum framing/deframing (XXHash64).
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), ChecksumFramer::new(XxHash64::new()));
    let mut builder = FlatBufferBuilder::new();
    for i in 0..3 {
        builder.reset();
        let s = builder.create_string(&format!("message {i}"));
        builder.finish(s, None);
        writer.write_finished(&mut builder).unwrap();
    }
    let mut reader = StreamReader::new(Cursor::new(&buf), ChecksumDeframer::new(XxHash64::new()));
    let mut count = 0;
    reader
        .process_typed::<StrRoot, _>(|_| {
            count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(count, 3);
}

#[cfg(feature = "crc32")]
#[test]
fn typed_read_checksum_crc32() {
    // Purpose: Typed reading works with checksum framing/deframing (CRC32).
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), ChecksumFramer::new(Crc32::new()));
    let mut builder = FlatBufferBuilder::new();
    for i in 0..3 {
        builder.reset();
        let s = builder.create_string(&format!("message {i}"));
        builder.finish(s, None);
        writer.write_finished(&mut builder).unwrap();
    }
    let mut reader = StreamReader::new(Cursor::new(&buf), ChecksumDeframer::new(Crc32::new()));
    let mut count = 0;
    reader
        .process_typed::<StrRoot, _>(|_| {
            count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(count, 3);
}

#[cfg(feature = "crc16")]
#[test]
fn typed_read_checksum_crc16() {
    // Purpose: Typed reading works with checksum framing/deframing (CRC16).
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), ChecksumFramer::new(Crc16::new()));
    let mut builder = FlatBufferBuilder::new();
    for i in 0..3 {
        builder.reset();
        let s = builder.create_string(&format!("message {i}"));
        builder.finish(s, None);
        writer.write_finished(&mut builder).unwrap();
    }
    let mut reader = StreamReader::new(Cursor::new(&buf), ChecksumDeframer::new(Crc16::new()));
    let mut count = 0;
    reader
        .process_typed::<StrRoot, _>(|_| {
            count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(count, 3);
}

#[cfg(feature = "xxhash")]
#[test]
fn checksum_mismatch_propagates_error_typed() {
    // Purpose: When payload is corrupted, typed processing returns a checksum mismatch error.
    // Write valid frame with checksum
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), ChecksumFramer::new(XxHash64::new()));
    let mut builder = FlatBufferBuilder::new();
    let s = builder.create_string("hello");
    builder.finish(s, None);
    writer.write_finished(&mut builder).unwrap();

    // Corrupt one byte in payload area if long enough
    if buf.len() > 20 {
        buf[20] ^= 1;
    }

    let mut reader = StreamReader::new(Cursor::new(&buf), ChecksumDeframer::new(XxHash64::new()));
    let err = reader.process_typed::<StrRoot, _>(|_| Ok(())).unwrap_err();
    match err.into_kind() {
        ErrorKind::ChecksumMismatch { .. } => {}
        other => panic!("expected checksum mismatch, got {other:?}"),
    }
}

#[test]
fn processor_error_propagates_and_stops_typed() {
    // Purpose: An error in the typed processor closure propagates and stops iteration.
    let data = build_string_messages(5);
    let mut reader = StreamReader::new(Cursor::new(&data), DefaultDeframer::new());
    let mut count = 0usize;
    let err = reader
        .process_typed::<StrRoot, _>(|_| {
            count += 1;
            if count == 3 {
                return Err(Error::from(std::io::Error::other("stop")));
            }
            Ok(())
        })
        .unwrap_err();
    assert_eq!(count, 3);
    match err.into_kind() {
        ErrorKind::Io(e) => assert_eq!(e.to_string(), "stop"),
        _ => panic!("unexpected error"),
    }
}

#[test]
fn from_payload_invalid_and_empty() {
    // Purpose: from_payload surfaces FlatbuffersError for empty or invalid payloads.
    // Empty
    let empty: &[u8] = &[];
    let err = StrRoot::from_payload(empty).unwrap_err();
    match err.into_kind() {
        ErrorKind::FlatbuffersError(_) => {}
        _ => panic!("expected flatbuffers error"),
    }

    // Random bytes
    let bad = [1u8, 2, 3, 4, 5, 6, 7];
    let err = StrRoot::from_payload(&bad).unwrap_err();
    match err.into_kind() {
        ErrorKind::FlatbuffersError(_) => {}
        _ => panic!("expected flatbuffers error"),
    }
}

#[test]
fn slice_reader_typed_read_and_borrowed_roots() {
    let data = build_string_messages(3);
    // Roots borrow directly from `data` with lifetime `'src` and can be retained
    // after the SliceReader is consumed.
    let mut roots: Vec<&str> = Vec::new();
    {
        let mut reader = SliceReader::new(&data, DefaultDeframer::new());
        reader
            .process_typed::<StrRoot, _>(|root| {
                roots.push(root);
                Ok(())
            })
            .unwrap();
        assert_eq!(reader.into_inner().len(), data.len());
    }
    assert_eq!(roots, vec!["message 0", "message 1", "message 2"]);
}

#[test]
fn slice_reader_typed_messages_and_with_payload() {
    let data = build_string_messages(3);
    let mut reader = SliceReader::new(&data, DefaultDeframer::new());
    let mut it = reader.typed_messages::<StrRoot>();
    let mut collected = Vec::new();
    while let Some(root) = it.next().unwrap() {
        collected.push(root);
    }
    assert_eq!(collected, vec!["message 0", "message 1", "message 2"]);

    let mut reader = SliceReader::new(&data, DefaultDeframer::new());
    let mut pairs = Vec::new();
    reader
        .process_typed_with_payload::<StrRoot, _>(|root, payload| {
            assert_eq!(root, flatbuffers::root::<&str>(payload).unwrap());
            pairs.push((root, payload));
            Ok(())
        })
        .unwrap();
    assert_eq!(pairs.len(), 3);
}

#[cfg(feature = "unsafe_typed")]
#[test]
fn slice_reader_process_typed_unchecked_skips_verification() {
    let data = build_string_messages(3);
    let mut reader = SliceReader::new(&data, DefaultDeframer::new());
    let mut roots = Vec::new();
    // SAFETY: `build_string_messages` constructs valid `&str` FlatBuffer roots.
    unsafe {
        reader
            .process_typed_unchecked::<StrRoot, _>(|root| {
                roots.push(root);
                Ok(())
            })
            .unwrap();
    }
    assert_eq!(roots, vec!["message 0", "message 1", "message 2"]);
}

#[allow(
    dead_code,
    unused_imports,
    clippy::all,
    non_snake_case,
    non_camel_case_types,
    mismatched_lifetime_syntaxes
)]
#[path = "../examples/generated/telemetry_generated.rs"]
mod telemetry_generated;

use telemetry_generated::telemetry::{
    finish_telemetry_event_buffer, root_as_telemetry_event, TelemetryEvent, TelemetryEventArgs,
};

struct TelemetryMessage;

impl<'a> StreamDeserialize<'a> for TelemetryMessage {
    type Root = TelemetryEvent<'a>;

    fn from_payload(payload: &'a [u8]) -> Result<Self::Root> {
        root_as_telemetry_event(payload).map_err(Error::from)
    }
}

impl<'a> StreamDeserialize<'a> for TelemetryEvent<'a> {
    type Root = TelemetryEvent<'a>;

    fn from_payload(payload: &'a [u8]) -> Result<Self::Root> {
        root_as_telemetry_event(payload).map_err(Error::from)
    }
}

fn build_telemetry_stream(count: usize) -> Vec<u8> {
    let mut wire = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut wire), DefaultFramer);
    let mut builder = FlatBufferBuilder::new();
    for i in 0..count {
        builder.reset();
        let msg = builder.create_string(&format!("event-{i}"));
        let event = TelemetryEvent::create(
            &mut builder,
            &TelemetryEventArgs {
                message: Some(msg),
                timestamp: (1000 + i) as u64,
            },
        );
        finish_telemetry_event_buffer(&mut builder, event);
        writer.write_finished(&mut builder).unwrap();
    }
    wire
}

#[test]
fn flatc_generated_table_typed_reading_across_stream_and_slice_readers() {
    let wire = build_telemetry_stream(3);

    // 1. StreamReader with lifetime-generic TelemetryMessage adapter
    let mut s_reader = StreamReader::new(Cursor::new(&wire), DefaultDeframer::new());
    let mut seen = Vec::new();
    s_reader
        .process_typed::<TelemetryMessage, _>(|ev| {
            seen.push((ev.message().unwrap().to_string(), ev.timestamp()));
            Ok(())
        })
        .unwrap();
    assert_eq!(
        seen,
        vec![
            ("event-0".to_string(), 1000),
            ("event-1".to_string(), 1001),
            ("event-2".to_string(), 1002),
        ]
    );

    // 2. SliceReader with both lifetime-generic TelemetryMessage AND 'src-bound TelemetryEvent<'src>
    //    Retaining generated table roots across frames and after SliceReader is dropped.
    let retained_events: Vec<TelemetryEvent<'_>> = {
        let mut b_reader = SliceReader::new(&wire, DefaultDeframer::new());
        let mut events = Vec::new();
        b_reader
            .process_typed::<TelemetryEvent<'_>, _>(|ev| {
                events.push(ev);
                Ok(())
            })
            .unwrap();
        events
    };
    assert_eq!(retained_events.len(), 3);
    assert_eq!(retained_events[0].message(), Some("event-0"));
    assert_eq!(retained_events[1].timestamp(), 1001);
    assert_eq!(retained_events[2].message(), Some("event-2"));

    // 3. SliceReader typed_messages and process_typed_with_payload on generated table
    let mut b_reader = SliceReader::new(&wire, DefaultDeframer::new());
    let mut it = b_reader.typed_messages::<TelemetryMessage>();
    let mut count = 0usize;
    while let Some(ev) = it.next().unwrap() {
        assert_eq!(ev.timestamp(), (1000 + count) as u64);
        count += 1;
    }
    assert_eq!(count, 3);

    let mut b_reader = SliceReader::new(&wire, DefaultDeframer::new());
    let mut with_payload_count = 0usize;
    b_reader
        .process_typed_with_payload::<TelemetryEvent<'_>, _>(|ev, payload| {
            let reparsed = root_as_telemetry_event(payload).unwrap();
            assert_eq!(ev.message(), reparsed.message());
            assert_eq!(ev.timestamp(), reparsed.timestamp());
            with_payload_count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(with_payload_count, 3);
}

#[cfg(feature = "unsafe_typed")]
#[test]
fn flatc_generated_table_unchecked_typed_reading_stream_and_slice_readers() {
    let wire = build_telemetry_stream(3);

    let mut s_reader = StreamReader::new(Cursor::new(&wire), DefaultDeframer::new());
    let mut s_timestamps = Vec::new();
    // SAFETY: `build_telemetry_stream` builds valid `TelemetryEvent` FlatBuffer tables.
    unsafe {
        s_reader
            .process_typed_unchecked::<TelemetryMessage, _>(|ev| {
                s_timestamps.push(ev.timestamp());
                Ok(())
            })
            .unwrap();
    }
    assert_eq!(s_timestamps, vec![1000, 1001, 1002]);

    let retained: Vec<TelemetryEvent<'_>> = {
        let mut b_reader = SliceReader::new(&wire, DefaultDeframer::new());
        let mut out = Vec::new();
        // SAFETY: `build_telemetry_stream` builds valid `TelemetryEvent` FlatBuffer tables.
        unsafe {
            b_reader
                .process_typed_unchecked::<TelemetryEvent<'_>, _>(|ev| {
                    out.push(ev);
                    Ok(())
                })
                .unwrap();
        }
        out
    };
    assert_eq!(retained.len(), 3);
    assert_eq!(retained[0].message(), Some("event-0"));
    assert_eq!(retained[1].message(), Some("event-1"));
    assert_eq!(retained[2].message(), Some("event-2"));
}
