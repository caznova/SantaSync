use super::*;
use ssync_core::SsyncError;
use std::fs;

#[test]
fn reconcile_checks_known_blob_length_after_reopen() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"offline photo", None);
    let path = f.blob_path(info.chunk_id(0).unwrap());
    f.append(vec![file(1, 0, "photo", info)]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    assert!(v.pin_download_step(100).unwrap().done);
    let key = v.export_session_key().unwrap();
    drop(v);
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(0)
        .unwrap();
    let v = f.open();
    v.unlock_with_session_key(key).unwrap();
    let billed = v.storage_stats().unwrap().pinned_bytes;
    let p = v.pin_download_step(100).unwrap();
    assert_eq!((billed, p.done, p.downloaded_bytes), (0, true, 54));
}

#[test]
fn pin_step_budgets_bytes_received_for_a_failed_file() {
    let (f, v) = Fixture::configured();
    let mut old = f.info(b"version", None);
    old.file_key = FileKey::generate().unwrap().as_bytes().to_vec();
    f.append(vec![
        file(1, 0, "first", old),
        file(2, 0, "second", f.info(b"ok", None)),
    ]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let p = v.pin_download_step(1).unwrap();
    assert_eq!(
        (p.failed_files, p.downloaded_bytes, p.remaining_files),
        (1, 48, 2)
    );
}

#[test]
fn shared_content_class_is_independent_of_catalog_crash_window() {
    let (f, v) = Fixture::configured();
    let good = f.info(b"content", None);
    let id = good.chunk_id(0).unwrap();
    // The other version refers to the same id as a thumb. It cannot authenticate
    // as both kinds, but a bad thumbnail must not reclassify verified content.
    let mut other = f.info(b"another", Some(JPEG));
    other.thumb.as_mut().unwrap().blob_id = id.to_vec();
    f.append(vec![file(1, 0, "one", good), file(2, 0, "two", other)]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    assert_eq!(v.read_file(text(1), 0, 7).unwrap(), b"content");
    let before = v.storage_stats().unwrap();
    let key = v.export_session_key().unwrap();
    drop(v);
    // Equivalent on-disk image to a kill after publishing this blob, before touch().
    f.db()
        .execute("DELETE FROM local WHERE blob=?", [id])
        .unwrap();
    let v = f.open();
    v.unlock_with_session_key(key).unwrap();
    let after = v.storage_stats().unwrap();
    assert_eq!(
        (after.pinned_bytes, after.thumb_bytes),
        (before.pinned_bytes, before.thumb_bytes)
    );
}

#[test]
fn sync_two_removals_after_a_completed_pin_step() {
    let (f, v) = Fixture::configured();
    let first = f.append(vec![
        file(1, 0, "one", f.info(b"one", None)),
        file(2, 0, "two", f.info(b"two", None)),
    ]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    assert!(v.pin_download_step(1024).unwrap().done);
    f.append(vec![Op::remove(id(1), first), Op::remove(id(2), first)]);
    let sync = v.sync_now().unwrap();
    assert!(sync.changed);
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 0);
}

#[test]
fn complete_pin_work_scan_scales_with_pins_not_pairs_of_pins() {
    use rusqlite::StatementStatus;
    let (f, v) = Fixture::configured();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let mut measurements = Vec::new();
    for batch in 0..2 {
        f.append(
            (1..=1000)
                .map(|i| {
                    let n = batch * 1000 + i;
                    file(n, 0, &format!("{n}"), f.info(b"", None))
                })
                .collect(),
        );
        v.sync_now().unwrap();
        let db = f.db();
        // All bytes are present; every other version has already passed a whole read.
        db.execute_batch("INSERT OR IGNORE INTO verified SELECT src,op FROM nodes WHERE op%2=0")
            .unwrap();
        let mut q = db
            .prepare("SELECT coalesce(sum(size-local_bytes),0),count(*) FROM pin_work")
            .unwrap();
        assert_eq!(
            q.query_row([], |r| r.get::<_, u64>(1)).unwrap(),
            (batch + 1) * 500
        );
        measurements.push(q.get_status(StatementStatus::VmStep));
    }
    eprintln!("pin_progress VM steps for 1000 / 2000 covered files: {measurements:?}");
    assert!(
        measurements[1] < 3 * measurements[0],
        "doubling both sets should not quadruple progress work"
    );
}

#[test]
fn every_unsupported_schema_version_is_corrupt() {
    let (f, v) = Fixture::configured();
    let key = v.export_session_key().unwrap();
    drop(v);
    f.db().pragma_update(None, "user_version", -1).unwrap();
    let v = f.open();
    let e = v.unlock_with_session_key(key).unwrap_err();
    assert!(matches!(e, SsyncError::Corrupt(_)), "{e:?}");
}
