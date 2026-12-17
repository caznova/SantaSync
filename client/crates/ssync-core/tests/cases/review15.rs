use super::*;

#[test]
fn pin_budget_counts_a_complete_http_body_even_when_its_hash_is_wrong() {
    pin_wrong_body(false, false);
}

#[test]
fn retry_remote_counts_a_complete_bad_body_against_the_pin_budget() {
    pin_wrong_body(true, false);
}

#[test]
fn bad_thumbnail_spends_its_actual_body_length_without_a_size_in_the_index() {
    pin_wrong_body(true, true);
}

fn pin_wrong_body(retry: bool, thumb: bool) {
    use axum::{body::Body, response::Response};
    use ssync_testserver::{TEST_TOKEN, TestServer};
    let f = Fixture::new();
    let peer = TestServer::with_store(TEST_TOKEN, f.remote.clone()).unwrap();
    let http = ssync_net::HttpRemote::new(peer.url(), TEST_TOKEN).unwrap();
    let v = if retry {
        f.open_remote(ssync_net::RetryRemote::new(http))
    } else {
        f.open_remote(http)
    };
    v.configure(peer.url().into(), TEST_TOKEN.into(), "dev".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let (info, id) = if thumb {
        let info = f.info(b"", Some(b"thumb"));
        let id = info
            .thumb
            .as_ref()
            .unwrap()
            .blob_id
            .as_slice()
            .try_into()
            .unwrap();
        (info, id)
    } else {
        let info = f.info(b"a", None);
        let id = info.chunk_id(0).unwrap();
        (info, id)
    };
    f.append(vec![
        file(1, 0, "a", info),
        file(2, 0, "b", f.info(b"bb", None)),
    ]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let mut damaged = f.remote.get_blob(&id).unwrap();
    if retry {
        // Even for a chunk, the expected ciphertext size isn't what arrived.
        damaged.extend_from_slice(b"excess");
    }
    let spent = damaged.len() as u64;
    damaged[0] ^= 1;
    peer.reply_once(
        Response::builder()
            .header("content-type", "application/octet-stream")
            .header("content-length", spent)
            .header("etag", format!("\"{}\"", hex::encode(id)))
            .header("accept-ranges", "bytes")
            .body(Body::from(damaged))
            .unwrap(),
    );
    let p = v.pin_download_step(1).unwrap();
    assert_eq!(
        (p.failed_files, p.downloaded_bytes, p.remaining_files),
        (1, spent, 2),
        "received complete bad body; second pinned file is outside the remaining budget"
    );
}

#[test]
fn partial_checkpoint_keeps_the_wal_commit_and_idle_unlocks_do_not_grow_it() {
    use std::fs;
    let (f, v) = Fixture::configured();
    f.append((1..=256).map(|i| dir(i, 0, &format!("name-{i}"))).collect());
    v.sync_now().unwrap();
    v.set_pinned(text(88), true).unwrap();
    v.lock().unwrap();
    let src = f.tmp.path().join("data");
    let old = fs::read(src.join("store.db")).unwrap();
    let wal = fs::read(src.join("store.db-wal")).unwrap();
    let key = || SECRETS.1.as_bytes().to_vec();
    v.unlock_with_session_key(key()).unwrap();
    v.lock().unwrap();
    let full = fs::read(src.join("store.db")).unwrap();
    let page = 16384;
    assert!(full.len() > old.len());
    // Representative durable page cuts: no backfill, one page, multiple,
    // all with WAL intact, then the checkpoint's final truncate. No -shm:
    // recovery must reconstruct the WAL index rather than reuse the live one.
    for (n, wal_file) in [
        (0, wal.as_slice()),
        (1, &wal),
        (full.len() / page / 2, &wal),
        (full.len() / page, &wal),
        (full.len() / page, &[][..]),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        let mut main = old.clone();
        main.resize(main.len().max(n * page), 0);
        main[..n * page].copy_from_slice(&full[..n * page]);
        fs::copy(src.join("header"), dest.join("header")).unwrap();
        fs::write(dest.join("store.db"), main).unwrap();
        fs::write(dest.join("store.db-wal"), wal_file).unwrap();
        let path = dest.display().to_string();
        let recovered = Vault::open(path.clone(), path).unwrap();
        recovered.unlock_with_session_key(key()).unwrap();
        assert_eq!(recovered.child_count(ROOT_ID.into()).unwrap(), 256);
        assert_eq!(recovered.pin_count().unwrap(), 1);
        assert_eq!(recovered.get_node(text(88)).unwrap().name, "name-88");
    }
    let bytes = || {
        src.join("store.db-wal")
            .metadata()
            .map(|m| m.len())
            .unwrap_or(0)
    };
    let start = bytes();
    for _ in 0..32 {
        v.unlock_with_session_key(key()).unwrap();
        v.lock().unwrap();
        assert!(bytes() <= start + page as u64 + 32 + 24);
    }
    eprintln!("idle cycles: start WAL={start}, final WAL={}", bytes());
}

#[test]
fn playback_does_not_append_forever_after_a_large_wal_snapshot_ends() {
    let (f, v) = Fixture::configured();
    f.append(vec![file(1, 0, "image", f.info(b"ok", None))]);
    v.sync_now().unwrap();
    let r = v.open_file(text(1)).unwrap();
    assert_eq!(r.read(0, 1).unwrap(), b"o");
    let wal = f.tmp.path().join("data/store.db-wal");
    let len = || wal.metadata().unwrap().len();
    // Same read mark as a descheduled query. No external writer.
    let snapshot = f.db();
    snapshot
        .execute_batch("BEGIN; SELECT cursor FROM config")
        .unwrap();
    for _ in 0..1200 {
        assert_eq!(r.read(0, 1).unwrap(), b"o");
        if len() > 32 * 1024 * 1024 {
            break;
        }
    }
    assert!(len() > 32 * 1024 * 1024);
    drop(snapshot);
    let before = len();
    for _ in 0..1200 {
        assert_eq!(r.read(0, 1).unwrap(), b"o");
    }
    let after = len();
    assert!(
        after <= before + 16 * 1024 * 1024,
        "after reader left: WAL grew {before} -> {after} on hits alone"
    );
}
