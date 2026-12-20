use ssync_format::{LogKey, LogRecord, NodeKind, Op, PutNode, record::FileInfo, seal_record};

fn seal_file(size: u64, chunk_size: u32, ids: usize) -> ssync_format::Result<Vec<u8>> {
    // Only metadata: the largest allocation here is the list of blob ids, not file data.
    let file = FileInfo {
        format_version: 0,
        key_slots: Vec::new(),
        chunk_key_slots: Vec::new(),
        size,
        content_hash: vec![1; 32],
        file_key: vec![2; 32],
        chunk_size,
        chunk_ids: vec![3; 32 * ids],
        thumb: None,
        media: None,
     chunk_lengths: Vec::new() };
    let record = LogRecord {
        device_id: vec![4; 16],
        ops: vec![Op::put(PutNode {
            id: vec![5; 16],
            parent_id: vec![0; 16],
            kind: NodeKind::File as i32,
            name: "video".into(),
            file: Some(file),
            ..Default::default()
        })],
        ..Default::default()
    };
    seal_record(&LogKey::from_bytes(&[6; 32]), &[7; 16], &[8; 16], &record)
}

#[test]
fn writer_file_limit_is_not_the_record_byte_limit() {
    let max = 500 << 30;
    let chunk = 4 << 20;
    assert!(seal_file(max, chunk, 128_000).is_ok());
    assert_eq!(
        seal_file(max + 1, chunk, 128_001),
        Err(ssync_format::Error::FileTooLarge)
    );
}

#[test]
fn writer_checks_size_and_chunk_count_independently() {
    use ssync_format::{Error::FileTooLarge, blob::writer_chunk_count};
    assert_eq!(
        writer_chunk_count((500 << 30) + 1, 8 << 20),
        Err(FileTooLarge)
    );
    assert_eq!(
        writer_chunk_count(128_001 * 65536, 65536),
        Err(FileTooLarge)
    );
    assert_eq!(writer_chunk_count(500 << 30, 4 << 20), Ok(128_000));
    // An inconsistent entry cannot smuggle an oversized list under a small size.
    assert_eq!(seal_file(1, 4 << 20, 128_001), Err(FileTooLarge));
}
