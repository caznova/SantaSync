use super::*;
use ssync_net::MemoryRemote;
use ssync_writer::{ImportOptions, Writer};
use std::{fs, path::Path};
use tempfile::tempdir;

fn injected(dir: &Path, remote: MemoryRemote) -> Vault {
    Vault(
        ssync_core::Vault::open_with_remote(
            dir.join("data").to_str().unwrap().to_owned(),
            dir.join("cache").to_str().unwrap().to_owned(),
            Box::new(remote),
        )
        .unwrap(),
    )
}

#[test]
fn focus_policy_ffi_validation_and_session_lifetime() {
    let tmp = tempdir().unwrap();
    let v = injected(tmp.path(), MemoryRemote::new());
    v.create_vault("memory".into(), "token".into(), "ffi".into(), "pw".into())
        .unwrap();
    let root = ssync_core::ROOT_ID.to_owned();
    v.set_active_folder(Some(root.clone())).unwrap();
    assert_eq!(v.active_folder().unwrap(), Some(root));
    for bad in [
        "",
        "00",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
    ] {
        assert!(matches!(
            v.set_active_folder(Some(bad.into())),
            Err(SsyncError::InvalidArgument(_))
        ));
    }
    let owner = v.begin_focus().unwrap();
    assert!(
        v.replace_focus(owner.clone(), 1, Some(ssync_core::ROOT_ID.into()), vec![])
            .unwrap()
    );
    assert!(!v.replace_focus(owner.clone(), 1, None, vec![]).unwrap());
    assert!(v.pin_foreground(ssync_core::ROOT_ID.into()).unwrap());
    assert!(v.thumbnail_step(owner.clone()).unwrap().is_empty());
    assert!(
        v.thumbnail_step_budgeted(owner.clone(), 1 << 20)
            .unwrap()
            .is_empty()
    );
    assert!(v.release_focus(owner.clone()).unwrap());
    assert_eq!(
        v.thumbnail_step_budgeted(owner.clone(), 1 << 20),
        Err(SsyncError::Cancelled)
    );
    assert_eq!(v.thumbnail_step(owner), Err(SsyncError::Cancelled));
    v.set_transfer_policy(TransferPolicy {
        wifi_lan_only: true,
        paused: false,
        windows: vec![],
    })
    .unwrap();
    assert_eq!(
        v.transfer_policy_block().unwrap(),
        Some(PolicyBlock::Network)
    );
    v.set_network_class(NetworkClass::Wifi).unwrap();
    assert_eq!(v.transfer_policy_block().unwrap(), None);
    v.set_active_folder(None).unwrap();
    assert_eq!(v.active_folder().unwrap(), None);
    v.lock().unwrap();
    assert_eq!(v.set_active_folder(None), Err(SsyncError::Locked));
    assert_eq!(v.transfer_policy_block(), Err(SsyncError::Locked));
}

#[test]
fn probe_empty_remote_does_not_configure() {
    let tmp = tempdir().unwrap();
    let v = injected(tmp.path(), MemoryRemote::new());
    assert!(
        !v.probe_server("memory".into(), "test".into())
            .unwrap()
            .vault_initialized
    );
    assert_eq!(
        v.configure("memory".into(), "test".into(), "ffi".into()),
        Err(SsyncError::NotFound)
    );
    assert_eq!(v.state(), VaultState::NotConfigured);
    assert_eq!(v.export_session_key(), Err(SsyncError::NotConfigured));
}

struct FailingSource;
impl ByteSource for FailingSource {
    fn len(&self) -> Result<u64> {
        Ok(1)
    }
    fn read(&self, _: u64, _: u32) -> Result<Vec<u8>> {
        Err(SsyncError::Io("source closed".into()))
    }
}
struct Meter;
impl TransferProgress for Meter {
    fn on_progress(&self, done: u64, total: u64) {
        assert_eq!((done, total), (0, 1));
    }
}
#[test]
fn source_failure_and_cancel_do_not_commit_and_invalid_hash_is_typed() {
    let dir = tempdir().unwrap();
    let v = injected(dir.path(), MemoryRemote::new());
    v.create_vault("memory".into(), "token".into(), "ffi".into(), "pw".into())
        .unwrap();
    let root = ssync_core::ROOT_ID.to_owned();
    let req = || UploadRequest {
        parent_id: root.clone(),
        name: "one".into(),
        mime: "text/plain".into(),
        size: 1,
        mtime_ms: 0,
        taken_at_ms: 0,
        width: 0,
        height: 0,
        duration_ms: 0,
        thumb: None,
        conflict_policy: ConflictPolicy::Skip,
    };
    let token = CancelToken::new();
    let run = || {
        v.upload_stream(
            req(),
            Arc::new(FailingSource),
            Arc::new(Meter),
            token.clone(),
        )
    };
    assert_eq!(run(), Err(SsyncError::Io("source closed".into())));
    token.cancel();
    assert_eq!(run(), Err(SsyncError::Cancelled));
    let bad = || {
        vec![UploadCandidate {
            relative_path: "one".into(),
            kind: NodeKind::File,
            size: 1,
            mtime_ms: 0,
            content_hash: Some(vec![0; 31]),
        }]
    };
    assert!(matches!(
        v.check_upload_conflicts(root.clone(), bad()),
        Err(SsyncError::InvalidArgument(_))
    ));
    assert_eq!(v.server_stats().unwrap().log_head, 0);
    v.lock().unwrap();
    assert!(matches!(
        v.check_upload_conflicts(root, bad()),
        Err(SsyncError::Locked)
    ));
}

#[test]
fn transfer_options_defer_busy_for_single_and_queue_drivers() {
    use ssync_net::{CallKind, RemoteError};
    use std::time::Duration;

    const SIZE: u32 = 256 * 1024;
    struct BusySource(MemoryRemote);
    impl ByteSource for BusySource {
        fn len(&self) -> Result<u64> {
            Ok(SIZE.into())
        }
        fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>> {
            assert_eq!((offset, len), (0, SIZE));
            self.0.fail_after(
                0,
                3,
                RemoteError::RateLimited {
                    code: "upload_busy".into(),
                    retry_after: Some(Duration::ZERO),
                },
            );
            Ok(vec![42; len as usize])
        }
    }
    struct Sources(u64, Arc<BusySource>);
    impl TransferSources for Sources {
        fn open(&self, job: u64) -> Result<Arc<dyn ByteSource>> {
            assert_eq!(job, self.0);
            Ok(self.1.clone())
        }
    }
    struct Progress;
    impl TransferProgress for Progress {
        fn on_progress(&self, _: u64, _: u64) {}
    }

    let tmp = tempdir().unwrap();
    let remote = MemoryRemote::new();
    let v = injected(tmp.path(), remote.clone());
    v.create_vault("memory".into(), "token".into(), "ffi".into(), "pw".into())
        .unwrap();
    v.set_writer_options(transfer::WriterOptions {
        compression: false,
        delta: false,
    })
    .unwrap();
    let job = v
        .transfer_enqueue(UploadRequest {
            parent_id: ssync_core::ROOT_ID.into(),
            name: "busy.bin".into(),
            mime: "application/octet-stream".into(),
            size: SIZE.into(),
            mtime_ms: 0,
            taken_at_ms: 0,
            width: 0,
            height: 0,
            duration_ms: 0,
            thumb: None,
            conflict_policy: ConflictPolicy::Skip,
        })
        .unwrap();
    let options = TransferRunOptions {
        upload_busy: UploadBusyPolicy::Defer,
    };
    let source = Arc::new(BusySource(remote.clone()));
    for queue in [false, true] {
        let before = remote.call_count(CallKind::PutBlob);
        let progress = Arc::new(Progress);
        let cancel = CancelToken::new();
        let result = if queue {
            v.transfer_run_queue_with_options(
                1,
                Arc::new(Sources(job, source.clone())),
                progress,
                cancel,
                options,
            )
            .map(|_| ())
        } else {
            v.transfer_run_with_options(job, source.clone(), progress, cancel, options)
                .map(|_| ())
        };
        assert_eq!(
            result,
            Err(SsyncError::UploadBusy {
                retry_after: Some(Duration::ZERO)
            })
        );
        assert_eq!(remote.call_count(CallKind::PutBlob) - before, 1);
        remote.fail_after(0, 0, RemoteError::NotFound);
        let persisted = v.transfer_list(0, 1).unwrap().pop().unwrap();
        assert_eq!(
            (persisted.state, persisted.bytes_done),
            (TransferState::Queued, 0)
        );
    }
}

#[test]
fn recovery_session_reads_and_cache_survive_reopen() {
    let tmp = tempdir().unwrap();
    let remote = MemoryRemote::new();
    let (writer, recovery) = Writer::create(&remote, "test password").unwrap();
    let source = tmp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("photo.txt"), b"source bytes").unwrap();
    let report = writer
        .import(
            &source,
            &tmp.path().join("writer"),
            &ImportOptions::default(),
            |_| {},
        )
        .unwrap();
    assert!(report.is_success());
    let v = injected(tmp.path(), remote.clone());
    v.configure("memory".into(), "test".into(), "ffi".into())
        .unwrap();
    assert_eq!(v.sync_now(), Err(SsyncError::Locked));
    v.unlock_with_recovery_key(recovery.to_text().to_string())
        .unwrap();
    assert!(v.sync_now().unwrap().changed);
    let id = v.search("photo".into(), 0, 1).unwrap().pop().unwrap().id;
    assert_eq!(v.read_file(id.clone(), 7, 50).unwrap(), b"bytes");
    let key = v.export_session_key().unwrap();
    drop(v);

    let v = injected(tmp.path(), remote);
    assert_eq!(v.state(), VaultState::Locked);
    v.unlock_with_session_key(key).unwrap();
    assert_eq!(v.get_node(id.clone()).unwrap().local, LocalState::Full);
    assert_eq!(v.thumbnail(id).unwrap(), None);
    assert!(v.clear_cache().unwrap() > 0);
    v.reset().unwrap();
    assert_eq!(v.state(), VaultState::NotConfigured);
}

struct Tally(std::sync::Mutex<u32>);
impl TransferProgress for Tally {
    fn on_progress(&self, done: u64, total: u64) {
        assert!(done <= total);
        *self.0.lock().unwrap() += 1;
    }
}

#[test]
fn export_queue_ffi_surface_runs_file_and_tree_jobs_and_retires_on_lock() {
    let tmp = tempdir().unwrap();
    let remote = MemoryRemote::new();
    let (writer, recovery) = Writer::create(&remote, "test password").unwrap();
    let source = tmp.path().join("source");
    fs::create_dir_all(source.join("album")).unwrap();
    fs::write(source.join("photo.txt"), b"source bytes").unwrap();
    fs::write(source.join("album").join("one.txt"), b"one").unwrap();
    let report = writer
        .import(
            &source,
            &tmp.path().join("writer"),
            &ImportOptions::default(),
            |_| {},
        )
        .unwrap();
    assert!(report.is_success());
    let v = injected(tmp.path(), remote);
    v.configure("memory".into(), "test".into(), "ffi".into())
        .unwrap();
    v.unlock_with_recovery_key(recovery.to_text().to_string())
        .unwrap();
    v.sync_now().unwrap();
    let photo = v.search("photo".into(), 0, 1).unwrap().pop().unwrap();
    let album = v.search("album".into(), 0, 1).unwrap().pop().unwrap();
    assert_eq!(photo.kind, NodeKind::File);
    assert_eq!(album.kind, NodeKind::Dir);
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    let out_s = out.to_str().unwrap().to_owned();
    assert!(matches!(
        v.export_enqueue_file(album.id.clone(), out_s.clone(), None),
        Err(SsyncError::InvalidArgument(_))
    ));
    assert!(matches!(
        v.export_enqueue_file(
            photo.id.clone(),
            tmp.path().join("data").to_str().unwrap().into(),
            None
        ),
        Err(SsyncError::InvalidArgument(_))
    ));
    let file_job = v
        .export_enqueue_file(photo.id.clone(), out_s.clone(), None)
        .unwrap();
    let tree_job = v
        .export_enqueue_tree(album.id.clone(), out_s.clone(), Some("Trip".into()))
        .unwrap();
    let jobs = v.export_list(0, 10).unwrap();
    assert_eq!(
        jobs.iter().map(|j| j.id).collect::<Vec<_>>(),
        [tree_job, file_job]
    );
    assert_eq!(
        (
            jobs[1].kind,
            jobs[1].state,
            jobs[1].name.as_str(),
            jobs[1].dest_dir.as_str(),
            jobs[1].node_id.as_str()
        ),
        (
            ExportKind::File,
            TransferState::Queued,
            "photo.txt",
            out_s.as_str(),
            photo.id.as_str()
        )
    );
    assert_eq!(
        (
            jobs[0].kind,
            jobs[0].name.as_str(),
            jobs[0].feeding,
            jobs[0].files_total
        ),
        (ExportKind::Tree, "Trip", true, 0)
    );
    assert!(matches!(
        v.export_list(0, 1001),
        Err(SsyncError::InvalidArgument(_))
    ));
    assert!(matches!(
        v.export_run_queue(0, Arc::new(Tally(Default::default())), CancelToken::new()),
        Err(SsyncError::InvalidArgument(_))
    ));
    let progress = Arc::new(Tally(Default::default()));
    assert_eq!(
        v.export_run_queue(10, progress.clone(), CancelToken::new())
            .unwrap(),
        2
    );
    assert!(*progress.0.lock().unwrap() >= 2);
    assert_eq!(fs::read(out.join("photo.txt")).unwrap(), b"source bytes");
    assert_eq!(fs::read(out.join("Trip").join("one.txt")).unwrap(), b"one");
    assert_eq!(fs::read_dir(&out).unwrap().count(), 2);
    let jobs = v.export_list(0, 10).unwrap();
    assert!(
        jobs.iter()
            .all(|j| j.state == TransferState::Done && j.error.is_none())
    );
    assert_eq!(
        (
            jobs[0].feeding,
            jobs[0].files_total,
            jobs[0].files_done,
            jobs[0].bytes_done
        ),
        (false, 1, 1, 3)
    );
    assert_eq!(jobs[1].bytes_done, 12);
    // Terminal jobs ignore cancel/resume; removal forgets them and keeps outputs.
    v.export_cancel(file_job).unwrap();
    v.export_resume(file_job).unwrap();
    assert_eq!(job_state(&v, file_job), TransferState::Done);
    v.export_remove(file_job).unwrap();
    assert_eq!(v.export_remove(file_job), Err(SsyncError::NotFound));
    assert_eq!(v.export_list(0, 10).unwrap().len(), 1);
    v.lock().unwrap();
    assert_eq!(v.export_list(0, 1), Err(SsyncError::Locked));
    assert!(v.export_enqueue_file(photo.id, out_s, None).is_err());
    assert_eq!(
        v.export_run_queue(1, progress, CancelToken::new()),
        Err(SsyncError::Locked)
    );
    assert_eq!(fs::read(out.join("photo.txt")).unwrap(), b"source bytes");
}

fn job_state(v: &Vault, id: u64) -> TransferState {
    v.export_list(0, 1000)
        .unwrap()
        .into_iter()
        .find(|j| j.id == id)
        .unwrap()
        .state
}

/// The FFI binding forwards the snapshot and the shared `CancelToken`: a
/// cancelled token refuses before any remote call or journal write, a stale
/// snapshot is still a typed `Conflict`, and the legacy entry point stays.
#[test]
fn gc_retry_cancellable_binding_refuses_cancelled_and_stale() {
    let dir = tempdir().unwrap();
    let remote = MemoryRemote::new();
    let v = injected(dir.path(), remote.clone());
    v.create_vault("memory".into(), "token".into(), "ffi".into(), "pw".into())
        .unwrap();
    let stale = GcPendingSnapshot {
        scope: "missing".into(),
        generation: "missing".into(),
        manifest: "0".repeat(64),
        request_id: "0".repeat(32),
        head: 0,
    };
    let before = remote.call_count(ssync_net::CallKind::Features);
    let cancel = CancelToken::new();
    assert!(matches!(
        v.gc_declare_retry_if_current_cancellable(stale.clone(), cancel.clone()),
        Err(SsyncError::Conflict { .. })
    ));
    cancel.cancel();
    assert!(cancel.is_cancelled());
    assert!(matches!(
        v.gc_declare_retry_if_current_cancellable(stale.clone(), cancel),
        Err(SsyncError::Cancelled)
    ));
    assert!(matches!(
        v.gc_declare_retry_if_current(stale),
        Err(SsyncError::Conflict { .. })
    ));
    assert_eq!(remote.call_count(ssync_net::CallKind::Features), before);
    assert_eq!(v.gc_declare_pending().unwrap(), None);
}

/// The additive `gc_declare_cancellable` binding forwards the shared token: a
/// cancelled token refuses before any remote call or journal write, a live
/// token behaves like the unchanged `gc_declare`, which stays exported.
#[test]
fn gc_declare_cancellable_binding_refuses_cancelled_and_keeps_legacy() {
    let dir = tempdir().unwrap();
    let remote = MemoryRemote::new();
    let v = injected(dir.path(), remote.clone());
    v.create_vault("memory".into(), "token".into(), "ffi".into(), "pw".into())
        .unwrap();
    let before = remote.call_count(ssync_net::CallKind::Features);
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(matches!(
        v.gc_declare_cancellable(cancel),
        Err(SsyncError::Cancelled)
    ));
    assert_eq!(remote.call_count(ssync_net::CallKind::Features), before);
    assert_eq!(v.gc_declare_pending().unwrap(), None);
    let live = v.gc_declare_cancellable(CancelToken::new()).unwrap();
    assert_eq!(live, v.gc_declare().unwrap());
    assert_eq!(v.gc_declare_pending().unwrap(), None);
}

/// The FFI binding forwards compare-and-discard: an absent or foreign
/// snapshot is a typed `Conflict` with no remote call and no journal.
#[test]
fn gc_discard_if_current_binding_refuses_absent() {
    let dir = tempdir().unwrap();
    let remote = MemoryRemote::new();
    let v = injected(dir.path(), remote.clone());
    v.create_vault("memory".into(), "token".into(), "ffi".into(), "pw".into())
        .unwrap();
    let absent = GcPendingSnapshot {
        scope: "missing".into(),
        generation: "missing".into(),
        manifest: "0".repeat(64),
        request_id: "0".repeat(32),
        head: 0,
    };
    let before = remote.call_count(ssync_net::CallKind::Features);
    assert!(matches!(
        v.gc_declare_discard_if_current(absent),
        Err(SsyncError::Conflict { .. })
    ));
    assert_eq!(remote.call_count(ssync_net::CallKind::Features), before);
    assert_eq!(v.gc_declare_pending().unwrap(), None);
    assert_eq!(v.gc_declare_mismatched().unwrap(), None);
    v.lock().unwrap();
    assert!(matches!(v.gc_declare_mismatched(), Err(SsyncError::Locked)));
}

/// The binding forwards `eligible` unchanged: an empty set runs nothing (never
/// all) and oversized ids or lists map to public `InvalidArgument`, both before
/// any source open, progress callback, remote call or job mutation.
#[test]
fn transfer_run_queue_eligible_binding_empty_and_oversized_ids() {
    use ssync_net::CallKind;
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

    struct Calls(AtomicU32);
    impl TransferSources for Calls {
        fn open(&self, _: u64) -> Result<Arc<dyn ByteSource>> {
            self.0.fetch_add(1, SeqCst);
            Err(SsyncError::Io("must not open".into()))
        }
    }
    impl TransferProgress for Calls {
        fn on_progress(&self, _: u64, _: u64) {
            self.0.fetch_add(1, SeqCst);
        }
    }

    let tmp = tempdir().unwrap();
    let remote = MemoryRemote::new();
    let v = injected(tmp.path(), remote.clone());
    v.create_vault("memory".into(), "token".into(), "ffi".into(), "pw".into())
        .unwrap();
    let job = v
        .transfer_enqueue(UploadRequest {
            parent_id: ssync_core::ROOT_ID.into(),
            name: "q.bin".into(),
            mime: "application/octet-stream".into(),
            size: 1,
            mtime_ms: 0,
            taken_at_ms: 0,
            width: 0,
            height: 0,
            duration_ms: 0,
            thumb: None,
            conflict_policy: ConflictPolicy::Skip,
        })
        .unwrap();
    let puts = remote.call_count(CallKind::PutBlob);
    let calls = Arc::new(Calls(AtomicU32::new(0)));
    let run = |ids: Vec<u64>| {
        v.transfer_run_queue_eligible(ids, 1, calls.clone(), calls.clone(), CancelToken::new())
    };
    assert_eq!(run(vec![]), Ok(0));
    for ids in [
        vec![i64::MAX as u64 + 1],
        vec![job, u64::MAX],
        vec![job; 1001],
    ] {
        assert!(matches!(run(ids), Err(SsyncError::InvalidArgument(_))));
    }
    assert_eq!(calls.0.load(SeqCst), 0);
    assert_eq!(remote.call_count(CallKind::PutBlob), puts);
    let j = v.transfer_list(0, 1).unwrap().pop().unwrap();
    assert_eq!(
        (j.id, j.state, j.bytes_done),
        (job, TransferState::Queued, 0)
    );
}

#[test]
fn transfer_run_queue_prequeued_focus_preempts_at_window_boundary() {
    use ssync_net::CallKind::{HasBlob, PutBlob};
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;

    const CHUNK: u64 = 4 << 20;
    const PREFIX: u64 = 4 * CHUNK;
    const A: u64 = PREFIX + 1000;
    const B: u64 = 256 << 10;
    const TIMEOUT: Duration = Duration::from_secs(15);

    struct Sources {
        a: u64,
        b: u64,
        opens: Mutex<Vec<u64>>,
        events: mpsc::Sender<(u64, u64, mpsc::Sender<()>)>,
    }
    struct Bytes {
        size: u64,
        first: bool,
        events: mpsc::Sender<(u64, u64, mpsc::Sender<()>)>,
    }
    impl TransferSources for Sources {
        fn open(&self, job: u64) -> Result<Arc<dyn ByteSource>> {
            assert!(job == self.a || job == self.b);
            let mut opens = self.opens.lock().unwrap();
            opens.push(job);
            Ok(Arc::new(Bytes {
                size: if job == self.a { A } else { B },
                first: opens.len() == 1,
                events: self.events.clone(),
            }))
        }
    }
    impl ByteSource for Bytes {
        fn len(&self) -> Result<u64> {
            Ok(self.size)
        }
        fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>> {
            if self.size == B || offset == PREFIX || (self.first && offset == 3 * CHUNK) {
                let (release, held) = mpsc::channel();
                self.events.send((self.size, offset, release)).unwrap();
                held.recv_timeout(TIMEOUT).unwrap();
            }
            Ok(vec![
                if self.size == B {
                    42
                } else {
                    (offset / CHUNK) as u8
                };
                len as usize
            ])
        }
    }

    for switch in [false, true] {
        let tmp = tempdir().unwrap();
        let remote = MemoryRemote::new();
        let v = injected(tmp.path(), remote.clone());
        v.create_vault("memory".into(), "token".into(), "ffi".into(), "pw".into())
            .unwrap();
        v.set_writer_options(transfer::WriterOptions {
            compression: false,
            delta: false,
        })
        .unwrap();
        let enqueue = |name: &str, size| {
            let folder = v
                .create_folder(ssync_core::ROOT_ID.into(), name.into())
                .unwrap();
            let id = v
                .transfer_enqueue(UploadRequest {
                    parent_id: folder.id.clone(),
                    name: format!("{name}.bin"),
                    mime: "application/octet-stream".into(),
                    size,
                    mtime_ms: 0,
                    taken_at_ms: 0,
                    width: 0,
                    height: 0,
                    duration_ms: 0,
                    thumb: None,
                    conflict_policy: ConflictPolicy::Skip,
                })
                .unwrap();
            (id, folder.id)
        };
        let (a, fa) = enqueue("A", A);
        let (b, fb) = enqueue("B", B);
        let owner = v.begin_focus().unwrap();
        assert!(
            v.replace_focus(owner.clone(), 1, Some(fa.clone()), vec![])
                .unwrap()
        );
        let (events, reads) = mpsc::channel();
        let sources = Arc::new(Sources {
            a,
            b,
            opens: Mutex::default(),
            events,
        });
        let puts = remote.call_count(PutBlob);
        let probes = remote.call_count(HasBlob);
        let jobs = || {
            let mut jobs = v.transfer_list(0, 3).unwrap();
            jobs.sort_by_key(|j| j.id);
            assert_eq!(jobs.iter().map(|j| j.id).collect::<Vec<_>>(), [a, b]);
            jobs
        };
        let hold = |expected, bytes, calls| {
            let (size, offset, release) = reads.recv_timeout(TIMEOUT).unwrap();
            assert_eq!((size, offset), expected);
            let rows = jobs();
            assert!(rows.iter().all(|j| j.state == TransferState::Running));
            let acked = (rows[0].bytes_done, rows[1].bytes_done);
            let counts = (
                remote.call_count(PutBlob) - puts,
                remote.call_count(HasBlob) - probes,
            );
            eprintln!("switch={switch} held={expected:?} acked={acked:?} puts/probes={counts:?}");
            assert_eq!(acked, bytes);
            assert_eq!(counts, calls);
            release
        };
        std::thread::scope(|s| {
            let worker = s.spawn(|| {
                v.transfer_run_queue(
                    16,
                    sources.clone(),
                    Arc::new(Tally(Default::default())),
                    CancelToken::new(),
                )
            });
            let held = hold((A, 3 * CHUNK), (0, 0), (0, 0));
            assert!(
                v.replace_focus(owner, 2, Some(if switch { fb } else { fa }), vec![])
                    .unwrap()
            );
            held.send(()).unwrap();
            if switch {
                hold((B, 0), (PREFIX, 0), (4, 0)).send(()).unwrap();
                hold((A, PREFIX), (PREFIX, B), (5, 4)).send(()).unwrap();
            } else {
                hold((A, PREFIX), (PREFIX, 0), (4, 0)).send(()).unwrap();
                hold((B, 0), (A, 0), (5, 0)).send(()).unwrap();
            }
            assert_eq!(worker.join().unwrap(), Ok(2));
        });
        let expected = if switch { vec![a, b, a] } else { vec![a, b] };
        assert_eq!(*sources.opens.lock().unwrap(), expected);
        assert_eq!(remote.call_count(PutBlob) - puts, 6);
        assert_eq!(
            remote.call_count(HasBlob) - probes,
            if switch { 4 } else { 0 }
        );
        let rows = jobs();
        assert_ne!(rows[0].node_id, rows[1].node_id);
        for (job, size) in rows.iter().zip([A, B]) {
            assert_eq!(job.state, TransferState::Done);
            assert_eq!((job.size, job.bytes_done), (size, size));
            assert!(job.error.is_none());
        }
        assert_eq!(
            v.read_file(rows[0].node_id.clone(), PREFIX - 1, 2).unwrap(),
            [3, 4]
        );
        assert_eq!(
            v.read_file(rows[1].node_id.clone(), 0, B as u32).unwrap(),
            vec![42; B as usize]
        );
    }
}

#[test]
fn transfer_run_queue_eligible_binding_runs_only_listed_job() {
    const PAYLOAD: &[u8] = b"eligible bytes";

    struct Bytes;
    impl ByteSource for Bytes {
        fn len(&self) -> Result<u64> {
            Ok(PAYLOAD.len() as u64)
        }
        fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>> {
            assert_eq!((offset, len as usize), (0, PAYLOAD.len()));
            Ok(PAYLOAD.to_vec())
        }
    }
    #[derive(Default)]
    struct Sources(std::sync::Mutex<Vec<u64>>);
    impl TransferSources for Sources {
        fn open(&self, job: u64) -> Result<Arc<dyn ByteSource>> {
            self.0.lock().unwrap().push(job);
            Ok(Arc::new(Bytes))
        }
    }

    let tmp = tempdir().unwrap();
    let v = injected(tmp.path(), MemoryRemote::new());
    v.create_vault("memory".into(), "token".into(), "ffi".into(), "pw".into())
        .unwrap();
    let enqueue = |name: &str| {
        v.transfer_enqueue(UploadRequest {
            parent_id: ssync_core::ROOT_ID.into(),
            name: name.into(),
            mime: "application/octet-stream".into(),
            size: PAYLOAD.len() as u64,
            mtime_ms: 0,
            taken_at_ms: 0,
            width: 0,
            height: 0,
            duration_ms: 0,
            thumb: None,
            conflict_policy: ConflictPolicy::Skip,
        })
        .unwrap()
    };
    let older = enqueue("older.bin");
    let eligible = enqueue("eligible.bin");
    let job = |id| {
        v.transfer_list(0, 2)
            .unwrap()
            .into_iter()
            .find(|j| j.id == id)
            .unwrap()
    };
    let before = job(older);
    assert_eq!((before.state, before.bytes_done), (TransferState::Queued, 0));
    let sources = Arc::new(Sources::default());
    assert_eq!(
        v.transfer_run_queue_eligible(
            vec![eligible],
            2,
            sources.clone(),
            Arc::new(Tally(Default::default())),
            CancelToken::new(),
        ),
        Ok(1)
    );
    assert_eq!(*sources.0.lock().unwrap(), [eligible]);
    assert_eq!(job(older), before);
    let done = job(eligible);
    assert_eq!(
        (done.state, done.bytes_done, done.error),
        (TransferState::Done, PAYLOAD.len() as u64, None)
    );
    assert_eq!(
        v.read_file(done.node_id, 0, PAYLOAD.len() as u32).unwrap(),
        PAYLOAD
    );
}
