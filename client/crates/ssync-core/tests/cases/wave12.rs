use super::*;
use ssync_core::SsyncError;
use std::fs;

#[cfg(unix)]
#[test]
fn blob_operations_require_a_real_shard() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"local", None);
    let id = info.chunk_id(0).unwrap();
    f.append(vec![file(1, 0, "file", info)]);
    v.sync_now().unwrap();
    let path = f.blob_path(id);
    let private = tempfile::tempdir().unwrap();
    let entry = private.path().join(path.file_name().unwrap());
    std::os::unix::fs::symlink(private.path(), path.parent().unwrap()).unwrap();
    let read = || v.read_file(text(1), 0, 5);
    let gets = f.remote.call_count(ssync_net::CallKind::GetBlob);
    for contents in [Some(f.remote.get_blob(&id).unwrap()), Some(vec![0]), None] {
        if let Some(bytes) = &contents {
            fs::write(&entry, bytes).unwrap();
        } else {
            fs::remove_file(&entry).unwrap();
        }
        assert!(matches!(read(), Err(SsyncError::Io(_))));
        assert!(matches!(v.clear_cache(), Err(SsyncError::Io(_))));
        assert_eq!(fs::read(&entry).ok(), contents);
    }
    assert_eq!(f.remote.call_count(ssync_net::CallKind::GetBlob), gets + 1);
    assert!(matches!(v.reset(), Err(SsyncError::Io(_))));
}

#[cfg(unix)]
#[test]
fn reserved_root_entries_refuse_links() {
    for name in [
        ".ssync-vault.lock",
        "header",
        "store.db",
        "store.db-wal",
        "store.db-shm",
        "store.db-journal",
        ".ssync-part-leftover",
        "index.sqlite",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir(&root).unwrap();
        let other = tmp.path().join("other");
        fs::write(&other, b"marker").unwrap();
        std::os::unix::fs::symlink(&other, root.join(name)).unwrap();
        let dir = root.to_str().unwrap().to_owned();
        assert!(
            matches!(Vault::open(dir.clone(), dir), Err(SsyncError::Io(_))),
            "accepted link or wrong error for {name}"
        );
        assert_eq!(fs::read(other).unwrap(), b"marker");
    }
}

#[test]
fn corrupt_local_record_source_is_a_pin_call_error() {
    let (f, v) = Fixture::configured();
    f.append(vec![file(1, 0, "photo", f.info(b"photo", None))]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    // Damage confined to the encrypted local source. Queue and remote are healthy.
    f.db()
        .execute("UPDATE seen SET payload=zeroblob(length(payload))", [])
        .unwrap();
    assert!(matches!(v.open_file(text(1)), Err(SsyncError::Corrupt(_))));
    assert!(matches!(
        v.pin_download_step(100),
        Err(SsyncError::Corrupt(_))
    ));
}

#[test]
fn damaged_sqlcipher_overflow_page_fails_the_pin_step_after_unlock() {
    use std::io::{Read, Seek, SeekFrom, Write};
    let (f, v) = Fixture::configured();
    let info = f.info(b"photo", None);
    f.append(
        (1..=500)
            .map(|i| file(i, 0, &format!("photo-{i}"), info.clone()))
            .collect(),
    );
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    let key = v.export_session_key().unwrap();
    drop(v);
    let page: u64 = f
        .db()
        .query_row(
            "SELECT pageno FROM dbstat WHERE name='seen' AND pagetype='overflow' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let mut store = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(f.tmp.path().join("data/store.db"))
        .unwrap();
    store.seek(SeekFrom::Start((page - 1) * 16384)).unwrap();
    let mut byte = [0];
    store.read_exact(&mut byte).unwrap();
    store.seek(SeekFrom::Current(-1)).unwrap();
    byte[0] ^= 1;
    store.write_all(&byte).unwrap();
    store.sync_all().unwrap();
    drop(store);
    let v = f.open();
    v.unlock_with_session_key(key).unwrap();
    assert!(matches!(
        v.pin_download_step(100),
        Err(SsyncError::Corrupt(_))
    ));
}

#[test]
fn late_fixed_get_does_not_promote_an_already_installed_object() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "dev".into()).unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let first = f.append(vec![file(1, 0, "x", f.info(b"a", None))]);
    v.sync_now().unwrap();
    let old = v.open_file(text(1)).unwrap();
    let events = gate.arm(&[ssync_net::CallKind::GetBlob]);
    std::thread::scope(|s| {
        let late = s.spawn(|| old.read(0, 1));
        let reply = events.recv().unwrap().1;
        gate.disarm();
        assert_eq!(v.read_file(text(1), 0, 1).unwrap(), b"a");
        let mut new = file(1, 0, "x", f.info(b"b", None));
        edit(&mut new).base_seq = first;
        f.append(vec![new]);
        v.sync_now().unwrap();
        let used = || {
            f.db()
                .query_row("SELECT used FROM local", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        let before = used();
        reply.send(()).unwrap();
        assert_eq!(late.join().unwrap().unwrap(), b"a");
        assert_eq!(used(), before);
    });
}

#[test]
fn cache_hit_credits_alone_recycle_the_wal() {
    let (f, v) = Fixture::configured();
    f.append(vec![file(1, 0, "image", f.info(b"ok", None))]);
    v.sync_now().unwrap();
    let r = v.open_file(text(1)).unwrap();
    for _ in 0..1200 {
        assert_eq!(r.read(0, 1).unwrap(), b"o");
    }
    let bytes = f
        .tmp
        .path()
        .join("data/store.db-wal")
        .metadata()
        .unwrap()
        .len();
    assert!(
        bytes < 2 * 1000 * (16384 + 24),
        "cache-hit-only WAL grew to {bytes} bytes"
    );
}
