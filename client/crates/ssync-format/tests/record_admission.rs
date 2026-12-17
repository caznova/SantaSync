//! A record admitted by one public entry point should not disappear at the next.
use ssync_format::{
    LogKey, LogRecord, MemoryStore, NodeKind, Op, PutNode, ROOT_ID, apply_record, open_record,
    seal_record,
};

fn missing_device() -> LogRecord {
    LogRecord {
        device_counter: 1,
        ops: vec![Op::put(PutNode {
            id: vec![1; 16],
            parent_id: ROOT_ID.to_vec(),
            name: "Album".into(),
            kind: NodeKind::Dir as i32,
            ..Default::default()
        })],
        ..Default::default()
    }
}

#[test]
fn admission_boundaries_skip_all_ops_or_apply_the_record() {
    let key = LogKey::from_bytes(&[3; 32]);
    let (vault, id) = ([2; 16], [1; 16]);
    for (device_len, ops, valid) in [
        (15, 1, false),
        (17, 1, false),
        (16, 1001, false),
        (16, 1000, true),
    ] {
        let mut record = missing_device();
        record.device_id.resize(device_len, 42);
        // Distinct missing targets: each could have seq 1 in a prior index.
        for n in 1..ops {
            record.ops.push(Op::remove((n as u128).to_be_bytes(), 1));
        }
        let mut store = MemoryStore::new();
        let outcomes = apply_record(&mut store, 1, &record).unwrap();
        assert_eq!(seal_record(&key, &vault, &id, &record).is_ok(), valid);
        assert_eq!(store.len(), usize::from(valid));
        assert_eq!(outcomes.len(), if valid { ops } else { 0 });
    }
}

#[test]
fn writer_does_not_seal_a_record_that_its_reader_must_skip() {
    let key = LogKey::from_bytes(&[3; 32]);
    let vault = [2; 16];
    let id = [1; 16];
    let r = missing_device();
    if let Ok(frame) = seal_record(&key, &vault, &id, &r) {
        let reader_error = open_record(&key, &vault, &id, &frame).err();
        panic!("writer accepted missing device_id; reader error: {reader_error:?}");
    }
}

#[test]
fn reducer_skips_decoded_record_with_missing_device_before_any_writes() {
    let mut store = MemoryStore::new();
    let _result = apply_record(&mut store, 1, &missing_device());
    assert!(
        store.is_empty(),
        "an op from a whole-record rejection was committed"
    );
}
