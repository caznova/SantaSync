use super::*;
use ssync_core::{LocalState, PinState, SsyncError};
use ssync_net::{CallKind, RemoteError};
use std::fs;

#[test]
fn folder_pin_new_arrival_interruption_reopen_and_resume_no_duplicate_gets() {
    let (f, v) = Fixture::configured();
    f.append(vec![dir(1, 0, "pinned"), dir(2, 1, "later")]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    assert!(v.pin_download_step(1).unwrap().done);
    let bytes = vec![16; CS * 3 + 1];
    let info = f.info(&bytes, Some(JPEG));
    f.append(vec![file(3, 2, "arrival", info)]);
    v.sync_now().unwrap();
    assert_eq!(v.get_node(text(3)).unwrap().pin, PinState::Inherited);
    let status = v.pin_download_step(0).unwrap();
    assert_eq!(status.remaining_bytes, bytes.len() as u64);
    assert_eq!(status.remaining_files, 1);
    assert!(!status.done);
    assert_eq!(status.downloaded_bytes, 0);
    let step = v.pin_download_step(1).unwrap();
    assert_eq!(step.downloaded_bytes, CS as u64 + 41);
    assert_eq!(step.remaining_bytes, (CS * 2 + 1) as u64);
    f.remote
        .fail_after(1, 1, RemoteError::Network("interrupted".into()));
    assert!(matches!(
        v.pin_download_step(u64::MAX),
        Err(SsyncError::Network(_))
    ));
    let session = v.export_session_key().unwrap();
    drop(v);
    let v = f.open();
    v.unlock_with_session_key(session).unwrap();
    let pins = v.list_pins(0, 1000).unwrap();
    assert_eq!(pins.len(), 1);
    let p = &pins[0];
    assert_eq!(p.node.id, text(1));
    assert_eq!(
        (
            p.file_count,
            p.local_file_count,
            p.local_bytes,
            p.total_bytes
        ),
        (1, 0, 2 * CS as u64, bytes.len() as u64)
    );
    let p = v.pin_download_step(u64::MAX).unwrap();
    assert!(p.done);
    assert_eq!(p.remaining_files, 0);
    assert_eq!(
        p.downloaded_bytes,
        CS as u64 + 1 + JPEG.len() as u64 + 3 * 41
    );
    // Four successful content GETs, one successful thumbnail GET, one failed GET.
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 6);
    assert_eq!(v.pin_download_step(1).unwrap().downloaded_bytes, 0);
    let pin = v.list_pins(0, 1000).unwrap().remove(0);
    assert_eq!(
        (pin.local_bytes, pin.local_file_count),
        (bytes.len() as u64, 1)
    );
    let s = v.storage_stats().unwrap();
    assert_eq!(
        (s.pinned_bytes, s.cache_bytes, s.thumb_bytes),
        (bytes.len() as u64 + 4 * 41, 0, JPEG.len() as u64 + 41)
    );
    assert!(s.index_bytes > 0);
    assert_eq!(v.evict_cache(u64::MAX).unwrap(), 0);
    assert_eq!(v.read_file(text(3), 0, 16 << 20).unwrap(), bytes);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 6);
}
#[test]
fn eviction_continues_past_a_surviving_link() {
    let (f, v) = Fixture::configured();
    let a = f.info(b"a", None);
    let b = f.info(b"bb", None);
    let oldest = f.blob_path(a.chunk_id(0).unwrap());
    let next = f.blob_path(b.chunk_id(0).unwrap());
    f.append(vec![file(1, 0, "first", a), file(2, 0, "second", b)]);
    v.sync_now().unwrap();
    v.read_file(text(1), 0, 1).unwrap();
    v.read_file(text(2), 0, 1).unwrap();
    let outside = f.tmp.path().join("saved");
    fs::hard_link(&oldest, &outside).unwrap();
    let reclaimable = next.metadata().unwrap().len();
    assert_eq!(v.evict_cache(1).unwrap(), reclaimable);
    assert!(!oldest.exists() && !next.exists() && outside.exists());
    assert_eq!(v.storage_stats().unwrap().cache_bytes, 0);
}

#[test]
fn shared_blob_is_protected_regardless_of_which_file_downloaded_it() {
    let (f, v) = Fixture::configured();
    let shared = f.info(b"shared blob", None);
    let blob = f.blob_path(shared.chunk_id(0).unwrap());
    f.append(vec![
        dir(1, 0, "pin"),
        file(2, 0, "unpinned", shared.clone()),
        file(3, 1, "pinned", shared),
    ]);
    v.sync_now().unwrap();
    v.read_file(text(2), 0, 1).unwrap();
    assert_eq!(v.storage_stats().unwrap().cache_bytes, 11 + 41);
    v.set_pinned(text(1), true).unwrap();
    assert_eq!(v.storage_stats().unwrap().pinned_bytes, 11 + 41);
    assert_eq!(v.clear_cache().unwrap(), 0);
    assert!(blob.exists());
    assert_eq!(v.get_node(text(3)).unwrap().local, LocalState::Full);
    // Explicit + inherited pins and changing ancestors must not lose protection.
    v.set_pinned(text(3), true).unwrap();
    v.set_pinned(text(1), false).unwrap();
    assert_eq!(v.evict_cache(1).unwrap(), 0);
    v.set_pinned(text(3), false).unwrap();
    assert_eq!(v.evict_cache(1).unwrap(), 11 + 41);
    assert!(!blob.exists());
    assert_eq!(v.get_node(text(3)).unwrap().local, LocalState::None);
    assert_eq!(v.get_node(text(2)).unwrap().local, LocalState::None);
}
#[test]
fn moves_restore_and_nested_root_pins_update_descendants() {
    let (f, v) = Fixture::configured();
    f.append(vec![
        dir(1, 0, "pin"),
        dir(2, 0, "move"),
        dir(3, 2, "child"),
        file(4, 3, "data", f.info(b"secret", None)),
    ]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    assert_eq!(v.get_node(text(4)).unwrap().pin, PinState::Inherited);
    v.set_pinned(ROOT_ID.into(), false).unwrap();
    assert_eq!(v.get_node(text(4)).unwrap().pin, PinState::None);
    f.append(vec![dir(2, 1, "move")]);
    v.sync_now().unwrap();
    assert_eq!(v.get_node(text(4)).unwrap().pin, PinState::Inherited);
    assert!(v.pin_download_step(100).unwrap().done);
    f.append(vec![Op::remove(id(1), 1)]);
    v.sync_now().unwrap();
    assert!(v.list_pins(0, 1000).unwrap().is_empty());
    assert_eq!(v.storage_stats().unwrap().pinned_bytes, 0);
    assert_eq!(v.clear_cache().unwrap(), 47);
    f.append(vec![dir(1, 0, "pin")]);
    v.sync_now().unwrap();
    assert_eq!(v.list_pins(0, 1000).unwrap()[0].local_file_count, 0);
    assert!(v.pin_download_step(100).unwrap().done);
    assert_eq!(v.list_pins(0, 1000).unwrap()[0].local_file_count, 1);
    f.append(vec![dir(2, 0, "out")]);
    v.sync_now().unwrap();
    assert_eq!(v.get_node(text(4)).unwrap().pin, PinState::None);
    assert_eq!(v.evict_cache(1).unwrap(), 47);
}
#[test]
fn eviction_is_true_lru_and_stops_at_requested_bytes() {
    let (f, v) = Fixture::configured();
    let mut ops = Vec::new();
    let mut paths = Vec::new();
    for n in 1..=4 {
        let info = f.info(&[n as u8], None);
        paths.push(f.blob_path(info.chunk_id(0).unwrap()));
        ops.push(file(n, 0, "x", info));
    }
    f.append(ops);
    v.sync_now().unwrap();
    for n in 1..=4 {
        v.read_file(text(n), 0, 1).unwrap();
    }
    v.set_pinned(text(1), true).unwrap();
    v.read_file(text(2), 0, 1).unwrap();
    assert_eq!(v.evict_cache(0).unwrap(), 0);
    assert_eq!(v.evict_cache(10).unwrap(), 42);
    assert_eq!(
        paths.iter().map(|p| p.exists()).collect::<Vec<_>>(),
        [true, true, false, true]
    );
    assert_eq!(v.evict_cache(43).unwrap(), 84);
    assert!(paths[0].exists());
    assert_eq!(v.clear_cache().unwrap(), 0);
}
#[test]
fn eviction_reclaims_content_then_unpinned_thumbs_in_lru_order() {
    let (f, v) = Fixture::configured();
    let mut thumbs = Vec::new();
    for n in 1..=4 {
        let info = f.info(b"x", Some(JPEG));
        thumbs.push(
            f.blob_path(
                info.thumb
                    .as_ref()
                    .unwrap()
                    .blob_id
                    .as_slice()
                    .try_into()
                    .unwrap(),
            ),
        );
        f.append(vec![file(n, 0, "x", info)]);
    }
    v.sync_now().unwrap();
    let thumb_size = JPEG.len() as u64 + 41;
    for n in 1..=4 {
        v.thumbnail(text(n)).unwrap();
    }
    v.set_pinned(text(1), true).unwrap();
    v.read_file(text(1), 0, 1).unwrap();
    v.read_file(text(2), 0, 1).unwrap(); // newer than the thumbnails
    let check = |cache, thumbs| {
        let s = v.storage_stats().unwrap();
        assert_eq!(
            (s.pinned_bytes, s.cache_bytes, s.thumb_bytes),
            (42, cache, thumbs * thumb_size)
        );
    };
    check(42, 4);
    assert_eq!(v.evict_cache(1).unwrap(), 42);
    check(0, 4);
    v.thumbnail(text(2)).unwrap(); // 3 is now the least recently used unpinned thumbnail
    assert_eq!(v.evict_cache(1).unwrap(), thumb_size);
    check(0, 3);
    assert_eq!(
        thumbs.iter().map(|p| p.exists()).collect::<Vec<_>>(),
        [true, true, false, true]
    );
    assert_eq!(v.clear_cache().unwrap(), 2 * thumb_size);
    check(0, 1);
    assert_eq!(
        thumbs.iter().map(|p| p.exists()).collect::<Vec<_>>(),
        [true, false, false, false]
    );
    assert_eq!(v.clear_cache().unwrap(), 0);
}

#[test]
fn pin_step_repairs_live_cache_purge_of_a_completed_pin() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"pinned", Some(JPEG));
    let path = f.blob_path(info.chunk_id(0).unwrap());
    let thumb = f.blob_path(
        info.thumb
            .as_ref()
            .unwrap()
            .blob_id
            .as_slice()
            .try_into()
            .unwrap(),
    );
    f.append(vec![file(1, 0, "protected", info)]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    assert!(v.pin_download_step(u64::MAX).unwrap().done);
    for (p, wire) in [(path, 47), (thumb, JPEG.len() as u64 + 41)] {
        fs::remove_file(&p).unwrap();
        let count = f.remote.call_count(CallKind::GetBlob);
        let step = v.pin_download_step(u64::MAX).unwrap();
        assert!(step.done && p.exists());
        assert_eq!(step.downloaded_bytes, wire);
        assert_eq!(f.remote.call_count(CallKind::GetBlob), count + 1);
    }
    assert_eq!(v.storage_stats().unwrap().pinned_bytes, 47);
    assert_eq!(v.clear_cache().unwrap(), 0);
}

#[test]
fn pin_disk_error_stops_work_instead_of_counting_a_failed_file() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"first", None);
    let path = f.blob_path(info.chunk_id(0).unwrap());
    f.append(vec![
        file(1, 0, "first", info),
        file(2, 0, "second", f.info(b"second", None)),
    ]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    fs::write(path.parent().unwrap(), b"not a directory").unwrap();
    assert!(matches!(
        v.pin_download_step(u64::MAX),
        Err(SsyncError::Io(_))
    ));
    assert_eq!(v.get_node(text(2)).unwrap().local, LocalState::None);
    fs::remove_file(path.parent().unwrap()).unwrap();
    assert!(v.pin_download_step(u64::MAX).unwrap().done);
}
#[test]
fn reopening_repairs_purged_cache_and_abandoned_parts_without_repulling_intact_data() {
    let (f, v) = Fixture::configured();
    let info = f.info(&vec![1; CS + 1], None);
    let first = f.blob_path(info.chunk_id(0).unwrap());
    let second = f.blob_path(info.chunk_id(1).unwrap());
    f.append(vec![file(1, 0, "photo", info)]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    v.pin_download_step(u64::MAX).unwrap();
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 2);
    let session = v.export_session_key().unwrap();
    drop(v);
    fs::remove_file(&first).unwrap();
    let part = f.tmp.path().join("cache/.ssync-part-abandoned");
    fs::write(&part, b"partial").unwrap();
    let unrelated = first.with_file_name(".ssync-part-notes");
    fs::write(&unrelated, b"unrelated").unwrap();
    let v = f.open();
    v.unlock_with_session_key(session).unwrap();
    assert!(!part.exists());
    assert_eq!(fs::read(unrelated).unwrap(), b"unrelated");
    assert_eq!(v.get_node(text(1)).unwrap().local, LocalState::Partial);
    assert_eq!(v.folder_stats(ROOT_ID.into()).unwrap().local_bytes, 1);
    assert!(v.pin_download_step(u64::MAX).unwrap().done);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 3);
    assert!(first.exists() && second.exists());
}

/// Bounded mirror of the Mac "Download Now" loop (VaultBrowserViewModel.downloadPinsNow,
/// 32 MiB steps). `progress` picks the field the loop treats as "this step fetched something".
fn mac_pin_loop(
    v: &Vault,
    progress: fn(&ssync_core::PinProgress) -> u64,
) -> Vec<ssync_core::PinProgress> {
    let mut steps = Vec::new();
    while steps.len() < 8 {
        let step = v.pin_download_step(32 << 20).unwrap();
        steps.push(step.clone());
        if step.done || (progress(&step) == 0 && step.remaining_files <= step.failed_files) {
            break;
        }
    }
    steps
}
const FRAME: u64 = ssync_net::BATCH_FETCH_FRAME_BYTES as u64;

#[test]
fn missing_only_batch_reports_wire_bytes_but_no_stored_progress() {
    let (f, v) = Fixture::configured();
    let (a, b) = (f.info(b"first", None), f.info(b"second", None));
    f.remote.remove_blob(&a.chunk_id(0).unwrap());
    f.remote.remove_blob(&b.chunk_id(0).unwrap());
    f.append(vec![file(1, 0, "a", a), file(2, 0, "b", b)]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let step = v.pin_download_step(32 << 20).unwrap();
    // Two missing-item frames were really received; nothing was stored.
    assert_eq!((step.downloaded_bytes, step.stored_bytes), (2 * FRAME, 0));
    assert_eq!(
        (step.remaining_files, step.failed_files, step.done),
        (2, 2, false)
    );
    // Wire bytes never settle the loop: every step re-receives the frames.
    assert_eq!(mac_pin_loop(&v, |p| p.downloaded_bytes).len(), 8);
    let batches = f.remote.call_count(CallKind::BatchFetch);
    let stop = mac_pin_loop(&v, |p| p.stored_bytes);
    assert_eq!(stop.len(), 1);
    assert_eq!(stop[0].downloaded_bytes, 2 * FRAME);
    assert_eq!(f.remote.call_count(CallKind::BatchFetch), batches + 1);
}

#[test]
fn partial_batch_success_counts_only_the_stored_blob_then_settles() {
    let (f, v) = Fixture::configured();
    let (a, b, c) = (
        f.info(b"first", None),
        f.info(b"second", None),
        f.info(b"third", None),
    );
    f.remote.remove_blob(&a.chunk_id(0).unwrap());
    f.remote.remove_blob(&b.chunk_id(0).unwrap());
    f.append(vec![
        file(1, 0, "a", a),
        file(2, 0, "b", b),
        file(3, 0, "c", c),
    ]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let steps = mac_pin_loop(&v, |p| p.stored_bytes);
    assert_eq!(steps.len(), 2);
    let stored = 5 + 41;
    assert_eq!(
        (steps[0].downloaded_bytes, steps[0].stored_bytes),
        (3 * FRAME + stored, stored)
    );
    assert_eq!(
        (steps[1].downloaded_bytes, steps[1].stored_bytes),
        (2 * FRAME, 0)
    );
    assert_eq!((steps[1].remaining_files, steps[1].failed_files), (2, 2));
    assert_eq!(v.get_node(text(3)).unwrap().local, LocalState::Full);
    // The pre-fix Mac condition keeps re-polling on frame bytes alone.
    assert_eq!(mac_pin_loop(&v, |p| p.downloaded_bytes).len(), 8);
}

#[test]
fn per_file_pin_step_reports_stored_ciphertext() {
    let (f, v) = Fixture::configured();
    f.append(vec![file(1, 0, "one", f.info(b"one", None))]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let step = v.pin_download_step(32 << 20).unwrap();
    assert!(step.done);
    assert_eq!((step.downloaded_bytes, step.stored_bytes), (44, 44));
    let step = v.pin_download_step(32 << 20).unwrap();
    assert_eq!((step.downloaded_bytes, step.stored_bytes), (0, 0));
}

#[test]
fn failure_capped_step_leaves_untried_work_for_the_next_call() {
    let (f, v) = Fixture::configured();
    let mut ops = Vec::new();
    for i in 1..=300u64 {
        let info = f.info(format!("missing-{i}").as_bytes(), None);
        f.remote.remove_blob(&info.chunk_id(0).unwrap());
        ops.push(file(i, 0, &format!("m{i}"), info));
    }
    for i in 301..=305u64 {
        let info = f.info(format!("fetchable-{i}").as_bytes(), None);
        ops.push(file(i, 0, &format!("f{i}"), info));
    }
    f.append(ops);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    // The 256-failure cap ends the call with untried work still queued:
    // zero stored bytes does not mean the run is finished.
    let first = v.pin_download_step(32 << 20).unwrap();
    assert_eq!((first.stored_bytes, first.failed_files), (0, 256));
    assert!(first.remaining_files > first.failed_files);
    // The documented next-call continuation stores the untried fetchable files.
    let second = v.pin_download_step(32 << 20).unwrap();
    assert!(second.stored_bytes > 0);
    assert_eq!(second.remaining_files, 300);
    for i in 301..=305u64 {
        assert_eq!(v.get_node(text(i)).unwrap().local, LocalState::Full);
    }
    // The remaining failures repeat unchanged forever, so the caller's stall
    // bound (unchanged remaining work) is what stops the loop.
    let third = v.pin_download_step(32 << 20).unwrap();
    assert_eq!(
        (
            third.stored_bytes,
            third.remaining_files,
            third.failed_files
        ),
        (0, 300, 256)
    );
    let fourth = v.pin_download_step(32 << 20).unwrap();
    assert_eq!(
        (
            fourth.downloaded_bytes,
            fourth.stored_bytes,
            fourth.remaining_files,
            fourth.remaining_bytes
        ),
        (
            third.downloaded_bytes,
            third.stored_bytes,
            third.remaining_files,
            third.remaining_bytes
        )
    );
}
