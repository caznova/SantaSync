use ssync_format::{
    LogKey, LogRecord, MemoryStore, NodeKind, Op, PutNode, ROOT_ID, apply_record,
    blob::WRITER_CHUNK_SIZE,
    index::{InvalidOp, OpOutcome},
    open_record,
    record::FileInfo,
    seal_record,
};

fn manifest(size: u64, chunks: usize) -> LogRecord {
    LogRecord {
        device_id: vec![1; 16],
        device_counter: 1,
        ops: vec![Op::put(PutNode {
            id: vec![2; 16],
            parent_id: ROOT_ID.to_vec(),
            name: "video".into(),
            kind: NodeKind::File as i32,
            file: Some(FileInfo {
                format_version: 0,
                key_slots: Vec::new(),
                chunk_key_slots: Vec::new(),
                size,
                chunk_size: WRITER_CHUNK_SIZE,
                chunk_ids: vec![3; 32 * chunks],
                content_hash: vec![4; 32],
                file_key: vec![5; 32],
                thumb: None,
                media: None,
             chunk_lengths: Vec::new() }),
            ..Default::default()
        })],
        ..Default::default()
    }
}

#[test]
fn last_allowed_manifest_opens_reduces_and_addresses_the_final_byte() {
    use ssync_format::{FileKey, NodeStore, blob_id, open_chunk, seal_chunk, verify_blob_id};

    let count = 128_000;
    let index = count as u64 - 1;
    let cs = WRITER_CHUNK_SIZE;
    for tail in [1, cs] {
        // Materialize the manifest and the last chunk, never the preceding file data.
        let size = index * u64::from(cs) + u64::from(tail);
        let plain = vec![0xab; tail as usize];
        let stored = seal_chunk(&FileKey::from_bytes(&[5; 32]), index, size, cs, &plain).unwrap();
        let mut record = manifest(size, count);
        let Some(ssync_format::record::op::Kind::Put(put)) = &mut record.ops[0].kind else {
            panic!("expected a file put");
        };
        put.file.as_mut().unwrap().chunk_ids[(count - 1) * 32..].copy_from_slice(&blob_id(&stored));
        let key = LogKey::from_bytes(&[6; 32]);
        let (vault, rid) = ([7; 16], [8; 16]);
        let frame = seal_record(&key, &vault, &rid, &record).unwrap();
        let decoded = open_record(&key, &vault, &rid, &frame).unwrap();
        let mut store = MemoryStore::new();
        assert!(matches!(
            apply_record(&mut store, 1, &decoded).unwrap().as_slice(),
            [OpOutcome::Created { .. }]
        ));
        let file = store.get(&[2; 16]).unwrap().unwrap().file.unwrap();
        assert_eq!(file.chunk_id_count(), count);
        assert_eq!(file.chunk_id(index + 1), None);
        verify_blob_id(&stored, &file.chunk_id(index).unwrap()).unwrap();
        let last = open_chunk(
            &file.file_key().unwrap(),
            index,
            file.size,
            file.chunk_size,
            &stored,
        )
        .unwrap();
        assert_eq!(last.len(), plain.len());
        assert!(last == plain);
    }
}

#[test]
fn seal_refuses_extra_ids_and_trailing_id_bytes() {
    let key = LogKey::from_bytes(&[6; 32]);
    for (size, id_bytes) in [(0, 32), (1, 33)] {
        let mut record = manifest(size, 0);
        let Some(ssync_format::record::op::Kind::Put(put)) = &mut record.ops[0].kind else {
            panic!("expected a file put");
        };
        put.file.as_mut().unwrap().chunk_ids = vec![3; id_bytes];
        assert!(matches!(
            seal_record(&key, &[7; 16], &[8; 16], &record),
            Err(ssync_format::Error::Invalid(_))
        ));
    }
}

#[test]
fn seal_refuses_manifest_missing_the_last_chunk_id() {
    // A producer accounted for the last byte in the size but omitted its ID.
    let record = manifest(u64::from(WRITER_CHUNK_SIZE) + 1, 1);
    let key = LogKey::from_bytes(&[6; 32]);
    let (vault, rid) = ([7; 16], [8; 16]);
    let frame = match seal_record(&key, &vault, &rid, &record) {
        Err(ssync_format::Error::Invalid(_)) => return,
        Err(other) => panic!("expected a bad manifest, not {other:?}"),
        Ok(frame) => frame,
    };
    let decoded = open_record(&key, &vault, &rid, &frame).unwrap();
    let mut store = MemoryStore::new();
    let outcomes = apply_record(&mut store, 1, &decoded).unwrap();
    assert_eq!(outcomes, [OpOutcome::Invalid(InvalidOp::ChunkIdsLength)]);
    assert!(store.is_empty());
    panic!("writer sealed a manifest the reducer must skip: {outcomes:?}");
}
