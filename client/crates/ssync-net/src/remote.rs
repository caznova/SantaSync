//! The server as seen by a client: one blocking method per operation in `docs/PROTOCOL.md`.
//! `ssync-core` and `ssync-writer` depend only on this trait.

/// BLAKE3-256 of the blob bytes.
pub type BlobId = [u8; 32];
/// Client-chosen random id of a log record (`X-SSync-Record-Id`).
pub type RecordId = [u8; 16];

pub const MAX_BLOB_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_BLOB_BYTES_FRAMED: usize = MAX_BLOB_BYTES + 4096;
/// Same framed ceiling, spelled for the format-v2 readers that size stored chunks.
pub const MAX_FRAMED_BLOB_BYTES: usize = MAX_BLOB_BYTES_FRAMED;
pub const MAX_BATCH_UPLOAD_BLOBS: usize = 1024;
pub const MAX_BATCH_UPLOAD_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_BATCH_FETCH_IDS: usize = 256;
pub const BATCH_FETCH_FRAME_BYTES: usize = 37;
pub const MAX_BATCH_FETCH_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_VAULT_HEADER_BYTES: usize = 1024 * 1024;
pub const MAX_MISSING_IDS: usize = 10_000;
pub const MAX_LOG_LIMIT: u32 = 4096;
/// Storage extensions (wire contract §2): one checkpoint body, exactly this cap.
pub const MAX_CHECKPOINT_BYTES: usize = 16 * 1024 * 1024;
/// Storage extensions (wire contract §3): one marks page holds at most this many ids.
pub const MAX_GC_MARK_IDS: usize = 4096;
/// Storage extensions (wire contract §3): candidates page size cap.
pub const MAX_GC_CANDIDATE_LIMIT: u32 = 4096;
/// Storage extensions (wire contract §11): one staged value is exactly this
/// bound (the v1 blob cap).
pub const MAX_MANAGED_CONTENT: usize = 16 * 1024 * 1024;
/// Storage extensions (wire contract §11): the client handles at most this
/// many entries of one sweep manifest or receipt. The server ledger is its
/// own bound, so a larger manifest is refused instead of read unbounded.
pub const MAX_MANAGED_SWEEP_ENTRIES: usize = 4096;
/// Storage extensions (wire contract §11.2): one append frame is exactly
/// this bound.
pub const MAX_MANAGED_FRAME: usize = 1_048_576;
/// Storage extensions (wire contract §11.2): one replay page carries at
/// most this many frame bytes (the first available entry is always
/// included, so replay always progresses).
pub const MAX_MANAGED_PAGE_FRAME_BYTES: u64 = MAX_MANAGED_FRAME as u64;
/// Storage extensions (wire contract §11.2): one replay page holds at most
/// this many committed entries.
pub const MAX_MANAGED_PAGE_ENTRIES: usize = 128;
/// Storage extensions (wire contract §11.2): the bounded history log holds
/// at most this many committed entries; reaching the cap fails new appends
/// closed and preserves every existing entry.
pub const MAX_MANAGED_LOG_ENTRIES: u64 = 65_536;

/// Shared monotonic admission floor for writes to one endpoint/credential scope.
/// A denial extends (never shortens) the live floor; callers consult it before
/// every newly dispatched upload. Deadlines are process-local and monotonic.
#[derive(Default)]
pub struct UploadAdmission {
    deadline: std::sync::Mutex<Option<std::time::Instant>>,
    /// Code of the refusal that set the live deadline. Only read or written
    /// while `deadline` is held, so the two can never describe different floors.
    source: std::sync::Mutex<Option<String>>,
}
impl UploadAdmission {
    /// Called with the scope registry locked. Hold the publication mutex across
    /// both observations: a last publisher must not replace an observed expired
    /// deadline and drop its Arc before we decide whether to evict the entry.
    pub(crate) fn retain_in_registry(self: &std::sync::Arc<Self>) -> bool {
        self.retain_after_observation(|| {})
    }

    fn retain_after_observation(self: &std::sync::Arc<Self>, observed: impl FnOnce()) -> bool {
        let mut deadline = self.deadline.lock().unwrap();
        let live = deadline.is_some_and(|until| until > std::time::Instant::now());
        if !live {
            *deadline = None;
            *self.source.lock().unwrap() = None;
        }
        // A test can pause at the former race window without releasing the
        // publication mutex. Production's empty closure is optimized away.
        observed();
        live || std::sync::Arc::strong_count(self) > 1
    }

    /// Atomically publish a validated Retry-After. Missing hints carry no new
    /// information and therefore cannot erase an existing floor.
    pub fn record(&self, retry_after: Option<std::time::Duration>) {
        let Some(delay) = retry_after else { return };
        self.publish(None, delay);
    }

    /// Publish a validated refusal together with the code the server sent. A
    /// later dispatch that cannot wait the floor out reports this refusal and
    /// not one it would otherwise have to invent.
    pub fn record_refusal(&self, code: &str, retry_after: std::time::Duration) {
        self.publish(Some(code), retry_after);
    }

    fn publish(&self, code: Option<&str>, delay: std::time::Duration) {
        let candidate = std::time::Instant::now() + delay;
        let mut deadline = self.deadline.lock().unwrap();
        // The source follows the deadline it set: a refusal that does not
        // extend the floor does not rename the one that governs it.
        if deadline.is_none_or(|current| candidate > current) {
            *deadline = Some(candidate);
            *self.source.lock().unwrap() = code.map(str::to_owned);
        }
    }

    /// The refusal governing the live floor, with the delay still left on it.
    /// `None` once the floor has expired or when it was published without a code.
    pub fn refusal(&self) -> Option<RemoteError> {
        let (left, code) = self.live_floor()?;
        Some(RemoteError::RateLimited {
            code: code?,
            retry_after: Some(left),
        })
    }

    pub fn live_floor(&self) -> Option<(std::time::Duration, Option<String>)> {
        let mut deadline = self.deadline.lock().unwrap();
        let left = (*deadline)?.saturating_duration_since(std::time::Instant::now());
        let mut source = self.source.lock().unwrap();
        if left.is_zero() {
            *deadline = None;
            *source = None;
            None
        } else {
            Some((left, source.clone()))
        }
    }

    pub fn remaining(&self) -> std::time::Duration {
        self.live_floor()
            .map_or(std::time::Duration::ZERO, |(left, _)| left)
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use std::{
        sync::{Arc, mpsc},
        thread,
        time::Duration,
    };

    #[test]
    fn cleanup_serializes_expiry_with_last_publication_and_drop() {
        let registry = Arc::new(UploadAdmission::default());
        let publisher = registry.clone();
        let (observed_tx, observed_rx) = mpsc::channel();
        let (attempted_tx, attempted_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            observed_rx.recv().unwrap();
            // Cleanup has observed an empty floor, but cannot allow publication
            // between that observation and the last-owner count check.
            let locked = matches!(
                publisher.deadline.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            );
            if locked {
                attempted_tx.send(()).unwrap();
                publisher.record(Some(Duration::from_secs(60)));
                drop(publisher);
            } else {
                // Negative control: if cleanup released the mutex, complete
                // final publication AND last-owner drop before its count read.
                publisher.record(Some(Duration::from_secs(60)));
                drop(publisher);
                attempted_tx.send(()).unwrap();
            }
        });
        assert!(registry.retain_after_observation(|| {
            observed_tx.send(()).unwrap();
            attempted_rx.recv().unwrap();
        }));
        worker.join().unwrap();
        assert_eq!(Arc::strong_count(&registry), 1);
        assert!(!registry.remaining().is_zero());
        // The other ordering: final publication/drop completed before cleanup.
        assert!(registry.retain_in_registry());

        // The code follows the deadline it set, and only that one.
        registry.record_refusal("rate_limited", Duration::from_secs(1));
        assert!(registry.refusal().is_none());
        registry.record_refusal("upload_busy", Duration::from_secs(120));
        let Some(RemoteError::RateLimited { code, retry_after }) = registry.refusal() else {
            panic!("live floor has a source")
        };
        assert_eq!(code, "upload_busy");
        assert!(retry_after.is_some_and(|left| left > Duration::from_secs(60)));

        // Deterministic expiry, without a scheduler-dependent sleep. The sole
        // registry owner is now reclaimable, including its allocation.
        *registry.deadline.lock().unwrap() = Some(std::time::Instant::now());
        assert!(!registry.retain_in_registry());
        assert!(registry.deadline.lock().unwrap().is_none());
        assert!(registry.source.lock().unwrap().is_none() && registry.refusal().is_none());
        let weak = Arc::downgrade(&registry);
        drop(registry);
        assert!(weak.upgrade().is_none());
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RemoteError {
    /// No usable acknowledgement. Retry only operations that are safe to replay.
    #[error("network: {0}")]
    Network(String),
    #[error("unauthorized")]
    Unauthorized,
    /// `403 forbidden`: the credential's role does not permit this operation.
    /// Decided before any body is read and before anything is stored.
    #[error("forbidden")]
    Forbidden,
    #[error("not found")]
    NotFound,
    #[error("bad request: {0}")]
    BadRequest(String),
    /// Vault header `If-Match` / `If-None-Match` failed.
    #[error("precondition failed")]
    PreconditionFailed,
    #[error("record id already used for different bytes")]
    RecordIdConflict,
    #[error("log head is {head}, not the expected value")]
    HeadMismatch { head: u64 },
    /// Upload: the server computed a different hash. Download: the bytes do not hash to the id.
    #[error("hash mismatch")]
    HashMismatch,
    /// A storage-extension conflict with a definite, authenticated answer:
    /// the server keeps its state and the caller must reconcile (never blind-retry).
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("too large")]
    TooLarge,
    #[error("server is out of storage")]
    InsufficientStorage,
    /// `429 rate_limited` / `429 upload_busy`: the request budget or the
    /// concurrent-upload cap refused the request before anything was stored.
    /// `retry_after` carries the `Retry-After` delay, when the reply had one.
    #[error("rate limited ({code})")]
    RateLimited {
        code: String,
        retry_after: Option<std::time::Duration>,
    },
    /// `408 request_timeout`: a mutation body was not fully received within
    /// the window; the server closed the connection and stored nothing.
    #[error("request timeout")]
    RequestTimeout,
    /// The server answered with something the protocol does not allow.
    #[error("protocol: {0}")]
    Protocol(String),
    /// A typed 404 from an opt-in namespace (`unknown_reservation`,
    /// `unknown_sweep`): the route exists and the absence under this id is a
    /// definite, authenticated answer. A legacy v1 server instead answers the
    /// bare `not_found` of an unknown route (`NotFound`) — the client's
    /// refusal signal for a whole managed surface.
    #[error("absent: {0}")]
    Absent(String),
}

impl RemoteError {
    /// Report a complete body rejected at a blob GET's hash check. Identical
    /// to `HashMismatch` for ordinary callers. Report on the returning thread
    /// (after joining any helper) to include the length in `get_blob_counted`,
    /// also through synchronous decorators such as `RetryRemote`.
    pub fn downloaded_hash_mismatch(id: &BlobId, received: usize) -> Self {
        crate::record_rejected_body(id, received);
        Self::HashMismatch
    }
}

pub type RemoteResult<T> = Result<T, RemoteError>;

/// A blocking verified GET plus the length of received blob bodies. A
/// lengthless injected/legacy error is not evidence that bytes arrived.
/// No corrupt bytes are returned, and an ordinary `get_blob` is unchanged.
pub fn get_blob_counted(remote: &dyn Remote, id: &BlobId) -> (RemoteResult<Vec<u8>>, u64) {
    crate::count_blob_body(id, || remote.get_blob(id))
}

/// Batch fetch plus received response-body bytes, including frame headers and any
/// bytes consumed from failed HTTP attempts. Not a cache space estimate.
pub fn fetch_blobs_batch_counted(
    remote: &dyn Remote,
    ids: &[BlobId],
) -> (RemoteResult<BatchFetchResult>, u64) {
    crate::count_batch_body(|| remote.fetch_blobs_batch(ids))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct BatchPutResult {
    pub created: u32,
    pub existing: u32,
    pub bytes_stored: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchFetchItem {
    pub id: BlobId,
    pub bytes: Option<Vec<u8>>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchFetchResult {
    pub items: Vec<BatchFetchItem>,
    pub truncated: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct ServerHealth {
    pub status: String,
    pub protocol: u32,
    pub protocol_revision: Option<u32>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub live: Option<bool>,
}
impl ServerHealth {
    pub fn has_capability(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }
}
impl ServerStats {
    pub fn has_capability(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct OperationsStats {
    pub schema: u32,
    pub active_uploads: u64,
    pub upload_limit: Option<u64>,
    pub rate_rejections_total: u64,
    pub upload_rejections_total: u64,
    pub audit_dropped_total: u64,
    pub disk_state: String,
    pub disk_available_bytes: Option<u64>,
    pub disk_warning_bytes: u64,
    pub disk_sample_age_s: Option<u64>,
    pub scrub_enabled: bool,
}
#[derive(Clone, PartialEq, Eq)]
pub struct ServerStats {
    pub protocol_revision: Option<u32>,
    pub capabilities: Vec<String>,
    pub ops: Option<OperationsStats>,
    pub waiting_polls: Option<u64>,
    pub protocol: u32,
    pub server_version: String,
    pub vault_initialized: bool,
    pub blob_count: u64,
    pub blob_bytes: u64,
    pub log_head: u64,
    pub log_bytes: u64,
    pub disk_free_bytes: Option<u64>,
    pub disk_total_bytes: Option<u64>,
    pub disk_warning: Option<bool>,
    pub last_scrub_ms: Option<i64>,
    pub scrub_corrupt_count: Option<u64>,
    pub quota_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
}

impl std::fmt::Debug for ServerStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerStats")
            .field("protocol", &self.protocol)
            .field("vault_initialized", &self.vault_initialized)
            .field("blob_count", &self.blob_count)
            .field("blob_bytes", &self.blob_bytes)
            .field("log_head", &self.log_head)
            .field("log_bytes", &self.log_bytes)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutOutcome {
    Created,
    AlreadyPresent,
}

/// One entry of `GET /v1/devices` (device registry wire contract).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RegisteredDevice {
    pub device_id: String,
    pub name: String,
    pub role: String,
    #[serde(default)]
    pub created_at_ms: Option<u64>,
    #[serde(default)]
    pub last_sync_at_ms: Option<u64>,
    #[serde(default)]
    pub is_current: bool,
    #[serde(default)]
    pub revocable: bool,
}

/// `201 Created` reply of `POST /v1/devices/pairings`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DevicePairing {
    pub pairing_id: String,
    pub pairing_code: String,
    pub expires_at_ms: u64,
    pub role: String,
}

/// `200 OK` reply of `POST /v1/devices/pairings/claim`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClaimedDeviceCredentials {
    pub device_id: String,
    pub device_name: String,
    pub role: String,
    pub token: String,
    pub created_at_ms: u64,
}

/// Optional storage capabilities of the server (`GET /v1/storage/features`).
/// Absent route or every capability off: the server is plain v1 and the client
/// treats checkpoint and GC features as unavailable. The client never sweeps
/// and never claims reclamation, whatever this reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageFeatures {
    /// Checkpoint cache enabled for this bearer.
    pub checkpoint: bool,
    /// Maximum checkpoint body in bytes (contract: 16 MiB when enabled).
    pub max_checkpoint_bytes: Option<u64>,
    /// GC plan namespace available to this bearer. `Sweep` is display-only:
    /// no client code path may turn it into a sweep request.
    pub gc: Option<GcMode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcMode {
    /// Plan-only: marks, seal, status and candidates; sweep is refused (409).
    Plan,
    /// The server advertises the managed sweep capability. The client still
    /// only ever publishes plans; it has no sweep code path.
    Sweep,
}

impl std::fmt::Display for GcMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            GcMode::Plan => "plan",
            GcMode::Sweep => "sweep",
        })
    }
}

/// One stored checkpoint tuple as the server serves it (wire contract §2 GET).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointTuple {
    /// Quoted-ETag payload: lowercase hex BLAKE3 of the exact ciphertext.
    pub etag: String,
    /// `X-SSync-Checkpoint-Seq`: the replayed prefix this state is taken at.
    pub seq: u64,
    /// `X-SSync-Vault-Etag`: the header digest bound at publication (quoted payload).
    pub vault_etag: String,
    /// `X-SSync-Prefix`: raw 32-byte prefix digest of the verified frames.
    pub prefix: [u8; 32],
    /// Exact opaque ciphertext (1..=16 MiB).
    pub bytes: Vec<u8>,
}

/// Status of one GC plan (wire contract §3). Never an authority to sweep: the
/// client has no sweep request and `sweepable` is reported for display only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcStatus {
    pub plan: String,
    pub state: String,
    pub head: u64,
    pub epoch: u64,
    pub marked_ids: u64,
    pub candidate_ids: Option<u64>,
    pub candidate_bytes: Option<u64>,
    pub sweepable: bool,
    pub reason: Option<String>,
    pub not_before: Option<u64>,
    pub expires_at: Option<u64>,
    pub manifest_digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcPlanStarted {
    pub plan: String,
    pub state: String,
    pub epoch: u64,
    pub expires_at: u64,
}

/// Completion receipt of an authorized physical GC sweep (`POST /v2/gc/plans/{id}/sweep`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcSweepReceipt {
    pub status: GcStatus,
    pub etag: String,
    pub reclaimed_ids: u64,
    pub reclaimed_bytes: u64,
}

/// One frozen candidates page, ascending by id, from a sealed report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcCandidatesPage {
    pub items: Vec<(String, u64)>,
    pub next: Option<String>,
}

/// Lease observation of one managed reservation (wire contract §11). The
/// deadlines run on the server's monotonic clock; a restart grants a fresh
/// lease to every open reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedLeaseState {
    Active,
    Grace,
    Abandoned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedLease {
    pub state: ManagedLeaseState,
    /// Seconds left in the lease or grace window (`active`/`grace` only).
    pub remaining_s: Option<u64>,
}

/// One managed reservation as the server serves it (`GET …/reservations/{id}`
/// and every reservation mutation reply). `state` is exactly one of
/// `reserved`, `staged`, `admitted`, `released`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedSummary {
    pub id: String,
    pub seq: u64,
    pub target: String,
    pub length: u64,
    pub generation: u64,
    pub state: String,
    pub lease: ManagedLease,
    pub lease_term_s: u64,
    pub grace_term_s: u64,
}

/// The durable admission outcome of one reservation (`POST …/admit`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedAdmission {
    pub id: String,
    pub target: String,
    pub length: u64,
    pub generation: u64,
}

/// One entry of a sealed sweep manifest, frozen at its checked generation.
/// The sealed set is exactly the explicitly aborted work: every entry's
/// state is `released` (the producer's own durable abort), and a released
/// record is terminal, so nothing can have moved between seal and reclaim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedSweepEntry {
    pub id: String,
    pub generation: u64,
    pub state: String,
    pub length: u64,
}

/// A sealed sweep manifest (`POST /v2/managed/sweeps`). Sealing writes
/// nothing outside `sweeps/` and reclaims nothing: it is also the client's
/// look-only preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedSweepManifest {
    pub manifest: String,
    pub sealed_at: u64,
    pub entries: Vec<ManagedSweepEntry>,
}

/// One committed history entry's header (§11.2): the durable binding of
/// the producer's request id, the reservation it converted, the admitted
/// content id and the exact application frame length. The frame bytes
/// travel with the replay page entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedEntry {
    pub seq: u64,
    pub request: String,
    pub reservation: String,
    pub target: String,
    pub length: u64,
    pub generation: u64,
    pub frame_len: u64,
    pub unix_micros: u64,
}

/// One committed history entry with its exact frame bytes, replayed in a
/// page. Only committed history is replayable: staged, aborted and
/// reclaimed work never appears in any page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedLogEntry {
    pub header: ManagedEntry,
    pub frame: Vec<u8>,
}

/// One bounded replay page (`GET /v2/managed/log/page/{after}`): the
/// committed entries with `seq > after` in ascending order, at most
/// [`MAX_MANAGED_PAGE_ENTRIES`] entries and at most
/// [`MAX_MANAGED_PAGE_FRAME_BYTES`] frame bytes, the first available entry
/// always included. An empty page means the caller is caught up to `head`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedLogPage {
    pub after: u64,
    pub head: u64,
    pub entries: Vec<ManagedLogEntry>,
}

/// The recorded outcome of one managed append (`POST /v2/managed/log`):
/// whether it committed now (`created`) or replays a committed request id,
/// the entry it is bound to and the admission it produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedAppended {
    pub created: bool,
    pub entry: ManagedEntry,
    pub admission: ManagedAdmission,
}

/// A bounded paginated replay: the whole committed history after a cursor,
/// read one bounded server page at a time. `complete` reports whether the
/// replay reached the head (an empty page) instead of stopping at the
/// caller's budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedReplay {
    pub entries: Vec<ManagedLogEntry>,
    pub head: u64,
    pub complete: bool,
}

/// One entry of a sealed sweep receipt, in manifest order. `generation` is
/// the sealed generation: released records are terminal and no transition
/// runs at reclaim time, so the receipt proves the staging blocks of
/// exactly these sealed reservations are gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedReceiptEntry {
    pub id: String,
    pub target: String,
    pub length: u64,
    pub generation: u64,
}

/// The completion proof of a reclaim (`POST …/sweeps/{manifest}/reclaim`).
/// The identical retry — including after a restart — returns exactly this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedSweepReceipt {
    pub manifest: String,
    pub request: String,
    pub reclaimed_at: u64,
    pub entries: Vec<ManagedReceiptEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultHeader {
    pub bytes: Vec<u8>,
    /// Lowercase hex BLAKE3-256 of `bytes`, without quotes.
    pub etag: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub seq: u64,
    pub record_id: RecordId,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogPage {
    /// Ascending, gapless, all with `seq > after`.
    pub entries: Vec<LogEntry>,
    /// The server head when the page was produced.
    pub head_seq: u64,
}

pub trait Remote: Send + Sync {
    /// Admission floor shared by all uploads using this endpoint and credential.
    /// Non-HTTP/test remotes may omit it; decorators should delegate it.
    fn upload_admission(&self) -> Option<std::sync::Arc<UploadAdmission>> {
        None
    }
    /// A private transport pool for work that must be independently stoppable.
    fn disposable(
        &self,
        _stop: std::sync::Arc<crate::TransportInterrupt>,
    ) -> Option<std::sync::Arc<dyn Remote>> {
        None
    }
    fn stats(&self) -> RemoteResult<ServerStats>;
    /// `GET /v1/devices` (device registry; default: route absent).
    fn list_devices(&self) -> RemoteResult<Vec<RegisteredDevice>> {
        Err(RemoteError::NotFound)
    }
    /// `POST /v1/devices/pairings` (authenticated `rw`; default: route absent).
    fn create_device_pairing(
        &self,
        name_hint: Option<&str>,
        role: Option<&str>,
        ttl_seconds: Option<u64>,
    ) -> RemoteResult<DevicePairing> {
        let _ = (name_hint, role, ttl_seconds);
        Err(RemoteError::NotFound)
    }
    /// `DELETE /v1/devices/{id}` (authenticated `rw`; default: route absent).
    fn revoke_device(&self, device_id: &str) -> RemoteResult<()> {
        let _ = device_id;
        Err(RemoteError::NotFound)
    }
    fn health(&self) -> RemoteResult<ServerHealth> {
        Err(RemoteError::NotFound)
    }
    fn put_blobs_batch(&self, _blobs: &[(BlobId, &[u8])]) -> RemoteResult<BatchPutResult> {
        Err(RemoteError::NotFound)
    }
    /// An empty fetch succeeds locally without contacting the server.
    fn fetch_blobs_batch(&self, ids: &[BlobId]) -> RemoteResult<BatchFetchResult> {
        if ids.is_empty() {
            Ok(BatchFetchResult {
                items: vec![],
                truncated: false,
            })
        } else {
            Err(RemoteError::NotFound)
        }
    }

    /// Idempotent. Implementations verify `id` against `bytes` before sending.
    fn put_blob(&self, id: &BlobId, bytes: &[u8]) -> RemoteResult<PutOutcome>;
    /// Returns bytes that hash to `id`, or `HashMismatch`. `NotFound` when absent.
    fn get_blob(&self, id: &BlobId) -> RemoteResult<Vec<u8>>;
    /// Single-blob presence probe (HTTP HEAD); safe to retry on a transient network failure.
    fn has_blob(&self, id: &BlobId) -> RemoteResult<bool>;
    /// The subset of `ids` the server lacks, in request order. Any number of ids (batched inside).
    /// Writers must not group chunks or thumbnails of the same file in a request (FORMAT §1).
    fn missing_blobs(&self, ids: &[BlobId]) -> RemoteResult<Vec<BlobId>>;

    /// `None` when no vault has been created.
    fn get_vault(&self) -> RemoteResult<Option<VaultHeader>>;
    /// `PreconditionFailed` when a header already exists.
    fn create_vault(&self, bytes: &[u8]) -> RemoteResult<()>;
    /// `PreconditionFailed` when the current etag differs from `if_match_etag`.
    fn replace_vault(&self, bytes: &[u8], if_match_etag: &str) -> RemoteResult<()>;

    /// Returns the record's `seq`. The same `record_id` with the same bytes returns the original `seq`.
    fn append_log(
        &self,
        record_id: &RecordId,
        payload: &[u8],
        expect_head: Option<u64>,
    ) -> RemoteResult<u64>;
    fn read_log(&self, after: u64, limit: u32, max_bytes: u64) -> RemoteResult<LogPage>;
    fn log_head(&self) -> RemoteResult<u64>;
    /// Blocks until the head exceeds `after` or the timeout passes; returns the head either way.
    fn wait_log(&self, after: u64, timeout_s: u32) -> RemoteResult<u64>;

    /// Storage extensions capability discovery (`GET /v1/storage/features`).
    /// `NotFound` when neither extension is enabled for this bearer (plain v1).
    fn storage_features(&self) -> RemoteResult<StorageFeatures> {
        Err(RemoteError::Protocol(
            "storage features not supported by this remote".into(),
        ))
    }

    /// The one stored checkpoint tuple, or `None` when the server keeps none.
    fn get_checkpoint(&self) -> RemoteResult<Option<CheckpointTuple>> {
        Err(RemoteError::Protocol(
            "checkpoint not supported by this remote".into(),
        ))
    }

    /// Publish one checkpoint body (1..=16 MiB exact opaque ciphertext).
    /// `replace` carries `If-None-Match: *` when absent; otherwise an
    /// `If-Match` on the current ciphertext hash. Returns the new ETag payload.
    /// `PreconditionFailed` for a stale/regressing publication: GET and compare,
    /// never last-writer-wins retry.
    fn put_checkpoint(
        &self,
        bytes: &[u8],
        seq: u64,
        vault_etag: &str,
        prefix_hex: &str,
        replace: Option<&str>,
    ) -> RemoteResult<String> {
        let _ = (bytes, seq, vault_etag, prefix_hex, replace);
        Err(RemoteError::Protocol(
            "checkpoint not supported by this remote".into(),
        ))
    }

    /// Open a GC plan for the retained union this client declares. `coverage`
    /// is the honest declaration ("current-only" for a read-only phone);
    /// `request_id` makes an interrupted publication idempotent.
    fn gc_create_plan(
        &self,
        request_id: &str,
        head: u64,
        vault_etag: &str,
        coverage: &str,
    ) -> RemoteResult<GcPlanStarted> {
        let _ = (request_id, head, vault_etag, coverage);
        Err(RemoteError::Protocol(
            "gc not supported by this remote".into(),
        ))
    }

    /// One immutable marks page: 1..=4096 raw 32-byte ids, strictly increasing
    /// across pages. `201` first write, `200` identical retry.
    fn gc_put_marks(&self, plan: &str, page: u64, ids: &[BlobId]) -> RemoteResult<()> {
        let _ = (plan, page, ids);
        Err(RemoteError::Protocol(
            "gc not supported by this remote".into(),
        ))
    }

    /// Freeze the plan: pages, total ids and the BLAKE3 of the concatenated
    /// raw ids. Returns the sealed status representation.
    fn gc_seal_plan(
        &self,
        plan: &str,
        pages: u64,
        ids: u64,
        digest_hex: &str,
    ) -> RemoteResult<GcStatus> {
        let _ = (plan, pages, ids, digest_hex);
        Err(RemoteError::Protocol(
            "gc not supported by this remote".into(),
        ))
    }

    /// Current status of one plan; `NotFound` for an unknown or expired plan id.
    fn gc_plan_status(&self, plan: &str) -> RemoteResult<GcStatus> {
        let _ = plan;
        Err(RemoteError::Protocol(
            "gc not supported by this remote".into(),
        ))
    }

    /// Current status of one plan paired with its quoted-ETag payload (`If-Match` CAS token).
    fn gc_plan_status_with_etag(&self, plan: &str) -> RemoteResult<(GcStatus, String)> {
        let _ = plan;
        Err(RemoteError::Protocol(
            "gc sweep not supported by this remote".into(),
        ))
    }

    /// Execute an authorized physical GC sweep on a sealed `history-and-reservations` plan.
    fn gc_sweep_plan(
        &self,
        plan: &str,
        if_match_etag: &str,
        manifest_digest: &str,
        request_id: &str,
    ) -> RemoteResult<GcSweepReceipt> {
        let _ = (plan, if_match_etag, manifest_digest, request_id);
        Err(RemoteError::Protocol(
            "gc sweep not supported by this remote".into(),
        ))
    }

    /// One page of the frozen report: validated inventory minus the retained union.
    /// Candidates are *not proven unreferenced*; this is display data only.
    fn gc_candidates(
        &self,
        plan: &str,
        after: Option<&str>,
        limit: u32,
    ) -> RemoteResult<GcCandidatesPage> {
        let _ = (plan, after, limit);
        Err(RemoteError::Protocol(
            "gc not supported by this remote".into(),
        ))
    }

    /// Managed store (wire contract §11): reserve a staging slot for `length`
    /// bytes that hash to `target`. `201` first reservation, `200` the lost-reply
    /// replay of the live reservation holding the same content id and length.
    fn managed_reserve(&self, target: &str, length: u64) -> RemoteResult<ManagedSummary> {
        let _ = (target, length);
        Err(RemoteError::Protocol(
            "managed store not supported by this remote".into(),
        ))
    }

    /// Current summary of one reservation; `Absent("unknown_reservation")`
    /// when none exists under this id.
    fn managed_reservation(&self, id: &str) -> RemoteResult<ManagedSummary> {
        let _ = id;
        Err(RemoteError::Protocol(
            "managed store not supported by this remote".into(),
        ))
    }

    /// Stage the exact bytes of a reservation (they must hash to its target
    /// and match its length). `201` first staging, `200` the content-addressed
    /// replay of an already staged value. The bytes are durable before the
    /// reply.
    fn managed_stage(
        &self,
        id: &str,
        generation: u64,
        bytes: &[u8],
    ) -> RemoteResult<ManagedSummary> {
        let _ = (id, generation, bytes);
        Err(RemoteError::Protocol(
            "managed store not supported by this remote".into(),
        ))
    }

    /// Renew the lease of an open reservation; returns the summary at
    /// generation + 1 with a fresh lease.
    fn managed_renew(&self, id: &str, generation: u64) -> RemoteResult<ManagedSummary> {
        let _ = (id, generation);
        Err(RemoteError::Protocol(
            "managed store not supported by this remote".into(),
        ))
    }

    /// Admit a staged value into the permanently retained namespace. `201`
    /// first admission, `200` the recorded outcome (a durable fact: a replay
    /// answers it regardless of generation and changes nothing).
    fn managed_admit(&self, id: &str, generation: u64) -> RemoteResult<ManagedAdmission> {
        let _ = (id, generation);
        Err(RemoteError::Protocol(
            "managed store not supported by this remote".into(),
        ))
    }

    /// Explicitly abandon the work of an open reservation — the producer's
    /// own decision and the only path to `released` (wire contract §11.1).
    /// `200` with the summary at generation + 1; the staged bytes stay in
    /// place for the reviewed sweep, and the content id is freed. A lost
    /// reply is safe to replay: a released reservation answers its recorded
    /// summary at any generation, so repeating the request is the whole
    /// reconciliation. `Conflict("generation_stale")` only while the
    /// reservation is still open — re-read it and retry with the current
    /// generation; `Conflict("wrong_state")` once admitted.
    fn managed_abort(&self, id: &str, generation: u64) -> RemoteResult<ManagedSummary> {
        let _ = (id, generation);
        Err(RemoteError::Protocol(
            "managed store not supported by this remote".into(),
        ))
    }

    /// Append one application frame to the vault's history log (§11.2),
    /// atomically converting the staged reservation into a permanent,
    /// retained and replayable history root. `request` is the caller's
    /// idempotence key: the identical replay — same request id, same
    /// reservation, byte-identical frame, any generation, including after a
    /// restart — answers the recorded outcome and appends nothing; the same
    /// id with different bytes or another reservation is
    /// `Conflict("request_conflict")`. `201` first execution, `200` the
    /// replay.
    fn managed_append(
        &self,
        request: &str,
        reservation: &str,
        generation: u64,
        frame: &[u8],
    ) -> RemoteResult<ManagedAppended> {
        let _ = (request, reservation, generation, frame);
        Err(RemoteError::Protocol(
            "managed store not supported by this remote".into(),
        ))
    }

    /// The highest committed history entry number (0 for an empty log).
    fn managed_log_head(&self) -> RemoteResult<u64> {
        Err(RemoteError::Protocol(
            "managed store not supported by this remote".into(),
        ))
    }

    /// One bounded replay page (`GET /v2/managed/log/page/{after}`): every
    /// committed entry with `seq > after`, ascending, bounded by the page
    /// rules (at most [`MAX_MANAGED_PAGE_ENTRIES`] entries and at most
    /// [`MAX_MANAGED_PAGE_FRAME_BYTES`] frame bytes, the first available
    /// entry always included). An empty page means the caller is caught up
    /// to the returned head. Every frame is checked against its entry
    /// header, so damaged history is a protocol failure, never a wrong byte.
    fn managed_log_page(&self, after: u64) -> RemoteResult<ManagedLogPage> {
        let _ = after;
        Err(RemoteError::Protocol(
            "managed store not supported by this remote".into(),
        ))
    }

    /// The bounded paginated replay: every committed entry with
    /// `seq > after`, read one [`managed_log_page`] at a time until the
    /// head, the `max_entries` budget or the `max_bytes` frame budget is
    /// reached. `complete` is false only when a budget stopped the replay
    /// early — resume with a larger budget or from the last replayed entry.
    /// Each page is validated as strictly as its single-page read, so a
    /// damaged or lying page fails the replay closed.
    fn managed_replay(
        &self,
        after: u64,
        max_entries: u64,
        max_bytes: u64,
    ) -> RemoteResult<ManagedReplay> {
        if max_entries == 0 || max_bytes == 0 || max_bytes > u32::MAX as u64 {
            return Err(RemoteError::BadRequest("invalid replay budget".into()));
        }
        let mut cursor = after;
        let mut head;
        let mut entries = Vec::new();
        let mut bytes = 0u64;
        loop {
            let page = self.managed_log_page(cursor)?;
            if page.after != cursor || page.head < cursor {
                return Err(RemoteError::Protocol("incoherent replay page".into()));
            }
            head = page.head;
            if page.entries.is_empty() {
                if cursor >= head {
                    return Ok(ManagedReplay {
                        entries,
                        head,
                        complete: true,
                    });
                }
                // The page rules guarantee progress: an empty page only
                // answers a cursor at or past the head.
                return Err(RemoteError::Protocol(
                    "empty replay page behind head".into(),
                ));
            }
            for entry in page.entries {
                bytes = bytes.saturating_add(entry.frame.len() as u64);
                if entries.len() as u64 >= max_entries || bytes > max_bytes {
                    return Ok(ManagedReplay {
                        entries,
                        head,
                        complete: false,
                    });
                }
                cursor = entry.header.seq;
                entries.push(entry);
            }
        }
    }

    /// The verified retained-byte read (`GET /v2/managed/retained/{target}`,
    /// §11.5): only an entry of the permanently retained namespace is
    /// served, re-verified in full before any byte is accepted — exact
    /// length and BLAKE3 digest equal to the content id. The staging area —
    /// reserved, staged, aborted or reclaimed bytes — is never addressable:
    /// `Absent("unknown_object")` for every other content id.
    fn managed_retained(&self, target: &str) -> RemoteResult<Vec<u8>> {
        let _ = target;
        Err(RemoteError::Protocol(
            "managed store not supported by this remote".into(),
        ))
    }

    /// Seal the eligible abandoned staging into a sweep manifest. Sealing
    /// reclaims nothing; the same eligible set answers the same manifest.
    fn managed_seal_sweep(&self) -> RemoteResult<ManagedSweepManifest> {
        Err(RemoteError::Protocol(
            "managed store not supported by this remote".into(),
        ))
    }

    /// The confirmed sweep: reclaim the staging blocks of one sealed
    /// manifest, exactly once per `request_id`. `201` first execution, `200`
    /// the byte-identical receipt of the committed one.
    fn managed_reclaim(
        &self,
        manifest: &str,
        request_id: &str,
    ) -> RemoteResult<ManagedSweepReceipt> {
        let _ = (manifest, request_id);
        Err(RemoteError::Protocol(
            "managed store not supported by this remote".into(),
        ))
    }
}
