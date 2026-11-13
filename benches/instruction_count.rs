use flatbuffers::FlatBufferBuilder;
use flatstream::framing::{ChecksumDeframer, ChecksumFramer};
use flatstream::{
    Crc32, DefaultDeframer, DefaultFramer, Deframer, Durable, Framer, MemoryPolicy,
    ReclamationReason, SliceDeframer, SliceReader, StreamReader, StreamSerialize, StreamWriter,
    SyncEveryNFrames, SyncMode, XxHash64,
};
use gungraun::{library_benchmark, library_benchmark_group, main};
use std::hint::black_box;
use std::io::{self, Cursor, Write};
use std::num::NonZeroU64;

// ---
// # Instruction-Count Suite (Gungraun)
//
// Callgrind instruction counts for the framing micro-workloads over 100
// telemetry frames (`end_to_end_workloads` and `framing_only_workloads`).
// Run via `scripts/instruction_counts.sh` (gated behind `instruction_bench`).
// ---

const MESSAGE_COUNT: usize = 100;
const PREALLOCATED_WIRE_CAPACITY: usize = 8192;
const PREWARMED_PAYLOAD_CAPACITY: usize = 128;

macro_rules! bench_fn {
    ($name:ident, setup = $setup:ident, ($arg:ident : $arg_ty:ty) -> $ret_ty:ty $body:block) => {
        #[library_benchmark]
        #[bench::messages_100(setup = $setup)]
        fn $name($arg: $arg_ty) -> $ret_ty $body
    };
    ($name:ident, setup = $setup:ident, (mut $arg:ident : $arg_ty:ty) -> $ret_ty:ty $body:block) => {
        #[library_benchmark]
        #[bench::messages_100(setup = $setup)]
        fn $name(mut $arg: $arg_ty) -> $ret_ty $body
    };
    ($name:ident, setup = $setup:ident, (($a:pat_param, $b:pat_param) : $arg_ty:ty) -> $ret_ty:ty $body:block) => {
        #[library_benchmark]
        #[bench::messages_100(setup = $setup)]
        fn $name(($a, $b): $arg_ty) -> $ret_ty $body
    };
}

struct TelemetryEvent {
    device_id: u64,
    timestamp: u64,
    value: f64,
}

impl StreamSerialize for TelemetryEvent {
    fn serialize<A: flatbuffers::Allocator>(
        &self,
        builder: &mut FlatBufferBuilder<A>,
    ) -> flatstream::Result<()> {
        let mut data = [0u8; 24];
        data[..8].copy_from_slice(&self.device_id.to_le_bytes());
        data[8..16].copy_from_slice(&self.timestamp.to_le_bytes());
        data[16..].copy_from_slice(&self.value.to_le_bytes());
        let data_vec = builder.create_vector(&data);
        builder.finish(data_vec, None);
        Ok(())
    }
}

fn events() -> Vec<TelemetryEvent> {
    (0..MESSAGE_COUNT as u64)
        .map(|i| TelemetryEvent {
            device_id: i,
            timestamp: 1672531200 + i,
            value: i as f64 * 1.5,
        })
        .collect()
}

struct CountedDurable {
    inner: Cursor<Vec<u8>>,
    syncs: usize,
}

impl CountedDurable {
    fn new() -> Self {
        Self {
            inner: Cursor::new(Vec::new()),
            syncs: 0,
        }
    }

    fn with_capacity(cap: usize) -> Self {
        Self {
            inner: Cursor::new(Vec::with_capacity(cap)),
            syncs: 0,
        }
    }
}

impl Write for CountedDurable {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        self.inner.write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Durable for CountedDurable {
    fn sync_data(&mut self) -> io::Result<()> {
        self.syncs += 1;
        Ok(())
    }

    fn sync_all(&mut self) -> io::Result<()> {
        self.syncs += 1;
        Ok(())
    }
}

struct GateOpenNoOp;

impl MemoryPolicy for GateOpenNoOp {
    fn should_reset(&mut self, _: usize, _: usize) -> Option<ReclamationReason> {
        None
    }

    fn baseline_capacity(&self) -> usize {
        1
    }
}

fn build_stream<F: Framer>(framer: F) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), framer);
    for event in events() {
        writer.write(&event).unwrap();
    }
    buf
}

fn default_stream() -> Vec<u8> {
    build_stream(DefaultFramer)
}

fn xxhash64_stream() -> Vec<u8> {
    build_stream(ChecksumFramer::new(XxHash64::new()))
}

fn crc32_stream() -> Vec<u8> {
    build_stream(ChecksumFramer::new(Crc32::new()))
}

fn events_with_writer_parity() -> Vec<TelemetryEvent> {
    let events = events();
    assert_eq!(
        frame_all_direct_bytes(&events, &DefaultFramer),
        frame_all_accounted_bytes(&events, DefaultFramer),
    );
    assert_eq!(
        frame_all_direct_bytes(&events, &ChecksumFramer::new(Crc32::new())),
        frame_all_accounted_bytes(&events, ChecksumFramer::new(Crc32::new())),
    );
    events
}

#[inline(always)]
fn write_all_simple<F: Framer>(events: &[TelemetryEvent], framer: F) -> usize {
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), framer);
    for event in events {
        writer.write(black_box(event)).unwrap();
    }
    buf.len()
}

fn frame_all_direct_bytes<F: Framer>(events: &[TelemetryEvent], framer: &F) -> Vec<u8> {
    let mut builder = FlatBufferBuilder::new();
    let mut buf = Vec::new();
    let mut sink = Cursor::new(&mut buf);
    for event in events {
        builder.reset();
        black_box(event).serialize(&mut builder).unwrap();
        framer
            .frame_and_write(&mut sink, builder.finished_data())
            .unwrap();
    }
    buf
}

fn frame_all_direct<F: Framer>(events: &[TelemetryEvent], framer: &F) -> usize {
    frame_all_direct_bytes(events, framer).len()
}

fn frame_all_accounted_bytes<F: Framer>(events: &[TelemetryEvent], framer: F) -> Vec<u8> {
    let mut builder = FlatBufferBuilder::new();
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), framer);
    for event in events {
        builder.reset();
        black_box(event).serialize(&mut builder).unwrap();
        writer.write_finished(&mut builder).unwrap();
    }
    drop(writer);
    buf
}

#[inline(always)]
fn frame_all_accounted<F: Framer>(events: &[TelemetryEvent], framer: F) -> usize {
    let mut builder = FlatBufferBuilder::new();
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), framer);
    for event in events {
        builder.reset();
        black_box(event).serialize(&mut builder).unwrap();
        writer.write_finished(&mut builder).unwrap();
    }
    buf.len()
}

#[inline(always)]
fn frame_all_receipt<F: Framer>(events: &[TelemetryEvent], framer: F) -> usize {
    let mut builder = FlatBufferBuilder::new();
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), framer);
    let mut receipt_acc = 0u64;
    for event in events {
        builder.reset();
        black_box(event).serialize(&mut builder).unwrap();
        let receipt = writer.write_finished_with_receipt(&mut builder).unwrap();
        receipt_acc = receipt_acc
            .wrapping_add(receipt.frame_start)
            .wrapping_add(receipt.wire_len);
    }
    black_box((buf.len(), receipt_acc)).0
}

// Reader helpers intentionally omit `#[inline(always)]` so monomorphized
// `process_all*` closure symbols remain scoped outside the `#[library_benchmark]`
// entry-point names matched by Callgrind's `--toggle-collect` wildcard.
fn read_len_all<D: Deframer>(data: &[u8], deframer: D) -> usize {
    let mut reader = StreamReader::new(Cursor::new(data), deframer);
    let mut total = 0;
    reader
        .process_all(|payload| {
            total += black_box(payload).len();
            Ok(())
        })
        .unwrap();
    total
}

#[inline(never)]
fn consume_payload(payload: &[u8]) -> usize {
    payload
        .iter()
        .fold(0usize, |acc, byte| acc.rotate_left(5) ^ usize::from(*byte))
}

fn deframe_all_direct<D: Deframer>(data: &[u8], deframer: &D) -> usize {
    let mut reader = Cursor::new(data);
    let mut buffer = Vec::new();
    let mut total = 0usize;
    while let Some(n) = deframer.read_and_deframe(&mut reader, &mut buffer).unwrap() {
        total = total.wrapping_add(consume_payload(&buffer[..n]));
    }
    total
}

fn deframe_all_accounted<D: Deframer>(data: &[u8], deframer: D) -> usize {
    let mut reader = StreamReader::new(Cursor::new(data), deframer);
    let mut total = 0usize;
    reader
        .process_all(|payload| {
            total = total.wrapping_add(consume_payload(payload));
            Ok(())
        })
        .unwrap();
    total
}

fn deframe_all_receipt<D: Deframer>(data: &[u8], deframer: D) -> usize {
    let mut reader = StreamReader::new(Cursor::new(data), deframer);
    let mut total = 0usize;
    let mut receipt_acc = 0u64;
    reader
        .process_all_with_receipt(|frame| {
            total = total.wrapping_add(consume_payload(frame.payload));
            receipt_acc = receipt_acc
                .wrapping_add(frame.receipt.frame_start)
                .wrapping_add(frame.receipt.wire_len);
            Ok(())
        })
        .unwrap();
    black_box((total, receipt_acc)).0
}

fn deframe_all_slice_direct<D: SliceDeframer>(data: &[u8], deframer: &D) -> usize {
    let mut pos = 0usize;
    let mut total = 0usize;
    while let Some(range) = deframer.deframe_slice(data, &mut pos).unwrap() {
        total = total.wrapping_add(consume_payload(&data[range]));
    }
    total
}

fn deframe_all_slice_accounted<D: SliceDeframer>(data: &[u8], deframer: D) -> usize {
    let mut reader = SliceReader::new(data, deframer);
    let mut total = 0usize;
    reader
        .process_all(|payload| {
            total = total.wrapping_add(consume_payload(payload));
            Ok(())
        })
        .unwrap();
    total
}

fn deframe_all_slice_receipt<D: SliceDeframer>(data: &[u8], deframer: D) -> usize {
    let mut reader = SliceReader::new(data, deframer);
    let mut total = 0usize;
    let mut receipt_acc = 0u64;
    reader
        .process_all_with_receipt(|frame| {
            total = total.wrapping_add(consume_payload(frame.payload));
            receipt_acc = receipt_acc
                .wrapping_add(frame.receipt.frame_start)
                .wrapping_add(frame.receipt.wire_len);
            Ok(())
        })
        .unwrap();
    black_box((total, receipt_acc)).0
}

bench_fn!(write_default, setup = events_with_writer_parity, (events: Vec<TelemetryEvent>) -> usize {
    write_all_simple(&events, DefaultFramer)
});
bench_fn!(write_xxhash64, setup = events, (events: Vec<TelemetryEvent>) -> usize {
    write_all_simple(&events, ChecksumFramer::new(XxHash64::new()))
});
bench_fn!(write_direct, setup = events_with_writer_parity, (events: Vec<TelemetryEvent>) -> usize {
    frame_all_direct(&events, &DefaultFramer)
});
bench_fn!(write_accounted, setup = events_with_writer_parity, (events: Vec<TelemetryEvent>) -> usize {
    frame_all_accounted(&events, DefaultFramer)
});
bench_fn!(write_receipt, setup = events_with_writer_parity, (events: Vec<TelemetryEvent>) -> usize {
    frame_all_receipt(&events, DefaultFramer)
});
bench_fn!(write_crc32_direct, setup = events_with_writer_parity, (events: Vec<TelemetryEvent>) -> usize {
    let mut builder = FlatBufferBuilder::new();
    let mut buf = Vec::new();
    let mut sink = Cursor::new(&mut buf);
    let framer = ChecksumFramer::new(Crc32::new());
    for event in &events {
        builder.reset();
        black_box(event).serialize(&mut builder).unwrap();
        framer
            .frame_and_write(&mut sink, builder.finished_data())
            .unwrap();
    }
    buf.len()
});
bench_fn!(write_crc32, setup = events_with_writer_parity, (events: Vec<TelemetryEvent>) -> usize {
    frame_all_accounted(&events, ChecksumFramer::new(Crc32::new()))
});
bench_fn!(write_crc32_receipt, setup = events_with_writer_parity, (events: Vec<TelemetryEvent>) -> usize {
    frame_all_receipt(&events, ChecksumFramer::new(Crc32::new()))
});

bench_fn!(write_static_sync_policy_not_due, setup = events, (events: Vec<TelemetryEvent>) -> usize {
    let policy = SyncEveryNFrames::new(
        NonZeroU64::new((MESSAGE_COUNT + 1) as u64).unwrap(),
        SyncMode::Data,
    );
    let mut writer =
        StreamWriter::new(CountedDurable::new(), DefaultFramer).with_sync_policy(policy);
    for event in &events {
        writer.write(black_box(event)).unwrap();
    }
    writer.into_inner().inner.into_inner().len()
});
bench_fn!(write_static_sync_policy_once, setup = events, (events: Vec<TelemetryEvent>) -> usize {
    let policy = SyncEveryNFrames::new(
        NonZeroU64::new(MESSAGE_COUNT as u64).unwrap(),
        SyncMode::Data,
    );
    let mut writer =
        StreamWriter::new(CountedDurable::new(), DefaultFramer).with_sync_policy(policy);
    for event in &events {
        writer.write(black_box(event)).unwrap();
    }
    let sink = writer.into_inner();
    black_box(sink.syncs);
    sink.inner.into_inner().len()
});
bench_fn!(write_static_memory_policy_not_due, setup = events, (events: Vec<TelemetryEvent>) -> usize {
    let mut writer =
        StreamWriter::new(Cursor::new(Vec::new()), DefaultFramer).with_memory_policy(GateOpenNoOp);
    for event in &events {
        writer.write(black_box(event)).unwrap();
    }
    writer.into_inner().into_inner().len()
});

bench_fn!(read_default, setup = default_stream, (data: Vec<u8>) -> usize {
    read_len_all(&data, DefaultDeframer::new())
});
bench_fn!(read_xxhash64, setup = xxhash64_stream, (data: Vec<u8>) -> usize {
    read_len_all(&data, ChecksumDeframer::new(XxHash64::new()))
});
bench_fn!(read_direct, setup = default_stream, (data: Vec<u8>) -> usize {
    deframe_all_direct(&data, &DefaultDeframer::new())
});
bench_fn!(read_accounted, setup = default_stream, (data: Vec<u8>) -> usize {
    deframe_all_accounted(&data, DefaultDeframer::new())
});
bench_fn!(read_receipt, setup = default_stream, (data: Vec<u8>) -> usize {
    deframe_all_receipt(&data, DefaultDeframer::new())
});
bench_fn!(read_crc32_direct, setup = crc32_stream, (data: Vec<u8>) -> usize {
    deframe_all_direct(&data, &ChecksumDeframer::new(Crc32::new()))
});
bench_fn!(read_crc32, setup = crc32_stream, (data: Vec<u8>) -> usize {
    deframe_all_accounted(&data, ChecksumDeframer::new(Crc32::new()))
});
bench_fn!(read_crc32_receipt, setup = crc32_stream, (data: Vec<u8>) -> usize {
    deframe_all_receipt(&data, ChecksumDeframer::new(Crc32::new()))
});
bench_fn!(read_slice_direct, setup = default_stream, (data: Vec<u8>) -> usize {
    deframe_all_slice_direct(&data, &DefaultDeframer::new())
});
bench_fn!(read_slice_accounted, setup = default_stream, (data: Vec<u8>) -> usize {
    deframe_all_slice_accounted(&data, DefaultDeframer::new())
});
bench_fn!(read_slice_receipt, setup = default_stream, (data: Vec<u8>) -> usize {
    deframe_all_slice_receipt(&data, DefaultDeframer::new())
});
bench_fn!(read_crc32_slice_direct, setup = crc32_stream, (data: Vec<u8>) -> usize {
    deframe_all_slice_direct(&data, &ChecksumDeframer::new(Crc32::new()))
});
bench_fn!(read_crc32_slice_accounted, setup = crc32_stream, (data: Vec<u8>) -> usize {
    deframe_all_slice_accounted(&data, ChecksumDeframer::new(Crc32::new()))
});
bench_fn!(read_crc32_slice_receipt, setup = crc32_stream, (data: Vec<u8>) -> usize {
    deframe_all_slice_receipt(&data, ChecksumDeframer::new(Crc32::new()))
});

// =============================================================================
// Framing-Only Workloads (Task A5 / P4)
// =============================================================================

type PrebuiltBuilders = Vec<FlatBufferBuilder<'static>>;
type VecCursor = Cursor<Vec<u8>>;
type DefaultCursorWriter = StreamWriter<'static, VecCursor, DefaultFramer>;
type Crc32CursorWriter = StreamWriter<'static, VecCursor, ChecksumFramer<Crc32>>;
type WarmedDefaultWriter = StreamWriter<'static, CountedDurable, DefaultFramer>;
type WarmedSyncWriter = StreamWriter<
    'static,
    CountedDurable,
    DefaultFramer,
    flatbuffers::DefaultAllocator,
    flatstream::Syncing<SyncEveryNFrames>,
>;
type WarmedMemoryWriter = StreamWriter<
    'static,
    CountedDurable,
    DefaultFramer,
    flatbuffers::DefaultAllocator,
    flatstream::NoSync,
    flatstream::WriterMemoryPolicy<GateOpenNoOp, flatstream::DefaultBuilderFactory>,
>;
type DefaultCursorReader = StreamReader<VecCursor, DefaultDeframer>;
type Crc32CursorReader = StreamReader<VecCursor, ChecksumDeframer<Crc32>>;

fn prebuilt_builders() -> PrebuiltBuilders {
    events()
        .into_iter()
        .map(|ev| {
            let mut b = FlatBufferBuilder::with_capacity(PREWARMED_PAYLOAD_CAPACITY);
            ev.serialize(&mut b).unwrap();
            b
        })
        .collect()
}

fn warmed_internal_builder() -> FlatBufferBuilder<'static> {
    let mut b = FlatBufferBuilder::with_capacity(PREWARMED_PAYLOAD_CAPACITY);
    let sample = TelemetryEvent {
        device_id: 0,
        timestamp: 1672531200,
        value: 0.0,
    };
    sample.serialize(&mut b).unwrap();
    b.reset();
    b
}

fn setup_framing_write_direct() -> (PrebuiltBuilders, VecCursor) {
    (
        prebuilt_builders(),
        Cursor::new(Vec::with_capacity(PREALLOCATED_WIRE_CAPACITY)),
    )
}

fn setup_framing_writer<F: Framer>(
    framer: F,
) -> (PrebuiltBuilders, StreamWriter<'static, VecCursor, F>) {
    let sink = Cursor::new(Vec::with_capacity(PREALLOCATED_WIRE_CAPACITY));
    let writer = StreamWriter::with_builder(
        sink,
        framer,
        FlatBufferBuilder::with_capacity(PREWARMED_PAYLOAD_CAPACITY),
    );
    (prebuilt_builders(), writer)
}

fn setup_framing_write_accounted() -> (PrebuiltBuilders, DefaultCursorWriter) {
    setup_framing_writer(DefaultFramer)
}

fn setup_framing_write_crc32_accounted() -> (PrebuiltBuilders, Crc32CursorWriter) {
    setup_framing_writer(ChecksumFramer::new(Crc32::new()))
}

#[inline(always)]
fn frame_prebuilt_direct<F: Framer>(
    mut builders: PrebuiltBuilders,
    mut sink: VecCursor,
    framer: F,
) -> (usize, PrebuiltBuilders, VecCursor) {
    for b in &mut builders {
        let payload = black_box(b).finished_data();
        framer.frame_and_write(&mut sink, payload).unwrap();
    }
    (sink.get_ref().len(), builders, sink)
}

#[inline(always)]
fn frame_prebuilt_accounted<F: Framer>(
    mut builders: PrebuiltBuilders,
    mut writer: StreamWriter<'static, VecCursor, F>,
) -> (usize, PrebuiltBuilders, StreamWriter<'static, VecCursor, F>) {
    for b in &mut builders {
        writer.write_finished(black_box(b)).unwrap();
    }
    (writer.bytes_written() as usize, builders, writer)
}

#[inline(always)]
fn frame_prebuilt_receipt<F: Framer>(
    mut builders: PrebuiltBuilders,
    mut writer: StreamWriter<'static, VecCursor, F>,
) -> (usize, PrebuiltBuilders, StreamWriter<'static, VecCursor, F>) {
    let mut receipt_acc = 0u64;
    for b in &mut builders {
        let receipt = writer.write_finished_with_receipt(black_box(b)).unwrap();
        receipt_acc = receipt_acc
            .wrapping_add(receipt.frame_start)
            .wrapping_add(receipt.wire_len);
    }
    let out = black_box((writer.bytes_written() as usize, receipt_acc)).0;
    (out, builders, writer)
}

bench_fn!(
    framing_write_direct,
    setup = setup_framing_write_direct,
    ((builders, sink): (PrebuiltBuilders, VecCursor)) -> (usize, PrebuiltBuilders, VecCursor) {
        frame_prebuilt_direct(builders, sink, DefaultFramer)
    }
);
bench_fn!(
    framing_write_accounted,
    setup = setup_framing_write_accounted,
    ((builders, writer): (PrebuiltBuilders, DefaultCursorWriter)) -> (usize, PrebuiltBuilders, DefaultCursorWriter) {
        frame_prebuilt_accounted(builders, writer)
    }
);
bench_fn!(
    framing_write_receipt,
    setup = setup_framing_write_accounted,
    ((builders, writer): (PrebuiltBuilders, DefaultCursorWriter)) -> (usize, PrebuiltBuilders, DefaultCursorWriter) {
        frame_prebuilt_receipt(builders, writer)
    }
);
bench_fn!(
    framing_write_crc32_direct,
    setup = setup_framing_write_direct,
    ((builders, sink): (PrebuiltBuilders, VecCursor)) -> (usize, PrebuiltBuilders, VecCursor) {
        frame_prebuilt_direct(builders, sink, ChecksumFramer::new(Crc32::new()))
    }
);
bench_fn!(
    framing_write_crc32,
    setup = setup_framing_write_crc32_accounted,
    ((builders, writer): (PrebuiltBuilders, Crc32CursorWriter)) -> (usize, PrebuiltBuilders, Crc32CursorWriter) {
        frame_prebuilt_accounted(builders, writer)
    }
);
bench_fn!(
    framing_write_crc32_receipt,
    setup = setup_framing_write_crc32_accounted,
    ((builders, writer): (PrebuiltBuilders, Crc32CursorWriter)) -> (usize, PrebuiltBuilders, Crc32CursorWriter) {
        frame_prebuilt_receipt(builders, writer)
    }
);

fn new_warmed_writer() -> WarmedDefaultWriter {
    StreamWriter::with_builder(
        CountedDurable::with_capacity(PREALLOCATED_WIRE_CAPACITY),
        DefaultFramer,
        warmed_internal_builder(),
    )
}

fn setup_warmed_default_writer() -> (Vec<TelemetryEvent>, WarmedDefaultWriter) {
    (events(), new_warmed_writer())
}

fn setup_warmed_sync_not_due_writer() -> (Vec<TelemetryEvent>, WarmedSyncWriter) {
    let policy = SyncEveryNFrames::new(
        NonZeroU64::new((MESSAGE_COUNT + 1) as u64).unwrap(),
        SyncMode::Data,
    );
    (events(), new_warmed_writer().with_sync_policy(policy))
}

fn setup_warmed_sync_once_writer() -> (Vec<TelemetryEvent>, WarmedSyncWriter) {
    let policy = SyncEveryNFrames::new(
        NonZeroU64::new(MESSAGE_COUNT as u64).unwrap(),
        SyncMode::Data,
    );
    (events(), new_warmed_writer().with_sync_policy(policy))
}

fn setup_warmed_memory_not_due_writer() -> (Vec<TelemetryEvent>, WarmedMemoryWriter) {
    (
        events(),
        new_warmed_writer().with_memory_policy(GateOpenNoOp),
    )
}

macro_rules! bench_warmed_write {
    ($name:ident, $setup:ident, $writer_ty:ty) => {
        bench_fn!(
            $name,
            setup = $setup,
            ((events, mut writer): (Vec<TelemetryEvent>, $writer_ty)) -> (usize, Vec<TelemetryEvent>, $writer_ty) {
                for event in &events {
                    writer.write(black_box(event)).unwrap();
                }
                (writer.bytes_written() as usize, events, writer)
            }
        );
    };
}

bench_warmed_write!(
    framing_write_default_warmed,
    setup_warmed_default_writer,
    WarmedDefaultWriter
);
bench_warmed_write!(
    framing_write_static_sync_policy_not_due,
    setup_warmed_sync_not_due_writer,
    WarmedSyncWriter
);
bench_warmed_write!(
    framing_write_static_sync_policy_once,
    setup_warmed_sync_once_writer,
    WarmedSyncWriter
);
bench_warmed_write!(
    framing_write_static_memory_policy_not_due,
    setup_warmed_memory_not_due_writer,
    WarmedMemoryWriter
);

fn stream_with_warmup_frame<F: Framer>(framer: F) -> Vec<u8> {
    let mut buf = Vec::with_capacity(PREALLOCATED_WIRE_CAPACITY);
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), framer);
    writer
        .write(&TelemetryEvent {
            device_id: 0,
            timestamp: 1672531200,
            value: 0.0,
        })
        .unwrap();
    for event in events() {
        writer.write(&event).unwrap();
    }
    drop(writer);
    buf
}

fn setup_warmed_direct_reader<F: Framer, D: Deframer>(
    framer: F,
    deframer: D,
) -> (VecCursor, Vec<u8>) {
    let mut cursor = Cursor::new(stream_with_warmup_frame(framer));
    let mut buffer = Vec::with_capacity(PREWARMED_PAYLOAD_CAPACITY);
    assert!(deframer
        .read_and_deframe(&mut cursor, &mut buffer)
        .unwrap()
        .is_some());
    (cursor, buffer)
}

fn setup_warmed_stream_reader<F: Framer, D: Deframer>(
    framer: F,
    deframer: D,
) -> StreamReader<VecCursor, D> {
    let cursor = Cursor::new(stream_with_warmup_frame(framer));
    let mut reader = StreamReader::with_capacity(cursor, deframer, PREWARMED_PAYLOAD_CAPACITY);
    assert!(reader.read_message().unwrap().is_some());
    reader
}

fn setup_framing_read_direct() -> (VecCursor, Vec<u8>) {
    setup_warmed_direct_reader(DefaultFramer, DefaultDeframer::new())
}

fn setup_framing_read_accounted() -> DefaultCursorReader {
    setup_warmed_stream_reader(DefaultFramer, DefaultDeframer::new())
}

fn setup_framing_read_crc32_direct() -> (VecCursor, Vec<u8>) {
    setup_warmed_direct_reader(
        ChecksumFramer::new(Crc32::new()),
        ChecksumDeframer::new(Crc32::new()),
    )
}

fn setup_framing_read_crc32_accounted() -> Crc32CursorReader {
    setup_warmed_stream_reader(
        ChecksumFramer::new(Crc32::new()),
        ChecksumDeframer::new(Crc32::new()),
    )
}

fn deframe_warmed_direct<D: Deframer>(
    cursor: &mut VecCursor,
    buffer: &mut Vec<u8>,
    deframer: &D,
) -> usize {
    let mut total = 0usize;
    while let Some(n) = deframer.read_and_deframe(cursor, buffer).unwrap() {
        total = total.wrapping_add(consume_payload(&buffer[..n]));
    }
    total
}

fn deframe_warmed_accounted<D: Deframer>(reader: &mut StreamReader<VecCursor, D>) -> usize {
    let mut total = 0usize;
    reader
        .process_all(|payload| {
            total = total.wrapping_add(consume_payload(payload));
            Ok(())
        })
        .unwrap();
    total
}

fn deframe_warmed_receipt<D: Deframer>(reader: &mut StreamReader<VecCursor, D>) -> usize {
    let mut total = 0usize;
    let mut receipt_acc = 0u64;
    reader
        .process_all_with_receipt(|frame| {
            total = total.wrapping_add(consume_payload(frame.payload));
            receipt_acc = receipt_acc
                .wrapping_add(frame.receipt.frame_start)
                .wrapping_add(frame.receipt.wire_len);
            Ok(())
        })
        .unwrap();
    black_box((total, receipt_acc)).0
}

bench_fn!(
    framing_read_direct,
    setup = setup_framing_read_direct,
    ((mut cursor, mut buffer): (VecCursor, Vec<u8>)) -> (usize, VecCursor, Vec<u8>) {
        let total = deframe_warmed_direct(&mut cursor, &mut buffer, &DefaultDeframer::new());
        (total, cursor, buffer)
    }
);
bench_fn!(
    framing_read_accounted,
    setup = setup_framing_read_accounted,
    (mut reader: DefaultCursorReader) -> (usize, DefaultCursorReader) {
        let total = deframe_warmed_accounted(&mut reader);
        (total, reader)
    }
);
bench_fn!(
    framing_read_receipt,
    setup = setup_framing_read_accounted,
    (mut reader: DefaultCursorReader) -> (usize, DefaultCursorReader) {
        let total = deframe_warmed_receipt(&mut reader);
        (total, reader)
    }
);
bench_fn!(
    framing_read_crc32_direct,
    setup = setup_framing_read_crc32_direct,
    ((mut cursor, mut buffer): (VecCursor, Vec<u8>)) -> (usize, VecCursor, Vec<u8>) {
        let total = deframe_warmed_direct(
            &mut cursor,
            &mut buffer,
            &ChecksumDeframer::new(Crc32::new()),
        );
        (total, cursor, buffer)
    }
);
bench_fn!(
    framing_read_crc32,
    setup = setup_framing_read_crc32_accounted,
    (mut reader: Crc32CursorReader) -> (usize, Crc32CursorReader) {
        let total = deframe_warmed_accounted(&mut reader);
        (total, reader)
    }
);
bench_fn!(
    framing_read_crc32_receipt,
    setup = setup_framing_read_crc32_accounted,
    (mut reader: Crc32CursorReader) -> (usize, Crc32CursorReader) {
        let total = deframe_warmed_receipt(&mut reader);
        (total, reader)
    }
);
bench_fn!(framing_read_slice_direct, setup = default_stream, (data: Vec<u8>) -> (usize, Vec<u8>) {
    (deframe_all_slice_direct(&data, &DefaultDeframer::new()), data)
});
bench_fn!(framing_read_slice_accounted, setup = default_stream, (data: Vec<u8>) -> (usize, Vec<u8>) {
    (deframe_all_slice_accounted(&data, DefaultDeframer::new()), data)
});
bench_fn!(framing_read_slice_receipt, setup = default_stream, (data: Vec<u8>) -> (usize, Vec<u8>) {
    (deframe_all_slice_receipt(&data, DefaultDeframer::new()), data)
});
bench_fn!(framing_read_crc32_slice_direct, setup = crc32_stream, (data: Vec<u8>) -> (usize, Vec<u8>) {
    (deframe_all_slice_direct(&data, &ChecksumDeframer::new(Crc32::new())), data)
});
bench_fn!(framing_read_crc32_slice_accounted, setup = crc32_stream, (data: Vec<u8>) -> (usize, Vec<u8>) {
    (deframe_all_slice_accounted(&data, ChecksumDeframer::new(Crc32::new())), data)
});
bench_fn!(framing_read_crc32_slice_receipt, setup = crc32_stream, (data: Vec<u8>) -> (usize, Vec<u8>) {
    (deframe_all_slice_receipt(&data, ChecksumDeframer::new(Crc32::new())), data)
});

library_benchmark_group!(
    name = end_to_end_workloads;
    benchmarks =
        write_default,
        write_xxhash64,
        write_static_memory_policy_not_due,
        write_static_sync_policy_not_due,
        write_static_sync_policy_once,
        read_default,
        read_xxhash64,
        write_direct,
        write_accounted,
        write_receipt,
        write_crc32_direct,
        write_crc32,
        write_crc32_receipt,
        read_direct,
        read_accounted,
        read_receipt,
        read_crc32_direct,
        read_crc32,
        read_crc32_receipt,
        read_slice_direct,
        read_slice_accounted,
        read_slice_receipt,
        read_crc32_slice_direct,
        read_crc32_slice_accounted,
        read_crc32_slice_receipt
);

library_benchmark_group!(
    name = framing_only_workloads;
    benchmarks =
        framing_write_direct,
        framing_write_accounted,
        framing_write_receipt,
        framing_write_crc32_direct,
        framing_write_crc32,
        framing_write_crc32_receipt,
        framing_write_default_warmed,
        framing_write_static_sync_policy_not_due,
        framing_write_static_sync_policy_once,
        framing_write_static_memory_policy_not_due,
        framing_read_direct,
        framing_read_accounted,
        framing_read_receipt,
        framing_read_crc32_direct,
        framing_read_crc32,
        framing_read_crc32_receipt,
        framing_read_slice_direct,
        framing_read_slice_accounted,
        framing_read_slice_receipt,
        framing_read_crc32_slice_direct,
        framing_read_crc32_slice_accounted,
        framing_read_crc32_slice_receipt
);

main!(
    library_benchmark_groups = end_to_end_workloads,
    framing_only_workloads
);
