#![no_main]
mod common;

use common::{assert_parity, MAX_FRAME_LEN};
use flatstream::manifest::{compute_slice_digest, MANIFEST_CRC_DOMAIN};
use flatstream::{DefaultDeframer, DeframerExt, TableRootValidator};
use libfuzzer_sys::fuzz_target;

fn manifest_crc32(body: &[u8]) -> u32 {
    let mut buf = Vec::with_capacity(MANIFEST_CRC_DOMAIN.len() + body.len());
    buf.extend_from_slice(MANIFEST_CRC_DOMAIN);
    buf.extend_from_slice(body);
    compute_slice_digest(&buf).crc32()
}

fuzz_target!(|data: &[u8]| {
    let deframer = DefaultDeframer::new().with_max_frame_len(MAX_FRAME_LEN);
    assert_parity(data, deframer);

    let validating = deframer.with_validator(TableRootValidator::new());
    assert_parity(data, validating);

    if let Ok(manifest) = flatstream::Manifest::decode(data) {
        assert!(manifest.validate().is_ok());
        let reencoded = manifest.encode().unwrap();
        let redecoded = flatstream::Manifest::decode(&reencoded).unwrap();
        assert_eq!(manifest, redecoded);
    }

    // Also stamp valid header/body CRCs onto bounded inputs so libFuzzer
    // mutations reach the interior manifest parser and validator.
    if (33..=4096).contains(&data.len()) {
        let mut stamped = data.to_vec();
        let len = stamped.len();
        stamped[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        let hdr_crc = manifest_crc32(&stamped[0..8]);
        stamped[8..12].copy_from_slice(&hdr_crc.to_le_bytes());
        let body_crc = manifest_crc32(&stamped[0..len - 4]);
        stamped[len - 4..len].copy_from_slice(&body_crc.to_le_bytes());
        if let Ok(manifest) = flatstream::Manifest::decode(&stamped) {
            assert!(manifest.validate().is_ok());
            let reencoded = manifest.encode().unwrap();
            assert_eq!(reencoded, stamped);
            let redecoded = flatstream::Manifest::decode(&reencoded).unwrap();
            assert_eq!(manifest, redecoded);
        }
    }
});
