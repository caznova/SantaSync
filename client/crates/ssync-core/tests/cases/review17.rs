use super::*;

#[test]
fn settings_only_session_recycles_its_wal() {
    let (f, v) = Fixture::configured();
    let wal = f.tmp.path().join("data/store.db-wal");
    let len = || wal.metadata().unwrap().len();
    let change = |n| {
        v.configure(URL.into(), TOKEN.into(), format!("device-{n}"))
            .unwrap();
    };
    for n in 0..2100 {
        change(n);
    }
    let first = len();
    for n in 2100..4200 {
        change(n);
    }
    let last = len();
    assert!(
        last <= first.max(32 << 20) + (16 << 20),
        "settings-only WAL grew from {first} to {last} with no reader or growing data set"
    );
}

#[test]
fn clear_cache_recycles_between_independent_unlinks() {
    let (f, v) = Fixture::configured();
    for n in 0..1200u32 {
        let id = f.info(&n.to_be_bytes(), None).chunk_id(0).unwrap();
        let path = f.blob_path(id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, f.remote.get_blob(&id).unwrap()).unwrap();
    }
    let total = v.storage_stats().unwrap().cache_bytes;
    f.db()
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    assert_eq!(v.clear_cache().unwrap(), total);
    let bytes = f
        .tmp
        .path()
        .join("data/store.db-wal")
        .metadata()
        .unwrap()
        .len();
    assert!(
        bytes < 32 << 20,
        "one clear appended {bytes} bytes without a read mark"
    );
}

#[test]
fn duplicate_completed_get_counts_as_a_use_of_the_installed_blob() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "lru".into()).unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    f.append(vec![
        file(1, 0, "a", f.info(b"a", None)),
        file(2, 0, "b", f.info(b"b", None)),
    ]);
    v.sync_now().unwrap();
    let events = gate.arm(&[ssync_net::CallKind::GetBlob]);
    std::thread::scope(|s| {
        let last = s.spawn(|| v.read_file(text(1), 0, 1));
        let (_, release) = events.recv().unwrap();
        gate.disarm();
        assert_eq!(v.read_file(text(1), 0, 1).unwrap(), b"a");
        assert_eq!(v.read_file(text(2), 0, 1).unwrap(), b"b");
        release.send(()).unwrap();
        assert_eq!(last.join().unwrap().unwrap(), b"a");
    });
    assert_eq!(v.evict_cache(1).unwrap(), 42);
    assert_eq!(
        v.get_node(text(1)).unwrap().local,
        ssync_core::LocalState::Full
    );
}

#[test]
fn completed_old_get_and_reader_drop_cannot_touch_the_replacement_store() {
    use ssync_net::CallKind;
    use std::fs;
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "device".into())
        .unwrap();
    v.unlock_with_session_key(SECRETS.1.as_bytes().to_vec())
        .unwrap_err();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let file_info = f.info(b"abc", None);
    let blob = f.blob_path(file_info.chunk_id(0).unwrap());
    f.append(vec![file(1, 0, "one", file_info)]);
    v.sync_now().unwrap();
    let reader = v.open_file(text(1)).unwrap();
    let at_get = gate.arm(&[CallKind::GetBlob]);
    std::thread::scope(|s| {
        let old = s.spawn(move || reader.read_next(3));
        let (_, release) = at_get.recv().unwrap();
        v.lock().unwrap();
        v.unlock_with_session_key(SECRETS.1.as_bytes().to_vec())
            .unwrap();
        let new_reader = v.open_file(text(1)).unwrap(); // same slot number as the old handle
        v.set_pinned(text(1), true).unwrap();
        let bytes = || {
            ["store.db", "store.db-wal"]
                .map(|p| fs::read(f.tmp.path().join("data").join(p)).unwrap())
        };
        let before = bytes();
        release.send(()).unwrap();
        assert_eq!(old.join().unwrap(), Err(ssync_core::SsyncError::Locked));
        assert!(
            before == bytes(),
            "obsolete GET changed replacement database or WAL"
        );
        assert!(!blob.exists());
        assert_eq!(new_reader.size().unwrap(), 3);
        assert_eq!(v.pin_count().unwrap(), 1);
    });
}
