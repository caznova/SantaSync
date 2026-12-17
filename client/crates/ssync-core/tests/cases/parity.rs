use super::*;
use ssync_core::{
    ByteSource, CancelToken, ConflictKind, ConflictPolicy, NodeKind, PasswordAuth, SsyncError,
    TransferProgress, UploadCandidate, UploadRequest, UploadStatus, VaultState,
};
use ssync_net::{CallKind, RemoteError};
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

struct Source(Vec<u8>);
impl ByteSource for Source {
    fn len(&self) -> ssync_core::Result<u64> {
        Ok(self.0.len() as _)
    }
    fn read(&self, offset: u64, len: u32) -> ssync_core::Result<Vec<u8>> {
        assert!(len <= fmt::blob::WRITER_CHUNK_SIZE);
        // A SAF stream need not fill a requested buffer in one call.
        Ok(self.0[offset as usize..][..len.min(700_000) as usize].to_vec())
    }
}
pub(super) struct Progress<F>(pub(super) F);
impl<F: Fn(u64, u64) + Send + Sync> TransferProgress for Progress<F> {
    fn on_progress(&self, d: u64, t: u64) {
        (self.0)(d, t);
    }
}
pub(super) fn req(name: &str, size: usize, policy: ConflictPolicy) -> UploadRequest {
    UploadRequest {
        parent_id: ROOT_ID.into(),
        name: name.into(),
        mime: "application/octet-stream".into(),
        size: size as _,
        mtime_ms: 23,
        taken_at_ms: 17,
        width: 11,
        height: 12,
        duration_ms: 33,
        thumb: None,
        conflict_policy: policy,
    }
}
fn upload(
    v: &Vault,
    name: &str,
    bytes: &[u8],
    policy: ConflictPolicy,
) -> ssync_core::Result<ssync_core::UploadResult> {
    v.upload_stream(
        req(name, bytes.len(), policy),
        &Source(bytes.to_vec()),
        &Progress(|_, _| {}),
        &CancelToken::new(),
    )
}
fn configured(v: &Vault) {
    v.configure(URL.into(), TOKEN.into(), "test device".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
}

#[test]
fn policy_blocks_uploads_including_empty_file_publication() {
    let (f, v) = Fixture::configured();
    v.set_transfer_policy(ssync_core::TransferPolicy {
        paused: true,
        ..Default::default()
    })
    .unwrap();
    for bytes in [b"".as_slice(), b"data".as_slice()] {
        assert_eq!(
            upload(&v, "blocked", bytes, ConflictPolicy::Skip),
            Err(SsyncError::PolicyBlocked)
        );
    }
    assert_eq!(f.remote.call_count(CallKind::PutBlob), 0);
    assert_eq!(f.remote.log_head().unwrap(), 0);
    v.set_transfer_policy(ssync_core::TransferPolicy::default())
        .unwrap();
    assert_eq!(
        upload(&v, "allowed", b"data", ConflictPolicy::Skip)
            .unwrap()
            .status,
        UploadStatus::Uploaded
    );
}

#[test]
fn streaming_policies_versions_and_mutations() {
    use ConflictPolicy::*;
    let (f, v) = Fixture::configured();
    let source = Source(
        (0..fmt::blob::WRITER_CHUNK_SIZE + 200)
            .map(|i| (i % 251) as u8)
            .collect(),
    );
    let total = source.len().unwrap();
    let calls = Mutex::new(vec![]);
    let name = "sequence.bin";
    let mut request = req(name, total as usize, Skip);
    request.thumb = Some(JPEG.to_vec());
    let written = v
        .upload_stream(
            request,
            &source,
            &Progress(|d, t| {
                assert_eq!(t, total);
                calls.lock().unwrap().push(d);
            }),
            &CancelToken::new(),
        )
        .unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        [0, fmt::blob::WRITER_CHUNK_SIZE as u64, total]
    );
    assert_eq!(written.status, UploadStatus::Uploaded);
    let original = written.node;
    assert_eq!(original.size, total);
    assert_eq!(original.duration_ms, 33);
    let thumb = v.thumbnail(original.id.clone()).unwrap().unwrap();
    assert_eq!(
        image::guess_format(&thumb).unwrap(),
        image::ImageFormat::Jpeg
    );
    let end = total as usize;
    assert_eq!(
        v.read_file_range(original.id.clone(), total - 201, 999)
            .unwrap(),
        source.0[end - 201..]
    );
    let reader = v.open_file(original.id.clone()).unwrap();
    let stats = v.server_stats().unwrap();
    assert_eq!((stats.log_head, stats.blob_count), (1, 3));
    assert!(stats.log_bytes > 0 && stats.blob_bytes > total);
    let skip = upload(&v, name, b"other", Skip).unwrap();
    assert_eq!(
        (skip.status, skip.node.id),
        (UploadStatus::Skipped, original.id.clone())
    );
    assert_eq!(v.server_stats().unwrap(), stats);
    for n in 2..=3 {
        let copy = upload(&v, name, b"copy", KeepBoth).unwrap();
        assert_eq!(copy.status, UploadStatus::KeptBoth);
        assert_eq!(copy.node.name, format!("sequence ({n}).bin"));
        assert_ne!(copy.node.id, original.id);
    }
    let replacement = upload(&v, name, b"new", Overwrite).unwrap();
    assert_eq!(replacement.status, UploadStatus::Overwritten);
    assert_eq!(replacement.node.id, original.id);
    assert_eq!(reader.read(total - 1, 1).unwrap(), source.0[end - 1..]);
    let before = v.node_source(&original.id).unwrap();
    let folder = v.create_folder(ROOT_ID.into(), "album".into()).unwrap();
    let sub = v.create_folder(folder.id.clone(), "sub".into()).unwrap();
    assert!(matches!(
        v.move_nodes(vec![folder.id.clone()], sub.id),
        Err(SsyncError::Conflict(_))
    ));
    assert!(matches!(
        upload(&v, "album", b"", Overwrite),
        Err(SsyncError::Conflict(_))
    ));
    assert!(matches!(
        v.rename_node(original.id.clone(), "album".into()),
        Err(SsyncError::Conflict(_))
    ));
    v.rename_node(original.id.clone(), "edited".into()).unwrap();
    let moved = v
        .move_nodes(vec![original.id.clone()], folder.id.clone())
        .unwrap();
    assert_eq!(moved[0].parent_id, folder.id);
    let after = v.node_source(&original.id).unwrap();
    assert!(after.seq > before.seq);
    assert_eq!(before.file, after.file);
    let hits = v
        .check_upload_conflicts(
            ROOT_ID,
            &[UploadCandidate {
                relative_path: "album/edited".into(),
                kind: NodeKind::File,
                size: 3,
                mtime_ms: 23,
                content_hash: Some(fmt::content_hash(b"new")),
            }],
        )
        .unwrap();
    assert_eq!(hits[0].conflict_kind, ConflictKind::SameName);
    assert!(hits[0].likely_identical);
    assert!(matches!(
        v.delete_nodes(vec![original.id.clone(), ROOT_ID.into()]),
        Err(SsyncError::InvalidArgument(_))
    ));
    assert_eq!(
        v.delete_nodes(vec![original.id.clone(), folder.id.clone(), folder.id])
            .unwrap(),
        2
    );
    assert_eq!(v.get_node(original.id), Err(SsyncError::NotFound));
    assert_eq!(f.remote.log_head().unwrap(), 9);
}

#[test]
fn cancelled_progress_and_source_lock_cannot_publish() {
    let (f, v) = Fixture::configured();
    let cancel = CancelToken::new();
    let src = Source(vec![1; 2048]);
    let request = || req("name", 2048, ConflictPolicy::Skip);
    assert_eq!(
        v.upload_stream(
            request(),
            &src,
            &Progress(|d, _| if d != 0 {
                cancel.cancel();
            }),
            &cancel
        ),
        Err(SsyncError::Cancelled)
    );
    assert_eq!(f.remote.log_head().unwrap(), 0);
    let before = f.remote.blob_ids();
    assert_eq!(
        v.upload_stream(request(), &src, &Progress(|_, _| panic!()), &cancel),
        Err(SsyncError::Cancelled)
    );
    assert_eq!(
        v.upload_stream(
            request(),
            &src,
            &Progress(|_, _| v.lock().unwrap()),
            &CancelToken::new()
        ),
        Err(SsyncError::Locked)
    );
    assert_eq!(f.remote.blob_ids(), before);
    assert_eq!(f.remote.log_head().unwrap(), 0);
    assert_eq!(v.set_transfer_limits(0, 0), Err(SsyncError::Locked));
}

#[test]
fn automatic_thumbnail_is_optional_and_empty_files_work() {
    let (f, v) = Fixture::configured();
    let photo = upload(&v, "photo", JPEG, ConflictPolicy::Skip)
        .unwrap()
        .node;
    assert!(photo.has_thumb);
    let mut request = req("empty", 0, ConflictPolicy::Skip);
    request.thumb = Some(b"not a jpeg".to_vec());
    let empty = v
        .upload_stream(
            request,
            &Source(vec![]),
            &Progress(|d, t| assert_eq!((d, t), (0, 0))),
            &CancelToken::new(),
        )
        .unwrap()
        .node;
    assert!(!empty.has_thumb);
    assert_eq!(f.remote.blob_ids().len(), 2);
    assert!(
        v.open_file(empty.id)
            .unwrap()
            .read_next(4)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn writer_identity_is_lazy_durable_and_follows_authenticated_high_water() {
    let (f, v) = Fixture::configured();
    assert_eq!(
        f.db()
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name='writer_identity'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    v.create_folder(ROOT_ID.into(), "one".into()).unwrap();
    let row = || {
        f.db()
            .query_row("SELECT device_id,counter FROM writer_identity", [], |r| {
                Ok((r.get::<_, fmt::Id>(0)?, r.get::<_, i64>(1)? as u64))
            })
            .unwrap()
    };
    let (device, counter) = row();
    assert_eq!(counter, 1);
    let rec = LogRecord {
        device_id: device.to_vec(),
        device_counter: i64::MAX as u64,
        ops: vec![dir(5, 0, "peer")],
        ..Default::default()
    };
    let rid = fmt::random_id().unwrap();
    let frame = fmt::seal_record(&SECRETS.1.log_key(), SECRETS.0.vault_id(), &rid, &rec).unwrap();
    f.remote.append_log(&rid, &frame, Some(1)).unwrap();
    v.lock().unwrap();
    drop(v);
    let v = f.open();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v.create_folder(ROOT_ID.into(), "two".into()).unwrap();
    assert_eq!(row(), (device, 1 << 63));
    let frame = f
        .remote
        .read_log(2, 1, 1 << 20)
        .unwrap()
        .entries
        .pop()
        .unwrap();
    let rec = fmt::open_record(
        &SECRETS.1.log_key(),
        SECRETS.0.vault_id(),
        &frame.record_id,
        &frame.payload,
    )
    .unwrap();
    assert_eq!(rec.device_id, device);
    assert_eq!(rec.device_counter, 1 << 63);
    assert_eq!(rec.device_name, "device");
    assert_eq!(
        f.db()
            .query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))
            .unwrap(),
        5
    );
}

#[test]
fn head_mismatch_revalidates_sibling_names_before_append() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    configured(&v);
    let rx = gate.arm(&[CallKind::ReadLog]);
    std::thread::scope(|s| {
        let pending = s.spawn(|| v.create_folder(ROOT_ID.into(), "taken".into()));
        let (_, release) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        f.append(vec![dir(1, 0, "taken")]);
        gate.disarm();
        release.send(()).unwrap();
        assert!(matches!(
            pending.join().unwrap(),
            Err(SsyncError::Conflict(_))
        ));
    });
    assert_eq!(f.remote.log_head().unwrap(), 1);
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 1);
    assert_eq!(f.remote.call_count(CallKind::AppendLog), 2); // peer success, conditional loser
}

#[cfg(unix)]
#[test]
fn publish_gap_rejects_an_older_sibling_moved_into_place_during_upload() {
    use ssync_core::folder_sync::{FolderSyncEngine, Selection};

    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    configured(&v);
    let mut sibling = file(1, 0, "other", f.info(b"peer", None));
    let sibling_seq = f.append(vec![sibling.clone()]);
    let root = f.tmp.path().join("source");
    std::fs::create_dir(&root).unwrap();
    let path = root.join("a");
    std::fs::write(&path, b"initial").unwrap();
    let engine = FolderSyncEngine::open(&v, &root, ROOT_ID, Selection::default()).unwrap();
    assert_eq!(engine.sync_once(&CancelToken::new()).unwrap().added, 1);
    let db = f.db();
    db.execute_batch(
        "BEGIN;
         INSERT INTO folder_sync_pending SELECT scope,path,node FROM folder_sync_files WHERE path='a';
         DELETE FROM folder_sync_files WHERE path='a';
         COMMIT;",
    )
    .unwrap();
    std::fs::write(&path, b"local edit").unwrap();

    let put = edit(&mut sibling);
    put.name = "a".into();
    put.base_seq = sibling_seq;
    let rx = gate.arm(&[CallKind::BatchPut, CallKind::PutBlob]);
    let peer_head = std::thread::scope(|s| {
        let pending = s.spawn(|| engine.sync_once(&CancelToken::new()));
        let (_, release) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let head = f.append(vec![sibling]);
        gate.disarm();
        release.send(()).unwrap();
        assert!(matches!(
            pending.join().unwrap(),
            Err(SsyncError::Conflict(_))
        ));
        head
    });
    assert_eq!(f.remote.log_head().unwrap(), peer_head);
    let matches = v.lookup_exact_children(ROOT_ID, "a").unwrap();
    let [original, peer] = matches.as_slice() else {
        panic!("expected two exact siblings");
    };
    assert_eq!(
        v.read_file_range(original.id.clone(), 0, 7).unwrap(),
        b"initial"
    );
    assert_eq!(v.read_file_range(peer.id.clone(), 0, 4).unwrap(), b"peer");
}

#[cfg(unix)]
#[test]
fn folder_delete_refuses_an_ambiguous_leaf_until_peer_sibling_is_removed() {
    use ssync_core::folder_sync::{FolderSyncEngine, Selection};

    let (f, v) = Fixture::configured();
    let root = f.tmp.path().join("source");
    std::fs::create_dir(&root).unwrap();
    let path = root.join("a");
    std::fs::write(&path, b"ours").unwrap();
    let engine = FolderSyncEngine::open(&v, &root, ROOT_ID, Selection::default()).unwrap();
    let cancel = CancelToken::new();
    assert_eq!(engine.sync_once(&cancel).unwrap().added, 1);
    let ours = v.lookup_exact_children(ROOT_ID, "a").unwrap()[0].id.clone();
    let peer = f.append(vec![file(1, 0, "a", f.info(b"theirs", None))]);
    std::fs::remove_file(path).unwrap();

    assert!(matches!(
        engine.sync_once(&cancel),
        Err(SsyncError::Conflict(_))
    ));
    assert_eq!(f.remote.log_head().unwrap(), peer);
    assert_eq!(v.read_file_range(ours, 0, 4).unwrap(), b"ours");
    assert_eq!(v.read_file_range(text(1), 0, 6).unwrap(), b"theirs");

    f.append(vec![Op::remove(id(1), peer)]);
    assert_eq!(engine.sync_once(&cancel).unwrap().deleted, 1);
    assert!(v.lookup_exact_children(ROOT_ID, "a").unwrap().is_empty());
}

#[test]
fn pacing_charges_remote_bytes_and_not_cache_hits() {
    let (_f, v) = Fixture::configured();
    v.set_writer_options(ssync_core::WriterOptions {
        compression: false,
        delta: true,
    })
    .unwrap();
    v.set_transfer_limits(100_000, 100_000).unwrap();
    let t = Instant::now();
    let id = upload(&v, "paced", &[42; 25_000], ConflictPolicy::Skip)
        .unwrap()
        .node
        .id;
    assert!(t.elapsed() >= Duration::from_millis(180));
    let t = Instant::now();
    v.read_file_range(id.clone(), 0, 1).unwrap();
    assert!(t.elapsed() >= Duration::from_millis(180));
    v.set_transfer_limits(1, 1).unwrap(); // A cache hit must not spend 25,000 seconds here.
    assert_eq!(v.read_file_range(id, 0, 1).unwrap(), [42]);
    v.set_transfer_limits(0, 0).unwrap();
}

#[test]
fn create_refuses_nonempty_and_password_changes_are_cas_and_immediate() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().display().to_string();
    let r = MemoryRemote::new();
    let v = Vault::open_with_remote(path.clone(), path, Box::new(r.clone())).unwrap();
    let create = || v.create_vault(URL.into(), TOKEN.into(), "dev".into(), "p1".into());
    let blob = b"cipher";
    let id = fmt::blob_id(blob);
    r.put_blob(&id, blob).unwrap();
    assert!(matches!(create(), Err(SsyncError::Conflict(_))));
    r.remove_blob(&id);
    let key = create().unwrap();
    assert_eq!(v.state(), VaultState::Unlocked);
    assert_eq!(create(), Err(SsyncError::AlreadyInitialized));
    let current = |p: &str| PasswordAuth::CurrentPassword { old: p.into() };
    let before = std::fs::read(root.path().join("header")).unwrap();
    assert_eq!(
        v.change_password(current("wrong"), "new".into()),
        Err(SsyncError::WrongPassword)
    );
    r.fail_after(1, 1, RemoteError::PreconditionFailed);
    assert!(matches!(
        v.change_password(current("p1"), "denied".into()),
        Err(SsyncError::Conflict(_))
    ));
    assert_eq!(std::fs::read(root.path().join("header")).unwrap(), before);
    v.change_password(current("p1"), "p2".into()).unwrap();
    v.lock().unwrap();
    assert_eq!(
        v.unlock_with_password("p1".into()),
        Err(SsyncError::WrongPassword)
    );
    v.unlock_with_password("p2".into()).unwrap();
    v.change_password(PasswordAuth::RecoveryKey { key: key.clone() }, "p3".into())
        .unwrap();
    v.lock().unwrap();
    assert_eq!(
        v.unlock_with_password("p2".into()),
        Err(SsyncError::WrongPassword)
    );
    v.unlock_with_password("p3".into()).unwrap();
    let rotated = v.rotate_recovery_key(current("p3")).unwrap();
    assert_ne!(rotated, key);
    let rotated2 = v
        .rotate_recovery_key(PasswordAuth::RecoveryKey {
            key: rotated.clone(),
        })
        .unwrap();
    assert_ne!(rotated2, rotated);
    v.lock().unwrap();
    assert_eq!(
        v.unlock_with_recovery_key(key),
        Err(SsyncError::WrongPassword)
    );
    assert_eq!(
        v.unlock_with_recovery_key(rotated),
        Err(SsyncError::WrongPassword)
    );
    v.unlock_with_recovery_key(rotated2).unwrap();
    v.lock().unwrap();
    v.unlock_with_password("p3".into()).unwrap();
}

#[test]
fn lost_header_ack_is_confirmed_with_exact_bytes() {
    use ssync_testserver::{Disconnect, TEST_TOKEN, TestServer};
    let f = Fixture::new();
    let peer = TestServer::start().unwrap();
    let http = ssync_net::HttpRemote::new(peer.url(), TEST_TOKEN).unwrap();
    let lost_create = AtomicBool::new(true);
    let lost_change = std::sync::Arc::new(AtomicBool::new(false));
    let armed = lost_change.clone();
    let v = f.open_remote(tap::Tap::new(http, move |k| {
        if (k == CallKind::Stats && lost_create.swap(false, Ordering::AcqRel))
            || (k == CallKind::GetVault && armed.swap(false, Ordering::AcqRel))
        {
            peer.disconnect_once(Disconnect::AfterDispatch);
        }
    }));
    let rk = v
        .create_vault(URL.into(), TOKEN.into(), "d".into(), "initial".into())
        .unwrap();
    lost_change.store(true, Ordering::Release);
    v.change_password(PasswordAuth::RecoveryKey { key: rk }, "changed".into())
        .unwrap();
    v.lock().unwrap();
    v.unlock_with_password("changed".into()).unwrap();
}

#[test]
fn multi_record_selection_revalidates_and_retains_sync_notification() {
    let (f, v) = Fixture::configured();
    f.append((1..=1000).map(|i| dir(i, 0, &format!("f{i}"))).collect());
    f.append(vec![dir(1001, 1, "child"), dir(1002, 0, "destination")]);
    let ids: Vec<_> = (1..=1001).map(text).collect();
    let moved = v.move_nodes(ids.clone(), text(1002)).unwrap();
    assert_eq!(moved.len(), 1001);
    assert!(moved.iter().all(|n| n.parent_id == text(1002)));
    let mut delete = vec![text(1002)];
    delete.extend(ids);
    assert_eq!(v.delete_nodes(delete).unwrap(), 1002);
    assert_eq!(v.child_count(ROOT_ID.into()).unwrap(), 0);
    let sync = v.sync_now().unwrap();
    assert_eq!(
        (sync.head_seq, sync.applied_records, sync.changed),
        (6, 6, true)
    );
    assert!(!v.sync_now().unwrap().changed);
}

#[test]
fn pacing_can_be_interrupted_without_a_second_request() {
    let (f, v) = Fixture::configured();
    let token = CancelToken::new();
    let (start, ready) = std::sync::mpsc::channel();
    v.set_transfer_limits(1, 0).unwrap();
    std::thread::scope(|s| {
        let writing = s.spawn(|| {
            v.upload_stream(
                req("slow", 5000, ConflictPolicy::Skip),
                &Source(vec![0; 5000]),
                &Progress(|done, _| {
                    if done == 0 {
                        start.send(()).unwrap();
                    }
                }),
                &token,
            )
        });
        ready.recv_timeout(Duration::from_secs(10)).unwrap();
        std::thread::sleep(Duration::from_millis(70));
        token.cancel();
        assert_eq!(writing.join().unwrap(), Err(SsyncError::Cancelled));
    });
    assert_eq!(f.remote.call_count(CallKind::PutBlob), 0);
    assert_eq!(f.remote.log_head().unwrap(), 0);
}

#[test]
fn lost_append_ack_retries_identical_frame_before_advancing() {
    use ssync_testserver::{Disconnect, TEST_TOKEN, TestServer};
    let f = Fixture::new();
    let peer = TestServer::with_store(TEST_TOKEN, f.remote.clone()).unwrap();
    let http = ssync_net::HttpRemote::new(peer.url(), TEST_TOKEN).unwrap();
    let armed = AtomicBool::new(true);
    let v = f.open_remote(tap::Tap::new(http, move |k| {
        if k == CallKind::ReadLog && armed.swap(false, Ordering::AcqRel) {
            peer.disconnect_once(Disconnect::AfterDispatch);
        }
    }));
    configured(&v);
    let id = v
        .create_folder(ROOT_ID.into(), "only once".into())
        .unwrap()
        .id;
    assert_eq!(v.node_source(&id).unwrap().seq, 1);
    assert_eq!(f.remote.call_count(CallKind::AppendLog), 2);
    assert_eq!(f.remote.log_head().unwrap(), 1);
}
