//! FORMAT 5.1: admission is based on facts visible in the record alone.
use ssync_format::{
    LogKey, LogRecord, MemoryStore, NodeKind, Op, PutNode, ROOT_ID, apply_record,
    blob::WRITER_CHUNK_SIZE, index::OpOutcome, open_record, record::FileInfo, seal_record,
};

fn put(kind: NodeKind) -> Op {
    Op::put(PutNode {
        id: vec![42; 16],
        parent_id: ROOT_ID.to_vec(),
        name: "photo".into(),
        kind: kind as i32,
        file: (kind == NodeKind::File).then(|| FileInfo {
            format_version: 0,
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            size: 1,
            chunk_size: WRITER_CHUNK_SIZE,
            file_key: vec![1; 32],
            content_hash: vec![2; 32],
            chunk_ids: vec![3; 32],
            thumb: None,
            media: None,
         chunk_lengths: Vec::new() }),
        ..Default::default()
    })
}

fn record(ops: Vec<Op>) -> LogRecord {
    LogRecord {
        device_id: vec![7; 16],
        device_counter: 1,
        ops,
        ..Default::default()
    }
}

fn seal_and_apply(ops: Vec<Op>, store: &mut MemoryStore, seq: u64) -> Option<Vec<OpOutcome>> {
    let key = LogKey::from_bytes(&[4; 32]);
    let (vault, rid) = ([5; 16], [6; 16]);
    let sealed = match seal_record(&key, &vault, &rid, &record(ops)) {
        Ok(sealed) => sealed,
        Err(ssync_format::Error::Invalid(_) | ssync_format::Error::InvalidOp(_)) => return None,
        Err(err) => panic!("unexpected seal error: {err}"),
    };
    let opened = open_record(&key, &vault, &rid, &sealed).unwrap();
    Some(apply_record(store, seq, &opened).unwrap())
}

#[test]
fn sealing_refuses_contradictory_kinds_for_one_id() {
    let ops = vec![put(NodeKind::Dir), put(NodeKind::File)];
    let outcomes = seal_and_apply(ops, &mut MemoryStore::new(), 1);
    assert!(outcomes.is_none(), "sealed incompatible puts: {outcomes:?}");
}

#[test]
fn sealing_refuses_remove_that_cannot_match_any_seq() {
    let mut store = MemoryStore::new();
    apply_record(&mut store, 1, &record(vec![put(NodeKind::File)])).unwrap();
    let outcomes = seal_and_apply(vec![Op::remove([42; 16], 0)], &mut store, 2);
    assert!(outcomes.is_none(), "sealed impossible remove: {outcomes:?}");
}
