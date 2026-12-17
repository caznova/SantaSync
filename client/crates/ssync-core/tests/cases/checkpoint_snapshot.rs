//! Disposable fixtures; identities come exclusively from Vault's public API.
use super::*;
use ssync_core::GcPendingSnapshot;

#[path = "checkpoint_cancel.rs"]
mod cancel;
#[path = "checkpoint_discard.rs"]
mod discard;

fn calls(f: &Fixture) -> Vec<usize> {
    use CallKind::*;
    [
        Stats,
        PutBlob,
        GetBlob,
        HasBlob,
        MissingBlobs,
        GetVault,
        CreateVault,
        ReplaceVault,
        AppendLog,
        ReadLog,
        LogHead,
        WaitLog,
        Features,
        GetCheckpoint,
        PutCheckpoint,
        GcCreate,
        GcMarks,
        GcSeal,
        GcStatus,
        GcCandidates,
        ManagedReserve,
        ManagedStatus,
        ManagedStage,
        ManagedRenew,
        ManagedAdmit,
        ManagedAbort,
        ManagedAppend,
        ManagedLogHead,
        ManagedLogPage,
        ManagedRetained,
        ManagedSweepSeal,
        ManagedSweepReclaim,
    ]
    .into_iter()
    .map(|kind| f.remote.call_count(kind))
    .collect()
}

fn journals(f: &Fixture) -> std::collections::BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(f.tmp.path().join("writer/data"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("gc-declare")
        })
        .map(|p| {
            (
                p.file_name().unwrap().to_str().unwrap().to_owned(),
                std::fs::read(p).unwrap(),
            )
        })
        .collect()
}

fn freeze(w: &Vault, lost: &LostGcReply) -> GcPendingSnapshot {
    lost.arm_create();
    assert!(matches!(w.gc_declare(), Err(SsyncError::Network(_))));
    w.gc_declare_pending().unwrap().unwrap()
}

fn rejects_unchanged(f: &Fixture, w: &Vault, snapshot: &GcPendingSnapshot) {
    let before = calls(f);
    let disk = journals(f);
    assert!(matches!(
        w.gc_declare_retry_if_current(snapshot.clone()),
        Err(SsyncError::Conflict(_))
    ));
    assert!(matches!(
        w.gc_declare_forget_if_current(snapshot.clone()),
        Err(SsyncError::Conflict(_))
    ));
    assert_eq!(calls(f), before, "no call, including capability discovery");
    assert_eq!(journals(f), disk, "no creation, cleanup or mutation");
}

#[test]
fn snapshot_missing_is_read_only_and_preserves_legacy() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    // A legacy journal is intentionally opaque, not adopted or migrated. Even
    // damaged/foreign legacy bytes must remain untouched by the scoped API.
    let legacy = f.tmp.path().join("writer/data/gc-declare.db");
    std::fs::write(&legacy, b"opaque unscoped legacy journal").unwrap();
    std::fs::write(legacy.with_extension("db-journal"), b"legacy sidecar").unwrap();
    let disk = journals(&f);
    let before = calls(&f);
    for _ in 0..2 {
        assert_eq!(w.gc_declare_pending().unwrap(), None);
    }
    let absent = GcPendingSnapshot {
        scope: "missing".into(),
        generation: "missing".into(),
        manifest: "0".repeat(64),
        request_id: "0".repeat(32),
        head: 0,
    };
    rejects_unchanged(&f, &w, &absent);
    assert!(matches!(
        w.gc_declare_retry(&absent.manifest, &absent.request_id),
        Err(SsyncError::Conflict(_))
    ));
    assert_eq!(calls(&f), before);
    assert_eq!(journals(&f), disk);
    let pending = freeze(&w, &lost);
    w.gc_declare_forget_if_current(pending.clone()).unwrap();
    assert_eq!(w.gc_declare_pending().unwrap(), None);
    rejects_unchanged(&f, &w, &pending);
    assert_eq!(
        std::fs::read(&legacy).unwrap(),
        b"opaque unscoped legacy journal"
    );
    assert_eq!(
        std::fs::read(legacy.with_extension("db-journal")).unwrap(),
        b"legacy sidecar"
    );
}

#[test]
fn snapshot_reopen_retry_uses_only_durable_public_identity() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    f.append(vec![file(1, 0, "a.bin", f.info(b"kept", None))]);
    w.sync_now().unwrap();
    let pending = freeze(&w, &lost);
    drop(w);
    let w = reopen_store(&f, lost.clone(), "writer");
    let disk = journals(&f);
    let before = calls(&f);
    assert_eq!(w.gc_declare_pending().unwrap(), Some(pending.clone()));
    assert_eq!(calls(&f), before);
    assert_eq!(journals(&f), disk);
    let GcInspection::Done(report) = w.gc_declare_retry_if_current(pending.clone()).unwrap() else {
        panic!("expected completed exact retry")
    };
    assert_eq!(report.manifest, pending.manifest);
    assert_eq!(report.request_id, pending.request_id);
    assert_eq!(report.head, pending.head);
    assert_eq!(w.gc_declare_pending().unwrap(), None);
    rejects_unchanged(&f, &w, &pending);
}

#[test]
fn snapshot_every_dimension_and_stale_head_reject_before_all_calls() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    let pending = freeze(&w, &lost);
    for field in 0..5 {
        let mut wrong = pending.clone();
        match field {
            0 => wrong.scope.push('x'),
            1 => wrong.generation.push('x'),
            2 => wrong.manifest.push('x'),
            3 => wrong.request_id.push('x'),
            _ => wrong.head += 1,
        }
        rejects_unchanged(&f, &w, &wrong);
    }
    w.create_folder(ROOT_ID.into(), "Later".into()).unwrap();
    assert_eq!(w.gc_declare_pending().unwrap(), Some(pending.clone()));
    rejects_unchanged(&f, &w, &pending);
    let before = calls(&f);
    let disk = journals(&f);
    assert!(matches!(
        w.gc_declare_retry(&pending.manifest, &pending.request_id),
        Err(SsyncError::Conflict(_))
    ));
    assert!(matches!(w.gc_declare(), Err(SsyncError::Conflict(_))));
    assert_eq!(calls(&f), before);
    assert_eq!(journals(&f), disk);
}

#[test]
fn snapshot_configuration_replace_aba_and_reopen_never_adopt_old_pending() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    let a = freeze(&w, &lost);
    let original = journals(&f);
    // A failed replacement cannot rotate the durable incarnation.
    f.remote.fail_after(0, 1, RemoteError::Forbidden);
    assert!(
        w.configure(URL.into(), TOKEN.into(), "writer".into())
            .is_err()
    );
    assert_eq!(w.gc_declare_pending().unwrap(), Some(a.clone()));
    w.configure(
        "http://replacement.test".into(),
        "other bearer".into(),
        "writer".into(),
    )
    .unwrap();
    assert_eq!(w.gc_declare_pending().unwrap(), None);
    rejects_unchanged(&f, &w, &a);
    w.configure(URL.into(), TOKEN.into(), "writer".into())
        .unwrap();
    assert_eq!(
        w.gc_declare_pending().unwrap(),
        None,
        "ABA does not resurrect A"
    );
    rejects_unchanged(&f, &w, &a);
    // The peer still has A's open plan. A new attempt freezes a new identity
    // before the peer refuses it as busy. No private DB or wire identity read.
    assert!(w.gc_declare().is_err());
    let replacement = w.gc_declare_pending().unwrap().unwrap();
    assert_eq!(replacement.scope, a.scope);
    assert_ne!(replacement.generation, a.generation);
    assert_ne!(replacement.request_id, a.request_id);
    rejects_unchanged(&f, &w, &a);
    for (name, bytes) in original {
        assert_eq!(journals(&f)[&name], bytes);
    }
    drop(w);
    let w = reopen_store(&f, lost.clone(), "writer");
    assert_eq!(w.gc_declare_pending().unwrap(), Some(replacement.clone()));
    rejects_unchanged(&f, &w, &a);
    let before = calls(&f);
    w.gc_declare_forget_if_current(replacement.clone()).unwrap();
    assert_eq!(calls(&f), before);
    assert_eq!(w.gc_declare_pending().unwrap(), None);
    rejects_unchanged(&f, &w, &replacement);
}

#[test]
fn snapshot_bearer_only_and_identical_replacements_fence_old_identity() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    let a = freeze(&w, &lost);
    w.configure(URL.into(), "replacement bearer".into(), "writer".into())
        .unwrap();
    rejects_unchanged(&f, &w, &a);
    assert!(w.gc_declare().is_err()); // original plan remains busy
    let b = w.gc_declare_pending().unwrap().unwrap();
    assert_ne!(a.scope, b.scope);
    w.configure(URL.into(), "replacement bearer".into(), "writer".into())
        .unwrap();
    rejects_unchanged(&f, &w, &b);
    assert_eq!(w.gc_declare_pending().unwrap(), None);
    assert!(w.gc_declare().is_err());
    let c = w.gc_declare_pending().unwrap().unwrap();
    assert_eq!(b.scope, c.scope);
    assert_ne!(b.generation, c.generation);
    rejects_unchanged(&f, &w, &b);
}

#[test]
fn snapshot_forget_race_has_one_winner() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let w = open_store(&f, &lost, "writer");
    let pending = freeze(&w, &lost);
    let before = calls(&f);
    let a = w.clone();
    let b = w.clone();
    let other = pending.clone();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let bar = barrier.clone();
    let first = std::thread::spawn(move || {
        bar.wait();
        a.gc_declare_forget_if_current(pending)
    });
    let second = std::thread::spawn(move || {
        barrier.wait();
        b.gc_declare_forget_if_current(other)
    });
    let results = [first.join().unwrap(), second.join().unwrap()];
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Err(SsyncError::Conflict(_))))
            .count(),
        1
    );
    assert_eq!(calls(&f), before);
}

/// Stalls the first armed `storage_features` call — the first remote call an
/// exact retry makes after its local gates — until a concurrent sync has
/// published a new vault header, then delegates. Everything else, including
/// the lost-reply behaviour, passes through to the inner server.
struct HeaderRace {
    inner: LostGcReply,
    armed: Arc<AtomicBool>,
    reached: Arc<Mutex<Option<std::sync::mpsc::SyncSender<()>>>>,
    release: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
}
impl Clone for HeaderRace {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            armed: Arc::clone(&self.armed),
            reached: Arc::clone(&self.reached),
            release: Arc::clone(&self.release),
        }
    }
}
impl HeaderRace {
    fn new(
        inner: LostGcReply,
    ) -> (
        Self,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::SyncSender<()>,
    ) {
        let (reached_tx, reached_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        (
            Self {
                inner,
                armed: Arc::new(AtomicBool::new(false)),
                reached: Arc::new(Mutex::new(Some(reached_tx))),
                release: Arc::new(Mutex::new(Some(release_rx))),
            },
            reached_rx,
            release_tx,
        )
    }
    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }
}
impl Remote for HeaderRace {
    fn stats(&self) -> ssync_net::RemoteResult<ssync_net::ServerStats> {
        self.inner.stats()
    }
    fn put_blob(&self, id: &BlobId, bytes: &[u8]) -> ssync_net::RemoteResult<PutOutcome> {
        self.inner.put_blob(id, bytes)
    }
    fn get_blob(&self, id: &BlobId) -> ssync_net::RemoteResult<Vec<u8>> {
        self.inner.get_blob(id)
    }
    fn has_blob(&self, id: &BlobId) -> ssync_net::RemoteResult<bool> {
        self.inner.has_blob(id)
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> ssync_net::RemoteResult<Vec<BlobId>> {
        self.inner.missing_blobs(ids)
    }
    fn get_vault(&self) -> ssync_net::RemoteResult<Option<WireVaultHeader>> {
        self.inner.get_vault()
    }
    fn create_vault(&self, bytes: &[u8]) -> ssync_net::RemoteResult<()> {
        self.inner.create_vault(bytes)
    }
    fn replace_vault(&self, bytes: &[u8], if_match_etag: &str) -> ssync_net::RemoteResult<()> {
        self.inner.replace_vault(bytes, if_match_etag)
    }
    fn append_log(
        &self,
        record_id: &RecordId,
        payload: &[u8],
        expect_head: Option<u64>,
    ) -> ssync_net::RemoteResult<u64> {
        self.inner.append_log(record_id, payload, expect_head)
    }
    fn read_log(&self, after: u64, limit: u32, max_bytes: u64) -> ssync_net::RemoteResult<LogPage> {
        self.inner.read_log(after, limit, max_bytes)
    }
    fn log_head(&self) -> ssync_net::RemoteResult<u64> {
        self.inner.log_head()
    }
    fn wait_log(&self, after: u64, timeout_s: u32) -> ssync_net::RemoteResult<u64> {
        self.inner.wait_log(after, timeout_s)
    }
    fn storage_features(&self) -> ssync_net::RemoteResult<StorageFeatures> {
        if self.armed.swap(false, Ordering::SeqCst) {
            // Compare-and-dispatch has happened; this is the race window.
            if let Some(tx) = self.reached.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.lock().unwrap().take() {
                let _ = rx.recv();
            }
        }
        self.inner.storage_features()
    }
    fn get_checkpoint(&self) -> ssync_net::RemoteResult<Option<CheckpointTuple>> {
        self.inner.get_checkpoint()
    }
    fn put_checkpoint(
        &self,
        bytes: &[u8],
        seq: u64,
        vault_etag: &str,
        prefix_hex: &str,
        replace: Option<&str>,
    ) -> ssync_net::RemoteResult<String> {
        self.inner
            .put_checkpoint(bytes, seq, vault_etag, prefix_hex, replace)
    }
    fn gc_create_plan(
        &self,
        request_id: &str,
        head: u64,
        vault_etag: &str,
        coverage: &str,
    ) -> ssync_net::RemoteResult<GcPlanStarted> {
        self.inner
            .gc_create_plan(request_id, head, vault_etag, coverage)
    }
    fn gc_put_marks(&self, plan: &str, page: u64, ids: &[BlobId]) -> ssync_net::RemoteResult<()> {
        self.inner.gc_put_marks(plan, page, ids)
    }
    fn gc_seal_plan(
        &self,
        plan: &str,
        pages: u64,
        ids: u64,
        digest_hex: &str,
    ) -> ssync_net::RemoteResult<GcStatus> {
        self.inner.gc_seal_plan(plan, pages, ids, digest_hex)
    }
    fn gc_plan_status(&self, plan: &str) -> ssync_net::RemoteResult<GcStatus> {
        self.inner.gc_plan_status(plan)
    }
    fn gc_candidates(
        &self,
        plan: &str,
        after: Option<&str>,
        limit: u32,
    ) -> ssync_net::RemoteResult<GcCandidatesPage> {
        self.inner.gc_candidates(plan, after, limit)
    }
}

/// Between the comparison and the dispatch of an exact retry, a concurrent
/// `sync_now` may publish a new vault header. The retry must fence that refresh
/// before any GC call: the catalog cursor alone does not reveal it, and the
/// frozen body belongs to the header it was compared under.
#[test]
fn snapshot_retry_fences_a_header_refresh_between_compare_and_dispatch() {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let (race, reached, release) = HeaderRace::new(lost.clone());
    let w = open_store(&f, &race, "writer");
    f.append(vec![file(1, 0, "a.bin", f.info(b"kept", None))]);
    w.sync_now().unwrap();
    let pending = freeze(&w, &lost);
    assert_eq!(w.gc_declare_pending().unwrap(), Some(pending.clone()));

    // A different valid header for the same vault: a password change.
    let current = f.remote.get_vault().unwrap().unwrap();
    let changed = fmt::VaultHeader::from_json(&current.bytes)
        .unwrap()
        .change_password("pass phrase", "changed phrase")
        .unwrap()
        .to_json()
        .unwrap();

    // The exact retry reaches its first remote call with the compared header
    // still current; a concurrent sync then publishes the changed header.
    race.arm();
    let retrying = w.clone();
    let expected = pending.clone();
    let retry = std::thread::spawn(move || retrying.gc_declare_retry_if_current(expected));
    reached
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    f.remote.replace_vault(&changed, &current.etag).unwrap();
    w.clone().sync_now().unwrap();
    release.send(()).unwrap();
    let result = retry.join().unwrap();

    assert!(
        matches!(result, Err(SsyncError::Conflict(ref m)) if m.contains("header")),
        "a header refresh between compare and dispatch is fenced: {result:?}"
    );
    // The stale retry sent nothing: no capability probe result was used and no
    // GC route was touched. The pending identity is still displayed.
    // Positions in `calls`: ..., PutCheckpoint, GcCreate, GcMarks, GcSeal, GcStatus, ...
    let after = calls(&f);
    let (create, marks, seal, status) = (after[15], after[16], after[17], after[18]);
    assert_eq!(create, 1, "only the original lost create");
    assert_eq!((marks, seal, status), (0, 0, 0), "no GC route was touched");
    assert_eq!(lost.creates().len(), 1);
    rejects_unchanged(&f, &w, &pending);
}
