// benches/comparative_benchmarks.rs
// Comparative benchmarks between flatstream-rs and alternative serialization approaches (A7).
//
// # Benchmark Purpose: Equal-Work and Workflow Comparative Analysis
//
// Central question: How does flatstream-rs compare to `bincode` and `serde_json`
// across both:
// 1. **Workflow comparison (`borrowed_frame_only` vs `owned_materialization`):**
//    FlatStream deframes each message as a borrowed `&[u8]` without decoding
//    fields, whereas `bincode` and `serde_json` materialize an owned struct.
// 2. **Equal-work field consumption (`borrowed_fields_consumed` vs `owned_fields_consumed`):**
//    Every library serializes, frames, deframes, validates/decodes, and reads the
//    exact same three fields (`device_id: u64`, `timestamp: u64`, `value: f64`),
//    folding them into a `black_box`ed accumulator so LLVM cannot elide field access.
//
// ## Logical vs. Serialized Payload & Wire Sizes (per `TelemetryEvent` record)
//
// | Format / Variant | Logical Payload | Serialized Payload | Default Wire Frame (+4B len) | CRC-32 Wire Frame (+8B hdr) | Consumption Model |
// |---|---:|---:|---:|---:|---|
// | `bincode` / `bincode_reused_buf` | 24 B | 24 B | 28 B | — | `owned_fields_consumed` (`TelemetryEvent`) |
// | `flatstream_default` / `*_xxhash64` / `*_crc32` / `*_crc16` | 24 B | 32 B (vector) | 36 B | 40 B | `borrowed_frame_only` (`&[u8]`) |
// | `flatstream_default_fields_vector` | 24 B | 32 B (vector) | 36 B | — | `borrowed_fields_consumed` (`Vector<u8>` verified + 3 fields) |
// | `flatstream_table_verified_fields` / `flatstream_slice_table_verified_fields` | 24 B | 48 B (table + vtable) | 52 B | 56 B | `borrowed_fields_consumed` (`TelemetryEventTable` verified + 3 vtable fields) |
// | `serde_json` | 24 B | ~58–65 B (UTF-8) | ~62–69 B | — | `owned_fields_consumed` (`TelemetryEvent`) |
//
// All FlatStream write paths use stack-staged input bytes (`[u8; 24]`) or direct
// `FlatBufferBuilder` table slot pushes — never an incidental per-message `Vec`.

use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use flatbuffers::FlatBufferBuilder;
use flatstream::{
    self as flatstream, DefaultDeframer, DefaultFramer, Error, Result, SliceReader,
    StreamDeserialize, StreamReader, StreamSerialize, StreamWriter,
};
use serde::{Deserialize, Serialize};
use std::io::{Cursor, Read, Write};

#[cfg(any(feature = "xxhash", feature = "crc32", feature = "crc16"))]
use flatstream::framing::{ChecksumDeframer, ChecksumFramer};

#[cfg(feature = "xxhash")]
use flatstream::XxHash64;

#[cfg(feature = "crc32")]
use flatstream::Crc32;

#[cfg(feature = "crc16")]
use flatstream::Crc16;

// --- Generated-Schema FlatBuffers Table (`TelemetryEventTable`) ---
//
// Mirrors `flatc --rust` codegen (see `examples/generated/telemetry_generated.rs`)
// for:
//   table TelemetryEventTable {
//     device_id: uint64;
//     timestamp: uint64;
//     value: double;
//   }
//   root_type TelemetryEventTable;

#[allow(dead_code, unused_imports, clippy::extra_unused_lifetimes)]
mod generated_schema {
    use flatbuffers::{
        EndianScalar, Follow, ForwardsUOffset, InvalidFlatbuffer, Table, VOffsetT, Verifiable,
        Verifier, WIPOffset,
    };

    pub enum TelemetryEventTableOffset {}

    #[derive(Copy, Clone, PartialEq)]
    pub struct TelemetryEventTable<'a> {
        pub _tab: Table<'a>,
    }

    impl<'a> Follow<'a> for TelemetryEventTable<'a> {
        type Inner = TelemetryEventTable<'a>;
        #[inline]
        unsafe fn follow(buf: &'a [u8], loc: usize) -> Self::Inner {
            Self {
                _tab: Table::new(buf, loc),
            }
        }
    }

    impl<'a> TelemetryEventTable<'a> {
        pub const VT_DEVICE_ID: VOffsetT = 4;
        pub const VT_TIMESTAMP: VOffsetT = 6;
        pub const VT_VALUE: VOffsetT = 8;

        #[inline]
        pub fn create<'bldr, A: flatbuffers::Allocator>(
            fbb: &mut flatbuffers::FlatBufferBuilder<'bldr, A>,
            args: &TelemetryEventTableArgs,
        ) -> WIPOffset<TelemetryEventTable<'bldr>> {
            let start = fbb.start_table();
            fbb.push_slot::<u64>(Self::VT_DEVICE_ID, args.device_id, 0);
            fbb.push_slot::<u64>(Self::VT_TIMESTAMP, args.timestamp, 0);
            fbb.push_slot::<f64>(Self::VT_VALUE, args.value, 0.0);
            let o = fbb.end_table(start);
            WIPOffset::new(o.value())
        }

        #[inline]
        pub fn device_id(&self) -> u64 {
            // SAFETY: `TelemetryEventTable` is constructed from a verified table buffer.
            unsafe { self._tab.get::<u64>(Self::VT_DEVICE_ID, Some(0)).unwrap() }
        }

        #[inline]
        pub fn timestamp(&self) -> u64 {
            // SAFETY: `TelemetryEventTable` is constructed from a verified table buffer.
            unsafe { self._tab.get::<u64>(Self::VT_TIMESTAMP, Some(0)).unwrap() }
        }

        #[inline]
        pub fn value(&self) -> f64 {
            // SAFETY: `TelemetryEventTable` is constructed from a verified table buffer.
            unsafe { self._tab.get::<f64>(Self::VT_VALUE, Some(0.0)).unwrap() }
        }
    }

    impl Verifiable for TelemetryEventTable<'_> {
        #[inline]
        fn run_verifier(
            v: &mut Verifier,
            pos: usize,
        ) -> std::result::Result<(), InvalidFlatbuffer> {
            v.visit_table(pos)?
                .visit_field::<u64>("device_id", Self::VT_DEVICE_ID, false)?
                .visit_field::<u64>("timestamp", Self::VT_TIMESTAMP, false)?
                .visit_field::<f64>("value", Self::VT_VALUE, false)?
                .finish();
            Ok(())
        }
    }

    pub struct TelemetryEventTableArgs {
        pub device_id: u64,
        pub timestamp: u64,
        pub value: f64,
    }
}

use generated_schema::{TelemetryEventTable, TelemetryEventTableArgs};

struct TelemetryEventRoot;

impl<'a> StreamDeserialize<'a> for TelemetryEventRoot {
    type Root = TelemetryEventTable<'a>;

    #[inline]
    fn from_payload(payload: &'a [u8]) -> Result<Self::Root> {
        flatbuffers::root::<TelemetryEventTable<'a>>(payload).map_err(Error::from)
    }
}

impl<'a> StreamDeserialize<'a> for TelemetryEventTable<'a> {
    type Root = TelemetryEventTable<'a>;

    #[inline]
    fn from_payload(payload: &'a [u8]) -> Result<Self::Root> {
        flatbuffers::root::<TelemetryEventTable<'a>>(payload).map_err(Error::from)
    }
}

// --- Common Data Structure ---

/// Logical 24-byte telemetry record (`device_id: u64`, `timestamp: u64`, `value: f64`).
#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
struct TelemetryEvent {
    device_id: u64,
    timestamp: u64,
    value: f64,
}

impl TelemetryEvent {
    const LOGICAL_BYTES: usize = 24;

    #[inline]
    fn fold_fields(acc: u64, device_id: u64, timestamp: u64, value: f64) -> u64 {
        acc.wrapping_add(device_id)
            .wrapping_add(timestamp)
            .wrapping_add(value.to_bits())
    }
}

/// Stack-staged 24-byte FlatBuffer vector representation (serialized payload: 32 B).
/// Avoids any incidental per-message heap `Vec` allocation during serialization.
impl StreamSerialize for TelemetryEvent {
    #[inline]
    fn serialize<A: flatbuffers::Allocator>(
        &self,
        builder: &mut FlatBufferBuilder<A>,
    ) -> flatstream::Result<()> {
        let mut data = [0u8; Self::LOGICAL_BYTES];
        data[..8].copy_from_slice(&self.device_id.to_le_bytes());
        data[8..16].copy_from_slice(&self.timestamp.to_le_bytes());
        data[16..24].copy_from_slice(&self.value.to_le_bytes());

        let data_vec = builder.create_vector(&data);
        builder.finish(data_vec, None);
        Ok(())
    }
}

/// Generated-schema FlatBuffer table wrapper (serialized payload: 48 B when all
/// three 8-byte fields are non-default; 52 B wire frame with 4-byte header).
#[derive(Clone, Copy)]
struct TelemetryTableRecord(TelemetryEvent);

impl StreamSerialize for TelemetryTableRecord {
    #[inline]
    fn serialize<A: flatbuffers::Allocator>(
        &self,
        builder: &mut FlatBufferBuilder<A>,
    ) -> flatstream::Result<()> {
        let root = TelemetryEventTable::create(
            builder,
            &TelemetryEventTableArgs {
                device_id: self.0.device_id,
                timestamp: self.0.timestamp,
                value: self.0.value,
            },
        );
        builder.finish(root, None);
        Ok(())
    }
}

fn make_events(count: usize) -> Vec<TelemetryEvent> {
    (0..count as u64)
        .map(|i| TelemetryEvent {
            // Use non-zero device_id and value on every event so FlatBuffers table
            // serialization always writes all three slots (36 B table payload).
            device_id: (i % 1000) + 1,
            timestamp: 1_672_531_200 + i,
            value: (i + 1) as f64 * 1.5,
        })
        .collect()
}

fn expected_field_checksum(events: &[TelemetryEvent]) -> u64 {
    events.iter().fold(0u64, |acc, e| {
        TelemetryEvent::fold_fields(acc, e.device_id, e.timestamp, e.value)
    })
}

fn verify_wire_sizes_and_parity(events: &[TelemetryEvent]) {
    let expected_acc = expected_field_checksum(events);

    // 1. FlatStream vector payload wire size: 32 B payload + 4 B frame header = 36 B/frame
    let mut vec_buf = Vec::new();
    {
        let mut writer = StreamWriter::new(Cursor::new(&mut vec_buf), DefaultFramer);
        for event in events {
            writer.write(event).unwrap();
        }
    }
    assert_eq!(vec_buf.len(), events.len() * 36);

    // 2. FlatStream table payload wire size: 48 B payload + 4 B frame header = 52 B/frame
    let mut table_buf = Vec::new();
    {
        let mut writer = StreamWriter::new(Cursor::new(&mut table_buf), DefaultFramer);
        for event in events {
            writer.write(&TelemetryTableRecord(*event)).unwrap();
        }
    }
    assert_eq!(table_buf.len(), events.len() * 52);

    let mut table_acc = 0u64;
    let mut reader = StreamReader::new(Cursor::new(&table_buf), DefaultDeframer::new());
    reader
        .process_typed::<TelemetryEventRoot, _>(|root| {
            table_acc = TelemetryEvent::fold_fields(
                table_acc,
                root.device_id(),
                root.timestamp(),
                root.value(),
            );
            Ok(())
        })
        .unwrap();
    assert_eq!(table_acc, expected_acc);

    // 3. bincode wire size: 24 B payload + 4 B frame header = 28 B/frame
    let bincode_one = bincode::serialize(&events[0]).unwrap();
    assert_eq!(bincode_one.len(), TelemetryEvent::LOGICAL_BYTES);
}

fn run_comparative_group(c: &mut Criterion, group_name: &str, count: usize) {
    let events = make_events(count);
    let table_events: Vec<TelemetryTableRecord> =
        events.iter().copied().map(TelemetryTableRecord).collect();
    let expected_acc = expected_field_checksum(&events);
    verify_wire_sizes_and_parity(&events[..events.len().min(10)]);

    let mut group = c.benchmark_group(group_name);
    group.throughput(Throughput::Elements(count as u64));

    // --- 1. Workflow Baseline: Borrowed Frame Access (`borrowed_frame_only`) ---

    // Logical: 24 B/msg | Serialized payload: 32 B/msg | Wire: 36 B/msg
    // Consumption model: borrowed_frame_only (`&[u8]` slice handed to processor)
    group.bench_function("flatstream_default", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
            for event in &events {
                writer.write(event).unwrap();
            }
            black_box(&buffer);

            let mut reader = StreamReader::new(Cursor::new(&buffer), DefaultDeframer::new());
            let mut seen = 0usize;
            reader
                .process_all(|payload| {
                    black_box(payload);
                    seen += 1;
                    Ok(())
                })
                .unwrap();
            assert_eq!(seen, count);
            black_box(seen);
        });
    });

    #[cfg(feature = "xxhash")]
    group.bench_function("flatstream_xxhash64", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let framer = ChecksumFramer::new(XxHash64::new());
            let mut writer = StreamWriter::new(Cursor::new(&mut buffer), framer);
            for event in &events {
                writer.write(event).unwrap();
            }
            black_box(&buffer);

            let deframer = ChecksumDeframer::new(XxHash64::new());
            let mut reader = StreamReader::new(Cursor::new(&buffer), deframer);
            let mut seen = 0usize;
            reader
                .process_all(|payload| {
                    black_box(payload);
                    seen += 1;
                    Ok(())
                })
                .unwrap();
            assert_eq!(seen, count);
            black_box(seen);
        });
    });

    #[cfg(feature = "crc32")]
    group.bench_function("flatstream_crc32", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let framer = ChecksumFramer::new(Crc32::new());
            let mut writer = StreamWriter::new(Cursor::new(&mut buffer), framer);
            for event in &events {
                writer.write(event).unwrap();
            }
            black_box(&buffer);

            let deframer = ChecksumDeframer::new(Crc32::new());
            let mut reader = StreamReader::new(Cursor::new(&buffer), deframer);
            let mut seen = 0usize;
            reader
                .process_all(|payload| {
                    black_box(payload);
                    seen += 1;
                    Ok(())
                })
                .unwrap();
            assert_eq!(seen, count);
            black_box(seen);
        });
    });

    #[cfg(feature = "crc16")]
    group.bench_function("flatstream_crc16", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let framer = ChecksumFramer::new(Crc16::new());
            let mut writer = StreamWriter::new(Cursor::new(&mut buffer), framer);
            for event in &events {
                writer.write(event).unwrap();
            }
            black_box(&buffer);

            let deframer = ChecksumDeframer::new(Crc16::new());
            let mut reader = StreamReader::new(Cursor::new(&buffer), deframer);
            let mut seen = 0usize;
            reader
                .process_all(|payload| {
                    black_box(payload);
                    seen += 1;
                    Ok(())
                })
                .unwrap();
            assert_eq!(seen, count);
            black_box(seen);
        });
    });

    #[cfg(feature = "bumpalo")]
    group.bench_function("flatstream_builder_reuse", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
            for event in &events {
                writer.write(event).unwrap();
            }
            black_box(&buffer);

            let mut reader = StreamReader::new(Cursor::new(&buffer), DefaultDeframer::new());
            let mut seen = 0usize;
            reader
                .process_all(|payload| {
                    black_box(payload);
                    seen += 1;
                    Ok(())
                })
                .unwrap();
            assert_eq!(seen, count);
            black_box(seen);
        });
    });

    // --- 2. Equal-Work Field Consumption (`borrowed_fields_consumed` vs `owned_fields_consumed`) ---

    // Logical: 24 B/msg | Serialized payload: 32 B/msg (vector) | Wire: 36 B/msg
    // Consumption model: borrowed_fields_consumed (verifies FlatBuffers `Vector<u8>` root and
    // decodes all 3 fields from the 24-byte vector slice).
    group.bench_function("flatstream_default_fields_vector", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
            for event in &events {
                writer.write(event).unwrap();
            }
            black_box(&buffer);

            let mut reader = StreamReader::new(Cursor::new(&buffer), DefaultDeframer::new());
            let mut acc = 0u64;
            reader
                .process_all(|payload| {
                    let vec = flatbuffers::root::<flatbuffers::Vector<'_, u8>>(payload)?;
                    let bytes = vec.bytes();
                    let device_id = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                    let timestamp = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
                    let value = f64::from_le_bytes(bytes[16..24].try_into().unwrap());
                    acc = TelemetryEvent::fold_fields(acc, device_id, timestamp, value);
                    Ok(())
                })
                .unwrap();
            assert_eq!(acc, expected_acc);
            black_box(acc);
        });
    });

    // Logical: 24 B/msg | Serialized payload: 48 B/msg (FlatBuffers Table + vtable) | Wire: 52 B/msg
    // Consumption model: borrowed_fields_consumed (`StreamReader::process_typed` + full FlatBuffers
    // table `Verifier` + vtable accessors for `device_id`, `timestamp`, `value`).
    group.bench_function("flatstream_table_verified_fields", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
            for event in &table_events {
                writer.write(event).unwrap();
            }
            black_box(&buffer);

            let mut reader = StreamReader::new(Cursor::new(&buffer), DefaultDeframer::new());
            let mut acc = 0u64;
            reader
                .process_typed::<TelemetryEventRoot, _>(|root| {
                    acc = TelemetryEvent::fold_fields(
                        acc,
                        root.device_id(),
                        root.timestamp(),
                        root.value(),
                    );
                    Ok(())
                })
                .unwrap();
            assert_eq!(acc, expected_acc);
            black_box(acc);
        });
    });

    // Logical: 24 B/msg | Serialized payload: 48 B/msg (FlatBuffers Table + vtable) | Wire: 52 B/msg
    // Consumption model: borrowed_fields_consumed (`SliceReader::process_typed` zero-copy slice
    // deframing + full FlatBuffers table `Verifier` + vtable accessors for all 3 fields).
    group.bench_function("flatstream_slice_table_verified_fields", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
            for event in &table_events {
                writer.write(event).unwrap();
            }
            black_box(&buffer);

            let mut reader = SliceReader::new(&buffer, DefaultDeframer::new());
            let mut acc = 0u64;
            reader
                .process_typed::<TelemetryEventTable<'_>, _>(|root| {
                    acc = TelemetryEvent::fold_fields(
                        acc,
                        root.device_id(),
                        root.timestamp(),
                        root.value(),
                    );
                    Ok(())
                })
                .unwrap();
            assert_eq!(acc, expected_acc);
            black_box(acc);
        });
    });

    // Logical: 24 B/msg | Serialized payload: 48 B/msg (FlatBuffers Table) | Wire: 56 B/msg (CRC-32)
    // Consumption model: borrowed_fields_consumed (CRC-32 checksum + `StreamReader::process_typed`
    // + full FlatBuffers table `Verifier` + vtable accessors for all 3 fields).
    #[cfg(feature = "crc32")]
    group.bench_function("flatstream_crc32_table_verified_fields", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let framer = ChecksumFramer::new(Crc32::new());
            let mut writer = StreamWriter::new(Cursor::new(&mut buffer), framer);
            for event in &table_events {
                writer.write(event).unwrap();
            }
            black_box(&buffer);

            let deframer = ChecksumDeframer::new(Crc32::new());
            let mut reader = StreamReader::new(Cursor::new(&buffer), deframer);
            let mut acc = 0u64;
            reader
                .process_typed::<TelemetryEventRoot, _>(|root| {
                    acc = TelemetryEvent::fold_fields(
                        acc,
                        root.device_id(),
                        root.timestamp(),
                        root.value(),
                    );
                    Ok(())
                })
                .unwrap();
            assert_eq!(acc, expected_acc);
            black_box(acc);
        });
    });

    // Logical: 24 B/msg | Serialized payload: 24 B/msg | Wire: 28 B/msg
    // Consumption model: owned_fields_consumed (`bincode::serialize` + `bincode::deserialize`
    // with per-message `Vec` buffer, consuming all 3 fields).
    group.bench_function("bincode", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            for event in &events {
                let encoded = bincode::serialize(event).unwrap();
                let len = encoded.len() as u32;
                buffer.write_all(&len.to_le_bytes()).unwrap();
                buffer.write_all(&encoded).unwrap();
            }
            black_box(&buffer);

            let mut reader = Cursor::new(&buffer);
            let mut len_bytes = [0u8; 4];
            let mut acc = 0u64;
            while reader.read_exact(&mut len_bytes).is_ok() {
                let len = u32::from_le_bytes(len_bytes) as usize;
                let mut message_buf = vec![0u8; len];
                reader.read_exact(&mut message_buf).unwrap();
                let decoded: TelemetryEvent = bincode::deserialize(&message_buf).unwrap();
                acc = TelemetryEvent::fold_fields(
                    acc,
                    decoded.device_id,
                    decoded.timestamp,
                    decoded.value,
                );
            }
            assert_eq!(acc, expected_acc);
            black_box(acc);
        });
    });

    // Logical: 24 B/msg | Serialized payload: 24 B/msg | Wire: 28 B/msg
    // Consumption model: owned_fields_consumed (`bincode::serialize_into` + `bincode::deserialize`
    // reusing a single scratch `Vec<u8>` on both write and read so `bincode` pays zero
    // per-message heap allocations, consuming all 3 fields).
    group.bench_function("bincode_reused_buf", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let mut scratch = Vec::with_capacity(TelemetryEvent::LOGICAL_BYTES);
            for event in &events {
                scratch.clear();
                bincode::serialize_into(&mut scratch, event).unwrap();
                let len = scratch.len() as u32;
                buffer.write_all(&len.to_le_bytes()).unwrap();
                buffer.write_all(&scratch).unwrap();
            }
            black_box(&buffer);

            let mut reader = Cursor::new(&buffer);
            let mut len_bytes = [0u8; 4];
            let mut acc = 0u64;
            while reader.read_exact(&mut len_bytes).is_ok() {
                let len = u32::from_le_bytes(len_bytes) as usize;
                scratch.resize(len, 0);
                reader.read_exact(&mut scratch[..len]).unwrap();
                let decoded: TelemetryEvent = bincode::deserialize(&scratch[..len]).unwrap();
                acc = TelemetryEvent::fold_fields(
                    acc,
                    decoded.device_id,
                    decoded.timestamp,
                    decoded.value,
                );
            }
            assert_eq!(acc, expected_acc);
            black_box(acc);
        });
    });

    // Logical: 24 B/msg | Serialized payload: ~58–65 B/msg (JSON) | Wire: ~62–69 B/msg
    // Consumption model: owned_fields_consumed (`serde_json::to_vec` + `serde_json::from_slice`,
    // consuming all 3 fields).
    group.bench_function("serde_json", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            for event in &events {
                let encoded = serde_json::to_vec(event).unwrap();
                let len = encoded.len() as u32;
                buffer.write_all(&len.to_le_bytes()).unwrap();
                buffer.write_all(&encoded).unwrap();
            }
            black_box(&buffer);

            let mut reader = Cursor::new(&buffer);
            let mut len_bytes = [0u8; 4];
            let mut acc = 0u64;
            while reader.read_exact(&mut len_bytes).is_ok() {
                let len = u32::from_le_bytes(len_bytes) as usize;
                let mut message_buf = vec![0u8; len];
                reader.read_exact(&mut message_buf).unwrap();
                let decoded: TelemetryEvent = serde_json::from_slice(&message_buf).unwrap();
                acc = TelemetryEvent::fold_fields(
                    acc,
                    decoded.device_id,
                    decoded.timestamp,
                    decoded.value,
                );
            }
            assert_eq!(acc, expected_acc);
            black_box(acc);
        });
    });

    group.finish();
}

fn benchmark_alternatives_small(c: &mut Criterion) {
    run_comparative_group(c, "Small Dataset (100 events)", 100);
}

fn benchmark_alternatives_large(c: &mut Criterion) {
    run_comparative_group(c, "Large Dataset (~2.4 MiB)", 100_000);
}

criterion_group!(
    benches,
    benchmark_alternatives_small,
    benchmark_alternatives_large
);
criterion_main!(benches);
