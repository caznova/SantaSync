use super::*;
use ssync_core::SsyncError;
use std::io::{Read, Seek, SeekFrom, Write};

#[test]
fn old_reader_hit_does_not_reclassify_the_current_thumbnail_reference() {
    let (f, v) = Fixture::configured();
    let old = f.info(b"a", None);
    let chunk = old.chunk_ids.clone();
    let first = f.append(vec![file(1, 0, "photo", old)]);
    v.sync_now().unwrap();
    let reader = v.open_file(text(1)).unwrap();
    assert_eq!(reader.read(0, 1).unwrap(), b"a");
    // The new thumbnail is bad in its own context, but the record is valid
    // and browsing/stats do not decrypt it. No current chunk refers to it.
    let mut new = f.info(b"b", Some(JPEG));
    new.thumb.as_mut().unwrap().blob_id = chunk;
    let mut replace = file(1, 0, "photo", new);
    edit(&mut replace).base_seq = first;
    f.append(vec![replace]);
    v.sync_now().unwrap();
    let stats = || {
        let s = v.storage_stats().unwrap();
        (s.cache_bytes, s.thumb_bytes)
    };
    let last_use = || {
        f.db()
            .query_row("SELECT used FROM local", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let original_use = last_use();
    let before = stats();
    assert_eq!(before, (0, 42));
    assert_eq!(reader.read(0, 1).unwrap(), b"a");
    assert_eq!(
        last_use(),
        original_use,
        "obsolete playback changes today's LRU"
    );
    assert_eq!(
        stats(),
        before,
        "a fixed reader should update LRU, not change the current reference class"
    );
}

#[test]
fn finding_one_missing_chunk_does_not_rescan_the_downloaded_prefix() {
    use rusqlite::{StatementStatus, params};
    let (f, _v) = Fixture::configured();
    let mut db = f.db();
    let mut steps = vec![];
    // Isolate the catalogue query, not transport/verification latency. Same
    // schema, distinct blob ids, one outstanding chunk independent of size.
    for (node, count) in [(1, 256), (2, 8192)] {
        let tx = db.transaction().unwrap();
        for i in 0..count {
            let mut blob = [0u8; 32];
            blob[..16].copy_from_slice(&id(node));
            blob[16..].copy_from_slice(&id(i));
            tx.prepare_cached("INSERT INTO chunks VALUES(?,?,?,65536)")
                .unwrap()
                .execute(params![id(node), i, blob])
                .unwrap();
            if i + 1 < count {
                tx.prepare_cached("INSERT INTO local(blob,bytes,thumb,used) VALUES(?,65577,0,?)")
                    .unwrap()
                    .execute(params![blob, i + 1])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
        let mut q = db
            .prepare(include_str!("../../src/missing_chunks.sql"))
            .unwrap();
        assert_eq!(
            q.query_row(params![id(node), 0], |r| r.get::<_, u64>(0))
                .unwrap(),
            count - 1
        );
        steps.push(q.get_status(StatementStatus::VmStep));
    }
    assert!(
        steps[1] < 4 * steps[0],
        "one missing chunk after 255 / 8191 local chunks: {steps:?} VM steps"
    );
}

#[test]
#[ignore = "100,000 explicit tied-name pins; release-mode rank/select measurement"]
fn deep_page_in_equal_thai_display_names() {
    use rusqlite::{StatementStatus, params};
    use std::{process::Command, time::Instant};
    let (f, v) = Fixture::configured();
    // The same display name under distinct parents. Seed exact settled pin
    // rows in bulk to avoid measuring 100,000 separate user-toggle commits.
    for batch in 0..200 {
        let mut ops = Vec::new();
        for i in 1..=500 {
            let n = batch * 500 + i;
            ops.push(dir(n, 0, &format!("album-{n}")));
            ops.push(dir(100_000 + n, n, "ภาพ"));
        }
        f.append(ops);
    }
    v.sync_now().unwrap();
    let db = f.db();
    db.execute(
        "INSERT INTO pins(id, display) SELECT id,display FROM nodes WHERE name=?",
        ["ภาพ"],
    )
    .unwrap();
    db.execute("UPDATE nodes SET covered=1 WHERE name=?", ["ภาพ"])
        .unwrap();
    v.sync_now().unwrap(); // flush queued rank changes
    assert!(Command::new("uptime").status().unwrap().success());
    let start = Instant::now();
    assert_eq!(v.pin_count().unwrap(), 100_000);
    let p = v.list_pins(99_999, 1).unwrap();
    eprintln!("count + last tied-name pin: {:?}", start.elapsed());
    assert!(Command::new("uptime").status().unwrap().success());
    assert_eq!(p[0].node.id, text(200_000));
    // Instrument the actual range query after rank::at has already supplied
    // the answer. A lower-bound seek must use the id as well as the name.
    let mut q = db.prepare("SELECT id,files,bytes,full,local FROM pins WHERE visible=1 AND (display,id)>=(SELECT display,id FROM pins WHERE id=?) ORDER BY display,id LIMIT ?").unwrap();
    assert_eq!(
        q.query_row(params![id(200_000), 1], |r| r.get::<_, fmt::Id>(0))
            .unwrap(),
        id(200_000)
    );
    let steps = q.get_status(StatementStatus::VmStep);
    eprintln!("last tied pin: {steps} range-query VM steps");
    assert!(steps < 4096, "deep page walked the tied prefix");
}

#[test]
#[ignore = "release-mode WAL sampling during one multi-page first sync"]
fn wal_at_half_million_first_sync_boundaries() {
    measure_wal(false)
}
#[test]
#[ignore = "500,000-node first sync with overlapping independent readers"]
fn wal_at_half_million_with_readers() {
    measure_wal(true)
}
fn measure_wal(with_readers: bool) {
    use std::{fs, sync::Mutex};
    let f = Fixture::new();
    let wal = f.tmp.path().join("data/store.db-wal");
    let samples = std::sync::Arc::new(Mutex::new(Vec::new()));
    let seen = samples.clone();
    let v = f.open_remote(tap::Tap::new(f.remote.clone(), move |kind| {
        if kind == ssync_net::CallKind::ReadLog {
            seen.lock()
                .unwrap()
                .push(fs::metadata(&wal).map_or(0, |m| m.len()));
        }
    }));
    v.configure(URL.into(), TOKEN.into(), "test".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let empty = f.info(b"", None);
    // Many small honest pages. No other client reads the database, and each
    // end mark is released before the next GET callback samples the WAL.
    for batch in 0..4000 {
        f.append(
            (1..=125)
                .map(|i| {
                    let n = batch * 125 + i;
                    file(n, 0, &format!("photo-{n}"), empty.clone())
                })
                .collect(),
        );
    }
    let stop = std::sync::atomic::AtomicBool::new(false);
    let s = std::thread::scope(|scope| {
        if with_readers {
            for _ in 0..2 {
                scope.spawn(|| {
                    while !stop.load(std::sync::atomic::Ordering::Acquire) {
                        v.list_children(ROOT_ID.into(), ssync_core::SortKey::Name, false, 0, 10)
                            .unwrap();
                        std::thread::yield_now();
                    }
                });
            }
        }
        let result = v.sync_now();
        stop.store(true, std::sync::atomic::Ordering::Release);
        result.unwrap()
    });
    assert_eq!((s.applied_records, s.rejected_records), (4000, 0));
    let frames = samples.lock().unwrap();
    eprintln!(
        "WAL bytes before successive GET replies: {frames:?}; final WAL={}, db={}",
        fs::metadata(f.tmp.path().join("data/store.db-wal"))
            .unwrap()
            .len(),
        fs::metadata(f.tmp.path().join("data/store.db"))
            .unwrap()
            .len()
    );
    assert!(
        frames.iter().copied().max().unwrap_or_default() < 64 * 1024 * 1024,
        "WAL was not recycled between these pages"
    );
}

// No external read transaction or open SQL handle. Repeated updates to the
// same few pages should recycle WAL space once autocheckpoint has run.
#[test]
fn successive_pin_snapshots_recycle_the_wal() {
    let (f, v) = Fixture::configured();
    f.append(vec![dir(1, 0, "album")]);
    v.sync_now().unwrap();
    let wal = f.tmp.path().join("data/store.db-wal");
    let mut samples = Vec::new();
    for _ in 0..3 {
        for _ in 0..200 {
            v.set_pinned(text(1), true).unwrap();
            v.set_pinned(text(1), false).unwrap();
        }
        samples.push(wal.metadata().unwrap().len());
    }
    // Default SQLite autocheckpoint is 1000 frames, each 16KiB here.
    // Allow a second entire threshold for journal reuse and small transactions.
    assert!(
        samples[2] < 2 * 1000 * (16384 + 24),
        "WAL after 400/800/1200 small updates: {samples:?}"
    );
}

#[test]
fn damaged_store_page_is_not_a_skippable_pin_download_failure() {
    let (f, v) = Fixture::configured();
    f.append(vec![file(1, 0, "offline", f.info(b"photo", None))]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let key = v.export_session_key().unwrap();
    drop(v);
    let page: u64 = f
        .db()
        .query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name='seen'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    // Simulated media damage in the authenticated record-source table, not
    // the header or the remote. All database handles have been closed.
    {
        let mut db = std::fs::File::options()
            .read(true)
            .write(true)
            .open(f.tmp.path().join("data/store.db"))
            .unwrap();
        db.seek(SeekFrom::Start((page - 1) * 16384)).unwrap();
        let mut byte = [0];
        db.read_exact(&mut byte).unwrap();
        db.seek(SeekFrom::Current(-1)).unwrap();
        byte[0] ^= 1;
        db.write_all(&byte).unwrap();
        db.sync_all().unwrap();
    }
    let v = f.open();
    match v.unlock_with_session_key(key) {
        Err(SsyncError::Corrupt(_)) => return,
        other => other.unwrap(),
    }
    let result = v.pin_download_step(1024);
    let direct = v.open_file(text(1)).err();
    assert!(
        matches!(result, Err(SsyncError::Corrupt(_))),
        "pin step {result:?}, open_file {direct:?}"
    );
}
