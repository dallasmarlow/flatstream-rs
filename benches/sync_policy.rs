//! Static durability-policy overhead and real checkpoint cadence.

use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use flatbuffers::FlatBufferBuilder;
use flatstream::{
    AdaptiveWatermarkPolicy, DefaultFramer, Durable, Framer, MemoryPolicy, StreamSerialize,
    StreamWriter, SyncEveryInterval, SyncEveryNFrames, SyncInfo, SyncMode, SyncPolicy,
};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::num::NonZeroU64;
use std::time::Duration;

const DISPATCH_RECORDS: usize = 1_000;
const FILE_RECORDS: usize = 100;

struct DurableVec {
    bytes: Vec<u8>,
    syncs: usize,
}

impl DurableVec {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity),
            syncs: 0,
        }
    }
}

impl Write for DurableVec {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        let mut total = 0;
        for buf in bufs {
            self.bytes.extend_from_slice(buf);
            total += buf.len();
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Durable for DurableVec {
    fn sync_data(&mut self) -> io::Result<()> {
        self.syncs += 1;
        Ok(())
    }

    fn sync_all(&mut self) -> io::Result<()> {
        self.syncs += 1;
        Ok(())
    }
}

fn finished_builder() -> FlatBufferBuilder<'static> {
    let mut builder = FlatBufferBuilder::new();
    let payload = builder.create_vector(&[0xA5u8; 64]);
    builder.finish(payload, None);
    builder
}

fn sync_policy_dispatch(c: &mut Criterion) {
    let mut group = c.benchmark_group("Sync Policy Dispatch");
    group.throughput(Throughput::Elements(DISPATCH_RECORDS as u64));
    let mut builder = finished_builder();

    group.bench_function("default_no_sync", |b| {
        b.iter(|| {
            let sink = DurableVec::with_capacity(DISPATCH_RECORDS * 128);
            let mut writer = StreamWriter::new(sink, DefaultFramer);
            for _ in 0..DISPATCH_RECORDS {
                writer.write_finished(&mut builder).unwrap();
            }
            black_box(writer.into_inner().bytes.len());
        });
    });

    group.bench_function("static_policy_not_due", |b| {
        b.iter(|| {
            let sink = DurableVec::with_capacity(DISPATCH_RECORDS * 128);
            let policy = SyncEveryNFrames::new(
                NonZeroU64::new((DISPATCH_RECORDS + 1) as u64).unwrap(),
                SyncMode::Data,
            );
            let mut writer = StreamWriter::new(sink, DefaultFramer).with_sync_policy(policy);
            for _ in 0..DISPATCH_RECORDS {
                writer.write_finished(&mut builder).unwrap();
            }
            let sink = writer.into_inner();
            black_box((sink.bytes.len(), sink.syncs));
        });
    });

    group.bench_function("static_interval_not_due", |b| {
        b.iter(|| {
            let sink = DurableVec::with_capacity(DISPATCH_RECORDS * 128);
            let policy = SyncEveryInterval::new(Duration::from_secs(60), SyncMode::Data);
            let mut writer = StreamWriter::new(sink, DefaultFramer).with_sync_policy(policy);
            for _ in 0..DISPATCH_RECORDS {
                writer.write_finished(&mut builder).unwrap();
            }
            let sink = writer.into_inner();
            black_box((sink.bytes.len(), sink.syncs));
        });
    });

    group.bench_function("static_policy_one_checkpoint", |b| {
        b.iter(|| {
            let sink = DurableVec::with_capacity(DISPATCH_RECORDS * 128);
            let policy = SyncEveryNFrames::new(
                NonZeroU64::new(DISPATCH_RECORDS as u64).unwrap(),
                SyncMode::Data,
            );
            let mut writer = StreamWriter::new(sink, DefaultFramer).with_sync_policy(policy);
            for _ in 0..DISPATCH_RECORDS {
                writer.write_finished(&mut builder).unwrap();
            }
            let sink = writer.into_inner();
            black_box((sink.bytes.len(), sink.syncs));
        });
    });

    group.finish();
}

fn sync_policy_file_cadence(c: &mut Criterion) {
    let mut group = c.benchmark_group("Sync Policy File Cadence");
    group.throughput(Throughput::Elements(FILE_RECORDS as u64));
    let mut builder = finished_builder();

    let cadences = [1u64, 10, FILE_RECORDS as u64];
    for cadence in cadences {
        let mut file = tempfile::tempfile().expect("scratch file");
        group.bench_function(BenchmarkId::new("sync_data_every", cadence), |b| {
            b.iter(|| {
                file.set_len(0).unwrap();
                file.seek(SeekFrom::Start(0)).unwrap();
                let policy =
                    SyncEveryNFrames::new(NonZeroU64::new(cadence).unwrap(), SyncMode::Data);
                let mut writer = StreamWriter::new(BufWriter::new(&mut file), DefaultFramer)
                    .with_sync_policy(policy);
                for _ in 0..FILE_RECORDS {
                    writer.write_finished(&mut builder).unwrap();
                }
                if writer.durable_watermark() != Some(writer.bytes_written()) {
                    writer.sync_data().unwrap();
                }
                black_box(writer.durable_watermark());
            });
        });
    }

    group.finish();
}

const BATCH_TOTAL_RECORDS: usize = 1_024;
const BATCH_SIZES: [usize; 3] = [8, 32, 128];

struct BatchRecord([u8; 64]);

impl StreamSerialize for BatchRecord {
    #[inline]
    fn serialize<A: flatbuffers::Allocator>(
        &self,
        builder: &mut FlatBufferBuilder<A>,
    ) -> flatstream::Result<()> {
        let payload = builder.create_vector(&self.0);
        builder.finish(payload, None);
        Ok(())
    }
}

/// Prototype `write_batch` for Simple Mode: writes each item in `batch` through
/// the real `StreamWriter` framing + `CountingWriter` path, and consults
/// `MemoryPolicy` and `SyncPolicy` once at the end of the batch rather than on
/// every frame.
#[inline]
fn prototype_write_batch_simple<W, F, M, P, T>(
    writer: &mut StreamWriter<W, F>,
    builder: &mut FlatBufferBuilder<'static>,
    memory_policy: &mut M,
    baseline_capacity: usize,
    sync_policy: &mut P,
    batch: &[T],
) -> flatstream::Result<()>
where
    W: Write + Durable,
    F: Framer,
    M: MemoryPolicy,
    P: SyncPolicy,
    T: StreamSerialize,
{
    let batch_start = writer.bytes_written();
    for item in batch {
        builder.reset();
        item.serialize(builder)?;
        writer.write_finished(builder)?;
    }
    let batch_end = writer.bytes_written();
    let last_len = builder.finished_data().len();
    let cap = builder.unfinished_data().len() + last_len;
    if cap > baseline_capacity && memory_policy.should_reset(last_len, cap).is_some() {
        *builder = FlatBufferBuilder::with_capacity(baseline_capacity);
    }
    let info = SyncInfo {
        frame_start: batch_start,
        wire_len: batch_end - batch_start,
        frame_end: batch_end,
    };
    if let Some(mode) = sync_policy.observe(info) {
        match mode {
            SyncMode::Data => {
                writer.sync_data()?;
            }
            SyncMode::All => {
                writer.sync_all()?;
            }
        }
        sync_policy.on_synced(mode, batch_end);
    }
    Ok(())
}

/// Prototype `write_batch_finished` for Expert Mode: writes each prebuilt
/// builder in `batch` through the real `StreamWriter::write_finished` path and
/// consults `SyncPolicy` once at the end of the batch.
#[inline]
fn prototype_write_batch_expert<W, F, P>(
    writer: &mut StreamWriter<W, F>,
    builder: &mut FlatBufferBuilder<'static>,
    sync_policy: &mut P,
    batch_len: usize,
) -> flatstream::Result<()>
where
    W: Write + Durable,
    F: Framer,
    P: SyncPolicy,
{
    let batch_start = writer.bytes_written();
    for _ in 0..batch_len {
        writer.write_finished(builder)?;
    }
    let batch_end = writer.bytes_written();
    let info = SyncInfo {
        frame_start: batch_start,
        wire_len: batch_end - batch_start,
        frame_end: batch_end,
    };
    if let Some(mode) = sync_policy.observe(info) {
        match mode {
            SyncMode::Data => {
                writer.sync_data()?;
            }
            SyncMode::All => {
                writer.sync_all()?;
            }
        }
        sync_policy.on_synced(mode, batch_end);
    }
    Ok(())
}

fn write_batch_adjudication(c: &mut Criterion) {
    let mut group = c.benchmark_group("A9 Write Batch Adjudication");
    group.throughput(Throughput::Elements(BATCH_TOTAL_RECORDS as u64));

    let records: Vec<BatchRecord> = (0..BATCH_TOTAL_RECORDS)
        .map(|i| BatchRecord([i as u8; 64]))
        .collect();
    let mut builder = finished_builder();

    // 1. Per-message baselines (1,024 frames)
    group.bench_function("simple_per_message_policies", |b| {
        b.iter(|| {
            let sink = DurableVec::with_capacity(BATCH_TOTAL_RECORDS * 128);
            let sync_policy = SyncEveryNFrames::new(
                NonZeroU64::new((BATCH_TOTAL_RECORDS + 1) as u64).unwrap(),
                SyncMode::Data,
            );
            let mem_policy = AdaptiveWatermarkPolicy::new(4, 5).with_baseline(16 * 1024);
            let mut writer = StreamWriter::new(sink, DefaultFramer)
                .with_memory_policy(mem_policy)
                .with_sync_policy(sync_policy);
            for rec in &records {
                writer.write(rec).unwrap();
            }
            let sink = writer.into_inner();
            black_box((sink.bytes.len(), sink.syncs));
        });
    });

    group.bench_function("expert_per_message_frame_policy", |b| {
        b.iter(|| {
            let sink = DurableVec::with_capacity(BATCH_TOTAL_RECORDS * 128);
            let sync_policy = SyncEveryNFrames::new(
                NonZeroU64::new((BATCH_TOTAL_RECORDS + 1) as u64).unwrap(),
                SyncMode::Data,
            );
            let mut writer = StreamWriter::new(sink, DefaultFramer).with_sync_policy(sync_policy);
            for _ in 0..BATCH_TOTAL_RECORDS {
                writer.write_finished(&mut builder).unwrap();
            }
            let sink = writer.into_inner();
            black_box((sink.bytes.len(), sink.syncs));
        });
    });

    group.bench_function("expert_per_message_interval_policy", |b| {
        b.iter(|| {
            let sink = DurableVec::with_capacity(BATCH_TOTAL_RECORDS * 128);
            let sync_policy = SyncEveryInterval::new(Duration::from_secs(60), SyncMode::Data);
            let mut writer = StreamWriter::new(sink, DefaultFramer).with_sync_policy(sync_policy);
            for _ in 0..BATCH_TOTAL_RECORDS {
                writer.write_finished(&mut builder).unwrap();
            }
            let sink = writer.into_inner();
            black_box((sink.bytes.len(), sink.syncs));
        });
    });

    // 2. Batch prototypes at B in [8, 32, 128]
    for batch_size in BATCH_SIZES {
        group.bench_function(
            BenchmarkId::new("simple_write_batch_policies", batch_size),
            |b| {
                b.iter(|| {
                    let sink = DurableVec::with_capacity(BATCH_TOTAL_RECORDS * 128);
                    let mut writer = StreamWriter::new(sink, DefaultFramer);
                    let mut bldr = FlatBufferBuilder::new();
                    let mut sync_policy = SyncEveryNFrames::new(
                        NonZeroU64::new((BATCH_TOTAL_RECORDS + 1) as u64).unwrap(),
                        SyncMode::Data,
                    );
                    let mut mem_policy =
                        AdaptiveWatermarkPolicy::new(4, 5).with_baseline(16 * 1024);
                    for chunk in records.chunks(batch_size) {
                        prototype_write_batch_simple(
                            &mut writer,
                            &mut bldr,
                            &mut mem_policy,
                            16 * 1024,
                            &mut sync_policy,
                            chunk,
                        )
                        .unwrap();
                    }
                    let sink = writer.into_inner();
                    black_box((sink.bytes.len(), sink.syncs));
                });
            },
        );

        group.bench_function(
            BenchmarkId::new("expert_write_batch_frame_policy", batch_size),
            |b| {
                b.iter(|| {
                    let sink = DurableVec::with_capacity(BATCH_TOTAL_RECORDS * 128);
                    let mut writer = StreamWriter::new(sink, DefaultFramer);
                    let mut sync_policy = SyncEveryNFrames::new(
                        NonZeroU64::new((BATCH_TOTAL_RECORDS + 1) as u64).unwrap(),
                        SyncMode::Data,
                    );
                    for _ in (0..BATCH_TOTAL_RECORDS).step_by(batch_size) {
                        prototype_write_batch_expert(
                            &mut writer,
                            &mut builder,
                            &mut sync_policy,
                            batch_size,
                        )
                        .unwrap();
                    }
                    let sink = writer.into_inner();
                    black_box((sink.bytes.len(), sink.syncs));
                });
            },
        );

        group.bench_function(
            BenchmarkId::new("expert_write_batch_interval_policy", batch_size),
            |b| {
                b.iter(|| {
                    let sink = DurableVec::with_capacity(BATCH_TOTAL_RECORDS * 128);
                    let mut writer = StreamWriter::new(sink, DefaultFramer);
                    let mut sync_policy =
                        SyncEveryInterval::new(Duration::from_secs(60), SyncMode::Data);
                    for _ in (0..BATCH_TOTAL_RECORDS).step_by(batch_size) {
                        prototype_write_batch_expert(
                            &mut writer,
                            &mut builder,
                            &mut sync_policy,
                            batch_size,
                        )
                        .unwrap();
                    }
                    let sink = writer.into_inner();
                    black_box((sink.bytes.len(), sink.syncs));
                });
            },
        );
    }

    group.finish();
}

criterion_group!(
    benches,
    sync_policy_dispatch,
    sync_policy_file_cadence,
    write_batch_adjudication
);
criterion_main!(benches);
