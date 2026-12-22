//! Blocking UniFFI surface for CLIENT_API sections 2-3. All vault state belongs to ssync-core.
uniffi::setup_scaffolding!();
mod focus;
mod parity;
pub use focus::{NetworkClass, PolicyBlock, TimeWindow, TransferPolicy};
#[cfg(test)]
mod tests;
pub use parity::{ByteSource, CancelToken, TransferProgress};
mod transfer;
pub use transfer::{
    ExportJob, ExportKind, TransferJob, TransferKind, TransferRunOptions, TransferSources,
    TransferState, UploadBusyPolicy,
};
mod types;
use std::sync::Arc;
pub use types::*;

type Result<T> = std::result::Result<T, SsyncError>;

/// The managed store surface (wire contract §11): reserve/stage/admit value
/// uploads against a live v2 server, with the exact-confirmation identity
/// check, the local-only cancel, the look-only sweep preview, and the
/// separate sweep confirmation that reclaims a sealed manifest through the
/// sweep route exactly once per journaled request id — all reconciled across
/// restarts by the SQLCipher pending journal. The server controls its own
/// eligibility: this client never deletes and never admits on a sweep path.
#[derive(uniffi::Object)]
pub struct ManagedVault(ssync_core::ManagedVault);

#[uniffi::export]
impl ManagedVault {
    /// Open against a live v2 server. `data_dir` holds the encrypted pending
    /// journal (keyed by the token), never plaintext copies.
    #[uniffi::constructor]
    pub fn open(data_dir: String, url: String, token: String) -> Result<Arc<Self>> {
        Ok(Arc::new(Self(ssync_core::ManagedVault::open(
            data_dir, url, token,
        )?)))
    }
}

#[derive(uniffi::Object)]
pub struct FileReader(ssync_core::FileReader);

#[uniffi::export]
impl FileReader {
    pub fn size(&self) -> Result<u64> {
        self.0.size()
    }
    pub fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>> {
        self.0.read(offset, len)
    }
    pub fn read_next(&self, len: u32) -> Result<Vec<u8>> {
        self.0.read_next(len)
    }
}

#[derive(uniffi::Object)]
pub struct Vault(ssync_core::Vault);

#[uniffi::export]
impl Vault {
    #[uniffi::constructor]
    pub fn open(data_dir: String, cache_dir: String) -> Result<Arc<Self>> {
        Ok(Arc::new(Self(ssync_core::Vault::open(
            data_dir, cache_dir,
        )?)))
    }
    pub fn state(&self) -> VaultState {
        self.0.state()
    }
    pub fn probe_server(&self, url: String, token: String) -> Result<ServerInfo> {
        self.0.probe_server(url, token)
    }
    pub fn configure(&self, url: String, token: String, device_name: String) -> Result<()> {
        self.0.configure(url, token, device_name)
    }
    pub fn unlock_with_password(&self, password: String) -> Result<()> {
        self.0.unlock_with_password(password)
    }
    pub fn unlock_with_recovery_key(&self, recovery_key: String) -> Result<()> {
        self.0.unlock_with_recovery_key(recovery_key)
    }
    pub fn export_session_key(&self) -> Result<Vec<u8>> {
        self.0.export_session_key()
    }
    pub fn unlock_with_session_key(&self, key: Vec<u8>) -> Result<()> {
        self.0.unlock_with_session_key(key)
    }
    pub fn lock(&self) -> Result<()> {
        self.0.lock()
    }
    pub fn reset(&self) -> Result<()> {
        self.0.reset()
    }
    pub fn sync_now(&self) -> Result<SyncResult> {
        self.0.sync_now()
    }
    pub fn wait_for_changes(&self, timeout_s: u32) -> Result<bool> {
        self.0.wait_for_changes(timeout_s)
    }
    pub fn list_children(
        &self,
        parent_id: String,
        sort: SortKey,
        descending: bool,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<Node>> {
        self.0
            .list_children(parent_id, sort, descending, offset, limit)
    }
    pub fn child_count(&self, parent_id: String) -> Result<u64> {
        self.0.child_count(parent_id)
    }
    pub fn get_node(&self, id: String) -> Result<Node> {
        self.0.get_node(id)
    }
    pub fn ancestors(&self, id: String) -> Result<Vec<Node>> {
        self.0.ancestors(id)
    }
    pub fn folder_stats(&self, id: String) -> Result<FolderStats> {
        self.0.folder_stats(id)
    }
    pub fn search(&self, query: String, offset: u32, limit: u32) -> Result<Vec<Node>> {
        self.0.search(query, offset, limit)
    }
    pub fn thumbnail(&self, id: String) -> Result<Option<Vec<u8>>> {
        self.0.thumbnail(id)
    }
    pub fn read_file(&self, id: String, offset: u64, len: u32) -> Result<Vec<u8>> {
        self.0.read_file(id, offset, len)
    }
    pub fn open_file(&self, id: String) -> Result<Arc<FileReader>> {
        Ok(Arc::new(FileReader(self.0.open_file(id)?)))
    }
    pub fn export_file(&self, id: String, dest_path: String) -> Result<()> {
        self.0.export_file(id, dest_path)
    }
    pub fn export_file_parallel(&self, id: String, dest_path: String) -> Result<()> {
        self.0.export_file_parallel(id, dest_path)
    }
    pub fn set_pinned(&self, id: String, pinned: bool) -> Result<()> {
        self.0.set_pinned(id, pinned)
    }
    pub fn set_space_reserve(&self, bytes: u64) -> Result<()> {
        self.0.set_space_reserve(bytes)
    }
    pub fn pin_count(&self) -> Result<u64> {
        self.0.pin_count()
    }
    pub fn list_pins(&self, offset: u32, limit: u32) -> Result<Vec<PinInfo>> {
        self.0.list_pins(offset, limit)
    }
    pub fn pin_download_step(&self, max_bytes: u64) -> Result<PinProgress> {
        self.0.pin_download_step(max_bytes)
    }
    pub fn storage_stats(&self) -> Result<StorageStats> {
        self.0.storage_stats()
    }
    /// `GET /v1/storage/features`: `None` on a plain v1 server.
    pub fn storage_features(&self) -> Result<Option<StorageFeatures>> {
        self.0.storage_features()
    }
    /// Publish the encrypted checkpoint at the verified head. Never holds the
    /// session lock during network I/O; the app runs this off the UI thread.
    pub fn publish_checkpoint(&self) -> Result<PublishOutcome> {
        self.0.publish_checkpoint()
    }
    /// Standalone typed publication: the same flow as `publish_checkpoint`,
    /// except that the checkpoint PUT's `403` (`forbidden` / `read_only`) is
    /// thrown as `CheckpointPublishError::Forbidden`; a `404` stays the
    /// `Unsupported` outcome. Every other failure is `Failed(SsyncError)`.
    pub fn publish_checkpoint_typed(
        &self,
    ) -> std::result::Result<PublishOutcome, CheckpointPublishError> {
        self.0.publish_checkpoint_typed()
    }
    /// Session-scoped opt-in to trusting the checkpoint publisher when an
    /// empty catalog first syncs. The shared bearer alone is never trusted:
    /// without this consent the checkpoint slot is not even read and the sync
    /// replays the whole log. Reset by lock and by reset; never persisted.
    pub fn set_checkpoint_trust(&self, allow: bool) {
        self.0.set_checkpoint_trust(allow)
    }
    /// Whether this session currently trusts the checkpoint publisher.
    pub fn checkpoint_trust(&self) -> bool {
        self.0.checkpoint_trust()
    }
    /// Local-only summary of what a GC declaration would cover.
    pub fn gc_live_preview(&self) -> Result<GcLivePreview> {
        self.0.gc_live_preview()
    }
    /// The confirmed GC action: declare the current-only live set, seal the
    /// plan and fetch the candidate report. Consent belongs to the caller.
    pub fn gc_declare(&self) -> Result<GcInspection> {
        self.0.gc_declare()
    }
    /// Retry an existing displayed GC declaration by its exact manifest and
    /// request identity. This never creates a replacement declaration.
    pub fn gc_declare_retry(&self, manifest: String, request_id: String) -> Result<GcInspection> {
        self.0.gc_declare_retry(&manifest, &request_id)
    }
    /// Read-only durable identity, scoped to this configuration. No network.
    pub fn gc_declare_mismatched(&self) -> Result<Option<GcMismatchedRecord>> {
        self.0.gc_declare_mismatched()
    }

    pub fn gc_declare_recover_mismatched(
        &self,
        expected: GcMismatchedRecord,
        confirmation: String,
    ) -> Result<()> {
        self.0
            .gc_declare_recover_mismatched(expected, &confirmation)
    }

    pub fn gc_declare_pending(&self) -> Result<Option<GcPendingSnapshot>> {
        self.0.gc_declare_pending()
    }
    /// Atomically compare the displayed scope/generation/pair/head and retry.
    pub fn gc_declare_retry_if_current(&self, expected: GcPendingSnapshot) -> Result<GcInspection> {
        self.0.gc_declare_retry_if_current(expected)
    }
    /// `gc_declare` under a sticky cancel token (additive; `gc_declare` is
    /// unchanged). Resumes a pending declaration exactly or, when none is
    /// pending, freezes a new one and persists its identity before the first
    /// mutating request. Every phase (lock/lane wait, capability, head read,
    /// freeze, connect, send, reply, retry backoff) stops on `cancel`; after
    /// cancellation nothing more is sent and the journal is not changed. A
    /// frozen identity is kept for an exact replay. Returns `Cancelled`.
    pub fn gc_declare_cancellable(&self, cancel: Arc<CancelToken>) -> Result<GcInspection> {
        self.0.gc_declare_cancellable(&cancel.0)
    }
    /// `gc_declare_retry_if_current` under a sticky cancel token: the same
    /// atomic snapshot compare, then every phase (lock wait, capability,
    /// connect, send, reply, retry backoff) stops on `cancel`, nothing more is
    /// sent and the journal is not changed after cancellation. The frozen
    /// identity is kept for an exact replay. Returns `Cancelled`.
    pub fn gc_declare_retry_if_current_cancellable(
        &self,
        expected: GcPendingSnapshot,
        cancel: Arc<CancelToken>,
    ) -> Result<GcInspection> {
        self.0
            .gc_declare_retry_if_current_cancellable(expected, &cancel.0)
    }
    /// Local-only atomic compare-and-forget; never aborts a server plan.
    pub fn gc_declare_forget_if_current(&self, expected: GcPendingSnapshot) -> Result<()> {
        self.0.gc_declare_forget_if_current(expected)
    }
    /// Local-only atomic compare-and-discard of the exact displayed snapshot,
    /// without the current-head fence: a stale-head record can be removed on
    /// purpose. Missing, settled or replacement records are `Conflict`.
    pub fn gc_declare_discard_if_current(&self, expected: GcPendingSnapshot) -> Result<()> {
        self.0.gc_declare_discard_if_current(expected)
    }
    pub fn clear_cache(&self) -> Result<u64> {
        self.0.clear_cache()
    }
    pub fn evict_cache(&self, bytes_to_free: u64) -> Result<u64> {
        self.0.evict_cache(bytes_to_free)
    }
    /// Prune orphaned local frame payloads, optimize FTS5 segments, and VACUUM SQLCipher `store.db`.
    pub fn compact_local_store(&self) -> Result<LocalCompactionReport> {
        self.0.compact_local_store()
    }
    /// Enable or disable Content-Defined Chunking (`FileInfo` `format_version = 3` FastCDC).
    pub fn set_cdc_chunking(&self, enabled: bool) -> Result<()> {
        self.0.set_cdc_chunking(enabled)
    }
    /// Whether FastCDC variable chunking (`format_version = 3`) is enabled.
    pub fn cdc_chunking(&self) -> Result<bool> {
        self.0.cdc_chunking()
    }
    /// Declare a sweep-capable `history-and-reservations` GC plan covering live files, Trash,
    /// Version History, and pending local upload reservations.
    pub fn gc_declare_for_sweep(&self) -> Result<GcInspection> {
        self.0.gc_declare_for_sweep()
    }
    /// Execute physical reclamation (`POST /v2/gc/plans/{id}/sweep`) for a sealed plan.
    pub fn gc_sweep_plan(
        &self,
        plan_id: String,
        manifest_digest: String,
        request_id: Option<String>,
    ) -> Result<GcSweepOutcome> {
        self.0
            .gc_sweep_plan(&plan_id, &manifest_digest, request_id.as_deref())
    }
    /// Declare a `history-and-reservations` GC plan and execute physical sweep when sweepable.
    pub fn gc_declare_and_sweep(&self) -> Result<GcSweepOutcome> {
        self.0.gc_declare_and_sweep()
    }
    pub fn vault_status(&self) -> Result<VaultStatus> {
        self.0.vault_status()
    }
    pub fn last_sync_at_ms(&self) -> Result<Option<i64>> {
        self.0.last_sync_at_ms()
    }
    pub fn create_device_pairing(
        &self,
        name_hint: Option<String>,
        role: String,
        ttl_seconds: u32,
    ) -> Result<QrCodeData> {
        self.0.create_device_pairing(name_hint, role, ttl_seconds)
    }
    pub fn claim_device_pairing(
        &self,
        pairing_uri: String,
        device_name: String,
    ) -> Result<ClaimedDeviceCredentials> {
        self.0.claim_device_pairing(pairing_uri, device_name)
    }
    pub fn join_with_pairing_uri(
        &self,
        pairing_uri: String,
        device_name: String,
    ) -> Result<ClaimedDeviceCredentials> {
        self.0.join_with_pairing_uri(pairing_uri, device_name)
    }
    pub fn list_devices(&self) -> Result<Vec<RegisteredDevice>> {
        self.0.list_devices()
    }
    pub fn revoke_device(&self, device_id: String) -> Result<()> {
        self.0.revoke_device(device_id)
    }
}
