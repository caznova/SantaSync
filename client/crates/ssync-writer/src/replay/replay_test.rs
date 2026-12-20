use super::*;
use ssync_format::{
    LogRecord, MemoryStore, Op, PutNode, ROOT_ID, apply_record,
    index::{OpOutcome, conflict_id},
};

fn digest(hash: u8) -> FileInfo {
    let mut file = FileInfo::default();
    file.content_hash.extend_from_slice(&[hash; 32]);
    file
}

fn info(hash: u8) -> FileInfo {
    FileInfo {
        size: 1,
        content_hash: vec![hash; 32],
        file_key: vec![4; 32],
        chunk_size: 4 << 20,
        chunk_ids: vec![5; 32],
        thumb: None,
        media: None,
        format_version: 0,
        key_slots: Vec::new(),
        chunk_key_slots: Vec::new(),
        chunk_lengths: Vec::new(),
    }
}

fn record(ops: Vec<Op>) -> LogRecord {
    LogRecord {
        device_id: vec![1; 16],
        ops,
        ..Default::default()
    }
}

fn node(id: Id, parent: Id, name: &str, hash: Option<u8>, created: u64, removed: bool) -> Node {
    Node {
        id,
        parent_id: parent,
        name: name.into(),
        kind: if hash.is_some() {
            NodeKind::File
        } else {
            NodeKind::Dir
        },
        mtime_ms: 0,
        file: hash.map(digest),
        seq: created,
        created_seq: created,
        removed,
    }
}

// One deterministic synthetic run over the scratch store and the in-memory test store:
// the real reducer's conflict rule, mint-uniqueness, the exact names projection and the
// no-plaintext guarantee all hold without a transport or a listener.
#[test]
fn synthetic_disk_replay_store_semantics_exact() {
    let dir = tempfile::tempdir().unwrap();
    let key = LocalKey::from_bytes(&[7; 32]);
    let mut store = ReplayStore::open(dir.path(), &key).unwrap();
    let mut mem = MemoryStore::new();

    let parent: Id = [1; 16];
    let file_id: Id = [2; 16];
    let copy_id = conflict_id(&file_id, 2);
    let cases = [
        (
            1,
            record(vec![Op::put(PutNode {
                id: parent.to_vec(),
                parent_id: ROOT_ID.to_vec(),
                name: "d".into(),
                kind: NodeKind::Dir as i32,
                ..Default::default()
            })]),
            vec![OpOutcome::Created {
                id: parent,
                reparented_to_root: false,
            }],
        ),
        (
            2,
            record(vec![Op::put(PutNode {
                id: file_id.to_vec(),
                parent_id: parent.to_vec(),
                name: "photo.jpg".into(),
                kind: NodeKind::File as i32,
                base_seq: 0,
                file: Some(info(7)),
                ..Default::default()
            })]),
            vec![OpOutcome::Created {
                id: file_id,
                reparented_to_root: false,
            }],
        ),
        (
            3,
            record(vec![Op::put(PutNode {
                id: file_id.to_vec(),
                parent_id: parent.to_vec(),
                name: "photo.jpg".into(),
                kind: NodeKind::File as i32,
                base_seq: 0,
                file: Some(info(8)),
                ..Default::default()
            })]),
            vec![OpOutcome::Conflict {
                id: file_id,
                copy_id,
                reparented_to_root: false,
            }],
        ),
        (
            4,
            record(vec![Op::put(PutNode {
                id: file_id.to_vec(),
                parent_id: parent.to_vec(),
                name: "photo.jpg".into(),
                kind: NodeKind::File as i32,
                base_seq: 3,
                file: Some(info(8)),
                ..Default::default()
            })]),
            vec![OpOutcome::Replaced {
                id: file_id,
                reparented_to_root: false,
            }],
        ),
        (
            5,
            record(vec![Op::put(PutNode {
                id: file_id.to_vec(),
                parent_id: parent.to_vec(),
                name: "photo.jpg".into(),
                kind: NodeKind::File as i32,
                base_seq: 4,
                file: Some(info(9)),
                ..Default::default()
            })]),
            vec![OpOutcome::Replaced {
                id: file_id,
                reparented_to_root: false,
            }],
        ),
        (
            6,
            record(vec![Op::remove(file_id, 5)]),
            vec![OpOutcome::Removed { id: file_id }],
        ),
    ];
    for (seq, record, expected) in cases {
        let outcomes = apply_record(&mut store, seq, &record).unwrap();
        assert_eq!(outcomes, expected, "seq {seq}");
        let reference = apply_record(&mut mem, seq, &record).unwrap();
        assert_eq!(reference, expected, "reference seq {seq}");
    }
    assert_eq!(
        store.get(&file_id).unwrap(),
        Some(Node {
            id: file_id,
            parent_id: parent,
            name: "photo.jpg".into(),
            kind: NodeKind::File,
            mtime_ms: 0,
            file: Some(digest(9)),
            seq: 6,
            created_seq: 2,
            removed: true,
        })
    );
    assert_eq!(
        store.get(&copy_id).unwrap(),
        Some(Node {
            id: copy_id,
            parent_id: parent,
            name: "photo (conflict 2).jpg".into(),
            kind: NodeKind::File,
            mtime_ms: 0,
            file: Some(digest(7)),
            seq: 3,
            created_seq: 3,
            removed: false,
        })
    );

    // Collision detection: every replayed id (visible, removed or copied) stays taken, and
    // a claimed id is never handed out twice in one run.
    assert!(!store.claim(parent).unwrap());
    assert!(!store.claim(file_id).unwrap());
    assert!(!store.claim(copy_id).unwrap());
    let fresh: Id = [42; 16];
    assert!(store.claim(fresh).unwrap());
    assert!(!store.claim(fresh).unwrap());

    // The names projection is exact: namesake ranks, display-name ambiguity, suffix bases,
    // and exclusion of removed nodes and files outside the requested bases.
    let mut names = ReplayStore::memory().unwrap();
    for n in [
        node([10; 16], parent, "sub", None, 10, false),
        node([11; 16], parent, "sub", None, 11, false),
        node([12; 16], parent, "photo.jpg", Some(1), 20, false),
        node([13; 16], parent, "photo.jpg", Some(2), 21, false),
        node([14; 16], parent, "z.bin", Some(3), 22, false),
        node([15; 16], parent, "sub", None, 12, true),
        node([16; 16], ROOT_ID, "a", None, 30, false),
        node([17; 16], ROOT_ID, "a", None, 31, false),
        node([18; 16], ROOT_ID, "a (2)", None, 29, false),
    ] {
        names.put(n).unwrap();
    }
    let out = names
        .names(&["photo.jpg".into(), "photo.jpg (2)".into(), "a (2)".into()])
        .unwrap();
    assert_eq!(
        out.folders,
        HashMap::<(Id, String), Id>::from([
            ((parent, "sub".into()), [10; 16]),
            ((ROOT_ID, "a".into()), [16; 16]),
            ((ROOT_ID, "a (2)".into()), [18; 16]),
        ])
    );
    assert_eq!(
        out.namesakes,
        HashMap::<(Id, String), Vec<Id>>::from([
            ((parent, "sub".into()), vec![[11; 16]]),
            ((ROOT_ID, "a".into()), vec![[17; 16]]),
        ])
    );
    assert_eq!(
        out.requested,
        HashMap::<(Id, String), Target>::from([
            ((parent, "photo.jpg".into()), Target::File),
            ((parent, "photo.jpg (2)".into()), Target::File),
            ((ROOT_ID, "a (2)".into()), Target::Ambiguous),
        ])
    );

    // No plaintext on disk: the scratch is SQLCipher and no name reaches the raw bytes.
    let raw = std::fs::read(dir.path().join(crate::state::REPLAY_NAME)).unwrap();
    assert!(!raw.is_empty());
    for needle in [
        &b"photo.jpg"[..],
        &b"photo (conflict 2).jpg"[..],
        &b"SELECT parent,name"[..],
    ] {
        assert!(
            !raw.windows(needle.len()).any(|w| w == needle),
            "plaintext {:?} in scratch",
            String::from_utf8_lossy(needle)
        );
    }
    drop(store);
    assert!(!dir.path().join(crate::state::REPLAY_NAME).exists());
}

#[test]
fn records_index_keeps_full_u64_seq() {
    let mut store = ReplayStore::memory().unwrap();
    let records = store.records();
    let top = 1u64 << 63;
    assert!(store.record(u64::MAX, [1; 16]).unwrap());
    assert!(store.record(top, [2; 16]).unwrap());
    assert!(!store.record(u64::MAX, [3; 16]).unwrap());
    assert_eq!(records.get(u64::MAX).unwrap(), Some([1; 16]));
    assert_eq!(records.get(top).unwrap(), Some([2; 16]));
    assert_eq!(records.get(top + 1).unwrap(), None);
}
