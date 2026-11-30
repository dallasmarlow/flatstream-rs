// Run with checked-in bindings:
//   cargo run --example typed_reading_flatc_example --features flatc_example
// To regenerate `examples/generated/telemetry_generated.rs` after editing the schema:
//   flatc --rust -o examples/generated examples/schemas/telemetry.fbs

#![cfg(feature = "flatc_example")]

use flatbuffers::FlatBufferBuilder;
use flatstream::*;
use std::io::Cursor;

// Checked-in `flatc` bindings generated from `examples/schemas/telemetry.fbs`.
mod generated {
    pub mod telemetry_generated {
        #![allow(unused_imports)]
        #![allow(dead_code)]
        #![allow(mismatched_lifetime_syntaxes)]
        #![allow(clippy::extra_unused_lifetimes)]
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/examples/generated/telemetry_generated.rs"
        ));
    }
}

use generated::telemetry_generated::telemetry::{TelemetryEvent, TelemetryEventArgs};

struct TelemetryEventRoot;

impl<'a> StreamDeserialize<'a> for TelemetryEventRoot {
    type Root = TelemetryEvent<'a>;
    fn from_payload(payload: &'a [u8]) -> Result<Self::Root> {
        flatbuffers::root::<TelemetryEvent<'a>>(payload).map_err(Error::from)
    }
}

impl<'a> StreamDeserialize<'a> for TelemetryEvent<'a> {
    type Root = TelemetryEvent<'a>;
    fn from_payload(payload: &'a [u8]) -> Result<Self::Root> {
        flatbuffers::root::<TelemetryEvent<'a>>(payload).map_err(Error::from)
    }
}

fn main() -> Result<()> {
    // Write a few TelemetryEvent messages
    let mut storage = Vec::new();
    {
        let mut writer = StreamWriter::new(Cursor::new(&mut storage), DefaultFramer);
        let mut builder = FlatBufferBuilder::new();
        for i in 0..3u64 {
            builder.reset();
            let msg = builder.create_string(&format!("event-{i}"));
            let event = TelemetryEvent::create(
                &mut builder,
                &TelemetryEventArgs {
                    message: Some(msg),
                    timestamp: i,
                },
            );
            builder.finish(event, None);
            writer.write_finished(&mut builder)?;
        }
    }

    // Read with typed API over Read (StreamReader)
    let mut reader = StreamReader::new(Cursor::new(&storage), DefaultDeframer::new());
    let mut seen = 0u64;
    reader.process_typed::<TelemetryEventRoot, _>(|event| {
        assert!(event.message().unwrap().starts_with("event-"));
        assert_eq!(event.timestamp(), seen);
        seen += 1;
        Ok(())
    })?;
    assert_eq!(seen, 3);

    // Read with zero-copy borrowed-slice API (SliceReader), retaining generated
    // TelemetryEvent<'src> roots across frames and after the reader is dropped.
    let retained: Vec<TelemetryEvent<'_>> = {
        let mut slice_reader = SliceReader::new(&storage, DefaultDeframer::new());
        let mut events = Vec::new();
        slice_reader.process_typed::<TelemetryEvent<'_>, _>(|event| {
            events.push(event);
            Ok(())
        })?;
        events
    };
    assert_eq!(retained.len(), 3);
    assert_eq!(retained[0].message(), Some("event-0"));
    assert_eq!(retained[2].timestamp(), 2);

    #[cfg(feature = "unsafe_typed")]
    {
        let mut slice_reader = SliceReader::new(&storage, DefaultDeframer::new());
        let mut unchecked_count = 0u64;
        // SAFETY: `storage` was written with valid `TelemetryEvent` FlatBuffer tables above.
        unsafe {
            slice_reader.process_typed_unchecked::<TelemetryEvent<'_>, _>(|event| {
                assert_eq!(event.timestamp(), unchecked_count);
                unchecked_count += 1;
                Ok(())
            })?;
        }
        assert_eq!(unchecked_count, 3);
    }

    println!("typed_reading_flatc_example: 3 generated-schema events round-tripped ✓");
    Ok(())
}
