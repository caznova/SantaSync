use super::*;

#[path = "../../tests/cases/tap.rs"]
mod tap;

#[test]
fn pending_lock_still_fences_an_older_configure_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let store = data.join(STORE);
    let remote = MemoryRemote::new();
    let (header, master, _) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let gate = tap::Gate::default();
    let v = Vault::open_with_remote(
        data.display().to_string(),
        tmp.path().join("cache").display().to_string(),
        Box::new(gate.remote(remote)),
    )
    .unwrap();
    v.configure("memory".into(), "token".into(), "first".into())
        .unwrap();
    // Exact persisted state when first unlock published store.db but could
    // not publish header. No live session and no directory swap or mock DB.
    v.guard()
        .unwrap()
        .create_store(&master.local_key())
        .unwrap();
    assert!(!data.join(HEADER).exists());
    let replies = gate.arm(&[ssync_net::CallKind::GetVault]);
    std::thread::scope(|s| {
        let configure = s.spawn(|| v.configure("memory".into(), "token".into(), "second".into()));
        let release = replies.recv().unwrap().1;
        gate.disarm();
        assert_eq!(v.state(), VaultState::Locked);
        v.lock().unwrap(); // idempotent for Forget, but still a cancellation boundary
        assert!(store.is_file());
        release.send(()).unwrap();
        assert_eq!(
            (configure.join().unwrap(), store.is_file()),
            (Err(SsyncError::Cancelled), true)
        );
    });
}
