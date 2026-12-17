use ssync_format::{MemoryStore, NodeKind, NodeStore, Op, PutNode, ROOT_ID, apply_op};

#[test]
fn stored_put_state_excludes_the_writers_base_seq() {
    let id = [1; 16];
    let initial = PutNode {
        id: id.to_vec(),
        parent_id: ROOT_ID.to_vec(),
        name: "Album".into(),
        kind: NodeKind::Dir as i32,
        ..Default::default()
    };
    let mut created = MemoryStore::new();
    apply_op(&mut created, 1, &Op::put(initial.clone())).unwrap();
    let state = |base_seq| {
        let mut s = created.clone();
        let renamed = PutNode {
            name: "Renamed".into(),
            base_seq,
            ..initial.clone()
        };
        apply_op(&mut s, 2, &Op::put(renamed)).unwrap();
        let node = s.get(&id).unwrap().unwrap();
        assert_eq!(node.seq, 2);
        assert_eq!(node.name, "Renamed");
        node
    };
    // Directories replace on either base. The base selects a rule, not stored provenance.
    assert_eq!(state(0), state(1));
}
