package io.acaz.ssync

/** Deliberately implement (don't delegate) the interface: a new blocking entry point must make
 * an admission decision too. Closing a reader is always allowed, including after revocation. */
internal class ScopedVault(load: Lazy<SsyncVault>, private val owner: Installation) : SsyncVault {
    constructor(core: SsyncVault, owner: Installation) : this(lazyOf(core), owner)
    private val core by load
    private fun <T> call(block: SsyncVault.() -> T) = owner.call { core.block() }
    override fun state() = call { state() }
    override fun probe_server(url: String, token: String) = call { probe_server(url, token) }
    override fun configure(url: String, token: String, device_name: String) = call { configure(url, token, device_name) }
    override fun unlock_with_password(password: String) = call { unlock_with_password(password) }
    override fun unlock_with_recovery_key(recovery_key: String) = call { unlock_with_recovery_key(recovery_key) }
    override fun unlock_with_session_key(key: ByteArray) = call { unlock_with_session_key(key) }
    override fun export_session_key() = call { export_session_key() }
    override fun lock() = call { lock() }
    override fun reset() = call { reset() }
    override fun sync_now() = call { sync_now() }
    override fun wait_for_changes(timeout_s: UInt) = call { wait_for_changes(timeout_s) }
    override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt) =
        call { list_children(parent_id, sort, descending, offset, limit) }
    override fun child_count(parent_id: String) = call { child_count(parent_id) }
    override fun get_node(id: String) = call { get_node(id) }
    override fun ancestors(id: String) = call { ancestors(id) }
    override fun folder_stats(id: String) = call { folder_stats(id) }
    override fun search(query: String, offset: UInt, limit: UInt) = call { search(query, offset, limit) }
    override fun thumbnail(id: String) = call { thumbnail(id) }
    override fun read_file(id: String, offset: ULong, len: UInt) = call { read_file(id, offset, len) }
    override fun open_file(id: String): FileReader {
        val reader = call { open_file(id) }
        return object : FileReader by reader {
            override fun size() = owner.call { reader.size() }
            override fun read(offset: ULong, len: UInt) = owner.call { reader.read(offset, len) }
            override fun read_next(len: UInt) = owner.call { reader.read_next(len) }
        }
    }
    override fun export_file(id: String, dest_path: String) = call { export_file(id, dest_path) }
    override fun set_space_reserve(bytes: ULong) = call { set_space_reserve(bytes) }
    override fun set_pinned(id: String, pinned: Boolean) = call { set_pinned(id, pinned) }
    override fun list_pins(offset: UInt, limit: UInt) = call { list_pins(offset, limit) }
    override fun pin_count() = call { pin_count() }
    override fun pin_download_step(max_bytes: ULong) = call { pin_download_step(max_bytes) }
    override fun storage_stats() = call { storage_stats() }
    override fun clear_cache() = call { clear_cache() }
    override fun evict_cache(bytes_to_free: ULong) = call { evict_cache(bytes_to_free) }
    override fun createVault(url: String, token: String, device_name: String, password: String) =
        call { createVault(url, token, device_name, password) }
    override fun serverStats() = call { serverStats() }
    override fun changePassword(auth: PasswordChangeAuth, new_password: String) = call { changePassword(auth, new_password) }
    override fun rotateRecoveryKey(auth: PasswordChangeAuth) = call { rotateRecoveryKey(auth) }
    override fun createFolder(parent_id: String, name: String) = call { createFolder(parent_id, name) }
    override fun renameNode(id: String, new_name: String) = call { renameNode(id, new_name) }
    override fun deleteNodes(ids: List<String>) = call { deleteNodes(ids) }
    override fun moveNodes(ids: List<String>, dest_parent_id: String) = call { moveNodes(ids, dest_parent_id) }
    override fun lookupExactChildren(parent_id: String, name: String) = call { lookupExactChildren(parent_id, name) }
    override fun resolveDirPath(remote_dir: String) = call { resolveDirPath(remote_dir) }
    override fun checkUploadConflicts(parent_id: String, candidates: List<UploadCandidate>) =
        call { checkUploadConflicts(parent_id, candidates) }
    override fun uploadStream(
        parent_id: String, relative_path: String, size: ULong, mtime_ms: Long,
        policy: ConflictPolicy, source: UploadByteSource, thumb_jpeg: ByteArray?,
        cancel: UploadCancel?, progress: TransferListener?,
        mime: String, width: UInt, height: UInt, duration_ms: ULong, taken_at_ms: Long,
    ) = call { uploadStream(parent_id, relative_path, size, mtime_ms, policy, source, thumb_jpeg, cancel, progress, mime, width, height, duration_ms, taken_at_ms) }
    override fun setTransferLimits(max_upload_bps: ULong, max_download_bps: ULong) =
        call { setTransferLimits(max_upload_bps, max_download_bps) }
    override fun isDescendant(ancestor_id: String, candidate_id: String) = call { isDescendant(ancestor_id, candidate_id) }
    override fun readFileRange(id: String, offset: ULong, len: UInt) = call { readFileRange(id, offset, len) }

    override fun storageFeatures(): StorageFeatures? = call { storageFeatures() }
    override fun publishCheckpoint(): PublishOutcome = call { publishCheckpoint() }
    override fun gcLivePreview(): GcLivePreview = call { gcLivePreview() }
    override fun gcDeclare(): GcInspection = call { gcDeclare() }
    override fun managedPreview(): ManagedPreview = call { managedPreview() }
    override fun sweepConfirm(manifest: String): ManagedSweepOutcome = call { sweepConfirm(manifest) }
    override fun sweepCancel(manifest: String): ManagedSweepPending = call { sweepCancel(manifest) }
    override fun listSweepPending(): List<ManagedSweepPending> = call { listSweepPending() }
    override fun setCheckpointTrust(allow: Boolean) = call { setCheckpointTrust(allow) }
    override fun checkpointTrust(): Boolean = call { checkpointTrust() }

    override fun setActiveFolder(folder: String?) = call { setActiveFolder(folder) }
    override fun activeFolder(): String? = call { activeFolder() }
    override fun writerOptions(): WriterSettings = call { writerOptions() }
    override fun setWriterOptions(options: WriterSettings) = call { setWriterOptions(options) }
    override fun setTransferPolicy(policy: TransferPolicyConfig) = call { setTransferPolicy(policy) }
    override fun setNetworkClass(network: NetworkClassification) = call { setNetworkClass(network) }
    override fun transferPolicyBlock(): PolicyBlockReason? = call { transferPolicyBlock() }
    override fun transferEnqueue(
        parent_id: String,
        relative_path: String,
        size: ULong,
        mtime_ms: Long,
        policy: ConflictPolicy,
        thumb_jpeg: ByteArray?,
        mime: String,
        width: UInt,
        height: UInt,
        duration_ms: ULong,
        taken_at_ms: Long,
    ): ULong = call {
        transferEnqueue(parent_id, relative_path, size, mtime_ms, policy, thumb_jpeg, mime, width, height, duration_ms, taken_at_ms)
    }
    override fun transferList(offset: UInt, limit: UInt): List<TransferJobInfo> = call { transferList(offset, limit) }
    override fun transferCancel(job_id: ULong) = call { transferCancel(job_id) }
    override fun transferResume(job_id: ULong) = call { transferResume(job_id) }
    override fun transferRemove(job_id: ULong) = call { transferRemove(job_id) }
    override fun transferRunQueue(
        max_jobs: UInt,
        open_source: (ULong) -> UploadByteSource,
        progress: TransferListener?,
        cancel: UploadCancel?,
    ): UInt = call { transferRunQueue(max_jobs, open_source, progress, cancel) }

    override fun beginFocus(): String = call { beginFocus() }
    override fun replaceFocus(owner: String, revision: ULong, folder: String?, thumbnails: List<String>): Boolean =
        call { replaceFocus(owner, revision, folder, thumbnails) }
    override fun releaseFocus(owner: String): Boolean = call { releaseFocus(owner) }
    override fun thumbnailStep(owner: String): List<FocusedThumbnail> = call { thumbnailStep(owner) }
    override fun thumbnailStepBudgeted(owner: String, maxBytes: ULong): List<FocusedThumbnail> =
        call { thumbnailStepBudgeted(owner, maxBytes) }
    override fun exportEnqueueFile(node_id: String, dest_dir: String, name: String?): ULong = call { exportEnqueueFile(node_id, dest_dir, name) }
    override fun exportEnqueueTree(dir_id: String, dest_dir: String, name: String?): ULong = call { exportEnqueueTree(dir_id, dest_dir, name) }
    override fun exportList(offset: UInt, limit: UInt): List<ExportJobInfo> = call { exportList(offset, limit) }
    override fun exportCancel(job_id: ULong) = call { exportCancel(job_id) }
    override fun exportResume(job_id: ULong) = call { exportResume(job_id) }
    override fun exportRemove(job_id: ULong) = call { exportRemove(job_id) }
    override fun exportRunQueue(max_jobs: UInt, progress: TransferListener?, cancel: UploadCancel?): UInt =
        call { exportRunQueue(max_jobs, progress, cancel) }

    override fun versionHistoryLimit(): UInt = call { versionHistoryLimit() }
    override fun setVersionHistoryLimit(limit: UInt) = call { setVersionHistoryLimit(limit) }
    override fun trashNodes(ids: List<String>): ULong = call { trashNodes(ids) }
    override fun trashCount(): ULong = call { trashCount() }
    override fun listTrash(offset: UInt, limit: UInt): List<TrashItem> = call { listTrash(offset, limit) }
    override fun restoreTrashNodes(ids: List<String>): List<Node> = call { restoreTrashNodes(ids) }
    override fun purgeTrashNodes(ids: List<String>): ULong = call { purgeTrashNodes(ids) }
    override fun emptyTrash(): ULong = call { emptyTrash() }
    override fun listNodeVersions(id: String): List<NodeVersion> = call { listNodeVersions(id) }
    override fun deletedNodeCount(parent_id: String?): ULong = call { deletedNodeCount(parent_id) }
    override fun listDeletedNodes(parent_id: String?, query: String?, offset: UInt, limit: UInt): List<DeletedNode> =
        call { listDeletedNodes(parent_id, query, offset, limit) }
    override fun restoreNodeVersion(id: String, version_seq: ULong): Node = call { restoreNodeVersion(id, version_seq) }
    override fun openNodeVersion(id: String, version_seq: ULong): FileReader {
        val reader = call { openNodeVersion(id, version_seq) }
        return object : FileReader by reader {
            override fun size() = owner.call { reader.size() }
            override fun read(offset: ULong, len: UInt) = owner.call { reader.read(offset, len) }
            override fun read_next(len: UInt) = owner.call { reader.read_next(len) }
        }
    }
    override fun readNodeVersionRange(id: String, version_seq: ULong, offset: ULong, len: UInt): ByteArray =
        call { readNodeVersionRange(id, version_seq, offset, len) }
    override fun nodeVersionThumbnail(id: String, version_seq: ULong): ByteArray? =
        call { nodeVersionThumbnail(id, version_seq) }
    override fun exportNodeVersion(id: String, version_seq: ULong, dest_path: String) =
        call { exportNodeVersion(id, version_seq, dest_path) }

    override fun lastSyncAtMs(): Long? = call { lastSyncAtMs() }
    override fun createDevicePairing(nameHint: String?, role: String, ttlSeconds: UInt): QrCodeData =
        call { createDevicePairing(nameHint, role, ttlSeconds) }
    override fun joinWithPairingUri(pairingUri: String, deviceName: String): ClaimedDeviceCredentials =
        call { joinWithPairingUri(pairingUri, deviceName) }
    override fun listDevices(): List<RegisteredDevice> = call { listDevices() }
    override fun revokeDevice(deviceId: String) = call { revokeDevice(deviceId) }
}
