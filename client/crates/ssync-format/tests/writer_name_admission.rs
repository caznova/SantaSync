use ssync_format::{
    Error, LogKey, LogRecord, MemoryStore, NodeKind, NodeStore, Op, PutNode, ROOT_ID, apply_record,
    index::OpOutcome, open_record, seal_record,
};

#[test]
fn sealing_never_publishes_a_name_the_reader_discards_as_non_nfc() {
    let id = [2; 16];
    let record = LogRecord {
        device_id: vec![1; 16],
        device_counter: 1,
        ops: vec![Op::put(PutNode {
            id: id.to_vec(),
            parent_id: ROOT_ID.to_vec(),
            name: "Cafe\u{301}".into(),
            kind: NodeKind::Dir as i32,
            ..Default::default()
        })],
        ..Default::default()
    };
    let key = LogKey::from_bytes(&[3; 32]);
    let (vault, rid) = ([4; 16], [5; 16]);
    // Either normalize for the writer, or return Invalid before it can append.
    let sealed = match seal_record(&key, &vault, &rid, &record) {
        Err(Error::Invalid(_)) => return,
        other => other.unwrap(),
    };
    let opened = open_record(&key, &vault, &rid, &sealed).unwrap();
    let mut store = MemoryStore::new();
    let results = apply_record(&mut store, 1, &opened).unwrap();
    assert!(
        matches!(&results[..], [OpOutcome::Created { .. }]),
        "writer published a directory that did not enter the index: {results:?}"
    );
    assert_eq!(store.get(&id).unwrap().unwrap().name, "Caf\u{e9}");
}

#[test]
fn an_invalid_file_name_refuses_the_whole_batch() {
    let key = LogKey::from_bytes(&[3; 32]);
    let folder = PutNode {
        id: vec![2; 16],
        parent_id: ROOT_ID.to_vec(),
        name: "folder".into(),
        kind: NodeKind::Dir as i32,
        ..Default::default()
    };
    let seal = |name: &str| {
        let file = PutNode {
            id: vec![6; 16],
            parent_id: folder.id.clone(),
            name: name.into(),
            kind: NodeKind::File as i32,
            file: Some(ssync_format::record::FileInfo {
                format_version: 0,
                key_slots: Vec::new(),
                chunk_key_slots: Vec::new(),
                content_hash: vec![7; 32],
                file_key: vec![8; 32],
                chunk_size: ssync_format::blob::WRITER_CHUNK_SIZE,
                size: 0,
                chunk_ids: vec![],
                thumb: None,
                media: None,
             chunk_lengths: Vec::new() }),
            ..Default::default()
        };
        let record = LogRecord {
            device_id: vec![1; 16],
            ops: vec![Op::put(folder.clone()), Op::put(file)],
            ..Default::default()
        };
        seal_record(&key, &[4; 16], &[5; 16], &record)
    };
    let max_name = format!("{}x", "é".repeat(127)); // 255 UTF-8 bytes
    seal(&max_name).unwrap();
    for name in [
        "",
        ".",
        "..",
        "a/b",
        "a\0b",
        "Cafe\u{301}",
        &"é".repeat(128),
    ] {
        assert!(matches!(seal(name), Err(Error::Invalid(_))), "{name:?}");
    }
}
