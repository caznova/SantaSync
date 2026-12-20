use ssync_format::{
    Id, LogKey, LogRecord, MemoryStore, NodeKind, Op, PutNode, ROOT_ID, apply_record,
    blob::WRITER_CHUNK_SIZE,
    index::{OpOutcome, conflict_id},
    record::FileInfo,
    seal_record,
};

fn put(id: Id, value: Option<u8>) -> Op {
    let file = value.map(|v| FileInfo {
        format_version: 0,
        key_slots: Vec::new(),
        chunk_key_slots: Vec::new(),
        size: 1,
        content_hash: ssync_format::content_hash(&[v]).into(),
        file_key: vec![v; 32],
        chunk_size: WRITER_CHUNK_SIZE,
        chunk_ids: vec![v; 32],
        thumb: None,
        media: None,
     chunk_lengths: Vec::new() });
    Op::put(PutNode {
        id: id.into(),
        parent_id: ROOT_ID.into(),
        name: "n".into(),
        kind: if file.is_some() {
            NodeKind::File
        } else {
            NodeKind::Dir
        } as i32,
        file,
        ..Default::default()
    })
}

fn record(ops: Vec<Op>, counter: u64) -> LogRecord {
    LogRecord {
        device_id: vec![1; 16],
        device_counter: counter,
        ops,
        ..Default::default()
    }
}

#[test]
fn a_copy_can_supply_a_blocker_missing_from_a_full_predecessor() {
    // At seq 2 the chains of A and B overlap because B is A's first candidate.
    let a = [0xff; 16];
    let chain: Vec<Id> = std::iter::successors(Some(a), |c| Some(conflict_id(c, 2)))
        .take(19)
        .collect();
    let b = chain[1];
    let fillers = (1u128..=984).map(u128::to_be_bytes);
    let prior = record(
        fillers
            .clone()
            .chain(chain[3..18].iter().copied())
            .map(|id| put(id, None))
            .chain([put(a, Some(1))])
            .collect(),
        1,
    );
    let batch = record(
        fillers
            .map(|id| Op::remove(id, 1))
            .chain([
                Op::remove(a, 1),
                put(b, Some(2)),
                put(a, Some(3)),
                put(b, Some(4)),
                Op::remove(chain[18], 2),
                Op::remove(b, 2),
            ])
            .collect(),
        2,
    );

    // No assumed/preloaded store: both records are under the wire limits and every op applies.
    let key = LogKey::from_bytes(&[6; 32]);
    seal_record(&key, &[7; 16], &[8; 16], &prior).unwrap();
    let mut store = MemoryStore::new();
    let first = apply_record(&mut store, 1, &prior).unwrap();
    assert_eq!(first.len(), 1000);
    assert!(first.iter().all(|o| matches!(o, OpOutcome::Created { .. })));
    let second = apply_record(&mut store, 2, &batch).unwrap();
    assert_eq!(second.len(), 990);
    assert!(
        second
            .iter()
            .all(|o| !matches!(o, OpOutcome::Invalid(_) | OpOutcome::RemoveIgnored { .. }))
    );
    assert!(matches!(second[986], OpOutcome::Conflict { copy_id, .. } if copy_id == chain[2]));
    assert!(matches!(second[987], OpOutcome::Conflict { copy_id, .. } if copy_id == chain[18]));
    // A's copy, not an extra slot in seq 1, occupies B's first candidate.
    seal_record(&key, &[7; 16], &[9; 16], &batch).expect("the reducer witnessed every operation");
}
