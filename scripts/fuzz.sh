#!/usr/bin/env bash
# Time-bounded fuzz of the deframers and manifest parser against arbitrary bytes.
#
# Why: the deframer's parsing of length headers and checksum fields, and the
# binary manifest decoder / strategy verifier / digest writer, are the library's
# untrusted-input attack surface — corrupt or hostile bytes must never panic,
# hang, or size an allocation past configured bounds. The three targets assert
# exact parity (`fuzz/fuzz_targets/`):
# - `deframe_fuzzer`: StreamReader / SliceReader / recover_with / read_frame_at
#   parity for DefaultDeframer (plain and TableRootValidator).
# - `deframe_checksum_fuzzer`: same parity across XxHash64, Crc32, and Crc16,
#   plus byte-identical roundtrip framing.
# - `manifest_fuzzer`: Manifest::decode + CRC-stamped canonical roundtrip,
#   verify_defaults / verify_strategy parity, validate_segment_file_name,
#   SegmentDigest chunking parity, and DigestWriter vectored-write parity.
#
# Manually invoked locally; there is no CI schedule.
# cargo-fuzz requires a nightly toolchain. When rustup with a nightly is
# present, it is used directly (with cargo-fuzz: `cargo install cargo-fuzz`).
# Otherwise — e.g. this Homebrew-rust, no-rustup workstation — the run falls
# back to the official nightly Linux container (same pattern as
# instruction_counts.sh; nightly floats by design here, which is what fuzzing
# wants). Build artifacts go to a named volume; the corpus lives in the
# bind-mounted repo, so coverage still compounds across runs.
#
# Usage: scripts/fuzz.sh [seconds-per-target]      (default 300)
# Corpus is automatically seeded from `tests/corpus/*.hex`, `tests/corpus/**/*.bin`,
# and telemetry/table/manifest seeds via `SEED_FUZZ_CORPUS=1` before fuzzing,
# and accumulates in `fuzz/corpus/` (gitignored) across runs — keep it; coverage
# compounds. Uses `fuzz/dictionary.dict` to steer length prefixes, known
# checksums, FlatBuffers root/vtable patterns, and manifest headers/names.
# A crash drops a reproducer under fuzz/artifacts/<target>/.
set -euo pipefail
cd "$(dirname "$0")/.."

SECONDS_PER_TARGET="${1:-300}"
DICT_PATH="fuzz/dictionary.dict"
SEEDED=0

if command -v cargo >/dev/null 2>&1; then
    SEED_FUZZ_CORPUS=1 cargo test --locked --features all_checksums --test generate_corpus -- seed_fuzz_corpus
    SEEDED=1
fi

if command -v rustup >/dev/null 2>&1 && rustup toolchain list 2>/dev/null | grep -q nightly; then
    cargo +nightly fuzz run deframe_fuzzer -- \
        -dict="$DICT_PATH" -max_total_time="$SECONDS_PER_TARGET" -timeout=10
    cargo +nightly fuzz run deframe_checksum_fuzzer -- \
        -dict="$DICT_PATH" -max_total_time="$SECONDS_PER_TARGET" -timeout=10
    cargo +nightly fuzz run manifest_fuzzer -- \
        -dict="$DICT_PATH" -max_total_time="$SECONDS_PER_TARGET" -timeout=10
else
    echo "no rustup nightly on this machine — running inside the nightly Linux container"
    docker run --rm \
        -v "$PWD":/work \
        -v flatstream-fuzz-root-target:/work/target \
        -v flatstream-fuzz-target:/work/fuzz/target \
        -w /work rustlang/rust:nightly bash -c "
        set -euo pipefail
        if [ $SEEDED -eq 0 ]; then
            SEED_FUZZ_CORPUS=1 cargo test --locked --features all_checksums --test generate_corpus -- seed_fuzz_corpus
        fi
        cargo install -q --locked cargo-fuzz
        cargo fuzz run deframe_fuzzer -- \
            -dict=$DICT_PATH -max_total_time=$SECONDS_PER_TARGET -timeout=10
        cargo fuzz run deframe_checksum_fuzzer -- \
            -dict=$DICT_PATH -max_total_time=$SECONDS_PER_TARGET -timeout=10
        cargo fuzz run manifest_fuzzer -- \
            -dict=$DICT_PATH -max_total_time=$SECONDS_PER_TARGET -timeout=10
    "
fi
