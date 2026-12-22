//! Describe the core types directly; UniFFI implements conversion for this crate's tag only.
//! Use binding-specific records only for ABI widths, key redaction and safe display.
pub use ssync_core::{
    CheckpointPublishError, ConflictKind, ConflictPolicy, DeletedNode, FolderStats, GcCandidate,
    GcInspection, GcLivePreview, GcMismatchedRecord, GcMode, GcPendingSnapshot, GcReport, GcStatus,
    GcSweepOutcome, GcSweepReport, LocalCompactionReport, LocalState, ManagedConfirm,
    ManagedPending, ManagedPreview,
    ManagedReceiptEntry,
    ManagedReconciled, ManagedReconciliation, ManagedStageOutcome, ManagedSweepEntry,
    ManagedSweepManifest, ManagedSweepOutcome, ManagedSweepPending, ManagedSweepReceipt,
    ManagedValue, Node, NodeKind, NodeLifecycle, NodeVersion, PinInfo, PinProgress, PinState,
    PublishOutcome, ServerInfo, SortKey, SsyncError, StorageFeatures, StorageStats, SyncResult,
    TrashItem, UploadRequest, UploadResult, UploadStatus, VaultState, VaultStatus,
};
pub use ssync_core::pairing::{
    ClaimedDeviceCredentials, DevicePairing, QrCodeData, RegisteredDevice,
};

#[uniffi::remote(Enum)]
enum GcMode {
    Plan,
    Sweep,
}
#[uniffi::remote(Record)]
struct StorageFeatures {
    checkpoint: bool,
    max_checkpoint_bytes: Option<u64>,
    gc: Option<GcMode>,
}
#[uniffi::remote(Record)]
struct GcStatus {
    plan: String,
    state: String,
    head: u64,
    epoch: u64,
    marked_ids: u64,
    candidate_ids: Option<u64>,
    candidate_bytes: Option<u64>,
    sweepable: bool,
    reason: Option<String>,
    not_before: Option<u64>,
    expires_at: Option<u64>,
    manifest_digest: Option<String>,
}
#[uniffi::remote(Record)]
struct GcCandidate {
    id: String,
    bytes: u64,
}
#[uniffi::remote(Record)]
struct GcLivePreview {
    live_ids: u64,
    cursor: u64,
}
#[uniffi::remote(Record)]
struct LocalCompactionReport {
    bytes_before: u64,
    bytes_after: u64,
    reclaimed_bytes: u64,
    pruned_frames: u64,
}
#[uniffi::remote(Record)]
struct GcPendingSnapshot {
    scope: String,
    generation: String,
    manifest: String,
    request_id: String,
    head: u64,
}
#[uniffi::remote(Record)]
struct GcMismatchedRecord {
    scope: String,
    generation: String,
    manifest: String,
    request_id: String,
    head: u64,
    recorded_vault_etag: String,
    current_vault_etag: String,
    fingerprint: String,
    confirmation: String,
}
#[uniffi::remote(Record)]
struct GcReport {
    plan: String,
    manifest: String,
    request_id: String,
    state: String,
    head: u64,
    declared_ids: u64,
    pages: u64,
    digest: String,
    status: GcStatus,
    candidates: Vec<GcCandidate>,
    candidate_count: u64,
    candidate_bytes: u64,
    candidates_truncated: bool,
}
#[uniffi::remote(Enum)]
enum PublishOutcome {
    Unsupported,
    Empty,
    NotCurrent,
    Unverified,
    /// The local catalog is not the faithful replay of the verified prefix;
    /// a full replay must run before publishing can resume.
    Diverged,
    TooLarge,
    Published {
        seq: u64,
        etag: String,
    },
    Superseded {
        seq: u64,
    },
    Unresolved,
}
#[uniffi::remote(Enum)]
enum GcInspection {
    Unsupported,
    NotCurrent,
    Done(GcReport),
}

#[uniffi::remote(Record)]
struct GcSweepReport {
    plan: String,
    manifest_digest: String,
    request_id: String,
    etag: String,
    head: u64,
    declared_ids: u64,
    reclaimed_ids: u64,
    reclaimed_bytes: u64,
}

#[uniffi::remote(Enum)]
enum GcSweepOutcome {
    Unsupported,
    NotCurrent,
    NotSweepable {
        plan: String,
        manifest_digest: Option<String>,
        reason: Option<String>,
        not_before: Option<u64>,
        candidate_count: u64,
        candidate_bytes: u64,
    },
    Swept(GcSweepReport),
}

#[uniffi::remote(Enum)]
enum VaultState {
    NotConfigured,
    Locked,
    Unlocked,
}
// Managed store surface (wire contract §11). The sweep preview is look-only:
// sealing reclaims nothing, and cancel — of a staged value or of a sealed
// preview — is a purely local operation. The sweep confirmation is its own
// action: the reclaim of one sealed manifest exactly once per journaled
// request id, never a reservation admission.
#[uniffi::remote(Record)]
struct ManagedSweepEntry {
    id: String,
    generation: u64,
    state: String,
    length: u64,
}
#[uniffi::remote(Record)]
struct ManagedSweepManifest {
    manifest: String,
    sealed_at: u64,
    entries: Vec<ManagedSweepEntry>,
}
#[uniffi::remote(Record)]
struct ManagedReceiptEntry {
    id: String,
    target: String,
    length: u64,
    generation: u64,
}
#[uniffi::remote(Record)]
struct ManagedSweepReceipt {
    manifest: String,
    request: String,
    reclaimed_at: u64,
    entries: Vec<ManagedReceiptEntry>,
}
#[uniffi::remote(Record)]
struct ManagedSweepPending {
    manifest: String,
    request_id: String,
    created_s: i64,
}
#[uniffi::remote(Record)]
struct ManagedValue {
    reservation_id: String,
    target: String,
    length: u64,
    generation: u64,
}
#[uniffi::remote(Record)]
struct ManagedPending {
    reservation_id: String,
    target: String,
    length: u64,
    generation: u64,
    state: String,
    created_s: i64,
}
#[uniffi::remote(Enum)]
enum ManagedPreview {
    Unsupported,
    Done(ManagedSweepManifest),
}
#[uniffi::remote(Enum)]
enum ManagedStageOutcome {
    Unsupported,
    Staged(ManagedValue),
    Retained(ManagedValue),
}
#[uniffi::remote(Enum)]
enum ManagedConfirm {
    Unsupported,
    Gone,
    Incomplete,
    Confirmed(ManagedValue),
}
#[uniffi::remote(Enum)]
enum ManagedSweepOutcome {
    Unsupported,
    Absent,
    Retired,
    GracePending,
    Executed,
    Done(ManagedSweepReceipt),
}
#[uniffi::remote(Enum)]
enum ManagedReconciled {
    Resumable,
    Admitted,
    Interrupted,
    Gone,
    Unsupported,
    Unresolved,
}
#[uniffi::remote(Record)]
struct ManagedReconciliation {
    pending: ManagedPending,
    outcome: ManagedReconciled,
}
#[uniffi::remote(Enum)]
enum NodeKind {
    Dir,
    File,
}
#[uniffi::remote(Enum)]
enum SortKey {
    Name,
    Mtime,
    Size,
    TakenAt,
}
#[uniffi::remote(Enum)]
enum PinState {
    None,
    Pinned,
    Inherited,
}
#[uniffi::remote(Enum)]
enum LocalState {
    None,
    Partial,
    Full,
}

#[uniffi::remote(Record)]
struct Node {
    id: String,
    parent_id: String,
    name: String,
    display_name: String,
    kind: NodeKind,
    size: u64,
    mtime_ms: i64,
    mime: String,
    width: u32,
    height: u32,
    duration_ms: u64,
    taken_at_ms: i64,
    has_thumb: bool,
    pin: PinState,
    local: LocalState,
}
#[uniffi::remote(Record)]
struct ServerInfo {
    protocol: u32,
    server_version: String,
    vault_initialized: bool,
    blob_count: u64,
    blob_bytes: u64,
    log_head: u64,
    log_bytes: u64,
    disk_free_bytes: Option<u64>,
    disk_total_bytes: Option<u64>,
    disk_warning: Option<bool>,
    last_scrub_ms: Option<i64>,
    scrub_corrupt_count: Option<u64>,
    quota_bytes: Option<u64>,
    used_bytes: Option<u64>,
}
#[uniffi::remote(Record)]
struct VaultStatus {
    last_sync_at_ms: Option<i64>,
}
#[uniffi::remote(Record)]
struct DevicePairing {
    pairing_id: String,
    pairing_code: String,
    expires_at_ms: u64,
    role: String,
}
#[uniffi::remote(Record)]
struct RegisteredDevice {
    device_id: String,
    name: String,
    role: String,
    created_at_ms: Option<u64>,
    last_sync_at_ms: Option<u64>,
    is_current: bool,
    revocable: bool,
}
#[uniffi::remote(Record)]
struct ClaimedDeviceCredentials {
    server_url: String,
    device_id: String,
    device_name: String,
    role: String,
    token: String,
    created_at_ms: i64,
}
#[uniffi::remote(Record)]
struct QrCodeData {
    uri: String,
    pairing_id: String,
    pairing_code: String,
    expires_at_ms: i64,
    role: String,
    width: u32,
    modules: Vec<bool>,
    svg: String,
    terminal: String,
}
#[uniffi::remote(Record)]
struct SyncResult {
    head_seq: u64,
    applied_records: u64,
    rejected_records: u64,
    changed: bool,
}
#[uniffi::remote(Record)]
struct FolderStats {
    file_count: u64,
    dir_count: u64,
    total_bytes: u64,
    local_bytes: u64,
}
#[uniffi::remote(Record)]
struct PinInfo {
    node: Node,
    file_count: u64,
    total_bytes: u64,
    local_file_count: u64,
    local_bytes: u64,
}
#[uniffi::remote(Record)]
struct PinProgress {
    downloaded_bytes: u64,
    stored_bytes: u64,
    remaining_bytes: u64,
    remaining_files: u64,
    failed_files: u64,
    done: bool,
}
#[uniffi::remote(Record)]
struct StorageStats {
    pinned_bytes: u64,
    cache_bytes: u64,
    thumb_bytes: u64,
    index_bytes: u64,
}

#[uniffi::remote(Error)]
enum SsyncError {
    NotConfigured,
    Locked,
    WrongPassword,
    Network(String),
    Unauthorized,
    Protocol(String),
    NotFound,
    InvalidArgument(String),
    Corrupt(String),
    NoSpace,
    Io(String),
    Cancelled,
    PolicyBlocked,
    AlreadyInitialized,
    Conflict(String),
    UploadBusy {
        retry_after: Option<std::time::Duration>,
    },
    RateLimited {
        retry_after: Option<std::time::Duration>,
    },
}
#[uniffi::remote(Error)]
enum CheckpointPublishError {
    Forbidden,
    Failed(SsyncError),
}

/// Do not let generated Kotlin data classes include credentials in their toString().
#[derive(uniffi::Enum)]
#[uniffi::export(Display)]
pub enum PasswordAuth {
    CurrentPassword { old: String },
    RecoveryKey { key: String },
}
impl std::fmt::Display for PasswordAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PasswordAuth([REDACTED])")
    }
}
impl From<PasswordAuth> for ssync_core::PasswordAuth {
    fn from(auth: PasswordAuth) -> Self {
        match auth {
            PasswordAuth::CurrentPassword { old } => Self::CurrentPassword { old },
            PasswordAuth::RecoveryKey { key } => Self::RecoveryKey { key },
        }
    }
}
#[uniffi::remote(Enum)]
enum ConflictKind {
    SameName,
    KindMismatch,
}
#[uniffi::remote(Enum)]
enum ConflictPolicy {
    Skip,
    Overwrite,
    KeepBoth,
}
#[uniffi::remote(Enum)]
enum UploadStatus {
    Uploaded,
    Skipped,
    Overwritten,
    KeptBoth,
}
#[uniffi::remote(Record)]
struct UploadRequest {
    parent_id: String,
    name: String,
    mime: String,
    size: u64,
    mtime_ms: i64,
    taken_at_ms: i64,
    width: u32,
    height: u32,
    duration_ms: u64,
    thumb: Option<Vec<u8>>,
    conflict_policy: ConflictPolicy,
}
#[uniffi::remote(Record)]
struct UploadResult {
    status: UploadStatus,
    node: Node,
}

// Fixed arrays and usize do not cross the ABI. Use bytes and a fixed-width index.
#[derive(uniffi::Record)]
pub struct UploadCandidate {
    pub relative_path: String,
    pub kind: NodeKind,
    pub size: u64,
    pub mtime_ms: i64,
    pub content_hash: Option<Vec<u8>>,
}
#[derive(uniffi::Record)]
pub struct UploadConflict {
    pub index: u64,
    pub relative_path: String,
    pub conflict_kind: ConflictKind,
    pub existing_node: Node,
    pub likely_identical: bool,
}

/// Keyless view of the authenticated file manifest; never marshal the FK to a UI record.
#[derive(uniffi::Record)]
pub struct FileSource {
    pub size: u64,
    pub chunk_size: u32,
    pub chunk_ids: Vec<u8>,
    pub content_hash: Vec<u8>,
    pub thumb: Option<SourceThumb>,
    pub media: Option<SourceMedia>,
}
#[derive(uniffi::Record)]
pub struct SourceThumb {
    pub blob_id: Vec<u8>,
    pub width: u32,
    pub height: u32,
}
#[derive(uniffi::Record)]
pub struct SourceMedia {
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
    pub taken_at_ms: i64,
}
/// Versioned source metadata, with hex node IDs as in the browse API.
#[derive(uniffi::Record)]
pub struct NodeSource {
    pub id: String,
    pub parent_id: String,
    pub name: String,
    pub kind: NodeKind,
    pub mtime_ms: i64,
    pub seq: u64,
    pub file: Option<FileSource>,
}

#[uniffi::remote(Enum)]
enum NodeLifecycle {
    Live,
    Trashed,
    Purged,
}

#[uniffi::remote(Record)]
struct TrashItem {
    node: Node,
    original_parent_id: String,
    original_parent_path: String,
    trashed_seq: u64,
    trashed_at_ms: i64,
}

#[uniffi::remote(Record)]
struct NodeVersion {
    node_id: String,
    version_seq: u64,
    source_seq: u64,
    source_op: u32,
    name: String,
    parent_id: String,
    parent_path: String,
    kind: NodeKind,
    size: u64,
    mtime_ms: i64,
    created_at_ms: i64,
    device_name: String,
    content_hash_hex: String,
    has_thumb: bool,
    is_current_head: bool,
    lifecycle: NodeLifecycle,
}

#[uniffi::remote(Record)]
struct DeletedNode {
    id: String,
    name: String,
    kind: NodeKind,
    size: u64,
    mtime_ms: i64,
    deleted_seq: u64,
    deleted_at_ms: i64,
    device_name: String,
    original_parent_id: String,
    original_parent_path: String,
    version_count: u32,
}
