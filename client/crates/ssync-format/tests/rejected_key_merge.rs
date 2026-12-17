//! Rejecting the first (malformed) field should not consume an existing value.
use prost::Message;
use ssync_format::record::FileInfo;

#[test]
fn malformed_first_field_does_not_discard_existing_key() {
    // A stock bytes field is our reference for this single-field merge, not a
    // claim that prost rolls back earlier successful fields on a later error.
    #[derive(PartialEq, Message)]
    struct Reference {
        #[prost(bytes = "vec", tag = "3")]
        key: Vec<u8>,
    }
    for wire in [&[0x18, 0][..], &[0x1a, 0x80], &[0x1a, 2, 1]] {
        let mut reference = Reference { key: vec![7; 32] };
        let mut actual = FileInfo::decode(reference.encode_to_vec().as_slice()).unwrap();
        assert!(reference.merge(wire).is_err());
        assert!(actual.merge(wire).is_err());
        assert_eq!(reference.key.len(), 32);
        assert_eq!(actual.file_key.len(), reference.key.len(), "wire {wire:x?}");
        assert_eq!(actual.file_key, reference.key);
    }
}
