#!/usr/bin/env bash
# Miri (nightly) over the library's in-src unit tests and targeted
# integration suites: undefined-behavior detection at the zero-copy buffer and
# slice boundaries — the reader/writer pointer, borrowing, slice-deframing
# range/offset arithmetic, and opt-in `unsafe_typed` unchecked root access that
# ordinary tests execute but cannot prove sound.
#
# Scope remains deliberately targeted: `--lib`, `--test io_fault_injection`,
# `--test position_accounting_faults`, `--test positioned_reads`,
# `--test robustness_tests`, and `--test stream_deserialize_integration_tests`
# with `--features all_checksums,unsafe_typed`. The retained `BufReader<File>`
# case in `positioned_reads` is ignored under Miri because isolation forbids
# tempfile-backed filesystem access; gate.sh executes it natively. All in-memory
# caller-scratch borrowing, slice-reader range arithmetic, truncation sweeps,
# receipt-bound, one-byte-read, partial-frame retry, writer/reader fault
# injection, vectored/short-write and durability-failure paths, position
# accounting under torn tails/device errors/memory policies, and `unsafe_typed`
# cases run under Miri.
#
# Manually invoked locally; there is no CI schedule. Miri requires a nightly
# toolchain. When rustup with a nightly is present, it is used directly.
# Otherwise — e.g. this Homebrew-rust, no-rustup workstation — the run falls
# back to the official nightly Linux container (same pattern as fuzz.sh and
# instruction_counts.sh). Build artifacts go to a named volume so repeat runs
# are incremental.
set -euo pipefail
cd "$(dirname "$0")/.."

MIRI_TARGETS=(
    --lib
    --test io_fault_injection
    --test position_accounting_faults
    --test positioned_reads
    --test robustness_tests
    --test stream_deserialize_integration_tests
)

if command -v rustup >/dev/null 2>&1 && rustup toolchain list 2>/dev/null | grep -q nightly; then
    rustup component add miri --toolchain nightly >/dev/null
    cargo +nightly miri test --locked "${MIRI_TARGETS[@]}" --features all_checksums,unsafe_typed
else
    echo "no rustup nightly on this machine — running inside the nightly Linux container"
    docker run --rm \
        -v "$PWD":/work -v flatstream-miri-target:/work/target \
        -w /work rustlang/rust:nightly bash -c "
        set -euo pipefail
        rustup component add miri >/dev/null
        cargo miri test --locked ${MIRI_TARGETS[*]} --features all_checksums,unsafe_typed
    "
fi
