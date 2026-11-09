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

use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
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

struct MediumMessage<'a>(&'a [u8]);

impl StreamSerialize for MediumMessage<'_> {
    fn serialize<A: flatbuffers::Allocator>(
        &self,
        builder: &mut FlatBufferBuilder<A>,
    ) -> flatstream::Result<()> {
        let vec = builder.create_vector(self.0);
        builder.finish(vec, None);
        Ok(())
    }
}

struct LargeMessage<'a>(&'a [u8]);

impl StreamSerialize for LargeMessage<'_> {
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
    Medium(MediumMessage<'a>),
    Large(LargeMessage<'a>),
}

impl StreamSerialize for MixedMessage<'_> {
    fn serialize<A: flatbuffers::Allocator>(
        &self,
        builder: &mut FlatBufferBuilder<A>,
    ) -> flatstream::Result<()> {
        match self {
            MixedMessage::Small(s) => s.serialize(builder),
            MixedMessage::Medium(m) => m.serialize(builder),
            MixedMessage::Large(l) => l.serialize(builder),
        }
    }
}

impl MixedMessage<'_> {
    fn size_hint(&self) -> usize {
        match self {
            MixedMessage::Small(_) => 64,
            MixedMessage::Medium(m) => m.0.len(),
            MixedMessage::Large(l) => l.0.len(),
        }
    }
}

#[derive(Clone, Copy)]
enum MemoryPressureStrategy {
    SimpleMode,
    AdaptiveWatermark,
    ExpertMultipleBuilders,
}

impl MemoryPressureStrategy {
    fn as_str(self) -> &'static str {
        match self {
            Self::SimpleMode => "simple_mode",
            Self::AdaptiveWatermark => "adaptive_watermark_policy",
            Self::ExpertMultipleBuilders => "expert_multiple_builders",
        }
    }
}

#[derive(Clone, Copy)]
enum LongRunningStrategy {
    SimpleMode,
    ExpertReallocates,
    ExpertTieredBuffers,
}

impl LongRunningStrategy {
    fn as_str(self) -> &'static str {
        match self {
            Self::SimpleMode => "simple_mode_reuses_large_buffer",
            Self::ExpertReallocates => "expert_mode_reallocates_large",
            Self::ExpertTieredBuffers => "expert_mode_adaptive_tiered_buffers",
        }
    }
}

#[derive(Clone, Copy)]
enum SustainedStrategy {
    BloatedBuilder,
    RightSizedBuilder,
}

impl SustainedStrategy {
    fn as_str(self) -> &'static str {
        match self {
            Self::BloatedBuilder => "bloated_builder_after_5mib_burst",
            Self::RightSizedBuilder => "right_sized_builder",
        }
    }
}

// --- Group 1: Memory Pressure (1 x 10 MiB + 1,000 Small Messages in Memory) ---

fn benchmark_memory_pressure(c: &mut Criterion) {
    let mut group = c.benchmark_group("agent_workloads/memory_pressure");
    group.sample_size(20);

    let small_messages: Vec<_> = (0..1000).map(SmallMessage).collect();
    let large_payload = vec![0u8; 10 * 1024 * 1024];
    let large_message = LargeMessage(&large_payload);
    group.throughput(Throughput::Elements((1 + small_messages.len()) as u64));

    let strategies = [
        MemoryPressureStrategy::SimpleMode,
        MemoryPressureStrategy::AdaptiveWatermark,
        MemoryPressureStrategy::ExpertMultipleBuilders,
    ];

    for strategy in strategies {
        group.bench_with_input(
            BenchmarkId::from_parameter(strategy.as_str()),
            &strategy,
            |b, &strat| match strat {
                MemoryPressureStrategy::SimpleMode => {
                    b.iter(|| {
                        let mut buffer = Vec::new();
                        let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
                        writer.write(&large_message).unwrap();
                        for msg in &small_messages {
                            writer.write(msg).unwrap();
                        }
                        black_box(buffer);
                    });
                }
                MemoryPressureStrategy::AdaptiveWatermark => {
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
                }
                MemoryPressureStrategy::ExpertMultipleBuilders => {
                    b.iter(|| {
                        let mut buffer = Vec::new();
                        let mut writer = StreamWriter::new(Cursor::new(&mut buffer), DefaultFramer);
                        let mut small_builder = FlatBufferBuilder::new();
                        {
                            let mut large_builder = FlatBufferBuilder::new();
                            large_builder.reset();
                            large_message.serialize(&mut large_builder).unwrap();
                            writer.write_finished(&mut large_builder).unwrap();
                        }
                        for msg in &small_messages {
                            small_builder.reset();
                            msg.serialize(&mut small_builder).unwrap();
                            writer.write_finished(&mut small_builder).unwrap();
                        }
                        black_box(buffer);
                    });
                }
            },
        );
    }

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
            workload.push(MixedMessage::Medium(MediumMessage(&medium_payload)));
        }
    }
    workload.push(MixedMessage::Large(LargeMessage(&large_payload)));
    group.throughput(Throughput::Elements(workload.len() as u64));

    let strategies = [
        LongRunningStrategy::SimpleMode,
        LongRunningStrategy::ExpertReallocates,
        LongRunningStrategy::ExpertTieredBuffers,
    ];

    for strategy in strategies {
        group.bench_with_input(
            BenchmarkId::from_parameter(strategy.as_str()),
            &strategy,
            |b, &strat| match strat {
                LongRunningStrategy::SimpleMode => {
                    b.iter(|| {
                        let temp_file = NamedTempFile::new().unwrap();
                        let writer = BufWriter::new(temp_file);
                        let mut stream_writer = StreamWriter::new(writer, DefaultFramer);
                        for msg in &workload {
                            stream_writer.write(msg).unwrap();
                        }
                        stream_writer.flush().unwrap();
                        black_box(stream_writer);
                    });
                }
                LongRunningStrategy::ExpertReallocates => {
                    b.iter(|| {
                        let temp_file = NamedTempFile::new().unwrap();
                        let writer = BufWriter::new(temp_file);
                        let mut stream_writer = StreamWriter::new(writer, DefaultFramer);
                        let mut small_builder = FlatBufferBuilder::new();
                        let mut medium_builder = FlatBufferBuilder::new();

                        for msg in &workload {
                            match msg {
                                MixedMessage::Small(s) => {
                                    small_builder.reset();
                                    s.serialize(&mut small_builder).unwrap();
                                    stream_writer.write_finished(&mut small_builder).unwrap();
                                }
                                MixedMessage::Medium(m) => {
                                    medium_builder.reset();
                                    m.serialize(&mut medium_builder).unwrap();
                                    stream_writer.write_finished(&mut medium_builder).unwrap();
                                }
                                MixedMessage::Large(l) => {
                                    let mut large_builder = FlatBufferBuilder::new();
                                    l.serialize(&mut large_builder).unwrap();
                                    stream_writer.write_finished(&mut large_builder).unwrap();
                                }
                            }
                        }
                        stream_writer.flush().unwrap();
                        black_box(stream_writer);
                    });
                }
                LongRunningStrategy::ExpertTieredBuffers => {
                    b.iter(|| {
                        let temp_file = NamedTempFile::new().unwrap();
                        let writer = BufWriter::new(temp_file);
                        let mut stream_writer = StreamWriter::new(writer, DefaultFramer);
                        let mut small_builder = FlatBufferBuilder::with_capacity(1024);
                        let mut medium_builder = FlatBufferBuilder::with_capacity(128 * 1024);

                        for msg in &workload {
                            match msg.size_hint() {
                                s if s <= 1024 => {
                                    small_builder.reset();
                                    msg.serialize(&mut small_builder).unwrap();
                                    stream_writer.write_finished(&mut small_builder).unwrap();
                                }
                                s if s <= 128 * 1024 => {
                                    medium_builder.reset();
                                    msg.serialize(&mut medium_builder).unwrap();
                                    stream_writer.write_finished(&mut medium_builder).unwrap();
                                }
                                _ => {
                                    let mut large_builder = FlatBufferBuilder::new();
                                    msg.serialize(&mut large_builder).unwrap();
                                    stream_writer.write_finished(&mut large_builder).unwrap();
                                }
                            }
                        }
                        stream_writer.flush().unwrap();
                        black_box(stream_writer);
                    });
                }
            },
        );
    }

    group.finish();
}

// --- Group 3: Sustained Performance After Warmup Burst ---

fn benchmark_sustained_performance(c: &mut Criterion) {
    let mut group = c.benchmark_group("agent_workloads/sustained_after_burst");
    group.sample_size(20);

    let small_messages: Vec<_> = (0..1000).map(SmallMessage).collect();
    let large_payload = vec![0u8; 5 * 1024 * 1024];
    let large_message = LargeMessage(&large_payload);
    group.throughput(Throughput::Elements(small_messages.len() as u64));

    let strategies = [
        SustainedStrategy::BloatedBuilder,
        SustainedStrategy::RightSizedBuilder,
    ];

    for strategy in strategies {
        group.bench_with_input(
            BenchmarkId::from_parameter(strategy.as_str()),
            &strategy,
            |b, &strat| match strat {
                SustainedStrategy::BloatedBuilder => {
                    let mut bloated_builder = FlatBufferBuilder::new();
                    large_message.serialize(&mut bloated_builder).unwrap();

                    b.iter(|| {
                        let temp_file = NamedTempFile::new().unwrap();
                        let writer = BufWriter::new(temp_file);
                        let mut stream_writer = StreamWriter::new(writer, DefaultFramer);
                        for msg in &small_messages {
                            bloated_builder.reset();
                            msg.serialize(&mut bloated_builder).unwrap();
                            stream_writer.write_finished(&mut bloated_builder).unwrap();
                        }
                        stream_writer.flush().unwrap();
                        black_box(&stream_writer);
                    });
                }
                SustainedStrategy::RightSizedBuilder => {
                    b.iter(|| {
                        let temp_file = NamedTempFile::new().unwrap();
                        let writer = BufWriter::new(temp_file);
                        let mut stream_writer = StreamWriter::new(writer, DefaultFramer);
                        let mut small_builder = FlatBufferBuilder::new();
                        for msg in &small_messages {
                            small_builder.reset();
                            msg.serialize(&mut small_builder).unwrap();
                            stream_writer.write_finished(&mut small_builder).unwrap();
                        }
                        stream_writer.flush().unwrap();
                        black_box(&stream_writer);
                    });
                }
            },
        );
    }

    group.finish();
}

criterion_group!(
    benches,
    benchmark_memory_pressure,
    benchmark_long_running_agent,
    benchmark_sustained_performance
);
criterion_main!(benches);
