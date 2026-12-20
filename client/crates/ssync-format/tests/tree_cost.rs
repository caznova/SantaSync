//! Count point reads rather than impose a machine-dependent timing requirement.
use std::{cell::Cell, convert::Infallible};

use ssync_format::{
    Id, LogRecord, MemoryStore, Node, NodeKind, NodeStore, Op, PutNode, ROOT_ID, apply_record,
    index::OpOutcome, is_visible,
};

#[derive(Default)]
struct CountReads {
    nodes: MemoryStore,
    reads: Cell<usize>,
}

impl NodeStore for CountReads {
    type Error = Infallible;
    fn get(&self, id: &Id) -> Result<Option<Node>, Infallible> {
        self.reads.set(self.reads.get() + 1);
        self.nodes.get(id)
    }
    fn put(&mut self, n: Node) -> Result<(), Infallible> {
        self.nodes.put(n)
    }
}

#[test]
fn parent_first_folder_creation_reuses_validated_paths() {
    let mut store = CountReads::default();
    let mut parent = ROOT_ID;
    let mut r = LogRecord {
        device_id: vec![42; 16],
        device_counter: 1,
        ..Default::default()
    };
    for i in 1..=64 {
        let id = [i; 16];
        r.ops.push(Op::put(PutNode {
            id: id.to_vec(),
            parent_id: parent.to_vec(),
            name: "d".into(),
            kind: NodeKind::Dir as i32,
            ..Default::default()
        }));
        parent = id;
    }
    let outcomes = apply_record(&mut store, 1, &r).unwrap();
    assert_eq!(outcomes.len(), r.ops.len());
    assert!(outcomes.iter().all(|o| matches!(
        o,
        OpOutcome::Created {
            reparented_to_root: false,
            ..
        }
    )));
    assert!(is_visible(&store.nodes, &parent).unwrap());
    // Each parent was just created in this record. Allow several reads per op,
    // but not rereading all of the already checked ancestors for every insert.
    let n = r.ops.len();
    assert!(
        store.reads.get() <= 4 * n,
        "{n} new folders required {} reads",
        store.reads.get()
    );
}

#[test]
fn thousand_file_creates_under_distinct_parents_at_depth_30() {
    // 29 shared directories, then a separate containing folder for each photo.
    let mut store = CountReads::default();
    let dir = |n: u128, parent: u128| {
        Op::put(PutNode {
            id: n.to_be_bytes().to_vec(),
            parent_id: parent.to_be_bytes().to_vec(),
            name: "folder".into(),
            kind: NodeKind::Dir as i32,
            ..Default::default()
        })
    };
    let record = |ops| LogRecord {
        device_id: vec![42; 16],
        ops,
        ..Default::default()
    };
    let leaves = 30..1030;
    apply_record(
        &mut store,
        1,
        &record((1..30).map(|n| dir(n, n - 1)).collect()),
    )
    .unwrap();
    apply_record(
        &mut store,
        2,
        &record(leaves.clone().map(|n| dir(n, 29)).collect()),
    )
    .unwrap();
    let photos = record(
        leaves
            .clone()
            .map(|n| {
                Op::put(PutNode {
                    id: (n + 1000u128).to_be_bytes().to_vec(),
                    parent_id: n.to_be_bytes().to_vec(),
                    name: "photo".into(),
                    kind: NodeKind::File as i32,
                    file: Some(ssync_format::record::FileInfo {
                        format_version: 0,
                        key_slots: Vec::new(),
                        chunk_key_slots: Vec::new(),
                        size: 0,
                        content_hash: vec![1; 32],
                        file_key: vec![2; 32],
                        chunk_size: 4_194_304,
                        chunk_ids: vec![],
                        thumb: None,
                        media: None,
                     chunk_lengths: Vec::new() }),
                    ..Default::default()
                })
            })
            .collect(),
    );
    store.reads.set(0);
    let outcomes = apply_record(&mut store, 3, &photos).unwrap();
    assert_eq!(outcomes.len(), 1000);
    for (n, outcome) in leaves.zip(outcomes) {
        let id = (n + 1000).to_be_bytes();
        assert_eq!(
            outcome,
            OpOutcome::Created {
                id,
                reparented_to_root: false
            }
        );
        assert_eq!(
            store.nodes.get(&id).unwrap().unwrap().parent_id,
            n.to_be_bytes()
        );
    }
    // One existence lookup per photo plus one read per distinct directory, total.
    assert!(
        store.reads.get() <= 2029,
        "{} store reads",
        store.reads.get()
    );
}

#[test]
fn creates_under_existing_folders_reuse_their_common_path() {
    use ssync_format::record::FileInfo;

    let mut store = CountReads::default();
    let mut folders = LogRecord {
        device_id: vec![42; 16],
        device_counter: 1,
        ..Default::default()
    };
    let mut files = LogRecord {
        device_id: folders.device_id.clone(),
        device_counter: 2,
        ..Default::default()
    };
    for i in 1..=64u8 {
        folders.ops.push(Op::put(PutNode {
            id: vec![i; 16],
            parent_id: vec![i - 1; 16],
            name: "folder".into(),
            kind: NodeKind::Dir as i32,
            ..Default::default()
        }));
        files.ops.push(Op::put(PutNode {
            id: vec![i + 64; 16],
            parent_id: vec![i; 16],
            name: "photo".into(),
            kind: NodeKind::File as i32,
            file: Some(FileInfo {
                format_version: 0,
                key_slots: Vec::new(),
                chunk_key_slots: Vec::new(),
                size: 1,
                chunk_size: 4_194_304,
                content_hash: vec![1; 32],
                file_key: vec![i; 32],
                chunk_ids: vec![i; 32],
                thumb: None,
                media: None,
             chunk_lengths: Vec::new() }),
            ..Default::default()
        }));
    }
    apply_record(&mut store, 1, &folders).unwrap();
    store.reads.set(0);
    apply_record(&mut store, 2, &files).unwrap();
    let n = files.ops.len();
    for i in 1..=64u8 {
        let photo = store.nodes.get(&[i + 64; 16]).unwrap().unwrap();
        assert_eq!(photo.parent_id, [i; 16]);
    }
    assert!(
        store.reads.get() <= 4 * n,
        "{n} files required {} reads",
        store.reads.get()
    );
}
