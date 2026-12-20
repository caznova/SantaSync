//! Reducer rules of FORMAT.md §5.2, through the public API.

use std::cell::Cell;

use ssync_format::{
    Id, LogRecord, MemoryStore, Node, NodeKind, NodeStore, Op, PutNode, ROOT_ID, apply_op,
    apply_record,
    index::{
        ApplyError, CounterCheck, InvalidOp, OpOutcome, check_device_counter, conflict_id,
        display_name_among, display_names,
    },
    is_visible,
    record::FileInfo,
};

const CS: u32 = 65_536;

fn id(n: u8) -> Id {
    [n; 16]
}

fn file_info(hash: u8, size: u64) -> FileInfo {
    FileInfo {
        format_version: 0,
        key_slots: Vec::new(),
        chunk_key_slots: Vec::new(),
        size,
        content_hash: vec![hash; 32],
        file_key: vec![hash ^ 0x55; 32],
        chunk_size: CS,
        chunk_ids: vec![hash; 32 * size.div_ceil(u64::from(CS)) as usize],
        thumb: None,
        media: None,
        chunk_lengths: Vec::new(),
    }
}

fn dir(n: u8, parent: Id, name: &str, base_seq: u64) -> PutNode {
    PutNode {
        id: id(n).to_vec(),
        parent_id: parent.to_vec(),
        name: name.into(),
        kind: NodeKind::Dir as i32,
        mtime_ms: 1,
        base_seq,
        file: None,
    }
}

fn file(n: u8, parent: Id, name: &str, base_seq: u64, hash: u8) -> PutNode {
    PutNode {
        id: id(n).to_vec(),
        parent_id: parent.to_vec(),
        name: name.into(),
        kind: NodeKind::File as i32,
        mtime_ms: 2,
        base_seq,
        file: Some(file_info(hash, 10)),
    }
}

fn put(s: &mut MemoryStore, seq: u64, p: PutNode) -> OpOutcome {
    apply_op(s, seq, &Op::put(p)).unwrap()
}

fn get(s: &MemoryStore, i: Id) -> Node {
    s.get(&i).unwrap().unwrap()
}

#[test]
fn create_replace_and_seq_bookkeeping() {
    let mut s = MemoryStore::new();
    assert_eq!(
        put(&mut s, 1, dir(1, ROOT_ID, "Photos", 0)),
        OpOutcome::Created {
            id: id(1),
            reparented_to_root: false
        }
    );
    assert_eq!(
        put(&mut s, 2, file(2, id(1), "a.jpg", 0, 0xa1)),
        OpOutcome::Created {
            id: id(2),
            reparented_to_root: false
        }
    );
    let n = get(&s, id(2));
    assert_eq!(
        (n.seq, n.created_seq, n.parent_id, n.removed),
        (2, 2, id(1), false)
    );
    // base_seq matches: replace, created_seq kept.
    let mut p = file(2, id(1), "b.jpg", 2, 0xa2);
    p.mtime_ms = 99;
    assert_eq!(
        put(&mut s, 5, p),
        OpOutcome::Replaced {
            id: id(2),
            reparented_to_root: false
        }
    );
    let n = get(&s, id(2));
    assert_eq!(
        (n.seq, n.created_seq, n.name.as_str(), n.mtime_ms),
        (5, 2, "b.jpg", 99)
    );
    assert_eq!(n.content_hash(), Some(&[0xa2; 32][..]));
    // Folder: always replaced whatever base_seq says.
    assert!(matches!(
        put(&mut s, 6, dir(1, ROOT_ID, "Renamed", 77)),
        OpOutcome::Replaced { .. }
    ));
    assert_eq!(get(&s, id(1)).name, "Renamed");
    // Same content hash with stale base_seq: replace (a rename, not a conflict).
    assert!(matches!(
        put(&mut s, 7, file(2, id(1), "c.jpg", 1, 0xa2)),
        OpOutcome::Replaced { .. }
    ));
    assert_eq!(get(&s, id(2)).name, "c.jpg");
    assert_eq!(s.len(), 2);
}

#[test]
fn conflict_keeps_both_versions_with_exact_id_and_name() {
    let mut s = MemoryStore::new();
    put(&mut s, 1, dir(1, ROOT_ID, "D", 0));
    put(&mut s, 3, file(2, id(1), "IMG.jpg", 0, 0xa1));
    // Device A updates (base 3) at seq 4; device B also updated from base 3, lands at seq 9.
    put(&mut s, 4, file(2, id(1), "IMG.jpg", 3, 0xa2));
    let out = put(&mut s, 9, file(2, ROOT_ID, "IMG-b.jpg", 3, 0xa3));
    let expected_copy = conflict_id(&id(2), 4);
    let mut manual = blake3::Hasher::new();
    manual.update(b"sSync v1 conflict");
    manual.update(&id(2));
    manual.update(&4u64.to_be_bytes());
    assert_eq!(&expected_copy[..], &manual.finalize().as_bytes()[..16]);
    assert_eq!(
        out,
        OpOutcome::Conflict {
            id: id(2),
            copy_id: expected_copy,
            reparented_to_root: false
        }
    );

    let copy = get(&s, expected_copy);
    assert_eq!(copy.name, "IMG (conflict 4).jpg");
    assert_eq!(copy.parent_id, id(1)); // same parent as the old version
    assert_eq!((copy.seq, copy.created_seq), (9, 9));
    assert_eq!(copy.content_hash(), Some(&[0xa2; 32][..]));
    assert_eq!(copy.file.as_ref().unwrap().file_key, vec![0xa2 ^ 0x55; 32]);
    assert_eq!(copy.mtime_ms, 2);

    let node = get(&s, id(2));
    assert_eq!(node.content_hash(), Some(&[0xa3; 32][..]));
    assert_eq!(
        (
            node.seq,
            node.created_seq,
            node.parent_id,
            node.name.as_str()
        ),
        (9, 3, ROOT_ID, "IMG-b.jpg")
    );
    assert!(is_visible(&s, &expected_copy).unwrap());
}

#[test]
fn a_put_addressing_a_conflict_copy_is_an_ordinary_write() {
    let mut s = MemoryStore::new();
    put(&mut s, 1, file(1, ROOT_ID, "original", 0, 1));
    put(&mut s, 2, file(1, ROOT_ID, "incoming", 0, 2));
    let copy = conflict_id(&id(1), 1);
    let mut update = file(1, ROOT_ID, "edited copy", 2, 3);
    update.id = copy.to_vec();
    assert_eq!(
        put(&mut s, 3, update),
        OpOutcome::Replaced {
            id: copy,
            reparented_to_root: false
        }
    );
    assert_eq!(get(&s, copy).content_hash(), Some(&[3; 32][..]));
    assert_eq!(get(&s, id(1)).content_hash(), Some(&[2; 32][..]));
    assert_eq!(s.len(), 2);
}

#[test]
fn repeated_conflicts_in_one_record_never_overwrite_a_copy() {
    let mut s = MemoryStore::new();
    put(&mut s, 1, file(2, ROOT_ID, "f", 0, 1));
    let rec = LogRecord {
        device_id: vec![7; 16],
        ops: vec![
            Op::put(file(2, ROOT_ID, "f", 0, 2)),
            Op::put(file(2, ROOT_ID, "f", 0, 3)),
            Op::put(file(2, ROOT_ID, "f", 0, 4)),
        ],
        ..Default::default()
    };
    let out = apply_record(&mut s, 5, &rec).unwrap();
    let copies: Vec<Id> = out
        .iter()
        .map(|o| match o {
            OpOutcome::Conflict { copy_id, .. } => *copy_id,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(copies[0], conflict_id(&id(2), 1));
    assert_eq!(copies[1], conflict_id(&id(2), 5));
    // Third: (id, 5) is taken, so the derivation is re-applied to the taken id.
    assert_eq!(copies[2], conflict_id(&conflict_id(&id(2), 5), 5));
    let hashes: Vec<u8> = copies
        .iter()
        .map(|c| get(&s, *c).content_hash().unwrap()[0])
        .collect();
    assert_eq!(hashes, vec![1, 2, 3]);
    assert_eq!(get(&s, id(2)).content_hash().unwrap()[0], 4);
    assert_eq!(get(&s, copies[1]).name, "f (conflict 5)");
    assert_eq!(get(&s, copies[2]).name, "f (conflict 5)");
}

#[test]
fn conflict_chain_uses_the_sixteenth_rederivation() {
    let mut s = MemoryStore::new();
    put(&mut s, 1, file(2, ROOT_ID, "f", 0, 1));
    // First op replaces seq 1. Every subsequent write still has base 1,
    // so it conflicts with the current version from this same record.
    let record = LogRecord {
        device_id: vec![7; 16],
        ops: (2..=20)
            .map(|hash| Op::put(file(2, ROOT_ID, "f", 1, hash)))
            .collect(),
        ..Default::default()
    };
    let outcomes = apply_record(&mut s, 2, &record).unwrap();
    let mut candidate = conflict_id(&id(2), 2);
    for outcome in &outcomes[1..18] {
        assert_eq!(
            *outcome,
            OpOutcome::Conflict {
                id: id(2),
                copy_id: candidate,
                reparented_to_root: false,
            }
        );
        candidate = conflict_id(&candidate, 2);
    }
    assert_eq!(outcomes[18], OpOutcome::Invalid(InvalidOp::ConflictIdTaken));
    assert_eq!(get(&s, id(2)).content_hash(), Some(&[19; 32][..]));
}

#[test]
fn removed_node_conflict_copy_stays_removed_and_new_version_is_visible() {
    let mut s = MemoryStore::new();
    put(&mut s, 1, file(2, ROOT_ID, "f.txt", 0, 1));
    assert_eq!(
        apply_op(&mut s, 2, &Op::remove(id(2), 1)).unwrap(),
        OpOutcome::Removed { id: id(2) }
    );
    let out = put(&mut s, 3, file(2, ROOT_ID, "f.txt", 1, 7));
    let OpOutcome::Conflict { copy_id, .. } = out else {
        panic!("{out:?}")
    };
    assert!(get(&s, copy_id).removed);
    assert_eq!(get(&s, copy_id).name, "f (conflict 2).txt");
    assert!(!get(&s, id(2)).removed);
    assert!(is_visible(&s, &id(2)).unwrap());
}

fn invalid_put_fields(base: &PutNode) -> Vec<(PutNode, InvalidOp)> {
    let mut cases: Vec<(PutNode, InvalidOp)> = Vec::new();
    let mut p = base.clone();
    p.id = vec![3; 15];
    cases.push((p, InvalidOp::IdLength));
    let mut p = base.clone();
    p.parent_id = vec![];
    cases.push((p, InvalidOp::ParentIdLength));
    let mut p = base.clone();
    p.id = vec![0; 16];
    cases.push((p, InvalidOp::RootId));
    let mut p = base.clone();
    p.kind = 0;
    cases.push((p, InvalidOp::Kind));
    let mut p = base.clone();
    p.kind = 3;
    cases.push((p, InvalidOp::Kind));
    for name in ["", ".", "..", "a/b", "a\0", "e\u{301}"] {
        let mut p = base.clone();
        p.name = name.into();
        cases.push((p, InvalidOp::Name));
    }
    let mut p = base.clone();
    p.name = "x".repeat(256);
    cases.push((p, InvalidOp::Name));
    let mut p = base.clone();
    p.file = None;
    cases.push((p, InvalidOp::FilePresence));
    let mut p = dir(3, ROOT_ID, "d", 0);
    p.file = Some(file_info(1, 1));
    cases.push((p, InvalidOp::FilePresence));
    let mut p = base.clone();
    p.file.as_mut().unwrap().content_hash.pop();
    cases.push((p, InvalidOp::ContentHashLength));
    let mut p = base.clone();
    p.file.as_mut().unwrap().file_key.push(0);
    cases.push((p, InvalidOp::FileKeyLength));
    for len in [0, 31, 33] {
        let mut p = base.clone();
        p.file.as_mut().unwrap().thumb = Some(ssync_format::record::Thumb {
            blob_id: vec![0; len],
            ..Default::default()
        });
        cases.push((p, InvalidOp::ThumbIdLength));
    }
    // The base entry is format v1: 8 MiB + 1 is over its bound even though v2 allows it.
    for cs in [
        0,
        65_535,
        8_388_609,
        ssync_format::blob::MAX_CHUNK_SIZE_V2 + 1,
    ] {
        let mut p = base.clone();
        p.file.as_mut().unwrap().chunk_size = cs;
        cases.push((p, InvalidOp::ChunkSize));
    }
    let mut p = base.clone();
    p.file.as_mut().unwrap().chunk_ids.push(0);
    cases.push((p, InvalidOp::ChunkIdsLength));
    let mut p = base.clone();
    p.file.as_mut().unwrap().size = 0; // empty file needs zero chunk ids
    cases.push((p, InvalidOp::ChunkIdsLength));
    let mut p = base.clone();
    p.file.as_mut().unwrap().size = u64::from(CS) + 1; // needs two
    cases.push((p, InvalidOp::ChunkIdsLength));
    cases
}

fn seal_batch(op: Op) -> ssync_format::Result<Vec<u8>> {
    let rec = LogRecord {
        device_id: vec![7; 16],
        ops: vec![Op::put(dir(1, ROOT_ID, "good", 0)), op],
        ..Default::default()
    };
    ssync_format::seal_record(
        &ssync_format::LogKey::from_bytes(&[1; 32]),
        &id(2),
        &id(3),
        &rec,
    )
}

#[test]
fn sealing_refuses_reader_invalid_put_fields() {
    let base = file(3, ROOT_ID, "ok", 0, 9);
    for (p, why) in invalid_put_fields(&base) {
        let expected = match why {
            InvalidOp::Name => ssync_format::Error::Invalid("name"),
            InvalidOp::ChunkIdsLength => ssync_format::Error::Invalid("file: chunk id list length"),
            InvalidOp::ChunkSize => ssync_format::Error::Invalid("chunk size"),
            _ => ssync_format::Error::InvalidOp(why),
        };
        assert_eq!(seal_batch(Op::put(p)).unwrap_err(), expected);
    }
}

#[test]
fn sealing_refuses_malformed_removes_not_store_dependent_ones() {
    assert!(seal_batch(Op::remove(id(9), 100)).is_ok());
    for (bytes, why) in [
        (ROOT_ID.to_vec(), InvalidOp::RootId),
        (vec![1; 15], InvalidOp::IdLength),
        (vec![2; 17], InvalidOp::IdLength),
    ] {
        let rm = ssync_format::RemoveNode {
            id: bytes,
            base_seq: 100,
        };
        assert_eq!(
            seal_batch(Op {
                kind: Some(ssync_format::record::op::Kind::Remove(rm))
            })
            .unwrap_err(),
            ssync_format::Error::InvalidOp(why)
        );
    }
}

#[test]
fn sealing_refuses_an_unset_op() {
    assert_eq!(
        seal_batch(Op::default()).unwrap_err(),
        ssync_format::Error::InvalidOp(InvalidOp::EmptyOp)
    );
}

#[test]
fn invalid_ops_are_skipped_and_others_apply() {
    let mut s = MemoryStore::new();
    put(&mut s, 1, dir(1, ROOT_ID, "D", 0));
    put(&mut s, 1, file(2, ROOT_ID, "F", 0, 1));
    let base = file(3, ROOT_ID, "ok", 0, 9);
    let mut cases = invalid_put_fields(&base);
    cases.push((file(1, ROOT_ID, "D", 1, 1), InvalidOp::KindChange));
    cases.push((dir(2, ROOT_ID, "F", 1), InvalidOp::KindChange));

    let mut ops: Vec<Op> = cases.iter().map(|(p, _)| Op::put(p.clone())).collect();
    ops.push(Op::default());
    ops.push(Op::put(base.clone()));
    let rec = LogRecord {
        device_id: vec![7; 16],
        ops,
        ..Default::default()
    };
    let before = s.clone();
    let out = apply_record(&mut s, 2, &rec).unwrap();
    for (i, (_, why)) in cases.iter().enumerate() {
        assert_eq!(out[i], OpOutcome::Invalid(*why), "case {i}");
    }
    assert_eq!(out[cases.len()], OpOutcome::Invalid(InvalidOp::EmptyOp));
    assert!(matches!(out[cases.len() + 1], OpOutcome::Created { .. }));
    assert_eq!(get(&s, id(1)), get(&before, id(1)));
    assert_eq!(get(&s, id(2)), get(&before, id(2)));
    assert_eq!(s.len(), 3);
    // Empty file with zero chunk ids is valid.
    let mut p = file(4, ROOT_ID, "empty", 0, 1);
    p.file.as_mut().unwrap().size = 0;
    p.file.as_mut().unwrap().chunk_ids.clear();
    assert!(matches!(put(&mut s, 3, p), OpOutcome::Created { .. }));
}

#[test]
fn parent_repair_and_cycle_prevention() {
    let mut s = MemoryStore::new();
    // Missing parent.
    assert_eq!(
        put(&mut s, 1, dir(1, id(9), "A", 0)),
        OpOutcome::Created {
            id: id(1),
            reparented_to_root: true
        }
    );
    assert_eq!(get(&s, id(1)).parent_id, ROOT_ID);
    // Parent is a file.
    put(&mut s, 2, file(2, ROOT_ID, "f", 0, 1));
    assert!(matches!(
        put(&mut s, 3, file(3, id(2), "g", 0, 2)),
        OpOutcome::Created {
            reparented_to_root: true,
            ..
        }
    ));
    assert_eq!(get(&s, id(3)).parent_id, ROOT_ID);
    // Own parent on creation.
    put(&mut s, 4, dir(4, id(4), "self", 0));
    assert_eq!(get(&s, id(4)).parent_id, ROOT_ID);
    // A/B/C; then move A under C: would make A its own ancestor -> root.
    put(&mut s, 5, dir(5, id(1), "B", 0));
    put(&mut s, 6, dir(6, id(5), "C", 0));
    assert!(matches!(
        put(&mut s, 7, dir(1, id(6), "A", 0)),
        OpOutcome::Replaced {
            reparented_to_root: true,
            ..
        }
    ));
    assert_eq!(get(&s, id(1)).parent_id, ROOT_ID);
    assert_eq!(get(&s, id(6)).parent_id, id(5));
    // A legal move is kept.
    assert!(matches!(
        put(&mut s, 8, dir(6, id(1), "C", 0)),
        OpOutcome::Replaced {
            reparented_to_root: false,
            ..
        }
    ));
    assert_eq!(get(&s, id(6)).parent_id, id(1));
    // Move to itself on update.
    put(&mut s, 9, dir(5, id(5), "B", 0));
    assert_eq!(get(&s, id(5)).parent_id, ROOT_ID);
}

#[test]
fn cycle_attempt_after_parent_first_creates_in_one_record() {
    let mut s = MemoryStore::new();
    let record = LogRecord {
        device_id: vec![7; 16],
        ops: vec![
            Op::put(dir(1, ROOT_ID, "a", 0)),
            Op::put(dir(2, id(1), "b", 0)),
            Op::put(dir(3, id(2), "c", 0)),
            Op::put(dir(1, id(3), "a", 1)),
        ],
        ..Default::default()
    };
    let outcomes = apply_record(&mut s, 1, &record).unwrap();
    assert_eq!(
        outcomes[3],
        OpOutcome::Replaced {
            id: id(1),
            reparented_to_root: true
        }
    );
    assert_eq!(get(&s, id(1)).parent_id, ROOT_ID);
    assert_eq!(get(&s, id(2)).parent_id, id(1));
    assert_eq!(get(&s, id(3)).parent_id, id(2));
}

#[test]
fn remove_rules_and_visibility() {
    let mut s = MemoryStore::new();
    put(&mut s, 1, dir(1, ROOT_ID, "A", 0));
    put(&mut s, 2, dir(2, id(1), "B", 0));
    put(&mut s, 3, file(3, id(2), "f", 0, 1));
    assert!(is_visible(&s, &ROOT_ID).unwrap());
    assert!(is_visible(&s, &id(3)).unwrap());
    assert!(!is_visible(&s, &id(77)).unwrap());
    // Stale base or missing node: ignored.
    assert_eq!(
        apply_op(&mut s, 4, &Op::remove(id(1), 0)).unwrap(),
        OpOutcome::RemoveIgnored { id: id(1) }
    );
    assert_eq!(
        apply_op(&mut s, 4, &Op::remove(id(8), 0)).unwrap(),
        OpOutcome::RemoveIgnored { id: id(8) }
    );
    assert_eq!(
        apply_op(&mut s, 4, &Op::remove(ROOT_ID, 0)).unwrap(),
        OpOutcome::Invalid(InvalidOp::RootId)
    );
    let bad = Op {
        kind: Some(ssync_format::record::op::Kind::Remove(
            ssync_format::RemoveNode {
                id: vec![1; 3],
                base_seq: 1,
            },
        )),
    };
    assert_eq!(
        apply_op(&mut s, 4, &bad).unwrap(),
        OpOutcome::Invalid(InvalidOp::IdLength)
    );
    assert!(!get(&s, id(1)).removed);
    // Matching base: removed, seq updated, descendants invisible but kept.
    assert_eq!(
        apply_op(&mut s, 5, &Op::remove(id(1), 1)).unwrap(),
        OpOutcome::Removed { id: id(1) }
    );
    let a = get(&s, id(1));
    assert!(a.removed && a.seq == 5 && a.created_seq == 1);
    assert!(!is_visible(&s, &id(1)).unwrap());
    assert!(!is_visible(&s, &id(2)).unwrap());
    assert!(!is_visible(&s, &id(3)).unwrap());
    assert!(!get(&s, id(3)).removed);
    assert_eq!(s.len(), 3);
    // Second remove with the old base: ignored.
    assert_eq!(
        apply_op(&mut s, 6, &Op::remove(id(1), 1)).unwrap(),
        OpOutcome::RemoveIgnored { id: id(1) }
    );
    // Moving a child out of the removed folder makes it visible again.
    put(&mut s, 7, file(3, ROOT_ID, "f", 3, 1));
    assert!(is_visible(&s, &id(3)).unwrap());
    // A put on a removed folder clears removed.
    put(&mut s, 8, dir(1, ROOT_ID, "A", 0));
    assert!(is_visible(&s, &id(2)).unwrap());
}

#[test]
fn display_name_suffixes() {
    let mut s = MemoryStore::new();
    put(&mut s, 5, file(1, ROOT_ID, "x.jpg", 0, 1));
    put(&mut s, 3, file(2, ROOT_ID, "x.jpg", 0, 2));
    put(&mut s, 3, file(4, ROOT_ID, "x.jpg", 0, 4)); // same created_seq as id 2: tie broken by id
    put(&mut s, 9, file(3, ROOT_ID, "y.jpg", 0, 3));
    let kids: Vec<Node> = s.children(&ROOT_ID).into_iter().cloned().collect();
    let names = display_names(&kids);
    let by_id: std::collections::HashMap<u8, &str> = kids
        .iter()
        .zip(&names)
        .map(|(n, d)| (n.id[0], d.as_str()))
        .collect();
    assert_eq!(by_id[&2], "x.jpg");
    assert_eq!(by_id[&4], "x.jpg (2)");
    assert_eq!(by_id[&1], "x.jpg (3)");
    assert_eq!(by_id[&3], "y.jpg");
    let n1 = get(&s, id(1));
    assert_eq!(display_name_among(&n1, &kids), "x.jpg (3)");
    assert_eq!(display_name_among(&get(&s, id(2)), &kids), "x.jpg");
}

#[test]
fn a_literal_suffix_does_not_hide_either_id() {
    let mut s = MemoryStore::new();
    for (i, name) in [(1, "a.jpg"), (2, "a.jpg"), (3, "a.jpg (2)")] {
        put(&mut s, i.into(), file(i, ROOT_ID, name, 0, i));
    }
    let kids: Vec<_> = s.children(&ROOT_ID).into_iter().cloned().collect();
    assert_eq!(display_names(&kids), ["a.jpg", "a.jpg (2)", "a.jpg (2)"]);
    for i in [2, 3] {
        let node = get(&s, id(i));
        assert_eq!(display_name_among(&node, &kids), "a.jpg (2)");
        assert_eq!(node.content_hash(), Some(&[i; 32][..]));
    }
}

#[test]
fn device_counters() {
    assert_eq!(check_device_counter(None, 1), CounterCheck::Next);
    assert_eq!(check_device_counter(Some(4), 5), CounterCheck::Next);
    assert_eq!(
        check_device_counter(Some(4), 8),
        CounterCheck::Gap { missing: 3 }
    );
    assert_eq!(
        check_device_counter(None, 3),
        CounterCheck::Gap { missing: 2 }
    );
    assert_eq!(check_device_counter(Some(4), 4), CounterCheck::Repeat);
    assert_eq!(check_device_counter(Some(4), 2), CounterCheck::Repeat);
    assert_eq!(check_device_counter(None, 0), CounterCheck::Repeat);
}

/// Wraps a store and counts calls, to show the reducer only does point lookups.
struct Counting {
    inner: MemoryStore,
    gets: Cell<usize>,
    puts: usize,
}

impl NodeStore for Counting {
    type Error = std::convert::Infallible;
    fn get(&self, id: &Id) -> Result<Option<Node>, Self::Error> {
        assert_ne!(*id, ROOT_ID, "the reducer never looks up the root");
        self.gets.set(self.gets.get() + 1);
        self.inner.get(id)
    }
    fn put(&mut self, node: Node) -> Result<(), Self::Error> {
        assert_ne!(node.id, ROOT_ID, "the reducer never writes the root");
        self.puts += 1;
        self.inner.put(node)
    }
}

#[test]
fn lookups_per_op_are_bounded_by_depth_not_node_count() {
    let mut s = Counting {
        inner: MemoryStore::new(),
        gets: Cell::new(0),
        puts: 0,
    };
    // 2000 siblings plus a chain of depth 10.
    for i in 0..2000u32 {
        let mut p = file(0, ROOT_ID, &format!("f{i}"), 0, 1);
        p.id = [&i.to_be_bytes()[..], &[1; 12]].concat();
        apply_op(&mut s, 1, &Op::put(p)).unwrap();
    }
    let mut parent = ROOT_ID;
    for d in 1..=10u8 {
        apply_op(&mut s, 2, &Op::put(dir(d, parent, "d", 0))).unwrap();
        parent = id(d);
    }
    s.gets.set(0);
    s.puts = 0;
    apply_op(&mut s, 3, &Op::put(file(50, parent, "deep", 0, 1))).unwrap();
    assert!(s.gets.get() <= 1 + 10, "gets = {}", s.gets.get());
    assert_eq!(s.puts, 1);
    // Conflict: node lookup, ancestor walk, one conflict-id probe; two writes.
    s.gets.set(0);
    s.puts = 0;
    apply_op(&mut s, 4, &Op::put(file(50, parent, "deep", 0, 2))).unwrap();
    assert!(s.gets.get() <= 1 + 10 + 1, "gets = {}", s.gets.get());
    assert_eq!(s.puts, 2);
}

/// A store that already has a cycle (never produced by the reducer) is reported, not looped on.
#[test]
fn corrupt_store_cycle_is_an_error() {
    let mut s = MemoryStore::new();
    put(&mut s, 1, dir(1, ROOT_ID, "a", 0));
    put(&mut s, 1, dir(2, id(1), "b", 0));
    let mut a = get(&s, id(1));
    a.parent_id = id(2);
    s.put(a).unwrap();
    assert!(matches!(
        apply_op(&mut s, 2, &Op::put(dir(3, id(1), "c", 0))),
        Err(ApplyError::CorruptCycle(_))
    ));
    assert!(matches!(
        is_visible(&s, &id(2)),
        Err(ApplyError::CorruptCycle(_))
    ));
}
