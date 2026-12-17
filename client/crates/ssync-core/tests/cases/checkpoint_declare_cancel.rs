//! `gc_declare_cancellable`: the fresh/resume declaration under a sticky
//! cancel, on the same deterministic latch transport as the cancellable
//! retry. Every wait is a bounded latch handshake; no sleep decides an
//! outcome.
use super::*;
use ssync_core::GcReport;

struct Fresh {
    f: Fixture,
    lost: LostGcReply,
    latch: Latch,
    w: Vault,
}
/// A synced vault with GC support and no pending declaration.
fn fresh() -> Fresh {
    let f = Fixture::new();
    f.remote.set_storage_features(storage(true, true));
    let lost = LostGcReply::new(f.remote.clone());
    let latch = Latch::new(lost.clone());
    let w = open_store(&f, &latch, "writer");
    f.append(vec![file(1, 0, "a.bin", f.info(b"kept", None))]);
    w.sync_now().unwrap();
    assert_eq!(w.gc_declare_pending().unwrap(), None);
    Fresh { f, lost, latch, w }
}

fn spawn_declare(w: &Vault, cancel: &Arc<CancelToken>) -> mpsc::Receiver<Outcome> {
    let (w, cancel) = (w.clone(), cancel.clone());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(w.gc_declare_cancellable(&cancel));
    });
    rx
}

/// What the call left on disk and on the wire at the latched exchange.
struct Cancelled {
    at_reach: std::collections::BTreeMap<String, Vec<u8>>,
}

/// Run a declaration up to a latched exchange, cancel it there and prove:
/// bounded `Cancelled`, no exchange after the cancel, no journal change after
/// `cancel` returned, and the GC lock released.
fn cancel_declare_at(s: &Fresh, op: Op, mode: Mode) -> Cancelled {
    let reached = s.latch.arm(op, mode);
    let cancel = Arc::new(CancelToken::new());
    let result = spawn_declare(&s.w, &cancel);
    reached.recv_timeout(BOUND).expect("latch reached");
    let at_reach = journals(&s.f);
    cancel.cancel();
    let at_cancel = journals(&s.f);
    let calls_at_cancel = calls(&s.f);
    let result = result.recv_timeout(BOUND).expect("bounded cancel");
    assert_eq!(result, Err(SsyncError::Cancelled), "{op:?}/{mode:?}");
    assert_eq!(s.latch.after_cancel(), 0, "no send after cancel ({op:?})");
    assert_eq!(
        calls(&s.f),
        calls_at_cancel,
        "server untouched after cancel"
    );
    assert_eq!(journals(&s.f), at_cancel, "no post-cancel journal change");
    assert_eq!(at_reach, at_cancel, "the stalled exchange wrote nothing");
    Cancelled { at_reach }
}

fn report(s: &Fresh) -> GcReport {
    match s.w.gc_declare_cancellable(&CancelToken::new()).unwrap() {
        GcInspection::Done(report) => report,
        other => panic!("declaration completes: {other:?}"),
    }
}

#[test]
fn declare_cancel_before_send_touches_nothing() {
    let s = fresh();
    let before = calls(&s.f);
    let cancel = CancelToken::new();
    cancel.cancel();
    assert_eq!(
        s.w.gc_declare_cancellable(&cancel),
        Err(SsyncError::Cancelled)
    );
    assert_eq!(calls(&s.f), before, "not even capability discovery");
    assert!(journals(&s.f).is_empty(), "no journal created");
    assert_eq!(s.latch.shared.disposables.load(Ordering::SeqCst), 0);
    assert_eq!(s.w.gc_declare_pending().unwrap(), None);
    // Cancelled before the capability probe and the head read: nothing is
    // frozen, nothing is created, and a later declaration starts cleanly.
    for op in [Op::Features, Op::ReadLog] {
        let done = cancel_declare_at(&s, op, Mode::Stall);
        assert!(done.at_reach.is_empty(), "nothing frozen before {op:?}");
        assert_eq!(s.w.gc_declare_pending().unwrap(), None);
        assert!(s.lost.creates().is_empty(), "no mutating send ({op:?})");
    }
    let report = report(&s);
    assert_eq!(s.lost.creates(), vec![report.request_id.clone()]);
    assert_eq!(s.w.gc_declare_pending().unwrap(), None, "settled");
}

#[test]
fn declare_accepted_but_withheld_create_replays_exact_identity() {
    let s = fresh();
    // The server admits the create; the acknowledgement never arrives.
    let done = cancel_declare_at(&s, Op::Create, Mode::CommitThenStall);
    // The identity was durable before the first mutating send: the journal
    // existed at the stalled create, and it names the request id on the wire.
    assert!(
        !done.at_reach.is_empty(),
        "frozen before the create was sent"
    );
    let pending =
        s.w.gc_declare_pending()
            .unwrap()
            .expect("identity retained");
    assert_eq!(s.lost.creates(), vec![pending.request_id.clone()]);
    assert_eq!(
        s.f.remote.call_count(CallKind::GcCreate),
        1,
        "server admitted the create"
    );
    // A stalled (never delivered) resend keeps the same identity too.
    cancel_declare_at(&s, Op::Create, Mode::Stall);
    assert_eq!(s.w.gc_declare_pending().unwrap(), Some(pending.clone()));
    // The next call resumes, never replaces: same request id, manifest, head.
    let report = report(&s);
    assert_eq!(report.request_id, pending.request_id);
    assert_eq!(report.manifest, pending.manifest);
    assert_eq!(report.head, pending.head);
    assert!(
        s.lost.creates().iter().all(|r| *r == pending.request_id),
        "every create replayed the frozen request id"
    );
    assert_eq!(s.w.gc_declare_pending().unwrap(), None);
}

#[test]
fn declare_marks_and_seal_withheld_replay_and_legacy_resumes() {
    let s = fresh();
    let done = cancel_declare_at(&s, Op::Marks, Mode::CommitThenStall);
    assert!(!done.at_reach.is_empty());
    let pending = s.w.gc_declare_pending().unwrap().unwrap();
    cancel_declare_at(&s, Op::Seal, Mode::CommitThenStall);
    assert_eq!(s.w.gc_declare_pending().unwrap(), Some(pending.clone()));
    cancel_declare_at(&s, Op::Candidates, Mode::Stall);
    assert_eq!(s.w.gc_declare_pending().unwrap(), Some(pending.clone()));
    let seals = s.lost.seals();
    assert_eq!(seals.len(), 1, "seal sent once, never after cancel");
    // The unchanged legacy entry point resumes the same declaration.
    let GcInspection::Done(report) = s.w.gc_declare().unwrap() else {
        panic!("legacy resume completes")
    };
    assert_eq!(report.request_id, pending.request_id);
    assert_eq!(report.manifest, pending.manifest);
    assert!(s.lost.creates().iter().all(|r| *r == pending.request_id));
    assert!(s.lost.seals().iter().all(|seal| *seal == seals[0]));
    assert_eq!(s.w.gc_declare_pending().unwrap(), None);
}

#[test]
fn declare_stale_pending_fails_closed_without_replacement() {
    let s = fresh();
    cancel_declare_at(&s, Op::Create, Mode::Stall);
    let pending = s.w.gc_declare_pending().unwrap().unwrap();
    // The catalog moves past the frozen head: refuse, never mint a new id.
    s.w.create_folder(ROOT_ID.into(), "Later".into()).unwrap();
    let before = calls(&s.f);
    let disk = journals(&s.f);
    assert!(matches!(
        s.w.gc_declare_cancellable(&CancelToken::new()),
        Err(SsyncError::Conflict(_))
    ));
    assert_eq!(calls(&s.f), before, "no capability probe or create");
    assert_eq!(journals(&s.f), disk, "pending journal untouched");
    let shown = s.w.gc_declare_pending().unwrap().unwrap();
    assert_eq!(
        (shown.request_id, shown.manifest),
        (pending.request_id.clone(), pending.manifest),
        "no accidental replacement"
    );
    assert!(s.lost.creates().iter().all(|r| *r == pending.request_id));
}

#[test]
fn declare_queued_behind_gc_lock_cancels_without_acquiring_it() {
    let s = fresh();
    let reached = s.latch.arm(Op::Features, Mode::Stall);
    let a_cancel = Arc::new(CancelToken::new());
    let a = spawn_declare(&s.w, &a_cancel);
    reached.recv_timeout(BOUND).unwrap();
    let before = calls(&s.f);
    let b_cancel = Arc::new(CancelToken::new());
    let b = spawn_declare(&s.w, &b_cancel);
    assert!(matches!(
        b.recv_timeout(Duration::from_millis(200)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    b_cancel.cancel();
    assert_eq!(b.recv_timeout(BOUND).unwrap(), Err(SsyncError::Cancelled));
    assert_eq!(calls(&s.f), before, "B never sent");
    assert!(journals(&s.f).is_empty(), "B froze nothing");
    a_cancel.cancel();
    assert_eq!(a.recv_timeout(BOUND).unwrap(), Err(SsyncError::Cancelled));
    assert_eq!(s.latch.after_cancel(), 0);
    assert_eq!(s.w.gc_declare_pending().unwrap(), None);
    report(&s);
}

#[test]
fn declare_lock_interrupts_and_releases_keys_bounded() {
    let s = fresh();
    let reached = s.latch.arm(Op::Create, Mode::Stall);
    let cancel = Arc::new(CancelToken::new());
    let result = spawn_declare(&s.w, &cancel);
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
    // A locked vault refuses before any call; the key is gone.
    let before = calls(&s.f);
    assert_eq!(
        s.w.gc_declare_cancellable(&CancelToken::new()),
        Err(SsyncError::Locked)
    );
    assert_eq!(calls(&s.f), before);
    s.w.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    let pending = s.w.gc_declare_pending().unwrap().expect("frozen identity");
    let report = report(&s);
    assert_eq!(report.request_id, pending.request_id);
    assert!(s.lost.creates().iter().all(|r| *r == pending.request_id));
}
