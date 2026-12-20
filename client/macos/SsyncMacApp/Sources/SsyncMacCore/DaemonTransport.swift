import Foundation

/// A connection to `ssync-mac-daemon`. `DaemonClient` is the real one; tests use a mock.
public protocol DaemonTransport: AnyObject, Sendable {
    /// Starts the helper if it is not running.
    func start() async throws
    /// Sends one request and returns the raw JSON of its `result`, or throws `DaemonError`.
    func send(_ request: DaemonRequest) async throws -> Data
    /// Receives every asynchronous event. Called on an arbitrary thread.
    func setEventHandler(_ handler: @escaping @Sendable (DaemonEvent) -> Void)
    /// Called when the helper exits unexpectedly. Called on an arbitrary thread.
    func setTerminationHandler(_ handler: @escaping @Sendable (String) -> Void)
    /// Stops the helper without talking to it.
    func stop()
    /// Switches the locked helper to a different local vault instance slot (`"default"` or `"inst-..."`).
    func switchInstanceSlot(_ slotID: String) async throws
}

extension DaemonTransport {
    public func switchInstanceSlot(_ slotID: String) async throws {}
    public func call<T: Decodable & Sendable>(_ request: DaemonRequest, as type: T.Type = T.self) async throws -> T {
        let data = try await send(request)
        return try NDJSONCodec.decodeResult(T.self, from: data)
    }

    public func status() async throws -> DaemonStatus { try await call(.status) }

    public func probeServer(url: String, token: String) async throws -> ProbeResult {
        try await call(.probeServer(url: url, token: token))
    }

    public func initVault(url: String, token: String, deviceName: String, password: String) async throws
        -> InitVaultResult
    {
        try await call(.initVault(url: url, token: token, deviceName: deviceName, password: password))
    }

    public func configureAndJoin(
        url: String, token: String, deviceName: String, password: String, trustCheckpoint: Bool = false
    ) async throws -> JoinResult {
        try await call(
            .configureAndJoin(
                url: url, token: token, deviceName: deviceName, password: password, trustCheckpoint: trustCheckpoint))
    }

    public func unlockPassword(
        _ password: String, mountPath: String, autoMount: Bool, mountMode: MountMode = .folder
    ) async throws -> UnlockResult {
        try await call(
            .unlockPassword(password: password, mountPath: mountPath, autoMount: autoMount, mountMode: mountMode))
    }

    public func unlockRecoveryKey(
        _ key: String, mountPath: String, autoMount: Bool, mountMode: MountMode = .folder
    ) async throws -> UnlockResult {
        try await call(
            .unlockRecoveryKey(recoveryKey: key, mountPath: mountPath, autoMount: autoMount, mountMode: mountMode))
    }

    public func unlockSessionKey(
        _ key: String, mountPath: String, autoMount: Bool, mountMode: MountMode = .folder
    ) async throws -> UnlockResult {
        try await call(
            .unlockSessionKey(sessionKeyB64: key, mountPath: mountPath, autoMount: autoMount, mountMode: mountMode))
    }

    public func exportSessionKey() async throws -> SessionKeyResult { try await call(.exportSessionKey) }
    public func mount(at path: String, mode: MountMode = .folder) async throws -> MountResult {
        try await call(.mount(mountPath: path, mountMode: mode))
    }
    public func unmount() async throws -> UnmountResult { try await call(.unmount) }
    public func syncNow() async throws -> SyncResult { try await call(.syncNow) }

    public func importFolder(localPath: String, remoteDir: String, thumbnails: Bool, jobs: UInt32) async throws
        -> ImportResult
    {
        try await call(.importFolder(localPath: localPath, remoteDir: remoteDir, thumbnails: thumbnails, jobs: jobs))
    }

    public func flushUploads() async throws -> FlushResult { try await call(.flushUploads) }
    public func storageStats() async throws -> StorageStats { try await call(.storageStats) }

    // MARK: Server maintenance

    public func storageFeatures() async throws -> StorageFeaturesInfo { try await call(.storageFeatures) }
    public func checkpointTrust() async throws -> CheckpointTrustResult { try await call(.checkpointTrust) }
    public func setCheckpointTrust(_ allow: Bool) async throws -> CheckpointTrustResult {
        try await call(.setCheckpointTrust(allow: allow))
    }
    public func publishCheckpoint() async throws -> PublishCheckpointResult { try await call(.publishCheckpoint) }
    public func gcLivePreview() async throws -> GcLivePreviewResult { try await call(.gcLivePreview) }
    public func gcDeclare() async throws -> GcDeclareResult { try await call(.gcDeclare) }
    public func gcDeclareDiscard(_ snapshot: GcPendingSnapshot) async throws -> GcDeclareDiscardResult {
        try await call(.gcDeclareDiscard(snapshot))
    }
    public func gcDeclarePending() async throws -> GcDeclarePendingResult { try await call(.gcDeclarePending) }
    public func gcDeclareRetry(_ snapshot: GcPendingSnapshot) async throws -> GcDeclareResult {
        try await call(.gcDeclareRetry(snapshot))
    }
    public func gcDeclareForget(_ snapshot: GcPendingSnapshot) async throws -> GcDeclareForgetResult {
        try await call(.gcDeclareForget(snapshot))
    }
    public func gcCapabilities() async throws -> GcCapabilities { try await call(.gcCapabilities) }
    func gcInspectMismatch() async throws -> GcMismatchInspection { try await call(.gcInspectMismatch) }
    func gcRecoverMismatch(_ record: GcMismatchedRecord) async throws -> GcMismatchRecovery {
        try await call(.gcRecoverMismatch(record))
    }

    // MARK: Managed §11 sweep

    public func managedSweepPending() async throws -> ManagedSweepPendingResult {
        try await call(.managedSweepPending)
    }
    public func managedSweepPreview() async throws -> ManagedSweepPreview { try await call(.managedSweepPreview) }
    public func managedSweepConfirm(manifest: String) async throws -> ManagedSweepConfirmResult {
        try await call(.managedSweepConfirm(manifest: manifest))
    }
    public func managedSweepCancel(manifest: String) async throws -> ManagedSweepCancelResult {
        try await call(.managedSweepCancel(manifest: manifest))
    }
    // MARK: Durable transfers, focus and policy
    public func transferEnqueue(
        localPath: String, parentID: String, name: String, mime: String? = nil, conflictPolicy: ConflictPolicy = .keepBoth
    ) async throws -> DurableTransferJob {
        try await call(.transferEnqueue(localPath: localPath, parentID: parentID, name: name, mime: mime, conflictPolicy: conflictPolicy))
    }
    public func transferList(offset: UInt32 = 0, limit: UInt32 = 100) async throws -> DurableTransferList {
        try await call(.transferList(offset: offset, limit: limit))
    }
    public func transferRunQueue(maxJobs: UInt32 = 4) async throws -> DurableRunResult {
        try await call(.transferRunQueue(maxJobs: maxJobs))
    }
    public func transferCancel(jobID: UInt64) async throws -> OkResult { try await call(.transferCancel(jobID: jobID)) }
    public func transferResume(jobID: UInt64) async throws -> OkResult { try await call(.transferResume(jobID: jobID)) }
    public func transferRemove(jobID: UInt64) async throws -> OkResult { try await call(.transferRemove(jobID: jobID)) }
    public func setActiveFolder(_ folderID: String?) async throws -> OkResult { try await call(.setActiveFolder(folderID: folderID)) }
    public func activeFolder() async throws -> ActiveFolderResult { try await call(.activeFolder) }
    public func setTransferPolicy(paused: Bool, wifiLanOnly: Bool, windows: [TransferWindow]) async throws -> OkResult {
        try await call(.setTransferPolicy(paused: paused, wifiLanOnly: wifiLanOnly, windows: windows))
    }
    public func setNetworkClass(_ network: NetworkClass) async throws -> OkResult { try await call(.setNetworkClass(network)) }
    public func transferPolicyBlock() async throws -> PolicyBlockResult { try await call(.transferPolicyBlock) }
    public func clearCache() async throws -> ClearCacheResult { try await call(.clearCache) }
    public func lock() async throws -> LockResult { try await call(.lock) }

    /// Preserve the process-local VFS stage when lock flush hits server upload cooldown.
    /// Retry only after the server floor (plus scheduling margin), and never treat refusal as success.
    public func lockRetryingUploadBusy() async throws -> LockResult {
        do {
            return try await lock()
        } catch let error as DaemonError where error.code == .uploadBusy {
            guard let retryAfterMs = error.retryAfterMs else { throw error }
            try await Task.sleep(for: .milliseconds(Int64(min(retryAfterMs, DaemonError.maxRetryAfterMs)) + 50))
            try Task.checkCancellation()
            return try await lock()
        }
    }

    public func reset() async throws -> ResetResult { try await call(.reset) }
    public func shutdown() async throws -> ShutdownResult { try await call(.shutdown) }

    // MARK: Wave 24

    public func listChildren(
        parentID: String, sort: SortKey, descending: Bool, offset: UInt32, limit: UInt32
    ) async throws -> NodePage {
        try await call(.listChildren(parentID: parentID, sort: sort, descending: descending, offset: offset, limit: limit))
    }

    public func getNode(id: String) async throws -> VaultNode { try await call(.getNode(id: id)) }
    public func ancestors(id: String) async throws -> NodeList { try await call(.ancestors(id: id)) }

    public func search(query: String, offset: UInt32, limit: UInt32) async throws -> NodeList {
        try await call(.search(query: query, offset: offset, limit: limit))
    }

    public func thumbnail(id: String) async throws -> ThumbnailResult { try await call(.thumbnail(id: id)) }

    public func readFilePreview(id: String, maxBytes: UInt32) async throws -> FilePreviewResult {
        try await call(.readFilePreview(id: id, maxBytes: maxBytes))
    }

    public func exportFile(id: String, destPath: String) async throws -> OkResult {
        try await call(.exportFile(id: id, destPath: destPath))
    }

    public func setPinned(id: String, pinned: Bool) async throws -> VaultNode {
        try await call(.setPinned(id: id, pinned: pinned))
    }

    public func listPins(offset: UInt32, limit: UInt32) async throws -> PinPage {
        try await call(.listPins(offset: offset, limit: limit))
    }

    public func pinDownloadStep(maxBytes: UInt64) async throws -> PinProgress {
        try await call(.pinDownloadStep(maxBytes: maxBytes))
    }

    public func setSpaceReserve(bytes: UInt64) async throws -> SpaceReserveResult {
        try await call(.setSpaceReserve(bytes: bytes))
    }

    public func evictCache(bytesToFree: UInt64) async throws -> EvictCacheResult {
        try await call(.evictCache(bytesToFree: bytesToFree))
    }

    public func updateConnection(url: String, token: String, deviceName: String) async throws -> ConnectionResult {
        try await call(.updateConnection(url: url, token: token, deviceName: deviceName))
    }

    // MARK: File Explorer

    public func checkUploadConflicts(
        localPaths: [String], parentID: String?, remoteDir: String?, sync: Bool = false
    ) async throws -> UploadConflictCheckResult {
        try await call(.checkUploadConflicts(localPaths: localPaths, parentID: parentID, remoteDir: remoteDir, sync: sync))
    }

    public func uploadFile(
        localPath: String, parentID: String?, remoteDir: String?, relativePath: String?,
        conflictPolicy: ConflictPolicy, thumbnails: Bool, jobID: String
    ) async throws -> UploadFileResult {
        try await call(
            .uploadFile(
                localPath: localPath, parentID: parentID, remoteDir: remoteDir, relativePath: relativePath,
                conflictPolicy: conflictPolicy, thumbnails: thumbnails, jobID: jobID))
    }

    public func cancelUpload(jobID: String?) async throws -> CancelUploadResult {
        try await call(.cancelUpload(jobID: jobID))
    }

    public func createFolder(parentID: String, name: String) async throws -> VaultNode {
        try await call(.createFolder(parentID: parentID, name: name))
    }

    public func renameNode(id: String, newName: String) async throws -> VaultNode {
        try await call(.renameNode(id: id, newName: newName))
    }

    public func deleteNodes(ids: [String]) async throws -> DeleteNodesResult {
        try await call(.deleteNodes(ids: ids))
    }

    public func moveNodes(ids: [String], targetParentID: String) async throws -> MoveNodesResult {
        try await call(.moveNodes(ids: ids, targetParentID: targetParentID))
    }

    // MARK: Security

    /// Re-wraps the vault key under `newPassword`, proven by the current password or the recovery key.
    public func changePassword(auth: PasswordChangeAuth, newPassword: String) async throws -> OkResult {
        try await call(.changePassword(auth: auth, newPassword: newPassword))
    }

    /// Mints a fresh recovery key and invalidates the previous one, proven by the current password or recovery key.
    public func rotateRecoveryKey(auth: PasswordChangeAuth) async throws -> InitVaultResult {
        try await call(.rotateRecoveryKey(auth: auth))
    }

    // MARK: V2

    /// Reads `length` decrypted bytes of file `id` from `offset` (memory only; nothing touches the disk).
    public func readFileRange(id: String, offset: UInt64, length: UInt32) async throws -> FileRangeResult {
        try await call(.readFileRange(id: id, offset: offset, length: length))
    }

    /// Writes decrypted copies of `ids` (folders recursively) into the local folder `destDir`.
    public func exportNodes(ids: [String], destDir: String, jobID: String?) async throws -> ExportNodesResult {
        try await call(.exportNodes(ids: ids, destDir: destDir, jobID: jobID))
    }

    public func cancelExport(jobID: String?) async throws -> CancelExportResult {
        try await call(.cancelExport(jobID: jobID))
    }

    public func serverStats() async throws -> ServerStats { try await call(.serverStats) }

    public func setTransferLimits(maxUploadBps: UInt64, maxDownloadBps: UInt64) async throws -> TransferLimits {
        try await call(.setTransferLimits(maxUploadBps: maxUploadBps, maxDownloadBps: maxDownloadBps))
    }

    // MARK: Trash & Version History

    public func versionHistoryLimit() async throws -> VersionHistoryLimitResult {
        try await call(.versionHistoryLimit)
    }

    public func setVersionHistoryLimit(_ maxVersions: UInt32) async throws -> VersionHistoryLimitResult {
        try await call(.setVersionHistoryLimit(maxVersions: maxVersions))
    }

    public func trashNodes(ids: [String]) async throws -> TrashNodesResult {
        try await call(.trashNodes(ids: ids))
    }

    public func listTrash(offset: UInt32, limit: UInt32) async throws -> TrashPage {
        try await call(.listTrash(offset: offset, limit: limit))
    }

    public func restoreTrashNodes(ids: [String]) async throws -> RestoreTrashNodesResult {
        try await call(.restoreTrashNodes(ids: ids))
    }

    public func purgeTrashNodes(ids: [String]) async throws -> PurgeTrashNodesResult {
        try await call(.purgeTrashNodes(ids: ids))
    }

    public func emptyTrash() async throws -> EmptyTrashResult {
        try await call(.emptyTrash)
    }

    public func listNodeVersions(id: String) async throws -> NodeVersionList {
        try await call(.listNodeVersions(id: id))
    }

    public func listDeletedNodes(
        parentID: String? = nil, query: String? = nil, offset: UInt32, limit: UInt32
    ) async throws -> DeletedNodePage {
        try await call(.listDeletedNodes(parentID: parentID, query: query, offset: offset, limit: limit))
    }

    public func restoreNodeVersion(id: String, versionSeq: UInt64) async throws -> VaultNode {
        try await call(.restoreNodeVersion(id: id, versionSeq: versionSeq))
    }

    public func readNodeVersionPreview(
        id: String, versionSeq: UInt64, maxBytes: UInt32
    ) async throws -> FilePreviewResult {
        try await call(.readNodeVersionPreview(id: id, versionSeq: versionSeq, maxBytes: maxBytes))
    }

    public func exportNodeVersion(id: String, versionSeq: UInt64, destPath: String) async throws -> OkResult {
        try await call(.exportNodeVersion(id: id, versionSeq: versionSeq, destPath: destPath))
    }
}
