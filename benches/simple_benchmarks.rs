// benches/simple_benchmarks.rs
// Simple, high-throughput micro-benchmarks on primitive-type and short-string payloads (A7).
//
// Compares FlatStream across both consumption models:
// 1. **Workflow baseline (`borrowed_frame_only`):** `flatstream_default` and
//    `flatstream_bounded` deframe each message as a borrowed `&[u8]` without
//    decoding fields.
// 2. **Equal-work field consumption (`borrowed_fields_consumed` vs `owned_fields_consumed`):**
//    `flatstream_table_verified_fields` (`StreamReader::process_typed`) and
//    `flatstream_slice_table_verified_fields` (`SliceReader::process_typed`)
//    verify the generated-schema FlatBuffer table and read all fields (`a, b, c`
//    or `s`), folding them into a `black_box`ed accumulator matching `bincode`,
//    `bincode_reused_buf`, and `serde_json`.
//
// ## Logical vs. Serialized Payload & Wire Sizes
//
// ### `MinimalNumeric` (`a: u64`, `b: u64`, `c: u64`)
// - Logical payload: 24 B
// - `bincode` / `bincode_reused_buf`: 24 B payload, 28 B wire frame (`owned_fields_consumed`)
// - `flatstream_default` / `flatstream_bounded`: 32 B vector payload, 36 B wire frame (`borrowed_frame_only`)
// - `flatstream_table_verified_fields` / `flatstream_slice_table_verified_fields`: 48 B table payload, 52 B wire frame (`borrowed_fields_consumed`)
// - `serde_json`: ~29–35 B JSON payload, ~33–39 B wire frame (`owned_fields_consumed`)
//
// ### `MinimalString` (`s: "0123456789abcdef"`, 16 B UTF-8)
// - Logical payload: 16 B UTF-8 string
// - `bincode` / `bincode_reused_buf`: 24 B payload (8 B u64 len + 16 B UTF-8), 28 B wire frame (`owned_fields_consumed`, heap `String` per decode)
// - `flatstream_default` / `flatstream_bounded`: 24 B string-root payload, 28 B wire frame (`borrowed_frame_only`)
// - `flatstream_table_verified_fields` / `flatstream_slice_table_verified_fields`: 36 B table payload, 40 B wire frame (`borrowed_fields_consumed`, zero-copy `&str` slice)
// - `serde_json`: 24 B JSON payload (`{"s":"0123456789abcdef"}`), 28 B wire frame (`owned_fields_consumed`, heap `String` per decode)

use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use flatbuffers::FlatBufferBuilder;
use flatstream::{
    BoundedFramer, DefaultDeframer, DefaultFramer, Error, Result, SliceReader, StreamDeserialize,
    StreamReader, StreamSerialize, StreamWriter,
};
use std::io::{Cursor, Read, Write};

#[cfg(feature = "comparative_bench")]
use serde::{Deserialize, Serialize};

// --- Generated-Schema FlatBuffers Tables ---

#[allow(dead_code, unused_imports, clippy::extra_unused_lifetimes)]
mod generated_schema {
    use flatbuffers::{
        Follow, ForwardsUOffset, InvalidFlatbuffer, Table, VOffsetT, Verifiable, Verifier,
        WIPOffset,
    };

    #[derive(Copy, Clone, PartialEq)]
    pub struct MinimalNumericTable<'a> {
        pub _tab: Table<'a>,
    }

    impl<'a> Follow<'a> for MinimalNumericTable<'a> {
        type Inner = MinimalNumericTable<'a>;
        #[inline]
        unsafe fn follow(buf: &'a [u8], loc: usize) -> Self::Inner {
            Self {
                _tab: Table::new(buf, loc),
            }
        }
    }

    impl<'a> MinimalNumericTable<'a> {
        pub const VT_A: VOffsetT = 4;
        pub const VT_B: VOffsetT = 6;
        pub const VT_C: VOffsetT = 8;

        #[inline]
        pub fn create<'bldr, A: flatbuffers::Allocator>(
            fbb: &mut flatbuffers::FlatBufferBuilder<'bldr, A>,
            a: u64,
            b: u64,
            c: u64,
        ) -> WIPOffset<MinimalNumericTable<'bldr>> {
            let start = fbb.start_table();
            fbb.push_slot::<u64>(Self::VT_A, a, 0);
            fbb.push_slot::<u64>(Self::VT_B, b, 0);
            fbb.push_slot::<u64>(Self::VT_C, c, 0);
            let o = fbb.end_table(start);
            WIPOffset::new(o.value())
        }

        #[inline]
        pub fn a(&self) -> u64 {
            unsafe { self._tab.get::<u64>(Self::VT_A, Some(0)).unwrap() }
        }

        #[inline]
        pub fn b(&self) -> u64 {
            unsafe { self._tab.get::<u64>(Self::VT_B, Some(0)).unwrap() }
        }

        #[inline]
        pub fn c(&self) -> u64 {
            unsafe { self._tab.get::<u64>(Self::VT_C, Some(0)).unwrap() }
        }
    }

    impl Verifiable for MinimalNumericTable<'_> {
        #[inline]
        fn run_verifier(
            v: &mut Verifier,
            pos: usize,
        ) -> std::result::Result<(), InvalidFlatbuffer> {
            v.visit_table(pos)?
                .visit_field::<u64>("a", Self::VT_A, false)?
                .visit_field::<u64>("b", Self::VT_B, false)?
                .visit_field::<u64>("c", Self::VT_C, false)?
                .finish();
            Ok(())
        }
    }

    #[derive(Copy, Clone, PartialEq)]
    pub struct MinimalStringTable<'a> {
        pub _tab: Table<'a>,
    }

    impl<'a> Follow<'a> for MinimalStringTable<'a> {
        type Inner = MinimalStringTable<'a>;
        #[inline]
        unsafe fn follow(buf: &'a [u8], loc: usize) -> Self::Inner {
            Self {
                _tab: Table::new(buf, loc),
            }
        }
    }

    impl<'a> MinimalStringTable<'a> {
        pub const VT_S: VOffsetT = 4;

        #[inline]
        pub fn create<'bldr, A: flatbuffers::Allocator>(
            fbb: &mut flatbuffers::FlatBufferBuilder<'bldr, A>,
            s: WIPOffset<&str>,
        ) -> WIPOffset<MinimalStringTable<'bldr>> {
            let start = fbb.start_table();
            fbb.push_slot_always::<WIPOffset<_>>(Self::VT_S, s);
            let o = fbb.end_table(start);
            WIPOffset::new(o.value())
        }

        #[inline]
        pub fn s(&self) -> Option<&'a str> {
            unsafe { self._tab.get::<ForwardsUOffset<&str>>(Self::VT_S, None) }
        }
    }

    impl Verifiable for MinimalStringTable<'_> {
        #[inline]
        fn run_verifier(
            v: &mut Verifier,
            pos: usize,
        ) -> std::result::Result<(), InvalidFlatbuffer> {
            v.visit_table(pos)?
                .visit_field::<ForwardsUOffset<&str>>("s", Self::VT_S, false)?
                .finish();
            Ok(())
        }
    }
}

use generated_schema::{MinimalNumericTable, MinimalStringTable};

struct MinimalNumericRoot;

impl<'a> StreamDeserialize<'a> for MinimalNumericRoot {
    type Root = MinimalNumericTable<'a>;

    #[inline]
    fn from_payload(payload: &'a [u8]) -> Result<Self::Root> {
        flatbuffers::root::<MinimalNumericTable<'a>>(payload).map_err(Error::from)
    }
}

impl<'a> StreamDeserialize<'a> for MinimalNumericTable<'a> {
    type Root = MinimalNumericTable<'a>;

    #[inline]
    fn from_payload(payload: &'a [u8]) -> Result<Self::Root> {
        flatbuffers::root::<MinimalNumericTable<'a>>(payload).map_err(Error::from)
    }
}

struct MinimalStringRoot;

impl<'a> StreamDeserialize<'a> for MinimalStringRoot {
    type Root = MinimalStringTable<'a>;

    #[inline]
    fn from_payload(payload: &'a [u8]) -> Result<Self::Root> {
        flatbuffers::root::<MinimalStringTable<'a>>(payload).map_err(Error::from)
    }
}

impl<'a> StreamDeserialize<'a> for MinimalStringTable<'a> {
    type Root = MinimalStringTable<'a>;

    #[inline]
    fn from_payload(payload: &'a [u8]) -> Result<Self::Root> {
        flatbuffers::root::<MinimalStringTable<'a>>(payload).map_err(Error::from)
    }
}

// --- Data Shapes ---

#[cfg_attr(feature = "comparative_bench", derive(Serialize, Deserialize))]
#[derive(Clone, Copy, Debug)]
struct MinimalNumeric {
    a: u64,
    b: u64,
    c: u64,
}

impl MinimalNumeric {
    const LOGICAL_BYTES: usize = 24;

    #[inline]
    fn fold_fields(acc: u64, a: u64, b: u64, c: u64) -> u64 {
        acc.wrapping_add(a).wrapping_add(b).wrapping_add(c)
    }
}

/// Stack-staged 24-byte vector serialization (serialized payload: 32 B, zero heap allocation).
impl StreamSerialize for MinimalNumeric {
    #[inline]
    fn serialize<A: flatbuffers::Allocator>(
        &self,
        builder: &mut FlatBufferBuilder<A>,
    ) -> flatstream::Result<()> {
        let mut data = [0u8; Self::LOGICAL_BYTES];
        data[..8].copy_from_slice(&self.a.to_le_bytes());
        data[8..16].copy_from_slice(&self.b.to_le_bytes());
        data[16..24].copy_from_slice(&self.c.to_le_bytes());
        let vec = builder.create_vector(&data);
        builder.finish(vec, None);
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct MinimalNumericTableRecord(MinimalNumeric);

impl StreamSerialize for MinimalNumericTableRecord {
    #[inline]
    fn serialize<A: flatbuffers::Allocator>(
        &self,
        builder: &mut FlatBufferBuilder<A>,
    ) -> flatstream::Result<()> {
        let root = MinimalNumericTable::create(builder, self.0.a, self.0.b, self.0.c);
        builder.finish(root, None);
        Ok(())
    }
}

#[cfg_attr(feature = "comparative_bench", derive(Serialize, Deserialize))]
#[derive(Clone, Debug)]
struct MinimalString {
    s: String,
}

impl MinimalString {
    #[inline]
    fn fold_str(acc: u64, s: &str) -> u64 {
        let bytes = s.as_bytes();
        acc.wrapping_add(bytes.len() as u64)
            .wrapping_add(bytes.first().copied().unwrap_or(0) as u64)
            .wrapping_add(bytes.last().copied().unwrap_or(0) as u64)
    }
}

impl StreamSerialize for MinimalString {
    #[inline]
    fn serialize<A: flatbuffers::Allocator>(
        &self,
        builder: &mut FlatBufferBuilder<A>,
    ) -> flatstream::Result<()> {
        let s = builder.create_string(&self.s);
        builder.finish(s, None);
        Ok(())
    }
}

#[derive(Clone)]
struct MinimalStringTableRecord(MinimalString);

impl StreamSerialize for MinimalStringTableRecord {
    #[inline]
    fn serialize<A: flatbuffers::Allocator>(
        &self,
        builder: &mut FlatBufferBuilder<A>,
    ) -> flatstream::Result<()> {
        let s = builder.create_string(&self.0.s);
        let root = MinimalStringTable::create(builder, s);
        builder.finish(root, None);
        Ok(())
    }
}

const COUNT: usize = 100;

fn make_minimal_numeric(count: usize) -> Vec<MinimalNumeric> {
    (0..count as u64)
        .map(|i| MinimalNumeric {
            a: i + 1,
            b: (i + 1).wrapping_mul(3),
            c: (i + 1).wrapping_add(7),
        })
        .collect()
}

fn make_minimal_string(count: usize) -> Vec<MinimalString> {
    let s = "0123456789abcdef".to_string();
    (0..count).map(|_| MinimalString { s: s.clone() }).collect()
}

// --- Simple Streams (Numeric): Write + Read Cycles ---

fn bench_simple_numeric_write_read_cycle(c: &mut Criterion) {
    let mut group = c.benchmark_group("Simple Streams (Numeric)/write_read_cycle_100");
    group.throughput(Throughput::Elements(COUNT as u64));
    let events = make_minimal_numeric(COUNT);
    let table_events: Vec<MinimalNumericTableRecord> = events
        .iter()
        .copied()
        .map(MinimalNumericTableRecord)
        .collect();
    let expected_acc = events.iter().fold(0u64, |acc, e| {
        MinimalNumeric::fold_fields(acc, e.a, e.b, e.c)
    });

    // Consumption model: borrowed_frame_only (32 B vector payload, 36 B wire frame)
    group.bench_function("flatstream_default", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            {
                let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
                let mut builder = FlatBufferBuilder::new();
                for e in &events {
                    builder.reset();
                    flatstream::StreamSerialize::serialize(e, &mut builder).unwrap();
                    writer.write_finished(&mut builder).unwrap();
                }
            }
            let mut reader = StreamReader::new(Cursor::new(&buffer), DefaultDeframer::new());
            let mut count = 0;
            reader
                .process_all(|payload| {
                    black_box(payload);
                    count += 1;
                    Ok(())
                })
                .unwrap();
            assert_eq!(count, COUNT);
            black_box((buffer, count));
        });
    });

    // Consumption model: borrowed_frame_only (bounded framer + deframer)
    group.bench_function("flatstream_bounded", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            {
                let mut writer = StreamWriter::new(
                    Cursor::new(&mut buffer),
                    BoundedFramer::new(DefaultFramer, 1 << 30),
                );
                let mut builder = FlatBufferBuilder::new();
                for e in &events {
                    builder.reset();
                    flatstream::StreamSerialize::serialize(e, &mut builder).unwrap();
                    writer.write_finished(&mut builder).unwrap();
                }
            }
            let mut reader = StreamReader::new(
                Cursor::new(&buffer),
                DefaultDeframer::new().with_max_frame_len(1 << 30),
            );
            let mut count = 0;
            reader
                .process_all(|payload| {
                    black_box(payload);
                    count += 1;
                    Ok(())
                })
                .unwrap();
            assert_eq!(count, COUNT);
            black_box((buffer, count));
        });
    });

    // Consumption model: borrowed_fields_consumed (`StreamReader::process_typed` + `MinimalNumericTable`
    // verification + reading `a, b, c`; 48 B table payload, 52 B wire frame)
    group.bench_function("flatstream_table_verified_fields", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            {
                let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
                let mut builder = FlatBufferBuilder::new();
                for e in &table_events {
                    builder.reset();
                    flatstream::StreamSerialize::serialize(e, &mut builder).unwrap();
                    writer.write_finished(&mut builder).unwrap();
                }
            }
            let mut reader = StreamReader::new(Cursor::new(&buffer), DefaultDeframer::new());
            let mut acc = 0u64;
            reader
                .process_typed::<MinimalNumericRoot, _>(|root| {
                    acc = MinimalNumeric::fold_fields(acc, root.a(), root.b(), root.c());
                    Ok(())
                })
                .unwrap();
            assert_eq!(acc, expected_acc);
            black_box((buffer, acc));
        });
    });

    // Consumption model: borrowed_fields_consumed (`SliceReader::process_typed` + `MinimalNumericTable`
    // verification + reading `a, b, c`; 48 B table payload, 52 B wire frame)
    group.bench_function("flatstream_slice_table_verified_fields", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            {
                let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
                let mut builder = FlatBufferBuilder::new();
                for e in &table_events {
                    builder.reset();
                    flatstream::StreamSerialize::serialize(e, &mut builder).unwrap();
                    writer.write_finished(&mut builder).unwrap();
                }
            }
            let mut reader = SliceReader::new(&buffer, DefaultDeframer::new());
            let mut acc = 0u64;
            reader
                .process_typed::<MinimalNumericTable<'_>, _>(|root| {
                    acc = MinimalNumeric::fold_fields(acc, root.a(), root.b(), root.c());
                    Ok(())
                })
                .unwrap();
            assert_eq!(acc, expected_acc);
            black_box((buffer, acc));
        });
    });

    // Consumption model: owned_fields_consumed (`bincode::serialize` + `bincode::deserialize`;
    // 24 B payload, 28 B wire frame)
    group.bench_function("bincode", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            for e in &events {
                let encoded = bincode::serialize(e).unwrap();
                let len = encoded.len() as u32;
                buffer.write_all(&len.to_le_bytes()).unwrap();
                buffer.write_all(&encoded).unwrap();
            }
            let mut reader = Cursor::new(&buffer);
            let mut len_bytes = [0u8; 4];
            let mut acc = 0u64;
            while reader.read_exact(&mut len_bytes).is_ok() {
                let len = u32::from_le_bytes(len_bytes) as usize;
                let mut msg = vec![0u8; len];
                reader.read_exact(&mut msg).unwrap();
                let decoded: MinimalNumeric = bincode::deserialize(&msg).unwrap();
                acc = MinimalNumeric::fold_fields(acc, decoded.a, decoded.b, decoded.c);
            }
            assert_eq!(acc, expected_acc);
            black_box((buffer, acc));
        });
    });

    // Consumption model: owned_fields_consumed (`bincode::serialize_into` + `bincode::deserialize`
    // over reused scratch `Vec<u8>`, consuming `a, b, c`; 24 B payload, 28 B wire frame)
    group.bench_function("bincode_reused_buf", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let mut scratch = Vec::with_capacity(MinimalNumeric::LOGICAL_BYTES);
            for e in &events {
                scratch.clear();
                bincode::serialize_into(&mut scratch, e).unwrap();
                let len = scratch.len() as u32;
                buffer.write_all(&len.to_le_bytes()).unwrap();
                buffer.write_all(&scratch).unwrap();
            }
            let mut reader = Cursor::new(&buffer);
            let mut len_bytes = [0u8; 4];
            let mut acc = 0u64;
            while reader.read_exact(&mut len_bytes).is_ok() {
                let len = u32::from_le_bytes(len_bytes) as usize;
                scratch.resize(len, 0);
                reader.read_exact(&mut scratch[..len]).unwrap();
                let decoded: MinimalNumeric = bincode::deserialize(&scratch[..len]).unwrap();
                acc = MinimalNumeric::fold_fields(acc, decoded.a, decoded.b, decoded.c);
            }
            assert_eq!(acc, expected_acc);
            black_box((buffer, acc));
        });
    });

    // Consumption model: owned_fields_consumed (`serde_json::to_vec` + `serde_json::from_slice`;
    // ~29–35 B payload, ~33–39 B wire frame)
    group.bench_function("serde_json", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            for e in &events {
                let encoded = serde_json::to_vec(e).unwrap();
                let len = encoded.len() as u32;
                buffer.write_all(&len.to_le_bytes()).unwrap();
                buffer.write_all(&encoded).unwrap();
            }
            let mut reader = Cursor::new(&buffer);
            let mut len_bytes = [0u8; 4];
            let mut acc = 0u64;
            while reader.read_exact(&mut len_bytes).is_ok() {
                let len = u32::from_le_bytes(len_bytes) as usize;
                let mut msg = vec![0u8; len];
                reader.read_exact(&mut msg).unwrap();
                let decoded: MinimalNumeric = serde_json::from_slice(&msg).unwrap();
                acc = MinimalNumeric::fold_fields(acc, decoded.a, decoded.b, decoded.c);
            }
            assert_eq!(acc, expected_acc);
            black_box((buffer, acc));
        });
    });

    group.finish();
}

// --- Simple Streams (String16): Write + Read Cycles ---

fn bench_simple_string_write_read_cycle(c: &mut Criterion) {
    let mut group = c.benchmark_group("Simple Streams (String16)/write_read_cycle_100");
    group.throughput(Throughput::Elements(COUNT as u64));
    let events = make_minimal_string(COUNT);
    let table_events: Vec<MinimalStringTableRecord> = events
        .iter()
        .cloned()
        .map(MinimalStringTableRecord)
        .collect();
    let expected_acc = events
        .iter()
        .fold(0u64, |acc, e| MinimalString::fold_str(acc, &e.s));

    // Consumption model: borrowed_frame_only (24 B string-root payload, 28 B wire frame)
    group.bench_function("flatstream_default", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            {
                let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
                let mut builder = FlatBufferBuilder::new();
                for e in &events {
                    builder.reset();
                    flatstream::StreamSerialize::serialize(e, &mut builder).unwrap();
                    writer.write_finished(&mut builder).unwrap();
                }
            }
            let mut reader = StreamReader::new(Cursor::new(&buffer), DefaultDeframer::new());
            let mut count = 0;
            reader
                .process_all(|payload| {
                    black_box(payload);
                    count += 1;
                    Ok(())
                })
                .unwrap();
            assert_eq!(count, COUNT);
            black_box((buffer, count));
        });
    });

    // Consumption model: borrowed_frame_only (bounded framer + deframer)
    group.bench_function("flatstream_bounded", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            {
                let mut writer = StreamWriter::new(
                    Cursor::new(&mut buffer),
                    BoundedFramer::new(DefaultFramer, 1 << 30),
                );
                let mut builder = FlatBufferBuilder::new();
                for e in &events {
                    builder.reset();
                    flatstream::StreamSerialize::serialize(e, &mut builder).unwrap();
                    writer.write_finished(&mut builder).unwrap();
                }
            }
            let mut reader = StreamReader::new(
                Cursor::new(&buffer),
                DefaultDeframer::new().with_max_frame_len(1 << 30),
            );
            let mut count = 0;
            reader
                .process_all(|payload| {
                    black_box(payload);
                    count += 1;
                    Ok(())
                })
                .unwrap();
            assert_eq!(count, COUNT);
            black_box((buffer, count));
        });
    });

    // Consumption model: borrowed_fields_consumed (`StreamReader::process_typed` + `MinimalStringTable`
    // verification + zero-copy `&str` field access; 36 B table payload, 40 B wire frame)
    group.bench_function("flatstream_table_verified_fields", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            {
                let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
                let mut builder = FlatBufferBuilder::new();
                for e in &table_events {
                    builder.reset();
                    flatstream::StreamSerialize::serialize(e, &mut builder).unwrap();
                    writer.write_finished(&mut builder).unwrap();
                }
            }
            let mut reader = StreamReader::new(Cursor::new(&buffer), DefaultDeframer::new());
            let mut acc = 0u64;
            reader
                .process_typed::<MinimalStringRoot, _>(|root| {
                    acc = MinimalString::fold_str(acc, root.s().unwrap_or(""));
                    Ok(())
                })
                .unwrap();
            assert_eq!(acc, expected_acc);
            black_box((buffer, acc));
        });
    });

    // Consumption model: borrowed_fields_consumed (`SliceReader::process_typed` + `MinimalStringTable`
    // verification + zero-copy `&str` field access; 36 B table payload, 40 B wire frame)
    group.bench_function("flatstream_slice_table_verified_fields", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            {
                let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
                let mut builder = FlatBufferBuilder::new();
                for e in &table_events {
                    builder.reset();
                    flatstream::StreamSerialize::serialize(e, &mut builder).unwrap();
                    writer.write_finished(&mut builder).unwrap();
                }
            }
            let mut reader = SliceReader::new(&buffer, DefaultDeframer::new());
            let mut acc = 0u64;
            reader
                .process_typed::<MinimalStringTable<'_>, _>(|root| {
                    acc = MinimalString::fold_str(acc, root.s().unwrap_or(""));
                    Ok(())
                })
                .unwrap();
            assert_eq!(acc, expected_acc);
            black_box((buffer, acc));
        });
    });

    // Consumption model: owned_fields_consumed (`bincode::serialize` + `bincode::deserialize`
    // allocating an owned `String` per message; 24 B payload, 28 B wire frame)
    group.bench_function("bincode", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            for e in &events {
                let encoded = bincode::serialize(e).unwrap();
                let len = encoded.len() as u32;
                buffer.write_all(&len.to_le_bytes()).unwrap();
                buffer.write_all(&encoded).unwrap();
            }
            let mut reader = Cursor::new(&buffer);
            let mut len_bytes = [0u8; 4];
            let mut acc = 0u64;
            while reader.read_exact(&mut len_bytes).is_ok() {
                let len = u32::from_le_bytes(len_bytes) as usize;
                let mut msg = vec![0u8; len];
                reader.read_exact(&mut msg).unwrap();
                let decoded: MinimalString = bincode::deserialize(&msg).unwrap();
                acc = MinimalString::fold_str(acc, &decoded.s);
            }
            assert_eq!(acc, expected_acc);
            black_box((buffer, acc));
        });
    });

    // Consumption model: owned_fields_consumed (`bincode::serialize_into` + `bincode::deserialize`
    // reusing wire scratch buffer, still allocating owned `String` on decode)
    group.bench_function("bincode_reused_buf", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let mut scratch = Vec::with_capacity(32);
            for e in &events {
                scratch.clear();
                bincode::serialize_into(&mut scratch, e).unwrap();
                let len = scratch.len() as u32;
                buffer.write_all(&len.to_le_bytes()).unwrap();
                buffer.write_all(&scratch).unwrap();
            }
            let mut reader = Cursor::new(&buffer);
            let mut len_bytes = [0u8; 4];
            let mut acc = 0u64;
            while reader.read_exact(&mut len_bytes).is_ok() {
                let len = u32::from_le_bytes(len_bytes) as usize;
                scratch.resize(len, 0);
                reader.read_exact(&mut scratch[..len]).unwrap();
                let decoded: MinimalString = bincode::deserialize(&scratch[..len]).unwrap();
                acc = MinimalString::fold_str(acc, &decoded.s);
            }
            assert_eq!(acc, expected_acc);
            black_box((buffer, acc));
        });
    });

    // Consumption model: owned_fields_consumed (`serde_json::to_vec` + `serde_json::from_slice`
    // allocating an owned `String` per message; 24 B payload, 28 B wire frame)
    group.bench_function("serde_json", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            for e in &events {
                let encoded = serde_json::to_vec(e).unwrap();
                let len = encoded.len() as u32;
                buffer.write_all(&len.to_le_bytes()).unwrap();
                buffer.write_all(&encoded).unwrap();
            }
            let mut reader = Cursor::new(&buffer);
            let mut len_bytes = [0u8; 4];
            let mut acc = 0u64;
            while reader.read_exact(&mut len_bytes).is_ok() {
                let len = u32::from_le_bytes(len_bytes) as usize;
                let mut msg = vec![0u8; len];
                reader.read_exact(&mut msg).unwrap();
                let decoded: MinimalString = serde_json::from_slice(&msg).unwrap();
                acc = MinimalString::fold_str(acc, &decoded.s);
            }
            assert_eq!(acc, expected_acc);
            black_box((buffer, acc));
        });
    });

    group.finish();
}

// --- Read-Only Deframer and Field-Access Isolation ---

fn bench_simple_numeric_read_only(c: &mut Criterion) {
    let mut group = c.benchmark_group("Simple Streams (Numeric)/read_only_100");
    group.throughput(Throughput::Elements(COUNT as u64));

    let events = make_minimal_numeric(COUNT);
    let expected_acc = events.iter().fold(0u64, |acc, e| {
        MinimalNumeric::fold_fields(acc, e.a, e.b, e.c)
    });

    let mut vec_buffer = Vec::new();
    {
        let mut writer = StreamWriter::new(Cursor::new(&mut vec_buffer), DefaultFramer);
        let mut builder = FlatBufferBuilder::new();
        for e in &events {
            builder.reset();
            flatstream::StreamSerialize::serialize(e, &mut builder).unwrap();
            writer.write_finished(&mut builder).unwrap();
        }
    }

    let mut table_buffer = Vec::new();
    {
        let mut writer = StreamWriter::new(Cursor::new(&mut table_buffer), DefaultFramer);
        let mut builder = FlatBufferBuilder::new();
        for e in &events {
            builder.reset();
            MinimalNumericTableRecord(*e)
                .serialize(&mut builder)
                .unwrap();
            writer.write_finished(&mut builder).unwrap();
        }
    }

    group.bench_function("default_deframer", |b| {
        b.iter(|| {
            let mut reader = StreamReader::new(Cursor::new(&vec_buffer), DefaultDeframer::new());
            let mut count = 0;
            reader
                .process_all(|payload| {
                    black_box(payload);
                    count += 1;
                    Ok(())
                })
                .unwrap();
            black_box(count);
        });
    });

    group.bench_function("bounded_deframer", |b| {
        b.iter(|| {
            let mut reader = StreamReader::new(
                Cursor::new(&vec_buffer),
                DefaultDeframer::new().with_max_frame_len(1 << 30),
            );
            let mut count = 0;
            reader
                .process_all(|payload| {
                    black_box(payload);
                    count += 1;
                    Ok(())
                })
                .unwrap();
            black_box(count);
        });
    });

    group.bench_function("table_verified_fields", |b| {
        b.iter(|| {
            let mut reader = StreamReader::new(Cursor::new(&table_buffer), DefaultDeframer::new());
            let mut acc = 0u64;
            reader
                .process_typed::<MinimalNumericRoot, _>(|root| {
                    acc = MinimalNumeric::fold_fields(acc, root.a(), root.b(), root.c());
                    Ok(())
                })
                .unwrap();
            assert_eq!(acc, expected_acc);
            black_box(acc);
        });
    });

    group.bench_function("slice_table_verified_fields", |b| {
        b.iter(|| {
            let mut reader = SliceReader::new(&table_buffer, DefaultDeframer::new());
            let mut acc = 0u64;
            reader
                .process_typed::<MinimalNumericTable<'_>, _>(|root| {
                    acc = MinimalNumeric::fold_fields(acc, root.a(), root.b(), root.c());
                    Ok(())
                })
                .unwrap();
            assert_eq!(acc, expected_acc);
            black_box(acc);
        });
    });

    group.finish();
}

fn bench_simple_string_read_only(c: &mut Criterion) {
    let mut group = c.benchmark_group("Simple Streams (String16)/read_only_100");
    group.throughput(Throughput::Elements(COUNT as u64));

    let events = make_minimal_string(COUNT);
    let expected_acc = events
        .iter()
        .fold(0u64, |acc, e| MinimalString::fold_str(acc, &e.s));

    let mut str_buffer = Vec::new();
    {
        let mut writer = StreamWriter::new(Cursor::new(&mut str_buffer), DefaultFramer);
        let mut builder = FlatBufferBuilder::new();
        for e in &events {
            builder.reset();
            flatstream::StreamSerialize::serialize(e, &mut builder).unwrap();
            writer.write_finished(&mut builder).unwrap();
        }
    }

    let mut table_buffer = Vec::new();
    {
        let mut writer = StreamWriter::new(Cursor::new(&mut table_buffer), DefaultFramer);
        let mut builder = FlatBufferBuilder::new();
        for e in &events {
            builder.reset();
            MinimalStringTableRecord(e.clone())
                .serialize(&mut builder)
                .unwrap();
            writer.write_finished(&mut builder).unwrap();
        }
    }

    group.bench_function("default_deframer", |b| {
        b.iter(|| {
            let mut reader = StreamReader::new(Cursor::new(&str_buffer), DefaultDeframer::new());
            let mut count = 0;
            reader
                .process_all(|payload| {
                    black_box(payload);
                    count += 1;
                    Ok(())
                })
                .unwrap();
            black_box(count);
        });
    });

    group.bench_function("bounded_deframer", |b| {
        b.iter(|| {
            let mut reader = StreamReader::new(
                Cursor::new(&str_buffer),
                DefaultDeframer::new().with_max_frame_len(1 << 30),
            );
            let mut count = 0;
            reader
                .process_all(|payload| {
                    black_box(payload);
                    count += 1;
                    Ok(())
                })
                .unwrap();
            black_box(count);
        });
    });

    group.bench_function("table_verified_fields", |b| {
        b.iter(|| {
            let mut reader = StreamReader::new(Cursor::new(&table_buffer), DefaultDeframer::new());
            let mut acc = 0u64;
            reader
                .process_typed::<MinimalStringRoot, _>(|root| {
                    acc = MinimalString::fold_str(acc, root.s().unwrap_or(""));
                    Ok(())
                })
                .unwrap();
            assert_eq!(acc, expected_acc);
            black_box(acc);
        });
    });

    group.bench_function("slice_table_verified_fields", |b| {
        b.iter(|| {
            let mut reader = SliceReader::new(&table_buffer, DefaultDeframer::new());
            let mut acc = 0u64;
            reader
                .process_typed::<MinimalStringTable<'_>, _>(|root| {
                    acc = MinimalString::fold_str(acc, root.s().unwrap_or(""));
                    Ok(())
                })
                .unwrap();
            assert_eq!(acc, expected_acc);
            black_box(acc);
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_simple_numeric_write_read_cycle,
    bench_simple_string_write_read_cycle,
    bench_simple_numeric_read_only,
    bench_simple_string_read_only
);
criterion_main!(benches);
