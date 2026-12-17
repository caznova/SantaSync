//! w5/r-core review: tests that demonstrate findings. Each one fails on the reviewed code.
use super::*;

use ssync_net::CallKind;
use std::thread;

/// A pinned folder that another device removes stays protected forever: it disappears from
/// `list_pins`, `set_pinned(.., false)` returns `NotFound`, and `clear_cache` can never free it.
#[test]
fn removed_pinned_folder_can_be_unpinned_and_its_blobs_cleared() {
    let (f, v) = Fixture::configured();
    let seq = f.append(vec![dir(1, 0, "album")]);
    f.append(vec![file(2, 1, "photo", f.info(&vec![7; CS * 2], None))]);
    v.sync_now().unwrap();
    v.set_pinned(text(1), true).unwrap();
    assert!(v.pin_download_step(u64::MAX).unwrap().done);
    assert!(v.storage_stats().unwrap().pinned_bytes > 0);
    // Another device removes the folder.
    f.append(vec![Op::remove(id(1), seq)]);
    v.sync_now().unwrap();
    let pinned = v.storage_stats().unwrap().pinned_bytes;
    let listed = v.list_pins(0, 1000).unwrap().len();
    let unpin = v.set_pinned(text(1), false);
    let freed = v.clear_cache().unwrap();
    eprintln!("pinned_bytes={pinned} list_pins={listed} unpin={unpin:?} clear_cache freed={freed}");
    // Either the user can still see and release the pin, or the bytes become reclaimable.
    assert!(
        listed == 1 || unpin.is_ok() || freed > 0,
        "{pinned} pinned bytes of a removed folder can never be released"
    );
}

/// One pinned file whose content hash does not match stops every later `pin_download_step`
/// before any other pinned file is downloaded.
#[test]
fn one_corrupt_pinned_file_does_not_block_all_other_pins() {
    let (f, v) = Fixture::configured();
    let mut bad = f.info(&vec![1; CS], None);
    bad.content_hash = vec![0xAB; 32]; // authenticated chunks, wrong whole-file hash
    let good = f.info(&vec![2; CS], None);
    f.append(vec![file(1, 0, "bad", bad), file(2, 0, "good", good)]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let mut results = Vec::new();
    for _ in 0..5 {
        results.push(v.pin_download_step(u64::MAX).map(|p| p.remaining_files));
    }
    eprintln!("{results:?}");
    let good_local = v.get_node(text(2)).unwrap().local;
    assert_eq!(
        good_local,
        ssync_core::LocalState::Full,
        "the good pinned file was never downloaded: {results:?}"
    );
}

/// `sync_now` holds the vault mutex across every network request, so a browse call from the
/// UI and `lock()` wait for the whole network round trip (in production up to the 75 s read
/// timeout times the retries, per page).
#[test]
fn slow_log_request_does_not_block_browsing_or_lock() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "device".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    f.append(vec![dir(1, 0, "a")]);
    v.sync_now().unwrap();
    f.append(vec![dir(2, 0, "b")]);
    let rx = gate.arm(&[CallKind::ReadLog]);
    thread::scope(|s| {
        let sync = s.spawn(|| v.sync_now());
        let go = rx.recv().unwrap().1;
        // Never release the response until *both* local operations have completed.
        assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 1);
        v.lock().unwrap();
        go.send(()).unwrap();
        assert_eq!(sync.join().unwrap(), Err(ssync_core::SsyncError::Locked));
    });
}
