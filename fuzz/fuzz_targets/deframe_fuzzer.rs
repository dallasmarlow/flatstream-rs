#![no_main]
mod common;

use common::{assert_parity, MAX_FRAME_LEN};
use flatstream::{DefaultDeframer, DeframerExt, TableRootValidator};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let deframer = DefaultDeframer::new().with_max_frame_len(MAX_FRAME_LEN);
    assert_parity(data, deframer);

    let validating = deframer.with_validator(TableRootValidator::new());
    assert_parity(data, validating);
});
