use super::*;
use ssync_core::{SsyncError, VaultState};
use ssync_net::CallKind;
use tracing::{Event, Metadata, Subscriber, span};

#[test]
fn nonterminal_page_callback_lock_does_not_start_a_retired_log_get() {
    struct LockOnPage(Vault);
    impl Subscriber for LockOnPage {
        fn enabled(&self, m: &Metadata<'_>) -> bool {
            m.target().starts_with("ssync_core") && *m.level() == tracing::Level::WARN
        }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
        fn event(&self, _: &Event<'_>) {
            assert_eq!(self.0.state(), VaultState::Unlocked);
            self.0.lock().unwrap();
        }
    }
    let (f, v) = Fixture::configured();
    // A single counter gap at the end of page one; page two is valid.
    for seq in 1..=257 {
        f.append_with(vec![], |rid, r| {
            let mut r = r.clone();
            if seq >= 256 {
                r.device_counter += 1;
            }
            fmt::seal_record(&SECRETS.1.log_key(), SECRETS.0.vault_id(), rid, &r).unwrap()
        });
    }
    let before = f.remote.call_count(CallKind::ReadLog);
    let result = tracing::subscriber::with_default(LockOnPage(v.clone()), || v.sync_now());
    assert_eq!(v.state(), VaultState::Locked);
    assert_eq!(result, Err(SsyncError::Locked));
    assert_eq!(f.remote.call_count(CallKind::ReadLog) - before, 1);
}

#[test]
fn recovery_keeps_use_order_of_hits_on_a_restored_blob() {
    let (f, v) = Fixture::configured();
    let a = f.info(b"a", None);
    let b = f.info(b"b", None);
    let id_a = a.chunk_id(0).unwrap();
    let path_a = f.blob_path(id_a);
    let path_b = f.blob_path(b.chunk_id(0).unwrap());
    f.append(vec![file(1, 0, "A", a), file(2, 0, "B", b)]);
    v.sync_now().unwrap();
    v.read_file(text(2), 0, 1).unwrap();
    // A backup restore added A between calls, before the next inventory.
    std::fs::create_dir_all(path_a.parent().unwrap()).unwrap();
    std::fs::write(&path_a, f.remote.get_blob(&id_a).unwrap()).unwrap();
    assert_eq!(v.read_file(text(1), 0, 1).unwrap(), b"a");
    assert_eq!(v.read_file(text(2), 0, 1).unwrap(), b"b");
    v.lock().unwrap();
    v.unlock_with_session_key(SECRETS.1.as_bytes().to_vec())
        .unwrap();
    assert!(v.evict_cache(1).unwrap() > 0);
    assert_eq!((path_a.exists(), path_b.exists()), (false, true));
}

#[test]
fn clear_cache_counts_space_freed_by_its_inventory() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"image", None);
    let path = f.blob_path(info.chunk_id(0).unwrap());
    f.append(vec![file(1, 0, "A", info)]);
    v.sync_now().unwrap();
    v.read_file(text(1), 0, 5).unwrap();

    // A partial restore between calls. Give the new shard a distinct inode
    // so discovery does not depend on filesystem timestamp resolution.
    let shard = path.parent().unwrap();
    std::fs::rename(shard, f.tmp.path().join("backup")).unwrap();
    std::fs::create_dir(shard).unwrap();
    std::fs::write(&path, [1; 17]).unwrap();
    let reclaimed = v.clear_cache().unwrap();
    assert!(!path.exists());
    assert_eq!(reclaimed, 17);
}
