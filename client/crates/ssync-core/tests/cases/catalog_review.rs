use super::*;
use ssync_core::{SsyncError, VaultState};
use ssync_net::CallKind;
use std::{fs, thread};

#[test]
fn abandoned_reset_does_not_leave_unaccounted_blobs() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"cached", None);
    let path = f.blob_path(info.chunk_id(0).unwrap());
    f.append(vec![file(1, 0, "one", info)]);
    v.sync_now().unwrap();
    v.read_file(text(1), 0, 6).unwrap();
    drop(v);
    // The durable filesystem state after reset's header unlink and before its blob sweep.
    fs::remove_file(f.tmp.path().join("data/header")).unwrap();
    let v = f.open();
    assert_eq!(v.state(), VaultState::NotConfigured);
    v.configure(URL.into(), TOKEN.into(), "fresh".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v.clear_cache().unwrap();
    assert_eq!(v.storage_stats().unwrap().cache_bytes, 0);
    assert!(
        !path.exists(),
        "clear_cache left uncatalogued content on disk"
    );
}

#[test]
fn pin_step_counts_bytes_received_when_another_reader_publishes_first() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "phone".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    f.append(vec![file(1, 0, "two reads", f.info(b"hello", None))]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    let events = gate.arm(&[CallKind::GetBlob]);
    let p = thread::scope(|s| {
        let step = s.spawn(|| v.pin_download_step(100));
        let response = events.recv().unwrap().1;
        gate.disarm();
        assert_eq!(v.read_file(text(1), 0, 5).unwrap(), b"hello");
        response.send(()).unwrap();
        step.join().unwrap().unwrap()
    });
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 2);
    let stored = 5 + fmt::blob::ENVELOPE_OVERHEAD as u64;
    assert_eq!(v.storage_stats().unwrap().pinned_bytes, stored);
    assert_eq!(p.downloaded_bytes, stored);
}

#[test]
fn locked_long_poll_checks_session_before_argument() {
    let (_f, v) = Fixture::configured();
    let bad = || "not an id".to_string();
    v.lock().unwrap();
    for r in [
        v.wait_for_changes(61).map(drop),
        v.list_children(bad(), ssync_core::SortKey::Name, false, 0, 0)
            .map(drop),
        v.child_count(bad()).map(drop),
        v.get_node(bad()).map(drop),
        v.ancestors(bad()).map(drop),
        v.folder_stats(bad()).map(drop),
        v.search("\0".into(), 0, 0).map(drop),
        v.thumbnail(bad()).map(drop),
        v.read_file(bad(), 0, u32::MAX).map(drop),
        v.open_file(bad()).map(drop),
        v.export_file(bad(), String::new()),
        v.set_pinned(bad(), true),
        v.list_pins(0, 1000).map(drop),
        v.pin_download_step(0).map(drop),
        v.storage_stats().map(drop),
        v.clear_cache().map(drop),
        v.evict_cache(0).map(drop),
        v.sync_now().map(drop),
        v.configure(String::new(), String::new(), String::new()),
        v.export_session_key().map(drop),
    ] {
        assert_eq!(r, Err(SsyncError::Locked));
    }
}
