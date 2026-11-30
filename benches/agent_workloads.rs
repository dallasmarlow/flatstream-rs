// benches/agent_workloads.rs
// Consolidated agent-like mixed-size workload benchmarks (A6).
//
// Folds the three former standalone agent benchmarks into a single
// parameterized target so the full suite stays concise:
// 1. `agent_workloads/memory_pressure` (formerly `memory_pressure_benchmark.rs`):
//    1 x 10 MiB burst followed by 1,000 small messages into an in-memory Cursor.
// 2. `agent_workloads/long_running_agent` (formerly `long_running_agent_benchmark.rs`):
//    1,000 small messages, 10 x 64 KiB medium bursts, and 1 x 5 MiB state dump
//    through `BufWriter<NamedTempFile>`.
// 3. `agent_workloads/sustained_after_burst` (formerly `sustained_performance_benchmark.rs`):
//    1,000 small messages written after a 5 MiB warmup burst, comparing a
//    retained high-water builder against a right-sized builder.

use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use flatbuffers::FlatBufferBuilder;
use flatstream::{
    self as flatstream, AdaptiveWatermarkPolicy, DefaultFramer, StreamSerialize, StreamWriter,
};
use std::io::{BufWriter, Cursor};
use tempfile::NamedTempFile;

// --- Shared Message Types ---

struct SmallMessage(u32);

impl StreamSerialize for SmallMessage {
    fn serialize<A: flatbuffers::Allocator>(
        &self,
        builder: &mut FlatBufferBuilder<A>,
    ) -> flatstream::Result<()> {
        let s = builder.create_string(&self.0.to_string());
        builder.finish(s, None);
        Ok(())
    }
}

struct BytesMessage<'a>(&'a [u8]);

impl StreamSerialize for BytesMessage<'_> {
    fn serialize<A: flatbuffers::Allocator>(
        &self,
        builder: &mut FlatBufferBuilder<A>,
    ) -> flatstream::Result<()> {
        let vec = builder.create_vector(self.0);
        builder.finish(vec, None);
        Ok(())
    }
}

enum MixedMessage<'a> {
    Small(SmallMessage),
    Medium(BytesMessage<'a>),
    Large(BytesMessage<'a>),
}

impl StreamSerialize for MixedMessage<'_> {
    fn serialize<A: flatbuffers::Allocator>(
        &self,
        builder: &mut FlatBufferBuilder<A>,
    ) -> flatstream::Result<()> {
        match self {
            Self::Small(s) => s.serialize(builder),
            Self::Medium(m) | Self::Large(m) => m.serialize(builder),
        }
    }
}

impl MixedMessage<'_> {
    fn size_hint(&self) -> usize {
        match self {
            Self::Small(_) => 64,
            Self::Medium(m) | Self::Large(m) => m.0.len(),
        }
    }
}

#[inline]
fn encode_and_write<W: std::io::Write, T: StreamSerialize>(
    writer: &mut StreamWriter<W, DefaultFramer>,
    builder: &mut FlatBufferBuilder<'_>,
    msg: &T,
) {
    builder.reset();
    msg.serialize(builder).unwrap();
    writer.write_finished(builder).unwrap();
}

#[inline]
fn temp_file_writer() -> StreamWriter<'static, BufWriter<NamedTempFile>, DefaultFramer> {
    let temp_file = NamedTempFile::new().unwrap();
    StreamWriter::new(BufWriter::new(temp_file), DefaultFramer)
}

// --- Group 1: Memory Pressure (1 x 10 MiB + 1,000 Small Messages in Memory) ---

fn benchmark_memory_pressure(c: &mut Criterion) {
    let mut group = c.benchmark_group("agent_workloads/memory_pressure");
    group.sample_size(20);

    let small_messages: Vec<_> = (0..1000).map(SmallMessage).collect();
    let large_payload = vec![0u8; 10 * 1024 * 1024];
    let large_message = BytesMessage(&large_payload);
    group.throughput(Throughput::Elements((1 + small_messages.len()) as u64));

    group.bench_function("simple_mode", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
            writer.write(&large_message).unwrap();
            for msg in &small_messages {
                writer.write(msg).unwrap();
            }
            black_box(buffer);
        });
    });

    group.bench_function("adaptive_watermark_policy", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let policy = AdaptiveWatermarkPolicy::new(4, 5).with_baseline(16 * 1024);
            let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer)
                .with_memory_policy(policy);
            writer.write(&large_message).unwrap();
            for msg in &small_messages {
                writer.write(msg).unwrap();
            }
            black_box(buffer);
        });
    });

    group.bench_function("expert_multiple_builders", |b| {
        b.iter(|| {
            let mut buffer = Vec::new();
            let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
            let mut small_builder = FlatBufferBuilder::new();
            {
                let mut large_builder = FlatBufferBuilder::new();
                encode_and_write(&mut writer, &mut large_builder, &large_message);
            }
            for msg in &small_messages {
                encode_and_write(&mut writer, &mut small_builder, msg);
            }
            black_box(buffer);
        });
    });

    group.finish();
}

// --- Group 2: Long-Running Agent (Mixed Small / Medium / Large to File) ---

fn benchmark_long_running_agent(c: &mut Criterion) {
    let mut group = c.benchmark_group("agent_workloads/long_running_agent");
    group.sample_size(10);

    let medium_payload = vec![0u8; 64 * 1024];
    let large_payload = vec![0u8; 5 * 1024 * 1024];

    let mut workload = Vec::new();
    for i in 0..1000 {
        workload.push(MixedMessage::Small(SmallMessage(i)));
        if i % 100 == 0 {
            workload.push(MixedMessage::Medium(BytesMessage(&medium_payload)));
        }
    }
    workload.push(MixedMessage::Large(BytesMessage(&large_payload)));
    group.throughput(Throughput::Elements(workload.len() as u64));

    group.bench_function("simple_mode_reuses_large_buffer", |b| {
        b.iter(|| {
            let mut stream_writer = temp_file_writer();
            for msg in &workload {
                stream_writer.write(msg).unwrap();
            }
            stream_writer.flush().unwrap();
            black_box(stream_writer);
        });
    });

    group.bench_function("expert_mode_reallocates_large", |b| {
        b.iter(|| {
            let mut stream_writer = temp_file_writer();
            let mut small_builder = FlatBufferBuilder::new();
            let mut medium_builder = FlatBufferBuilder::new();

            for msg in &workload {
                match msg {
                    MixedMessage::Small(s) => {
                        encode_and_write(&mut stream_writer, &mut small_builder, s);
                    }
                    MixedMessage::Medium(m) => {
                        encode_and_write(&mut stream_writer, &mut medium_builder, m);
                    }
                    MixedMessage::Large(l) => {
                        let mut large_builder = FlatBufferBuilder::new();
                        encode_and_write(&mut stream_writer, &mut large_builder, l);
                    }
                }
            }
            stream_writer.flush().unwrap();
            black_box(stream_writer);
        });
    });

    group.bench_function("expert_mode_adaptive_tiered_buffers", |b| {
        b.iter(|| {
            let mut stream_writer = temp_file_writer();
            let mut small_builder = FlatBufferBuilder::with_capacity(1024);
            let mut medium_builder = FlatBufferBuilder::with_capacity(128 * 1024);

            for msg in &workload {
                match msg.size_hint() {
                    s if s <= 1024 => {
                        encode_and_write(&mut stream_writer, &mut small_builder, msg);
                    }
                    s if s <= 128 * 1024 => {
                        encode_and_write(&mut stream_writer, &mut medium_builder, msg);
                    }
                    _ => {
                        let mut large_builder = FlatBufferBuilder::new();
                        encode_and_write(&mut stream_writer, &mut large_builder, msg);
                    }
                }
            }
            stream_writer.flush().unwrap();
            black_box(stream_writer);
        });
    });

    group.finish();
}

// --- Group 3: Sustained Performance After Warmup Burst ---

fn benchmark_sustained_performance(c: &mut Criterion) {
    let mut group = c.benchmark_group("agent_workloads/sustained_after_burst");
    group.sample_size(20);

    let small_messages: Vec<_> = (0..1000).map(SmallMessage).collect();
    let large_payload = vec![0u8; 5 * 1024 * 1024];
    let large_message = BytesMessage(&large_payload);
    group.throughput(Throughput::Elements(small_messages.len() as u64));

    let mut bloated_builder = FlatBufferBuilder::new();
    large_message.serialize(&mut bloated_builder).unwrap();

    group.bench_function("bloated_builder_after_5mib_burst", |b| {
        b.iter(|| {
            let mut stream_writer = temp_file_writer();
            for msg in &small_messages {
                encode_and_write(&mut stream_writer, &mut bloated_builder, msg);
            }
            stream_writer.flush().unwrap();
            black_box(&stream_writer);
        });
    });

    group.bench_function("right_sized_builder", |b| {
        b.iter(|| {
            let mut stream_writer = temp_file_writer();
            let mut small_builder = FlatBufferBuilder::new();
            for msg in &small_messages {
                encode_and_write(&mut stream_writer, &mut small_builder, msg);
            }
            stream_writer.flush().unwrap();
            black_box(&stream_writer);
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    benchmark_memory_pressure,
    benchmark_long_running_agent,
    benchmark_sustained_performance
);
criterion_main!(benches);
