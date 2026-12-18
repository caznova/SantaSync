use super::*;

#[uniffi::export(rust, foreign)]
#[allow(clippy::len_without_is_empty)]
pub trait ByteSource: Send + Sync {
    fn len(&self) -> Result<u64>;
    fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>>;
}
#[uniffi::export(rust, foreign)]
pub trait TransferProgress: Send + Sync {
    fn on_progress(&self, bytes_done: u64, total_bytes: u64);
}
pub(super) struct Source(pub(crate) Arc<dyn ByteSource>);
impl ssync_core::ByteSource for Source {
    fn len(&self) -> Result<u64> {
        self.0.len()
    }
    fn read(&self, offset: u64, len: u32) -> Result<Vec<u8>> {
        self.0.read(offset, len)
    }
}
pub(super) struct Progress(pub(crate) Arc<dyn TransferProgress>);
impl ssync_core::TransferProgress for Progress {
    fn on_progress(&self, done: u64, total: u64) {
        self.0.on_progress(done, total);
    }
}

#[derive(uniffi::Object, Default)]
pub struct CancelToken(pub(crate) ssync_core::CancelToken);
#[uniffi::export]
impl CancelToken {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    pub fn cancel(&self) {
        self.0.cancel();
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
}

#[uniffi::export]
impl Vault {
    pub fn server_stats(&self) -> Result<ServerInfo> {
        self.0.server_stats()
    }
    pub fn create_vault(
        &self,
        url: String,
        token: String,
        device_name: String,
        password: String,
    ) -> Result<String> {
        self.0.create_vault(url, token, device_name, password)
    }
    pub fn change_password(&self, auth: PasswordAuth, new_password: String) -> Result<()> {
        self.0.change_password(auth.into(), new_password)
    }
    pub fn rotate_recovery_key(&self, auth: PasswordAuth) -> Result<String> {
        self.0.rotate_recovery_key(auth.into())
    }
    pub fn create_folder(&self, parent_id: String, name: String) -> Result<Node> {
        self.0.create_folder(parent_id, name)
    }
    pub fn rename_node(&self, id: String, new_name: String) -> Result<Node> {
        self.0.rename_node(id, new_name)
    }
    pub fn move_nodes(&self, ids: Vec<String>, dest_parent_id: String) -> Result<Vec<Node>> {
        self.0.move_nodes(ids, dest_parent_id)
    }
    pub fn delete_nodes(&self, ids: Vec<String>) -> Result<u64> {
        self.0.delete_nodes(ids)
    }
    pub fn version_history_limit(&self) -> Result<u32> {
        self.0.version_history_limit()
    }
    pub fn set_version_history_limit(&self, limit: u32) -> Result<()> {
        self.0.set_version_history_limit(limit)
    }
    pub fn trash_nodes(&self, ids: Vec<String>) -> Result<u64> {
        self.0.trash_nodes(ids)
    }
    pub fn trash_count(&self) -> Result<u64> {
        self.0.trash_count()
    }
    pub fn list_trash(&self, offset: u32, limit: u32) -> Result<Vec<TrashItem>> {
        self.0.list_trash(offset, limit)
    }
    pub fn restore_trash_nodes(&self, ids: Vec<String>) -> Result<Vec<Node>> {
        self.0.restore_trash_nodes(ids)
    }
    pub fn purge_trash_nodes(&self, ids: Vec<String>) -> Result<u64> {
        self.0.purge_trash_nodes(ids)
    }
    pub fn empty_trash(&self) -> Result<u64> {
        self.0.empty_trash()
    }
    pub fn list_node_versions(&self, id: String) -> Result<Vec<NodeVersion>> {
        self.0.list_node_versions(id)
    }
    pub fn deleted_node_count(&self, parent_id: Option<String>) -> Result<u64> {
        self.0.deleted_node_count(parent_id)
    }
    pub fn list_deleted_nodes(
        &self,
        parent_id: Option<String>,
        query: Option<String>,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<DeletedNode>> {
        self.0.list_deleted_nodes(parent_id, query, offset, limit)
    }
    pub fn restore_node_version(&self, id: String, version_seq: u64) -> Result<Node> {
        self.0.restore_node_version(id, version_seq)
    }
    pub fn open_node_version(&self, id: String, version_seq: u64) -> Result<Arc<FileReader>> {
        Ok(Arc::new(FileReader(
            self.0.open_node_version(id, version_seq)?,
        )))
    }
    pub fn read_node_version_range(
        &self,
        id: String,
        version_seq: u64,
        offset: u64,
        len: u32,
    ) -> Result<Vec<u8>> {
        self.0
            .read_node_version_range(id, version_seq, offset, len)
    }
    pub fn node_version_thumbnail(&self, id: String, version_seq: u64) -> Result<Option<Vec<u8>>> {
        self.0.node_version_thumbnail(id, version_seq)
    }
    pub fn export_node_version(
        &self,
        id: String,
        version_seq: u64,
        dest_path: String,
    ) -> Result<()> {
        self.0.export_node_version(id, version_seq, dest_path)
    }
    pub fn read_file_range(&self, id: String, offset: u64, len: u32) -> Result<Vec<u8>> {
        self.0.read_file_range(id, offset, len)
    }
    pub fn set_transfer_limits(&self, max_upload_bps: u64, max_download_bps: u64) -> Result<()> {
        self.0.set_transfer_limits(max_upload_bps, max_download_bps)
    }
    pub fn upload_stream(
        &self,
        req: UploadRequest,
        source: Arc<dyn ByteSource>,
        progress: Arc<dyn TransferProgress>,
        cancel: Arc<CancelToken>,
    ) -> Result<UploadResult> {
        self.0
            .upload_stream(req, &Source(source), &Progress(progress), &cancel.0)
    }
    pub fn resolve_dir_path(&self, remote_dir: String) -> Result<Option<String>> {
        self.0.resolve_dir_path(&remote_dir)
    }
    pub fn is_descendant(&self, ancestor_id: String, candidate_id: String) -> Result<bool> {
        self.0.is_descendant(&ancestor_id, &candidate_id)
    }
    pub fn node_source(&self, id: String) -> Result<NodeSource> {
        let src = self.0.node_source(&id)?;
        Ok(NodeSource {
            id,
            parent_id: hex::encode(src.parent_id),
            name: src.name,
            kind: src.kind,
            mtime_ms: src.mtime_ms,
            seq: src.seq,
            file: src.file.map(|mut f| FileSource {
                size: f.size,
                chunk_size: f.chunk_size,
                content_hash: std::mem::take(&mut f.content_hash),
                chunk_ids: std::mem::take(&mut f.chunk_ids),
                thumb: f.thumb.take().map(|t| SourceThumb {
                    blob_id: t.blob_id,
                    width: t.width,
                    height: t.height,
                }),
                media: f.media.take().map(|m| SourceMedia {
                    mime: m.mime,
                    width: m.width,
                    height: m.height,
                    duration_ms: m.duration_ms,
                    taken_at_ms: m.taken_at_ms,
                }),
            }),
        })
    }
    pub fn lookup_exact_children(&self, parent_id: String, name: String) -> Result<Vec<Node>> {
        self.0.lookup_exact_children(&parent_id, &name)
    }
    pub fn check_upload_conflicts(
        &self,
        parent_id: String,
        candidates: Vec<UploadCandidate>,
    ) -> Result<Vec<UploadConflict>> {
        match self.state() {
            VaultState::NotConfigured => return Err(SsyncError::NotConfigured),
            VaultState::Locked => return Err(SsyncError::Locked),
            VaultState::Unlocked => (),
        }
        let candidates = candidates
            .into_iter()
            .map(|c| {
                Ok(ssync_core::UploadCandidate {
                    relative_path: c.relative_path,
                    kind: c.kind,
                    size: c.size,
                    mtime_ms: c.mtime_ms,
                    content_hash: c
                        .content_hash
                        .map(|b| {
                            b.try_into().map_err(|_| {
                                SsyncError::InvalidArgument("expected 32 byte content hash".into())
                            })
                        })
                        .transpose()?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(self
            .0
            .check_upload_conflicts(&parent_id, &candidates)?
            .into_iter()
            .map(|c| UploadConflict {
                index: c.index as u64,
                relative_path: c.relative_path,
                conflict_kind: c.conflict_kind,
                existing_node: c.existing_node,
                likely_identical: c.likely_identical,
            })
            .collect())
    }
}

/// Managed store methods live beside the stream adapters because staging
/// streams through the same foreign `ByteSource`. Managed types themselves
/// are the core records/enums re-exported in `types`.
#[uniffi::export]
impl ManagedVault {
    pub fn shutdown(&self) {
        self.0.shutdown();
    }

    /// What a legacy v1 server would answer: no managed surface, no preview.
    pub fn preview(&self) -> Result<ManagedPreview> {
        self.0.preview()
    }
    /// Reserve and stage a value's bytes (at most 16 MiB). `Retained` when
    /// the same bytes are already durably admitted: nothing is re-staged.
    pub fn stage(
        &self,
        source: Arc<dyn ByteSource>,
        cancel: Arc<CancelToken>,
    ) -> Result<ManagedStageOutcome> {
        self.0.stage(&Source(source), &cancel.0)
    }
    /// Admit exactly the pending identity. `Gone` / `Incomplete` / `Confirmed`
    /// are all durable answers; `NotFound` means the identity was never
    /// pending and nothing was sent.
    pub fn confirm(
        &self,
        reservation_id: String,
        target: String,
        length: u64,
        cancel: Arc<CancelToken>,
    ) -> Result<ManagedConfirm> {
        self.0.confirm(&reservation_id, &target, length, &cancel.0)
    }
    /// Local-only: drops the pending journal row and sends nothing; the
    /// server's sealed sweep reclaims the reservation after its lease.
    pub fn cancel(&self, reservation_id: String) -> Result<ManagedPending> {
        self.0.cancel(&reservation_id)
    }
    /// The confirmed sweep: reclaim one sealed manifest exactly once — the
    /// second step of the preview/reclaim protocol, calling the sweep route,
    /// never a reservation admission. The encrypted journal keeps the
    /// (manifest, request id) identity across a lost reply or a restart, and
    /// every retry carries the identical request id, so the committed
    /// receipt replays instead of a second execution.
    pub fn sweep_confirm(
        &self,
        manifest: String,
        cancel: Arc<CancelToken>,
    ) -> Result<ManagedSweepOutcome> {
        self.0
            .sweep_confirm(&manifest, &cancel.0)
            .map_err(managed_sweep_error)
    }
    /// Local-only: drops a pending sweep identity and sends nothing —
    /// cancelling a look never turns the sealed preview into a reclaim.
    pub fn sweep_cancel(&self, manifest: String) -> Result<ManagedSweepPending> {
        self.0.sweep_cancel(&manifest).map_err(managed_sweep_error)
    }
    /// The pending sweep identities this encrypted journal still holds.
    pub fn list_sweep_pending(&self) -> Result<Vec<ManagedSweepPending>> {
        self.0.list_sweep_pending().map_err(managed_sweep_error)
    }
    /// Re-read every pending row (one batch of at most 4096): only definite
    /// answers settle rows; uncertain ones stay for the next session.
    pub fn reconcile(&self) -> Result<Vec<ManagedReconciliation>> {
        self.0.reconcile()
    }
    /// The encrypted pending journal's current rows.
    pub fn list_pending(&self) -> Result<Vec<ManagedPending>> {
        self.0.list_pending()
    }
}

fn managed_sweep_error(error: SsyncError) -> SsyncError {
    match error {
        SsyncError::Io(_) => SsyncError::Io("managed sweep unavailable".into()),
        SsyncError::Corrupt(_) => SsyncError::Corrupt("managed sweep unavailable".into()),
        other => other,
    }
}
