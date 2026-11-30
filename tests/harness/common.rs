// Shared integration-test primitives included via `#[path = "harness/common.rs"] mod common;`.
// Each `tests/*.rs` file compiles as its own crate, so unused items in a given
// binary are expected.
#![allow(dead_code)]

use flatbuffers::FlatBufferBuilder;
use flatstream::{Error, Result, StreamDeserialize};
use std::fs;
use std::path::Path;

/// Zero-copy FlatBuffers string-root marker used across typed-reading and
/// zero-allocation integration suites.
pub struct StrRoot;

impl<'a> StreamDeserialize<'a> for StrRoot {
    type Root = &'a str;

    fn from_payload(payload: &'a [u8]) -> Result<Self::Root> {
        flatbuffers::root::<&'a str>(payload).map_err(Error::from)
    }
}

/// Decodes a hex-encoded golden corpus file (`tests/corpus/*.hex`) into raw wire bytes.
pub fn read_hex_corpus(path: &Path) -> Vec<u8> {
    let display = path.display();
    let text = fs::read_to_string(path).unwrap_or_else(|e| {
        panic!(
            "golden corpus file {display} unreadable ({e}); regenerate with \
             GENERATE_CORPUS=1 cargo test --features all_checksums --test generate_corpus \
             and commit the result"
        )
    });
    let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    assert!(
        digits.len().is_multiple_of(2),
        "golden corpus file {display} is not valid hex (odd digit count)"
    );
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let hi = (pair[0] as char).to_digit(16);
            let lo = (pair[1] as char).to_digit(16);
            match (hi, lo) {
                (Some(hi), Some(lo)) => (hi * 16 + lo) as u8,
                _ => panic!("golden corpus file {display} contains a non-hex digit"),
            }
        })
        .collect()
}

/// Canonical `(label, payload)` golden corpus cases shared between
/// `tests/generate_corpus.rs` and `tests/wire_format_corpus.rs`.
pub fn golden_corpus_payloads() -> Vec<(&'static str, Vec<u8>)> {
    let mut builder = FlatBufferBuilder::with_capacity(1024);
    builder.reset();
    let data = builder.create_vector(&vec![0u8; 1024]);
    builder.finish(data, None);
    vec![
        ("empty", Vec::new()),
        ("small", b"abc".to_vec()),
        ("medium", builder.finished_data().to_vec()),
    ]
}
