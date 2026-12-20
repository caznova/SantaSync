//! Record-local reducer constraints; sealing knows neither the store nor the append seq.
use ssync_format::{
    Error, Id, LogKey, LogRecord, NodeKind, Op, PutNode, ROOT_ID,
    blob::WRITER_CHUNK_SIZE,
    index::{InvalidOp, conflict_id},
    record::FileInfo,
    seal_record,
};

#[path = "support/peer_record.rs"]
mod peer_record;

#[test]
fn peer_contradictions_skip_only_the_dropped_ops() {
    use ssync_format::{MemoryStore, apply_record, index::OpOutcome, open_record};
    let (x, y) = ([1; 16], [2; 16]);
    let rec = LogRecord {
        device_id: vec![6; 16],
        ops: vec![dir(x), file(x, 0, 0), Op::remove(x, 0), dir(y)],
        ..Default::default()
    };
    let key = LogKey::from_bytes(&[3; 32]);
    let (vault, rid) = ([4; 16], [5; 16]);
    let frame = peer_record::frame(&key, &vault, &rid, &rec);
    let peer = open_record(&key, &vault, &rid, &frame).unwrap();
    assert!(matches!(
        apply_record(&mut MemoryStore::new(), 1, &peer)
            .unwrap()
            .as_slice(),
        [
            OpOutcome::Created { .. },
            OpOutcome::Invalid(InvalidOp::KindChange),
            OpOutcome::RemoveIgnored { .. },
            OpOutcome::Created { .. }
        ]
    ));
}

fn dir(id: Id) -> Op {
    Op::put(PutNode {
        id: id.into(),
        parent_id: ROOT_ID.into(),
        name: "d".into(),
        kind: NodeKind::Dir as i32,
        ..Default::default()
    })
}

fn file(id: Id, hash: u8, base_seq: u64) -> Op {
    Op::put(PutNode {
        id: id.into(),
        parent_id: ROOT_ID.into(),
        name: "f".into(),
        kind: NodeKind::File as i32,
        base_seq,
        file: Some(FileInfo {
            format_version: 0,
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            size: 0,
            content_hash: vec![hash; 32],
            file_key: vec![3; 32],
            chunk_size: WRITER_CHUNK_SIZE,
            chunk_ids: vec![],
            thumb: None,
            media: None,
         chunk_lengths: Vec::new() }),
        ..Default::default()
    })
}

fn seal(ops: Vec<Op>) -> ssync_format::Result<Vec<u8>> {
    seal_record(
        &LogKey::from_bytes(&[3; 32]),
        &[4; 16],
        &[5; 16],
        &LogRecord {
            device_id: vec![6; 16],
            ops,
            ..Default::default()
        },
    )
}

#[test]
fn repeated_file_changes_cannot_exhaust_the_conflict_slots() {
    let x = [1; 16];
    let changes = |last, base| (0..=last).map(|hash| file(x, hash, base)).collect();
    seal(changes(17, 0)).unwrap();
    assert_eq!(
        seal(changes(18, 0)).unwrap_err(),
        Error::InvalidOp(InvalidOp::ConflictIdTaken)
    );
    // 19 different versions need no copies at all when the record lands at seq 9.
    seal(changes(18, 9)).unwrap();
    seal(vec![file(x, 0, 0); 100]).unwrap(); // same content
}

#[test]
fn a_known_append_seq_uses_the_actual_conflict_id_chain() {
    let x = [1; 16];
    let seq = 7;
    let ops = |n, dirs_first| {
        let mut id = x;
        let dirs = (0..n)
            .map(|_| {
                id = conflict_id(&id, seq);
                dir(id)
            })
            .collect::<Vec<_>>();
        let puts = [file(x, 0, 0), file(x, 1, 0)];
        let mut ops = vec![dir([9; 16]), Op::remove([9; 16], seq)];
        if dirs_first {
            ops.extend(dirs);
            ops.extend(puts);
        } else {
            ops.extend(puts);
            ops.extend(dirs);
        }
        ops
    };
    for dirs_first in [true, false] {
        seal(ops(16, dirs_first)).unwrap(); // the 17th slot can hold the file
        assert!(seal(ops(17, dirs_first)).is_err());
    }
}

#[test]
fn only_file_copies_can_supply_untouched_targets_at_the_append_seq() {
    let (x, y) = ([1; 16], [2; 16]);
    let guard = [9; 16];
    let ops = |target, base| {
        vec![
            dir(guard),
            Op::remove(guard, 2),
            file(x, 7, base),
            Op::remove(target, 2),
        ]
    };
    let copy = conflict_id(&x, 1);
    seal(ops(copy, 0)).unwrap(); // stale against an existing file from seq 1
    assert!(seal(ops(copy, 1)).is_err()); // always replaces; no conflict
    assert!(seal(ops(y, 0)).is_err()); // not on the chain
    let mut impossible_kind = ops(copy, 0);
    impossible_kind.push(dir(copy));
    assert!(seal(impossible_kind).is_err());
}

#[test]
fn an_unspecified_historical_seq_is_not_evidence_of_an_arbitrary_copy_id() {
    let (x, target, seq) = ([1; 16], [2; 16], 1_001);
    for old in 1..seq {
        let mut c = x;
        for _ in 0..17 {
            c = conflict_id(&c, old);
            assert_ne!(c, target);
        }
    }
    let ops = |target| {
        vec![
            dir([9; 16]),
            Op::remove([9; 16], seq),
            file(x, 7, 0),
            Op::remove(target, seq),
        ]
    };
    seal(ops(conflict_id(&x, 731))).unwrap();
    assert!(seal(ops(target)).is_err()); // no prior seq can yield this ID
}

#[test]
fn a_hidden_historical_version_is_not_a_license_to_emit_unverified_ops() {
    let (x, old) = ([1; 16], u64::MAX / 2);
    let ops = |target| {
        vec![
            dir([9; 16]),
            Op::remove([9; 16], u64::MAX),
            Op::remove([8; 16], old),
            file(x, 7, 0),
            Op::remove(target, u64::MAX),
        ]
    };
    // A witnessed prior seq can be used immediately, however large.
    seal(ops(conflict_id(&x, old))).unwrap();
    assert!(seal(ops([2; 16])).is_err());
}

#[test]
fn an_unsearched_history_is_not_reported_as_a_contradiction() {
    let x = [1; 16];
    let batch = |seq, target| {
        vec![
            dir([9; 16]),
            Op::remove([9; 16], seq),
            file(x, 7, 0),
            Op::remove(target, seq),
        ]
    };
    // The source could have been written at `old` with different content.
    // No hint identifies that version, and exhaustive enumeration cannot reach it.
    let old = u64::MAX / 2;
    let err = seal(batch(u64::MAX, conflict_id(&x, old))).unwrap_err();
    assert!(err.to_string().contains("search limit"), "{err}");
    // With only one possible old seq, a target off the chain is provably impossible.
    assert_eq!(
        seal(batch(2, [2; 16])).unwrap_err(),
        Error::InvalidOp(InvalidOp::RemoveBaseSeq)
    );
}

#[test]
fn visible_copy_sources_are_checked_before_searching_a_hidden_history() {
    let x = [1; 16];
    seal(vec![
        dir([9; 16]),
        Op::remove([9; 16], u64::MAX),
        file(x, 0, 0),
        file([2; 16], 7, 0),
        Op::remove(conflict_id(&x, 1), u64::MAX),
    ])
    .unwrap();
}

#[test]
fn one_possible_copy_cannot_supply_two_remove_targets() {
    let x = [1; 16];
    let guard = [9; 16];
    let first = conflict_id(&x, 1);
    let second = conflict_id(&first, 1);
    for target in [first, second] {
        seal(vec![
            dir(guard),
            Op::remove(guard, 2),
            file(x, 7, 0),
            Op::remove(target, 2),
        ])
        .unwrap();
    }
    assert!(
        seal(vec![
            dir(guard),
            Op::remove(guard, 2),
            file(x, 7, 0),
            Op::remove(first, 2),
            Op::remove(second, 2)
        ])
        .is_err()
    );
}

#[test]
fn forced_conflict_copies_are_versions_too() {
    let (x, seq) = ([1; 16], 2);
    let first = conflict_id(&x, seq);
    let mut end = first;
    for _ in 0..17 {
        end = conflict_id(&end, seq);
    }
    let ops = |last_hash| {
        let mut ops = vec![dir([9; 16]), Op::remove([9; 16], seq), dir(end)];
        ops.extend((0..=17).map(|hash| file(x, hash, 0)));
        ops.push(file(first, last_hash, 0));
        ops
    };
    seal(ops(0)).unwrap(); // same content as the first preserved version
    assert!(seal(ops(99)).is_err()); // all 17 of the copy's own slots are taken
}

#[test]
fn even_the_last_two_possible_append_seqs_can_both_run_out_of_slots() {
    let x = [1; 16];
    let record = |last_count| {
        let mut ops = vec![Op::remove([8; 16], u64::MAX - 2)];
        for (seq, count) in [(u64::MAX - 1, 17), (u64::MAX, last_count)] {
            let mut c = x;
            for _ in 0..count {
                c = conflict_id(&c, seq);
                ops.push(dir(c));
            }
        }
        ops.extend([file(x, 0, 0), file(x, 1, 0)]);
        ops
    };
    seal(record(16)).unwrap();
    assert!(seal(record(17)).is_err());
}

#[test]
fn try_both_possible_append_seqs_before_searching_hidden_history() {
    let x = [1; 16];
    // Only MAX-1 and MAX can follow this remove. At MAX all candidates
    // are dirs, regardless of history; at MAX-1 neither put needs a prior file.
    let mut ops = vec![Op::remove([8; 16], u64::MAX - 2)];
    let mut c = x;
    for _ in 0..17 {
        c = conflict_id(&c, u64::MAX);
        ops.push(dir(c));
    }
    ops.extend([file(x, 0, 0), file(x, 1, 0)]);
    seal(ops).unwrap();
}

#[test]
fn implicit_removes_require_the_copies_in_allocation_order() {
    let (x, seq) = ([1; 16], 2);
    let a = conflict_id(&x, seq);
    let b = conflict_id(&a, seq);
    let ops = |early, late| {
        vec![
            dir([9; 16]),
            Op::remove([9; 16], seq),
            file(x, 0, 1),
            file(x, 1, 0),
            Op::remove(early, seq),
            file(x, 2, 0),
            Op::remove(late, seq),
        ]
    };
    seal(ops(a, b)).unwrap();
    assert!(seal(ops(b, a)).is_err()); // cannot skip a to create b and then create a
}

#[test]
fn first_record_checks_implicit_writes_and_missing_remove_targets() {
    let x = [1; 16];
    let copy = conflict_id(&x, 1);
    let ops = |last| {
        vec![
            dir([9; 16]),
            Op::remove([9; 16], 1),
            file(x, 0, 0),
            file(x, 1, 0),
            last,
        ]
    };
    seal(ops(Op::remove(copy, 1))).unwrap();
    assert!(seal(ops(dir(copy))).is_err());
    assert!(seal(ops(Op::remove([8; 16], 1))).is_err());
}

#[test]
fn conflict_avoidance_requires_one_seq_for_the_whole_batch() {
    let ops = |y_base| {
        let mut ops = Vec::new();
        for (id, base) in [([1; 16], 77), ([2; 16], y_base)] {
            ops.extend((0..=18).map(|hash| file(id, hash, base)));
        }
        ops
    };
    seal(ops(77)).unwrap();
    assert!(seal(ops(78)).is_err());
}

#[test]
fn a_remove_does_not_release_the_id_for_a_different_kind() {
    let x = [1; 16];
    assert_eq!(
        seal(vec![file(x, 0, 0), Op::remove(x, 17), dir(x)]).unwrap_err(),
        Error::InvalidOp(InvalidOp::KindChange)
    );
}

#[test]
fn full_batch_of_independent_conflicts_is_admissible() {
    let mut ops = vec![dir([9; 16]), Op::remove([9; 16], 2)];
    for n in 1u128..=499 {
        let id = n.to_be_bytes();
        ops.extend([file(id, 0, 1), file(id, 1, 0)]);
    }
    seal(ops).unwrap();
}

#[test]
fn full_batch_with_one_implicit_target_can_use_the_last_put_as_source() {
    let mut ops = vec![dir([9; 16]), Op::remove([9; 16], 2)];
    ops.extend((1u128..=997).map(|n| file(n.to_be_bytes(), 0, 0)));
    ops.push(Op::remove(conflict_id(&997u128.to_be_bytes(), 1), 2));
    seal(ops).unwrap();
}

#[test]
fn removes_of_written_nodes_must_agree_on_one_append_seq() {
    let (x, y) = ([1; 16], [2; 16]);
    let ops = |last| vec![dir(x), Op::remove(x, 17), dir(y), Op::remove(y, last)];
    seal(ops(17)).unwrap();
    for other in [16, 18] {
        assert!(seal(ops(other)).is_err(), "one record cannot have two seqs");
    }
}

#[test]
fn prior_and_current_versions_are_strictly_ordered() {
    let x = [1; 16];
    let ops = |first, second| vec![Op::remove(x, first), Op::remove(x, second)];
    seal(ops(16, 17)).unwrap();
    for old in [17, 18] {
        assert!(
            seal(ops(old, 17)).is_err(),
            "prior seq {old} is not before 17"
        );
    }
    assert!(seal(vec![Op::remove(x, u64::MAX)]).is_err());
    seal(vec![dir(x), Op::remove(x, u64::MAX)]).unwrap();
}
