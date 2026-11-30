#![no_main]
mod common;

use common::{assert_parity, MAX_FRAME_LEN};
use flatstream::checksum::Checksum;
use flatstream::{
    ChecksumDeframer, ChecksumFramer, Crc16, Crc32, DeframerExt, Framer, SliceReader, StreamReader,
    TableRootValidator, XxHash64,
};
use libfuzzer_sys::fuzz_target;
use std::io::Cursor;

fn exercise_checksum<C: Checksum + Copy>(data: &[u8], checksum: C) {
    // Arbitrary bytes must never panic, any yielded payload must respect the
    // configured allocation bound, and StreamReader and SliceReader must exhibit
    // byte-for-byte parity on frames, receipts, error kinds, bytes_consumed(),
    // and fail-stop poisoning.
    let deframer = ChecksumDeframer::new(checksum).with_max_frame_len(MAX_FRAME_LEN);
    assert_parity(data, deframer);

    let validating = deframer.with_validator(TableRootValidator::new());
    assert_parity(data, validating);

    // Any payload framed with the matching algorithm must read back identically
    // on both StreamReader and SliceReader.
    if data.len() <= MAX_FRAME_LEN {
        let mut framed = Vec::new();
        ChecksumFramer::new(checksum)
            .frame_and_write(&mut framed, data)
            .unwrap();
        let deframer = ChecksumDeframer::new(checksum).with_max_frame_len(MAX_FRAME_LEN);
        let mut s_reader = StreamReader::new(Cursor::new(&framed), deframer);
        let mut b_reader = SliceReader::new(&framed, deframer);

        let sf = s_reader.read_message_with_receipt().unwrap().unwrap();
        let bf = b_reader.read_message_with_receipt().unwrap().unwrap();
        assert_eq!(sf.payload, data);
        assert_eq!(bf.payload, data);
        assert_eq!(sf.receipt, bf.receipt);
        assert!(s_reader.read_message().unwrap().is_none());
        assert!(b_reader.read_message().unwrap().is_none());
    }
}

// Exercise every built-in checksum width and implementation for each input.
fuzz_target!(|data: &[u8]| {
    exercise_checksum(data, XxHash64::new());
    exercise_checksum(data, Crc32::new());
    exercise_checksum(data, Crc16::new());
});
