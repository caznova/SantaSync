// The `VaultClient` abstraction: async, `Sendable`, and fully fakeable.
//
// `RealVaultClient` bridges to the blocking UniFFI `SsyncBindings.Vault`; `FakeVaultClient`
// provides an in-memory implementation for unit tests and DEBUG UI tests.
import Foundation

/// Sequential byte reader returned by `openFile` / `openSnapshot` (wraps `FileReader`).
public protocol VaultByteReader: Sendable {
    func read(offset: UInt64, len: UInt32) throws -> Data
    func readNext(len: UInt32) throws -> Data
    func size() throws -> UInt64
}

/// Random-access byte source for uploads (wraps `ByteSource`).
public protocol VaultByteSource: Sendable {
    func len() throws -> UInt64
    func read(offset: UInt64, len: UInt32) throws -> Data
}

/// Cooperative cancellation for long-running transfers (wraps `CancelToken`).
public protocol VaultCancelToken: AnyObject, Sendable {
    func cancel()
    func isCancelled() -> Bool
    func onCancel(_ handler: @escaping @Sendable () -> Void) -> UUID
    func removeHandler(_ id: UUID)
}

/// Thread-safe cancel token usable by fakes and client-side work.
public final class VaultCancellationToken: VaultCancelToken, @unchecked Sendable {
    private let lock = NSLock()
    private var cancelled = false
    private var handlers: [UUID: @Sendable () -> Void] = [:]

    public init() {}

    public func cancel() {
        let callbacks = lock.withLock {
            cancelled = true
            defer { handlers.removeAll() }
            return Array(handlers.values)
        }
        callbacks.forEach { $0() }
    }

    public func onCancel(_ handler: @escaping @Sendable () -> Void) -> UUID {
        let id = UUID()
        let fire = lock.withLock {
            if cancelled { return true }; handlers[id] = handler; return false
        }
        if fire { handler() }; return id
    }

    public func removeHandler(_ id: UUID) {
        lock.withLock { handlers[id] = nil }
    }

    public func isCancelled() -> Bool {
        lock.withLock { cancelled }
    }
}

/// Progress sink for uploads.
public protocol VaultTransferProgress: Sendable {
    func onProgress(bytesDone: UInt64, totalBytes: UInt64)
}

/// A consistent, hash-verified view over one file's decrypted bytes.
public struct VaultSnapshot: Sendable {
    public let reader: any VaultByteReader
    public let sequence: UInt64

    public init(reader: any VaultByteReader, sequence: UInt64) {
        self.reader = reader
        self.sequence = sequence
    }
}

/// Descriptors of a file's source blobs (for export hash verification).
public struct NodeSourceInfo: Sendable, Hashable {
    public var id: String
    public var parentID: String
    public var name: String
    public var kind: NodeKind
    public var mtimeMs: Int64
    public var seq: UInt64
    public var size: UInt64
    public var chunkSize: UInt32
    public var contentHash: Data
    public var mime: String

    public init(
        id: String, parentID: String, name: String, kind: NodeKind, mtimeMs: Int64, seq: UInt64,
        size: UInt64 = 0, chunkSize: UInt32 = 0, contentHash: Data = Data(), mime: String = ""
    ) {
        self.id = id
        self.parentID = parentID
        self.name = name
        self.kind = kind
        self.mtimeMs = mtimeMs
        self.seq = seq
        self.size = size
        self.chunkSize = chunkSize
        self.contentHash = contentHash
        self.mime = mime
    }
}

/// Full Phase-1 vault surface. All methods are async and `Sendable`; blocking FFI work is
/// dispatched off the Swift cooperative pool by `RealVaultClient`.
public protocol VaultClient: Sendable {
    // Setup / connection
    func probeServer(url: String, token: String) async throws -> ServerInfo
    func serverStats() async throws -> ServerInfo
    func createVault(url: String, token: String, deviceName: String, password: String) async throws -> SecretBytes
    func joinVault(url: String, token: String, deviceName: String, password: String) async throws
    func configure(url: String, token: String, deviceName: String) async throws
    func updateConnection(url: String, token: String, deviceName: String) async throws

    // Device pairing. Everything except the claim requires an unlocked session.
    func createDevicePairing(nameHint: String?, role: String, ttlSeconds: UInt32) async throws -> VaultPairingCode
    /// Spends the single-use code for this device's own token. Only allowed while no vault is
    /// configured; pass the result to `configure`, then unlock with the password or recovery key.
    func joinWithPairingURI(pairingURI: String, deviceName: String) async throws -> VaultPairedConnection
    func listDevices() async throws -> [VaultDevice]
    func revokeDevice(deviceId: String) async throws

    // Session
    func state() async -> VaultState
    func unlockWithPassword(password: String) async throws
    func unlockWithRecoveryKey(recoveryKey: String) async throws
    func unlockWithSessionKey(key: SecretBytes) async throws
    func exportSessionKey() async throws -> SecretBytes
    func lock() async throws
    func reset() async throws
    func changePassword(credential: SecretBytes, recovery: Bool, newPassword: SecretBytes) async throws
    func rotateRecoveryKey(credential: SecretBytes, recovery: Bool) async throws -> SecretBytes
    func confirmedState() async throws -> VaultState

    // Sync
    func syncNow() async throws -> SyncResult
    /// Last successful sync of this device; nil before the first one.
    func lastSyncAtMs() async throws -> Int64?
    func waitForChanges(timeoutS: UInt32) async throws -> Bool

    // Browsing
    func listChildren(parentId: String, sort: SortKey, descending: Bool, offset: UInt32, limit: UInt32) async throws -> [VaultNode]
    func getNode(id: String) async throws -> VaultNode
    func ancestors(id: String) async throws -> [VaultNode]
    func childCount(parentId: String) async throws -> UInt64
    func search(query: String, offset: UInt32, limit: UInt32) async throws -> [VaultNode]
    func folderStats(id: String) async throws -> FolderStats
    func lookupExactChildren(parentId: String, name: String) async throws -> [VaultNode]
    func isDescendant(ancestorId: String, candidateId: String) async throws -> Bool
    func resolveDirPath(remoteDir: String) async throws -> String?

    // Mutations
    func createFolder(parentId: String, name: String) async throws -> VaultNode
    func renameNode(id: String, newName: String) async throws -> VaultNode
    func moveNodes(ids: [String], destParentId: String) async throws -> [VaultNode]
    func deleteNodes(ids: [String]) async throws -> UInt64

    // Uploads
    func checkUploadConflicts(parentId: String, candidates: [UploadCandidate]) async throws -> [UploadConflict]
    func uploadStream(
        request: UploadRequest,
        source: any VaultByteSource,
        progress: (any VaultTransferProgress)?,
        cancel: any VaultCancelToken
    ) async throws -> UploadOutcome
    func nodeSource(id: String) async throws -> NodeSourceInfo

    // Content
    func readFile(id: String, offset: UInt64, len: UInt32) async throws -> Data
    func readFileRange(id: String, offset: UInt64, len: UInt32) async throws -> Data
    func openFile(id: String) async throws -> any VaultByteReader
    func openSnapshot(id: String) async throws -> VaultSnapshot
    func thumbnail(id: String) async throws -> Data?

    // Pins & storage
    func setPinned(id: String, pinned: Bool) async throws
    func listPins(offset: UInt32, limit: UInt32) async throws -> [PinInfo]
    func pinCount() async throws -> UInt64
    func pinDownloadStep(maxBytes: UInt64) async throws -> PinProgress
    func setSpaceReserve(bytes: UInt64) async throws
    func evictCache(bytesToFree: UInt64) async throws -> UInt64
    func clearCache() async throws -> UInt64
    func storageStats() async throws -> StorageStats

    // Transfer limits & exports
    func setTransferLimits(maxUploadBps: UInt64, maxDownloadBps: UInt64) async throws

    // Phase 3 durable upload queue (CLIENT_API §7.1). Rows live in SQLCipher; the host
    // keeps each job's source association and resolves it by job id at run time.
    /// Queues one upload durably (requires unlock). Re-enqueueing identical still-queued
    /// work returns the existing job id. The id is stable across restarts.
    func transferEnqueue(request: UploadRequest) async throws -> UInt64
    /// Newest first; at most 1,000 rows per page. Terminal rows stay until `transferRemove`.
    func transferList(offset: UInt32, limit: UInt32) async throws -> [VaultTransferJob]
    /// Marks unfinished work cancelled without discarding its journal. Signal the active
    /// driver's cancel token first; returns `conflict` while a driver is running.
    func transferCancel(job: UInt64) async throws
    /// Re-queues failed or cancelled work.
    func transferResume(job: UInt64) async throws
    /// Forgets a job and its journal. Blobs already on the server are left for GC.
    func transferRemove(job: UInt64) async throws
    /// Runs one queued job to a terminal state with this call's source.
    func transferRun(job: UInt64, source: any VaultByteSource, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> VaultTransferJob
    /// Drains queued jobs in groups of at most `maxJobs`, prioritizing the active folder,
    /// and returns how many reached `done`. Only one driver runs per session (`conflict`).
    func transferRunQueue(maxJobs: UInt32, sources: any VaultTransferSources, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UInt32
    /// Drains only the supplied IDs in Core focus order, in groups of at most `maxJobs`, using
    /// Core's default `RetryInline` busy options. The owner supplies verified sources and
    /// interrupts the driver if eligibility changes.
    func transferRunQueueEligible(eligible: [UInt64], maxJobs: UInt32, sources: any VaultTransferSources, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UInt32

    // Phase 3 focus (CLIENT_API §7.2). Session-local; only visible directories (including
    // root) are accepted. `nil` clears foreground priority.
    func setActiveFolder(_ folderID: String?) async throws
    func activeFolder() async throws -> String?

    // Phase 3 transfer policy (CLIENT_API §7.3). Session-local, reset on lock/reset;
    // hosts must reapply the saved policy and connectivity after every unlock.
    func setTransferPolicy(_ policy: VaultTransferPolicy) async throws
    func setNetworkClass(_ network: VaultNetworkClass) async throws
    /// `nil` when admission is open; otherwise `paused`, `network` or `schedule` in that precedence.
    func transferPolicyBlock() async throws -> VaultPolicyBlock?

    // Phase 2 storage maintenance (PROTOCOL §10/§11). Checkpoint trust is session-only.
    func storageFeatures() async throws -> VaultStorageFeatures?
    func publishCheckpoint() async throws -> VaultPublishOutcome
    func setCheckpointTrust(_ allow: Bool) async throws
    func checkpointTrust() async throws -> Bool
    func gcLivePreview() async throws -> VaultGcLivePreview
    func gcDeclare() async throws -> VaultGcInspection
    func managedSweepPending() async throws -> [VaultManagedSweepPending]
    func managedSweepPreview() async throws -> VaultManagedPreview
    func managedSweepConfirm(manifest: String, cancel: VaultCancellationToken) async throws -> VaultManagedSweepOutcome
    func managedSweepCancel(manifest: String) async throws -> VaultManagedSweepPending

    // Trash & Version History (soft-delete, version history cap, and purged node recovery).
    func versionHistoryLimit() async throws -> UInt32
    func setVersionHistoryLimit(_ limit: UInt32) async throws
    func trashNodes(ids: [String]) async throws -> UInt64
    func trashCount() async throws -> UInt64
    func listTrash(offset: UInt32, limit: UInt32) async throws -> [VaultTrashItem]
    func restoreTrashNodes(ids: [String]) async throws -> [VaultNode]
    func purgeTrashNodes(ids: [String]) async throws -> UInt64
    func emptyTrash() async throws -> UInt64
    func listNodeVersions(id: String) async throws -> [VaultNodeVersion]
    func deletedNodeCount(parentId: String?) async throws -> UInt64
    func listDeletedNodes(parentId: String?, query: String?, offset: UInt32, limit: UInt32) async throws -> [VaultDeletedNode]
    func restoreNodeVersion(id: String, versionSeq: UInt64) async throws -> VaultNode
    func openNodeVersion(id: String, versionSeq: UInt64) async throws -> any VaultByteReader
    func readNodeVersionRange(id: String, versionSeq: UInt64, offset: UInt64, len: UInt32) async throws -> Data
    func nodeVersionThumbnail(id: String, versionSeq: UInt64) async throws -> Data?
}

public extension VaultClient {
    func confirmedState() async throws -> VaultState { await state() }
    /// Safe default for conformers that have not wired the scoped eligible-queue: refuse rather
    /// than drain. This is deliberately not a `transferRunQueue` fallback (that would run jobs
    /// outside `eligible`). Wire the scoped entry point to lift it.
    func transferRunQueueEligible(eligible: [UInt64], maxJobs: UInt32, sources: any VaultTransferSources, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UInt32 {
        throw SsyncClientError.notConfigured
    }
    func changePassword(auth: PasswordChangeAuth, newPassword: String) async throws {
        let (credential, recovery) = auth.secretCredential
        let password = SecretBytes.utf8(newPassword)
        defer { credential.wipe(); password.wipe() }
        try await changePassword(credential: credential, recovery: recovery, newPassword: password)
    }
    func rotateRecoveryKey(auth: PasswordChangeAuth) async throws -> SecretBytes {
        let (credential, recovery) = auth.secretCredential
        defer { credential.wipe() }
        return try await rotateRecoveryKey(credential: credential, recovery: recovery)
    }
}

extension PasswordChangeAuth {
    var secretCredential: (SecretBytes, Bool) {
        switch self {
        case let .currentPassword(s): (.utf8(s), false)
        case let .recoveryKey(s): (.utf8(s), true)
        }
    }
}
