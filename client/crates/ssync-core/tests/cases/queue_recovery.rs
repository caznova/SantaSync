//! Offline in-memory regressions for Q2 core queue recovery (C1 & C2).
use super::*;
use ssync_core::{
    ByteSource, CancelToken, CleanupFailureKind, ConflictPolicy, Fixed, QueueCleanupDiagnostic,
    QueueKind, SsyncError, TransferProgress, TransferSources, TransferState, UploadRequest,
};
use ssync_net::{
    BatchPutResult, BlobId, CallKind, LogPage, MemoryRemote, PutOutcome, RecordId, Remote,
    RemoteError, RemoteResult, ServerStats, VaultHeader,
};
use std::{
    collections::HashMap,
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

const TEN: Duration = Duration::from_secs(10);

#[derive(Default, Clone)]
struct Sources(Arc<Mutex<HashMap<u64, Vec<u8>>>>);
impl Sources {
    fn insert(&self, job: u64, bytes: Vec<u8>) {
        self.0.lock().unwrap().insert(job, bytes);
    }
}
impl TransferSources for Sources {
    fn open<'s>(&'s self, job: u64) -> ssync_core::Result<Box<dyn ByteSource + 's>> {
        let bytes = self
            .0
            .lock()
            .unwrap()
            .get(&job)
            .cloned()
            .ok_or(SsyncError::NotFound)?;
        Ok(Box::new(Fixed(bytes)))
    }
}

#[derive(Default)]
struct Quiet;
impl TransferProgress for Quiet {
    fn on_progress(&self, _done: u64, _total: u64) {}
}

#[derive(Clone, Copy)]
enum AppendFault {
    /// Forward to server (commits record), then lose the reply on every retry.
    CommitThenLoseReply,
    /// Fail before reaching server (never commits).
    FailBeforeCommit,
}

#[derive(Clone)]
struct FaultyAppendRemote {
    inner: MemoryRemote,
    fault: Arc<Mutex<Option<AppendFault>>>,
    append_calls: Arc<AtomicUsize>,
}

impl FaultyAppendRemote {
    fn new(inner: MemoryRemote, fault: AppendFault) -> Self {
        Self {
            inner,
            fault: Arc::new(Mutex::new(Some(fault))),
            append_calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl Remote for FaultyAppendRemote {
    fn stats(&self) -> RemoteResult<ServerStats> {
        self.inner.stats()
    }
    fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
        self.inner.get_blob(id)
    }
    fn put_blob(&self, id: &BlobId, b: &[u8]) -> RemoteResult<PutOutcome> {
        self.inner.put_blob(id, b)
    }
    fn put_blobs_batch(&self, blobs: &[(BlobId, &[u8])]) -> RemoteResult<BatchPutResult> {
        self.inner.put_blobs_batch(blobs)
    }
    fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
        self.inner.has_blob(id)
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
        self.inner.missing_blobs(ids)
    }
    fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
        self.inner.get_vault()
    }
    fn create_vault(&self, b: &[u8]) -> RemoteResult<()> {
        self.inner.create_vault(b)
    }
    fn replace_vault(&self, b: &[u8], tag: &str) -> RemoteResult<()> {
        self.inner.replace_vault(b, tag)
    }
    fn append_log(&self, id: &RecordId, b: &[u8], head: Option<u64>) -> RemoteResult<u64> {
        self.append_calls.fetch_add(1, Ordering::SeqCst);
        match *self.fault.lock().unwrap() {
            Some(AppendFault::CommitThenLoseReply) => {
                // First call commits on server; exact-byte retries also succeed on server,
                // but the client loses every reply until retries are exhausted.
                let _ = self.inner.append_log(id, b, head)?;
                Err(RemoteError::Network("simulated lost append reply".into()))
            }
            Some(AppendFault::FailBeforeCommit) => {
                Err(RemoteError::Network("simulated pre-commit drop".into()))
            }
            None => self.inner.append_log(id, b, head),
        }
    }
    fn read_log(&self, after: u64, limit: u32, max: u64) -> RemoteResult<LogPage> {
        self.inner.read_log(after, limit, max)
    }
    fn log_head(&self) -> RemoteResult<u64> {
        self.inner.log_head()
    }
    fn wait_log(&self, after: u64, timeout: u32) -> RemoteResult<u64> {
        self.inner.wait_log(after, timeout)
    }
}

/// Wrapper that corrupts one specific log sequence on `read_log` so `index.rs`
/// rejects it as an invalid frame without inserting it into `seen`.
#[derive(Clone)]
struct CorruptSeqRemote {
    inner: MemoryRemote,
    corrupt_seq: u64,
    active: Arc<AtomicBool>,
}

impl Remote for CorruptSeqRemote {
    fn stats(&self) -> RemoteResult<ServerStats> {
        self.inner.stats()
    }
    fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
        self.inner.get_blob(id)
    }
    fn put_blob(&self, id: &BlobId, b: &[u8]) -> RemoteResult<PutOutcome> {
        self.inner.put_blob(id, b)
    }
    fn put_blobs_batch(&self, blobs: &[(BlobId, &[u8])]) -> RemoteResult<BatchPutResult> {
        self.inner.put_blobs_batch(blobs)
    }
    fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
        self.inner.has_blob(id)
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
        self.inner.missing_blobs(ids)
    }
    fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
        self.inner.get_vault()
    }
    fn create_vault(&self, b: &[u8]) -> RemoteResult<()> {
        self.inner.create_vault(b)
    }
    fn replace_vault(&self, b: &[u8], tag: &str) -> RemoteResult<()> {
        self.inner.replace_vault(b, tag)
    }
    fn append_log(&self, id: &RecordId, b: &[u8], head: Option<u64>) -> RemoteResult<u64> {
        self.inner.append_log(id, b, head)
    }
    fn read_log(&self, after: u64, limit: u32, max: u64) -> RemoteResult<LogPage> {
        let mut page = self.inner.read_log(after, limit, max)?;
        if self.active.load(Ordering::SeqCst) {
            for entry in &mut page.entries {
                if entry.seq == self.corrupt_seq {
                    if let Some(last) = entry.payload.last_mut() {
                        *last ^= 0xff;
                    }
                }
            }
        }
        Ok(page)
    }
    fn log_head(&self) -> RemoteResult<u64> {
        self.inner.log_head()
    }
    fn wait_log(&self, after: u64, timeout: u32) -> RemoteResult<u64> {
        self.inner.wait_log(after, timeout)
    }
}

fn upload_req(parent: u64, name: &str, plain: &[u8], policy: ConflictPolicy) -> UploadRequest {
    UploadRequest {
        parent_id: text(parent),
        name: name.into(),
        mime: "text/plain".into(),
        size: plain.len() as u64,
        mtime_ms: 1_700_000_000_000,
        taken_at_ms: 0,
        width: 0,
        height: 0,
        duration_ms: 0,
        thumb: None,
        conflict_policy: policy,
    }
}

fn read_all(v: &Vault, node_id: &str) -> Vec<u8> {
    let r = v.open_file(node_id.into()).unwrap();
    r.read(0, r.size().unwrap() as u32).unwrap()
}

fn count_puts_with_hash(remote: &MemoryRemote, hash: &[u8]) -> usize {
    let page = remote.read_log(0, 1000, 100 * 1024 * 1024).unwrap();
    let mut count = 0;
    for entry in page.entries {
        if let Ok(rec) = fmt::open_record(
            &SECRETS.1.log_key(),
            SECRETS.0.vault_id(),
            &entry.record_id,
            &entry.payload,
        ) {
            for op in rec.ops {
                if let Some(fmt::record::op::Kind::Put(put)) = op.kind {
                    if let Some(fi) = put.file {
                        if fi.content_hash == hash {
                            count += 1;
                        }
                    }
                }
            }
        }
    }
    count
}

#[test]
fn c1_acknowledged_overwrite_with_lost_reply_preserves_newer_independent_edit() {
    let f = Fixture::new();
    // Initial file X at seq 1.
    let init_bytes = b"initial version X";
    let seq_x = f.append(vec![file(10, 0, "doc.txt", f.info(init_bytes, None))]);
    assert_eq!(seq_x, 1);

    // Client opens with a remote that commits A on the server then loses the reply.
    let faulty = FaultyAppendRemote::new(f.remote.clone(), AppendFault::CommitThenLoseReply);
    let v = f.open_remote(faulty);
    v.configure(URL.into(), TOKEN.into(), "client-a".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v.sync_now().unwrap();

    let a_bytes = b"overwrite version A";
    let job_id = v
        .transfer_enqueue(upload_req(0, "doc.txt", a_bytes, ConflictPolicy::Overwrite))
        .unwrap();
    let sources = Sources::default();
    sources.insert(job_id, a_bytes.to_vec());

    // Drain loses A's reply even though the server committed A at seq 2.
    let err = v
        .transfer_run_queue(1, &sources, &Quiet, &CancelToken::new())
        .unwrap_err();
    assert!(matches!(err, SsyncError::Network(_)), "got {err:?}");
    assert_eq!(f.remote.log_head().unwrap(), 2, "A committed on server");
    assert_eq!(
        count_puts_with_hash(&f.remote, &fmt::content_hash(a_bytes)),
        1
    );

    // Another independent writer replaces X with B using unrelated keys at seq 3.
    let b_bytes = b"newer independent edit B";
    let mut b_op = file(10, 0, "doc.txt", f.info(b_bytes, None));
    edit(&mut b_op).base_seq = 2;
    let seq_b = f.append(vec![b_op]);
    assert_eq!(seq_b, 3);

    // Reopen vault on clean remote and drain.
    drop(v);
    let v2 = f.open();
    v2.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let head_before_drain = f.remote.log_head().unwrap();
    let done = v2
        .transfer_run_queue(1, &sources, &Quiet, &CancelToken::new())
        .unwrap();
    assert_eq!(done, 1);

    // B MUST stay current, no duplicate A commit, and job settles Done on X.
    v2.sync_now().unwrap();
    assert_eq!(read_all(&v2, &text(10)), b_bytes, "B must stay current");
    assert_eq!(
        count_puts_with_hash(&f.remote, &fmt::content_hash(a_bytes)),
        1,
        "only one A commit allowed"
    );
    assert_eq!(
        f.remote.log_head().unwrap(),
        head_before_drain,
        "reconciling already-committed A must not append a duplicate record"
    );
    let job = v2.transfer_list(0, 10).unwrap().pop().unwrap();
    assert_eq!(job.state, TransferState::Done);
    assert_eq!(job.node_id, text(10));
}

#[test]
fn c1_acknowledged_overwrite_with_lost_reply_after_rename_of_x() {
    let f = Fixture::new();
    let init_bytes = b"initial version X";
    f.append(vec![file(10, 0, "doc.txt", f.info(init_bytes, None))]);

    let faulty = FaultyAppendRemote::new(f.remote.clone(), AppendFault::CommitThenLoseReply);
    let v = f.open_remote(faulty);
    v.configure(URL.into(), TOKEN.into(), "client-a".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v.sync_now().unwrap();

    let a_bytes = b"overwrite version A";
    let job_id = v
        .transfer_enqueue(upload_req(0, "doc.txt", a_bytes, ConflictPolicy::Overwrite))
        .unwrap();
    let sources = Sources::default();
    sources.insert(job_id, a_bytes.to_vec());

    let err = v
        .transfer_run_queue(1, &sources, &Quiet, &CancelToken::new())
        .unwrap_err();
    assert!(matches!(err, SsyncError::Network(_)));
    assert_eq!(f.remote.log_head().unwrap(), 2);

    // Another writer renames X ("doc.txt" -> "renamed.txt") and creates a new file at "doc.txt".
    let renamed_bytes = b"renamed edit B on X";
    let mut rename_x = file(10, 0, "renamed.txt", f.info(renamed_bytes, None));
    edit(&mut rename_x).base_seq = 2;
    let c_bytes = b"brand new file C at doc.txt";
    let new_doc = file(20, 0, "doc.txt", f.info(c_bytes, None));
    f.append(vec![rename_x, new_doc]);
    assert_eq!(f.remote.log_head().unwrap(), 3);

    drop(v);
    let v2 = f.open();
    v2.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let done = v2
        .transfer_run_queue(1, &sources, &Quiet, &CancelToken::new())
        .unwrap();
    assert_eq!(done, 1);

    v2.sync_now().unwrap();
    assert_eq!(
        read_all(&v2, &text(10)),
        renamed_bytes,
        "renamed X keeps its newer edit"
    );
    assert_eq!(
        read_all(&v2, &text(20)),
        c_bytes,
        "new file at old name doc.txt must not be overwritten by stale A"
    );
    assert_eq!(
        count_puts_with_hash(&f.remote, &fmt::content_hash(a_bytes)),
        1,
        "only one A commit allowed"
    );
    assert_eq!(f.remote.log_head().unwrap(), 3);
    let job = v2.transfer_list(0, 10).unwrap().pop().unwrap();
    assert_eq!(job.state, TransferState::Done);
    assert_eq!(job.node_id, text(10));
}

#[test]
fn c1_control_overwrite_never_landed_commits_on_reopen_drain() {
    let f = Fixture::new();
    let init_bytes = b"initial version X";
    f.append(vec![file(10, 0, "doc.txt", f.info(init_bytes, None))]);

    let faulty = FaultyAppendRemote::new(f.remote.clone(), AppendFault::FailBeforeCommit);
    let v = f.open_remote(faulty);
    v.configure(URL.into(), TOKEN.into(), "client-a".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v.sync_now().unwrap();

    let a_bytes = b"overwrite version A";
    let job_id = v
        .transfer_enqueue(upload_req(0, "doc.txt", a_bytes, ConflictPolicy::Overwrite))
        .unwrap();
    let sources = Sources::default();
    sources.insert(job_id, a_bytes.to_vec());

    let err = v
        .transfer_run_queue(1, &sources, &Quiet, &CancelToken::new())
        .unwrap_err();
    assert!(matches!(err, SsyncError::Network(_)));
    assert_eq!(f.remote.log_head().unwrap(), 1, "A never landed on server");

    drop(v);
    let v2 = f.open();
    v2.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let done = v2
        .transfer_run_queue(1, &sources, &Quiet, &CancelToken::new())
        .unwrap();
    assert_eq!(done, 1);

    v2.sync_now().unwrap();
    assert_eq!(read_all(&v2, &text(10)), a_bytes, "A must land in control");
    assert_eq!(
        count_puts_with_hash(&f.remote, &fmt::content_hash(a_bytes)),
        1
    );
    let job = v2.transfer_list(0, 10).unwrap().pop().unwrap();
    assert_eq!(job.state, TransferState::Done);
    assert_eq!(job.node_id, text(10));
}

#[test]
fn c1_unresolvable_attempt_witness_surfaces_ambiguity_instead_of_overwriting() {
    let f = Fixture::new();
    let init_bytes = b"initial version X";
    f.append(vec![file(10, 0, "doc.txt", f.info(init_bytes, None))]);

    let faulty = FaultyAppendRemote::new(f.remote.clone(), AppendFault::CommitThenLoseReply);
    let v = f.open_remote(faulty);
    v.configure(URL.into(), TOKEN.into(), "client-a".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v.sync_now().unwrap();

    let a_bytes = b"overwrite version A";
    let job_id = v
        .transfer_enqueue(upload_req(0, "doc.txt", a_bytes, ConflictPolicy::Overwrite))
        .unwrap();
    let sources = Sources::default();
    sources.insert(job_id, a_bytes.to_vec());

    let err = v
        .transfer_run_queue(1, &sources, &Quiet, &CancelToken::new())
        .unwrap_err();
    assert!(matches!(err, SsyncError::Network(_)));
    assert_eq!(f.remote.log_head().unwrap(), 2);

    // Another writer publishes B at seq 3.
    let b_bytes = b"newer independent edit B";
    let mut b_op = file(10, 0, "doc.txt", f.info(b_bytes, None));
    edit(&mut b_op).base_seq = 2;
    f.append(vec![b_op]);
    assert_eq!(f.remote.log_head().unwrap(), 3);

    // Reopen against a remote where seq 2 is corrupted in transit so `seen`
    // has no authenticated record for seq 2 while cursor advances to 3.
    drop(v);
    let corrupt = CorruptSeqRemote {
        inner: f.remote.clone(),
        corrupt_seq: 2,
        active: Arc::new(AtomicBool::new(true)),
    };
    let v2 = f.open_remote(corrupt);
    v2.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let done = v2
        .transfer_run_queue(1, &sources, &Quiet, &CancelToken::new())
        .unwrap();
    assert_eq!(done, 0, "ambiguous attempt must fail job rather than overwrite");

    // B stays current and no second A commit is appended.
    assert_eq!(f.remote.log_head().unwrap(), 3);
    assert_eq!(
        count_puts_with_hash(&f.remote, &fmt::content_hash(a_bytes)),
        1
    );
    let job = v2.transfer_list(0, 10).unwrap().pop().unwrap();
    assert_eq!(job.state, TransferState::Failed);
    let msg = job.error.expect("ambiguity diagnostic");
    assert!(
        msg.contains("ambiguous") || msg.contains("resolve"),
        "unexpected error: {msg}"
    );
}

#[test]
fn c1_cut_after_sync_before_local_settle_preserves_newer_independent_edit() {
    let f = Fixture::new();
    f.append(vec![file(10, 0, "doc.txt", f.info(b"initial X", None))]);

    let v = f.open();
    v.configure(URL.into(), TOKEN.into(), "client-a".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v.sync_now().unwrap();

    let a_bytes = b"overwrite version A";
    let job_id = v
        .transfer_enqueue(upload_req(0, "doc.txt", a_bytes, ConflictPolicy::Overwrite))
        .unwrap();
    let sources = Sources::default();
    sources.insert(job_id, a_bytes.to_vec());

    // Fail local settlement (state -> Done) after append_log and sync_checked succeed.
    f.db()
        .execute_batch(
            "CREATE TRIGGER fail_settle BEFORE UPDATE OF state ON transfer_jobs
             WHEN new.state=2 BEGIN SELECT RAISE(ABORT, 'simulated cut before settle'); END;",
        )
        .unwrap();
    let err = v
        .transfer_run_queue(1, &sources, &Quiet, &CancelToken::new())
        .unwrap_err();
    assert!(matches!(err, SsyncError::Io(_)), "got {err:?}");
    f.db().execute_batch("DROP TRIGGER fail_settle").unwrap();
    assert_eq!(f.remote.log_head().unwrap(), 2, "A committed on server");

    // Another independent writer replaces X with B.
    let b_bytes = b"independent edit B after sync";
    let mut b_op = file(10, 0, "doc.txt", f.info(b_bytes, None));
    edit(&mut b_op).base_seq = 2;
    f.append(vec![b_op]);
    assert_eq!(f.remote.log_head().unwrap(), 3);

    // Reopen and drain: B stays current, no duplicate A commit.
    drop(v);
    let v2 = f.open();
    v2.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let done = v2
        .transfer_run_queue(1, &sources, &Quiet, &CancelToken::new())
        .unwrap();
    assert_eq!(done, 1);

    v2.sync_now().unwrap();
    assert_eq!(read_all(&v2, &text(10)), b_bytes);
    assert_eq!(
        count_puts_with_hash(&f.remote, &fmt::content_hash(a_bytes)),
        1
    );
    assert_eq!(f.remote.log_head().unwrap(), 3);
    let job = v2.transfer_list(0, 10).unwrap().pop().unwrap();
    assert_eq!(job.state, TransferState::Done);
    assert_eq!(job.node_id, text(10));
}

#[test]
fn c2_transfer_failed_reset_preserves_cancellation_then_list_retry_and_reopen() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "c2-transfer".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();

    // Part A: local write failure prevents Running -> Queued reset on cancellation.
    let body_a = b"transfer payload A";
    let job_a = v
        .transfer_enqueue(upload_req(0, "a.txt", body_a, ConflictPolicy::Skip))
        .unwrap();
    let sources = Sources::default();
    sources.insert(job_a, body_a.to_vec());

    f.db()
        .execute_batch(
            "CREATE TRIGGER fail_transfer_requeue BEFORE UPDATE OF state ON transfer_jobs
             WHEN old.state=1 AND new.state=0 BEGIN
                 SELECT RAISE(ABORT, 'injected transfer reset failure');
             END;",
        )
        .unwrap();

    let cancel = CancelToken::new();
    let events = gate.arm(&[CallKind::BatchPut, CallKind::PutBlob]);
    let res = thread::scope(|s| {
        let worker = s.spawn(|| v.transfer_run_queue(1, &sources, &Quiet, &cancel));
        let (_, release) = events.recv_timeout(TEN).unwrap();
        cancel.cancel();
        gate.disarm();
        release.send(()).unwrap();
        worker.join().unwrap()
    });
    assert_eq!(
        res,
        Err(SsyncError::Cancelled),
        "cleanup failure must not mask cancellation"
    );
    assert_eq!(
        v.last_queue_cleanup_diagnostic(QueueKind::Transfer),
        Some(QueueCleanupDiagnostic {
            queue: QueueKind::Transfer,
            cleanup_error: CleanupFailureKind::Io,
            primary_cancelled: true,
        })
    );
    // List still works and reflects the un-normalized Running row.
    let listed = v.transfer_list(0, 10).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, job_a);
    assert_eq!(listed[0].state, TransferState::Running);

    // Clear the write failure: same-session retry adopts Running, finishes Done, clears diagnostic.
    f.db()
        .execute_batch("DROP TRIGGER fail_transfer_requeue")
        .unwrap();
    let done = v
        .transfer_run_queue(1, &sources, &Quiet, &CancelToken::new())
        .unwrap();
    assert_eq!(done, 1);
    assert_eq!(v.last_queue_cleanup_diagnostic(QueueKind::Transfer), None);
    let listed = v.transfer_list(0, 10).unwrap();
    assert_eq!(listed[0].state, TransferState::Done);

    // Part B: session retirement (lock) prevents reset; reopen lists Running and drains cleanly.
    let body_b = b"transfer payload B";
    let job_b = v
        .transfer_enqueue(upload_req(0, "b.txt", body_b, ConflictPolicy::Skip))
        .unwrap();
    sources.insert(job_b, body_b.to_vec());

    let events = gate.arm(&[CallKind::BatchPut, CallKind::PutBlob]);
    let res = thread::scope(|s| {
        let worker = s.spawn(|| v.transfer_run_queue(1, &sources, &Quiet, &CancelToken::new()));
        let (_, release) = events.recv_timeout(TEN).unwrap();
        v.lock().unwrap();
        gate.disarm();
        release.send(()).unwrap();
        worker.join().unwrap()
    });
    assert_eq!(res, Err(SsyncError::Locked));
    assert_eq!(
        v.last_queue_cleanup_diagnostic(QueueKind::Transfer),
        Some(QueueCleanupDiagnostic {
            queue: QueueKind::Transfer,
            cleanup_error: CleanupFailureKind::Locked,
            primary_cancelled: false,
        })
    );
    assert_eq!(
        v.take_queue_cleanup_diagnostic(QueueKind::Transfer),
        Some(QueueCleanupDiagnostic {
            queue: QueueKind::Transfer,
            cleanup_error: CleanupFailureKind::Locked,
            primary_cancelled: false,
        })
    );
    assert_eq!(v.last_queue_cleanup_diagnostic(QueueKind::Transfer), None);

    // Reopen in a fresh Vault instance, list shows Running, and drain adopts + completes.
    drop(v);
    let v2 = f.open();
    v2.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let job = v2
        .transfer_list(0, 10)
        .unwrap()
        .into_iter()
        .find(|j| j.id == job_b)
        .unwrap();
    assert_eq!(job.state, TransferState::Running);
    let done = v2
        .transfer_run_queue(1, &sources, &Quiet, &CancelToken::new())
        .unwrap();
    assert_eq!(done, 1);
    let job = v2
        .transfer_list(0, 10)
        .unwrap()
        .into_iter()
        .find(|j| j.id == job_b)
        .unwrap();
    assert_eq!(job.state, TransferState::Done);
}

#[test]
fn c2_export_failed_reset_preserves_cancellation_then_list_retry_and_reopen() {
    let f = Fixture::new();
    let body_a = b"export payload A";
    let body_b = b"export payload B";
    f.append(vec![
        file(10, 0, "a.txt", f.info(body_a, None)),
        file(11, 0, "b.txt", f.info(body_b, None)),
    ]);

    let gate = tap::Gate::default();
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.configure(URL.into(), TOKEN.into(), "c2-export".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v.sync_now().unwrap();

    let out_dir = f.tmp.path().join("exports");
    fs::create_dir(&out_dir).unwrap();
    let out_str = out_dir.to_str().unwrap().to_string();

    // Part A: local write failure prevents Running -> Queued reset on cancellation.
    let job_a = v
        .export_enqueue_file(text(10), out_str.clone(), None)
        .unwrap();
    f.db()
        .execute_batch(
            "CREATE TRIGGER fail_export_requeue BEFORE UPDATE OF state ON export_jobs
             WHEN old.state=1 AND new.state=0 BEGIN
                 SELECT RAISE(ABORT, 'injected export reset failure');
             END;",
        )
        .unwrap();

    let cancel = CancelToken::new();
    let events = gate.arm(&[CallKind::GetBlob]);
    let res = thread::scope(|s| {
        let worker = s.spawn(|| v.export_run_queue(1, &Quiet, &cancel));
        let (_, release) = events.recv_timeout(TEN).unwrap();
        cancel.cancel();
        gate.disarm();
        release.send(()).unwrap();
        worker.join().unwrap()
    });
    assert_eq!(
        res,
        Err(SsyncError::Cancelled),
        "cleanup failure must not mask cancellation"
    );
    assert_eq!(
        v.last_queue_cleanup_diagnostic(QueueKind::Export),
        Some(QueueCleanupDiagnostic {
            queue: QueueKind::Export,
            cleanup_error: CleanupFailureKind::Io,
            primary_cancelled: true,
        })
    );
    let listed = v.export_list(0, 10).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, job_a);
    assert_eq!(listed[0].state, TransferState::Running);

    // Clear write failure -> same-session retry adopts Running, finishes Done, clears diagnostic.
    f.db()
        .execute_batch("DROP TRIGGER fail_export_requeue")
        .unwrap();
    let done = v
        .export_run_queue(1, &Quiet, &CancelToken::new())
        .unwrap();
    assert_eq!(done, 1);
    assert_eq!(v.last_queue_cleanup_diagnostic(QueueKind::Export), None);
    let listed = v.export_list(0, 10).unwrap();
    assert_eq!(listed[0].state, TransferState::Done);
    assert_eq!(fs::read(out_dir.join("a.txt")).unwrap(), body_a);

    // Part B: session retirement (lock) prevents reset; reopen lists Running and drains cleanly.
    let job_b = v.export_enqueue_file(text(11), out_str, None).unwrap();
    let events = gate.arm(&[CallKind::GetBlob]);
    let res = thread::scope(|s| {
        let worker = s.spawn(|| v.export_run_queue(1, &Quiet, &CancelToken::new()));
        let (_, release) = events.recv_timeout(TEN).unwrap();
        v.lock().unwrap();
        gate.disarm();
        release.send(()).unwrap();
        worker.join().unwrap()
    });
    assert_eq!(res, Err(SsyncError::Locked));
    assert_eq!(
        v.last_queue_cleanup_diagnostic(QueueKind::Export),
        Some(QueueCleanupDiagnostic {
            queue: QueueKind::Export,
            cleanup_error: CleanupFailureKind::Locked,
            primary_cancelled: false,
        })
    );

    drop(v);
    let v2 = f.open();
    v2.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let job = v2
        .export_list(0, 10)
        .unwrap()
        .into_iter()
        .find(|j| j.id == job_b)
        .unwrap();
    assert_eq!(job.state, TransferState::Running);
    let done = v2
        .export_run_queue(1, &Quiet, &CancelToken::new())
        .unwrap();
    assert_eq!(done, 1);
    let job = v2
        .export_list(0, 10)
        .unwrap()
        .into_iter()
        .find(|j| j.id == job_b)
        .unwrap();
    assert_eq!(job.state, TransferState::Done);
    assert_eq!(fs::read(out_dir.join("b.txt")).unwrap(), body_b);
}

/// C1 against a real native peer: A's Overwrite is acknowledged and synced, A's local Done is
/// cut, B overwrites, A reopens and must settle from its witness without republishing.
/// Proves post-ack/post-sync pre-Done reconciliation only; not lost-wire-reply, not C2.
///
/// The peer is never started here. An external supervisor supplies, by environment:
/// - `SSYNC_C1_ENDPOINT`: numeric IPv4 loopback `a.b.c.d:port` of a disposable, vault-less peer
/// - `SSYNC_C1_TOKEN_FILE`: absolute path of an owner-only regular file holding its bearer token
/// - `SSYNC_C1_SCRATCH`: absolute path of an owner-only directory for all client state
///
/// Failures carry fixed labels only: no endpoint, token, key or vault material.
#[cfg(unix)]
#[test]
#[ignore = "requires supervisor-provided SSYNC_C1_ENDPOINT, SSYNC_C1_TOKEN_FILE and SSYNC_C1_SCRATCH"]
fn c1_native_ack_before_settle_preserves_newer_edit() {
    use rustix::fs::{Mode, OFlags};
    use ssync_core::{QueueKind, UploadStatus};
    use std::{io::Read, os::unix::fs::MetadataExt, path::PathBuf};

    fn must<T, E>(r: Result<T, E>, what: &'static str) -> T {
        r.unwrap_or_else(|_| panic!("c1-native: {what}"))
    }
    fn var(name: &'static str) -> String {
        must(std::env::var(name), name)
    }
    struct NoSource(AtomicBool);
    impl TransferSources for NoSource {
        fn open<'s>(&'s self, _job: u64) -> ssync_core::Result<Box<dyn ByteSource + 's>> {
            self.0.store(true, Ordering::SeqCst);
            Err(SsyncError::NotFound)
        }
    }
    const X0: &[u8] = b"initial X";
    const A: &[u8] = b"overwrite version A";
    const B: &[u8] = b"independent edit B after sync";

    // Target: re-rendered from the parsed address, so nothing but numeric loopback survives.
    let addr: std::net::SocketAddrV4 = must(
        var("SSYNC_C1_ENDPOINT").parse(),
        "endpoint is not numeric IPv4 host:port",
    );
    assert!(
        addr.ip().is_loopback() && addr.port() != 0,
        "c1-native: endpoint is not a loopback port"
    );
    let url = format!("http://{addr}");

    // ponytail: only the leaf of each path is checked; ancestors are the supervisor's contract.
    let scratch = PathBuf::from(var("SSYNC_C1_SCRATCH"));
    let sm = must(fs::symlink_metadata(&scratch), "scratch is unreadable");
    assert!(
        scratch.is_absolute() && sm.file_type().is_dir() && sm.mode() & 0o077 == 0,
        "c1-native: scratch is not an absolute owner-only directory"
    );
    let tmp = must(tempfile::tempdir_in(&scratch), "scratch is not writable");
    let uid = must(fs::symlink_metadata(tmp.path()), "scratch is unreadable").uid();
    assert!(sm.uid() == uid, "c1-native: scratch has another owner");

    let token_path = PathBuf::from(var("SSYNC_C1_TOKEN_FILE"));
    assert!(
        token_path.is_absolute(),
        "c1-native: token file is not an absolute owner-only regular file"
    );
    let tm = must(fs::symlink_metadata(&token_path), "token file is unreadable");
    let token_fd = must(
        rustix::fs::open(
            &token_path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ),
        "token file is unreadable",
    );
    let token_file = fs::File::from(token_fd);
    let fm = must(token_file.metadata(), "token file is unreadable");
    assert!(
        tm.file_type().is_file()
            && fm.file_type().is_file()
            && (tm.dev(), tm.ino()) == (fm.dev(), fm.ino())
            && fm.mode() & 0o077 == 0
            && fm.uid() == uid
            && fm.len() <= 4096,
        "c1-native: token file is not an absolute owner-only regular file"
    );
    let mut token_raw = zeroize::Zeroizing::new([0u8; 4097]);
    let mut token_len = 0usize;
    let mut token_reader = token_file.take(token_raw.len() as u64);
    while token_len < token_raw.len() {
        match token_reader.read(&mut token_raw[token_len..]) {
            Ok(0) => break,
            Ok(k) => token_len += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => panic!("c1-native: token file is unreadable"),
        }
    }
    assert!(
        token_len <= 4096,
        "c1-native: token file exceeds 4096 bytes"
    );
    let token = must(
        std::str::from_utf8(&token_raw[..token_len]),
        "token file is unreadable",
    )
    .trim_end();

    let http = must(ssync_net::HttpRemote::new(&url, token), "peer client rejected");
    assert!(
        must(http.get_vault(), "peer vault probe failed").is_none(),
        "c1-native: peer already has a vault; not disposable"
    );
    must(
        http.create_vault(&must(SECRETS.0.to_json(), "vault header")),
        "peer refused vault creation",
    );
    let head = || must(http.log_head(), "peer head read failed");
    assert!(head() == 0, "c1-native: peer log is not empty");
    // Every entry must authenticate; compare full payload and decoded metadata without Debug.
    #[derive(PartialEq, Eq)]
    struct LogEntryView {
        seq: u64,
        rid: RecordId,
        payload: Vec<u8>,
        device_name: String,
        device_id: Vec<u8>,
        op_count: usize,
        puts: Vec<(Vec<u8>, Vec<u8>)>,
    }
    let history = || -> Vec<LogEntryView> {
        let page = must(http.read_log(0, 1000, 100 * 1024 * 1024), "peer log read failed");
        assert!(
            page.entries.len() as u64 == page.head_seq,
            "c1-native: peer log page is incomplete"
        );
        page.entries
            .into_iter()
            .enumerate()
            .map(|(i, e)| {
                assert!(e.seq == i as u64 + 1, "c1-native: peer log has a gap");
                let rec = must(
                    fmt::open_record(
                        &SECRETS.1.log_key(),
                        SECRETS.0.vault_id(),
                        &e.record_id,
                        &e.payload,
                    ),
                    "peer log entry does not authenticate",
                );
                let op_count = rec.ops.len();
                let puts = rec
                    .ops
                    .into_iter()
                    .filter_map(|op| match op.kind {
                        Some(fmt::record::op::Kind::Put(p)) => {
                            p.file.map(|f| (p.id, f.content_hash.clone()))
                        }
                        _ => None,
                    })
                    .collect();
                LogEntryView {
                    seq: e.seq,
                    rid: e.record_id,
                    payload: e.payload,
                    device_name: rec.device_name,
                    device_id: rec.device_id,
                    op_count,
                    puts,
                }
            })
            .collect()
    };

    let dir = |name: &str| tmp.path().join(name).to_str().map(String::from);
    let open = |who: &str| {
        must(
            Vault::open(
                must(dir(&format!("{who}-data")).ok_or(()), "scratch is not UTF-8"),
                must(dir(&format!("{who}-cache")).ok_or(()), "scratch is not UTF-8"),
            ),
            "vault open failed",
        )
    };
    let unlock = |v: &Vault| {
        must(
            v.unlock_with_recovery_key(SECRETS.2.to_text().to_string()),
            "unlock failed",
        )
    };
    let read = |v: &Vault, node: &str| {
        let r = must(v.open_file(node.into()), "open X failed");
        let size = must(r.size(), "size of X failed") as u32;
        must(r.read(0, size), "read X failed")
    };
    let put = |v: &Vault, bytes: &[u8]| {
        must(
            v.upload_stream(
                upload_req(0, "doc.txt", bytes, ConflictPolicy::Overwrite),
                &Fixed(bytes.to_vec()),
                &Quiet,
                &CancelToken::new(),
            ),
            "direct upload failed",
        )
    };

    let a = open("a");
    must(
        a.configure(url.clone(), token.to_string(), "client-a".into()),
        "A configure failed",
    );
    unlock(&a);
    let b = open("b");
    must(
        b.configure(url.clone(), token.to_string(), "client-b".into()),
        "B configure failed",
    );
    unlock(&b);

    let seeded = put(&a, X0);
    assert!(
        seeded.status == UploadStatus::Uploaded,
        "c1-native: seed did not upload"
    );
    let x = seeded.node.id;
    let x_id = must(hex::decode(&x), "X id is not hex");
    assert!(head() == 1, "c1-native: head after seed is not 1");
    let seed_log = history();
    assert!(
        seed_log.len() == 1
            && seed_log[0].device_name == "client-a"
            && !seed_log[0].device_id.is_empty()
            && seed_log[0].op_count == 1
            && seed_log[0].puts == [(x_id.clone(), fmt::content_hash(X0).to_vec())],
        "c1-native: peer seq 1 is not A's seed on X"
    );
    let a_device_id = seed_log[0].device_id.clone();

    let job = must(
        a.transfer_enqueue(upload_req(0, "doc.txt", A, ConflictPolicy::Overwrite)),
        "A enqueue failed",
    );
    let sources = Sources::default();
    sources.insert(job, A.to_vec());
    let a_hash = fmt::content_hash(A).to_vec();
    let attempts = |db: &rusqlite::Connection| -> Vec<(Vec<u8>, Vec<u8>, i64)> {
        let mut stmt = must(
            db.prepare("SELECT rid,node,expected_head FROM transfer_attempts WHERE job=?1"),
            "A witness query failed",
        );
        let rows = must(
            stmt.query_map([job as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))),
            "A witness query failed",
        );
        must(rows.collect(), "A witness query failed")
    };
    // Raw SQLCipher on A's store only; not `keyed`, whose unwrap could echo the key pragma.
    let a_db = || {
        let db = must(
            rusqlite::Connection::open_with_flags(
                tmp.path().join("a-data/store.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                    | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
            ),
            "A store open failed",
        );
        const PREFIX: &str = "PRAGMA key = \"x'";
        const SUFFIX: &str = "'\"; PRAGMA cipher_page_size=16384; PRAGMA temp_store=MEMORY;";
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let raw = SECRETS.1.local_key();
        let bytes = raw.as_bytes();
        let mut key = zeroize::Zeroizing::new(String::with_capacity(
            PREFIX.len() + bytes.len() * 2 + SUFFIX.len(),
        ));
        key.push_str(PREFIX);
        for &b in bytes {
            key.push(HEX[(b >> 4) as usize] as char);
            key.push(HEX[(b & 0x0f) as usize] as char);
        }
        key.push_str(SUFFIX);
        must(db.execute_batch(&key), "A store key failed");
        db
    };
    let log_after_a = {
        let db = a_db();
        must(
            db.execute_batch(&format!(
                "CREATE TRIGGER c1_native_cut BEFORE UPDATE OF state ON transfer_jobs
                 WHEN new.state=2 AND old.id={job}
                 BEGIN SELECT RAISE(ABORT, 'c1 native cut before settle'); END;"
            )),
            "trigger install failed",
        );
        let cut = a.transfer_run_queue(1, &sources, &Quiet, &CancelToken::new());
        assert!(
            matches!(cut, Err(SsyncError::Io(_))),
            "c1-native: cut drain did not fail with Io"
        );
        assert!(
            a.last_queue_cleanup_diagnostic(QueueKind::Transfer).is_none(),
            "c1-native: cut drain left cleanup diagnostic"
        );
        must(db.execute_batch("DROP TRIGGER c1_native_cut"), "trigger removal failed");
        let listed = must(a.transfer_list(0, 10), "A list failed");
        assert!(
            listed.len() == 1
                && listed[0].id == job
                && listed[0].state == TransferState::Queued
                && listed[0].error.is_none(),
            "c1-native: cut job is not Queued without error"
        );
        assert!(head() == 2, "c1-native: head after A is not 2");

        let witness = attempts(&db);
        assert!(witness.len() == 1, "c1-native: A has not exactly one witness");
        let (rid, node, expected_head) = &witness[0];
        assert!(
            *node == x_id && *expected_head == 1,
            "c1-native: A witness is not X at expected head 1"
        );
        let seen: Vec<u8> = must(
            db.query_row("SELECT rid FROM seen WHERE seq=2", [], |r| r.get(0)),
            "A has no authenticated seq 2",
        );
        assert!(seen == *rid, "c1-native: A witness is not seen at seq 2");
        let log = history();
        assert!(
            log.len() == 2
                && log[0] == seed_log[0]
                && log[1].rid.as_slice() == rid.as_slice()
                && log[1].device_name == "client-a"
                && log[1].device_id == a_device_id
                && log[1].op_count == 1
                && log[1].puts == [(x_id.clone(), a_hash.clone())],
            "c1-native: peer seq 2 is not A's single put on X"
        );
        log
    };
    drop(a);

    // B is an ordinary second client: sync through seq 2, then overwrite X.
    must(b.sync_now(), "B sync failed");
    let edited = put(&b, B);
    assert!(
        edited.status == UploadStatus::Overwritten && edited.node.id == x,
        "c1-native: B did not overwrite X in place"
    );
    assert!(head() == 3, "c1-native: head after B is not 3");
    assert!(read(&b, &x) == B, "c1-native: B does not read its own bytes");
    let before = history();
    assert!(
        before.len() == 3
            && before[..2] == log_after_a[..]
            && before[2].device_name == "client-b"
            && !before[2].device_id.is_empty()
            && before[2].device_id != a_device_id
            && before[2].op_count == 1
            && before[2].puts == [(x_id.clone(), fmt::content_hash(B).to_vec())],
        "c1-native: peer seq 3 is not B's single put on X"
    );

    // A returns with its original store: the witness settles the job before any source opens.
    let a = open("a");
    unlock(&a);
    let source = NoSource(AtomicBool::new(false));
    let done = must(
        a.transfer_run_queue(1, &source, &Quiet, &CancelToken::new()),
        "recovery drain failed",
    );
    assert!(
        !source.0.load(Ordering::SeqCst),
        "c1-native: recovery reopened the source"
    );
    assert!(done == 1, "c1-native: recovery did not complete one job");
    let listed = must(a.transfer_list(0, 10), "A list failed");
    assert!(
        listed.len() == 1
            && listed[0].id == job
            && listed[0].state == TransferState::Done
            && listed[0].node_id == x,
        "c1-native: original job is not Done on X"
    );
    assert!(attempts(&a_db()).is_empty(), "c1-native: witness outlived Done");

    assert!(head() == 3, "c1-native: recovery moved the head");
    let after = history();
    assert!(after == before, "c1-native: recovery changed peer history");
    assert!(
        after.iter().flat_map(|e| &e.puts).filter(|p| p.1 == a_hash).count() == 1,
        "c1-native: A is not committed exactly once"
    );
    must(a.sync_now(), "A sync failed");
    must(b.sync_now(), "B sync failed");
    assert!(
        read(&a, &x) == B && read(&b, &x) == B,
        "c1-native: B's bytes were not preserved on X"
    );
}
