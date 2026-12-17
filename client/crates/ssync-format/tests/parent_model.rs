//! Independent small-tree model for parent repair, removal and resurrection.
use proptest::prelude::*;
use ssync_format::{
    LogRecord, MemoryStore, NodeKind, NodeStore, Op, PutNode, apply_record, is_visible,
};

// None = never created. Only dirs can be written here. Id 9 is a missing parent;
// id 0 is implicit root. Walk the entire parent path; no rooted-directory cache.
#[derive(Clone, Copy)]
struct Dir {
    parent: u8,
    seq: u64,
    created: u64,
    removed: bool,
}

proptest! {
    #[test]
    fn batch_parent_and_visibility_match_naive_history(
        records in prop::collection::vec(prop::collection::vec((1u8..=8, 0u8..=9, 0u8..6), 1..10), 1..20)
    ) {
        let mut dirs: [Option<Dir>; 10] = [None; 10];
        let mut store = MemoryStore::new();
        for (pos, record) in records.into_iter().enumerate() {
            let seq = pos as u64 + 1;
            let mut ops = Vec::new();
            for (id, parent, action) in record {
                let old = dirs[id as usize];
                if action < 4 {
                    ops.push(Op::put(PutNode {
                        id: vec![id; 16], parent_id: vec![parent; 16],
                        kind: NodeKind::Dir as i32, name: "album".into(), ..Default::default()
                    }));
                    let mut cursor = parent;
                    let dest = loop {
                        if cursor == 0 { break parent; }
                        if cursor == id { break 0; }
                        match dirs[cursor as usize] {
                            Some(p) => cursor = p.parent,
                            None => break 0,
                        }
                    };
                    dirs[id as usize] = Some(Dir { parent: dest, seq, created: old.map_or(seq, |d| d.created), removed: false });
                } else {
                    let base = if action == 4 { old.map_or(0, |d| d.seq) } else { 0 };
                    ops.push(Op::remove([id; 16], base));
                    if let Some(d) = &mut dirs[id as usize] && base == d.seq {
                        d.removed = true;
                        d.seq = seq;
                    }
                }
            }
            apply_record(&mut store, seq, &LogRecord {
                device_id: vec![7; 16], device_counter: seq, ops, ..Default::default()
            }).unwrap();
            for id in 1u8..=8 {
                let got = store.get(&[id; 16]).unwrap();
                let expected = dirs[id as usize];
                prop_assert_eq!(got.as_ref().map(|n| (n.parent_id, n.seq, n.created_seq, n.removed)),
                    expected.map(|n| ([n.parent; 16], n.seq, n.created, n.removed)));
                let mut cursor = id;
                let visible = loop {
                    if cursor == 0 { break true; }
                    match dirs[cursor as usize] {
                        Some(n) if !n.removed => cursor = n.parent,
                        _ => break false,
                    }
                };
                prop_assert_eq!(is_visible(&store, &[id; 16]).unwrap(), visible);
            }
        }
    }
}
