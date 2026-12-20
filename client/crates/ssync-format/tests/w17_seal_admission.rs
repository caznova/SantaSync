use ssync_format::{
    LogKey, LogRecord, MemoryStore, NodeKind, Op, PutNode, ROOT_ID, apply_record,
    blob::WRITER_CHUNK_SIZE, index::OpOutcome, open_record, record::FileInfo, seal_record,
};

#[test]
fn sealing_refuses_a_file_without_a_complete_key() {
    let op = Op::put(PutNode {
        id: [1; 16].into(),
        parent_id: ROOT_ID.into(),
        name: "picture".into(),
        kind: NodeKind::File as i32,
        file: Some(FileInfo {
            format_version: 0,
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            size: 1,
            content_hash: vec![2; 32],
            file_key: vec![3; 31],
            chunk_size: WRITER_CHUNK_SIZE,
            chunk_ids: vec![4; 32],
            thumb: None,
            media: None,
         chunk_lengths: Vec::new() }),
        ..Default::default()
    });
    let record = LogRecord {
        device_id: [5; 16].into(),
        device_counter: 1,
        ops: vec![op],
        ..Default::default()
    };
    let (log_key, vault, id) = (LogKey::from_bytes(&[6; 32]), [7; 16], [8; 16]);
    if let Ok(frame) = seal_record(&log_key, &vault, &id, &record) {
        let opened = open_record(&log_key, &vault, &id, &frame).unwrap();
        let mut store = MemoryStore::new();
        let outcomes: Vec<OpOutcome> = apply_record(&mut store, 1, &opened).unwrap();
        panic!(
            "sealed an incomplete key; reducer: {outcomes:?}; nodes: {}",
            store.len()
        );
    }
}
