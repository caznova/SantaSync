//! Compare writer admission with real reductions from every relevant small prior index.
use proptest::prelude::*;
use ssync_format::{
    Id, LogKey, LogRecord, MemoryStore, NodeKind, Op, PutNode, ROOT_ID, apply_op,
    blob::WRITER_CHUNK_SIZE,
    index::{OpOutcome, conflict_id},
    record::{FileInfo, MAX_OPS_PER_RECORD},
    seal_record,
};

fn put(id: Id, hash: Option<u8>) -> Op {
    Op::put(PutNode {
        id: id.into(),
        parent_id: ROOT_ID.into(),
        name: "n".into(),
        kind: if hash.is_some() {
            NodeKind::File
        } else {
            NodeKind::Dir
        } as i32,
        file: hash.map(|h| FileInfo {
            format_version: 0,
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            chunk_size: WRITER_CHUNK_SIZE,
            content_hash: vec![h; 32],
            file_key: vec![3; 32],
            size: 0,
            chunk_ids: vec![],
            thumb: None,
            media: None,
         chunk_lengths: Vec::new() }),
        ..Default::default()
    })
}

// The padding IDs are disjoint from the suffix and its conflict chains. They
// each need a predecessor op, but neither their fields nor the removes on them
// can affect the suffix. Enumerate subsets of the remaining possible puts.
fn witness(prior: &[Op], free_ops: usize, suffix: &[Op]) -> bool {
    (0..1u32 << prior.len()).any(|mask| {
        if mask.count_ones() as usize > free_ops {
            return false;
        }
        let mut store = MemoryStore::new();
        for (i, op) in prior.iter().enumerate() {
            if mask & (1 << i) != 0 {
                assert!(matches!(
                    apply_op(&mut store, 1, op).unwrap(),
                    OpOutcome::Created { .. }
                ));
            }
        }
        suffix.iter().all(|op| {
            !matches!(
                apply_op(&mut store, 2, op).unwrap(),
                OpOutcome::Invalid(_) | OpOutcome::RemoveIgnored { .. }
            )
        })
    })
}

proptest! {
    // B starts one step along A's chain. Both sources may supply the target,
    // or one copy may occupy an unnamed slot that steers the other copy.
    #[test]
    fn copies_share_slots_before_charging_the_predecessor(
        version in 1..=2u64, depth in 5..=9usize, explicit in any::<bool>(), slack in 0..=3usize,
    ) {
        let a = [0xdd; 16];
        let chain: Vec<_> = std::iter::successors(Some(a), |c| Some(conflict_id(c, version)))
            .take(depth + 1).collect();
        let b = chain[1];
        let mut suffix = Vec::new();
        if version == 2 {
            suffix.extend([Op::remove(a, 1), Op::remove(b, 1)]);
        }
        if explicit { suffix.push(put(chain[2], None)); }
        suffix.extend([put(a, Some(2)), put(b, Some(2)), Op::remove(chain[depth], 2), Op::remove(b, 2)]);
        let free_ops = suffix.len() + slack;
        // Only the sources' hash equality and the presence of intermediate
        // blockers matter. Direct puts realize any such subset at seq 1 at
        // minimum cost. The target cannot be a prior node (remove base 2).
        let expected = [1, 2].into_iter().any(|ha| [1, 2].into_iter().any(|hb| {
            let mut prior = vec![put(a, Some(ha)), put(b, Some(hb))];
            prior.extend(chain[2..depth].iter().map(|&c| put(c, None)));
            witness(&prior, free_ops, &suffix)
        }));
        let mut ops: Vec<_> = (1..=MAX_OPS_PER_RECORD - free_ops)
            .map(|n| Op::remove((n as u128).to_be_bytes(), 1)).collect();
        ops.extend(suffix);
        let record = LogRecord { device_id: vec![1; 16], ops, ..Default::default() };
        prop_assert_eq!(seal_record(&LogKey::from_bytes(&[2; 32]), &[3; 16], &[4; 16], &record).is_ok(), expected);
    }

    #[test]
    fn two_chains_share_the_remaining_predecessor_ops(
        depths in prop::array::uniform2(1usize..=5),
        prefix in 0..4u8, later_dir in any::<bool>(), slack in 0..=3usize,
    ) {
        let mut prior = Vec::new();
        let mut suffix = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (i, depth) in depths.into_iter().enumerate() {
            let source = [0xaa + i as u8; 16];
            // A required copy can only come from an old file of different
            // hash. For skipped slots only occupancy matters: a dir suffices.
            prior.push(put(source, Some(1)));
            let mut c = source;
            for j in 0..17 {
                c = conflict_id(&c, 1);
                assert!(seen.insert(c));
                if j + 1 < depth || (i == 0 && j == 0 && prefix == 1) {
                    prior.push(put(c, None));
                }
                if i == 0 && j == 0 {
                    match prefix {
                        1 => suffix.push(Op::remove(c, 1)), // shared with a reservation
                        2 => suffix.push(put(c, None)), // occupied in this record
                        _ => (),
                    }
                }
                if j + 1 == depth {
                    suffix.extend([put(source, Some(2)), Op::remove(c, 2)]);
                }
            }
            if i == 0 {
                suffix.push(Op::remove(source, 2)); // force append seq 2
                if prefix == 3 { suffix.push(put(conflict_id(&source, 1), None)); }
            }
        }
        if later_dir { suffix.push(put([0xcc; 16], None)); }
        let free_ops = suffix.len() + slack;
        let expected = witness(&prior, free_ops, &suffix);
        let mut ops: Vec<_> = (1..=MAX_OPS_PER_RECORD - free_ops).map(|n| {
            let id = (n as u128).to_be_bytes();
            assert!(!seen.contains(&id));
            Op::remove(id, 1)
        }).collect();
        ops.extend(suffix);
        let record = LogRecord { device_id: vec![1; 16], ops, ..Default::default() };
        prop_assert_eq!(seal_record(&LogKey::from_bytes(&[2; 32]), &[3; 16], &[4; 16], &record).is_ok(), expected);
    }
}
