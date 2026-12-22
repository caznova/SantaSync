package io.acaz.ssync

import uniffi.ssync_ffi.DeletedNode as NativeDeletedNode
import uniffi.ssync_ffi.FolderStats as NativeFolderStats
import uniffi.ssync_ffi.GcMode as NativeGcMode
import uniffi.ssync_ffi.GcInspection as NativeGcInspection
import uniffi.ssync_ffi.PublishOutcome as NativePublishOutcome
import uniffi.ssync_ffi.ManagedPreview as NativeManagedPreview
import uniffi.ssync_ffi.ManagedSweepManifest as NativeSweepManifest
import uniffi.ssync_ffi.ManagedSweepOutcome as NativeSweepOutcome
import uniffi.ssync_ffi.ManagedSweepPending as NativeSweepPending
import uniffi.ssync_ffi.ManagedSweepReceipt as NativeSweepReceipt
import uniffi.ssync_ffi.InternalException
import uniffi.ssync_ffi.LocalState as NativeLocal
import uniffi.ssync_ffi.Node as NativeNode
import uniffi.ssync_ffi.NodeKind as NativeKind
import uniffi.ssync_ffi.NodeLifecycle as NativeLifecycle
import uniffi.ssync_ffi.NodeVersion as NativeNodeVersion
import uniffi.ssync_ffi.PinInfo as NativePinInfo
import uniffi.ssync_ffi.PinState as NativePin
import uniffi.ssync_ffi.SortKey as NativeSort
import uniffi.ssync_ffi.SsyncException
import uniffi.ssync_ffi.TrashItem as NativeTrashItem
import uniffi.ssync_ffi.Vault
import uniffi.ssync_ffi.VaultState as NativeState

/** A single process-wide native Vault. Opening SQLite and reconciling the blob directory belong on
 * the first vault caller's IO dispatcher, not on the thread constructing a screen or ImageLoader. */
internal class RealVault(private val dataDir: String, cacheDir: String) : SsyncVault, AutoCloseable {
    private val nativeLazy = lazy { Vault.open(dataDir, cacheDir) }
    private val native by nativeLazy

    override fun close() {
        if (nativeLazy.isInitialized()) {
            runCatching { lock() }
            runCatching { native.close() }
        }
    }

    private inline fun <T> call(block: Vault.() -> T): T = retryOvertaken { nativeCall(block) }

    private inline fun <T> nativeCall(block: Vault.() -> T): T = mapNativeErrors { native.block() }

    override fun state() = call {
        when (state()) {
            NativeState.NOT_CONFIGURED -> VaultState.NotConfigured
            NativeState.LOCKED -> VaultState.Locked
            NativeState.UNLOCKED -> VaultState.Unlocked
        }
    }
    override fun probe_server(url: String, token: String) =
        SecretBytes.utf8(token).use { t ->
            call {
                t.withNative(FfiSecretHandle.withCapacity(t.count)) { s ->
                    uniffi.ssync_android.probeServerSecret(this, url, s.native)
                }.let { ServerInfo(it.protocol, it.serverVersion, it.vaultInitialized, it.quotaBytes, it.usedBytes) }
            }
        }
    override fun unlock_with_password(password: String) =
        SecretBytes.utf8(password).use { p ->
            call {
                p.withNative(FfiSecretHandle.withCapacity(p.count)) { s ->
                    uniffi.ssync_android.unlockWithPasswordSecret(this, s.native)
                }
            }
        }
    override fun unlock_with_recovery_key(recovery_key: String) =
        SecretBytes.utf8(recovery_key).use { k ->
            call {
                k.withNative(FfiSecretHandle.withCapacity(k.count)) { s ->
                    uniffi.ssync_android.unlockWithRecoveryKeySecret(this, s.native)
                }
            }
        }
    override fun export_session_key(): ByteArray =
        call { SecretBytes.taking(FfiSecretHandle.of(uniffi.ssync_android.exportSessionKeySecret(this))) }.use { it.copy() }
    @OptIn(ExperimentalUnsignedTypes::class)
    override fun unlock_with_session_key(key: ByteArray) =
        SecretBytes.copying(key).use { k ->
            call {
                k.withSessionKey(
                    handle = { FfiSecretHandle.withCapacity(k.count) },
                    words = { w -> uniffi.ssync_android.unlockWithSessionKeyWords(this, w[0], w[1], w[2], w[3]) },
                    other = { s -> uniffi.ssync_android.unlockWithSessionKeySecret(this, s.native) },
                )
            }
        }
    override fun lock() = managedSession.transition { call { lock() } }
    // A Forget starts a new vault: nothing journaled for the old one may survive it.
    override fun reset() = managedSession.transition { call { reset() } }
    override fun sync_now() = call {
        // Includes committed pages not yet reported, including across an interrupted call.
        syncNow().let { SyncResult(it.headSeq, it.appliedRecords, it.rejectedRecords, it.changed) }
    }
    override fun wait_for_changes(timeout_s: UInt) = call { waitForChanges(timeout_s) }
    override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt) = call {
        val key = when (sort) {
            SortKey.Name -> NativeSort.NAME
            SortKey.Mtime -> NativeSort.MTIME
            SortKey.Size -> NativeSort.SIZE
            SortKey.TakenAt -> NativeSort.TAKEN_AT
        }
        listChildren(parent_id, key, descending, offset, limit).map(NativeNode::app)
    }
    override fun child_count(parent_id: String) = call { childCount(parent_id) }
    override fun get_node(id: String) = call { getNode(id).app() }
    override fun ancestors(id: String) = call { ancestors(id).map(NativeNode::app) }
    override fun folder_stats(id: String) = call { folderStats(id).app() }
    override fun search(query: String, offset: UInt, limit: UInt) = call { search(query, offset, limit).map(NativeNode::app) }
    override fun thumbnail(id: String) = call { thumbnail(id) }
    override fun read_file(id: String, offset: ULong, len: UInt) = call { readFile(id, offset, len) }
    // The version probe borrows a key for an independent, read-only point query.
    // Close that connection before Lock/reset can return (no network or file data here).
    override fun open_file(id: String): FileReader {
        val snapshot = retryOvertaken {
            synchronized(this) { nativeCall { uniffi.ssync_android.openSnapshot(this, dataDir, id) } }
        }
        val reader = snapshot.reader
        return object : FileReader {
            override val version = FileVersion(id, snapshot.sequence)
            override fun size() = call { reader.size() }
            override fun read(offset: ULong, len: UInt) = call { reader.read(offset, len) }
            override fun read_next(len: UInt) = call { reader.readNext(len) }
            override fun close() = reader.close()
        }
    }
    override fun export_file(id: String, dest_path: String) = call { exportFile(id, dest_path) }
    override fun set_pinned(id: String, pinned: Boolean) = call { setPinned(id, pinned) }
    override fun set_space_reserve(bytes: ULong) = call { setSpaceReserve(bytes) }
    override fun list_pins(offset: UInt, limit: UInt) = call { listPins(offset, limit).map(NativePinInfo::app) }
    override fun pin_count() = call { pinCount() }
    override fun pin_download_step(max_bytes: ULong) = call {
        pinDownloadStep(max_bytes).let {
            PinProgress(it.downloadedBytes, it.storedBytes, it.remainingBytes, it.remainingFiles, it.failedFiles, it.done)
        }
    }
    override fun storage_stats() = call {
        storageStats().let { StorageStats(it.pinnedBytes, it.cacheBytes, it.thumbBytes, it.indexBytes) }
    }
    override fun clear_cache() = call { clearCache() }
    override fun evict_cache(bytes_to_free: ULong) = call { evictCache(bytes_to_free) }

    // -- Data layer: create / mutate / transfer --
    override fun createVault(url: String, token: String, device_name: String, password: String) =
        SecretBytes.utf8(token).use { t ->
            SecretBytes.utf8(password).use { p ->
                call {
                    val recovery = t.withNative(FfiSecretHandle.withCapacity(t.count)) { ts ->
                        p.withNative(FfiSecretHandle.withCapacity(p.count)) { ps ->
                            uniffi.ssync_android.createVaultSecret(this, url, ts.native, device_name, ps.native)
                        }
                    }
                    SecretBytes.taking(FfiSecretHandle.of(recovery)).use { it.displayString() }.orEmpty()
                }
            }
        }
    override fun serverStats() = call {
        serverStats().let {
            ServerStats(
                it.protocol, it.serverVersion, it.vaultInitialized, it.blobCount, it.blobBytes,
                it.logHead, it.logBytes, it.diskFreeBytes, it.diskTotalBytes, it.diskWarning,
                it.lastScrubMs, it.scrubCorruptCount, it.quotaBytes, it.usedBytes,
            )
        }
    }
    override fun changePassword(auth: PasswordChangeAuth, new_password: String) =
        SecretBytes.utf8(new_password).use { new ->
            call {
                new.withNative(FfiSecretHandle.withCapacity(new.count)) { n ->
                    when (auth) {
                        is PasswordChangeAuth.CurrentPassword -> SecretBytes.utf8(auth.old).use { old ->
                            old.withNative(FfiSecretHandle.withCapacity(old.count)) { o ->
                                uniffi.ssync_android.changePasswordWithPasswordSecret(this, o.native, n.native)
                            }
                        }
                        is PasswordChangeAuth.RecoveryKey -> SecretBytes.utf8(auth.key).use { key ->
                            key.withNative(FfiSecretHandle.withCapacity(key.count)) { k ->
                                uniffi.ssync_android.changePasswordWithRecoverySecret(this, k.native, n.native)
                            }
                        }
                    }
                }
            }
        }
    override fun rotateRecoveryKey(auth: PasswordChangeAuth): String = call {
        val recovery = when (auth) {
            is PasswordChangeAuth.CurrentPassword -> SecretBytes.utf8(auth.old).use { old ->
                old.withNative(FfiSecretHandle.withCapacity(old.count)) { o ->
                    uniffi.ssync_android.rotateRecoveryKeyWithPasswordSecret(this, o.native)
                }
            }
            is PasswordChangeAuth.RecoveryKey -> SecretBytes.utf8(auth.key).use { key ->
                key.withNative(FfiSecretHandle.withCapacity(key.count)) { k ->
                    uniffi.ssync_android.rotateRecoveryKeyWithRecoverySecret(this, k.native)
                }
            }
        }
        SecretBytes.taking(FfiSecretHandle.of(recovery)).use { it.displayString() }.orEmpty()
    }
    override fun createFolder(parent_id: String, name: String) = call { createFolder(parent_id, name).app() }
    override fun renameNode(id: String, new_name: String) = call { renameNode(id, new_name).app() }
    override fun deleteNodes(ids: List<String>) = call { deleteNodes(ids) }
    override fun moveNodes(ids: List<String>, dest_parent_id: String) = call {
        moveNodes(ids, dest_parent_id).map(NativeNode::app)
    }
    override fun lookupExactChildren(parent_id: String, name: String) = call {
        lookupExactChildren(parent_id, name).map(NativeNode::app)
    }
    override fun resolveDirPath(remote_dir: String) = call { resolveDirPath(remote_dir) }
    override fun checkUploadConflicts(parent_id: String, candidates: List<UploadCandidate>) = call {
        checkUploadConflicts(parent_id, candidates.map {
            uniffi.ssync_ffi.UploadCandidate(it.relative_path, if (it.is_dir) NativeKind.DIR else NativeKind.FILE, it.size, it.mtime_ms, null)
        }).map { c ->
            val local = candidates[c.index.toInt()]
            UploadConflict(
                local.local_id, c.relativePath, local.size, local.mtime_ms,
                when (c.conflictKind) {
                    uniffi.ssync_ffi.ConflictKind.KIND_MISMATCH -> "kind_mismatch"
                    uniffi.ssync_ffi.ConflictKind.SAME_NAME -> "same_name"
                },
                c.likelyIdentical, c.existingNode.app(),
            )
        }
    }
    override fun uploadStream(
        parent_id: String, relative_path: String, size: ULong, mtime_ms: Long,
        policy: ConflictPolicy, source: UploadByteSource, thumb_jpeg: ByteArray?,
        cancel: UploadCancel?, progress: TransferListener?,
        mime: String, width: UInt, height: UInt, duration_ms: ULong, taken_at_ms: Long,
    ) = nativeCall {
        val slash = relative_path.lastIndexOf('/')
        val name = if (slash < 0) relative_path else relative_path.substring(slash + 1)
        val req = uniffi.ssync_ffi.UploadRequest(
            parent_id, name, mime, size, mtime_ms, taken_at_ms, width, height, duration_ms, thumb_jpeg,
            when (policy) {
                ConflictPolicy.Skip -> uniffi.ssync_ffi.ConflictPolicy.SKIP
                ConflictPolicy.Overwrite -> uniffi.ssync_ffi.ConflictPolicy.OVERWRITE
                ConflictPolicy.KeepBoth -> uniffi.ssync_ffi.ConflictPolicy.KEEP_BOTH
            },
        )
        val token = uniffi.ssync_ffi.CancelToken()
        val bytes = sourceAdapter(source, cancel, token)
        // Poll the app-side cancel flag on every progress tick and flip the core's token.
        val listener = progressAdapter(progress, cancel, token)
        token.use {
            val result = withCancellationProbe(cancel, it::cancel) { uploadStream(req, bytes, listener, it) }
            result.let { res ->
                UploadOutcome(
                    when (res.status) {
                        uniffi.ssync_ffi.UploadStatus.UPLOADED -> "uploaded"
                        uniffi.ssync_ffi.UploadStatus.SKIPPED -> "skipped"
                        uniffi.ssync_ffi.UploadStatus.OVERWRITTEN -> "overwritten"
                        uniffi.ssync_ffi.UploadStatus.KEPT_BOTH -> "kept_both"
                    },
                    res.node.app(),
                )
            }
        }
    }

    override fun setTransferLimits(max_upload_bps: ULong, max_download_bps: ULong) =
        call { setTransferLimits(max_upload_bps, max_download_bps) }
    override fun isDescendant(ancestor_id: String, candidate_id: String) =
        call { isDescendant(ancestor_id, candidate_id) }
    override fun readFileRange(id: String, offset: ULong, len: UInt) = call { readFileRange(id, offset, len) }

    // -- Storage extensions --
    override fun storageFeatures() = call {
        storageFeatures()?.let {
            StorageFeatures(it.checkpoint, it.maxCheckpointBytes?.toLong(), it.gc?.app())
        }
    }
    override fun publishCheckpoint() = call {
        when (val o = publishCheckpoint()) {
            NativePublishOutcome.Unsupported -> PublishOutcome.Unsupported
            NativePublishOutcome.Empty -> PublishOutcome.Empty
            NativePublishOutcome.NotCurrent -> PublishOutcome.NotCurrent
            NativePublishOutcome.Unverified -> PublishOutcome.Unverified
            NativePublishOutcome.Diverged -> PublishOutcome.Diverged
            NativePublishOutcome.TooLarge -> PublishOutcome.TooLarge
            NativePublishOutcome.Unresolved -> PublishOutcome.Unresolved
            is NativePublishOutcome.Superseded -> PublishOutcome.Superseded(o.seq.toLong())
            is NativePublishOutcome.Published -> PublishOutcome.Published(o.seq.toLong(), o.etag)
        }
    }
    override fun gcLivePreview() = call {
        gcLivePreview().let { GcLivePreview(it.liveIds.toLong(), it.cursor.toLong()) }
    }
    override fun gcDeclare() = call {
        when (val i = gcDeclare()) {
            NativeGcInspection.Unsupported -> GcInspection.Unsupported
            NativeGcInspection.NotCurrent -> GcInspection.NotCurrent
            is NativeGcInspection.Done -> GcInspection.Done(i.v1.report())
        }
    }

    // -- First-sync trust: consent is per session and never persisted --
    override fun setCheckpointTrust(allow: Boolean) = call { setCheckpointTrust(allow) }
    override fun checkpointTrust(): Boolean = call { checkpointTrust() }

    // -- Managed store surface (§11) --
    // The endpoint url and bearer token belong to the unlocked core, never to the app: the
    // native helper reads them from the encrypted store and returns only the managed handle.
    // The journal lives beside the vault. Lock, reset and reconfigure retire the live handle.
    private val managedSession = ManagedSession(
        open = { nativeCall { uniffi.ssync_android.openManaged(this, dataDir, dataDir + "/managed") } },
        revoke = { session -> nativeCall { session.shutdown() } },
    )

    override fun configure(url: String, token: String, device_name: String) = managedSession.reconfigure {
        SecretBytes.utf8(token).use { t ->
            call {
                t.withNative(FfiSecretHandle.withCapacity(t.count)) { s ->
                    uniffi.ssync_android.configureSecret(this, url, s.native, device_name)
                }
            }
        }
    }

    private fun <T> managedCall(block: uniffi.ssync_ffi.ManagedVault.() -> T): T =
        managedSession.use { session -> nativeCall { session.block() } }

    // -- Devices & pairing. join reconfigures the endpoint, so it retires the managed handle like configure. --
    override fun lastSyncAtMs(): Long? = call { lastSyncAtMs() }
    override fun createDevicePairing(nameHint: String?, role: String, ttlSeconds: UInt): QrCodeData = call {
        createDevicePairing(nameHint, role, ttlSeconds).let {
            QrCodeData(it.uri, it.pairingId, it.pairingCode, it.expiresAtMs, it.role, it.width, it.modules)
        }
    }
    override fun joinWithPairingUri(pairingUri: String, deviceName: String): ClaimedDeviceCredentials = managedSession.reconfigure {
        call {
            joinWithPairingUri(pairingUri, deviceName).let {
                ClaimedDeviceCredentials(it.serverUrl, it.deviceId, it.deviceName, it.role, it.token, it.createdAtMs)
            }
        }
    }
    override fun listDevices(): List<RegisteredDevice> = call {
        listDevices().map { RegisteredDevice(it.deviceId, it.name, it.role, it.createdAtMs, it.lastSyncAtMs, it.isCurrent, it.revocable) }
    }
    override fun revokeDevice(deviceId: String) = call { revokeDevice(deviceId) }

    override fun managedPreview(): ManagedPreview = managedCall {
        when (val p = preview()) {
            NativeManagedPreview.Unsupported -> ManagedPreview.Unsupported
            is NativeManagedPreview.Done -> ManagedPreview.Done(p.v1.manifest())
        }
    }

    override fun sweepConfirm(manifest: String): ManagedSweepOutcome = managedCall {
        val cancel = uniffi.ssync_ffi.CancelToken()
        cancel.use {
            when (val o = sweepConfirm(manifest, it)) {
                NativeSweepOutcome.Unsupported -> ManagedSweepOutcome.Unsupported
                NativeSweepOutcome.Absent -> ManagedSweepOutcome.Absent
                NativeSweepOutcome.Retired -> ManagedSweepOutcome.Retired
                NativeSweepOutcome.GracePending -> ManagedSweepOutcome.GracePending
                NativeSweepOutcome.Executed -> ManagedSweepOutcome.Executed
                is NativeSweepOutcome.Done -> ManagedSweepOutcome.Done(o.v1.receipt())
            }
        }
    }

    override fun sweepCancel(manifest: String) = managedCall { sweepCancel(manifest).pending() }

    override fun listSweepPending() = managedCall { listSweepPending().map(NativeSweepPending::pending) }

    override fun setActiveFolder(folder: String?) = call { setActiveFolder(folder) }
    override fun activeFolder(): String? = call { activeFolder() }
    override fun writerOptions(): WriterSettings = call { writerOptions().let { WriterSettings(it.compression, it.delta) } }
    override fun setWriterOptions(options: WriterSettings) = call {
        setWriterOptions(uniffi.ssync_ffi.WriterOptions(compression = options.compression, delta = options.delta))
    }
    override fun setTransferPolicy(policy: TransferPolicyConfig) = call {
        setTransferPolicy(
            uniffi.ssync_ffi.TransferPolicy(
                paused = policy.paused,
                wifiLanOnly = policy.wifiLanOnly,
                windows = policy.windows.map { uniffi.ssync_ffi.TimeWindow(it.startMinute, it.endMinute) },
            )
        )
    }
    override fun setNetworkClass(network: NetworkClassification) = call {
        setNetworkClass(
            when (network) {
                NetworkClassification.Unknown -> uniffi.ssync_ffi.NetworkClass.UNKNOWN
                NetworkClassification.Offline -> uniffi.ssync_ffi.NetworkClass.OFFLINE
                NetworkClassification.Wifi -> uniffi.ssync_ffi.NetworkClass.WIFI
                NetworkClassification.Lan -> uniffi.ssync_ffi.NetworkClass.LAN
                NetworkClassification.Cellular -> uniffi.ssync_ffi.NetworkClass.CELLULAR
            }
        )
    }
    override fun transferPolicyBlock(): PolicyBlockReason? = call {
        when (transferPolicyBlock()) {
            uniffi.ssync_ffi.PolicyBlock.PAUSED -> PolicyBlockReason.Paused
            uniffi.ssync_ffi.PolicyBlock.NETWORK -> PolicyBlockReason.Network
            uniffi.ssync_ffi.PolicyBlock.SCHEDULE -> PolicyBlockReason.Schedule
            null -> null
        }
    }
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
        val nativePolicy = when (policy) {
            ConflictPolicy.Overwrite -> uniffi.ssync_ffi.ConflictPolicy.OVERWRITE
            ConflictPolicy.Skip -> uniffi.ssync_ffi.ConflictPolicy.SKIP
            ConflictPolicy.KeepBoth -> uniffi.ssync_ffi.ConflictPolicy.KEEP_BOTH
        }
        transferEnqueue(
            uniffi.ssync_ffi.UploadRequest(
                parentId = parent_id,
                name = relative_path,
                size = size,
                mtimeMs = mtime_ms,
                conflictPolicy = nativePolicy,
                thumb = thumb_jpeg,
                mime = mime,
                width = width,
                height = height,
                durationMs = duration_ms,
                takenAtMs = taken_at_ms,
            )
        )
    }
    override fun transferList(offset: UInt, limit: UInt): List<TransferJobInfo> = call {
        transferList(offset, limit).map {
            TransferJobInfo(
                id = it.id,
                kind = when (it.kind) {
                    uniffi.ssync_ffi.TransferKind.UPLOAD -> TransferJobKind.Upload
                },
                state = when (it.state) {
                    uniffi.ssync_ffi.TransferState.QUEUED -> TransferJobState.Queued
                    uniffi.ssync_ffi.TransferState.RUNNING -> TransferJobState.Running
                    uniffi.ssync_ffi.TransferState.DONE -> TransferJobState.Done
                    uniffi.ssync_ffi.TransferState.FAILED -> TransferJobState.Failed
                    uniffi.ssync_ffi.TransferState.CANCELLED -> TransferJobState.Cancelled
                },
                parentId = it.parentId,
                name = it.name,
                size = it.size,
                bytesDone = it.bytesDone,
                nodeId = it.nodeId,
                error = it.error,
            )
        }
    }
    override fun transferCancel(job_id: ULong) = call { transferCancel(job_id) }
    override fun transferResume(job_id: ULong) = call { transferResume(job_id) }
    override fun transferRemove(job_id: ULong) = call { transferRemove(job_id) }
    override fun transferRunQueue(
        max_jobs: UInt,
        open_source: (ULong) -> UploadByteSource,
        progress: TransferListener?,
        cancel: UploadCancel?,
    ): UInt = nativeCall {
        // A caller-owned cancellation is terminal for this drain. The ordinary request
        // retry wrapper would spin forever while the caller's stop flag remains set.
        val token = uniffi.ssync_ffi.CancelToken()
        val sources = object : uniffi.ssync_ffi.TransferSources {
            override fun open(job: ULong): uniffi.ssync_ffi.ByteSource {
                // Only a typed SsyncException crosses back; anything else would fail the whole
                // call instead of this one job (CLIENT_API §7.1: an error from open fails only its job).
                val src = try {
                    checkSourceStop(cancel, token)
                    open_source(job)
                } catch (e: SsyncException) {
                    throw e
                } catch (e: SsyncError) {
                    throw e.native()
                } catch (e: Exception) {
                    throw SsyncException.Io(RELINK_REQUIRED)
                }
                return sourceAdapter(src, cancel, token)
            }
        }
        val listener = progressAdapter(progress, cancel, token)
        token.use {
            // No host callback runs while an HTTP request is stalled. Poll independently so
            // WorkManager stop and user cancel actually interrupt the native transport then.
            withCancellationProbe(cancel, it::cancel) { transferRunQueue(max_jobs, sources, listener, it) }
        }
    }

    override fun beginFocus(): String = call { beginFocus() }
    override fun replaceFocus(owner: String, revision: ULong, folder: String?, thumbnails: List<String>): Boolean =
        call { replaceFocus(owner, revision, folder, thumbnails) }
    override fun releaseFocus(owner: String): Boolean = call { releaseFocus(owner) }
    override fun thumbnailStep(owner: String): List<FocusedThumbnail> = call {
        thumbnailStep(owner).map { FocusedThumbnail(it.id, it.revision, it.bytes, it.failed) }
    }
    override fun thumbnailStepBudgeted(owner: String, maxBytes: ULong): List<FocusedThumbnail> = call {
        thumbnailStepBudgeted(owner, maxBytes).map { FocusedThumbnail(it.id, it.revision, it.bytes, it.failed) }
    }

    override fun exportEnqueueFile(node_id: String, dest_dir: String, name: String?): ULong =
        call { exportEnqueueFile(node_id, dest_dir, name) }
    override fun exportEnqueueTree(dir_id: String, dest_dir: String, name: String?): ULong =
        call { exportEnqueueTree(dir_id, dest_dir, name) }
    override fun exportList(offset: UInt, limit: UInt): List<ExportJobInfo> = call {
        exportList(offset, limit).map {
            ExportJobInfo(
                id = it.id,
                kind = when (it.kind) {
                    uniffi.ssync_ffi.ExportKind.FILE -> ExportJobKind.File
                    uniffi.ssync_ffi.ExportKind.TREE -> ExportJobKind.Tree
                },
                state = when (it.state) {
                    uniffi.ssync_ffi.TransferState.QUEUED -> TransferJobState.Queued
                    uniffi.ssync_ffi.TransferState.RUNNING -> TransferJobState.Running
                    uniffi.ssync_ffi.TransferState.DONE -> TransferJobState.Done
                    uniffi.ssync_ffi.TransferState.FAILED -> TransferJobState.Failed
                    uniffi.ssync_ffi.TransferState.CANCELLED -> TransferJobState.Cancelled
                },
                nodeId = it.nodeId,
                destDir = it.destDir,
                name = it.name,
                feeding = it.feeding,
                filesTotal = it.filesTotal,
                filesDone = it.filesDone,
                filesFailed = it.filesFailed,
                bytesTotal = it.bytesTotal,
                bytesDone = it.bytesDone,
                error = it.error,
            )
        }
    }
    override fun exportCancel(job_id: ULong) = call { exportCancel(job_id) }
    override fun exportResume(job_id: ULong) = call { exportResume(job_id) }
    override fun exportRemove(job_id: ULong) = call { exportRemove(job_id) }
    override fun exportRunQueue(max_jobs: UInt, progress: TransferListener?, cancel: UploadCancel?): UInt = nativeCall {
        // Like transferRunQueue: a caller stop is terminal, never retried as an overtaken request.
        val token = uniffi.ssync_ffi.CancelToken()
        val listener = progressAdapter(progress, cancel, token)
        token.use {
            withCancellationProbe(cancel, it::cancel) { exportRunQueue(max_jobs, listener, it) }
        }
    }

    // -- Trash & Version History --
    override fun versionHistoryLimit(): UInt = call { versionHistoryLimit() }
    override fun setVersionHistoryLimit(limit: UInt) = call { setVersionHistoryLimit(limit) }
    override fun trashNodes(ids: List<String>): ULong = call { trashNodes(ids) }
    override fun trashCount(): ULong = call { trashCount() }
    override fun listTrash(offset: UInt, limit: UInt): List<TrashItem> = call {
        listTrash(offset, limit).map(NativeTrashItem::app)
    }
    override fun restoreTrashNodes(ids: List<String>): List<Node> = call {
        restoreTrashNodes(ids).map(NativeNode::app)
    }
    override fun purgeTrashNodes(ids: List<String>): ULong = call { purgeTrashNodes(ids) }
    override fun emptyTrash(): ULong = call { emptyTrash() }
    override fun listNodeVersions(id: String): List<NodeVersion> = call {
        listNodeVersions(id).map(NativeNodeVersion::app)
    }
    override fun deletedNodeCount(parent_id: String?): ULong = call { deletedNodeCount(parent_id) }
    override fun listDeletedNodes(parent_id: String?, query: String?, offset: UInt, limit: UInt): List<DeletedNode> = call {
        listDeletedNodes(parent_id, query, offset, limit).map(NativeDeletedNode::app)
    }
    override fun restoreNodeVersion(id: String, version_seq: ULong): Node = call {
        restoreNodeVersion(id, version_seq).app()
    }
    override fun openNodeVersion(id: String, version_seq: ULong): FileReader {
        val reader = call { openNodeVersion(id, version_seq) }
        return object : FileReader {
            override val version = FileVersion(id, version_seq)
            override fun size() = call { reader.size() }
            override fun read(offset: ULong, len: UInt) = call { reader.read(offset, len) }
            override fun read_next(len: UInt) = call { reader.readNext(len) }
            override fun close() = reader.close()
        }
    }
    override fun readNodeVersionRange(id: String, version_seq: ULong, offset: ULong, len: UInt): ByteArray = call {
        readNodeVersionRange(id, version_seq, offset, len)
    }
    override fun nodeVersionThumbnail(id: String, version_seq: ULong): ByteArray? = call {
        nodeVersionThumbnail(id, version_seq)
    }
    override fun exportNodeVersion(id: String, version_seq: ULong, dest_path: String) = call {
        exportNodeVersion(id, version_seq, dest_path)
    }
}

internal class ManagedSession<H : AutoCloseable>(private val open: () -> H, private val revoke: (H) -> Unit) {
    private class Entry<H>(val handle: H, var users: Int = 0)
    private var current: Entry<H>? = null
    private var configuring = 0

    fun <T> use(block: (H) -> T): T {
        val entry = synchronized(this) {
            if (configuring != 0) throw SsyncError.Cancelled()
            (current ?: Entry(open()).also { current = it }).also { it.users++ }
        }
        try {
            val result = try { block(entry.handle) } catch (e: SsyncError) {
                requireCurrent(entry)
                throw e
            }
            requireCurrent(entry)
            return result
        } finally {
            synchronized(this) {
                if (--entry.users == 0 && current !== entry) entry.handle.close()
            }
        }
    }

    @Synchronized fun transition(block: () -> Unit) {
        try { retire() } finally { block() }
    }

    fun <T> reconfigure(block: () -> T): T {
        synchronized(this) { retire(); configuring++ }
        try { return block() } finally { synchronized(this) { configuring-- } }
    }

    @Synchronized private fun requireCurrent(entry: Entry<H>) {
        if (current !== entry) throw SsyncError.Cancelled()
    }

    private fun retire() {
        val entry = current ?: return
        current = null
        try { revoke(entry.handle) } finally { if (entry.users == 0) entry.handle.close() }
    }
}

/**
 * A host source seen by the core. The app-side cancel flag is polled on every read too, so a
 * cancel interrupts a driver between chunks, not only at the next progress tick; a read failure
 * crosses back as a typed error (the job fails alone, with its journal intact).
 */
private fun sourceAdapter(source: UploadByteSource, cancel: UploadCancel?, token: uniffi.ssync_ffi.CancelToken): uniffi.ssync_ffi.ByteSource =
    object : uniffi.ssync_ffi.ByteSource {
        override fun len(): ULong = sourceCall { checkSourceStop(cancel, token); source.len() }
        override fun read(offset: ULong, len: UInt): ByteArray = sourceCall {
            checkSourceStop(cancel, token)
            source.read(offset, len)
        }
    }

private fun checkSourceStop(cancel: UploadCancel?, token: uniffi.ssync_ffi.CancelToken) {
    if (cancel?.is_cancelled() != true) return
    token.cancel()
    throw SsyncException.Cancelled()
}

private fun progressAdapter(progress: TransferListener?, cancel: UploadCancel?, token: uniffi.ssync_ffi.CancelToken): uniffi.ssync_ffi.TransferProgress =
    object : uniffi.ssync_ffi.TransferProgress {
        override fun onProgress(bytesDone: ULong, totalBytes: ULong) {
            if (cancel?.is_cancelled() == true) token.cancel()
            progress?.on_progress(bytesDone, totalBytes)
        }
    }

private inline fun <T> sourceCall(block: () -> T): T = try {
    block()
} catch (e: SsyncException) {
    throw e
} catch (e: SsyncError) {
    throw e.native()
} catch (e: Exception) {
    throw SsyncException.Io(RELINK_REQUIRED)
}

/** Keep native refusals typed; a nullable hint is not an instruction to retry inline. */
/**
 * Maps binding errors to app errors. Each generated package (`ssync_ffi` and
 * `ssync_android`) declares its own `InternalException` for a caught unwinding
 * panic; both surface as an app error rather than exiting the caller.
 */
internal inline fun <T> mapNativeErrors(block: () -> T): T = try {
    block()
} catch (e: SsyncException) {
    throw e.app()
} catch (e: InternalException) {
    throw nativePanic(e)
} catch (e: uniffi.ssync_android.InternalException) {
    throw nativePanic(e)
}

internal fun nativePanic(cause: Exception): SsyncError =
    SsyncError.Io("Native vault call failed").also { it.initCause(cause) }

internal fun SsyncException.app(): SsyncError = when (this) {
    is SsyncException.NotConfigured -> SsyncError.NotConfigured()
    is SsyncException.Locked -> SsyncError.Locked()
    is SsyncException.WrongPassword -> SsyncError.WrongPassword()
    is SsyncException.Network -> SsyncError.Network(v1)
    is SsyncException.Unauthorized -> SsyncError.Unauthorized()
    is SsyncException.Protocol -> SsyncError.Protocol(v1)
    is SsyncException.NotFound -> SsyncError.NotFound()
    is SsyncException.InvalidArgument -> SsyncError.InvalidArgument(v1)
    is SsyncException.Corrupt -> SsyncError.Corrupt(v1)
    is SsyncException.NoSpace -> SsyncError.NoSpace()
    is SsyncException.Io -> SsyncError.Io(v1)
    is SsyncException.AlreadyInitialized -> SsyncError.AlreadyInitialized()
    is SsyncException.Conflict -> SsyncError.Conflict(v1)
    is SsyncException.Cancelled -> SsyncError.Cancelled()
    is SsyncException.PolicyBlocked -> SsyncError.PolicyBlocked()
    is SsyncException.UploadBusy -> SsyncError.UploadBusy(retryAfter?.toMillis())
    is SsyncException.RateLimited -> SsyncError.RateLimited(retryAfter?.toMillis())
}.also { it.initCause(this) }

/** The binding's typed error for a callback: the Rust side maps it back to `SsyncError`. */
internal fun SsyncError.native(): SsyncException = when (this) {
    is SsyncError.NotConfigured -> SsyncException.NotConfigured()
    is SsyncError.Locked -> SsyncException.Locked()
    is SsyncError.WrongPassword -> SsyncException.WrongPassword()
    is SsyncError.Network -> SsyncException.Network(message ?: "network")
    is SsyncError.Unauthorized -> SsyncException.Unauthorized()
    is SsyncError.Protocol -> SsyncException.Protocol(message ?: "protocol")
    is SsyncError.NotFound -> SsyncException.NotFound()
    is SsyncError.InvalidArgument -> SsyncException.InvalidArgument(message ?: "invalid argument")
    is SsyncError.Corrupt -> SsyncException.Corrupt(message ?: "corrupt")
    is SsyncError.NoSpace -> SsyncException.NoSpace()
    is SsyncError.Io -> SsyncException.Io(message ?: "I/O")
    is SsyncError.SessionEraseFailed -> SsyncException.Io(message ?: "session erase failed")
    is SsyncError.Cancelled -> SsyncException.Cancelled()
    is SsyncError.PolicyBlocked -> SsyncException.PolicyBlocked()
    is SsyncError.AlreadyInitialized -> SsyncException.AlreadyInitialized()
    is SsyncError.Conflict -> SsyncException.Conflict(message ?: "conflict")
    is SsyncError.UploadBusy -> SsyncException.UploadBusy(retryAfterMillis?.let { java.time.Duration.ofMillis(it) })
    is SsyncError.RateLimited -> SsyncException.RateLimited(retryAfterMillis?.let { java.time.Duration.ofMillis(it) })
}

private fun NativeGcMode.app() = when (this) {
    NativeGcMode.PLAN -> GcMode.Plan
    NativeGcMode.SWEEP -> GcMode.Sweep
}

private fun uniffi.ssync_ffi.GcStatus.report() = GcStatus(
    plan, state, head.toLong(), epoch.toLong(), markedIds.toLong(), candidateIds?.toLong(),
    candidateBytes?.toLong(), sweepable, reason, notBefore?.toLong(), expiresAt?.toLong(), manifestDigest,
)

private fun uniffi.ssync_ffi.GcReport.report() = GcReport(
    plan, state, head.toLong(), declaredIds.toLong(), pages.toLong(), digest, status.report(),
    candidates.map { GcCandidate(it.id, it.bytes.toLong()) }, candidateCount.toLong(),
    candidateBytes.toLong(), candidatesTruncated,
)

private fun NativeSweepPending.pending() = ManagedSweepPending(manifest, requestId, createdS)

private fun NativeSweepManifest.manifest() = ManagedSweepManifest(
    manifest, sealedAt.toLong(), entries.map { ManagedSweepEntry(it.id, it.generation.toLong(), it.state, it.length.toLong()) },
)

private fun NativeSweepReceipt.receipt() = ManagedSweepReceipt(
    manifest, request, reclaimedAt.toLong(),
    entries.map { ManagedReceiptEntry(it.id, it.target, it.length.toLong(), it.generation.toLong()) },
)

private fun NativeFolderStats.app() = FolderStats(fileCount, dirCount, totalBytes, localBytes)
private fun NativePinInfo.app() = PinInfo(node.app(), fileCount, totalBytes, localFileCount, localBytes)
private fun NativeKind.app() = when (this) {
    NativeKind.DIR -> NodeKind.Dir
    NativeKind.FILE -> NodeKind.File
}
private fun NativeLifecycle.app() = when (this) {
    NativeLifecycle.LIVE -> NodeLifecycle.Live
    NativeLifecycle.TRASHED -> NodeLifecycle.Trashed
    NativeLifecycle.PURGED -> NodeLifecycle.Purged
}
private fun NativeTrashItem.app() = TrashItem(
    node = node.app(),
    originalParentId = originalParentId,
    originalParentPath = originalParentPath,
    trashedSeq = trashedSeq,
    trashedAtMs = trashedAtMs,
)
private fun NativeNodeVersion.app() = NodeVersion(
    nodeId = nodeId,
    versionSeq = versionSeq,
    sourceSeq = sourceSeq,
    sourceOp = sourceOp,
    name = name,
    parentId = parentId,
    parentPath = parentPath,
    kind = kind.app(),
    size = size,
    mtimeMs = mtimeMs,
    createdAtMs = createdAtMs,
    deviceName = deviceName,
    contentHashHex = contentHashHex,
    hasThumb = hasThumb,
    isCurrentHead = isCurrentHead,
    lifecycle = lifecycle.app(),
)
private fun NativeDeletedNode.app() = DeletedNode(
    id = id,
    name = name,
    kind = kind.app(),
    size = size,
    mtimeMs = mtimeMs,
    deletedSeq = deletedSeq,
    deletedAtMs = deletedAtMs,
    deviceName = deviceName,
    originalParentId = originalParentId,
    originalParentPath = originalParentPath,
    versionCount = versionCount,
)
private fun NativeNode.app() = Node(
    id, parentId, name, displayName,
    kind.app(),
    size, mtimeMs, mime, width, height, durationMs, takenAtMs, hasThumb,
    when (pin) {
        NativePin.NONE -> PinState.None
        NativePin.PINNED -> PinState.Pinned
        NativePin.INHERITED -> PinState.Inherited
    },
    when (local) {
        NativeLocal.NONE -> LocalState.None
        NativeLocal.PARTIAL -> LocalState.Partial
        NativeLocal.FULL -> LocalState.Full
    },
)
