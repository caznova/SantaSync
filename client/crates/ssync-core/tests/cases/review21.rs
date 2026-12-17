use super::*;
use ssync_core::SsyncError;

#[test]
fn losing_a_visible_pin_during_a_get_cancels_the_pin_step() {
    use ssync_net::CallKind;
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "device".into())
        .unwrap();
    v.unlock_with_password("pass phrase".into()).unwrap();
    f.append(vec![
        file(1, 0, "file", f.info(b"image", None)),
        dir(2, 0, "empty"),
    ]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    v.set_pinned(text(2), true).unwrap();
    assert_eq!(v.pin_count().unwrap(), 2);
    let replies = gate.arm(&[CallKind::GetBlob]);
    std::thread::scope(|s| {
        let downloading = s.spawn(|| v.pin_download_step(1024));
        let release = replies.recv().unwrap().1;
        f.append(vec![Op::remove(id(2), 1)]);
        v.sync_now().unwrap();
        assert_eq!(v.pin_count().unwrap(), 1);
        release.send(()).unwrap();
        assert_eq!(downloading.join().unwrap(), Err(SsyncError::Cancelled));
    });
}

#[test]
fn second_pin_reply_cannot_populate_a_recreated_store() {
    use ssync_net::CallKind;

    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    let info = f.info(&vec![7; CS + 1], None);
    let blobs = [0, 1].map(|i| f.blob_path(info.chunk_id(i).unwrap()));
    f.append(vec![file(1, 0, "photo", info)]);
    let populate_index = || {
        v.configure(URL.into(), TOKEN.into(), "device".into())
            .unwrap();
        v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
            .unwrap();
        v.sync_now().unwrap();
        v.set_pinned(text(1), true).unwrap();
    };
    populate_index();
    let replies = gate.arm(&[CallKind::GetBlob]);
    std::thread::scope(|s| {
        let old = s.spawn(|| v.pin_download_step(u64::MAX));
        replies.recv().unwrap().1.send(()).unwrap();
        let release = replies.recv().unwrap().1;
        gate.disarm();
        assert!(blobs[0].exists() && !blobs[1].exists());
        v.lock().unwrap();
        v.reset().unwrap();
        populate_index(); // same remote, node/version, pin and key; new store and reader slot 0
        let reader = v.open_file(text(1)).unwrap();
        let index = || {
            ["store.db", "store.db-wal"]
                .map(|p| std::fs::read(f.tmp.path().join("data").join(p)).unwrap())
        };
        let before = index();
        release.send(()).unwrap();
        assert_eq!(old.join().unwrap(), Err(SsyncError::Locked));
        assert!(index() == before, "late pin step modified the new store");
        assert!(blobs.iter().all(|b| !b.exists()));
        assert_eq!(reader.size().unwrap(), (CS + 1) as u64);
        assert_eq!(v.pin_count().unwrap(), 1);
    });
}

#[test]
fn unconfigured_is_not_the_locked_exception_to_removal_lease_checks() {
    let f = Fixture::new();
    let v = f.open();
    let cache = f.tmp.path().join("cache");
    std::fs::rename(&cache, f.tmp.path().join("old-cache")).unwrap();
    std::fs::create_dir(cache).unwrap();
    assert!(matches!(v.clear_cache(), Err(SsyncError::Io(_))));
    assert!(matches!(v.evict_cache(0), Err(SsyncError::Io(_))));
}

#[test]
fn ordinary_locked_calls_do_not_depend_on_the_cache_lease() {
    let (f, v) = Fixture::configured();
    v.lock().unwrap();
    let cache = f.tmp.path().join("cache");
    std::fs::rename(&cache, f.tmp.path().join("old-cache")).unwrap();
    std::fs::create_dir(cache).unwrap();

    // Reset is available while locked; ordinary removal calls are not.
    assert!(matches!(v.reset(), Err(SsyncError::Io(_))));
    assert_eq!(v.clear_cache(), Err(SsyncError::Locked));
    assert_eq!(v.evict_cache(0), Err(SsyncError::Locked));
    assert_eq!(v.lock(), Ok(()));
    assert_eq!(
        [
            v.get_node(ROOT_ID.into()).map(drop),
            v.open_file(text(1)).map(drop),
            v.export_session_key().map(drop),
        ],
        std::array::from_fn(|_| Err(SsyncError::Locked))
    );
}
