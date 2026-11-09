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
// telemetry frames. Unlike the wall-clock Criterion suite these counts are
// immune to scheduler/thermal noise — but they are NOT machine-universal
// constants: they are stable only for a pinned toolchain, dependency set,
// target, and flags. Compare runs within one pinned environment
// (scripts/instruction_counts.sh pins the container); treat deltas across
// environments as meaningless.
//
// ## Position-accounting isolation (task A2)
//
// The end-to-end workloads below cannot, on their own, say how much of a
// write/read is the `StreamWriter`/`StreamReader` position accounting versus
// the builder and framing work they share. A2 isolates it by *pairing* each
// accounted path against a `*_direct` twin that performs byte-identical builder,
// framing, and checksum work but drives the `Framer`/`Deframer` straight over a
// raw `Cursor` — no `CountingWriter`/`CountingReader`, no receipt arithmetic,
// no `FrameReceipt`/`ReadFrame`. The instruction delta between a twin and its
// accounted sibling is therefore the accounting cost alone.
//
// Three writer arms and three reader arms per framing scheme make the
// distinction the task calls out — "counting wrappers and receipt arithmetic
// execute on every frame" — visible separately:
//
// - `*_direct`         — baseline: framing only, no accounting.
// - `write_accounted` / `write_crc32` / `read_*` — the common accounted path
//                        (`write_finished` / `process_all`). The byte counter
//                        increments every I/O call, but the receipt it feeds is
//                        discarded, so its arithmetic is a DCE candidate.
// - `*_receipt`        — `write_finished_with_receipt` /
//                        `process_all_with_receipt` with the receipt
//                        `black_box`ed so frame_start/wire_len math cannot be
//                        elided: the full receipt cost.
//
// Both schemes (default and CRC-32) are covered. The `write_xxhash64` /
// `read_xxhash64` and policy arms are retained unchanged as the continuity
// baseline for the E3/E4 findings recorded in the same environment.
//
// Requires valgrind (Linux) and a matching `gungraun-runner`; run via
// scripts/instruction_counts.sh. Gated behind the `instruction_bench` feature
// so plain `cargo bench` skips it. Stream/event construction for the read
// benches runs outside the measured section via setup functions.
// ---

const MESSAGE_COUNT: usize = 100;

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
        // Stack-staged: a heap Vec here would put an allocation inside every
        // measured iteration and pollute the instruction counts.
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

struct GateOpenNoOp;

impl MemoryPolicy for GateOpenNoOp {
    fn should_reset(&mut self, _: usize, _: usize) -> Option<ReclamationReason> {
        None
    }

    fn baseline_capacity(&self) -> usize {
        1
    }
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

fn default_stream() -> Vec<u8> {
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), DefaultFramer);
    for event in events() {
        writer.write(&event).unwrap();
    }
    buf
}

fn xxhash64_stream() -> Vec<u8> {
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), ChecksumFramer::new(XxHash64::new()));
    for event in events() {
        writer.write(&event).unwrap();
    }
    buf
}

fn crc32_stream() -> Vec<u8> {
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), ChecksumFramer::new(Crc32::new()));
    for event in events() {
        writer.write(&event).unwrap();
    }
    buf
}

fn events_with_writer_parity() -> Vec<TelemetryEvent> {
    let events = events();
    assert_eq!(
        frame_all_direct_bytes(&events, &DefaultFramer),
        frame_all_accounted_bytes(&events, DefaultFramer),
        "default direct/accounted baselines must emit identical bytes"
    );
    assert_eq!(
        frame_all_direct_bytes(&events, &ChecksumFramer::new(Crc32::new())),
        frame_all_accounted_bytes(&events, ChecksumFramer::new(Crc32::new())),
        "CRC-32 direct/accounted baselines must emit identical bytes"
    );
    events
}

#[library_benchmark]
#[bench::messages_100(setup = events_with_writer_parity)]
fn write_default(events: Vec<TelemetryEvent>) -> usize {
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), DefaultFramer);
    for event in &events {
        writer.write(black_box(event)).unwrap();
    }
    buf.len()
}

#[library_benchmark]
#[bench::messages_100(setup = events)]
fn write_xxhash64(events: Vec<TelemetryEvent>) -> usize {
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), ChecksumFramer::new(XxHash64::new()));
    for event in &events {
        writer.write(black_box(event)).unwrap();
    }
    buf.len()
}

// --- A2 writer position-accounting isolation ---
//
// `write_direct` and `write_crc32_direct` are the accounting-free baselines:
// they reuse one `FlatBufferBuilder` and call the framer straight over a raw
// `Cursor`, doing byte-identical serialize + frame work to the accounted arms
// but without the `CountingWriter`, receipt arithmetic, or sync/memory backend
// calls a `StreamWriter` runs on every frame.

fn frame_all_direct_bytes<F: Framer>(events: &[TelemetryEvent], framer: &F) -> Vec<u8> {
    let mut builder = FlatBufferBuilder::new();
    let mut buf = Vec::new();
    // Match the accounted arms' sink exactly (`Cursor<&mut Vec<u8>>`) so the
    // only difference measured is the accounting the `StreamWriter` layers on.
    let mut sink = Cursor::new(&mut buf);
    for event in events {
        builder.reset();
        black_box(event).serialize(&mut builder).unwrap();
        let payload = builder.finished_data();
        framer.frame_and_write(&mut sink, payload).unwrap();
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

#[library_benchmark]
#[bench::messages_100(setup = events_with_writer_parity)]
fn write_direct(events: Vec<TelemetryEvent>) -> usize {
    frame_all_direct(&events, &DefaultFramer)
}

#[library_benchmark]
#[bench::messages_100(setup = events_with_writer_parity)]
fn write_accounted(events: Vec<TelemetryEvent>) -> usize {
    let mut builder = FlatBufferBuilder::new();
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), DefaultFramer);
    for event in &events {
        builder.reset();
        black_box(event).serialize(&mut builder).unwrap();
        writer.write_finished(&mut builder).unwrap();
    }
    buf.len()
}

#[library_benchmark]
#[bench::messages_100(setup = events_with_writer_parity)]
fn write_receipt(events: Vec<TelemetryEvent>) -> usize {
    let mut builder = FlatBufferBuilder::new();
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), DefaultFramer);
    let mut receipt_acc = 0u64;
    for event in &events {
        builder.reset();
        black_box(event).serialize(&mut builder).unwrap();
        let receipt = writer.write_finished_with_receipt(&mut builder).unwrap();
        receipt_acc = receipt_acc
            .wrapping_add(receipt.frame_start)
            .wrapping_add(receipt.wire_len);
    }
    black_box((buf.len(), receipt_acc)).0
}

#[library_benchmark]
#[bench::messages_100(setup = events_with_writer_parity)]
fn write_crc32_direct(events: Vec<TelemetryEvent>) -> usize {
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
}

#[library_benchmark]
#[bench::messages_100(setup = events_with_writer_parity)]
fn write_crc32(events: Vec<TelemetryEvent>) -> usize {
    let mut builder = FlatBufferBuilder::new();
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), ChecksumFramer::new(Crc32::new()));
    for event in &events {
        builder.reset();
        black_box(event).serialize(&mut builder).unwrap();
        writer.write_finished(&mut builder).unwrap();
    }
    buf.len()
}

#[library_benchmark]
#[bench::messages_100(setup = events_with_writer_parity)]
fn write_crc32_receipt(events: Vec<TelemetryEvent>) -> usize {
    let mut builder = FlatBufferBuilder::new();
    let mut buf = Vec::new();
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), ChecksumFramer::new(Crc32::new()));
    let mut receipt_acc = 0u64;
    for event in &events {
        builder.reset();
        black_box(event).serialize(&mut builder).unwrap();
        let receipt = writer.write_finished_with_receipt(&mut builder).unwrap();
        receipt_acc = receipt_acc
            .wrapping_add(receipt.frame_start)
            .wrapping_add(receipt.wire_len);
    }
    black_box((buf.len(), receipt_acc)).0
}

#[library_benchmark]
#[bench::messages_100(setup = events)]
fn write_static_sync_policy_not_due(events: Vec<TelemetryEvent>) -> usize {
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
}

#[library_benchmark]
#[bench::messages_100(setup = events)]
fn write_static_sync_policy_once(events: Vec<TelemetryEvent>) -> usize {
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
}

#[library_benchmark]
#[bench::messages_100(setup = events)]
fn write_static_memory_policy_not_due(events: Vec<TelemetryEvent>) -> usize {
    let mut writer =
        StreamWriter::new(Cursor::new(Vec::new()), DefaultFramer).with_memory_policy(GateOpenNoOp);
    for event in &events {
        writer.write(black_box(event)).unwrap();
    }
    writer.into_inner().into_inner().len()
}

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

#[library_benchmark]
#[bench::messages_100(setup = default_stream)]
fn read_default(data: Vec<u8>) -> usize {
    read_len_all(&data, DefaultDeframer::new())
}

#[library_benchmark]
#[bench::messages_100(setup = xxhash64_stream)]
fn read_xxhash64(data: Vec<u8>) -> usize {
    read_len_all(&data, ChecksumDeframer::new(XxHash64::new()))
}

// --- A2 reader position-accounting isolation ---
//
// `read_*_direct` drive the `Deframer` straight over a raw `Cursor` with a
// caller-owned buffer, doing byte-identical header/checksum/payload work to the
// accounted arms but without the `CountingReader` byte tally, `bytes_consumed`
// arithmetic, or `ReadFrame`/`FrameReceipt` construction a `StreamReader` runs
// per frame. Every arm calls the same non-inlined payload consumer so LLVM
// cannot replace the read with a known length.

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

#[library_benchmark]
#[bench::messages_100(setup = default_stream)]
fn read_direct(data: Vec<u8>) -> usize {
    deframe_all_direct(&data, &DefaultDeframer::new())
}

#[library_benchmark]
#[bench::messages_100(setup = default_stream)]
fn read_accounted(data: Vec<u8>) -> usize {
    deframe_all_accounted(&data, DefaultDeframer::new())
}

#[library_benchmark]
#[bench::messages_100(setup = default_stream)]
fn read_receipt(data: Vec<u8>) -> usize {
    deframe_all_receipt(&data, DefaultDeframer::new())
}

#[library_benchmark]
#[bench::messages_100(setup = crc32_stream)]
fn read_crc32_direct(data: Vec<u8>) -> usize {
    deframe_all_direct(&data, &ChecksumDeframer::new(Crc32::new()))
}

#[library_benchmark]
#[bench::messages_100(setup = crc32_stream)]
fn read_crc32(data: Vec<u8>) -> usize {
    deframe_all_accounted(&data, ChecksumDeframer::new(Crc32::new()))
}

#[library_benchmark]
#[bench::messages_100(setup = crc32_stream)]
fn read_crc32_receipt(data: Vec<u8>) -> usize {
    deframe_all_receipt(&data, ChecksumDeframer::new(Crc32::new()))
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

#[library_benchmark]
#[bench::messages_100(setup = default_stream)]
fn read_slice_direct(data: Vec<u8>) -> usize {
    deframe_all_slice_direct(&data, &DefaultDeframer::new())
}

#[library_benchmark]
#[bench::messages_100(setup = default_stream)]
fn read_slice_accounted(data: Vec<u8>) -> usize {
    deframe_all_slice_accounted(&data, DefaultDeframer::new())
}

#[library_benchmark]
#[bench::messages_100(setup = default_stream)]
fn read_slice_receipt(data: Vec<u8>) -> usize {
    deframe_all_slice_receipt(&data, DefaultDeframer::new())
}

#[library_benchmark]
#[bench::messages_100(setup = crc32_stream)]
fn read_crc32_slice_direct(data: Vec<u8>) -> usize {
    deframe_all_slice_direct(&data, &ChecksumDeframer::new(Crc32::new()))
}

#[library_benchmark]
#[bench::messages_100(setup = crc32_stream)]
fn read_crc32_slice_accounted(data: Vec<u8>) -> usize {
    deframe_all_slice_accounted(&data, ChecksumDeframer::new(Crc32::new()))
}

#[library_benchmark]
#[bench::messages_100(setup = crc32_stream)]
fn read_crc32_slice_receipt(data: Vec<u8>) -> usize {
    deframe_all_slice_receipt(&data, ChecksumDeframer::new(Crc32::new()))
}

// =============================================================================
// Framing-Only Workloads (Task A5 / P4)
//
// Unlike `end_to_end_workloads`, which include `FlatBufferBuilder` allocation,
// per-frame serialization, output `Vec` growth, and first-frame reader buffer
// growth inside the measured region, every arm in `framing_only_workloads`
// performs all builder serialization, buffer preallocation, reader/writer
// construction, and warmup inside `setup`, and returns its owned fixture so
// teardown/deallocation happens outside the Callgrind-measured region.
// =============================================================================

const PREALLOCATED_WIRE_CAPACITY: usize = 8192;
const PREWARMED_PAYLOAD_CAPACITY: usize = 128;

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

fn setup_framing_write_accounted() -> (PrebuiltBuilders, DefaultCursorWriter) {
    let sink = Cursor::new(Vec::with_capacity(PREALLOCATED_WIRE_CAPACITY));
    let writer = StreamWriter::with_builder(
        sink,
        DefaultFramer,
        FlatBufferBuilder::with_capacity(PREWARMED_PAYLOAD_CAPACITY),
    );
    (prebuilt_builders(), writer)
}

fn setup_framing_write_crc32_direct() -> (PrebuiltBuilders, VecCursor) {
    (
        prebuilt_builders(),
        Cursor::new(Vec::with_capacity(PREALLOCATED_WIRE_CAPACITY)),
    )
}

fn setup_framing_write_crc32_accounted() -> (PrebuiltBuilders, Crc32CursorWriter) {
    let sink = Cursor::new(Vec::with_capacity(PREALLOCATED_WIRE_CAPACITY));
    let writer = StreamWriter::with_builder(
        sink,
        ChecksumFramer::new(Crc32::new()),
        FlatBufferBuilder::with_capacity(PREWARMED_PAYLOAD_CAPACITY),
    );
    (prebuilt_builders(), writer)
}

#[library_benchmark]
#[bench::messages_100(setup = setup_framing_write_direct)]
fn framing_write_direct(
    (mut builders, mut sink): (PrebuiltBuilders, VecCursor),
) -> (usize, PrebuiltBuilders, VecCursor) {
    for b in &mut builders {
        let payload = black_box(b).finished_data();
        DefaultFramer.frame_and_write(&mut sink, payload).unwrap();
    }
    (sink.get_ref().len(), builders, sink)
}

#[library_benchmark]
#[bench::messages_100(setup = setup_framing_write_accounted)]
fn framing_write_accounted(
    (mut builders, mut writer): (PrebuiltBuilders, DefaultCursorWriter),
) -> (usize, PrebuiltBuilders, DefaultCursorWriter) {
    for b in &mut builders {
        writer.write_finished(black_box(b)).unwrap();
    }
    (writer.bytes_written() as usize, builders, writer)
}

#[library_benchmark]
#[bench::messages_100(setup = setup_framing_write_accounted)]
fn framing_write_receipt(
    (mut builders, mut writer): (PrebuiltBuilders, DefaultCursorWriter),
) -> (usize, PrebuiltBuilders, DefaultCursorWriter) {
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

#[library_benchmark]
#[bench::messages_100(setup = setup_framing_write_crc32_direct)]
fn framing_write_crc32_direct(
    (mut builders, mut sink): (PrebuiltBuilders, VecCursor),
) -> (usize, PrebuiltBuilders, VecCursor) {
    let framer = ChecksumFramer::new(Crc32::new());
    for b in &mut builders {
        let payload = black_box(b).finished_data();
        framer.frame_and_write(&mut sink, payload).unwrap();
    }
    (sink.get_ref().len(), builders, sink)
}

#[library_benchmark]
#[bench::messages_100(setup = setup_framing_write_crc32_accounted)]
fn framing_write_crc32(
    (mut builders, mut writer): (PrebuiltBuilders, Crc32CursorWriter),
) -> (usize, PrebuiltBuilders, Crc32CursorWriter) {
    for b in &mut builders {
        writer.write_finished(black_box(b)).unwrap();
    }
    (writer.bytes_written() as usize, builders, writer)
}

#[library_benchmark]
#[bench::messages_100(setup = setup_framing_write_crc32_accounted)]
fn framing_write_crc32_receipt(
    (mut builders, mut writer): (PrebuiltBuilders, Crc32CursorWriter),
) -> (usize, PrebuiltBuilders, Crc32CursorWriter) {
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

// --- Framing-only policy isolation (pre-warmed builder + preallocated CountedDurable) ---

fn setup_warmed_default_writer() -> (Vec<TelemetryEvent>, WarmedDefaultWriter) {
    let writer = StreamWriter::with_builder(
        CountedDurable::with_capacity(PREALLOCATED_WIRE_CAPACITY),
        DefaultFramer,
        warmed_internal_builder(),
    );
    (events(), writer)
}

fn setup_warmed_sync_not_due_writer() -> (Vec<TelemetryEvent>, WarmedSyncWriter) {
    let policy = SyncEveryNFrames::new(
        NonZeroU64::new((MESSAGE_COUNT + 1) as u64).unwrap(),
        SyncMode::Data,
    );
    let writer = StreamWriter::with_builder(
        CountedDurable::with_capacity(PREALLOCATED_WIRE_CAPACITY),
        DefaultFramer,
        warmed_internal_builder(),
    )
    .with_sync_policy(policy);
    (events(), writer)
}

fn setup_warmed_sync_once_writer() -> (Vec<TelemetryEvent>, WarmedSyncWriter) {
    let policy = SyncEveryNFrames::new(
        NonZeroU64::new(MESSAGE_COUNT as u64).unwrap(),
        SyncMode::Data,
    );
    let writer = StreamWriter::with_builder(
        CountedDurable::with_capacity(PREALLOCATED_WIRE_CAPACITY),
        DefaultFramer,
        warmed_internal_builder(),
    )
    .with_sync_policy(policy);
    (events(), writer)
}

fn setup_warmed_memory_not_due_writer() -> (Vec<TelemetryEvent>, WarmedMemoryWriter) {
    let writer = StreamWriter::with_builder(
        CountedDurable::with_capacity(PREALLOCATED_WIRE_CAPACITY),
        DefaultFramer,
        warmed_internal_builder(),
    )
    .with_memory_policy(GateOpenNoOp);
    (events(), writer)
}

#[library_benchmark]
#[bench::messages_100(setup = setup_warmed_default_writer)]
fn framing_write_default_warmed(
    (events, mut writer): (Vec<TelemetryEvent>, WarmedDefaultWriter),
) -> (usize, Vec<TelemetryEvent>, WarmedDefaultWriter) {
    for event in &events {
        writer.write(black_box(event)).unwrap();
    }
    (writer.bytes_written() as usize, events, writer)
}

#[library_benchmark]
#[bench::messages_100(setup = setup_warmed_sync_not_due_writer)]
fn framing_write_static_sync_policy_not_due(
    (events, mut writer): (Vec<TelemetryEvent>, WarmedSyncWriter),
) -> (usize, Vec<TelemetryEvent>, WarmedSyncWriter) {
    for event in &events {
        writer.write(black_box(event)).unwrap();
    }
    (writer.bytes_written() as usize, events, writer)
}

#[library_benchmark]
#[bench::messages_100(setup = setup_warmed_sync_once_writer)]
fn framing_write_static_sync_policy_once(
    (events, mut writer): (Vec<TelemetryEvent>, WarmedSyncWriter),
) -> (usize, Vec<TelemetryEvent>, WarmedSyncWriter) {
    for event in &events {
        writer.write(black_box(event)).unwrap();
    }
    (writer.bytes_written() as usize, events, writer)
}

#[library_benchmark]
#[bench::messages_100(setup = setup_warmed_memory_not_due_writer)]
fn framing_write_static_memory_policy_not_due(
    (events, mut writer): (Vec<TelemetryEvent>, WarmedMemoryWriter),
) -> (usize, Vec<TelemetryEvent>, WarmedMemoryWriter) {
    for event in &events {
        writer.write(black_box(event)).unwrap();
    }
    (writer.bytes_written() as usize, events, writer)
}

// --- Framing-only reader position-accounting & SliceReader isolation ---

fn stream_with_warmup_frame<F: Framer>(framer: F) -> Vec<u8> {
    let mut buf = Vec::with_capacity(PREALLOCATED_WIRE_CAPACITY);
    let mut writer = StreamWriter::new(Cursor::new(&mut buf), framer);
    let warmup = TelemetryEvent {
        device_id: 0,
        timestamp: 1672531200,
        value: 0.0,
    };
    writer.write(&warmup).unwrap();
    for event in events() {
        writer.write(&event).unwrap();
    }
    drop(writer);
    buf
}

fn setup_framing_read_direct() -> (VecCursor, Vec<u8>) {
    let mut cursor = Cursor::new(stream_with_warmup_frame(DefaultFramer));
    let mut buffer = Vec::with_capacity(PREWARMED_PAYLOAD_CAPACITY);
    let n = DefaultDeframer::new()
        .read_and_deframe(&mut cursor, &mut buffer)
        .unwrap()
        .expect("warmup frame");
    assert!(n > 0);
    (cursor, buffer)
}

fn setup_framing_read_accounted() -> DefaultCursorReader {
    let cursor = Cursor::new(stream_with_warmup_frame(DefaultFramer));
    let mut reader =
        StreamReader::with_capacity(cursor, DefaultDeframer::new(), PREWARMED_PAYLOAD_CAPACITY);
    assert!(reader.read_message().unwrap().is_some());
    reader
}

fn setup_framing_read_crc32_direct() -> (VecCursor, Vec<u8>) {
    let mut cursor = Cursor::new(stream_with_warmup_frame(ChecksumFramer::new(Crc32::new())));
    let mut buffer = Vec::with_capacity(PREWARMED_PAYLOAD_CAPACITY);
    let n = ChecksumDeframer::new(Crc32::new())
        .read_and_deframe(&mut cursor, &mut buffer)
        .unwrap()
        .expect("warmup frame");
    assert!(n > 0);
    (cursor, buffer)
}

fn setup_framing_read_crc32_accounted() -> Crc32CursorReader {
    let cursor = Cursor::new(stream_with_warmup_frame(ChecksumFramer::new(Crc32::new())));
    let mut reader = StreamReader::with_capacity(
        cursor,
        ChecksumDeframer::new(Crc32::new()),
        PREWARMED_PAYLOAD_CAPACITY,
    );
    assert!(reader.read_message().unwrap().is_some());
    reader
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

#[library_benchmark]
#[bench::messages_100(setup = setup_framing_read_direct)]
fn framing_read_direct(
    (mut cursor, mut buffer): (VecCursor, Vec<u8>),
) -> (usize, VecCursor, Vec<u8>) {
    let total = deframe_warmed_direct(&mut cursor, &mut buffer, &DefaultDeframer::new());
    (total, cursor, buffer)
}

#[library_benchmark]
#[bench::messages_100(setup = setup_framing_read_accounted)]
fn framing_read_accounted(mut reader: DefaultCursorReader) -> (usize, DefaultCursorReader) {
    let total = deframe_warmed_accounted(&mut reader);
    (total, reader)
}

#[library_benchmark]
#[bench::messages_100(setup = setup_framing_read_accounted)]
fn framing_read_receipt(mut reader: DefaultCursorReader) -> (usize, DefaultCursorReader) {
    let total = deframe_warmed_receipt(&mut reader);
    (total, reader)
}

#[library_benchmark]
#[bench::messages_100(setup = setup_framing_read_crc32_direct)]
fn framing_read_crc32_direct(
    (mut cursor, mut buffer): (VecCursor, Vec<u8>),
) -> (usize, VecCursor, Vec<u8>) {
    let total = deframe_warmed_direct(
        &mut cursor,
        &mut buffer,
        &ChecksumDeframer::new(Crc32::new()),
    );
    (total, cursor, buffer)
}

#[library_benchmark]
#[bench::messages_100(setup = setup_framing_read_crc32_accounted)]
fn framing_read_crc32(mut reader: Crc32CursorReader) -> (usize, Crc32CursorReader) {
    let total = deframe_warmed_accounted(&mut reader);
    (total, reader)
}

#[library_benchmark]
#[bench::messages_100(setup = setup_framing_read_crc32_accounted)]
fn framing_read_crc32_receipt(mut reader: Crc32CursorReader) -> (usize, Crc32CursorReader) {
    let total = deframe_warmed_receipt(&mut reader);
    (total, reader)
}

#[library_benchmark]
#[bench::messages_100(setup = default_stream)]
fn framing_read_slice_direct(data: Vec<u8>) -> (usize, Vec<u8>) {
    let total = deframe_all_slice_direct(&data, &DefaultDeframer::new());
    (total, data)
}

#[library_benchmark]
#[bench::messages_100(setup = default_stream)]
fn framing_read_slice_accounted(data: Vec<u8>) -> (usize, Vec<u8>) {
    let total = deframe_all_slice_accounted(&data, DefaultDeframer::new());
    (total, data)
}

#[library_benchmark]
#[bench::messages_100(setup = default_stream)]
fn framing_read_slice_receipt(data: Vec<u8>) -> (usize, Vec<u8>) {
    let total = deframe_all_slice_receipt(&data, DefaultDeframer::new());
    (total, data)
}

#[library_benchmark]
#[bench::messages_100(setup = crc32_stream)]
fn framing_read_crc32_slice_direct(data: Vec<u8>) -> (usize, Vec<u8>) {
    let total = deframe_all_slice_direct(&data, &ChecksumDeframer::new(Crc32::new()));
    (total, data)
}

#[library_benchmark]
#[bench::messages_100(setup = crc32_stream)]
fn framing_read_crc32_slice_accounted(data: Vec<u8>) -> (usize, Vec<u8>) {
    let total = deframe_all_slice_accounted(&data, ChecksumDeframer::new(Crc32::new()));
    (total, data)
}

#[library_benchmark]
#[bench::messages_100(setup = crc32_stream)]
fn framing_read_crc32_slice_receipt(data: Vec<u8>) -> (usize, Vec<u8>) {
    let total = deframe_all_slice_receipt(&data, ChecksumDeframer::new(Crc32::new()));
    (total, data)
}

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
        // A2 writer position-accounting isolation (default + CRC-32)
        write_direct,
        write_accounted,
        write_receipt,
        write_crc32_direct,
        write_crc32,
        write_crc32_receipt,
        // A2 reader position-accounting isolation (default + CRC-32)
        read_direct,
        read_accounted,
        read_receipt,
        read_crc32_direct,
        read_crc32,
        read_crc32_receipt,
        // E5 borrowed-slice reader position-accounting isolation (default + CRC-32)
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
        // Writer position-accounting over prebuilt payloads and preallocated sink
        framing_write_direct,
        framing_write_accounted,
        framing_write_receipt,
        framing_write_crc32_direct,
        framing_write_crc32,
        framing_write_crc32_receipt,
        // Writer policy dispatch over pre-warmed builder and preallocated CountedDurable
        framing_write_default_warmed,
        framing_write_static_sync_policy_not_due,
        framing_write_static_sync_policy_once,
        framing_write_static_memory_policy_not_due,
        // Reader position-accounting over pre-warmed buffer (zero allocation/growth)
        framing_read_direct,
        framing_read_accounted,
        framing_read_receipt,
        framing_read_crc32_direct,
        framing_read_crc32,
        framing_read_crc32_receipt,
        // Borrowed-slice reader over prebuilt wire bytes (zero allocation/deallocation)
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
