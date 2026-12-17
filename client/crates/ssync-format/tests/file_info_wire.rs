//! Wire behavior of FileInfo's direct-to-destination bytes merge.
use prost::{Message, bytes::Buf};
use ssync_format::record::FileInfo;

#[test]
fn repeated_key_across_chunks_and_empty_last_value() {
    // Neither field boundaries nor payloads need to line up with a Buf chunk.
    let wire = [0x1a, 1, 7, 0x1a, 3, 1, 2, 3];
    for split in 0..=wire.len() {
        let mut file = FileInfo::decode(wire[..split].chain(&wire[split..])).unwrap();
        assert_eq!(file.file_key, [1, 2, 3]);
        file.merge(&[0x1a, 0][..]).unwrap();
        assert!(file.file_key.is_empty());
    }
}

#[test]
fn rejects_wrong_wire_type_truncated_varint_and_oversized_length() {
    for wire in [
        &[0x18, 32][..],
        &[0x1a, 0x80],
        &[0x1a, 2, 1],
        &[0x1a, 255, 255, 255, 255, 255, 255, 255, 255, 255, 1],
    ] {
        assert!(FileInfo::decode(wire).is_err());
    }
}
