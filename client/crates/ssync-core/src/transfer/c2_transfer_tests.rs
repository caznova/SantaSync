use crate::*;
use rusqlite::hooks::{Action, Wal};
use ssync_net::MemoryRemote;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{sync::mpsc, thread, time::Duration};

struct Quiet;
impl TransferProgress for Quiet {
    fn on_progress(&self, _: u64, _: u64) {}
}

struct OneByteSource(u64);
impl TransferSources for OneByteSource {
    fn open<'s>(&'s self, id: u64) -> Result<Box<dyn ByteSource + 's>> {
        if id == self.0 {
            Ok(Box::new(crate::transfer::Fixed(b"x".to_vec())))
        } else {
            Err(SsyncError::NotFound)
        }
    }
}

fn setup_unlocked_vault(dir: &str, remote: &MemoryRemote) -> (Vault, String) {
    let (header, _mk, rk) = VaultHeader::create("test").unwrap();
    remote.create_vault(&header.to_json().unwrap()).unwrap();
    let v = Vault::open_with_remote(dir.to_string(), dir.to_string(), Box::new(remote.clone()))
        .unwrap();
    v.configure("test".into(), "token".into(), "dev".into())
        .unwrap();
    let rk_text = rk.to_text().to_string();
    v.unlock_with_recovery_key(rk_text.clone()).unwrap();
    (v, rk_text)
}

fn lock_and_release<'a, 'env>(
    v: &'a Vault,
    s: &'a thread::Scope<'a, 'env>,
    release: mpsc::Sender<()>,
) -> thread::ScopedJoinHandle<'a, Result<()>> {
    let locker = s.spawn(|| v.lock());
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while v.inner.lock().unwrap().session.is_some() {
        assert!(std::time::Instant::now() < deadline, "lock did not retire");
        thread::sleep(Duration::from_millis(1));
    }
    let _ = release.send(());
    locker
}

#[test]
fn c2_transfer_lock_after_running_commit_records_cleanup_diagnostic() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("vault");
    fs::create_dir(&dir).unwrap();
    let dir = dir.display().to_string();
    let remote = MemoryRemote::new();
    let (v, rk_text) = setup_unlocked_vault(&dir, &remote);

    let job = v
        .transfer_enqueue(UploadRequest {
            parent_id: "00000000000000000000000000000000".into(),
            name: "u.bin".into(),
            mime: "application/octet-stream".into(),
            size: 1,
            mtime_ms: 0,
            taken_at_ms: 0,
            width: 0,
            height: 0,
            duration_ms: 0,
            thumb: None,
            conflict_policy: ConflictPolicy::Overwrite,
        })
        .unwrap();

    v.record_queue_cleanup_failure(
        QueueKind::Transfer,
        &SsyncError::Cancelled,
        &SsyncError::Io("earlier".into()),
    );

    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let (commit, committed) = mpsc::channel();
    let (release, resume) = mpsc::channel::<()>();
    let mut cut = Some((commit, resume));
    {
        let mut g = v.unlocked().unwrap();
        g.db.update_hook(Some(move |a: Action, _: &str, table: &str, _: i64| {
            if a == Action::SQLITE_UPDATE && table == "transfer_jobs" {
                h.fetch_add(1, Ordering::Release);
            }
        }))
        .unwrap();
        g.db.wal_hook(Some(move |_: &mut Wal, _: i32| {
            if hits.load(Ordering::Acquire) >= 1 {
                if let Some((commit, resume)) = cut.take() {
                    let _ = commit.send(());
                    let _ = resume.recv_timeout(Duration::from_secs(5));
                }
            }
            Ok(())
        }))
        .unwrap();
    }

    let cancel = CancelToken::new();
    let sources = OneByteSource(job);
    let res = thread::scope(|s| {
        let run = s.spawn(|| v.transfer_run_queue(1, &sources, &Quiet, &cancel));
        committed.recv_timeout(Duration::from_secs(5)).unwrap();
        let locker = lock_and_release(&v, s, release);
        locker.join().unwrap().unwrap();
        run.join().unwrap()
    });

    assert_eq!(res, Err(SsyncError::Locked));
    assert_eq!(
        v.last_queue_cleanup_diagnostic(QueueKind::Transfer),
        Some(QueueCleanupDiagnostic {
            queue: QueueKind::Transfer,
            cleanup_error: CleanupFailureKind::Locked,
            primary_cancelled: false,
        }),
        "transfer initial Running commit exit left an earlier diagnostic in place"
    );

    // Unlock adopts the stranded Running row and completes recovery.
    v.unlock_with_recovery_key(rk_text).unwrap();
    let recovered = v.transfer_run_queue(1, &sources, &Quiet, &cancel).unwrap();
    assert_eq!(recovered, 1);
    assert_eq!(v.last_queue_cleanup_diagnostic(QueueKind::Transfer), None);
}
