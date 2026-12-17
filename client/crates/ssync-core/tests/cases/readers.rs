use super::*;
use ssync_core::{LocalState, SsyncError};
use ssync_net::{CallKind, RemoteError};
use std::thread;
const LIMIT: u32 = 16 << 20;

#[test]
fn reader_survives_replace_and_remove_but_not_lock_or_reunlock() {
    let (f, v) = Fixture::configured();
    let bytes: Vec<_> = (0..CS * 2 + 5).map(|n| (n % 123) as u8).collect();
    let seq = f.append(vec![file(1, 0, "first", f.info(&bytes, None))]);
    v.sync_now().unwrap();
    let reader = v.open_file(text(1)).unwrap();
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 0);
    assert_eq!(reader.size().unwrap(), bytes.len() as u64);
    assert!(reader.read_next(0).unwrap().is_empty());
    assert_eq!(reader.read_next(CS as u32).unwrap(), &bytes[..CS]);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 1);
    let mut next = file(1, 0, "next", f.info(b"new version", None));
    edit(&mut next).base_seq = seq;
    let seq = f.append(vec![next]);
    v.sync_now().unwrap();
    let replacement = v.open_file(text(1)).unwrap();
    assert_eq!(replacement.size().unwrap(), 11);
    assert_eq!(reader.read(2 * CS as u64, 100).unwrap(), &bytes[2 * CS..]);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 2);
    assert_eq!(reader.read_next(1).unwrap(), &bytes[CS..=CS]);
    f.append(vec![Op::remove(id(1), seq)]);
    v.sync_now().unwrap();
    assert!(matches!(v.open_file(text(1)), Err(SsyncError::NotFound)));
    v.clear_cache().unwrap();
    assert_eq!(reader.read_next(LIMIT).unwrap(), &bytes[CS + 1..]);
    assert_eq!(replacement.read_next(100).unwrap(), b"new version");
    assert!(reader.read_next(5).unwrap().is_empty());
    assert!(reader.read(u64::MAX, 5).unwrap().is_empty());
    let key = v.export_session_key().unwrap();
    v.lock().unwrap();
    for unlocked in [false, true] {
        if unlocked {
            v.unlock_with_session_key(key.clone()).unwrap();
        }
        assert_eq!(reader.size(), Err(SsyncError::Locked));
        assert_eq!(reader.read(0, 1), Err(SsyncError::Locked));
        assert_eq!(reader.read_next(1), Err(SsyncError::Locked));
    }
}
#[test]
fn length_limits_and_final_digest_fail_closed_including_empty_files() {
    let (f, v) = Fixture::configured();
    let mut bad = f.info(b"chunk authenticates", None);
    bad.content_hash[1] ^= 1;
    let mut empty = f.info(&[], None);
    empty.content_hash[1] ^= 1;
    f.append(vec![
        file(1, 0, "bad", bad),
        file(2, 0, "bad empty", empty),
        dir(3, 0, "folder"),
    ]);
    v.sync_now().unwrap();
    assert!(matches!(
        v.open_file(text(3)),
        Err(SsyncError::InvalidArgument(_))
    ));
    let r = v.open_file(text(1)).unwrap();
    for len in [LIMIT + 1, u32::MAX] {
        for result in [
            v.read_file(text(1), 0, len),
            r.read(0, len),
            r.read_next(len),
        ] {
            assert!(matches!(result, Err(SsyncError::InvalidArgument(_))));
        }
    }
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 0);
    assert_eq!(r.read_next(5).unwrap(), b"chunk");
    for _ in 0..2 {
        assert!(matches!(r.read_next(LIMIT), Err(SsyncError::Corrupt(_))));
    }
    assert!(matches!(
        v.open_file(text(2)).unwrap().read_next(1),
        Err(SsyncError::Corrupt(_))
    ));
}
#[test]
fn old_version_blob_fetched_after_replacement_still_authenticates() {
    let (f, v) = Fixture::configured();
    let info = f.info(b"old", None);
    let blob = info.chunk_id(0).unwrap();
    let seq = f.append(vec![file(1, 0, "old", info)]);
    v.sync_now().unwrap();
    let reader = v.open_file(text(1)).unwrap();
    let mut next = file(1, 0, "next", f.info(b"next", None));
    edit(&mut next).base_seq = seq;
    f.append(vec![next]);
    v.sync_now().unwrap();
    f.remote.store_blob_unchecked(blob, vec![2; 32]);
    assert!(matches!(reader.read_next(10), Err(SsyncError::Corrupt(_))));
    assert!(!f.blob_path(blob).exists());
}
#[test]
fn simultaneous_blob_misses_publish_once_and_lock_discards_a_delayed_thumbnail() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "phone".into())
        .unwrap();
    v.unlock_with_password("pass phrase".into()).unwrap();
    let info = f.info(b"photo", Some(JPEG));
    let seq = f.append(vec![file(1, 0, "p", info)]);
    v.sync_now().unwrap();
    let rx = gate.arm(&[CallKind::GetBlob]);
    thread::scope(|s| {
        let a = s.spawn(|| v.read_file(text(1), 0, 5));
        let b = s.spawn(|| v.open_file(text(1)).unwrap().read_next(5));
        let go1 = rx.recv().unwrap().1;
        let go2 = rx.recv().unwrap().1;
        assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 1);
        go1.send(()).unwrap();
        go2.send(()).unwrap();
        assert_eq!(a.join().unwrap().unwrap(), b"photo");
        assert_eq!(b.join().unwrap().unwrap(), b"photo");
    });
    assert_eq!(v.folder_stats(ROOT_ID.into()).unwrap().local_bytes, 5);
    assert_eq!(v.storage_stats().unwrap().cache_bytes, 46);
    thread::scope(|s| {
        let t = s.spawn(|| v.thumbnail(text(1)));
        let go = rx.recv().unwrap().1;
        assert_eq!(v.read_file(text(1), 0, 5).unwrap(), b"photo");
        assert_eq!(v.search("p".into(), 0, 1).unwrap().len(), 1);
        v.lock().unwrap();
        v.unlock_with_password("pass phrase".into()).unwrap();
        go.send(()).unwrap();
        assert_eq!(t.join().unwrap(), Err(SsyncError::Locked));
    });
    gate.disarm();
    assert_eq!(v.storage_stats().unwrap().thumb_bytes, 0);
    f.append(vec![Op::remove(id(1), seq)]);
    v.sync_now().unwrap();
}
#[test]
fn delayed_read_is_not_published_after_reconfigure_replace_or_unpin() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "a".into()).unwrap();
    v.unlock_with_password("pass phrase".into()).unwrap();
    let seq = f.append(vec![file(1, 0, "x", f.info(b"old", None))]);
    v.sync_now().unwrap();
    for action in 0..3 {
        let rx = gate.arm(&[CallKind::GetBlob]);
        v.set_pinned(text(1), true).unwrap();
        thread::scope(|s| {
            let t = s.spawn(|| {
                if action == 2 {
                    v.pin_download_step(1).map(drop)
                } else {
                    v.read_file(text(1), 0, 1).map(drop)
                }
            });
            let go = rx.recv().unwrap().1;
            match action {
                0 => v.configure(URL.into(), TOKEN.into(), "b".into()).unwrap(),
                1 => {
                    let mut put = file(1, 0, "new", f.info(b"new", None));
                    edit(&mut put).base_seq = seq;
                    f.append(vec![put]);
                    v.sync_now().unwrap();
                }
                _ => v.set_pinned(text(1), false).unwrap(),
            }
            go.send(()).unwrap();
            assert_eq!(t.join().unwrap(), Err(SsyncError::Cancelled));
        });
        gate.disarm();
        let stats = v.storage_stats().unwrap();
        assert_eq!(stats.pinned_bytes + stats.cache_bytes, 0);
    }
}

#[test]
fn pin_publication_and_eviction_are_serialized_locally() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "phone".into())
        .unwrap();
    v.unlock_with_password("pass phrase".into()).unwrap();
    f.append(vec![
        file(1, 0, "p", f.info(b"p", None)),
        file(2, 0, "c", f.info(b"c", None)),
    ]);
    v.sync_now().unwrap();
    for clear in [true, false] {
        v.set_pinned(text(1), true).unwrap();
        v.read_file(text(2), 0, 1).unwrap();
        let rx = gate.arm(&[CallKind::GetBlob]);
        thread::scope(|s| {
            let pin = s.spawn(|| v.pin_download_step(100));
            let go = rx.recv().unwrap().1;
            let evict = || {
                if clear {
                    v.clear_cache()
                } else {
                    v.evict_cache(1)
                }
            };
            assert_eq!(evict().unwrap(), 42);
            go.send(()).unwrap();
            assert!(pin.join().unwrap().unwrap().done);
            assert_eq!(evict().unwrap(), 0);
        });
        gate.disarm();
        assert_eq!(v.storage_stats().unwrap().pinned_bytes, 42);
        v.set_pinned(text(1), false).unwrap();
        assert_eq!(v.clear_cache().unwrap(), 42);
    }
}

#[test]
fn missing_pinned_blob_is_skipped_and_retried_and_stop_errors_propagate() {
    let (f, v) = Fixture::configured();
    let first = f.info(&vec![1; CS + 10], None);
    let missing = first.chunk_id(1).unwrap();
    let bytes = f.remote.get_blob(&missing).unwrap();
    f.remote.remove_blob(&missing);
    f.append(vec![
        file(1, 0, "missing", first),
        file(2, 0, "ok", f.info(b"ok", None)),
    ]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let p = v.pin_download_step(u64::MAX).unwrap();
    assert_eq!(p.failed_files, 1);
    assert_eq!(p.remaining_files, 1);
    assert!(!p.done);
    assert_eq!(
        p.downloaded_bytes,
        CS as u64 + 41 + 43 + 2 * ssync_net::BATCH_FETCH_FRAME_BYTES as u64
    );
    assert_eq!(v.get_node(text(2)).unwrap().local, LocalState::Full);
    for (remote, expect) in [
        (
            RemoteError::Network("lost".into()),
            SsyncError::Network("lost".into()),
        ),
        (RemoteError::InsufficientStorage, SsyncError::NoSpace),
        (RemoteError::Unauthorized, SsyncError::Unauthorized),
    ] {
        f.remote.fail_after(0, 1, remote);
        assert_eq!(v.pin_download_step(u64::MAX), Err(expect));
    }
    f.remote.put_blob(&missing, &bytes).unwrap();
    let p = v.pin_download_step(100).unwrap();
    assert!(p.done);
    assert_eq!(p.failed_files, 0);
    assert_eq!(p.downloaded_bytes, 51);
}
