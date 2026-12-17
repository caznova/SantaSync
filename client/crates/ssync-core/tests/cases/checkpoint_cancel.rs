//! `gc_declare_retry_if_current_cancellable`: deterministic latch transports.
//!
//! The vault's injected remote is wrapped in [`Latch`]: its `disposable`
//! binding carries the call's `TransportInterrupt`, exactly like the HTTP
//! pool, and every GC exchange on it refuses once interrupted (counted as a
//! post-cancel send attempt). An armed latch stalls one exchange — before the
//! server sees it (stalled IO), or after the server committed it (an
//! ambiguous, unacknowledged completion) — until the interrupt fires. No
//! sleeps decide an outcome; the only waits are bounded latch handshakes.
use super::*;
use ssync_core::CancelToken;

#[path = "checkpoint_declare_cancel.rs"]
mod declare;
use ssync_net::TransportInterrupt;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    Features,
    ReadLog,
    Create,
    Status,
    Marks,
    Seal,
    Candidates,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// The request never reaches the server: a stalled connect/send/header.
    Stall,
    /// The server commits; the acknowledgement is withheld (stalled body).
    CommitThenStall,
}

#[derive(Default)]
struct LatchShared {
    armed: Mutex<Option<(Op, Mode, mpsc::Sender<()>)>>,
    after_cancel: AtomicUsize,
    disposables: AtomicUsize,
}

#[derive(Clone)]
struct Latch {
    inner: LostGcReply,
    stop: Option<Arc<TransportInterrupt>>,
    shared: Arc<LatchShared>,
}
impl Latch {
    fn new(inner: LostGcReply) -> Self {
        Self {
            inner,
            stop: None,
            shared: Default::default(),
        }
    }
    fn arm(&self, op: Op, mode: Mode) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        *self.shared.armed.lock().unwrap() = Some((op, mode, tx));
        rx
    }
    fn after_cancel(&self) -> usize {
        self.shared.after_cancel.load(Ordering::SeqCst)
    }
    fn gate<T>(
        &self,
        op: Op,
        send: impl FnOnce() -> ssync_net::RemoteResult<T>,
    ) -> ssync_net::RemoteResult<T> {
        if let Some(stop) = &self.stop
            && stop.is_interrupted()
        {
            self.shared.after_cancel.fetch_add(1, Ordering::SeqCst);
            return Err(RemoteError::Network("transport retired".into()));
        }
        let armed = {
            let mut armed = self.shared.armed.lock().unwrap();
            match armed.take() {
                Some((at, mode, tx)) if at == op => Some((mode, tx)),
                other => {
                    *armed = other;
                    None
                }
            }
        };
        let Some((mode, reached)) = armed else {
            return send();
        };
        let stop = self
            .stop
            .clone()
            .expect("a cancellable call runs on a disposable transport");
        if mode == Mode::CommitThenStall {
            // The server applied the request; only the reply is lost.
            let _ = send();
        }
        reached.send(()).unwrap();
        // The socket stays open until the interrupt shuts it down.
        let end = Instant::now() + BOUND;
        while !stop.is_interrupted() {
            assert!(Instant::now() < end, "latch never interrupted");
            std::thread::yield_now();
        }
        Err(RemoteError::Network("connection shut down".into()))
    }
}
impl Remote for Latch {
    fn disposable(&self, stop: Arc<TransportInterrupt>) -> Option<Arc<dyn Remote>> {
        self.shared.disposables.fetch_add(1, Ordering::SeqCst);
        let mut bound = self.clone();
        bound.stop = Some(stop);
        Some(Arc::new(bound))
    }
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
        self.gate(Op::ReadLog, || self.inner.read_log(after, limit, max_bytes))
    }
    fn log_head(&self) -> ssync_net::RemoteResult<u64> {
        self.inner.log_head()
    }
    fn wait_log(&self, after: u64, timeout_s: u32) -> ssync_net::RemoteResult<u64> {
        self.inner.wait_log(after, timeout_s)
    }
    fn storage_features(&self) -> ssync_net::RemoteResult<StorageFeatures> {
        self.gate(Op::Features, || self.inner.storage_features())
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
        self.gate(Op::Create, || {
            self.inner
                .gc_create_plan(request_id, head, vault_etag, coverage)
        })
    }
    fn gc_put_marks(&self, plan: &str, page: u64, ids: &[BlobId]) -> ssync_net::RemoteResult<()> {
        self.gate(Op::Marks, || self.inner.gc_put_marks(plan, page, ids))
    }
    fn gc_seal_plan(
        &self,
        plan: &str,
        pages: u64,
        ids: u64,
        digest_hex: &str,
    ) -> ssync_net::RemoteResult<GcStatus> {
        self.gate(Op::Seal, || {
            self.inner.gc_seal_plan(plan, pages, ids, digest_hex)
        })
    }
    fn gc_plan_status(&self, plan: &str) -> ssync_net::RemoteResult<GcStatus> {
        self.gate(Op::Status, || self.inner.gc_plan_status(plan))
    }
    fn gc_candidates(
        &self,
        plan: &str,
        after: Option<&str>,
        limit: u32,
    ) -> ssync_net::RemoteResult<GcCandidatesPage> {
        self.gate(Op::Candidates, || {
            self.inner.gc_candidates(plan, after, limit)
        })
    }
}

struct Setup {
    f: Fixture,
    lost: LostGcReply,
    latch: Latch,
    w: Vault,
    pending: GcPendingSnapshot,
}
/// A frozen declaration whose create was admitted server-side but never
/// acknowledged, so the next retry walks every phase: create (replay),
/// status, marks, seal, candidates.
fn setup() -> Setup {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let latch = Latch::new(lost.clone());
    let w = open_store(&f, &latch, "writer");
    f.append(vec![file(1, 0, "a.bin", f.info(b"kept", None))]);
    w.sync_now().unwrap();
    let pending = freeze(&w, &lost);
    Setup {
        f,
        lost,
        latch,
        w,
        pending,
    }
}

type Outcome = ssync_core::Result<GcInspection>;
fn spawn_retry(
    w: &Vault,
    expected: &GcPendingSnapshot,
    cancel: &Arc<CancelToken>,
) -> mpsc::Receiver<Outcome> {
    let (w, expected, cancel) = (w.clone(), expected.clone(), cancel.clone());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(w.gc_declare_retry_if_current_cancellable(expected, &cancel));
    });
    rx
}

/// Cancel at a latched exchange, then prove: bounded return, `Cancelled`, no
/// exchange after the cancel, no journal change after `cancel` returned, and
/// the exact pending identity retained for replay.
fn cancel_at(s: &Setup, op: Op, mode: Mode) {
    let reached = s.latch.arm(op, mode);
    let cancel = Arc::new(CancelToken::new());
    let result = spawn_retry(&s.w, &s.pending, &cancel);
    reached.recv_timeout(BOUND).expect("latch reached");
    cancel.cancel();
    // Fenced writes cannot start or still be running once `cancel` returned.
    let at_cancel = journals(&s.f);
    let calls_at_cancel = calls(&s.f);
    let started = Instant::now();
    let result = result.recv_timeout(BOUND).expect("bounded cancel");
    assert!(started.elapsed() < BOUND);
    assert_eq!(result, Err(SsyncError::Cancelled), "{op:?}/{mode:?}");
    assert_eq!(s.latch.after_cancel(), 0, "no send after cancel ({op:?})");
    assert_eq!(
        calls(&s.f),
        calls_at_cancel,
        "server untouched after cancel"
    );
    assert_eq!(journals(&s.f), at_cancel, "no post-cancel journal change");
    assert_eq!(
        s.w.gc_declare_pending().unwrap(),
        Some(s.pending.clone()),
        "exact replay identity retained ({op:?}/{mode:?})"
    );
    // The GC lock was released: the next call is not blocked.
}

/// The exact retry completes with the frozen identity and settles.
fn completes(s: &Setup) {
    let GcInspection::Done(report) =
        s.w.gc_declare_retry_if_current_cancellable(s.pending.clone(), &CancelToken::new())
            .unwrap()
    else {
        panic!("exact retry completes")
    };
    assert_eq!(report.request_id, s.pending.request_id);
    assert_eq!(report.manifest, s.pending.manifest);
    assert_eq!(report.head, s.pending.head);
    assert!(
        s.lost.creates().iter().all(|r| *r == s.pending.request_id),
        "every create replayed the frozen request id"
    );
    assert_eq!(s.w.gc_declare_pending().unwrap(), None);
}

#[test]
fn cancel_before_send_touches_nothing() {
    let s = setup();
    let before = calls(&s.f);
    let disk = journals(&s.f);
    let cancel = CancelToken::new();
    cancel.cancel();
    assert_eq!(
        s.w.gc_declare_retry_if_current_cancellable(s.pending.clone(), &cancel),
        Err(SsyncError::Cancelled)
    );
    assert_eq!(calls(&s.f), before, "not even capability discovery");
    assert_eq!(journals(&s.f), disk);
    assert_eq!(s.latch.shared.disposables.load(Ordering::SeqCst), 0);
    assert_eq!(s.w.gc_declare_pending().unwrap(), Some(s.pending.clone()));
    completes(&s);
}

#[test]
fn stale_snapshot_rejects_before_any_call_or_write() {
    let s = setup();
    let cancel = CancelToken::new();
    for field in 0..5 {
        let mut wrong = s.pending.clone();
        match field {
            0 => wrong.scope.push('x'),
            1 => wrong.generation.push('x'),
            2 => wrong.manifest.push('x'),
            3 => wrong.request_id.push('x'),
            _ => wrong.head += 1,
        }
        let before = calls(&s.f);
        let disk = journals(&s.f);
        assert!(matches!(
            s.w.gc_declare_retry_if_current_cancellable(wrong, &cancel),
            Err(SsyncError::Conflict(_))
        ));
        assert_eq!(calls(&s.f), before);
        assert_eq!(journals(&s.f), disk);
    }
    // A moved head invalidates the otherwise exact snapshot.
    s.w.create_folder(ROOT_ID.into(), "Later".into()).unwrap();
    let before = calls(&s.f);
    let disk = journals(&s.f);
    assert!(matches!(
        s.w.gc_declare_retry_if_current_cancellable(s.pending.clone(), &cancel),
        Err(SsyncError::Conflict(_))
    ));
    assert_eq!(calls(&s.f), before);
    assert_eq!(journals(&s.f), disk);
    assert_eq!(s.latch.shared.disposables.load(Ordering::SeqCst), 0);
    assert!(!cancel.is_cancelled());
}

#[test]
fn stalled_io_in_every_phase_cancels_without_post_cancel_effects() {
    let s = setup();
    for op in [
        Op::Features,
        Op::Create,
        Op::Status,
        Op::Marks,
        Op::Seal,
        Op::Candidates,
    ] {
        cancel_at(&s, op, Mode::Stall);
    }
    completes(&s);
}

#[test]
fn ambiguous_create_and_seal_ack_keep_exact_replay_identity() {
    let s = setup();
    // The server admitted the create replay, the reply never came: the plan
    // is not recorded after cancellation, the request id replays next time.
    cancel_at(&s, Op::Create, Mode::CommitThenStall);
    // Marks applied server-side, reply withheld.
    cancel_at(&s, Op::Marks, Mode::CommitThenStall);
    // The seal committed server-side, the acknowledgement is lost: the
    // journal is not marked sealed after cancel; the retry converges on the
    // server's sealed plan with the same identity.
    cancel_at(&s, Op::Seal, Mode::CommitThenStall);
    let seals = s.lost.seals();
    assert_eq!(seals.len(), 1, "seal sent once, never after cancel");
    completes(&s);
    assert!(
        s.lost.seals().iter().all(|seal| *seal == seals[0]),
        "only the frozen seal"
    );
}

#[test]
fn queued_behind_gc_lock_cancels_without_acquiring_it() {
    let s = setup();
    // A holds the GC lock, stalled in capability discovery.
    let reached = s.latch.arm(Op::Features, Mode::Stall);
    let a_cancel = Arc::new(CancelToken::new());
    let a = spawn_retry(&s.w, &s.pending, &a_cancel);
    reached.recv_timeout(BOUND).unwrap();
    let before = calls(&s.f);
    let disk = journals(&s.f);
    // B queues behind A's lock and does not complete on its own.
    let b_cancel = Arc::new(CancelToken::new());
    let b = spawn_retry(&s.w, &s.pending, &b_cancel);
    assert!(matches!(
        b.recv_timeout(Duration::from_millis(200)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    b_cancel.cancel();
    assert_eq!(b.recv_timeout(BOUND).unwrap(), Err(SsyncError::Cancelled));
    // B never acquired the lock nor built a transport: A is still stalled.
    assert_eq!(calls(&s.f), before);
    assert_eq!(journals(&s.f), disk);
    assert!(!a_cancel.is_cancelled());
    a_cancel.cancel();
    assert_eq!(a.recv_timeout(BOUND).unwrap(), Err(SsyncError::Cancelled));
    assert_eq!(s.latch.after_cancel(), 0);
    completes(&s);
}

#[test]
fn lock_interrupts_a_stalled_retry_and_releases_keys_bounded() {
    let s = setup();
    let reached = s.latch.arm(Op::Marks, Mode::Stall);
    let cancel = Arc::new(CancelToken::new());
    let result = spawn_retry(&s.w, &s.pending, &cancel);
    reached.recv_timeout(BOUND).unwrap();
    let started = Instant::now();
    s.w.lock().unwrap();
    assert!(started.elapsed() < BOUND, "lock is bounded");
    let disk = journals(&s.f);
    let result = result.recv_timeout(BOUND).expect("call returns after lock");
    assert!(
        matches!(result, Err(SsyncError::Cancelled | SsyncError::Locked)),
        "{result:?}"
    );
    assert_eq!(s.latch.after_cancel(), 0);
    assert_eq!(journals(&s.f), disk);
    s.w.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    assert_eq!(s.w.gc_declare_pending().unwrap(), Some(s.pending.clone()));
    completes(&s);
}

#[test]
fn legacy_api_unchanged_alongside_cancellable() {
    let s = setup();
    let GcInspection::Done(report) = s.w.gc_declare_retry_if_current(s.pending.clone()).unwrap()
    else {
        panic!("legacy exact retry completes")
    };
    assert_eq!(report.request_id, s.pending.request_id);
    // No disposable transport is built by the legacy path.
    assert_eq!(s.latch.shared.disposables.load(Ordering::SeqCst), 0);
}
