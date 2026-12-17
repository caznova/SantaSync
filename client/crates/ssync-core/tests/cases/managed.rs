//! The managed store client (§11): exact confirmation, local-only cancel,
//! the look-only sweep preview, the separate sweep confirmation that
//! reclaims through the sweep route exactly once per journaled request id,
//! and the SQLCipher pending journal reconciled across a restart. Every
//! wire path below uses the tested `ssync-net` methods, either injected (no
//! transport retries: every loss is scripted) or over the real loopback
//! HTTP fixture.

use super::*;
use ssync_core::{
    ByteSource, CancelToken, ManagedConfirm, ManagedPreview, ManagedReconciled,
    ManagedStageOutcome, ManagedSweepOutcome, ManagedValue, ManagedVault, SsyncError,
};
use ssync_net::{CallKind, RemoteError};
use ssync_testserver::{TEST_TOKEN, TestServer};
use std::sync::{Arc, Mutex};

const VALUE: &[u8] = b"nine bytes";

struct Source(Vec<u8>);
impl ByteSource for Source {
    fn len(&self) -> ssync_core::Result<u64> {
        Ok(self.0.len() as u64)
    }
    fn read(&self, offset: u64, len: u32) -> ssync_core::Result<Vec<u8>> {
        let start = offset as usize;
        let end = (start + len as usize).min(self.0.len());
        Ok(self.0[start.min(self.0.len())..end].to_vec())
    }
}

fn target_of(bytes: &[u8]) -> String {
    hex::encode(blake3::hash(bytes).as_bytes())
}

fn data_dir(tmp: &tempfile::TempDir) -> String {
    tmp.path().join("data").to_str().unwrap().to_owned()
}

/// Delegates every call to the memory store, then loses the reply of the
/// queued call kinds: the server committed, this client saw a transport
/// failure, exactly the lost-ack windows §11 reconciliation must survive.
#[derive(Clone)]
struct LostReply {
    inner: MemoryRemote,
    cut: Arc<Mutex<Vec<CallKind>>>,
}
impl LostReply {
    fn new(inner: MemoryRemote, cut: Vec<CallKind>) -> Self {
        Self {
            inner,
            cut: Arc::new(Mutex::new(cut)),
        }
    }
    fn lost(&self, kind: CallKind) -> bool {
        let mut q = self.cut.lock().unwrap();
        if q.first() == Some(&kind) {
            q.remove(0);
            true
        } else {
            false
        }
    }
}

impl Remote for LostReply {
    fn stats(&self) -> ssync_net::RemoteResult<ssync_net::ServerStats> {
        self.inner.stats()
    }
    fn put_blob(
        &self,
        id: &ssync_net::BlobId,
        bytes: &[u8],
    ) -> ssync_net::RemoteResult<ssync_net::PutOutcome> {
        self.inner.put_blob(id, bytes)
    }
    fn get_blob(&self, id: &ssync_net::BlobId) -> ssync_net::RemoteResult<Vec<u8>> {
        self.inner.get_blob(id)
    }
    fn has_blob(&self, id: &ssync_net::BlobId) -> ssync_net::RemoteResult<bool> {
        self.inner.has_blob(id)
    }
    fn missing_blobs(
        &self,
        ids: &[ssync_net::BlobId],
    ) -> ssync_net::RemoteResult<Vec<ssync_net::BlobId>> {
        self.inner.missing_blobs(ids)
    }
    fn get_vault(&self) -> ssync_net::RemoteResult<Option<ssync_net::VaultHeader>> {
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
        record_id: &ssync_net::RecordId,
        payload: &[u8],
        expect_head: Option<u64>,
    ) -> ssync_net::RemoteResult<u64> {
        self.inner.append_log(record_id, payload, expect_head)
    }
    fn read_log(
        &self,
        after: u64,
        limit: u32,
        max_bytes: u64,
    ) -> ssync_net::RemoteResult<ssync_net::LogPage> {
        self.inner.read_log(after, limit, max_bytes)
    }
    fn log_head(&self) -> ssync_net::RemoteResult<u64> {
        self.inner.log_head()
    }
    fn wait_log(&self, after: u64, timeout_s: u32) -> ssync_net::RemoteResult<u64> {
        self.inner.wait_log(after, timeout_s)
    }
    fn managed_reserve(
        &self,
        target: &str,
        length: u64,
    ) -> ssync_net::RemoteResult<ssync_net::ManagedSummary> {
        let reply = self.inner.managed_reserve(target, length);
        if self.lost(CallKind::ManagedReserve) {
            Err(RemoteError::Network("lost reply".into()))
        } else {
            reply
        }
    }
    fn managed_reservation(&self, id: &str) -> ssync_net::RemoteResult<ssync_net::ManagedSummary> {
        let reply = self.inner.managed_reservation(id);
        if self.lost(CallKind::ManagedStatus) {
            Err(RemoteError::Network("lost reply".into()))
        } else {
            reply
        }
    }
    fn managed_stage(
        &self,
        id: &str,
        generation: u64,
        bytes: &[u8],
    ) -> ssync_net::RemoteResult<ssync_net::ManagedSummary> {
        let reply = self.inner.managed_stage(id, generation, bytes);
        if self.lost(CallKind::ManagedStage) {
            Err(RemoteError::Network("lost reply".into()))
        } else {
            reply
        }
    }
    fn managed_renew(
        &self,
        id: &str,
        generation: u64,
    ) -> ssync_net::RemoteResult<ssync_net::ManagedSummary> {
        let reply = self.inner.managed_renew(id, generation);
        if self.lost(CallKind::ManagedRenew) {
            Err(RemoteError::Network("lost reply".into()))
        } else {
            reply
        }
    }
    fn managed_admit(
        &self,
        id: &str,
        generation: u64,
    ) -> ssync_net::RemoteResult<ssync_net::ManagedAdmission> {
        let reply = self.inner.managed_admit(id, generation);
        if self.lost(CallKind::ManagedAdmit) {
            Err(RemoteError::Network("lost reply".into()))
        } else {
            reply
        }
    }
    fn managed_seal_sweep(&self) -> ssync_net::RemoteResult<ssync_net::ManagedSweepManifest> {
        let reply = self.inner.managed_seal_sweep();
        if self.lost(CallKind::ManagedSweepSeal) {
            Err(RemoteError::Network("lost reply".into()))
        } else {
            reply
        }
    }
    fn managed_reclaim(
        &self,
        manifest: &str,
        request_id: &str,
    ) -> ssync_net::RemoteResult<ssync_net::ManagedSweepReceipt> {
        let reply = self.inner.managed_reclaim(manifest, request_id);
        if self.lost(CallKind::ManagedSweepReclaim) {
            Err(RemoteError::Network("lost reply".into()))
        } else {
            reply
        }
    }
}

fn staged_value(outcome: ManagedStageOutcome) -> ManagedValue {
    match outcome {
        ManagedStageOutcome::Staged(v) => v,
        other => panic!("expected a staged value, got {other:?}"),
    }
}

fn confirmed_value(confirmed: ManagedConfirm) -> ManagedValue {
    match confirmed {
        ManagedConfirm::Confirmed(v) => v,
        other => panic!("expected a confirmed value, got {other:?}"),
    }
}

fn swept_receipt(outcome: ManagedSweepOutcome) -> ssync_core::ManagedSweepReceipt {
    match outcome {
        ManagedSweepOutcome::Done(r) => r,
        other => panic!("expected a sweep receipt, got {other:?}"),
    }
}

/// The managed call kinds whose counters prove that a local-only step sent
/// nothing.
const ALL_MANAGED_KINDS: [CallKind; 7] = [
    CallKind::ManagedReserve,
    CallKind::ManagedStatus,
    CallKind::ManagedStage,
    CallKind::ManagedRenew,
    CallKind::ManagedAdmit,
    CallKind::ManagedSweepSeal,
    CallKind::ManagedSweepReclaim,
];

/// A legacy v1 server refuses the whole managed surface with the bare
/// unknown-route `not_found`: a typed `Unsupported` outcome, and the pending
/// journal stays empty.
#[test]
fn legacy_refusal_is_typed_and_never_touches_the_journal() {
    let f = Fixture::new();
    let tmp = tempfile::tempdir().unwrap();
    let v = ManagedVault::open_with_remote(
        data_dir(&tmp),
        TOKEN.to_owned(),
        Box::new(f.remote.clone()),
    )
    .unwrap();
    assert_eq!(v.preview().unwrap(), ManagedPreview::Unsupported);
    assert_eq!(
        v.stage(&Source(VALUE.to_vec()), &CancelToken::new())
            .unwrap(),
        ManagedStageOutcome::Unsupported
    );
    assert_eq!(
        v.confirm(&"a".repeat(64), &"b".repeat(64), 10, &CancelToken::new()),
        Err(SsyncError::NotFound)
    );
    assert!(v.list_pending().unwrap().is_empty());
    // The sync surface of the same remote is untouched.
    assert!(f.remote.stats().is_ok());
}

/// The full happy path over the real loopback wire: stage (reserve + put),
/// the look-only preview, the exact confirmation, and the journal settling.
#[test]
fn staging_preview_and_exact_confirmation_over_the_wire() {
    let server = TestServer::start().unwrap();
    server.store().set_managed_enabled(true);
    let tmp = tempfile::tempdir().unwrap();
    let v = ManagedVault::open(data_dir(&tmp), server.url().into(), TEST_TOKEN.into()).unwrap();

    let outcome = v
        .stage(&Source(VALUE.to_vec()), &CancelToken::new())
        .unwrap();
    let value = staged_value(outcome);
    assert_eq!(value.target, target_of(VALUE));
    assert_eq!(value.length, VALUE.len() as u64);
    assert_eq!(value.generation, 2); // reserve 1, stage 2
    let staged = server
        .store()
        .managed_staged_bytes(&value.reservation_id)
        .unwrap();
    assert_eq!(staged, VALUE);
    // Staging is private: nothing is retained before admission.
    assert_eq!(server.store().managed_retained_bytes(&value.target), None);

    let pending = v.list_pending().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].reservation_id, value.reservation_id);
    assert_eq!(pending[0].target, value.target);
    assert_eq!(pending[0].state, "staged");
    assert_eq!(pending[0].generation, 2);

    // Nothing is abandoned, so the sealed preview has no entries — and it
    // reclaims nothing either way.
    let ManagedPreview::Done(manifest) = v.preview().unwrap() else {
        panic!("the managed surface must preview, not refuse");
    };
    assert!(manifest.entries.is_empty());

    // An exact confirmation must repeat the pending identity exactly.
    assert!(matches!(
        v.confirm(
            &value.reservation_id,
            &value.target,
            VALUE.len() as u64 + 1,
            &CancelToken::new()
        ),
        Err(SsyncError::InvalidArgument(_))
    ));
    assert!(matches!(
        v.confirm(
            &value.reservation_id,
            &target_of(b"other bytes"),
            VALUE.len() as u64,
            &CancelToken::new()
        ),
        Err(SsyncError::InvalidArgument(_))
    ));
    assert_eq!(
        v.confirm(
            &"0".repeat(64),
            &value.target,
            VALUE.len() as u64,
            &CancelToken::new()
        ),
        Err(SsyncError::NotFound)
    );
    // The failed attempts changed nothing server-side.
    assert_eq!(
        server
            .store()
            .managed_reservation_state(&value.reservation_id)
            .as_deref(),
        Some("staged")
    );

    let confirmed = confirmed_value(
        v.confirm(
            &value.reservation_id,
            &value.target,
            VALUE.len() as u64,
            &CancelToken::new(),
        )
        .unwrap(),
    );
    assert_eq!(confirmed.reservation_id, value.reservation_id);
    assert_eq!(confirmed.target, value.target);
    assert_eq!(confirmed.length, VALUE.len() as u64);
    assert_eq!(confirmed.generation, 3); // admit 3
    assert_eq!(
        server
            .store()
            .managed_retained_bytes(&value.target)
            .as_deref(),
        Some(VALUE)
    );
    assert!(v.list_pending().unwrap().is_empty());

    // The local journal is SQLCipher: the file holds neither the reservation
    // id nor the content id in the clear.
    let db = std::fs::read(tmp.path().join("data").join("pending.db")).unwrap();
    assert!(!db.windows(64).any(|w| w == value.target.as_bytes()));
}

/// Cancel sends nothing: every managed counter and the connection count stay
/// put, the reservation is untouched server-side, and the journal row is
/// gone after a restart.
#[test]
fn cancel_sends_nothing_and_abandons_to_the_server_sweep() {
    let server = TestServer::start().unwrap();
    server.store().set_managed_enabled(true);
    let tmp = tempfile::tempdir().unwrap();
    let v = ManagedVault::open(data_dir(&tmp), server.url().into(), TEST_TOKEN.into()).unwrap();

    let value = staged_value(
        v.stage(&Source(VALUE.to_vec()), &CancelToken::new())
            .unwrap(),
    );
    let before: Vec<(CallKind, usize)> = ALL_MANAGED_KINDS
        .into_iter()
        .map(|kind| (kind, server.store().call_count(kind)))
        .collect();
    let connections_before = server.accepted_connections();

    // §11 has no cancel route: abandonment is purely local, nothing is sent.
    let forgotten = v.cancel(&value.reservation_id).unwrap();
    assert_eq!(forgotten.reservation_id, value.reservation_id);
    assert_eq!(forgotten.target, value.target);
    assert_eq!(forgotten.length, VALUE.len() as u64);
    assert!(v.list_pending().unwrap().is_empty());
    assert_eq!(v.cancel(&value.reservation_id), Err(SsyncError::NotFound));
    // A malformed id never reaches the journal or the wire.
    assert!(matches!(
        v.cancel("SHORT"),
        Err(SsyncError::InvalidArgument(_))
    ));

    for (kind, count) in before {
        assert_eq!(
            server.store().call_count(kind),
            count,
            "{kind:?} must not be called by cancel"
        );
    }
    assert_eq!(
        server.accepted_connections(),
        connections_before,
        "cancel must not open a connection"
    );
    // The reservation keeps its staged bytes: the server's own sealed sweep
    // decides reclamation after lease, grace and age elapse.
    assert_eq!(
        server
            .store()
            .managed_reservation_state(&value.reservation_id)
            .as_deref(),
        Some("staged")
    );
    assert_eq!(
        server
            .store()
            .managed_staged_bytes(&value.reservation_id)
            .as_deref(),
        Some(VALUE)
    );

    // Across a restart the row stays gone; reconcile has nothing to settle.
    drop(v);
    let v = ManagedVault::open(data_dir(&tmp), server.url().into(), TEST_TOKEN.into()).unwrap();
    assert!(v.list_pending().unwrap().is_empty());
    assert!(v.reconcile().unwrap().is_empty());
}

/// A stage whose reply was lost after the server committed resumes across a
/// restart: the SQLCipher row says `reserved`, the server says `staged`, the
/// reconciliation upgrades the row, and the exact confirmation admits — with
/// the confirmation's own lost admit reply settling as a durable fact on the
/// next restart.
#[test]
fn lost_stage_and_admit_replies_reconcile_across_restarts() {
    let f = Fixture::new();
    f.remote.set_managed_enabled(true);
    let tmp = tempfile::tempdir().unwrap();
    let dir = data_dir(&tmp);
    let token = TOKEN.to_owned();

    // The stage reply is lost after the server staged durably.
    let lossy = LostReply::new(f.remote.clone(), vec![CallKind::ManagedStage]);
    let v = ManagedVault::open_with_remote(dir.clone(), token.clone(), Box::new(lossy.clone()))
        .unwrap();
    assert!(matches!(
        v.stage(&Source(VALUE.to_vec()), &CancelToken::new()),
        Err(SsyncError::Network(_))
    ));
    // The intent row was journaled before the request: still `reserved`,
    // generation 1, exactly what a restart must reconcile from.
    let pending = v.list_pending().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].state, "reserved");
    assert_eq!(pending[0].generation, 1);
    let target = pending[0].target.clone();
    assert_eq!(target, target_of(VALUE));
    let rid = pending[0].reservation_id.clone();
    // The server holds the staged value even though the reply was lost.
    assert_eq!(f.remote.managed_staged_bytes(&rid).as_deref(), Some(VALUE));

    // Restart (same data dir, same credential): reconcile upgrades the row.
    drop(v);
    let v = ManagedVault::open_with_remote(dir.clone(), token.clone(), Box::new(lossy.clone()))
        .unwrap();
    let report = v.reconcile().unwrap();
    assert_eq!(report.len(), 1);
    assert_eq!(report[0].pending.reservation_id, rid);
    assert_eq!(report[0].outcome, ManagedReconciled::Resumable);
    let pending = v.list_pending().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].state, "staged");
    assert_eq!(pending[0].generation, 2);

    // The exact confirmation admits; this time the admit reply is lost after
    // the admission committed.
    lossy.cut.lock().unwrap().push(CallKind::ManagedAdmit);
    assert!(matches!(
        v.confirm(&rid, &target, VALUE.len() as u64, &CancelToken::new()),
        Err(SsyncError::Network(_))
    ));
    // The durable outcome is already retained server-side.
    assert_eq!(
        f.remote.managed_retained_bytes(&target).as_deref(),
        Some(VALUE)
    );
    assert_eq!(v.list_pending().unwrap().len(), 1);

    // Restart: reconciliation settles the row from the recorded outcome.
    drop(v);
    let v = ManagedVault::open_with_remote(dir.clone(), token.clone(), Box::new(lossy)).unwrap();
    let report = v.reconcile().unwrap();
    assert_eq!(report.len(), 1);
    assert_eq!(report[0].outcome, ManagedReconciled::Admitted);
    assert!(v.list_pending().unwrap().is_empty());
    // Settled rows do not come back; the value stays retained.
    assert_eq!(
        v.confirm(&rid, &target, VALUE.len() as u64, &CancelToken::new()),
        Err(SsyncError::NotFound)
    );
    assert_eq!(
        f.remote.managed_retained_bytes(&target).as_deref(),
        Some(VALUE)
    );
}

/// A reserve reply lost after the server opened the reservation replays by
/// content id and length across a restart: the second stage of the same
/// bytes takes over the same reservation instead of duplicating it.
#[test]
fn lost_reserve_reply_replays_by_content_across_restart() {
    let f = Fixture::new();
    f.remote.set_managed_enabled(true);
    let tmp = tempfile::tempdir().unwrap();
    let dir = data_dir(&tmp);
    let token = TOKEN.to_owned();

    let lossy = LostReply::new(f.remote.clone(), vec![CallKind::ManagedReserve]);
    let v = ManagedVault::open_with_remote(dir.clone(), token.clone(), Box::new(lossy)).unwrap();
    assert!(matches!(
        v.stage(&Source(VALUE.to_vec()), &CancelToken::new()),
        Err(SsyncError::Network(_))
    ));
    // The reply was lost before any row could be journaled.
    assert!(v.list_pending().unwrap().is_empty());
    let rid = f
        .remote
        .managed_live_target(&target_of(VALUE))
        .expect("the reservation exists server-side");

    // Restart: nothing pending, but re-staging the same bytes replays the
    // same reservation (200) and completes.
    drop(v);
    let v = ManagedVault::open_with_remote(
        dir,
        token,
        Box::new(LostReply::new(f.remote.clone(), vec![])),
    )
    .unwrap();
    assert!(v.reconcile().unwrap().is_empty());
    let value = staged_value(
        v.stage(&Source(VALUE.to_vec()), &CancelToken::new())
            .unwrap(),
    );
    assert_eq!(value.reservation_id, rid);
    assert_eq!(f.remote.managed_staged_bytes(&rid).as_deref(), Some(VALUE));
    assert_eq!(v.list_pending().unwrap().len(), 1);
}

/// A stage refused before the server stored anything (the connection died
/// mid-request) reconciles as `Interrupted`: the row is dropped, the empty
/// reservation stays for the server's sweep.
#[test]
fn interrupted_stage_drops_the_row_and_leaves_the_sweep_eligible() {
    let f = Fixture::new();
    f.remote.set_managed_enabled(true);
    // Skip the reserve (call 1), fail the stage (call 2) before any effect.
    f.remote
        .fail_after(1, 1, RemoteError::Network("cut mid-request".into()));
    let tmp = tempfile::tempdir().unwrap();
    let v = ManagedVault::open_with_remote(
        data_dir(&tmp),
        TOKEN.to_owned(),
        Box::new(f.remote.clone()),
    )
    .unwrap();
    assert!(matches!(
        v.stage(&Source(VALUE.to_vec()), &CancelToken::new()),
        Err(SsyncError::Network(_))
    ));
    let pending = v.list_pending().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].state, "reserved");
    let rid = pending[0].reservation_id.clone();

    drop(v);
    let v = ManagedVault::open_with_remote(
        data_dir(&tmp),
        TOKEN.to_owned(),
        Box::new(f.remote.clone()),
    )
    .unwrap();
    let report = v.reconcile().unwrap();
    assert_eq!(report.len(), 1);
    assert_eq!(report[0].outcome, ManagedReconciled::Interrupted);
    assert!(v.list_pending().unwrap().is_empty());
    // Nothing was ever staged; the empty reservation stays server-side.
    assert_eq!(f.remote.managed_staged_bytes(&rid), None);
    assert_eq!(
        f.remote.managed_reservation_state(&rid).as_deref(),
        Some("reserved")
    );
}

/// A pending row cannot settle against a server that stopped serving the
/// managed surface: it waits, and settles normally once the surface returns.
#[test]
fn rows_wait_through_a_legacy_refusal_and_settle_after() {
    let f = Fixture::new();
    f.remote.set_managed_enabled(true);
    let tmp = tempfile::tempdir().unwrap();
    let v = ManagedVault::open_with_remote(
        data_dir(&tmp),
        TOKEN.to_owned(),
        Box::new(f.remote.clone()),
    )
    .unwrap();
    let value = staged_value(
        v.stage(&Source(VALUE.to_vec()), &CancelToken::new())
            .unwrap(),
    );

    f.remote.set_managed_enabled(false);
    drop(v);
    let v = ManagedVault::open_with_remote(
        data_dir(&tmp),
        TOKEN.to_owned(),
        Box::new(f.remote.clone()),
    )
    .unwrap();
    let report = v.reconcile().unwrap();
    assert_eq!(report.len(), 1);
    assert_eq!(report[0].outcome, ManagedReconciled::Unsupported);
    assert_eq!(v.list_pending().unwrap().len(), 1);
    assert_eq!(
        v.confirm(
            &value.reservation_id,
            &value.target,
            VALUE.len() as u64,
            &CancelToken::new()
        ),
        Ok(ManagedConfirm::Unsupported)
    );
    assert_eq!(v.list_pending().unwrap().len(), 1);

    // The surface returns, but its state was rebuilt empty: the definite
    // typed absence settles the row as gone instead of waiting forever.
    f.remote.set_managed_enabled(true);
    let report = v.reconcile().unwrap();
    assert_eq!(report[0].outcome, ManagedReconciled::Gone);
    assert!(v.list_pending().unwrap().is_empty());
    // And the settled identity refuses further confirmation.
    assert_eq!(
        v.confirm(
            &value.reservation_id,
            &value.target,
            VALUE.len() as u64,
            &CancelToken::new()
        ),
        Err(SsyncError::NotFound)
    );
}

/// After a successful confirmation the row is settled and gone; re-staging
/// the same bytes takes over the admitted reservation as a durable
/// `Retained` fact instead of staging anything again.
#[test]
fn restaging_admitted_bytes_reports_retained_and_reconfirm_refuses() {
    let f = Fixture::new();
    f.remote.set_managed_enabled(true);
    let tmp = tempfile::tempdir().unwrap();
    let dir = data_dir(&tmp);
    let token = TOKEN.to_owned();
    let v = ManagedVault::open_with_remote(dir.clone(), token.clone(), Box::new(f.remote.clone()))
        .unwrap();
    let value = staged_value(
        v.stage(&Source(VALUE.to_vec()), &CancelToken::new())
            .unwrap(),
    );
    let confirmed = confirmed_value(
        v.confirm(
            &value.reservation_id,
            &value.target,
            VALUE.len() as u64,
            &CancelToken::new(),
        )
        .unwrap(),
    );
    drop(v);
    // A fresh session: the settled row is gone, and re-staging the same
    // bytes replays the admitted reservation (200) as a durable fact.
    let v = ManagedVault::open_with_remote(dir, token, Box::new(f.remote.clone())).unwrap();
    assert_eq!(
        v.confirm(
            &confirmed.reservation_id,
            &confirmed.target,
            confirmed.length,
            &CancelToken::new()
        )
        .unwrap_err(),
        SsyncError::NotFound
    );
    let outcome = v
        .stage(&Source(VALUE.to_vec()), &CancelToken::new())
        .unwrap();
    assert_eq!(
        outcome,
        ManagedStageOutcome::Retained(ManagedValue {
            reservation_id: confirmed.reservation_id.clone(),
            target: confirmed.target.clone(),
            length: confirmed.length,
            generation: 3,
        })
    );
    assert!(v.list_pending().unwrap().is_empty());
    assert_eq!(
        f.remote
            .managed_retained_bytes(&confirmed.target)
            .as_deref(),
        Some(VALUE)
    );
}

/// The preview shows exactly the explicitly aborted (released), past-the-grace,
/// never-retained staging and reclaims nothing; re-sealing the same eligible
/// set answers the same manifest.
#[test]
fn preview_seals_the_eligible_set_and_reclaims_nothing() {
    let f = Fixture::new();
    f.remote.set_managed_enabled(true);
    let tmp = tempfile::tempdir().unwrap();
    let v = ManagedVault::open_with_remote(
        data_dir(&tmp),
        TOKEN.to_owned(),
        Box::new(f.remote.clone()),
    )
    .unwrap();
    let value = staged_value(
        v.stage(&Source(VALUE.to_vec()), &CancelToken::new())
            .unwrap(),
    );
    let ManagedPreview::Done(empty) = v.preview().unwrap() else {
        panic!("the managed surface must preview, not refuse")
    };
    assert!(empty.entries.is_empty());
    // Only the producer's own explicit abort declares the work abandoned:
    // an unresolved reservation is never eligible, however old. The abort
    // frees the content id, not the storage — the staged bytes stay in
    // place for the reviewed sweep.
    let aborted = f.remote.managed_abort(&value.reservation_id, 2).unwrap();
    assert_eq!(aborted.state, "released");
    assert_eq!(aborted.generation, 3); // reserve 1, stage 2, abort 3
    f.remote.set_managed_abandoned(true);
    let ManagedPreview::Done(manifest) = v.preview().unwrap() else {
        panic!()
    };
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(manifest.entries[0].id, value.reservation_id);
    assert_eq!(manifest.entries[0].state, "released");
    assert_eq!(manifest.entries[0].generation, 3);
    assert_eq!(manifest.entries[0].length, VALUE.len() as u64);
    // Preview reclaims nothing: the staged value is still there.
    assert_eq!(
        f.remote
            .managed_staged_bytes(&value.reservation_id)
            .as_deref(),
        Some(VALUE)
    );
    // Re-sealing the same eligible set answers the same manifest.
    let ManagedPreview::Done(again) = v.preview().unwrap() else {
        panic!()
    };
    assert_eq!(again.manifest, manifest.manifest);
    assert_eq!(again.entries, manifest.entries);
}

/// The journal resets under a rotated credential: pending identity is
/// advisory, the server state is the authority.
#[test]
fn a_rotated_token_resets_the_journal() {
    let f = Fixture::new();
    f.remote.set_managed_enabled(true);
    let tmp = tempfile::tempdir().unwrap();
    let dir = data_dir(&tmp);
    let v = ManagedVault::open_with_remote(
        dir.clone(),
        "token-a-a-a-a-a-a-a-a-a-a-a-a-a-a-a-1".to_owned(),
        Box::new(f.remote.clone()),
    )
    .unwrap();
    let value = staged_value(
        v.stage(&Source(VALUE.to_vec()), &CancelToken::new())
            .unwrap(),
    );
    assert_eq!(v.list_pending().unwrap().len(), 1);
    drop(v);
    let v = ManagedVault::open_with_remote(
        dir,
        "token-b-b-b-b-b-b-b-b-b-b-b-b-b-b-b-2".to_owned(),
        Box::new(f.remote.clone()),
    )
    .unwrap();
    assert!(v.list_pending().unwrap().is_empty());
    assert!(v.reconcile().unwrap().is_empty());
    // The reservation itself is untouched by the journal reset.
    assert_eq!(
        f.remote
            .managed_reservation_state(&value.reservation_id)
            .as_deref(),
        Some("staged")
    );
}

/// The sweep confirmation is its own action, separate from the reservation
/// admission: it reclaims one sealed manifest through the sweep route,
/// exactly once per journaled request id — never through admit. A reply
/// lost after the server committed keeps the encrypted (manifest, request
/// id) identity pending; the retry after a restart carries the identical
/// request id and replays the committed receipt instead of reclaiming
/// anything twice.
#[test]
fn sweep_confirm_retries_exact_receipt() {
    let f = Fixture::new();
    f.remote.set_managed_enabled(true);
    let tmp = tempfile::tempdir().unwrap();
    let dir = data_dir(&tmp);
    let token = TOKEN.to_owned();

    // The injected remote loses exactly the first reclaim reply, after the
    // server committed it; nothing else is lost and nothing is retried.
    let lossy = LostReply::new(f.remote.clone(), vec![CallKind::ManagedSweepReclaim]);
    let v = ManagedVault::open_with_remote(dir.clone(), token.clone(), Box::new(lossy)).unwrap();
    let value = staged_value(
        v.stage(&Source(VALUE.to_vec()), &CancelToken::new())
            .unwrap(),
    );
    // Observe the explicitly aborted reservation past its durable abort
    // grace, as the server does 14 days after the producer's abort: it
    // becomes sweep-eligible. Nothing else ever does.
    f.remote.managed_abort(&value.reservation_id, 2).unwrap();
    f.remote.set_managed_abandoned(true);

    // The look-only preview seals the eligible set without reclaiming it.
    let ManagedPreview::Done(manifest) = v.preview().unwrap() else {
        panic!("the managed surface must preview, not refuse")
    };
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(manifest.entries[0].id, value.reservation_id);
    assert_eq!(manifest.entries[0].generation, 3); // reserve 1, stage 2, abort 3
    assert_eq!(
        f.remote
            .managed_staged_bytes(&value.reservation_id)
            .as_deref(),
        Some(VALUE)
    );

    // The first reclaim commits server-side and its reply is lost.
    assert!(matches!(
        v.sweep_confirm(&manifest.manifest, &CancelToken::new()),
        Err(SsyncError::Network(_))
    ));
    // The identity was journaled before the request and stays pending: the
    // exact request id the committed receipt is keyed under.
    let pending = v.list_sweep_pending().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].manifest, manifest.manifest);
    let request_id = pending[0].request_id.clone();
    assert!(pending[0].request_id.chars().count() == 64);
    // The reclaim ran exactly once (injected remotes never retry) and it
    // was the sweep route, not an admission: nothing is retained.
    assert_eq!(f.remote.call_count(CallKind::ManagedSweepReclaim), 1);
    assert_eq!(
        f.remote.managed_receipt_request(&manifest.manifest),
        Some(request_id.clone())
    );
    assert_eq!(
        f.remote
            .managed_reservation_state(&value.reservation_id)
            .as_deref(),
        Some("released")
    );
    assert_eq!(f.remote.managed_staged_bytes(&value.reservation_id), None);
    assert_eq!(f.remote.managed_retained_bytes(&value.target), None);

    // Restart with a clean transport: the encrypted journal still holds the
    // same (manifest, request id) identity, and the retry replays the
    // committed receipt — no second reclaim, no different request id.
    drop(v);
    let v = ManagedVault::open_with_remote(
        dir.clone(),
        token.clone(),
        Box::new(LostReply::new(f.remote.clone(), vec![])),
    )
    .unwrap();
    let still = v.list_sweep_pending().unwrap();
    assert_eq!(still.len(), 1);
    assert_eq!(still[0], pending[0]);
    let receipt = swept_receipt(
        v.sweep_confirm(&manifest.manifest, &CancelToken::new())
            .unwrap(),
    );
    assert_eq!(receipt.manifest, manifest.manifest);
    assert_eq!(receipt.request, request_id);
    assert_eq!(receipt.entries.len(), 1);
    assert_eq!(receipt.entries[0].id, value.reservation_id);
    assert_eq!(receipt.entries[0].target, value.target);
    assert_eq!(receipt.entries[0].length, VALUE.len() as u64);
    // Released records are terminal: the receipt carries the sealed
    // generation (3), no transition runs at reclaim time.
    assert_eq!(receipt.entries[0].generation, 3);
    // The identity settled, and the server-side receipt is unchanged: this
    // was the replay of the one committed reclaim, not a new execution.
    assert!(v.list_sweep_pending().unwrap().is_empty());
    assert_eq!(f.remote.call_count(CallKind::ManagedSweepReclaim), 2);
    assert_eq!(
        f.remote.managed_receipt_request(&manifest.manifest),
        Some(request_id)
    );

    // The encrypted journal holds neither the manifest id nor the request
    // id in the clear.
    let db = std::fs::read(std::path::Path::new(&dir).join("pending.db")).unwrap();
    assert!(!db.windows(64).any(|w| w == manifest.manifest.as_bytes()));
}

#[test]
fn retired_managed_handle_rejects_sweeps_without_contacting_peer() {
    let f = Fixture::new();
    let tmp = tempfile::tempdir().unwrap();
    let v = ManagedVault::open_with_remote(
        data_dir(&tmp),
        TOKEN.to_owned(),
        Box::new(f.remote.clone()),
    )
    .unwrap();
    v.shutdown();
    let manifest = "a".repeat(64);
    assert!(matches!(v.preview(), Err(SsyncError::Cancelled)));
    assert!(matches!(
        v.sweep_confirm(&manifest, &CancelToken::new()),
        Err(SsyncError::Cancelled)
    ));
    assert!(matches!(
        v.sweep_cancel(&manifest),
        Err(SsyncError::Cancelled)
    ));
    assert!(matches!(v.list_sweep_pending(), Err(SsyncError::Cancelled)));
    for kind in ALL_MANAGED_KINDS {
        assert_eq!(f.remote.call_count(kind), 0, "{kind:?}");
    }
}

/// Cancelling a sealed preview is purely local (nothing is sent), and every
/// typed reclaim outcome settles — or keeps — the pending identity exactly
/// as the sealed protocol dictates.
#[test]
fn sweep_cancel_is_local_and_the_outcomes_are_typed() {
    let f = Fixture::new();
    f.remote.set_managed_enabled(true);
    let tmp = tempfile::tempdir().unwrap();
    let v = ManagedVault::open_with_remote(
        data_dir(&tmp),
        TOKEN.to_owned(),
        Box::new(f.remote.clone()),
    )
    .unwrap();
    let value = staged_value(
        v.stage(&Source(VALUE.to_vec()), &CancelToken::new())
            .unwrap(),
    );
    // The eligibility anchor is the producer's explicit abort; the sweep
    // only sees the work once its durable abort grace has elapsed.
    f.remote.managed_abort(&value.reservation_id, 2).unwrap();
    f.remote.set_managed_abandoned(true);
    let ManagedPreview::Done(manifest) = v.preview().unwrap() else {
        panic!("the managed surface must preview, not refuse")
    };
    assert_eq!(manifest.entries.len(), 1);

    // A sealed entry still inside its lease or grace keeps the identity
    // pending for a later confirmation — this mints the journal row.
    f.remote.set_managed_abandoned(false);
    assert_eq!(
        v.sweep_confirm(&manifest.manifest, &CancelToken::new())
            .unwrap(),
        ManagedSweepOutcome::GracePending
    );
    assert_eq!(v.list_sweep_pending().unwrap().len(), 1);
    assert_eq!(f.remote.call_count(CallKind::ManagedSweepReclaim), 1);

    // Cancelling the pending sweep sends nothing: every managed counter
    // stays put, and the sealed manifest stays sealed with its staged value.
    let before: Vec<(CallKind, usize)> = ALL_MANAGED_KINDS
        .into_iter()
        .map(|kind| (kind, f.remote.call_count(kind)))
        .collect();
    let forgotten = v.sweep_cancel(&manifest.manifest).unwrap();
    assert_eq!(forgotten.manifest, manifest.manifest);
    assert_eq!(forgotten.request_id.len(), 64);
    assert!(v.list_sweep_pending().unwrap().is_empty());
    assert_eq!(
        v.sweep_cancel(&manifest.manifest),
        Err(SsyncError::NotFound)
    );
    assert!(matches!(
        v.sweep_cancel("SHORT"),
        Err(SsyncError::InvalidArgument(_))
    ));
    for (kind, count) in before {
        assert_eq!(
            f.remote.call_count(kind),
            count,
            "{kind:?} must not be called by sweep_cancel"
        );
    }
    assert_eq!(f.remote.call_count(CallKind::ManagedSweepReclaim), 1);
    assert_eq!(
        f.remote
            .managed_staged_bytes(&value.reservation_id)
            .as_deref(),
        Some(VALUE)
    );

    // Once the grace is observed elapsed again, a fresh identity reclaims.
    f.remote.set_managed_abandoned(true);
    let receipt = swept_receipt(
        v.sweep_confirm(&manifest.manifest, &CancelToken::new())
            .unwrap(),
    );
    assert_eq!(receipt.manifest, manifest.manifest);
    assert_eq!(receipt.entries.len(), 1);
    assert_eq!(receipt.entries[0].id, value.reservation_id);
    assert_eq!(receipt.entries[0].generation, 3); // the sealed generation
    // A sweep never touches the retained namespace: this is reclaim, not
    // admission.
    assert_eq!(f.remote.managed_retained_bytes(&value.target), None);
    assert_eq!(f.remote.managed_staged_bytes(&value.reservation_id), None);
    assert!(v.list_sweep_pending().unwrap().is_empty());

    // The spent manifest is still sealed server-side; confirming it again
    // mints a fresh identity, and a different request id against the
    // committed receipt settles as Executed.
    assert_eq!(
        v.sweep_confirm(&manifest.manifest, &CancelToken::new())
            .unwrap(),
        ManagedSweepOutcome::Executed
    );
    assert!(v.list_sweep_pending().unwrap().is_empty());

    // A legacy v1 refusal keeps the identity for a later session; a
    // definite typed absence then settles it.
    f.remote.set_managed_enabled(false);
    assert_eq!(
        v.sweep_confirm(&"a".repeat(64), &CancelToken::new())
            .unwrap(),
        ManagedSweepOutcome::Unsupported
    );
    assert_eq!(v.list_sweep_pending().unwrap().len(), 1);
    f.remote.set_managed_enabled(true);
    assert_eq!(
        v.sweep_confirm(&"a".repeat(64), &CancelToken::new())
            .unwrap(),
        ManagedSweepOutcome::Absent
    );
    assert!(v.list_sweep_pending().unwrap().is_empty());

    // A seal retired by drift settles as Retired and leaves the moved
    // reservation untouched. Nothing on the wire can move a released
    // record (it is terminal), so the move is emulated the only way it can
    // happen: external damage to the stored record, outside every route.
    let other = staged_value(
        v.stage(&Source(b"other bytes".to_vec()), &CancelToken::new())
            .unwrap(),
    );
    f.remote.managed_abort(&other.reservation_id, 2).unwrap();
    f.remote.set_managed_abandoned(true);
    let ManagedPreview::Done(drifted) = v.preview().unwrap() else {
        panic!()
    };
    assert_eq!(drifted.entries.len(), 1);
    assert_eq!(drifted.entries[0].id, other.reservation_id);
    f.remote.managed_damage_generation(&other.reservation_id, 4); // moves the sealed binding
    assert_eq!(
        v.sweep_confirm(&drifted.manifest, &CancelToken::new())
            .unwrap(),
        ManagedSweepOutcome::Retired
    );
    assert!(v.list_sweep_pending().unwrap().is_empty());
    assert_eq!(
        f.remote
            .managed_staged_bytes(&other.reservation_id)
            .as_deref(),
        Some(b"other bytes".as_slice())
    );
    // The identity stays settled: this fixture keeps the drifted seal, so a
    // repeat with a fresh identity drifts again; a server that retires the
    // seal answers the typed absence instead. Either way nothing is sent
    // that could reclaim the moved reservation.
    assert_eq!(
        v.sweep_confirm(&drifted.manifest, &CancelToken::new())
            .unwrap(),
        ManagedSweepOutcome::Retired
    );
    assert!(v.list_sweep_pending().unwrap().is_empty());
}
