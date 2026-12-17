use super::*;
use ssync_core::SsyncError;
use std::fs;

#[test]
fn other_store_versions_are_refused_without_modifying_the_closed_database() {
    for version in [2, 4] {
        let (f, v) = Fixture::configured();
        let session = v.export_session_key().unwrap();
        v.lock().unwrap();
        f.db().pragma_update(None, "user_version", version).unwrap();
        let path = f.tmp.path().join("data/store.db");
        let before = fs::read(&path).unwrap();
        for r in [
            v.unlock_with_recovery_key(SECRETS.2.to_text().to_string()),
            v.unlock_with_session_key(session.clone()),
        ] {
            assert!(matches!(r, Err(SsyncError::Corrupt(_))), "{r:?}");
            assert_eq!(v.state(), ssync_core::VaultState::Locked);
        }
        assert_eq!(fs::read(path).unwrap(), before);
    }
}

#[test]
fn transient_store_busy_is_not_corruption_or_a_failed_pin_file() {
    let (f, v) = Fixture::configured();
    f.append(vec![file(1, 0, "one", f.info(b"abc", None))]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    let busy = f.db();
    busy.execute_batch("BEGIN IMMEDIATE").unwrap();
    let result = v.pin_download_step(512);
    busy.execute_batch("ROLLBACK").unwrap();
    assert!(matches!(result, Err(SsyncError::Io(_))), "{result:?}");
    assert!(v.pin_download_step(512).unwrap().done);
}

#[test]
fn eviction_does_not_count_an_externally_linked_blob_as_reclaimed_space() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"abc", None);
    let chunk = info.chunk_id(0).unwrap();
    f.append(vec![file(1, 0, "one", info)]);
    v.sync_now().unwrap();
    assert_eq!(v.read_file(text(1), 0, 3).unwrap(), b"abc");
    let blob = f.blob_path(chunk);
    let other = f.tmp.path().join("other-name");
    fs::hard_link(&blob, &other).unwrap();
    let expected = fs::read(&blob).unwrap();
    let freed = v.evict_cache(1).unwrap();
    assert_eq!(fs::read(other).unwrap(), expected);
    assert!(!blob.exists());
    assert_eq!(freed, 0, "the surviving name still owns the file data");
}
