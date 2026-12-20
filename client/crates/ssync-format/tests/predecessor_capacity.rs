use ssync_format::{
    Id, LogKey, LogRecord, MemoryStore, NodeKind, Op, PutNode, ROOT_ID, apply_record,
    blob::WRITER_CHUNK_SIZE,
    index::{OpOutcome, conflict_id},
    record::{FileInfo, op},
    seal_record,
};

#[test]
fn a_second_record_cannot_require_1001_nodes_in_the_first() {
    let source = [0xff; 16];
    let put = Op::put(PutNode {
        id: source.into(),
        parent_id: ROOT_ID.into(),
        name: "f".into(),
        kind: NodeKind::File as i32,
        file: Some(FileInfo {
            format_version: 0,
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            chunk_size: WRITER_CHUNK_SIZE,
            size: 1,
            file_key: vec![42; 32],
            content_hash: vec![23; 32],
            chunk_ids: vec![7; 32],
            thumb: None,
            media: None,
         chunk_lengths: Vec::new() }),
        ..Default::default()
    });
    let chain: Vec<Id> = std::iter::successors(Some(source), |id| Some(conflict_id(id, 1)))
        .take(18)
        .collect();
    assert_eq!(
        chain.iter().collect::<std::collections::HashSet<_>>().len(),
        18
    );
    let batch = |count: u128| {
        let mut ops: Vec<_> = (1..=count)
            .map(|n| {
                let id = n.to_be_bytes();
                assert!(!chain.contains(&id));
                Op::remove(id, 1)
            })
            .collect();
        ops.push(put.clone());
        // This matches only at seq 2. To also remove chain[17] there, the put
        // must conflict with the source from seq 1 and skip 16 occupied ids.
        ops.push(Op::remove(source, 2));
        ops.push(Op::remove(chain[17], 2));
        LogRecord {
            device_id: vec![10; 16],
            device_counter: 1,
            ops,
            ..Default::default()
        }
    };
    // Witness the adjacent feasible case with an actual first record, not just
    // the sealer's idea of a valid pre-index. No conflict copies are preloaded.
    let mut prior_ops: Vec<_> = (1..=983u128)
        .map(u128::to_be_bytes)
        .chain(chain[1..17].iter().copied())
        .map(|id| {
            Op::put(PutNode {
                id: id.into(),
                parent_id: ROOT_ID.into(),
                name: "d".into(),
                kind: NodeKind::Dir as i32,
                ..Default::default()
            })
        })
        .collect();
    let mut old = put.clone();
    let Some(op::Kind::Put(p)) = &mut old.kind else {
        unreachable!()
    };
    let f = p.file.as_mut().unwrap();
    f.content_hash = vec![11; 32];
    f.file_key = vec![12; 32];
    f.chunk_ids = vec![13; 32];
    prior_ops.push(old);
    let prior = LogRecord {
        ops: prior_ops,
        device_id: vec![9; 16],
        device_counter: 1,
        ..Default::default()
    };
    let mut store = MemoryStore::new();
    assert_eq!(apply_record(&mut store, 1, &prior).unwrap().len(), 1000);
    assert_eq!(store.len(), 1000);
    let outcomes = apply_record(&mut store, 2, &batch(983)).unwrap();
    assert_eq!(
        outcomes[983],
        OpOutcome::Conflict {
            id: source,
            copy_id: chain[17],
            reparented_to_root: false
        }
    );
    assert!(
        outcomes
            .iter()
            .enumerate()
            .all(|(i, o)| i == 983 || matches!(o, OpOutcome::Removed { .. }))
    );

    let seal =
        |record: LogRecord| seal_record(&LogKey::from_bytes(&[3; 32]), &[4; 16], &[5; 16], &record);
    assert!(seal(batch(983)).is_ok()); // 983 + 1 + 16 = 1000 prior nodes
    assert!(
        seal(batch(984)).is_err(),
        "sealed despite needing 1001 nodes at seq 1"
    );
}
