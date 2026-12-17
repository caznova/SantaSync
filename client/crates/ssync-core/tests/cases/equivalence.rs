use super::*;
use caseless::Caseless;
use fmt::index::{MemoryStore, OpOutcome};
use rusqlite::params;
use std::collections::HashMap;
use unicode_normalization::UnicodeNormalization;

/// Compare the *stored* table, not a sample of visible nodes through the public API.
/// Include same-record dependencies, duplicates, stale writes, tombstones and hidden children.
#[test]
fn mixed_log_matches_format_reducer_and_file_sources() {
    let (f, v) = Fixture::configured();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let first = f.info(b"first", None);
    let mut second = f.info(b"second", Some(JPEG));
    second.media = Some(fmt::record::Media {
        mime: "image/jpeg".into(),
        width: 7,
        height: 3,
        taken_at_ms: -8,
        duration_ms: u64::MAX,
    });
    let mut reference = MemoryStore::new();
    let mut sources = HashMap::new();
    let mut append = |ops: Vec<Op>| {
        let seq = f.append_from_peer(ops.clone());
        for (i, op) in ops.iter().enumerate() {
            let outcome = fmt::apply_op(&mut reference, seq, op).unwrap();
            if let OpOutcome::Conflict { id, copy_id, .. } = outcome {
                sources.insert(copy_id, sources[&id]);
            }
            if let Some(fmt::record::op::Kind::Put(p)) = &op.kind
                && p.file.is_some()
                && !matches!(outcome, OpOutcome::Invalid(_))
            {
                sources.insert(fmt::Id::try_from(p.id.as_slice()).unwrap(), (seq, i));
            }
        }
    };
    let mut tree = vec![
        dir(1, 0, "photos"),
        dir(2, 1, "old"),
        dir(3, 2, "young"),
        dir(4, 5, "forward parent"),
        dir(5, 4, "later"),
        file(6, 6, "self parent", first.clone()),
        dir(7, 6, "file parent"),
        dir(8, 3, "invalid/name"),
    ];
    tree.extend((9..32).map(|i| dir(i, i - 1, "nested")));
    append(tree);
    for batch in 0..4 {
        append(
            (0..750)
                .map(|i| {
                    let n = 100 + batch * 750 + i;
                    let mut op = file(
                        n,
                        1 + n % 3,
                        &format!("Album {}.jpg", n % 140),
                        first.clone(),
                    );
                    edit(&mut op).mtime_ms = -(n as i64);
                    op
                })
                .collect(),
        );
    }
    append(
        (100..800)
            .map(|n| match n % 7 {
                0 => Op::remove(id(n), 2),                      // current
                1 => Op::remove(id(n), 99),                     // stale
                2 => dir(n, 0, "wrong kind"),                   // invalid
                3 => file(n, n, "self", first.clone()),         // reparent to root
                4 => file(n, 99999, "missing", second.clone()), // conflict
                5 => file(n, 101, "file parent", first.clone()),
                _ => file(n, 3, "renamed", first.clone()),
            })
            .collect(),
    );
    append(vec![
        dir(1, 3, "cycle"),
        Op::remove(id(2), 1),
        file(101, 2, "v2", second.clone()),
        file(101, 3, "v3", first),
        file(101, 2, "v4", second),
    ]);
    let sync = v.sync_now().unwrap();
    assert_eq!(
        (sync.head_seq, sync.applied_records, sync.rejected_records),
        (7, 7, 0)
    );

    let mut groups: HashMap<_, Vec<_>> = HashMap::new();
    for n in reference.nodes().filter(|n| !n.removed) {
        groups.entry(n.parent_id).or_default().push(n.clone());
    }
    let displays: HashMap<_, _> = groups
        .values()
        .flat_map(|siblings| {
            siblings
                .iter()
                .map(|n| n.id)
                .zip(fmt::index::display_names(siblings))
        })
        .collect();
    let mut db = f.db();
    let tx = db.transaction().unwrap();
    // Ask FTS5 to compare its postings with the external content table as well.
    tx.execute_batch(
        "INSERT INTO names(names,rank) VALUES('integrity-check',1);
        CREATE TEMP TABLE expected AS SELECT * FROM nodes LIMIT 0;
        CREATE TEMP TABLE expected_chunks AS SELECT * FROM chunks LIMIT 0;",
    )
    .unwrap();
    let mut insert = tx
        .prepare("INSERT INTO expected VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
        .unwrap();
    let mut chunk = tx
        .prepare("INSERT INTO expected_chunks VALUES (?,?,?,?)")
        .unwrap();
    for n in reference.nodes() {
        if let Some(f) = n.file.as_ref() {
            for i in 0..f.chunk_id_count() {
                let i = i as u64;
                chunk
                    .execute(params![
                        n.id,
                        i,
                        f.chunk_id(i).unwrap(),
                        fmt::chunk_len(f.size, f.chunk_size, i).unwrap()
                    ])
                    .unwrap();
            }
        }
        let file = n.file.as_ref();
        let media = file.and_then(|f| f.media.as_ref());
        let source = sources.get(&n.id);
        let folded: String = n.name.nfc().default_case_fold().nfc().collect();
        insert
            .execute(params![
                n.id,
                n.parent_id,
                n.name,
                displays.get(&n.id).unwrap_or(&n.name),
                folded,
                n.kind as i32,
                n.mtime_ms,
                n.seq,
                n.created_seq,
                n.removed,
                fmt::is_visible(&reference, &n.id).unwrap(),
                true,
                source.map(|s| s.0),
                source.map(|s| s.1),
                file.map_or(0, |f| f.size),
                media.map_or("", |m| &m.mime),
                media.map_or(0, |m| m.width),
                media.map_or(0, |m| m.height),
                media.map_or(0, |m| m.duration_ms) as i64,
                media.map_or(0, |m| m.taken_at_ms),
                file.and_then(|f| f.thumb.as_ref()).map(|t| &t.blob_id),
                0,
            ])
            .unwrap();
    }
    for (left, right, id) in [
        ("nodes", "expected", "id"),
        ("expected", "nodes", "id"),
        ("chunks", "expected_chunks", "node"),
        ("expected_chunks", "chunks", "node"),
    ] {
        let diff = format!(
            "SELECT hex({id}) FROM (SELECT * FROM {left} EXCEPT SELECT * FROM {right}) LIMIT 5"
        );
        let ids: Vec<String> = tx
            .prepare(&diff)
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(ids.is_empty(), "{left} rows missing from {right}: {ids:?}");
    }
}

#[test]
fn failed_cursor_write_rolls_back_batch_and_retry_counts_cached_chunks_once() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"shared", None);
    f.append(vec![dir(1, 0, "hidden"), file(2, 0, "local", info.clone())]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    assert_eq!(v.read_file(text(2), 0, 6).unwrap(), b"shared");
    f.append(vec![Op::remove(id(1), 1)]);
    v.sync_now().unwrap();
    let session = v.export_session_key().unwrap();
    let mut ops = vec![dir(3, 1, "child")];
    ops.extend((4..104).map(|n| file(n, 3, "twin", info.clone())));
    f.append(ops);
    let db = f.db();
    db.execute_batch(
        "CREATE TRIGGER abort_cursor BEFORE UPDATE OF cursor ON config
        BEGIN SELECT RAISE(ABORT,'after batch'); END",
    )
    .unwrap();
    assert!(matches!(v.sync_now(), Err(ssync_core::SsyncError::Io(_))));
    drop(v);
    for (sql, expected) in [
        ("SELECT cursor FROM config", 2),
        ("SELECT count(*) FROM seen", 2),
        ("SELECT count(*) FROM nodes", 2),
        ("SELECT count(*) FROM chunks", 1),
    ] {
        assert_eq!(
            db.query_row(sql, [], |r| r.get::<_, u64>(0)).unwrap(),
            expected
        );
    }
    db.execute_batch("DROP TRIGGER abort_cursor").unwrap();
    let v = f.open();
    v.unlock_with_session_key(session).unwrap();
    assert_eq!(v.sync_now().unwrap().applied_records, 1);
    assert_eq!(v.sync_now().unwrap().applied_records, 0);
    let files: u64 = db.query_row("SELECT count(*) FROM nodes WHERE kind=2 AND visible=0 AND covered=1 AND local_bytes=6 AND src=3", [], |r| r.get(0)).unwrap();
    assert_eq!(files, 100);
    f.append(vec![dir(1, 0, "restored")]);
    v.sync_now().unwrap();
    let n = v.get_node(text(103)).unwrap();
    assert_eq!(n.display_name, "twin (100)");
    assert_eq!(n.local, ssync_core::LocalState::Full);
    assert_eq!(n.pin, ssync_core::PinState::Inherited);
}
