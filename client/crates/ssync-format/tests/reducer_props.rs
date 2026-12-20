//! Property tests for the reducer: deterministic, no panics, no cycles, no lost conflicting versions.

use std::collections::{HashMap, HashSet};

use proptest::prelude::*;
use ssync_format::{
    Id, LogRecord, MemoryStore, NodeKind, NodeStore, Op, PutNode, ROOT_ID, apply_record,
    index::{OpOutcome, display_names},
    is_visible,
    record::{FileInfo, RemoveNode, op},
};

const CS: u32 = 65_536;
/// Small id space so ops collide on the same nodes often.
const IDS: u8 = 6;

fn small_id(n: u8) -> Vec<u8> {
    if n == 0 { vec![0; 16] } else { vec![n; 16] }
}

prop_compose! {
    fn arb_file()(hash in 0u8..4, size in prop_oneof![Just(0u64), 1u64..200_000], bad in 0u8..20) -> FileInfo {
        let n = size.div_ceil(u64::from(CS)) as usize;
        let mut f = FileInfo {
            format_version: 0,
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            size,
            content_hash: vec![hash; 32],
            file_key: vec![hash; 32],
            chunk_size: CS,
            chunk_ids: vec![hash; 32 * n],
            thumb: None,
            media: None,
            chunk_lengths: Vec::new(),
        };
        match bad {
            0 => f.content_hash.pop().map(|_| ()).unwrap_or(()),
            1 => f.chunk_size = 1,
            2 => f.chunk_ids.push(0),
            _ => {}
        }
        f
    }
}

fn arb_name() -> impl Strategy<Value = String> {
    prop_oneof![
        8 => prop::sample::select(vec!["a", "b.jpg", "a.tar.gz", ".hidden", "x"]).prop_map(String::from),
        1 => prop::sample::select(vec!["", ".", "..", "a/b", "e\u{301}"]).prop_map(String::from),
        1 => "[a-z.]{0,300}",
    ]
}

fn arb_op() -> impl Strategy<Value = Op> {
    let put = (
        0u8..=IDS,
        0u8..=IDS + 1,
        arb_name(),
        prop_oneof![4 => Just(1i32), 4 => Just(2i32), 1 => Just(0i32), 1 => Just(7i32)],
        0u64..12,
        prop::option::of(arb_file()),
        0u8..30,
    )
        .prop_map(|(i, p, name, kind, base_seq, file, junk)| {
            let mut put = PutNode {
                id: small_id(i),
                parent_id: small_id(p),
                name,
                kind,
                mtime_ms: i64::from(junk),
                base_seq,
                file,
            };
            // Usually make file presence match the kind, so most ops are valid.
            if junk > 2 {
                if kind == 2 && put.file.is_none() {
                    put.file = Some(FileInfo {
                        format_version: 0,
                        key_slots: Vec::new(),
                        chunk_key_slots: Vec::new(),
                        size: 1,
                        content_hash: vec![junk % 4; 32],
                        file_key: vec![1; 32],
                        chunk_size: CS,
                        chunk_ids: vec![2; 32],
                        thumb: None,
                        media: None,
                     chunk_lengths: Vec::new() });
                } else if kind != 2 {
                    put.file = None;
                }
            }
            if junk == 0 {
                put.id.truncate(5);
            }
            Op::put(put)
        });
    let remove = (0u8..=IDS, 0u64..12).prop_map(|(i, b)| Op {
        kind: Some(op::Kind::Remove(RemoveNode {
            id: small_id(i),
            base_seq: b,
        })),
    });
    prop_oneof![8 => put, 2 => remove, 1 => Just(Op::default())]
}

fn arb_log() -> impl Strategy<Value = Vec<Vec<Op>>> {
    prop::collection::vec(prop::collection::vec(arb_op(), 0..6), 0..25)
}

fn run(log: &[Vec<Op>]) -> (MemoryStore, Vec<Vec<OpOutcome>>) {
    let mut s = MemoryStore::new();
    let mut outs = Vec::new();
    for (i, ops) in log.iter().enumerate() {
        let rec = LogRecord {
            device_id: vec![42; 16],
            device_counter: i as u64 + 1,
            ops: ops.clone(),
            ..Default::default()
        };
        outs.push(apply_record(&mut s, i as u64 + 1, &rec).unwrap());
    }
    (s, outs)
}

fn assert_tree(s: &MemoryStore) {
    for n in s.nodes() {
        assert_ne!(n.id, ROOT_ID);
        assert!(matches!(n.kind, NodeKind::Dir | NodeKind::File));
        assert_eq!(n.file.is_some(), n.kind == NodeKind::File);
        assert!(ssync_format::is_valid_name(&n.name), "{:?}", n.name);
        // Walk to the root through existing folders, without revisiting.
        let mut seen = HashSet::new();
        let mut cur = n.parent_id;
        while cur != ROOT_ID {
            assert!(seen.insert(cur), "cycle through {cur:?}");
            assert_ne!(cur, n.id, "node is its own ancestor");
            let p = s.get(&cur).unwrap().expect("parent exists");
            assert_eq!(p.kind, NodeKind::Dir, "parent is a folder");
            cur = p.parent_id;
        }
        is_visible(s, &n.id).unwrap();
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, .. ProptestConfig::default() })]

    #[test]
    fn deterministic(log in arb_log()) {
        let (a, oa) = run(&log);
        let (b, ob) = run(&log);
        prop_assert_eq!(a, b);
        prop_assert_eq!(oa, ob);
    }

    // Compare the full state (including file metadata and tombstones), not just
    // determinism of two cached runs. Force a move between cached directories
    // before the generated tail: even a minimized case exercises that path.
    #[test]
    fn cached_moves_match_op_by_op_reduction(log in arb_log()) {
        let dir = |id, parent| Op::put(PutNode {
            id: small_id(id), parent_id: small_id(parent), kind: NodeKind::Dir as i32,
            name: "album".into(), ..Default::default()
        });
        let photo = |id: Id, parent| Op::put(PutNode {
            id: id.to_vec(), parent_id: small_id(parent), kind: NodeKind::File as i32,
            name: "p.jpg".into(), file: Some(FileInfo {
                format_version: 0,
                key_slots: Vec::new(),
                chunk_key_slots: Vec::new(),
                size: 0, content_hash: vec![1; 32], file_key: vec![2; 32],
                chunk_size: CS, chunk_ids: vec![], thumb: None, media: None,
             chunk_lengths: Vec::new() }), ..Default::default()
        });
        let prefix = vec![
            dir(1, 0), dir(2, 0), dir(8, 1), dir(8, 2),
            Op::remove([2; 16], 1), photo([2; 16], 1), // tombstone cannot change kind
            dir(9, 8), dir(8, 9), // 8 would be its own ancestor: move it to root
            dir(2, 9), dir(10, 2), photo([11; 16], 10), dir(12, 11), // file parent -> root
        ];
        let mut batched = MemoryStore::new();
        let mut serial = MemoryStore::new();
        for (i, ops) in std::iter::once(prefix).chain(log).enumerate() {
            let seq = i as u64 + 1;
            // Even after the small random ID pool fills, keep alternating real
            // creates (the cache users) with the generated moves and removes.
            let ops = ops.into_iter().enumerate().flat_map(|(j, op)| {
                let fresh_id = ((u128::from(seq) << 64) | j as u128).to_be_bytes();
                [op, photo(fresh_id, 1 + (j as u8 % IDS))]
            }).collect();
            let record = LogRecord { device_id: vec![1; 16], ops, ..Default::default() };
            let expected: Vec<_> = record.ops.iter().map(|op| {
                ssync_format::apply_op(&mut serial, seq, op).unwrap()
            }).collect();
            prop_assert_eq!(apply_record(&mut batched, seq, &record).unwrap(), expected);
            prop_assert_eq!(&batched, &serial);
        }
    }

    #[test]
    fn never_panics_and_never_forms_a_cycle(log in arb_log()) {
        let (s, _) = run(&log);
        assert_tree(&s);
        let parents: HashSet<Id> = s.nodes().map(|n| n.parent_id).collect();
        for p in parents.into_iter().chain([ROOT_ID]) {
            let kids: Vec<_> = s.children(&p).into_iter().cloned().collect();
            let names = display_names(&kids);
            prop_assert_eq!(names.len(), kids.len());
            // Within one stored name, display names are distinct.
            let mut per_name: HashMap<&str, HashSet<&str>> = HashMap::new();
            for (k, d) in kids.iter().zip(&names) {
                prop_assert!(per_name.entry(k.name.as_str()).or_default().insert(d.as_str()));
            }
        }
    }

    // Known-valid concurrent writes. The oracle uses only the input versions and
    // their sequence numbers, never an outcome reported by the reducer.
    #[test]
    fn concurrent_file_versions_survive(
        n in 1u8..=255, first in any::<u8>(), delta in 1u8..=255,
        key_a in any::<[u8; 32]>(), key_b in any::<[u8; 32]>(), size in 1u64..200_000,
    ) {
        let version = |hash, key: [u8; 32]| FileInfo {
            format_version: 0,
            key_slots: Vec::new(),
            chunk_key_slots: Vec::new(),
            size, chunk_size: CS, content_hash: vec![hash; 32], file_key: key.to_vec(),
            chunk_ids: vec![hash; 32 * size.div_ceil(u64::from(CS)) as usize],
            thumb: None, media: None,
         chunk_lengths: Vec::new() };
        let a = version(first, key_a);
        let b = version(first.wrapping_add(delta), key_b);
        let mut store = MemoryStore::new();
        for (seq, file) in [(1, &a), (2, &b)] {
            let record = LogRecord {
                device_id: vec![seq as u8; 16], device_counter: 1,
                ops: vec![Op::put(PutNode {
                    id: vec![n; 16], parent_id: ROOT_ID.to_vec(), name: "photo.jpg".into(),
                    kind: NodeKind::File as i32, base_seq: 0, file: Some(file.clone()),
                    ..Default::default()
                })], ..Default::default()
            };
            apply_record(&mut store, seq, &record).unwrap();
        }
        let copy = ssync_format::index::conflict_id(&[n; 16], 1);
        prop_assert_eq!(store.len(), 2);
        for (id, expected) in [(copy, a), ([n; 16], b)] {
            let node = store.get(&id).unwrap().expect("both inputs have stored versions");
            prop_assert!(is_visible(&store, &id).unwrap());
            prop_assert_eq!(node.file.as_ref(), Some(&expected));
        }
    }

    /// A conflict keeps both versions: right after the op the copy holds the old version and the
    /// node the incoming one. Later ops never delete or overwrite a copy (random ops cannot name
    /// a copy id; a writer that saw the copy could replace it by rule 1, which is legitimate).
    /// No node ever disappears, and file contents are only replaced as rule 1 allows.
    #[test]
    fn no_file_version_is_lost(log in arb_log()) {
        let mut s = MemoryStore::new();
        let mut copies: HashMap<Id, Vec<u8>> = HashMap::new();
        for (i, ops) in log.iter().enumerate() {
            let seq = i as u64 + 1;
            for op in ops {
                let before: HashMap<Id, _> = s.nodes().map(|n| (n.id, n.clone())).collect();
                let out = ssync_format::apply_op(&mut s, seq, op).unwrap();
                if let OpOutcome::Conflict { id, copy_id, .. } = &out {
                    let old = &before[id];
                    let copy = s.get(copy_id).unwrap().unwrap();
                    prop_assert_eq!(copy.content_hash(), old.content_hash());
                    prop_assert_eq!(&copy.file, &old.file);
                    let Some(op::Kind::Put(p)) = &op.kind else { unreachable!() };
                    let new = s.get(id).unwrap().unwrap();
                    prop_assert_eq!(new.content_hash(), p.file.as_ref().map(|f| f.content_hash.as_slice()));
                    copies.insert(*copy_id, old.content_hash().unwrap().to_vec());
                    prop_assert!(!before.contains_key(copy_id), "conflict copy overwrote a node");
                }
                if let OpOutcome::Replaced { id, .. } = &out {
                    // A replacement of a file only happens when rule 1 allows it.
                    let old = &before[id];
                    let Some(op::Kind::Put(p)) = &op.kind else { unreachable!() };
                    prop_assert!(
                        p.base_seq == old.seq
                            || old.kind == NodeKind::Dir
                            || old.content_hash() == p.file.as_ref().map(|f| f.content_hash.as_slice())
                    );
                }
                // No node ever disappears.
                for id in before.keys() {
                    prop_assert!(s.get(id).unwrap().is_some());
                }
            }
        }
        for (copy_id, hash) in &copies {
            let copy = s.get(copy_id).unwrap().unwrap();
            prop_assert_eq!(copy.content_hash(), Some(hash.as_slice()));
        }
    }
}

/// Two devices write the same file concurrently; both hashes are in the index afterwards, and
/// the conflict copy is visible next to the node.
#[test]
fn concurrent_writes_both_reachable() {
    let mk = |hash: u8, base: u64| {
        Op::put(PutNode {
            id: vec![1; 16],
            parent_id: vec![0; 16],
            name: "p.jpg".into(),
            kind: 2,
            mtime_ms: 0,
            base_seq: base,
            file: Some(FileInfo {
                format_version: 0,
                key_slots: Vec::new(),
                chunk_key_slots: Vec::new(),
                size: 1,
                content_hash: vec![hash; 32],
                file_key: vec![0; 32],
                chunk_size: CS,
                chunk_ids: vec![0; 32],
                thumb: None,
                media: None,
             chunk_lengths: Vec::new() }),
        })
    };
    let (s, _) = run(&[vec![mk(1, 0)], vec![mk(2, 1)], vec![mk(3, 1)]]);
    let visible: Vec<_> = s
        .nodes()
        .filter(|n| is_visible(&s, &n.id).unwrap())
        .collect();
    let hashes: HashSet<u8> = visible
        .iter()
        .map(|n| n.content_hash().unwrap()[0])
        .collect();
    assert_eq!(hashes, HashSet::from([2, 3]));
}
