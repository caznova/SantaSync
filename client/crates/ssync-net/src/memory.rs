use crate::*;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum CallKind {
    Stats,
    Health,
    BatchPut,
    BatchFetch,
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
    GcSweep,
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
}

#[derive(Clone, Debug)]
struct CheckpointSlot {
    bytes: Vec<u8>,
    etag: String,
    seq: u64,
    vault_etag: String,
    prefix: String,
}

#[derive(Clone)]
struct GcPlan {
    plan: String,
    request_id: String,
    head: u64,
    vault_etag: String,
    coverage: String,
    epoch: u64,
    expires_at: u64,
    sealed: Option<GcSeal>,
    swept: Option<GcSwept>,
    pages: std::collections::BTreeMap<u64, Vec<BlobId>>,
}

#[derive(Clone)]
struct GcSwept {
    request_id: String,
    if_match_etag: String,
    reclaimed_ids: u64,
    reclaimed_bytes: u64,
}

#[derive(Clone)]
struct GcSeal {
    pages: u64,
    ids: u64,
    digest: String,
    sealed_at: u64,
}

#[derive(Default)]
struct State {
    framed: bool,
    blobs: HashMap<BlobId, Vec<u8>>,
    headers: Vec<VaultHeader>,
    log: Vec<LogEntry>,
    by_id: HashMap<RecordId, usize>,
    #[cfg(feature = "async-fixture")]
    head_changes: tokio::sync::watch::Sender<u64>,
    counts: HashMap<CallKind, usize>,
    /// Scripted checkpoint-put outcome: `None` stores normally. `Some((store,
    /// err))` performs the write iff `store` and then fails with `err` —
    /// exactly a reply lost after the write committed, or a write the server
    /// refused before storing.
    checkpoint_put_loss: Option<(bool, RemoteError)>,
    /// A slot the client sees instead of the stored one (a race winner).
    checkpoint_view: Option<CheckpointSlot>,
    failure: Option<(usize, usize, RemoteError)>,
    // Storage extensions. `features: None` is a plain v1 server: the route
    // answers 404 and no extension state exists.
    features: Option<StorageFeatures>,
    checkpoint: Option<CheckpointSlot>,
    checkpoint_damage: Option<Vec<u8>>,
    gc_plans: HashMap<String, GcPlan>,
    gc_epoch: u64,
    gc_sweep_v2: bool,
    // Managed store (wire contract §11). `None` is a legacy v1 server: the
    // managed routes do not exist and answer the bare unknown-route 404.
    managed: Option<ManagedStore>,
}

/// Contract-faithful managed-reservation fixture: one immutable value per
/// reservation, checked generations, durable staged bytes, the bounded
/// append log of committed history entries, and the sealed sweep over
/// explicitly aborted (released), past-the-grace, never-admitted
/// reservations. The `abandoned` flag collapses the durable abort age into
/// one observation the tests set explicitly, like a server long after the
/// 14-day post-abort grace; an unresolved reservation is never eligible no
/// matter how old it is, and reclaim never moves a record.
#[derive(Default)]
struct ManagedStore {
    next_seq: u64,
    reservations: HashMap<String, ManagedReservation>,
    /// Staged bytes keyed by reservation id (invisible outside staging).
    staging: HashMap<String, Vec<u8>>,
    /// The permanently retained namespace, keyed by content id.
    retained: HashMap<String, Vec<u8>>,
    /// The committed history log: one checked entry per append, numbered
    /// from 1 with no gaps, never rewritten or truncated.
    log: Vec<ManagedLogEntry>,
    /// The committed request id of each entry (the producer's idempotence
    /// key), keyed by request id. Never freed or reused.
    requests: HashMap<String, u64>,
    /// Sealed manifests keyed by manifest id.
    manifests: HashMap<String, ManagedSweepManifest>,
    /// Committed receipts keyed by manifest id.
    receipts: HashMap<String, ManagedSweepReceipt>,
}

struct ManagedReservation {
    seq: u64,
    target: String,
    length: u64,
    generation: u64,
    state: &'static str,
    /// Explicitly aborted (only meaningful once `released`) and past the
    /// durable post-abort grace: the one eligibility anchor of the sealed
    /// sweep. An open reservation never carries it.
    abandoned: bool,
}

/// A managed id (reservation, content, manifest, sweep request) is
/// server-derived 64-lowercase hex; the fixture mirrors the wire routes'
/// strict parsing.
fn check_managed_id(value: &str) -> RemoteResult<()> {
    let ok = value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if ok {
        Ok(())
    } else {
        Err(RemoteError::BadRequest("invalid managed id".into()))
    }
}

fn summary_of(r: &ManagedReservation, id: &str) -> ManagedSummary {
    let remaining = (!r.abandoned).then_some(3599);
    ManagedSummary {
        id: id.to_owned(),
        seq: r.seq,
        target: r.target.clone(),
        length: r.length,
        generation: r.generation,
        state: r.state.to_owned(),
        lease: ManagedLease {
            state: if r.abandoned {
                ManagedLeaseState::Abandoned
            } else {
                ManagedLeaseState::Active
            },
            remaining_s: remaining,
        },
        lease_term_s: 3600,
        grace_term_s: 14 * 24 * 3600,
    }
}

impl ManagedStore {
    fn live_for_target(&self, target: &str) -> Option<(&String, &ManagedReservation)> {
        self.reservations
            .iter()
            .find(|(_, r)| r.target == target && r.state != "released")
    }
    /// The reservation ids a committed receipt already reclaimed: their
    /// staging is gone and they never re-enter a fresh seal.
    fn reclaimed_ids(&self) -> std::collections::HashSet<&str> {
        self.receipts
            .values()
            .flat_map(|r| r.entries.iter().map(|e| e.id.as_str()))
            .collect()
    }
    /// The sealed sweep's eligible set: explicitly aborted (released) past
    /// the durable abort grace, never retained, not already reclaimed — in
    /// canonical (ascending id) order.
    fn sweep_entries(&self) -> Vec<ManagedSweepEntry> {
        let reclaimed = self.reclaimed_ids();
        let mut entries: Vec<ManagedSweepEntry> = self
            .reservations
            .iter()
            .filter(|(id, r)| {
                r.abandoned
                    && r.state == "released"
                    && !self.retained.contains_key(&r.target)
                    && !reclaimed.contains(id.as_str())
            })
            .map(|(id, r)| ManagedSweepEntry {
                id: id.clone(),
                generation: r.generation,
                state: r.state.to_owned(),
                length: r.length,
            })
            .collect();
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        entries
    }
    /// The recorded admission of one committed entry, derived from the
    /// entry itself: the append converted exactly this reservation.
    fn admission_of(entry: &ManagedEntry) -> ManagedAdmission {
        ManagedAdmission {
            id: entry.reservation.clone(),
            target: entry.target.clone(),
            length: entry.length,
            generation: entry.generation,
        }
    }
}

/// Clones share the same store, counters, fault schedule and long-poll condition.
#[derive(Default, Clone)]
pub struct MemoryRemote(Arc<(Mutex<State>, Condvar)>);

impl MemoryRemote {
    pub fn new() -> Self {
        Self::default()
    }
    /// Enable the separately advertised revision-3 single-blob ceiling.
    pub fn enable_framed_blobs(&self) {
        self.set_framed_blob_reads(true);
    }
    /// Select whether this fixture advertises `blob_16m_framed`, which lifts the
    /// single-blob ceiling for GET/HEAD and batch routes to the framed maximum.
    pub fn set_framed_blob_reads(&self, enabled: bool) {
        self.lock().framed = enabled;
    }
    /// Whether the framed single-blob ceiling is currently advertised.
    pub fn framed_blob_reads(&self) -> bool {
        self.lock().framed
    }
    pub fn capabilities(&self) -> Vec<String> {
        self.lock().capabilities()
    }
    /// Enable physical v2 GC sweep certification on this in-memory fixture.
    pub fn enable_gc_sweep_v2(&self) {
        self.lock().gc_sweep_v2 = true;
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.0.lock().expect("store mutex poisoned")
    }
    fn call(&self, kind: CallKind) -> RemoteResult<MutexGuard<'_, State>> {
        let mut s = self.lock();
        *s.counts.entry(kind).or_default() += 1;
        if let Some((skip, left, err)) = &mut s.failure {
            if *skip > 0 {
                *skip -= 1;
            } else if *left > 0 {
                *left -= 1;
                return Err(err.clone());
            }
        }
        Ok(s)
    }
    /// Replace the global fault schedule. Failed calls count but have no side effects.
    pub fn fail_after(&self, skip: usize, count: usize, error: RemoteError) {
        self.lock().failure = Some((skip, count, error));
    }
    pub fn call_count(&self, kind: CallKind) -> usize {
        self.lock().counts.get(&kind).copied().unwrap_or(0)
    }
    pub fn store_blob_unchecked(&self, id: BlobId, bytes: Vec<u8>) {
        self.lock().blobs.insert(id, bytes);
    }
    pub fn remove_blob(&self, id: &BlobId) {
        self.lock().blobs.remove(id);
    }
    pub fn blob_ids(&self) -> Vec<BlobId> {
        let mut ids: Vec<_> = self.lock().blobs.keys().copied().collect();
        ids.sort_unstable();
        ids
    }
    /// Test-server path: unlike a Remote client, a server serves its stored bytes as-is.
    pub fn stored_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
        self.call(CallKind::GetBlob)?
            .blobs
            .get(id)
            .cloned()
            .ok_or(RemoteError::NotFound)
    }
    /// Precheck a wire precondition without copying the current header or
    /// spending a dispatch from the fault schedule. Commit still checks atomically.
    #[cfg(feature = "async-fixture")]
    #[doc(hidden)]
    pub fn vault_matches(&self, expected: Option<&str>) -> bool {
        self.lock().headers.last().map(|h| h.etag.as_str()) == expected
    }
    /// Test-server HEAD path: read just the metadata, without cloning the blob.
    pub fn stored_blob_len(&self, id: &BlobId) -> RemoteResult<usize> {
        self.call(CallKind::HasBlob)?
            .blobs
            .get(id)
            .map(Vec::len)
            .ok_or(RemoteError::NotFound)
    }
    /// Test corruption of an existing frame without changing its id or sequence number.
    pub fn store_log_payload_unchecked(&self, seq: u64, bytes: Vec<u8>) -> RemoteResult<()> {
        let i = seq
            .checked_sub(1)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(RemoteError::NotFound)?;
        self.lock()
            .log
            .get_mut(i)
            .ok_or(RemoteError::NotFound)?
            .payload = bytes;
        Ok(())
    }

    // --- Storage extension fixtures (wire contract faithful; single bearer) ---

    /// Advertise capabilities. `None` restores a plain v1 server. The GC mode
    /// is display data: this fixture has no sweep route, like a plan-only server.
    pub fn set_storage_features(&self, features: Option<StorageFeatures>) {
        self.lock().features = features;
    }
    /// The stored checkpoint tuple, for test assertions.
    pub fn checkpoint_slot(&self) -> Option<(String, u64)> {
        self.lock()
            .checkpoint
            .as_ref()
            .map(|c| (c.etag.clone(), c.seq))
    }
    /// Damage the stored checkpoint body without changing its metadata, the
    /// way a disk flip would. The next GET is a server-side integrity failure.
    /// Script the next checkpoint PUT: `store` true means the slot is written
    /// and the reply lost (`err`), false means the PUT fails without storing.
    /// Cleared after one call.
    pub fn script_checkpoint_put_loss(&self, store: bool, err: RemoteError) {
        self.lock().checkpoint_put_loss = Some((store, err));
    }

    /// Serve this slot from `get_checkpoint` regardless of what is stored,
    /// until cleared: simulates another publisher having won the slot.
    pub fn set_checkpoint_view_raw(
        &self,
        bytes: Vec<u8>,
        etag: String,
        seq: u64,
        vault_etag: String,
        prefix: String,
    ) {
        self.lock().checkpoint_view = Some(CheckpointSlot {
            bytes,
            etag,
            seq,
            vault_etag,
            prefix,
        });
    }

    /// Clear a scripted checkpoint view.
    pub fn clear_checkpoint_view(&self) {
        self.lock().checkpoint_view = None;
    }

    pub fn damage_checkpoint(&self, bytes: Vec<u8>) {
        self.lock().checkpoint_damage = Some(bytes);
    }
    /// Rebind the stored tuple to a different header, simulating a rewrap or
    /// a crossed publication after the slot was written.
    pub fn relabel_checkpoint(&self, seq: u64, vault_etag: String) {
        if let Some(slot) = self.lock().checkpoint.as_mut() {
            slot.seq = seq;
            slot.vault_etag = vault_etag;
            slot.bytes = Vec::new();
            slot.etag = blake3::hash(Vec::new().as_slice()).to_hex().to_string();
        }
    }
    fn unix_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    // --- Managed-store fixtures (wire contract §11; single rw bearer) ---

    /// Serve the managed routes. `set_managed_enabled(false)` restores the
    /// legacy refusal: the routes do not exist and answer the bare 404.
    pub fn set_managed_enabled(&self, enabled: bool) {
        self.lock().managed = enabled.then(ManagedStore::default);
    }
    /// Observe every open reservation as abandoned, as a server does after
    /// each one's lease and grace fully elapsed. The wall-clock age gate is
    /// collapsed with it: eligibility is only "open, abandoned, not retained".
    /// Marks every `released` record's durable abort as past the 14-day
    /// post-abort grace, like a server long after the producer's explicit
    /// abort. Only then does the sealed sweep see the work.
    pub fn set_managed_abandoned(&self, abandoned: bool) {
        let mut s = self.lock();
        let store = s.managed.as_mut().expect("managed store enabled");
        for r in store.reservations.values_mut() {
            r.abandoned = abandoned;
        }
    }
    /// The staged bytes of one reservation, for test assertions.
    pub fn managed_staged_bytes(&self, id: &str) -> Option<Vec<u8>> {
        self.lock().managed.as_ref()?.staging.get(id).cloned()
    }
    /// External damage emulation: move one record's generation the way a
    /// hand-edited or foreign record would, outside every protocol route.
    /// Nothing on the wire can move a released record, so drift is only
    /// ever reachable this way.
    pub fn managed_damage_generation(&self, id: &str, generation: u64) {
        let mut s = self.lock();
        let store = s.managed.as_mut().expect("managed store enabled");
        store
            .reservations
            .get_mut(id)
            .expect("known reservation")
            .generation = generation;
    }
    /// The retained bytes of one content id, for test assertions.
    pub fn managed_retained_bytes(&self, target: &str) -> Option<Vec<u8>> {
        self.lock().managed.as_ref()?.retained.get(target).cloned()
    }
    /// The live (never released) reservation holding `target`, for the
    /// fixture's 201/200 replay statuses.
    pub fn managed_live_target(&self, target: &str) -> Option<String> {
        let s = self.lock();
        let store = s.managed.as_ref()?;
        store.live_for_target(target).map(|(id, _)| id.clone())
    }
    /// The current state of one reservation, for the fixture's replay
    /// statuses. `None` when the store is disabled or the id is unknown.
    pub fn managed_reservation_state(&self, id: &str) -> Option<String> {
        let s = self.lock();
        let store = s.managed.as_ref()?;
        store.reservations.get(id).map(|r| r.state.to_owned())
    }
    /// The request id of the committed receipt for one sealed manifest.
    pub fn managed_receipt_request(&self, manifest: &str) -> Option<String> {
        let s = self.lock();
        let store = s.managed.as_ref()?;
        store.receipts.get(manifest).map(|r| r.request.clone())
    }
    fn status_after_seal(s: &State, plan: &str) -> GcStatus {
        let p = s.gc_plans.get(plan).expect("plan checked by caller");
        Self::gc_status_of(p, s)
    }
    fn gc_plan_etag(plan: &GcPlan, status: &GcStatus) -> String {
        let mut h = blake3::Hasher::new();
        h.update(b"ssync/gc-status-etag/1\0");
        h.update(plan.plan.as_bytes());
        h.update(b"\0");
        h.update(status.state.as_bytes());
        h.update(&status.epoch.to_be_bytes());
        if let Some(d) = &status.manifest_digest {
            h.update(d.as_bytes());
        }
        if let Some(sw) = &plan.swept {
            h.update(sw.request_id.as_bytes());
            h.update(&sw.reclaimed_ids.to_be_bytes());
            h.update(&sw.reclaimed_bytes.to_be_bytes());
        }
        h.finalize().to_hex().to_string()
    }
    fn gc_status_of(plan: &GcPlan, s: &State) -> GcStatus {
        match &plan.sealed {
            None => GcStatus {
                plan: plan.plan.clone(),
                state: "collecting".into(),
                head: plan.head,
                epoch: plan.epoch,
                marked_ids: plan.pages.values().map(|p| p.len() as u64).sum(),
                candidate_ids: None,
                candidate_bytes: None,
                sweepable: false,
                reason: None,
                not_before: None,
                expires_at: Some(plan.expires_at),
                manifest_digest: None,
            },
            Some(seal) => {
                if plan.swept.is_some() {
                    return GcStatus {
                        plan: plan.plan.clone(),
                        state: "done".into(),
                        head: plan.head,
                        epoch: plan.epoch,
                        marked_ids: seal.ids,
                        candidate_ids: Some(0),
                        candidate_bytes: Some(0),
                        sweepable: false,
                        reason: Some("done".into()),
                        not_before: None,
                        expires_at: Some(seal.sealed_at + 14 * 86400),
                        manifest_digest: Some(seal.digest.clone()),
                    };
                }
                let mut union: Vec<BlobId> = plan.pages.values().flatten().copied().collect();
                union.sort_unstable();
                union.dedup();
                let candidates: Vec<&BlobId> = s
                    .blobs
                    .keys()
                    .filter(|id| union.binary_search(id).is_err())
                    .collect();
                let head_moved = plan.head != s.log.len() as u64
                    || !s
                        .headers
                        .last()
                        .is_some_and(|h| h.etag == plan.vault_etag);
                let sweep_feature = s
                    .features
                    .is_some_and(|f| f.gc == Some(GcMode::Sweep));
                let (state, sweepable, reason) = if head_moved {
                    ("stale".into(), false, Some("stale".into()))
                } else if !s.gc_sweep_v2 {
                    ("report".into(), false, Some("legacy_v1".into()))
                } else if !sweep_feature {
                    ("report".into(), false, Some("sweep_disabled".into()))
                } else if plan.coverage != "history-and-reservations" {
                    ("report".into(), false, Some("unsafe_coverage".into()))
                } else {
                    ("report".into(), true, None)
                };
                GcStatus {
                    plan: plan.plan.clone(),
                    state,
                    head: plan.head,
                    epoch: plan.epoch,
                    marked_ids: seal.ids,
                    candidate_ids: Some(candidates.len() as u64),
                    candidate_bytes: Some(
                        candidates.iter().map(|id| s.blobs[*id].len() as u64).sum(),
                    ),
                    sweepable,
                    reason,
                    not_before: None,
                    expires_at: Some(seal.sealed_at + 14 * 86400),
                    manifest_digest: Some(seal.digest.clone()),
                }
            }
        }
    }
    /// Test-server path: serve frames as stored, including injected corruption.
    #[cfg(feature = "async-fixture")]
    #[doc(hidden)]
    pub fn stored_log_page(&self, after: u64, limit: u32, max_bytes: u64) -> RemoteResult<LogPage> {
        self.page(after, limit, max_bytes, false)
    }
    fn page(
        &self,
        after: u64,
        limit: u32,
        max_bytes: u64,
        check_records: bool,
    ) -> RemoteResult<LogPage> {
        let s = self.call(CallKind::ReadLog)?;
        check_page(limit, max_bytes)?;
        let mut entries = Vec::new();
        let mut total = 0;
        for entry in s
            .log
            .iter()
            .skip(usize::try_from(after).unwrap_or(usize::MAX))
            .take(limit as usize)
        {
            let len = entry.payload.len();
            total += len as u64;
            if !entries.is_empty() && total > max_bytes {
                break;
            }
            if check_records && !(1..=MAX_RECORD_BYTES).contains(&len) {
                return Err(RemoteError::Protocol("invalid frame size".into()));
            }
            entries.push(entry.clone());
        }
        Ok(LogPage {
            entries,
            head_seq: s.log.len() as u64,
        })
    }
    /// Test-server path: a wait owned by the connection future, not a blocking
    /// thread that remains alive after teardown. Subscribe under the append lock.
    #[cfg(feature = "async-fixture")]
    #[doc(hidden)]
    pub async fn wait_log_async(&self, after: u64, timeout_s: u32) -> RemoteResult<u64> {
        let mut heads = {
            let s = self.call(CallKind::WaitLog)?;
            check_timeout(timeout_s)?;
            let head = s.log.len() as u64;
            if head > after || timeout_s == 0 {
                return Ok(head);
            }
            s.head_changes.subscribe()
        };
        if let Ok(head) = tokio::time::timeout(
            Duration::from_secs(timeout_s.into()),
            heads.wait_for(|&n| n > after),
        )
        .await
        {
            return Ok(*head.expect("store outlives wait"));
        }
        Ok(*heads.borrow())
    }
    /// Atomically distinguish new and replayed appends (HTTP 201 vs 200).
    pub fn append_with_outcome(
        &self,
        id: &RecordId,
        bytes: &[u8],
        expect: Option<u64>,
    ) -> RemoteResult<(u64, PutOutcome)> {
        let mut s = self.call(CallKind::AppendLog)?;
        check_size(bytes.len(), MAX_RECORD_BYTES)?;
        if s.headers.is_empty() {
            return Err(RemoteError::NotFound);
        }
        if let Some(&i) = s.by_id.get(id) {
            let entry = &s.log[i];
            return if entry.payload == bytes {
                Ok((entry.seq, PutOutcome::AlreadyPresent))
            } else {
                Err(RemoteError::RecordIdConflict)
            };
        }
        let i = s.log.len();
        let head = i as u64;
        if expect.is_some_and(|v| v != head) {
            return Err(RemoteError::HeadMismatch { head });
        }
        let seq = head + 1;
        s.log.push(LogEntry {
            seq,
            record_id: *id,
            payload: bytes.to_vec(),
        });
        s.by_id.insert(*id, i);
        #[cfg(feature = "async-fixture")]
        s.head_changes.send_replace(seq);
        self.0.1.notify_all();
        Ok((seq, PutOutcome::Created))
    }
}

fn valid_blob_metadata(bytes: &[u8], max: usize) -> RemoteResult<()> {
    check_size(bytes.len(), max).map_err(|_| RemoteError::Protocol("invalid blob metadata".into()))
}

fn header(bytes: &[u8]) -> VaultHeader {
    VaultHeader {
        bytes: bytes.to_vec(),
        etag: blake3::hash(bytes).to_hex().to_string(),
    }
}

impl State {
    fn max_blob(&self) -> usize {
        if self.framed {
            MAX_BLOB_BYTES_FRAMED
        } else {
            MAX_BLOB_BYTES
        }
    }
    fn capabilities(&self) -> Vec<String> {
        let mut caps = vec!["batch_blobs".into(), "fetch_batch".into()];
        if self.framed {
            caps.push("blob_16m_framed".into());
        }
        if let Some(features) = self.features {
            if features.checkpoint {
                caps.push("checkpoint".into());
            }
            if features.gc.is_some() {
                caps.push("gc".into());
            }
        }
        caps
    }
}
impl Remote for MemoryRemote {
    fn health(&self) -> RemoteResult<ServerHealth> {
        let s = self.call(CallKind::Health)?;
        Ok(ServerHealth {
            status: "ok".into(),
            protocol: 1,
            protocol_revision: Some(3),
            capabilities: s.capabilities(),
            live: None,
        })
    }
    fn put_blobs_batch(&self, blobs: &[(BlobId, &[u8])]) -> RemoteResult<BatchPutResult> {
        upload_size(blobs, MAX_BLOB_BYTES_FRAMED)?;
        let mut s = self.call(CallKind::BatchPut)?;
        for (id, b) in blobs {
            check_size(b.len(), s.max_blob())?;
            check_hash(id, b)?;
            if let Some(old) = s.blobs.get(id) {
                check_hash(id, old)?;
            }
        }
        let mut result = BatchPutResult {
            created: 0,
            existing: 0,
            bytes_stored: 0,
        };
        for &(id, b) in blobs {
            match s.blobs.entry(id) {
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(b.to_vec());
                    result.created += 1;
                    result.bytes_stored += b.len() as u64;
                }
                _ => result.existing += 1,
            }
        }
        Ok(result)
    }
    fn fetch_blobs_batch(&self, ids: &[BlobId]) -> RemoteResult<BatchFetchResult> {
        if ids.len() > MAX_BATCH_FETCH_IDS {
            return Err(RemoteError::TooLarge);
        }
        let mut items = Vec::with_capacity(ids.len());
        let mut size = 0;
        if !ids.is_empty() {
            let s = self.call(CallKind::BatchFetch)?;
            for &id in ids {
                let bytes = s.blobs.get(&id);
                if let Some(b) = bytes {
                    valid_blob_metadata(b, MAX_BLOB_BYTES_FRAMED)?;
                }
                size += BATCH_FETCH_FRAME_BYTES + bytes.map_or(0, Vec::len);
                if size > MAX_BATCH_FETCH_RESPONSE_BYTES {
                    break;
                }
                if let Some(b) = bytes {
                    check_hash(&id, b)?;
                }
                items.push(BatchFetchItem {
                    id,
                    bytes: bytes.cloned(),
                });
            }
        }
        Ok(BatchFetchResult {
            truncated: items.len() < ids.len(),
            items,
        })
    }

    fn stats(&self) -> RemoteResult<ServerStats> {
        let s = self.call(CallKind::Stats)?;
        Ok(ServerStats {
            protocol_revision: Some(3),
            capabilities: s.capabilities(),
            ops: None,
            waiting_polls: Some(0),
            protocol: 1,
            server_version: env!("CARGO_PKG_VERSION").into(),
            vault_initialized: !s.headers.is_empty(),
            blob_count: s.blobs.len() as u64,
            blob_bytes: s.blobs.values().map(|v| v.len() as u64).sum(),
            log_head: s.log.len() as u64,
            log_bytes: s.log.iter().map(|e| e.payload.len() as u64).sum(),
            disk_free_bytes: None,
            disk_total_bytes: None,
            disk_warning: None,
            last_scrub_ms: None,
            scrub_corrupt_count: None,
            quota_bytes: None,
            used_bytes: None,
        })
    }
    fn put_blob(&self, id: &BlobId, bytes: &[u8]) -> RemoteResult<PutOutcome> {
        let mut s = self.call(CallKind::PutBlob)?;
        check_blob(id, bytes, s.max_blob())?;
        match s.blobs.entry(*id) {
            std::collections::hash_map::Entry::Occupied(_) => Ok(PutOutcome::AlreadyPresent),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(bytes.to_vec());
                Ok(PutOutcome::Created)
            }
        }
    }
    fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>> {
        let bytes = {
            let state = self.call(CallKind::GetBlob)?;
            let stored = state.blobs.get(id).ok_or(RemoteError::NotFound)?;
            valid_blob_metadata(stored, state.max_blob())?;
            stored.clone()
        };
        check_download_hash(id, &bytes)?;
        Ok(bytes)
    }
    fn has_blob(&self, id: &BlobId) -> RemoteResult<bool> {
        let state = self.call(CallKind::HasBlob)?;
        match state.blobs.get(id) {
            None => Ok(false),
            Some(b) => valid_blob_metadata(b, state.max_blob()).map(|()| true),
        }
    }
    fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>> {
        let s = self.call(CallKind::MissingBlobs)?;
        Ok(ids
            .iter()
            .filter(|id| !s.blobs.contains_key(*id))
            .copied()
            .collect())
    }
    fn get_vault(&self) -> RemoteResult<Option<VaultHeader>> {
        Ok(self.call(CallKind::GetVault)?.headers.last().cloned())
    }
    fn create_vault(&self, bytes: &[u8]) -> RemoteResult<()> {
        let mut s = self.call(CallKind::CreateVault)?;
        check_size(bytes.len(), MAX_VAULT_HEADER_BYTES)?;
        if !s.headers.is_empty() {
            return Err(RemoteError::PreconditionFailed);
        }
        s.headers.push(header(bytes));
        Ok(())
    }
    fn replace_vault(&self, bytes: &[u8], etag: &str) -> RemoteResult<()> {
        let mut s = self.call(CallKind::ReplaceVault)?;
        check_size(bytes.len(), MAX_VAULT_HEADER_BYTES)?;
        check_etag(etag)?;
        if !s.headers.last().is_some_and(|h| h.etag == etag) {
            return Err(RemoteError::PreconditionFailed);
        }
        s.headers.push(header(bytes));
        Ok(())
    }
    fn append_log(&self, id: &RecordId, bytes: &[u8], expect: Option<u64>) -> RemoteResult<u64> {
        Ok(self.append_with_outcome(id, bytes, expect)?.0)
    }
    fn read_log(&self, after: u64, limit: u32, max_bytes: u64) -> RemoteResult<LogPage> {
        self.page(after, limit, max_bytes, true)
    }
    fn log_head(&self) -> RemoteResult<u64> {
        Ok(self.call(CallKind::LogHead)?.log.len() as u64)
    }
    fn wait_log(&self, after: u64, timeout_s: u32) -> RemoteResult<u64> {
        let s = self.call(CallKind::WaitLog)?;
        check_timeout(timeout_s)?;
        let (s, _) = self
            .0
            .1
            .wait_timeout_while(s, Duration::from_secs(timeout_s.into()), |s| {
                s.log.len() as u64 <= after
            })
            .expect("store mutex poisoned");
        Ok(s.log.len() as u64)
    }
    fn storage_features(&self) -> RemoteResult<StorageFeatures> {
        let s = self.call(CallKind::Features)?;
        s.features.ok_or(RemoteError::NotFound)
    }
    fn get_checkpoint(&self) -> RemoteResult<Option<CheckpointTuple>> {
        if let Some(view) = self.lock().checkpoint_view.clone() {
            return Ok(Some(CheckpointTuple {
                bytes: view.bytes,
                etag: view.etag,
                seq: view.seq,
                vault_etag: view.vault_etag,
                prefix: {
                    let raw: [u8; 32] = hex::decode(&view.prefix).unwrap().try_into().unwrap();
                    raw
                },
            }));
        }

        let s = self.call(CallKind::GetCheckpoint)?;
        if !s.features.is_some_and(|f| f.checkpoint) {
            return Err(RemoteError::NotFound);
        }
        let Some(slot) = &s.checkpoint else {
            return Ok(None);
        };
        // The server reads back and verifies the stored tuple before serving;
        // damaged bytes are a server failure, never an unchecked representation.
        let body = s.checkpoint_damage.as_ref().unwrap_or(&slot.bytes);
        if blake3::hash(body).to_hex().as_str() != slot.etag {
            return Err(RemoteError::Network("checkpoint integrity".into()));
        }
        Ok(Some(CheckpointTuple {
            etag: slot.etag.clone(),
            seq: slot.seq,
            vault_etag: slot.vault_etag.clone(),
            prefix: hex::decode(&slot.prefix)
                .ok()
                .and_then(|v| <[u8; 32]>::try_from(v).ok())
                .ok_or_else(|| RemoteError::Protocol("invalid stored prefix".into()))?,
            bytes: body.clone(),
        }))
    }
    fn put_checkpoint(
        &self,
        bytes: &[u8],
        seq: u64,
        vault_etag: &str,
        prefix_hex: &str,
        replace: Option<&str>,
    ) -> RemoteResult<String> {
        let mut s = self.call(CallKind::PutCheckpoint)?;
        check_size(bytes.len(), MAX_CHECKPOINT_BYTES)?;
        check_etag(vault_etag)?;
        if !s.features.is_some_and(|f| f.checkpoint) {
            return Err(RemoteError::NotFound);
        }
        if seq == 0 {
            return Err(RemoteError::BadRequest(
                "invalid checkpoint sequence".into(),
            ));
        }
        let current = s.headers.last().map(|h| h.etag.clone());
        if current.as_deref() != Some(vault_etag) {
            return Err(RemoteError::PreconditionFailed);
        }
        let etag = blake3::hash(bytes).to_hex().to_string();
        match (&s.checkpoint, replace) {
            (Some(_), None) => return Err(RemoteError::PreconditionFailed),
            (None, Some(_)) => return Err(RemoteError::PreconditionFailed),
            (Some(slot), Some(if_match)) => {
                if slot.etag != if_match {
                    return Err(RemoteError::PreconditionFailed);
                }
                if seq < slot.seq {
                    return Err(RemoteError::PreconditionFailed);
                }
                // Metadata is immutable for a given ciphertext.
                if slot.etag == etag
                    && (slot.seq != seq
                        || slot.vault_etag != vault_etag
                        || slot.prefix != prefix_hex)
                {
                    return Err(RemoteError::PreconditionFailed);
                }
            }
            (None, None) => {}
        }
        if let Some((store, err)) = s.checkpoint_put_loss.take() {
            if store {
                s.checkpoint_damage = None;
                s.checkpoint = Some(CheckpointSlot {
                    bytes: bytes.to_vec(),
                    etag,
                    seq,
                    vault_etag: vault_etag.to_owned(),
                    prefix: prefix_hex.to_owned(),
                });
            }
            return Err(err);
        }
        s.checkpoint_damage = None;
        s.checkpoint = Some(CheckpointSlot {
            bytes: bytes.to_vec(),
            etag,
            seq,
            vault_etag: vault_etag.to_owned(),
            prefix: prefix_hex.to_owned(),
        });
        Ok(s.checkpoint.as_ref().expect("just stored").etag.clone())
    }
    fn gc_create_plan(
        &self,
        request_id: &str,
        head: u64,
        vault_etag: &str,
        coverage: &str,
    ) -> RemoteResult<GcPlanStarted> {
        let mut s = self.call(CallKind::GcCreate)?;
        crate::check_plan_id(request_id)?;
        check_etag(vault_etag)?;
        if s.features.is_none() {
            return Err(RemoteError::NotFound);
        }
        let actual_head = s.log.len() as u64;
        if head != actual_head {
            return Err(RemoteError::HeadMismatch { head: actual_head });
        }
        if !s.headers.last().is_some_and(|h| h.etag == vault_etag) {
            return Err(RemoteError::PreconditionFailed);
        }
        if !matches!(coverage, "current-only" | "history-and-reservations") {
            return Err(RemoteError::BadRequest("invalid coverage".into()));
        }
        if let Some(plan) = s
            .gc_plans
            .values()
            .find(|p| p.request_id == request_id && p.sealed.is_none())
        {
            // The request id is an identity, not a handle: the same id with
            // different parameters names a different plan and is a conflict.
            if plan.coverage != coverage || plan.head != head || plan.vault_etag != vault_etag {
                return Err(RemoteError::Conflict("request_conflict".into()));
            }
            return Ok(GcPlanStarted {
                plan: plan.plan.clone(),
                state: "collecting".into(),
                epoch: plan.epoch,
                expires_at: plan.expires_at,
            });
        }
        if s.gc_plans
            .values()
            .any(|p| p.sealed.is_none() && p.expires_at > Self::unix_now())
        {
            return Err(RemoteError::Conflict("busy".into()));
        }
        s.gc_epoch += 1;
        let plan_id = hex::encode(&blake3::hash(request_id.as_bytes()).as_bytes()[..16]);
        let plan = GcPlan {
            plan: plan_id.clone(),
            request_id: request_id.to_owned(),
            head,
            vault_etag: vault_etag.to_owned(),
            coverage: coverage.to_owned(),
            epoch: s.gc_epoch,
            expires_at: Self::unix_now() + 24 * 3600,
            sealed: None,
            swept: None,
            pages: Default::default(),
        };
        s.gc_plans.insert(plan_id.clone(), plan);
        Ok(GcPlanStarted {
            plan: plan_id,
            state: "collecting".into(),
            epoch: s.gc_epoch,
            expires_at: Self::unix_now() + 24 * 3600,
        })
    }
    fn gc_put_marks(&self, plan: &str, page: u64, ids: &[BlobId]) -> RemoteResult<()> {
        let mut s = self.call(CallKind::GcMarks)?;
        crate::check_plan_id(plan)?;
        if !(1..=MAX_GC_MARK_IDS).contains(&ids.len()) {
            return Err(RemoteError::BadRequest("invalid marks page".into()));
        }
        if ids.windows(2).any(|w| w[0] >= w[1]) {
            return Err(RemoteError::BadRequest("marks not increasing".into()));
        }
        let p = s.gc_plans.get_mut(plan).ok_or(RemoteError::NotFound)?;
        if p.sealed.is_some() {
            return Err(RemoteError::Conflict("page_conflict".into()));
        }
        match p.pages.get(&page) {
            Some(existing) if existing == ids => Ok(()),
            Some(_) => Err(RemoteError::Conflict("page_conflict".into())),
            None if page != p.pages.len() as u64 => {
                Err(RemoteError::Conflict("page_conflict".into()))
            }
            None => {
                p.pages.insert(page, ids.to_vec());
                Ok(())
            }
        }
    }
    fn gc_seal_plan(
        &self,
        plan: &str,
        pages: u64,
        ids: u64,
        digest_hex: &str,
    ) -> RemoteResult<GcStatus> {
        let mut s = self.call(CallKind::GcSeal)?;
        crate::check_plan_id(plan)?;
        check_etag(digest_hex)?;
        let p = s.gc_plans.get_mut(plan).ok_or(RemoteError::NotFound)?;
        let marked: Vec<u64> = p.pages.values().map(|v| v.len() as u64).collect();
        if let Some(seal) = &p.sealed {
            if (seal.pages, seal.ids, seal.digest.as_str()) == (pages, ids, digest_hex) {
                return Ok(Self::status_after_seal(&s, plan));
            }
            return Err(RemoteError::Conflict("page_conflict".into()));
        }
        if marked.iter().sum::<u64>() != ids || marked.len() as u64 != pages {
            return Err(RemoteError::BadRequest("seal does not match marks".into()));
        }
        let mut digest = blake3::Hasher::new();
        for id in p.pages.values().flatten() {
            digest.update(id);
        }
        if digest.finalize().to_hex().as_str() != digest_hex {
            return Err(RemoteError::BadRequest("seal digest mismatch".into()));
        }
        p.sealed = Some(GcSeal {
            pages,
            ids,
            digest: digest_hex.to_owned(),
            sealed_at: Self::unix_now(),
        });
        Ok(Self::status_after_seal(&s, plan))
    }
    fn gc_plan_status(&self, plan: &str) -> RemoteResult<GcStatus> {
        let s = self.call(CallKind::GcStatus)?;
        let p = s.gc_plans.get(plan).ok_or(RemoteError::NotFound)?;
        Ok(Self::gc_status_of(p, &s))
    }
    fn gc_plan_status_with_etag(&self, plan: &str) -> RemoteResult<(GcStatus, String)> {
        let s = self.call(CallKind::GcStatus)?;
        crate::check_plan_id(plan)?;
        let p = s.gc_plans.get(plan).ok_or(RemoteError::NotFound)?;
        let status = Self::gc_status_of(p, &s);
        let etag = Self::gc_plan_etag(p, &status);
        Ok((status, etag))
    }
    fn gc_sweep_plan(
        &self,
        plan: &str,
        if_match_etag: &str,
        manifest_digest: &str,
        request_id: &str,
    ) -> RemoteResult<GcSweepReceipt> {
        let mut s = self.call(CallKind::GcSweep)?;
        crate::check_plan_id(plan)?;
        crate::check_plan_id(request_id)?;
        check_etag(if_match_etag)?;
        check_etag(manifest_digest)?;
        if s.features.is_none() {
            return Err(RemoteError::NotFound);
        }
        if !s.gc_sweep_v2
            || !s
                .features
                .is_some_and(|f| f.gc == Some(GcMode::Sweep))
        {
            return Err(RemoteError::Conflict("sweep_disabled".into()));
        }
        let p_snapshot = s.gc_plans.get(plan).cloned().ok_or(RemoteError::NotFound)?;
        if let Some(prev) = &p_snapshot.swept {
            if prev.request_id == request_id && prev.if_match_etag == if_match_etag {
                let status = Self::gc_status_of(&p_snapshot, &s);
                let etag = Self::gc_plan_etag(&p_snapshot, &status);
                return Ok(GcSweepReceipt {
                    status,
                    etag,
                    reclaimed_ids: prev.reclaimed_ids,
                    reclaimed_bytes: prev.reclaimed_bytes,
                });
            }
            return Err(RemoteError::Conflict("request_conflict".into()));
        }
        let status_now = Self::gc_status_of(&p_snapshot, &s);
        let expected_etag = Self::gc_plan_etag(&p_snapshot, &status_now);
        if if_match_etag != expected_etag {
            return Err(RemoteError::PreconditionFailed);
        }
        let Some(seal) = &p_snapshot.sealed else {
            return Err(RemoteError::Conflict("incomplete".into()));
        };
        if seal.digest != manifest_digest {
            return Err(RemoteError::Conflict("stale".into()));
        }
        if status_now.state == "stale" {
            return Err(RemoteError::Conflict("stale".into()));
        }
        if p_snapshot.coverage != "history-and-reservations" {
            return Err(RemoteError::Conflict("unsafe_coverage".into()));
        }
        let mut union: Vec<BlobId> = p_snapshot.pages.values().flatten().copied().collect();
        union.sort_unstable();
        union.dedup();
        let to_remove: Vec<BlobId> = s
            .blobs
            .keys()
            .filter(|id| union.binary_search(id).is_err())
            .copied()
            .collect();
        let mut reclaimed_bytes = 0u64;
        for id in &to_remove {
            if let Some(bytes) = s.blobs.remove(id) {
                reclaimed_bytes += bytes.len() as u64;
            }
        }
        let reclaimed_ids = to_remove.len() as u64;
        let p_mut = s.gc_plans.get_mut(plan).expect("checked plan exists");
        p_mut.swept = Some(GcSwept {
            request_id: request_id.to_owned(),
            if_match_etag: if_match_etag.to_owned(),
            reclaimed_ids,
            reclaimed_bytes,
        });
        let p_done = s.gc_plans.get(plan).expect("checked plan exists");
        let done_status = Self::gc_status_of(p_done, &s);
        let done_etag = Self::gc_plan_etag(p_done, &done_status);
        Ok(GcSweepReceipt {
            status: done_status,
            etag: done_etag,
            reclaimed_ids,
            reclaimed_bytes,
        })
    }
    fn gc_candidates(
        &self,
        plan: &str,
        after: Option<&str>,
        limit: u32,
    ) -> RemoteResult<GcCandidatesPage> {
        let s = self.call(CallKind::GcCandidates)?;
        crate::check_plan_id(plan)?;
        if !(1..=MAX_GC_CANDIDATE_LIMIT).contains(&limit) {
            return Err(RemoteError::BadRequest("invalid candidates limit".into()));
        }
        let p = s.gc_plans.get(plan).ok_or(RemoteError::NotFound)?;
        if p.sealed.is_none() {
            return Err(RemoteError::BadRequest("plan is not sealed".into()));
        }
        let status = Self::gc_status_of(p, &s);
        let _ = status;
        let mut union: Vec<BlobId> = p.pages.values().flatten().copied().collect();
        union.sort_unstable();
        union.dedup();
        let mut candidates: Vec<(String, u64)> = s
            .blobs
            .iter()
            .filter(|(id, _)| union.binary_search(id).is_err())
            .map(|(id, b)| (hex::encode(*id), b.len() as u64))
            .collect();
        candidates.sort();
        if let Some(after) = after {
            candidates.retain(|(id, _)| id.as_str() > after);
        }
        let items: Vec<_> = candidates.into_iter().take(limit as usize).collect();
        let next = items.last().map(|(id, _)| id.clone());
        Ok(GcCandidatesPage { items, next })
    }

    fn managed_reserve(&self, target: &str, length: u64) -> RemoteResult<ManagedSummary> {
        let mut s = self.call(CallKind::ManagedReserve)?;
        let store = s.managed.as_mut().ok_or(RemoteError::NotFound)?;
        check_managed_id(target)?;
        if !(1..=MAX_MANAGED_CONTENT as u64).contains(&length) {
            return Err(RemoteError::TooLarge);
        }
        if let Some((id, r)) = store.live_for_target(target) {
            if r.length != length {
                return Err(RemoteError::Conflict("target_taken".into()));
            }
            // Lost-reply replay: the same content id with the same length.
            let id = id.clone();
            let summary = summary_of(r, &id);
            return Ok(summary);
        }
        if store.retained.contains_key(target) {
            return Err(RemoteError::Conflict("target_taken".into()));
        }
        store.next_seq += 1;
        let id = hex::encode(
            blake3::hash(format!("reservation/{}/{}", store.next_seq, target).as_bytes())
                .as_bytes(),
        );
        let r = ManagedReservation {
            seq: store.next_seq,
            target: target.to_owned(),
            length,
            generation: 1,
            state: "reserved",
            abandoned: false,
        };
        let summary = summary_of(&r, &id);
        store.reservations.insert(id, r);
        Ok(summary)
    }

    fn managed_reservation(&self, id: &str) -> RemoteResult<ManagedSummary> {
        let s = self.call(CallKind::ManagedStatus)?;
        let store = s.managed.as_ref().ok_or(RemoteError::NotFound)?;
        check_managed_id(id)?;
        let r = store
            .reservations
            .get(id)
            .ok_or_else(|| RemoteError::Absent("unknown_reservation".into()))?;
        Ok(summary_of(r, id))
    }

    fn managed_stage(
        &self,
        id: &str,
        generation: u64,
        bytes: &[u8],
    ) -> RemoteResult<ManagedSummary> {
        let mut s = self.call(CallKind::ManagedStage)?;
        let store = s.managed.as_mut().ok_or(RemoteError::NotFound)?;
        check_managed_id(id)?;
        let r = store
            .reservations
            .get_mut(id)
            .ok_or_else(|| RemoteError::Absent("unknown_reservation".into()))?;
        if bytes.len() as u64 != r.length {
            return Err(RemoteError::Conflict("length_mismatch".into()));
        }
        let target = hex::encode(blake3::hash(bytes).as_bytes());
        if target != r.target {
            return Err(RemoteError::HashMismatch);
        }
        if r.state == "staged" || r.state == "admitted" {
            // Content-addressed replay: the same bytes answer the durable
            // summary and stage nothing again, whatever generation arrived.
            let summary = summary_of(r, id);
            return Ok(summary);
        }
        if r.generation != generation {
            return Err(RemoteError::Conflict("generation_stale".into()));
        }
        store.staging.insert(id.to_owned(), bytes.to_vec());
        r.state = "staged";
        r.generation += 1;
        let summary = summary_of(r, id);
        Ok(summary)
    }

    fn managed_renew(&self, id: &str, generation: u64) -> RemoteResult<ManagedSummary> {
        let mut s = self.call(CallKind::ManagedRenew)?;
        let store = s.managed.as_mut().ok_or(RemoteError::NotFound)?;
        check_managed_id(id)?;
        let r = store
            .reservations
            .get_mut(id)
            .ok_or_else(|| RemoteError::Absent("unknown_reservation".into()))?;
        if r.state == "admitted" || r.state == "released" {
            return Err(RemoteError::Conflict("wrong_state".into()));
        }
        if r.generation != generation {
            return Err(RemoteError::Conflict("generation_stale".into()));
        }
        r.generation += 1;
        r.abandoned = false;
        let summary = summary_of(r, id);
        Ok(summary)
    }

    fn managed_admit(&self, id: &str, generation: u64) -> RemoteResult<ManagedAdmission> {
        let mut s = self.call(CallKind::ManagedAdmit)?;
        let store = s.managed.as_mut().ok_or(RemoteError::NotFound)?;
        check_managed_id(id)?;
        let admitted = {
            let r = store
                .reservations
                .get_mut(id)
                .ok_or_else(|| RemoteError::Absent("unknown_reservation".into()))?;
            if r.state == "admitted" {
                // The recorded outcome is a durable fact; a replay answers it
                // regardless of generation and changes nothing.
                ManagedAdmission {
                    id: id.to_owned(),
                    target: r.target.clone(),
                    length: r.length,
                    generation: r.generation,
                }
            } else {
                if r.state != "staged" {
                    return Err(RemoteError::Conflict("wrong_state".into()));
                }
                if r.generation != generation {
                    return Err(RemoteError::Conflict("generation_stale".into()));
                }
                let bytes = store.staging.get(id).expect("staged reservation").clone();
                if hex::encode(blake3::hash(&bytes).as_bytes()) != r.target {
                    return Err(RemoteError::HashMismatch);
                }
                if store
                    .retained
                    .get(&r.target)
                    .is_some_and(|kept| kept.as_slice() != bytes.as_slice())
                {
                    return Err(RemoteError::Conflict("retained_conflict".into()));
                }
                store.retained.insert(r.target.clone(), bytes);
                store.staging.remove(id);
                r.state = "admitted";
                r.generation += 1;
                ManagedAdmission {
                    id: id.to_owned(),
                    target: r.target.clone(),
                    length: r.length,
                    generation: r.generation,
                }
            }
        };
        Ok(admitted)
    }

    fn managed_abort(&self, id: &str, generation: u64) -> RemoteResult<ManagedSummary> {
        let mut s = self.call(CallKind::ManagedAbort)?;
        let store = s.managed.as_mut().ok_or(RemoteError::NotFound)?;
        check_managed_id(id)?;
        if generation == 0 {
            return Err(RemoteError::BadRequest("invalid generation".into()));
        }
        let r = store
            .reservations
            .get_mut(id)
            .ok_or_else(|| RemoteError::Absent("unknown_reservation".into()))?;
        if r.state == "released" {
            // The recorded outcome is a durable immutable fact: a replay —
            // including one that arrives after a lost reply, carrying any
            // generation — answers the recorded summary and changes nothing.
            return Ok(summary_of(r, id));
        }
        if r.state == "admitted" {
            return Err(RemoteError::Conflict("wrong_state".into()));
        }
        if r.generation != generation {
            return Err(RemoteError::Conflict("generation_stale".into()));
        }
        r.state = "released";
        r.generation += 1;
        // The staged bytes stay in place: the abort frees the content id,
        // not the storage. Physical reclamation is the reviewed sweep's
        // decision after the durable post-abort grace.
        let summary = summary_of(r, id);
        Ok(summary)
    }

    fn managed_append(
        &self,
        request: &str,
        reservation: &str,
        generation: u64,
        frame: &[u8],
    ) -> RemoteResult<ManagedAppended> {
        let mut s = self.call(CallKind::ManagedAppend)?;
        let store = s.managed.as_mut().ok_or(RemoteError::NotFound)?;
        check_managed_id(request)?;
        check_managed_id(reservation)?;
        if generation == 0 {
            return Err(RemoteError::BadRequest("invalid generation".into()));
        }
        if frame.is_empty() || frame.len() > MAX_MANAGED_FRAME {
            return Err(RemoteError::TooLarge);
        }
        // A committed request id is a durable immutable fact: the identical
        // replay answers the recorded outcome; any other reuse of the id is
        // a conflict. No generation or state check applies to the replay.
        if let Some(&seq) = store.requests.get(request) {
            let entry = &store.log[(seq - 1) as usize];
            if entry.header.reservation == reservation && entry.frame == frame {
                return Ok(ManagedAppended {
                    created: false,
                    entry: entry.header.clone(),
                    admission: ManagedStore::admission_of(&entry.header),
                });
            }
            return Err(RemoteError::Conflict("request_conflict".into()));
        }
        if store.log.len() as u64 == MAX_MANAGED_LOG_ENTRIES {
            // The bounded log fails new appends closed and preserves every
            // existing entry.
            return Err(RemoteError::Conflict("log_full".into()));
        }
        let r = store
            .reservations
            .get_mut(reservation)
            .ok_or_else(|| RemoteError::Absent("unknown_reservation".into()))?;
        if r.state != "staged" {
            return Err(RemoteError::Conflict("wrong_state".into()));
        }
        if r.generation != generation {
            return Err(RemoteError::Conflict("generation_stale".into()));
        }
        let bytes = store
            .staging
            .get(reservation)
            .expect("staged reservation")
            .clone();
        let target = hex::encode(blake3::hash(&bytes).as_bytes());
        if target != r.target {
            return Err(RemoteError::HashMismatch);
        }
        if store
            .retained
            .get(&r.target)
            .is_some_and(|kept| kept.as_slice() != bytes.as_slice())
        {
            return Err(RemoteError::Conflict("retained_conflict".into()));
        }
        // The entry is the single commit point: the content becomes a
        // permanent history root — retained, readable and replayable — and
        // the reservation is admitted at generation + 1.
        store.retained.insert(r.target.clone(), bytes);
        store.staging.remove(reservation);
        r.state = "admitted";
        r.generation += 1;
        let entry = ManagedEntry {
            seq: store.log.len() as u64 + 1,
            request: request.to_owned(),
            reservation: reservation.to_owned(),
            target: r.target.clone(),
            length: r.length,
            generation: r.generation,
            frame_len: frame.len() as u64,
            unix_micros: Self::unix_now(),
        };
        let admission = ManagedStore::admission_of(&entry);
        store.log.push(ManagedLogEntry {
            header: entry.clone(),
            frame: frame.to_vec(),
        });
        store.requests.insert(request.to_owned(), entry.seq);
        Ok(ManagedAppended {
            created: true,
            entry,
            admission,
        })
    }

    fn managed_log_head(&self) -> RemoteResult<u64> {
        let s = self.call(CallKind::ManagedLogHead)?;
        let store = s.managed.as_ref().ok_or(RemoteError::NotFound)?;
        Ok(store.log.len() as u64)
    }

    fn managed_log_page(&self, after: u64) -> RemoteResult<ManagedLogPage> {
        let s = self.call(CallKind::ManagedLogPage)?;
        let store = s.managed.as_ref().ok_or(RemoteError::NotFound)?;
        let head = store.log.len() as u64;
        let mut entries = Vec::new();
        if after < head {
            let upper = head.min(after.saturating_add(MAX_MANAGED_PAGE_ENTRIES as u64));
            let mut frame_bytes = 0u64;
            for seq in (after + 1)..=upper {
                let entry = store.log[(seq - 1) as usize].clone();
                if !entries.is_empty()
                    && frame_bytes + entry.frame.len() as u64 > MAX_MANAGED_PAGE_FRAME_BYTES
                {
                    break;
                }
                frame_bytes += entry.frame.len() as u64;
                entries.push(entry);
            }
        }
        Ok(ManagedLogPage {
            after,
            head,
            entries,
        })
    }

    fn managed_retained(&self, target: &str) -> RemoteResult<Vec<u8>> {
        let s = self.call(CallKind::ManagedRetained)?;
        let store = s.managed.as_ref().ok_or(RemoteError::NotFound)?;
        check_managed_id(target)?;
        store
            .retained
            .get(target)
            .cloned()
            .ok_or_else(|| RemoteError::Absent("unknown_object".into()))
    }

    fn managed_seal_sweep(&self) -> RemoteResult<ManagedSweepManifest> {
        let mut s = self.call(CallKind::ManagedSweepSeal)?;
        let store = s.managed.as_mut().ok_or(RemoteError::NotFound)?;
        let entries = store.sweep_entries();
        let mut h = blake3::Hasher::new();
        for e in &entries {
            h.update(e.id.as_bytes());
            h.update(&e.generation.to_be_bytes());
            h.update(e.state.as_bytes());
            h.update(&e.length.to_be_bytes());
        }
        let manifest = hex::encode(h.finalize().as_bytes());
        if let Some(existing) = store.manifests.get(&manifest) {
            return Ok(existing.clone());
        }
        let sealed = ManagedSweepManifest {
            manifest: manifest.clone(),
            sealed_at: Self::unix_now(),
            entries,
        };
        store.manifests.insert(manifest, sealed.clone());
        Ok(sealed)
    }

    fn managed_reclaim(
        &self,
        manifest: &str,
        request_id: &str,
    ) -> RemoteResult<ManagedSweepReceipt> {
        let mut s = self.call(CallKind::ManagedSweepReclaim)?;
        let store = s.managed.as_mut().ok_or(RemoteError::NotFound)?;
        // A malformed manifest path id is the unknown-sweep envelope, like
        // the wire route; a malformed request id is a plain bad request.
        check_managed_id(manifest).map_err(|_| RemoteError::Absent("unknown_sweep".into()))?;
        check_managed_id(request_id)?;
        let sealed = store
            .manifests
            .get(manifest)
            .ok_or_else(|| RemoteError::Absent("unknown_sweep".into()))?;
        if let Some(prev) = store.receipts.get(manifest) {
            if prev.request == request_id {
                return Ok(prev.clone());
            }
            return Err(RemoteError::Conflict("sweep_conflict".into()));
        }
        // Re-validate every binding before anything changes. Released
        // records are terminal, so nothing can have moved them since the
        // seal; any deviation is external damage and fails closed.
        let mut plan = Vec::with_capacity(sealed.entries.len());
        for entry in &sealed.entries {
            let r = store
                .reservations
                .get(&entry.id)
                .ok_or(RemoteError::Conflict("sweep_drift".into()))?;
            if r.state != "released" || r.generation != entry.generation {
                // A seal never names anything but explicitly abandoned
                // reservations; a missing, moved or re-opened record is
                // external damage (a fresh seal would not name it).
                return Err(RemoteError::Conflict("sweep_drift".into()));
            }
            if !r.abandoned {
                // The post-abort grace runs on the durable wall clock, so
                // this is a question of elapsed time: the seal stays valid
                // and only early.
                return Err(RemoteError::Conflict("grace_pending".into()));
            }
            if store.retained.contains_key(&r.target) {
                return Err(RemoteError::Conflict("sweep_drift".into()));
            }
            plan.push((
                entry.id.clone(),
                r.target.clone(),
                entry.length,
                entry.generation,
            ));
        }
        // Physical reclaim: only the sealed reservations' staging blocks.
        // The retained namespace is never touched here, and no transition
        // runs at reclaim time: the records are already terminal at their
        // sealed generation.
        let mut receipt_entries = Vec::with_capacity(plan.len());
        for (id, target, length, generation) in plan {
            store.staging.remove(&id);
            receipt_entries.push(ManagedReceiptEntry {
                id,
                target,
                length,
                generation,
            });
        }
        let receipt = ManagedSweepReceipt {
            manifest: manifest.to_owned(),
            request: request_id.to_owned(),
            reclaimed_at: Self::unix_now(),
            entries: receipt_entries,
        };
        store.receipts.insert(manifest.to_owned(), receipt.clone());
        Ok(receipt)
    }
}
