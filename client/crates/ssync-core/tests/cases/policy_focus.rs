use super::*;
use ssync_core::{NetworkClass, PolicyBlock, SsyncError, TimeWindow, TransferPolicy};
use ssync_net::CallKind;
use std::{thread, time::Duration};

fn configured(f: &Fixture, gate: &tap::Gate) -> Vault {
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "policy-test".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v
}

#[test]
fn focus_switch_during_pin_blob_prioritizes_subtree_and_retains_verified_progress() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = configured(&f, &gate);
    let a = f.info(&vec![1; CS * 2], None);
    let b = f.info(b"b", None);
    let a_first = f.blob_path(a.chunk_id(0).unwrap());
    let a_second = f.blob_path(a.chunk_id(1).unwrap());
    let b_blob = f.blob_path(b.chunk_id(0).unwrap());
    f.append(vec![
        dir(1, 0, "A"),
        dir(2, 0, "B"),
        dir(3, 2, "nested"),
        file(10, 1, "a", a),
        file(20, 3, "b", b),
    ]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    v.set_active_folder(Some(id(1))).unwrap();
    let events = gate.arm(&[CallKind::GetBlob]);
    thread::scope(|scope| {
        let worker = scope.spawn(|| v.pin_download_step(u64::MAX));
        let (_, release_a) = events.recv_timeout(Duration::from_secs(10)).unwrap();
        v.set_active_folder(Some(id(2))).unwrap();
        release_a.send(()).unwrap();
        let (_, release_b) = events.recv_timeout(Duration::from_secs(10)).unwrap();
        // A's dispatched response was published, not cancelled on focus change.
        assert!(a_first.exists());
        assert!(!a_second.exists());
        release_b.send(()).unwrap();
        let (_, release_a2) = events.recv_timeout(Duration::from_secs(10)).unwrap();
        // The second dispatch was B, despite A's smaller file ID and partial work.
        assert!(b_blob.exists());
        assert!(!a_second.exists());
        gate.disarm();
        release_a2.send(()).unwrap();
        assert!(worker.join().unwrap().unwrap().done);
    });
    assert!(a_second.exists());
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 3);
    assert_eq!(v.pin_download_step(1).unwrap().downloaded_bytes, 0);
}

#[test]
fn focus_drains_active_folder_before_lower_id_background_and_none_restores_order() {
    let (f, v) = Fixture::configured();
    let a = f.info(b"a", None);
    let b = f.info(b"b", None);
    let a_blob = f.blob_path(a.chunk_id(0).unwrap());
    let b_blob = f.blob_path(b.chunk_id(0).unwrap());
    f.append(vec![
        dir(1, 0, "A"),
        dir(2, 0, "B"),
        file(10, 1, "a", a),
        file(20, 2, "b", b),
    ]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    v.set_active_folder(Some(id(2))).unwrap();
    v.pin_download_step(1).unwrap();
    assert!(b_blob.exists());
    assert!(!a_blob.exists());
    v.set_active_folder(None).unwrap();
    assert!(v.pin_download_step(u64::MAX).unwrap().done);
    assert!(a_blob.exists());
}

#[test]
fn closed_schedule_blocks_dispatch_and_all_day_reopens_it() {
    let (f, v) = Fixture::configured();
    f.append(vec![file(1, 0, "scheduled", f.info(b"x", None))]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let opposite = ((now.as_secs() / 60 + 720) % 1440) as u16;
    v.set_transfer_policy(TransferPolicy {
        windows: vec![TimeWindow {
            start_minute: opposite,
            end_minute: opposite + 1,
        }],
        ..Default::default()
    })
    .unwrap();
    assert_eq!(v.pin_download_step(1), Err(SsyncError::PolicyBlocked));
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 0);
    v.set_transfer_policy(TransferPolicy {
        windows: vec![TimeWindow {
            start_minute: 0,
            end_minute: 1440,
        }],
        ..Default::default()
    })
    .unwrap();
    assert!(v.pin_download_step(u64::MAX).unwrap().done);
}

#[test]
fn focus_clearing_and_failed_foreground_do_not_drop_background() {
    let (f, v) = Fixture::configured();
    let a = f.info(b"a", None);
    let b = f.info(b"b", None);
    let a_blob = f.blob_path(a.chunk_id(0).unwrap());
    let b_blob = f.blob_path(b.chunk_id(0).unwrap());
    f.append(vec![
        dir(1, 0, "A"),
        dir(2, 0, "B"),
        file(10, 1, "a", a),
        file(20, 2, "b", b),
    ]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    v.set_active_folder(Some(id(2))).unwrap();
    f.remote.fail_after(0, 1, ssync_net::RemoteError::NotFound);
    let p = v.pin_download_step(u64::MAX).unwrap();
    assert_eq!(p.failed_files, 1);
    assert!(a_blob.exists());
    assert!(!b_blob.exists());
    v.set_active_folder(None).unwrap();
    assert!(v.pin_download_step(u64::MAX).unwrap().done);
    assert!(b_blob.exists());
}

#[test]
fn policy_blocks_pin_and_thumbnail_dispatch_but_preserves_cache_and_queue() {
    let (f, v) = Fixture::configured();
    let info = f.info(&vec![1; CS * 2], Some(JPEG));
    f.append(vec![file(1, 0, "pinned", info)]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    v.pin_download_step(1).unwrap();
    v.set_active_folder(Some(fmt::ROOT_ID)).unwrap();
    v.set_transfer_policy(TransferPolicy {
        wifi_lan_only: true,
        ..Default::default()
    })
    .unwrap();
    let before = f.remote.call_count(CallKind::GetBlob);
    assert_eq!(
        v.transfer_policy_block().unwrap(),
        Some(PolicyBlock::Network)
    );
    assert_eq!(
        v.pin_download_step(u64::MAX),
        Err(SsyncError::PolicyBlocked)
    );
    assert_eq!(v.thumbnail(text(1)), Err(SsyncError::PolicyBlocked));
    assert_eq!(f.remote.call_count(CallKind::GetBlob), before);
    assert_eq!(v.read_file(text(1), 0, 10).unwrap(), vec![1; 10]);
    assert_eq!(v.pin_download_step(0).unwrap().remaining_bytes, CS as u64);
    v.set_network_class(NetworkClass::Lan).unwrap();
    assert!(v.pin_download_step(u64::MAX).unwrap().done);
    v.set_transfer_policy(TransferPolicy {
        paused: true,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(v.thumbnail(text(1)).unwrap(), Some(JPEG.to_vec()));
    assert!(v.pin_download_step(1).unwrap().done);
}

#[test]
fn pause_during_reply_keeps_completed_blob_and_resume_fetches_only_remaining() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = configured(&f, &gate);
    let info = f.info(&vec![3; CS * 2], None);
    let first = f.blob_path(info.chunk_id(0).unwrap());
    f.append(vec![file(1, 0, "large", info)]);
    v.sync_now().unwrap();
    v.set_pinned(ROOT_ID.into(), true).unwrap();
    let events = gate.arm(&[CallKind::GetBlob]);
    thread::scope(|s| {
        let w = s.spawn(|| v.pin_download_step(u64::MAX));
        let (_, release) = events.recv_timeout(Duration::from_secs(10)).unwrap();
        v.set_transfer_policy(TransferPolicy {
            paused: true,
            ..Default::default()
        })
        .unwrap();
        gate.disarm();
        release.send(()).unwrap();
        assert_eq!(w.join().unwrap(), Err(SsyncError::PolicyBlocked));
    });
    assert!(first.exists());
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 1);
    v.set_transfer_policy(TransferPolicy::default()).unwrap();
    assert!(v.pin_download_step(u64::MAX).unwrap().done);
    assert_eq!(f.remote.call_count(CallKind::GetBlob), 2);
}

#[test]
fn focus_and_policy_validate_atomically_and_are_session_scoped() {
    let (f, v) = Fixture::configured();
    f.append(vec![
        dir(1, 0, "folder"),
        file(2, 0, "file", f.info(b"x", None)),
    ]);
    v.sync_now().unwrap();
    v.set_active_folder(Some(id(1))).unwrap();
    assert!(matches!(
        v.set_active_folder(Some(id(2))),
        Err(SsyncError::InvalidArgument(_))
    ));
    assert_eq!(v.set_active_folder(Some(id(3))), Err(SsyncError::NotFound));
    assert_eq!(v.active_folder().unwrap(), Some(id(1)));
    v.set_transfer_policy(TransferPolicy {
        paused: true,
        ..Default::default()
    })
    .unwrap();
    assert!(
        v.set_transfer_policy(TransferPolicy {
            windows: vec![TimeWindow {
                start_minute: 0,
                end_minute: 0
            }],
            ..Default::default()
        })
        .is_err()
    );
    assert_eq!(
        v.transfer_policy_block().unwrap(),
        Some(PolicyBlock::Paused)
    );
    let key = v.export_session_key().unwrap();
    v.lock().unwrap();
    assert_eq!(v.set_active_folder(None), Err(SsyncError::Locked));
    assert_eq!(
        v.set_network_class(NetworkClass::Lan),
        Err(SsyncError::Locked)
    );
    assert_eq!(
        v.set_transfer_policy(TransferPolicy::default()),
        Err(SsyncError::Locked)
    );
    v.unlock_with_session_key(key).unwrap();
    assert_eq!(v.active_folder().unwrap(), None);
    assert_eq!(v.transfer_policy_block().unwrap(), None);
    v.set_transfer_policy(TransferPolicy {
        wifi_lan_only: true,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        v.transfer_policy_block().unwrap(),
        Some(PolicyBlock::Network)
    );
}
