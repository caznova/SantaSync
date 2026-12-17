//! C4 durable transfer queue (CLIENT_API §7.1): lifecycle, both upload lanes,
//! single-record publication, journal resume, source-identity restart, focus
//! preemption, policy admission, plain-v1 fallback and job-level failure isolation.
use super::*;
use ssync_core::{
    ByteSource, CancelToken, ConflictPolicy, Fixed, ROOT_ID, SsyncError, TransferJob, TransferKind,
    TransferPolicy, TransferProgress, TransferSources, TransferState, UploadRequest,
};
use ssync_net::{
    BatchPutResult, BlobId, CallKind, LogPage, MemoryRemote, PutOutcome, RecordId, Remote,
    RemoteResult, ServerStats, VaultHeader,
};
#[path = "transfer_busy.rs"]
mod busy_policy;
#[path = "transfer_http.rs"]
mod http_interrupt;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

/// Writer chunk size: files above this take the parallel chunk lane.
const W: usize = fmt::blob::WRITER_CHUNK_SIZE as usize;
const TEN: Duration = Duration::from_secs(10);

/// Serves each job from its own byte string, like a host re-opening sources by id.
#[derive(Default, Clone)]
struct Map(Arc<Mutex<HashMap<u64, Vec<u8>>>>);
impl Map {
    fn insert(&self, job: u64, bytes: Vec<u8>) {
        self.0.lock().unwrap().insert(job, bytes);
    }
}
impl TransferSources for Map {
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
struct Log(Mutex<Vec<(u64, u64)>>);
impl TransferProgress for Log {
    fn on_progress(&self, done: u64, total: u64) {
        self.0.lock().unwrap().push((done, total));
    }
}
fn req(
    parent: u64,
    name: &str,
    plain: &[u8],
    thumb: Option<&[u8]>,
    policy: ConflictPolicy,
) -> UploadRequest {
    UploadRequest {
        parent_id: text(parent),
        name: name.into(),
        mime: if name.ends_with(".jpg") {
            "image/jpeg"
        } else {
            "text/plain"
        }
        .into(),
        size: plain.len() as u64,
        mtime_ms: 1_700_000_000_000,
        taken_at_ms: 0,
        width: 0,
        height: 0,
        duration_ms: 0,
        thumb: thumb.map(<[u8]>::to_vec),
        conflict_policy: policy,
    }
}
fn skip(parent: u64, name: &str, plain: &[u8]) -> UploadRequest {
    req(parent, name, plain, None, ConflictPolicy::Skip)
}
fn large(chunks: usize, seed: u8) -> Vec<u8> {
    (0..chunks * W + 1000)
        .map(|i| ((i.wrapping_mul(seed as usize) + i) % 251) as u8)
        .collect()
}
fn configured(f: &Fixture, remote: impl Remote + 'static) -> Vault {
    let v = f.open_remote(remote);
    v.configure(URL.into(), TOKEN.into(), "queue-test".into())
        .unwrap();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    v
}
fn job(v: &Vault, id: u64) -> TransferJob {
    v.transfer_list(0, 1000)
        .unwrap()
        .into_iter()
        .find(|j| j.id == id)
        .unwrap()
}
fn run(v: &Vault, max_jobs: u32, sources: &dyn TransferSources) -> ssync_core::Result<u32> {
    v.transfer_run_queue(max_jobs, sources, &Log::default(), &CancelToken::new())
}
/// Interrupts `job` after its first window of four acknowledged chunks: the
/// fourth response is held, the call is cancelled, then the response lands.
fn interrupt_after_first_window(v: &Vault, gate: &tap::Gate, sources: &Map) {
    let cancel = CancelToken::new();
    let events = gate.arm(&[CallKind::PutBlob]);
    thread::scope(|s| {
        let worker = s.spawn(|| v.transfer_run_queue(1, sources, &Log::default(), &cancel));
        for _ in 0..3 {
            events.recv_timeout(TEN).unwrap().1.send(()).unwrap();
        }
        let (_, held) = events.recv_timeout(TEN).unwrap();
        cancel.cancel();
        gate.disarm();
        held.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), Err(SsyncError::Cancelled));
    });
}

#[test]
fn cancellation_during_source_callback_does_not_fail_the_job() {
    struct CancelOpen<'a>(&'a CancelToken);
    impl TransferSources for CancelOpen<'_> {
        fn open<'s>(&'s self, _: u64) -> ssync_core::Result<Box<dyn ByteSource + 's>> {
            self.0.cancel();
            // A provider may report its own I/O error from an interrupted open.
            Err(SsyncError::Io("provider disconnected".into()))
        }
    }
    struct CancelRead;
    impl ByteSource for CancelRead {
        fn len(&self) -> ssync_core::Result<u64> {
            Ok(1)
        }
        fn read(&self, _: u64, _: u32) -> ssync_core::Result<Vec<u8>> {
            Err(SsyncError::Cancelled)
        }
    }
    impl TransferSources for CancelRead {
        fn open<'s>(&'s self, _: u64) -> ssync_core::Result<Box<dyn ByteSource + 's>> {
            Ok(Box::new(CancelRead))
        }
    }
    let f = Fixture::new();
    let v = configured(&f, f.remote.clone());
    let id = v.transfer_enqueue(skip(0, "cancel.bin", b"c")).unwrap();
    let cancel = CancelToken::new();
    assert_eq!(
        v.transfer_run_queue(1, &CancelOpen(&cancel), &Log::default(), &cancel),
        Err(SsyncError::Cancelled)
    );
    assert_eq!(run(&v, 1, &CancelRead), Err(SsyncError::Cancelled));
    assert_eq!(job(&v, id).state, TransferState::Queued);
    assert_eq!(job(&v, id).error, None);
}

const BUSY_DELAY: Duration = Duration::from_millis(30);

#[derive(Default)]
struct BusyOnce {
    first: Option<(BlobId, blake3::Hash, Instant)>,
    retried: bool,
}

/// A plain v1 server: no `batch_blobs` capability and no batch route.
struct Plain(MemoryRemote, Option<Arc<Mutex<BusyOnce>>>);
impl Remote for Plain {
    fn stats(&self) -> RemoteResult<ServerStats> {
        let mut stats = self.0.stats()?;
        stats.capabilities.retain(|c| c != "batch_blobs");
        Ok(stats)
    }
    fn put_blobs_batch(&self, _blobs: &[(BlobId, &[u8])]) -> RemoteResult<BatchPutResult> {
        Err(ssync_net::RemoteError::NotFound)
    }
    fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
        self.0.get_vault()
    }
    fn create_vault(&self, b: &[u8]) -> RemoteResult<()> {
        self.0.create_vault(b)
    }
    fn replace_vault(&self, b: &[u8], tag: &str) -> RemoteResult<()> {
        self.0.replace_vault(b, tag)
    }
    fn append_log(&self, id: &RecordId, b: &[u8], head: Option<u64>) -> RemoteResult<u64> {
        self.0.append_log(id, b, head)
    }
    fn read_log(&self, after: u64, limit: u32, max: u64) -> RemoteResult<LogPage> {
        self.0.read_log(after, limit, max)
    }
    fn log_head(&self) -> RemoteResult<u64> {
        self.0.log_head()
    }
    fn wait_log(&self, after: u64, timeout_s: u32) -> RemoteResult<u64> {
        self.0.wait_log(after, timeout_s)
    }
    fn put_blob(&self, id: &BlobId, b: &[u8]) -> RemoteResult<PutOutcome> {
        if let Some(probe) = &self.1 {
            let mut probe = probe.lock().unwrap();
            match probe.first {
                None => {
                    probe.first = Some((*id, blake3::hash(b), Instant::now()));
                    return Err(ssync_net::RemoteError::RateLimited {
                        code: "upload_busy".into(),
                        retry_after: Some(BUSY_DELAY),
                    });
                }
                Some((first_id, hash, after)) if first_id == *id => {
                    assert_eq!(hash, blake3::hash(b));
                    assert!(after.elapsed() >= BUSY_DELAY);
                    assert!(!probe.retried, "acknowledged PUT was resent");
                    probe.retried = true;
                }
                _ => (),
            }
        }
        self.0.put_blob(id, b)
    }
    fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
        self.0.get_blob(id)
    }
    fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
        self.0.has_blob(id)
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
        self.0.missing_blobs(ids)
    }
}

#[test]
fn queue_rows_are_durable_encrypted_and_validate_like_upload_stream() {
    let (f, v) = Fixture::configured();
    f.append(vec![dir(1, 0, "folder")]);
    v.sync_now().unwrap();
    let plain = vec![5u8; 1000];
    let a = v.transfer_enqueue(skip(1, "a.txt", &plain)).unwrap();
    assert_eq!(
        v.transfer_enqueue(skip(1, "a.txt", &plain)).unwrap(),
        a,
        "identical queued work is idempotent"
    );
    let b = v
        .transfer_enqueue(req(1, "b.jpg", JPEG, Some(JPEG), ConflictPolicy::Overwrite))
        .unwrap();
    let c = v
        .transfer_enqueue(req(1, "c.txt", &plain, None, ConflictPolicy::KeepBoth))
        .unwrap();
    assert!(b > a && c > b, "ids are monotonic");
    let jobs = v.transfer_list(0, 10).unwrap();
    assert_eq!(
        jobs.iter().map(|j| j.id).collect::<Vec<_>>(),
        [c, b, a],
        "newest first"
    );
    for j in &jobs {
        assert_eq!(
            (j.kind, j.state),
            (TransferKind::Upload, TransferState::Queued)
        );
        assert_eq!(
            (j.parent_id.as_str(), j.bytes_done, j.error.as_ref()),
            (text(1).as_str(), 0, None)
        );
        assert_eq!(j.node_id.len(), 32);
    }
    assert_eq!((jobs[2].name.as_str(), jobs[2].size), ("a.txt", 1000));
    assert_eq!(v.transfer_list(5, 10).unwrap().len(), 0);
    assert!(matches!(
        v.transfer_list(0, 1001),
        Err(SsyncError::InvalidArgument(_))
    ));
    // Validation mirrors `upload_stream`.
    assert_eq!(
        v.transfer_enqueue(skip(7, "x.txt", &plain)),
        Err(SsyncError::NotFound)
    );
    for bad in ["", ".", "..", "bad/name", "a\0b"] {
        assert!(
            matches!(
                v.transfer_enqueue(skip(1, bad, &plain)),
                Err(SsyncError::InvalidArgument(_))
            ),
            "{bad:?}"
        );
    }
    let empty = v.transfer_enqueue(skip(1, "zero.txt", &[])).unwrap();
    v.transfer_remove(empty).unwrap();
    // The job row keeps a 32-byte key and a sealed preview, never a JPEG, under K_local.
    let db = f.db();
    let (key, thumb, state): (Vec<u8>, Option<Vec<u8>>, i64) = db
        .query_row(
            "SELECT key,thumb,state FROM transfer_jobs WHERE id=?1",
            [b],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((key.len(), state), (32, 0));
    let thumb = thumb.expect("supplied preview is sealed at enqueue");
    assert!(thumb.len() > 100 && !thumb.starts_with(&[0xff, 0xd8, 0xff]));
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM transfer_jobs WHERE thumb IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    drop(db);
    // Cancel keeps the journal, resume re-queues, remove forgets.
    v.transfer_cancel(a).unwrap();
    v.transfer_cancel(a).unwrap();
    assert_eq!(job(&v, a).state, TransferState::Cancelled);
    v.transfer_resume(a).unwrap();
    v.transfer_resume(a).unwrap();
    assert_eq!(job(&v, a).state, TransferState::Queued);
    v.transfer_remove(c).unwrap();
    assert!(v.transfer_list(0, 10).unwrap().iter().all(|j| j.id != c));
    for op in [
        v.transfer_cancel(c),
        v.transfer_resume(c),
        v.transfer_remove(c),
        v.transfer_cancel(u64::MAX),
    ] {
        assert_eq!(op, Err(SsyncError::NotFound));
    }
    // Rows survive lock; every queue call needs unlock.
    let key = v.export_session_key().unwrap();
    v.lock().unwrap();
    assert_eq!(v.transfer_list(0, 1), Err(SsyncError::Locked));
    assert!(v.transfer_enqueue(skip(1, "locked.txt", &plain)).is_err());
    assert_eq!(run(&v, 1, &Map::default()), Err(SsyncError::Locked));
    v.unlock_with_session_key(key).unwrap();
    let jobs = v.transfer_list(0, 10).unwrap();
    assert_eq!(jobs.iter().map(|j| j.id).collect::<Vec<_>>(), [b, a]);
}

#[test]
fn queue_drains_small_and_large_files_through_both_lanes_and_publishes_once() {
    let (f, v) = Fixture::configured();
    f.append(vec![dir(1, 0, "A"), dir(2, 0, "B")]);
    v.sync_now().unwrap();
    let small = b"small file".to_vec();
    let photo = JPEG.to_vec();
    let big = large(2, 1); // 3 chunks
    let sources = Map::default();
    let sa = v.transfer_enqueue(skip(1, "small.txt", &small)).unwrap();
    let sp = v
        .transfer_enqueue(req(1, "photo.jpg", &photo, None, ConflictPolicy::Skip))
        .unwrap();
    let sl = v.transfer_enqueue(skip(2, "large.bin", &big)).unwrap();
    for (id, bytes) in [(sa, &small), (sp, &photo), (sl, &big)] {
        sources.insert(id, bytes.clone());
    }
    let progress = Log::default();
    let records = f.remote.call_count(CallKind::AppendLog);
    assert_eq!(
        v.transfer_run_queue(10, &sources, &progress, &CancelToken::new())
            .unwrap(),
        3
    );
    let jobs = v.transfer_list(0, 10).unwrap();
    for j in &jobs {
        assert_eq!(
            (j.state, j.bytes_done, j.error.as_ref()),
            (TransferState::Done, j.size, None)
        );
    }
    let node = |id: u64| v.get_node(job(&v, id).node_id).unwrap();
    assert_eq!(
        (node(sa).size, node(sa).mime.as_str()),
        (small.len() as u64, "text/plain")
    );
    assert_eq!(node(sa).mtime_ms, 1_700_000_000_000);
    assert_eq!(
        (node(sl).name.as_str(), node(sl).parent_id.as_str()),
        ("large.bin", text(2).as_str())
    );
    assert_eq!(v.read_file(node(sa).id, 0, 100).unwrap(), small);
    assert_eq!(
        v.read_file(node(sl).id.clone(), W as u64 - 2, 4).unwrap(),
        big[W - 2..W + 2]
    );
    assert_eq!(
        v.read_file(node(sl).id, (2 * W) as u64, 1000).unwrap(),
        big[2 * W..]
    );
    let photo_id = node(sp).id;
    assert!(node(sp).has_thumb);
    assert!(
        v.thumbnail(photo_id.clone())
            .unwrap()
            .unwrap()
            .starts_with(&[0xff, 0xd8, 0xff])
    );
    assert_eq!(v.read_file(photo_id, 0, photo.len() as u32).unwrap(), photo);
    // Lanes: both small ciphertexts in one batch; three chunks and one preview individually;
    // one writer record published the three files.
    assert_eq!(f.remote.call_count(CallKind::BatchPut), 1);
    assert_eq!(f.remote.call_count(CallKind::PutBlob), 4);
    assert_eq!(f.remote.call_count(CallKind::AppendLog) - records, 1);
    // Progress is monotonic and ends at the group total.
    let events = progress.0.lock().unwrap().clone();
    let total = small.len() as u64 + photo.len() as u64 + big.len() as u64;
    assert_eq!(events.last(), Some(&(total, total)));
    assert!(events.iter().all(|&(_, t)| t == total));
    assert!(events.windows(2).all(|w| w[0].0 <= w[1].0));
    // Settled rows hold no key or journal; an empty queue is a no-op.
    let (chunks, keys): (i64, i64) = f
        .db()
        .query_row(
            "SELECT (SELECT count(*) FROM transfer_chunks),
                    (SELECT count(*) FROM transfer_jobs WHERE key<>x'')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((chunks, keys), (0, 0));
    assert_eq!(run(&v, 10, &sources).unwrap(), 0);
    v.transfer_cancel(sa).unwrap();
    assert_eq!(job(&v, sa).state, TransferState::Done);
}

#[test]
fn interrupted_upload_resumes_from_its_journal_and_a_changed_source_restarts() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = configured(&f, gate.remote(f.remote.clone()));
    let sources = Map::default();
    let plain = large(4, 3); // 5 chunks: two windows
    let first = v.transfer_enqueue(skip(0, "big.bin", &plain)).unwrap();
    sources.insert(first, plain.clone());
    interrupt_after_first_window(&v, &gate, &sources);
    assert_eq!(f.remote.call_count(CallKind::PutBlob), 4);
    let j = job(&v, first);
    assert_eq!(
        (j.state, j.bytes_done),
        (TransferState::Queued, 4 * W as u64)
    );
    // Emulate a crash after the journal commit but before the driver could requeue.
    f.db()
        .execute("UPDATE transfer_jobs SET state=1 WHERE id=?1", [first])
        .unwrap();
    let key = v.export_session_key().unwrap();
    drop(v);
    let v = f.open_remote(gate.remote(f.remote.clone()));
    v.unlock_with_session_key(key).unwrap();
    let resumed = job(&v, first);
    assert_eq!(
        (resumed.state, resumed.bytes_done),
        (TransferState::Running, 4 * W as u64)
    );
    // Probe the four acknowledged chunks and send only the fifth.
    assert_eq!(run(&v, 1, &sources).unwrap(), 1);
    assert_eq!(f.remote.call_count(CallKind::PutBlob), 5);
    assert_eq!(f.remote.call_count(CallKind::HasBlob), 4);
    let j = job(&v, first);
    assert_eq!(j.state, TransferState::Done);
    assert_eq!(v.read_file(j.node_id.clone(), 0, 16).unwrap(), plain[..16]);
    assert_eq!(
        v.read_file(j.node_id, 4 * W as u64, W as u32).unwrap(),
        plain[4 * W..]
    );
    assert_eq!(run(&v, 1, &sources).unwrap(), 0);

    // A source that no longer matches its journal is not trusted: the job
    // restarts under a fresh key and every chunk is sent again.
    let second = v.transfer_enqueue(skip(0, "big2.bin", &plain)).unwrap();
    sources.insert(second, plain.clone());
    interrupt_after_first_window(&v, &gate, &sources);
    let puts = f.remote.call_count(CallKind::PutBlob);
    assert_eq!(job(&v, second).bytes_done, 4 * W as u64);
    let changed = large(4, 5);
    sources.insert(second, changed.clone());
    assert_eq!(run(&v, 1, &sources).unwrap(), 1);
    assert_eq!(f.remote.call_count(CallKind::PutBlob) - puts, 5);
    let j = job(&v, second);
    assert_eq!(j.state, TransferState::Done);
    assert_eq!(
        v.read_file(j.node_id.clone(), 0, 16).unwrap(),
        changed[..16]
    );
    assert_eq!(
        v.read_file(j.node_id, 4 * W as u64, W as u32).unwrap(),
        changed[4 * W..]
    );
    // Blobs of the abandoned attempt were never referenced by a published record.
    let src = v.node_source(&job(&v, second).node_id).unwrap();
    assert_eq!(src.file.as_ref().unwrap().chunk_ids.len(), 5 * 32);
}

#[test]
fn focus_switch_preempts_a_large_upload_at_the_window_boundary_and_keeps_progress() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    // Recorder inside the gate: every dispatched call kind, in order.
    let log = Arc::new(Mutex::new(Vec::new()));
    let recorder = {
        let log = log.clone();
        move |kind: CallKind| log.lock().unwrap().push(kind)
    };
    let v = configured(&f, gate.remote(tap::Tap::new(f.remote.clone(), recorder)));
    f.append(vec![dir(1, 0, "A"), dir(2, 0, "B")]);
    v.sync_now().unwrap();
    let sources = Map::default();
    let big = large(4, 2);
    let now = b"foreground".to_vec();
    let a = v.transfer_enqueue(skip(1, "big.bin", &big)).unwrap();
    let b = v.transfer_enqueue(skip(2, "now.txt", &now)).unwrap();
    sources.insert(a, big.clone());
    sources.insert(b, now.clone());
    v.set_active_folder(Some(id(1))).unwrap();
    let events = gate.arm(&[CallKind::PutBlob]);
    thread::scope(|s| {
        // B is not in the current ready window when focus changes.
        let worker = s.spawn(|| run(&v, 1, &sources));
        // Hold one response of A's first window, move the focus to B, let the window land.
        let (_, held) = events.recv_timeout(TEN).unwrap();
        assert!(
            matches!(run(&v, 1, &sources), Err(SsyncError::Conflict(_))),
            "one driver per session"
        );
        assert!(matches!(v.transfer_remove(a), Err(SsyncError::Conflict(_))));
        v.set_active_folder(Some(id(2))).unwrap();
        for _ in 0..3 {
            events.recv_timeout(TEN).unwrap().1.send(()).unwrap();
        }
        gate.disarm();
        held.send(()).unwrap();
        assert_eq!(worker.join().unwrap().unwrap(), 2);
    });
    let log = log.lock().unwrap().clone();
    let puts: Vec<usize> = log
        .iter()
        .enumerate()
        .filter(|(_, k)| **k == CallKind::PutBlob)
        .map(|(i, _)| i)
        .collect();
    let batch = log.iter().position(|k| *k == CallKind::BatchPut).unwrap();
    assert_eq!(puts.len(), 5);
    assert!(
        batch < puts[4],
        "B's blob was batched before A's last chunk: {log:?}"
    );
    assert_eq!(log.iter().filter(|k| **k == CallKind::HasBlob).count(), 4);
    for id in [a, b] {
        assert_eq!(job(&v, id).state, TransferState::Done);
    }
    assert_eq!(v.read_file(job(&v, b).node_id, 0, 99).unwrap(), now);
    let a_node = v.get_node(job(&v, a).node_id).unwrap();
    assert_eq!(
        v.read_file(a_node.id, 4 * W as u64, W as u32).unwrap(),
        big[4 * W..]
    );
}

#[test]
fn eligible_scoped_drain_yields_to_focused_b_and_never_touches_excluded_jobs() {
    struct Opens(Map, Mutex<Vec<u64>>);
    impl TransferSources for Opens {
        fn open<'s>(&'s self, job: u64) -> ssync_core::Result<Box<dyn ByteSource + 's>> {
            self.1.lock().unwrap().push(job);
            self.0.open(job)
        }
    }
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let log = Arc::new(Mutex::new(Vec::new()));
    let recorder = {
        let log = log.clone();
        move |kind: CallKind| log.lock().unwrap().push(kind)
    };
    let v = configured(&f, gate.remote(tap::Tap::new(f.remote.clone(), recorder)));
    f.append(vec![dir(1, 0, "A"), dir(2, 0, "B")]);
    v.sync_now().unwrap();
    let sources = Opens(Map::default(), Mutex::new(Vec::new()));
    let big = large(4, 2);
    let now = b"foreground".to_vec();
    // Older than B and in B's folder: an unrestricted drain would take it first.
    let x = v.transfer_enqueue(skip(2, "excluded.txt", b"old")).unwrap();
    let a = v.transfer_enqueue(skip(1, "big.bin", &big)).unwrap();
    let b = v.transfer_enqueue(skip(2, "now.txt", &now)).unwrap();
    sources.0.insert(x, b"old".to_vec());
    sources.0.insert(a, big.clone());
    sources.0.insert(b, now.clone());
    let x_before = job(&v, x);
    let opts = ssync_core::TransferRunOptions::default();
    let cancel = CancelToken::new();
    assert_eq!(
        v.transfer_run_queue_eligible(&[], 1, &sources, &Log::default(), &cancel, opts),
        Ok(0),
        "empty never means all"
    );
    v.set_active_folder(Some(id(1))).unwrap();
    let events = gate.arm(&[CallKind::PutBlob]);
    thread::scope(|s| {
        let worker = s.spawn(|| {
            v.transfer_run_queue_eligible(&[a, b], 1, &sources, &Log::default(), &cancel, opts)
        });
        let (_, held) = events.recv_timeout(TEN).unwrap();
        v.set_active_folder(Some(id(2))).unwrap();
        for _ in 0..3 {
            events.recv_timeout(TEN).unwrap().1.send(()).unwrap();
        }
        gate.disarm();
        held.send(()).unwrap();
        assert_eq!(worker.join().unwrap().unwrap(), 2);
    });
    let log = log.lock().unwrap().clone();
    let puts: Vec<usize> = log
        .iter()
        .enumerate()
        .filter(|(_, k)| **k == CallKind::PutBlob)
        .map(|(i, _)| i)
        .collect();
    let batch = log.iter().position(|k| *k == CallKind::BatchPut).unwrap();
    assert_eq!(puts.len(), 5, "A's acknowledged prefix is not re-sent");
    assert!(batch < puts[4], "focused B overtook active A: {log:?}");
    assert_eq!(log.iter().filter(|k| **k == CallKind::BatchPut).count(), 1);
    assert!(
        !sources.1.lock().unwrap().contains(&x),
        "excluded job never opened"
    );
    assert_eq!(job(&v, x), x_before, "excluded job never mutated");
    assert_eq!(job(&v, x).state, TransferState::Queued);
    assert_eq!(v.read_file(job(&v, b).node_id, 0, 99).unwrap(), now);
    let a_node = v.get_node(job(&v, a).node_id).unwrap();
    assert_eq!(
        v.read_file(a_node.id, 4 * W as u64, W as u32).unwrap(),
        big[4 * W..]
    );
}

#[test]
fn eligible_scoped_settle_and_error_requeue_leave_excluded_stale_running_job_untouched() {
    struct CancelRead;
    impl ByteSource for CancelRead {
        fn len(&self) -> ssync_core::Result<u64> {
            Ok(1)
        }
        fn read(&self, _: u64, _: u32) -> ssync_core::Result<Vec<u8>> {
            Err(SsyncError::Cancelled)
        }
    }
    impl TransferSources for CancelRead {
        fn open<'s>(&'s self, _: u64) -> ssync_core::Result<Box<dyn ByteSource + 's>> {
            Ok(Box::new(CancelRead))
        }
    }
    let f = Fixture::new();
    let v = configured(&f, f.remote.clone());
    let sources = Map::default();
    let x = v.transfer_enqueue(skip(0, "x.txt", b"x")).unwrap();
    let a = v.transfer_enqueue(skip(0, "a.txt", b"a")).unwrap();
    let b = v.transfer_enqueue(skip(0, "b.txt", b"b")).unwrap();
    sources.insert(a, b"a".to_vec());
    // Excluded `Running` row left by an interrupted process.
    f.db()
        .execute("UPDATE transfer_jobs SET state=1 WHERE id=?1", [x])
        .unwrap();
    let x_before = job(&v, x);
    assert_eq!(x_before.state, TransferState::Running);
    let opts = ssync_core::TransferRunOptions::default();
    let cancel = CancelToken::new();
    let scoped = |ids: &[u64], s: &dyn TransferSources| {
        v.transfer_run_queue_eligible(ids, 1, s, &Log::default(), &cancel, opts)
    };
    assert_eq!(scoped(&[a], &sources), Ok(1));
    assert_eq!(job(&v, a).state, TransferState::Done);
    let after_settle = job(&v, x);
    // Re-stamp so the error path is observed on its own.
    f.db()
        .execute("UPDATE transfer_jobs SET state=1 WHERE id=?1", [x])
        .unwrap();
    assert_eq!(scoped(&[b], &CancelRead), Err(SsyncError::Cancelled));
    assert_eq!(job(&v, b).state, TransferState::Queued);
    let after_error = job(&v, x);
    assert_eq!(
        [after_settle.state, after_error.state],
        [TransferState::Running; 2],
        "[group settle, error requeue] reset an excluded job"
    );
    assert_eq!((after_settle, after_error), (x_before.clone(), x_before));
}

#[test]
fn eligible_rejects_oversized_ids_without_mutation_or_opening_and_preserves_empty_set() {
    struct NoOpen(Mutex<Vec<u64>>);
    impl TransferSources for NoOpen {
        fn open<'s>(&'s self, job: u64) -> ssync_core::Result<Box<dyn ByteSource + 's>> {
            self.0.lock().unwrap().push(job);
            Err(SsyncError::InvalidArgument("unexpected source open".into()))
        }
    }
    let f = Fixture::new();
    let v = configured(&f, f.remote.clone());
    let a = v.transfer_enqueue(skip(0, "a.txt", b"a")).unwrap();
    let a_before = job(&v, a);
    let sources = NoOpen(Mutex::new(Vec::new()));
    let opts = ssync_core::TransferRunOptions::default();
    let cancel = CancelToken::new();
    assert_eq!(
        v.transfer_run_queue_eligible(&[], 1, &sources, &Log::default(), &cancel, opts),
        Ok(0)
    );
    for ids in [&[a, i64::MAX as u64 + 1][..], &[u64::MAX, a][..]] {
        assert!(
            matches!(
                v.transfer_run_queue_eligible(ids, 1, &sources, &Log::default(), &cancel, opts),
                Err(SsyncError::InvalidArgument(_))
            ),
            "expected InvalidArgument for {ids:?}"
        );
    }
    assert_eq!(job(&v, a), a_before);
    assert!(sources.0.lock().unwrap().is_empty());
}

#[test]
fn mixed_focus_switch_after_final_upload_window() {
    let f = Fixture::new();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let trace = calls.clone();
    let gate = tap::Gate::default();
    let v = configured(
        &f,
        gate.remote(tap::Tap::new(f.remote.clone(), move |kind| {
            trace.lock().unwrap().push(kind)
        })),
    );
    let pa = f.info(b"pin A", Some(JPEG));
    let pb = f.info(b"pin B", Some(JPEG));
    let cached_a = f.blob_path(pa.chunk_id(0).unwrap());
    let cached_b = f.blob_path(pb.chunk_id(0).unwrap());
    f.append(vec![
        dir(1, 0, "A"),
        dir(2, 0, "B"),
        file(10, 1, "pin-a", pa),
        file(20, 2, "pin-b", pb),
        file(11, 1, "export-a", f.info(b"EA", None)),
        file(21, 2, "export-b", f.info(b"EB", None)),
    ]);
    v.sync_now().unwrap();
    let sources = Map::default();
    let big = large(1, 2);
    let a = v
        .transfer_enqueue(req(1, "a.bin", &big, Some(JPEG), ConflictPolicy::Skip))
        .unwrap();
    let b = v.transfer_enqueue(skip(2, "b.txt", b"B")).unwrap();
    let owner = v.begin_focus().unwrap();
    v.replace_focus(owner.clone(), 1, Some(id(1)), vec![text(10)])
        .unwrap();
    for n in [10, 20] {
        v.set_pinned(text(n), true).unwrap();
    }
    let out = tempfile::tempdir().unwrap();
    for n in [11, 21] {
        v.export_enqueue_file(text(n), out.path().to_str().unwrap().into(), None)
            .unwrap();
    }
    let export = || {
        v.export_run_queue(1, &Log::default(), &CancelToken::new())
            .unwrap()
    };
    sources.insert(a, big);
    sources.insert(b, b"B".to_vec());
    calls.lock().unwrap().clear();
    let events = gate.arm(&[CallKind::PutBlob]);
    thread::scope(|s| {
        let worker = s.spawn(|| run(&v, 1, &sources));
        let first = events.recv_timeout(TEN).unwrap().1;
        let last = events.recv_timeout(TEN).unwrap().1;
        v.replace_focus(owner.clone(), 2, Some(id(2)), vec![text(20)])
            .unwrap();
        let thumbs = v.thumbnail_step(owner.clone()).unwrap();
        assert_eq!(thumbs[0].id, text(20));
        assert_eq!(export(), 1);
        assert_eq!(std::fs::read(out.path().join("export-b")).unwrap(), b"EB");
        assert!(!out.path().join("export-a").exists());
        v.pin_download_step(1).unwrap();
        assert!(cached_b.exists() && !cached_a.exists());
        let batch = gate.arm(&[CallKind::BatchPut]);
        first.send(()).unwrap();
        last.send(()).unwrap();
        let (_, release) = batch.recv_timeout(TEN).unwrap();
        let ack = job(&v, a).bytes_done;
        gate.disarm();
        release.send(()).unwrap();
        assert_eq!(ack, (W + 1000) as u64);
        assert_eq!(worker.join().unwrap().unwrap(), 2);
    });

    assert_eq!(export(), 1);
    assert_eq!(std::fs::read(out.path().join("export-a")).unwrap(), b"EA");
    assert!(v.pin_download_step(u64::MAX).unwrap().done && cached_a.exists());
    assert!(
        v.thumbnail_step(owner)
            .unwrap()
            .iter()
            .any(|r| r.id == text(10) && r.bytes.as_deref() == Some(JPEG))
    );
    let writes: Vec<_> = calls
        .lock()
        .unwrap()
        .iter()
        .copied()
        .filter(|kind| matches!(kind, CallKind::PutBlob | CallKind::BatchPut))
        .collect();
    assert_eq!(
        writes,
        [
            CallKind::PutBlob,
            CallKind::PutBlob,
            CallKind::BatchPut,
            CallKind::PutBlob
        ]
    );
    assert_eq!(job(&v, a).state, TransferState::Done);
    assert_eq!(job(&v, b).state, TransferState::Done);
}

#[test]
fn focus_switch_during_preview_reselects_before_small_content_batch() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = configured(&f, gate.remote(f.remote.clone()));
    f.append(vec![dir(1, 0, "A"), dir(2, 0, "B")]);
    v.sync_now().unwrap();
    let a = v
        .transfer_enqueue(req(1, "a", b"A", Some(JPEG), ConflictPolicy::Skip))
        .unwrap();
    let b = v.transfer_enqueue(skip(2, "b", b"B")).unwrap();
    let sources = Map::default();
    sources.insert(a, vec![b'A']);
    sources.insert(b, vec![b'B']);
    v.set_active_folder(Some(id(1))).unwrap();
    let preview = gate.arm(&[CallKind::PutBlob]);
    thread::scope(|s| {
        let worker = s.spawn(|| run(&v, 1, &sources));
        let (_, held) = preview.recv_timeout(TEN).unwrap();
        v.set_active_folder(Some(id(2))).unwrap();
        let batches = gate.arm(&[CallKind::BatchPut]);
        held.send(()).unwrap();
        let (_, held) = batches.recv_timeout(TEN).unwrap();
        let first = job(&v, b).state;
        gate.disarm();
        held.send(()).unwrap();
        assert_eq!(worker.join().unwrap().unwrap(), 2);
        assert_eq!(first, TransferState::Running);
    });
}

#[test]
fn focus_switch_before_preview_prioritizes_b_for_empty_upload_like_nonempty_control() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct SwitchOnFirstOpen<'a> {
        inner: &'a Map,
        vault: &'a Vault,
        trigger: u64,
        target: fmt::Id,
        switched: AtomicBool,
    }
    impl TransferSources for SwitchOnFirstOpen<'_> {
        fn open<'s>(&'s self, job: u64) -> ssync_core::Result<Box<dyn ByteSource + 's>> {
            if job == self.trigger && !self.switched.swap(true, Ordering::SeqCst) {
                self.vault.set_active_folder(Some(self.target))?;
            }
            self.inner.open(job)
        }
    }

    fn run_case(a_bytes: &[u8]) -> (Vec<CallKind>, TransferJob, TransferJob, Option<Vec<u8>>) {
        let f = Fixture::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let trace = calls.clone();
        let v = configured(
            &f,
            tap::Tap::new(f.remote.clone(), move |kind| {
                trace.lock().unwrap().push(kind);
            }),
        );
        f.append(vec![dir(1, 0, "A"), dir(2, 0, "B")]);
        v.sync_now().unwrap();
        let a = v
            .transfer_enqueue(req(1, "a.bin", a_bytes, Some(JPEG), ConflictPolicy::Skip))
            .unwrap();
        let b = v.transfer_enqueue(skip(2, "b.txt", b"B")).unwrap();
        let sources = Map::default();
        sources.insert(a, a_bytes.to_vec());
        sources.insert(b, b"B".to_vec());
        v.set_active_folder(Some(id(1))).unwrap();
        calls.lock().unwrap().clear();
        let switching = SwitchOnFirstOpen {
            inner: &sources,
            vault: &v,
            trigger: a,
            target: id(2),
            switched: AtomicBool::new(false),
        };
        assert_eq!(run(&v, 1, &switching).unwrap(), 2);
        let writes: Vec<_> = calls
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|kind| matches!(kind, CallKind::PutBlob | CallKind::BatchPut))
            .collect();
        let ja = job(&v, a);
        let jb = job(&v, b);
        let thumb = v.thumbnail(ja.node_id.clone()).unwrap();
        (writes, ja, jb, thumb)
    }

    // Nonempty control: focus switch before preview yields A so B's batch runs first.
    let (control_writes, control_a, control_b, control_thumb) = run_case(b"A");
    assert_eq!(
        control_writes,
        [CallKind::BatchPut, CallKind::PutBlob, CallKind::BatchPut]
    );
    assert_eq!(control_a.state, TransferState::Done);
    assert_eq!(control_b.state, TransferState::Done);
    assert!(control_thumb.is_some());

    // Empty upload + nonempty preview: must match control by dispatching B before A's preview,
    // then resuming A to Done with its preview preserved.
    let (empty_writes, empty_a, empty_b, empty_thumb) = run_case(b"");
    assert_eq!(empty_writes, [CallKind::BatchPut, CallKind::PutBlob]);
    assert_eq!(empty_a.state, TransferState::Done);
    assert_eq!(empty_a.size, 0);
    assert_eq!(empty_b.state, TransferState::Done);
    assert!(empty_thumb.is_some());
}

#[test]
fn one_shot_empty_upload_with_preview_commits_despite_focus_switch() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct SwitchOnLen<'a> {
        vault: &'a Vault,
        target: fmt::Id,
        switched: AtomicBool,
    }
    impl ByteSource for SwitchOnLen<'_> {
        fn len(&self) -> ssync_core::Result<u64> {
            if !self.switched.swap(true, Ordering::SeqCst) {
                self.vault.set_active_folder(Some(self.target))?;
            }
            Ok(0)
        }
        fn read(&self, _: u64, _: u32) -> ssync_core::Result<Vec<u8>> {
            Ok(Vec::new())
        }
    }

    let f = Fixture::new();
    let v = configured(&f, f.remote.clone());
    f.append(vec![dir(1, 0, "A"), dir(2, 0, "B")]);
    v.sync_now().unwrap();
    let a = v
        .transfer_enqueue(req(1, "empty.bin", b"", Some(JPEG), ConflictPolicy::Skip))
        .unwrap();
    v.set_active_folder(Some(id(1))).unwrap();
    let src = SwitchOnLen {
        vault: &v,
        target: id(2),
        switched: AtomicBool::new(false),
    };
    let done = v
        .transfer_run(a, &src, &Log::default(), &CancelToken::new())
        .unwrap();
    assert_eq!(done.state, TransferState::Done);
    assert_eq!(done.size, 0);
    assert!(v.thumbnail(done.node_id).unwrap().is_some());
}

#[test]
fn export_fetches_two_chunks_concurrently_and_writes_in_file_order() {
    let f = Fixture::new();
    let gate = tap::Gate::default();
    let v = configured(&f, gate.remote(f.remote.clone()));
    let plain = large(1, 7);
    let queued = v.transfer_enqueue(skip(0, "export.bin", &plain)).unwrap();
    let published = v
        .transfer_run(
            queued,
            &Fixed(plain.clone()),
            &Log::default(),
            &CancelToken::new(),
        )
        .unwrap();
    let output = tempfile::tempdir().unwrap();
    let path = output.path().join("export.bin");
    let events = gate.arm(&[CallKind::GetBlob]);
    thread::scope(|s| {
        let worker =
            s.spawn(|| v.export_file_parallel(published.node_id, path.to_str().unwrap().into()));
        let first = events.recv_timeout(TEN).unwrap().1;
        let second = events.recv_timeout(TEN).unwrap().1;
        gate.disarm();
        second.send(()).unwrap();
        first.send(()).unwrap();
        worker.join().unwrap().unwrap();
    });
    assert_eq!(std::fs::read(path).unwrap(), plain);
}

#[test]
fn policy_block_fails_the_call_before_any_dispatch_and_leaves_the_queue_intact() {
    let (f, v) = Fixture::configured();
    let sources = Map::default();
    let queued = v.transfer_enqueue(skip(0, "p.txt", b"policy")).unwrap();
    sources.insert(queued, b"policy".to_vec());
    v.set_transfer_policy(TransferPolicy {
        paused: true,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(run(&v, 5, &sources), Err(SsyncError::PolicyBlocked));
    assert_eq!(
        v.transfer_run(
            queued,
            &Fixed(b"policy".to_vec()),
            &Log::default(),
            &CancelToken::new()
        ),
        Err(SsyncError::PolicyBlocked)
    );
    assert_eq!(f.remote.call_count(CallKind::PutBlob), 0);
    assert_eq!(f.remote.call_count(CallKind::BatchPut), 0);
    let j = job(&v, queued);
    assert_eq!((j.state, j.bytes_done), (TransferState::Queued, 0));
    v.set_transfer_policy(TransferPolicy::default()).unwrap();
    assert_eq!(run(&v, 5, &sources).unwrap(), 1);
    assert_eq!(
        v.read_file(job(&v, queued).node_id, 0, 6).unwrap(),
        b"policy"
    );
}

#[test]
fn busy_put_retries_the_same_ciphertext_after_the_peers_delay() {
    let f = Fixture::new();
    let busy = Arc::new(Mutex::new(BusyOnce::default()));
    let v = configured(&f, Plain(f.remote.clone(), Some(busy.clone())));
    let id = v.transfer_enqueue(skip(0, "busy.bin", b"retry")).unwrap();
    let sources = Map::default();
    sources.insert(id, b"retry".to_vec());
    assert_eq!(run(&v, 1, &sources).unwrap(), 1);
    assert!(busy.lock().unwrap().retried);
    assert_eq!(job(&v, id).state, TransferState::Done);
    assert_eq!(f.remote.call_count(CallKind::PutBlob), 1);
}

#[test]
fn plain_v1_server_gets_individual_puts_for_small_files() {
    let f = Fixture::new();
    let v = configured(&f, Plain(f.remote.clone(), None));
    let sources = Map::default();
    let queued = v.transfer_enqueue(skip(0, "s.txt", b"plain")).unwrap();
    sources.insert(queued, b"plain".to_vec());
    assert_eq!(run(&v, 5, &sources).unwrap(), 1);
    assert_eq!(f.remote.call_count(CallKind::BatchPut), 0);
    assert_eq!(f.remote.call_count(CallKind::PutBlob), 1);
    assert_eq!(
        v.read_file(job(&v, queued).node_id, 0, 5).unwrap(),
        b"plain"
    );
}

#[test]
fn a_missing_or_failing_source_fails_only_its_job_and_resume_retries_it() {
    let (f, v) = Fixture::configured();
    let sources = Map::default();
    let a = v.transfer_enqueue(skip(0, "a.txt", b"aaa")).unwrap();
    let b = v.transfer_enqueue(skip(0, "b.txt", b"bbb")).unwrap();
    let c = v.transfer_enqueue(skip(0, "c.txt", b"ccc")).unwrap();
    sources.insert(a, b"aaa".to_vec());
    sources.insert(c, b"ccc".to_vec());
    assert_eq!(run(&v, 10, &sources).unwrap(), 2);
    assert_eq!(job(&v, a).state, TransferState::Done);
    assert_eq!(job(&v, c).state, TransferState::Done);
    let j = job(&v, b);
    assert_eq!(j.state, TransferState::Failed);
    assert!(j.error.as_deref().unwrap().contains("not found"), "{j:?}");
    assert_eq!((j.bytes_done, j.node_id.len()), (0, 32));
    // Wrong length: still only this job, and nothing was sent for it.
    v.transfer_resume(b).unwrap();
    assert_eq!(job(&v, b).state, TransferState::Queued);
    sources.insert(b, b"bb".to_vec());
    assert_eq!(run(&v, 10, &sources).unwrap(), 0);
    let j = job(&v, b);
    assert_eq!(j.state, TransferState::Failed);
    assert!(
        j.error.as_deref().unwrap().contains("length changed"),
        "{j:?}"
    );
    assert_eq!(
        f.remote.call_count(CallKind::PutBlob) + f.remote.call_count(CallKind::BatchPut),
        1
    );
    // The right source finishes it, and only it.
    sources.insert(b, b"bbb".to_vec());
    v.transfer_resume(b).unwrap();
    assert_eq!(run(&v, 10, &sources).unwrap(), 1);
    assert_eq!(v.read_file(job(&v, b).node_id, 0, 3).unwrap(), b"bbb");
}

#[test]
fn conflict_policies_apply_when_the_queue_publishes() {
    let (_f, v) = Fixture::configured();
    let sources = Map::default();
    let enqueue = |name: &str, bytes: &[u8], policy: ConflictPolicy| {
        let id = v
            .transfer_enqueue(req(0, name, bytes, None, policy))
            .unwrap();
        sources.insert(id, bytes.to_vec());
        id
    };
    let first = enqueue("same.txt", b"one", ConflictPolicy::Skip);
    // KeepBoth is a distinct queued request even with the same name/size/mtime.
    let same_window = enqueue("same.txt", b"two", ConflictPolicy::KeepBoth);
    assert_eq!(run(&v, 10, &sources).unwrap(), 2);
    let node1 = v.get_node(job(&v, first).node_id).unwrap();
    let node2 = v.get_node(job(&v, same_window).node_id).unwrap();
    assert_eq!(node1.name, "same.txt");
    assert_eq!(node2.name, "same (2).txt");
    // Skip: done, pointing at the existing node without changing its content.
    let skip = enqueue("same.txt", b"two", ConflictPolicy::Skip);
    assert_eq!(run(&v, 10, &sources).unwrap(), 1);
    assert_eq!(job(&v, skip).node_id, node1.id);
    assert_eq!(v.read_file(node1.id.clone(), 0, 3).unwrap(), b"one");
    // Keep both: a suffixed sibling.
    let both = enqueue("same.txt", b"two", ConflictPolicy::KeepBoth);
    assert_eq!(run(&v, 10, &sources).unwrap(), 1);
    let node2 = v.get_node(job(&v, both).node_id).unwrap();
    assert_eq!(node2.name, "same (3).txt");
    assert_eq!(v.read_file(node2.id.clone(), 0, 3).unwrap(), b"two");
    // Overwrite: the first node now carries the new content.
    let over = enqueue("same.txt", b"two", ConflictPolicy::Overwrite);
    assert_eq!(run(&v, 10, &sources).unwrap(), 1);
    assert_eq!(job(&v, over).node_id, node1.id);
    assert_eq!(v.read_file(node1.id, 0, 3).unwrap(), b"two");
    assert_eq!(v.read_file(node2.id, 0, 3).unwrap(), b"two");
    // A folder holding the name fails that job only at publication.
    v.create_folder(ROOT_ID.into(), "dir".into()).unwrap();
    let collide = enqueue("dir", b"x", ConflictPolicy::Skip);
    let ok = enqueue("fine.txt", b"f", ConflictPolicy::Skip);
    assert_eq!(run(&v, 10, &sources).unwrap(), 1);
    let j = job(&v, collide);
    assert_eq!(j.state, TransferState::Failed);
    assert!(j.error.as_deref().unwrap().contains("collide"), "{j:?}");
    assert_eq!(job(&v, ok).state, TransferState::Done);
    assert_eq!(v.read_file(job(&v, ok).node_id, 0, 1).unwrap(), b"f");
}

#[test]
fn batch_upload_busy_defers_to_owner_without_inline_retry_and_preserves_network_retry() {
    #[derive(Clone)]
    struct BatchAdmitRemote {
        inner: MemoryRemote,
        batch_calls: Arc<std::sync::atomic::AtomicUsize>,
        mode: Arc<std::sync::atomic::AtomicU8>, // 0 = upload_busy, 1 = transient network once
    }
    impl Remote for BatchAdmitRemote {
        fn stats(&self) -> RemoteResult<ServerStats> {
            self.inner.stats()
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
            self.inner.read_log(after, limit, max)
        }
        fn log_head(&self) -> RemoteResult<u64> {
            self.inner.log_head()
        }
        fn wait_log(&self, after: u64, timeout_s: u32) -> RemoteResult<u64> {
            self.inner.wait_log(after, timeout_s)
        }
        fn put_blob(&self, id: &BlobId, b: &[u8]) -> RemoteResult<PutOutcome> {
            self.inner.put_blob(id, b)
        }
        fn put_blobs_batch(&self, blobs: &[(BlobId, &[u8])]) -> RemoteResult<BatchPutResult> {
            let n = self
                .batch_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.mode.load(std::sync::atomic::Ordering::SeqCst) {
                0 => Err(ssync_net::RemoteError::RateLimited {
                    code: "upload_busy".into(),
                    retry_after: Some(Duration::from_secs(1)),
                }),
                1 if n == 0 => Err(ssync_net::RemoteError::Network("transient reset".into())),
                _ => self.inner.put_blobs_batch(blobs),
            }
        }
        fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
            self.inner.get_blob(id)
        }
        fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
            self.inner.has_blob(id)
        }
        fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
            self.inner.missing_blobs(ids)
        }
    }

    let f = Fixture::new();
    let batch_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let remote = BatchAdmitRemote {
        inner: f.remote.clone(),
        batch_calls: batch_calls.clone(),
        mode: mode.clone(),
    };
    let v2 = configured(&f, remote);

    let sources = Map::default();
    let id = v2
        .transfer_enqueue(req(
            0,
            "small.txt",
            b"hello batch",
            None,
            ConflictPolicy::Skip,
        ))
        .unwrap();
    sources.insert(id, b"hello batch".to_vec());

    // 1. 429 upload_busy on batch POST: single attempt, typed deferral, durable row stays Queued.
    let err = run(&v2, 10, &sources).unwrap_err();
    assert_eq!(
        err,
        SsyncError::UploadBusy {
            retry_after: Some(Duration::from_secs(1))
        }
    );
    assert_eq!(
        batch_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "batch upload_busy must not retry inline"
    );
    assert_eq!(job(&v2, id).state, TransferState::Queued);

    // 2. Owner-layer retry after slots clear: transient network error still retries inline.
    batch_calls.store(0, std::sync::atomic::Ordering::SeqCst);
    mode.store(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(run(&v2, 10, &sources).unwrap(), 1);
    assert_eq!(
        batch_calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "transient network error must still retry inline"
    );
    assert_eq!(job(&v2, id).state, TransferState::Done);
}
