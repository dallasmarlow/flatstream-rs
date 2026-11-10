// Sourced from Cargo.toml so the crate docs cannot drift from the released
// version, as they did through 0.2.8.
#![doc = concat!("# FlatStream (v", env!("CARGO_PKG_VERSION"), ")")]
//!
//! A lightweight, composable, high-performance Rust library for streaming FlatBuffers.
//!
//! ## Overview
//!
//! `flatstream-rs` provides a flexible, trait-based architecture for efficiently streaming
//! FlatBuffers messages with optional data integrity checks. The library separates concerns
//! through composable traits, making it easy to customize framing strategies and serialization
//! behavior.
//!
//! ## Key Features
//!
//! * **Composable Architecture**: Separate traits for serialization, framing, and checksums
//! * **Flexible Framing**: Choose between simple length-prefixed or checksum-protected framing
//! * **Borrowed Payload Access**: Direct `&[u8]` access through `StreamReader` (buffer-reusing over `Read`) and `SliceReader` (zero-copy `&'src [u8]` sub-slicing over borrowed wire slices such as `mmap` or in-memory buffers)
//! * **Memory Efficient**: Reusable buffers and minimal allocations
//! * **Type Safe**: Generic over I/O types and framing strategies
//! * **Journal Recovery**: Strict torn-tail detection with exact truncation offsets
//! * **Durable Manifests**: Crash-safe segment-set manifests pinning framing, checksum, and schema generations for headerless streams
//! * **Durability Policies**: Static group-commit cadence with durable watermarks
//! * **Positioned Reads**: Forward receipts and caller-scratch indexed lookup
//!
//! ## Quick Start
//!
//! ```rust
//! use flatstream::*;
//! use flatbuffers::FlatBufferBuilder;
//! use std::io::Cursor;
//!
//! // Define your serializable type
//! struct MyData {
//!     message: String,
//!     value: i32,
//! }
//!
//! impl StreamSerialize for MyData {
//!     fn serialize<A: flatbuffers::Allocator>(&self, builder: &mut FlatBufferBuilder<A>) -> Result<()> {
//!         let message = builder.create_string(&self.message);
//!         // Build your FlatBuffer here...
//!         builder.finish(message, None);
//!         Ok(())
//!     }
//! }
//!
//! fn main() -> Result<()> {
//!     // Write with default framing. Any `Write` works — swap the Cursor for
//!     // `BufWriter::new(File::create("data.bin")?)` to journal to disk.
//!     let mut storage = Vec::new();
//!     let framer = DefaultFramer;
//!     let mut writer = StreamWriter::new(Cursor::new(&mut storage), framer);
//!
//!     let data = MyData { message: "Hello".to_string(), value: 42 };
//!
//!     // Write the data directly (simple mode)
//!     writer.write(&data)?;
//!     writer.flush()?;
//!
//!     // Read with default deframing using the Processor API
//!     let deframer = DefaultDeframer::new();
//!     let mut reader = StreamReader::new(Cursor::new(&storage), deframer);
//!
//!     // Note: `payload` is valid only until the next successful read.
//!     let mut count = 0;
//!     reader.process_all(|payload| {
//!         assert!(!payload.is_empty());
//!         count += 1;
//!         Ok(())
//!     })?;
//!     assert_eq!(count, 1);
//!
//!     Ok(())
//! }
//! ```
//!
//! ## Architecture
//!
//! The library is built around composable traits:
//!
//! * **`StreamSerialize` / `StreamDeserialize`**: User types implement these to define how they serialize to and deserialize from FlatBuffers payloads
//! * **`Framer`**: Defines how messages are framed in the byte stream (e.g., with/without checksums)
//! * **`Deframer` / `SliceDeframer`**: Define how messages are parsed from `std::io::Read` sources (`StreamReader`) or directly from borrowed `&[u8]` wire slices (`SliceReader`)
//!
//! This separation allows for maximum flexibility and composability.
//!
//! ## Validation (Zero-Copy)
//!
//! Validation is an optional, composable layer that operates directly on the
//! in-place payload slice (`&[u8]`). On successful validation it adds no payload
//! copy or allocation; failures allocate their diagnostic reason.
//!
//! - Writers: `FramerExt::with_validator(..)` validates before bytes are written.
//! - Readers: `DeframerExt::with_validator(..)` validates after deframing (and
//!   after checksum verification if present) but before yielding to user code.
//! - Opt-out: `NoValidator` is a zero-cost path (`#[inline(always)]`) and is
//!   optimized away by the compiler in release builds.
//!
//! ```rust
//! # use flatstream::*;
//! # use std::io::Cursor;
//! // Read with structural validation (type-agnostic)
//! let data: Vec<u8> = vec![]; // framed bytes
//! let deframer = DefaultDeframer::new().with_validator(TableRootValidator::new());
//! let mut reader = StreamReader::new(Cursor::new(data), deframer);
//! reader.process_all(|payload| {
//!     // payload is an in-place &[u8] slice; validation adds no copies, and
//!     // no allocations on the success path (a failure allocates its reason)
//!     Ok(())
//! })?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

// The default build is provably free of `unsafe`: the only unsafe block in the
// crate is the opt-in `unsafe_typed` verification-skipping path (reader.rs).
#![cfg_attr(not(feature = "unsafe_typed"), forbid(unsafe_code))]
#![warn(missing_docs)]

pub mod checksum;
pub mod durability;
pub mod error;
pub mod framing;
pub mod manifest;
pub mod policy;
pub mod reader;
pub mod recover;
pub mod traits;
pub mod validation;
pub mod writer;

// Re-export the main public API for user convenience.
pub use checksum::{Checksum, NoChecksum};
pub use durability::{
    AnySync, Durable, NoSync, SyncEveryBytes, SyncEveryFrame, SyncEveryInterval, SyncEveryNFrames,
    SyncInfo, SyncMode, SyncPolicy, SyncPolicyExt, Syncing,
};
pub use error::{Error, ErrorKind, Result};
pub use framing::{
    BoundedFramer, DefaultDeframer, DefaultFramer, Deframer, DeframerExt, Framer, FramerExt,
    ObserverDeframer, ObserverFramer, RetrySafeDeframer, SliceDeframer, ValidatingDeframer,
    ValidatingFramer, DEFAULT_MAX_FRAME_LEN, MAX_WIRE_FRAME_LEN,
};
pub use manifest::{
    compute_file_digest, compute_slice_digest, sync_dir, validate_segment_file_name,
    ChecksumAlgoId, FramingProfile, HasFramingProfile, Manifest, SegmentEntry, SegmentState,
    SequenceRange, FRAMING_GENERATION_V2, MANIFEST_CRC_DOMAIN, MANIFEST_FILE_NAME,
    MANIFEST_TEMP_FILE_NAME, MANIFEST_VERSION_V1, MAX_MANIFEST_BYTES,
};
pub use policy::{
    AdaptiveWatermarkPolicy, Clock, MemoryPolicy, MonotonicClock, NoMemoryPolicy, NoOpPolicy,
    ReclamationInfo, ReclamationReason, SizeThresholdPolicy,
};
pub use reader::{
    read_frame_at, Messages, ReadFrame, ReaderMemoryPolicy, SliceMessages, SliceReader,
    SliceTypedMessages, StreamReader, TypedMessages,
};
pub use recover::{recover, recover_file, RecoveryEnd, RecoveryReport};
pub use traits::StreamDeserialize;
pub use traits::StreamSerialize;
pub use validation::{
    CompositeValidator, NoValidator, SizeValidator, TableRootValidator, TypedValidator, Validator,
};
pub use writer::{
    BuilderFactory, DefaultBuilderFactory, FrameReceipt, NoPostWriteObserver, OwnedStreamWriter,
    PostWriteEvent, PostWriteObserver, PostWriteOutcome, StreamWriter, WriterMemoryPolicy,
};

#[cfg(feature = "xxhash")]
pub use checksum::XxHash64;
#[cfg(any(feature = "xxhash", feature = "crc32", feature = "crc16"))]
pub use framing::{ChecksumDeframer, ChecksumFramer};

#[cfg(feature = "crc32")]
pub use checksum::Crc32;

#[cfg(feature = "crc16")]
pub use checksum::Crc16;
