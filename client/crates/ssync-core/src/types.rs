use std::io;

pub const ROOT_ID: &str = "00000000000000000000000000000000";
pub const DEFAULT_VERSION_HISTORY_LIMIT: u32 = 5;
pub const MIN_VERSION_HISTORY_LIMIT: u32 = 1;
pub const MAX_VERSION_HISTORY_LIMIT: u32 = 50;
pub type Result<T> = std::result::Result<T, SsyncError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeLifecycle {
    Live,
    Trashed,
    Purged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashItem {
    pub node: Node,
    pub original_parent_id: String,
    pub original_parent_path: String,
    pub trashed_seq: u64,
    pub trashed_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeVersion {
    pub node_id: String,
    pub version_seq: u64,
    pub source_seq: u64,
    pub source_op: u32,
    pub name: String,
    pub parent_id: String,
    pub parent_path: String,
    pub kind: NodeKind,
    pub size: u64,
    pub mtime_ms: i64,
    pub created_at_ms: i64,
    pub device_name: String,
    pub content_hash_hex: String,
    pub has_thumb: bool,
    pub is_current_head: bool,
    pub lifecycle: NodeLifecycle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedNode {
    pub id: String,
    pub name: String,
    pub kind: NodeKind,
    pub size: u64,
    pub mtime_ms: i64,
    pub deleted_seq: u64,
    pub deleted_at_ms: i64,
    pub device_name: String,
    pub original_parent_id: String,
    pub original_parent_path: String,
    pub version_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultState {
    NotConfigured,
    Locked,
    Unlocked,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Dir,
    File,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Mtime,
    Size,
    TakenAt,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinState {
    None,
    Pinned,
    Inherited,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalState {
    None,
    Partial,
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub id: String,
    pub parent_id: String,
    pub name: String,
    pub display_name: String,
    pub kind: NodeKind,
    pub size: u64,
    pub mtime_ms: i64,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
    pub taken_at_ms: i64,
    pub has_thumb: bool,
    pub pin: PinState,
    pub local: LocalState,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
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

/// Local vault status (as shown by `ssync status`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VaultStatus {
    pub last_sync_at_ms: Option<i64>,
}

pub enum PasswordAuth {
    CurrentPassword { old: String },
    RecoveryKey { key: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictPolicy {
    Skip,
    Overwrite,
    KeepBoth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadStatus {
    Uploaded,
    Skipped,
    Overwritten,
    KeptBoth,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadResult {
    pub status: UploadStatus,
    pub node: Node,
}

/// Work classes of the persistent transfer queue (CLIENT_API §7.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferKind {
    Upload,
}
/// `Queued` work is resumable: its chunk journal is durable. `Running` is only observed
/// after an interrupted process; the next driver adopts it. `Done`/`Failed`/`Cancelled`
/// are terminal until `transfer_resume` re-queues a failed or cancelled job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferState {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}
/// One durable queue row. `node_id` is the reserved node while queued and the published
/// node once done. Names are returned to the caller only; at rest they exist inside the
/// SQLCipher store. `error` is the last failure of a `Failed` job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferJob {
    pub id: u64,
    pub kind: TransferKind,
    pub state: TransferState,
    pub parent_id: String,
    pub name: String,
    pub size: u64,
    pub bytes_done: u64,
    pub node_id: String,
    pub error: Option<String>,
}

pub struct UploadRequest {
    pub parent_id: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub mtime_ms: i64,
    pub taken_at_ms: i64,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
    pub thumb: Option<Vec<u8>>,
    pub conflict_policy: ConflictPolicy,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncResult {
    pub head_seq: u64,
    pub applied_records: u64,
    pub rejected_records: u64,
    pub changed: bool,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderStats {
    pub file_count: u64,
    pub dir_count: u64,
    pub total_bytes: u64,
    pub local_bytes: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinInfo {
    pub node: Node,
    pub file_count: u64,
    pub total_bytes: u64,
    pub local_file_count: u64,
    pub local_bytes: u64,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PinProgress {
    /// Response-body bytes received by this call, including batch frame headers
    /// and bodies of missing, rejected or failed blobs. Network accounting only.
    pub downloaded_bytes: u64,
    /// Ciphertext bytes this call received, authenticated and newly stored locally.
    /// Zero means the call made no local download progress.
    pub stored_bytes: u64,
    pub remaining_bytes: u64,
    pub remaining_files: u64,
    pub failed_files: u64,
    pub done: bool,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StorageStats {
    pub pinned_bytes: u64,
    pub cache_bytes: u64,
    pub thumb_bytes: u64,
    pub index_bytes: u64,
}

/// Durable queue that can record a secondary cleanup diagnostic when an
/// interrupted run cannot normalize `Running` rows back to `Queued`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueKind {
    Transfer,
    Export,
}

/// Non-sensitive classification of a local queue-cleanup failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupFailureKind {
    Locked,
    NoSpace,
    Corrupt,
    Io,
    Other,
}

impl CleanupFailureKind {
    pub(crate) fn from_error(err: &SsyncError) -> Self {
        match err {
            SsyncError::Locked => Self::Locked,
            SsyncError::NoSpace => Self::NoSpace,
            SsyncError::Corrupt(_) => Self::Corrupt,
            SsyncError::Io(_) => Self::Io,
            _ => Self::Other,
        }
    }
}

/// Secondary diagnostic recorded when an interrupted queue driver fails to
/// reset `Running` rows back to `Queued`. Preserved alongside the primary
/// error returned by the driver without masking cancellation or exposing
/// sensitive local details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueCleanupDiagnostic {
    pub queue: QueueKind,
    pub cleanup_error: CleanupFailureKind,
    pub primary_cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SsyncError {
    #[error("not configured")]
    NotConfigured,
    #[error("locked")]
    Locked,
    #[error("wrong password or key")]
    WrongPassword,
    #[error("network: {0}")]
    Network(String),
    #[error("unauthorized")]
    Unauthorized,
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("not found")]
    NotFound,
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("corrupt: {0}")]
    Corrupt(String),
    #[error("out of space")]
    NoSpace,
    #[error("I/O: {0}")]
    Io(String),
    #[error("cancelled")]
    Cancelled,
    #[error("transfer blocked by policy")]
    PolicyBlocked,
    #[error("vault is already initialized")]
    AlreadyInitialized,
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("upload_busy")]
    UploadBusy {
        retry_after: Option<std::time::Duration>,
    },
    #[error("rate_limited")]
    RateLimited {
        retry_after: Option<std::time::Duration>,
    },
}
impl From<io::Error> for SsyncError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::NoSpace,
            _ => Self::Io(e.to_string()),
        }
    }
}
impl From<rusqlite::Error> for SsyncError {
    fn from(e: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode::*;
        match e.sqlite_error_code() {
            Some(DiskFull) => Self::NoSpace,
            Some(DatabaseCorrupt | NotADatabase) => Self::Corrupt(e.to_string()),
            _ => Self::Io(e.to_string()),
        }
    }
}
impl From<ssync_format::Error> for SsyncError {
    fn from(e: ssync_format::Error) -> Self {
        use ssync_format::Error::*;
        match e {
            WrongPassword | WrongRecoveryKey => Self::WrongPassword,
            InvalidRecoveryText => Self::InvalidArgument(e.to_string()),
            Random | Kdf => Self::Io(e.to_string()),
            _ => Self::Corrupt(e.to_string()),
        }
    }
}
impl From<ssync_net::RemoteError> for SsyncError {
    fn from(e: ssync_net::RemoteError) -> Self {
        use ssync_net::RemoteError::*;
        match e {
            Unauthorized => Self::Unauthorized,
            NotFound => Self::NotFound,
            InsufficientStorage => Self::NoSpace,
            Network(s) => Self::Network(s),
            HashMismatch => Self::Corrupt(e.to_string()),
            BadRequest(s) => Self::InvalidArgument(s),
            RateLimited { code, retry_after } if code == "upload_busy" => {
                Self::UploadBusy { retry_after }
            }
            RateLimited { code, retry_after } if code == "rate_limited" => {
                Self::RateLimited { retry_after }
            }
            _ => Self::Protocol(e.to_string()),
        }
    }
}
