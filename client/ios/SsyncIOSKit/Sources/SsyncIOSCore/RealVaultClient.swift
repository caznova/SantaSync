// Synchronous UniFFI calls (including ByteSource callbacks) may block on providers,
// SQLCipher or the network. Keep them off the UI and cooperative executors.
import Foundation
import os
import SsyncBindings

/// Bridges a `VaultByteReader` over the generated `FileReader`.
struct FFIReader: VaultByteReader, @unchecked Sendable {
    // @unchecked: the generated FileReader is @unchecked Sendable.
    let inner: SsyncBindings.FileReader

    func read(offset: UInt64, len: UInt32) throws -> Data {
        do { return try inner.read(offset: offset, len: len) }
        catch let error as SsyncBindings.SsyncError { throw SsyncClientError(error) }
    }

    func readNext(len: UInt32) throws -> Data {
        do { return try inner.readNext(len: len) }
        catch let error as SsyncBindings.SsyncError { throw SsyncClientError(error) }
    }

    func size() throws -> UInt64 {
        do { return try inner.size() }
        catch let error as SsyncBindings.SsyncError { throw SsyncClientError(error) }
    }
}

/// Bridges a `VaultByteSource` over the generated `ByteSource` callback interface.
final class FFIByteSource: SsyncBindings.ByteSource, @unchecked Sendable {
    private let source: any VaultByteSource

    static func mapToBindingError(_ error: Error) -> SsyncBindings.SsyncError {
        switch error {
        case is CancellationError, SsyncClientError.cancelled: return .Cancelled
        case SsyncClientError.invalidArgument: return .InvalidArgument("invalid source")
        default: return .Io("source io failed")
        }
    }
    init(_ source: any VaultByteSource) {
        self.source = source
    }

    func len() throws -> UInt64 {
        do { return try source.len() } catch { throw Self.mapToBindingError(error) }
    }

    func read(offset: UInt64, len: UInt32) throws -> Data {
        do { return try source.read(offset: offset, len: len) } catch { throw Self.mapToBindingError(error) }
    }
}

private struct PrecheckFencedByteSource: VaultByteSource {
    let source: any VaultByteSource
    let release: @Sendable () -> Void
    func len() throws -> UInt64 { release(); return try source.len() }
    func read(offset: UInt64, len: UInt32) throws -> Data { try source.read(offset: offset, len: len) }
}

/// Bridges a `VaultTransferProgress` over the generated `TransferProgress` callback interface.
final class FFIProgress: SsyncBindings.TransferProgress, @unchecked Sendable {
    private let progress: (any VaultTransferProgress)?

    init(_ progress: (any VaultTransferProgress)?) {
        self.progress = progress
    }

    func onProgress(bytesDone: UInt64, totalBytes: UInt64) {
        progress?.onProgress(bytesDone: bytesDone, totalBytes: totalBytes)
    }
}

/**
 * Bridges a `VaultTransferSources` over the generated `TransferSources` callback interface.
 * `open` is invoked from inside the blocking driver call, never on the main actor.
 */
final class FFITransferSources: SsyncBindings.TransferSources, @unchecked Sendable {
    private let sources: any VaultTransferSources
    init(_ sources: any VaultTransferSources) { self.sources = sources }
    func openSource(job: UInt64) throws -> SsyncBindings.ByteSource {
        do { return FFIByteSource(try sources.open(job: job)) }
        catch { throw FFIByteSource.mapToBindingError(error) }
    }
}

/// `VaultClient` backed by the real UniFFI `Vault`.
public final class RealVaultClient: VaultClient, @unchecked Sendable {
    // @unchecked: sessionLock guards worker admission/counters; associatedGate is main-actor isolated.
    public let vault: SsyncBindings.Vault
    public let dataDir: String
    public let cacheDir: String

    private let sessionLock = NSLock()
    private var ownerID: UUID?
    @MainActor private weak var associatedGate: VaultSessionGate?
    private var generation: UInt64 = 0
    private var receiptBindGeneration: UInt64 = 0
    // This ABI has no session-bound handle for a mutating call between Swift's
    // final check and Rust's request capture. Such calls need not delay lock or
    // erase, but must leave before opening an unlocked successor on this handle.
    private var unacknowledgedMutations = 0
    private var activeLifecycleMutations = 0
    private var resetInProgress = false
    private var prechecks: Set<UUID> = []
    func beforeOpen() throws {
        try sessionLock.withLock { guard unacknowledgedMutations == 0, !resetInProgress else { throw SsyncClientError.locked } }
    }
    private var uploads: [UUID: SsyncBindings.CancelToken] = [:]
    // The managed journal handle is opened natively from the unlocked vault (the bearer never
    // enters Swift) and is valid only for the session generation that opened it.
    private var managed: (generation: UInt64, endpointRevision: UInt64, handle: SsyncBindings.ManagedVault)?
    private var managedEndpointRevision: UInt64 = 0
    /// Set (under managedOpenLock) for the whole native endpoint replacement; managed opens
    /// and checkpoint-trust grants are refused meanwhile instead of blocking behind network I/O.
    private var endpointChangeInProgress = false
    private var sweeps: [UUID: SsyncBindings.CancelToken] = [:]
    // Serializes managed-handle admission/open, trust grants and the start/end of endpoint
    // replacement, so an old handle or consent cannot survive configureSecret. Only ever held
    // for local work: never across network calls (managed RPCs, configureSecret), and never
    // taken by lock/reset/revocation. Internal: a failed `try()` proves a managed worker is
    // paused between admission and journal creation (which `journalDirLock` can then hold).
    internal let managedOpenLock = NSLock()
    // Orders journal-directory creation + local (network-free) open against reset's removal:
    // a worker that passes its generation/revision check finishes mkdir before removal
    // starts, and one arriving later sees the retired revision and never recreates it.
    // Internal so a test can hold it and pause an admitted worker before creation.
    internal let journalDirLock = NSLock()
    // Makes each checkpoint-trust grant (validate + native store) atomic with every
    // revocation that retires a session or endpoint. Local only; order:
    // managedOpenLock -> trustLock -> sessionLock. Internal: a test can hold it so a grant
    // that passed admission pauses exactly before its critical section.
    internal let trustLock = NSLock()
    private func revokeTrust(_ vault: SsyncBindings.Vault) { trustLock.withLock { vault.setCheckpointTrust(allow: false) } }
    private func managedAdmissible(_ endpointRevision: UInt64) -> Bool {
        sessionLock.withLock { !endpointChangeInProgress && managedEndpointRevision == endpointRevision }
    }
    /// Synchronously forget the managed handle and interrupt any sweep network call.
    private func dropManaged() {
        let tokens = sessionLock.withLock {
            managedEndpointRevision &+= 1
            managed = nil
            defer { sweeps.removeAll() }
            return Array(sweeps.values)
        }
        for token in tokens { token.cancel() }
    }
    @MainActor func associate(_ gate: VaultSessionGate) {
        associatedGate?.close(); associatedGate = gate
        sessionLock.withLock { ownerID = gate.ownerID }
    }
    func revokeStaging() { paths.revokeStaging() }
    /// Read-only view of the session generation that `retire()` advances before any
    /// revocation; lets a test observe that retirement has landed while a lock is held.
    internal var sessionGeneration: UInt64 { sessionLock.withLock { generation } }
    private func retire(stagingAlreadyRevoked: Bool) {
        // A view-model wipe has already revoked both owners before starting receipt work.
        if !stagingAlreadyRevoked { paths.revokeStaging() }
        sessionLock.withLock {
            generation += 1
            for token in uploads.values { token.cancel() }
        }
        dropManaged()
    }
    private func validate(_ epoch: UInt64, _ lease: SessionLease?) throws {
        guard generation == epoch else { throw SsyncClientError.locked }
        if let ownerID { try lease?.check(ownerID: ownerID) } else { try lease?.check() }
    }
    public var hasUnsupportedMetadata: Bool { paths.hasUnsupportedMetadata }
    let paths: VaultStoragePaths

    private init(vault: SsyncBindings.Vault, paths: VaultStoragePaths) {
        self.paths = paths
        self.vault = vault
        self.dataDir = paths.dataDir.path
        self.cacheDir = paths.cacheDir.path
    }

    /// Opens (or creates) the local vault at the given paths.
    public static func open(paths: VaultStoragePaths) async throws -> RealVaultClient {
        let dataDir = paths.dataDir.path
        let cacheDir = paths.cacheDir.path
        let vault = try await BlockingIO.session.run {
            do { try paths.dataAnchor.verify(); try paths.cacheAnchor.verify()
                let d = paths.dataAnchor.identity, c = paths.cacheAnchor.identity
                return try openVaultAnchored(dataDir: dataDir, dataDev: UInt64(d.device), dataIno: d.inode,
                                             cacheDir: cacheDir, cacheDev: UInt64(c.device), cacheIno: c.inode) }
            catch { throw Self.map(error) }
        }
        return RealVaultClient(vault: vault, paths: paths)
    }

    public func verifyErase() async throws {
        try await BlockingIO.cleanup.run { [self] in
            let data = paths.dataAnchor, cache = paths.cacheAnchor
            try data.verify(); try cache.verify()
            for file in ["header", "store.db", "writer.db", "gc-declare.db"] {
                for suffix in ["", "-shm", "-wal", "-journal"] where try data.entry(file + suffix) != nil { throw SsyncClientError.io }
            }
            // Core's scoped GC declaration journal (`gc-declare-scoped-<scope>-<gen>.db` + sidecars).
            guard try !data.entries().contains(where: { $0.hasPrefix("gc-declare-scoped-") }) else { throw SsyncClientError.io }
            guard try data.entry(VaultStoragePaths.managedJournalLeaf) == nil,
                  try !data.entries().contains(where: DurableSourceIdentity.isReceiptName) else { throw SsyncClientError.io }
            guard try cache.entry("blobs") == nil, try !data.entries().contains(where: { $0.hasPrefix(".ssync-uses-") }) else { throw SsyncClientError.io }
            try paths.verifyStagingEmpty()
            try data.verify(); try cache.verify()
        }
    }

    func cleanupStagingOnClose() async -> Bool {
        do {
            try await BlockingIO.cleanup.run { [paths] in
                try paths.verifyStagingEmpty()
            }
            return true
        } catch { return false }
    }

    private enum Retirement { case joinLocal, discardReply, fenceReopen }

    /// Runs one blocking FFI call on the dedicated queue.
    private func run<T: Sendable>(on executor: BlockingIO = .transfer, retirement: Retirement? = nil,
                                  _ body: @escaping @Sendable (SsyncBindings.Vault) throws -> T) async throws -> T {
        let epoch = sessionLock.withLock { generation }, lease = SessionLease.performing
        let policy = retirement ?? (executor === BlockingIO.transfer ? .fenceReopen : .joinLocal)
        let work: @Sendable () throws -> T = { [self] in
            try sessionLock.withLock {
                try validate(epoch, lease)
                if policy == .fenceReopen { unacknowledgedMutations += 1 }
                else if policy == .joinLocal { try lease?.beginNative() }
            }
            defer {
                if policy == .fenceReopen { sessionLock.withLock { unacknowledgedMutations -= 1 } }
                else if policy == .joinLocal { lease?.endNative() }
            }
            let result = Result { try body(vault) }
            try sessionLock.withLock { try validate(epoch, lease) }
            return try result.mapError(Self.map).get()
        }
        return try await executor.run(work)
    }

    private enum LifecycleMutation { case create, configure, updateConnection }

    // Cancel the waiter, never the fence: a held remote create/configure can mutate local
    // setup state until the actual worker exits, and must exclude both reopen and erase.
    private func lifecycleMutation<T: Sendable>(_ operation: LifecycleMutation,
        shouldCloseOnFailure: @escaping @Sendable () -> Bool = { false },
        onAbandoned: (@Sendable (Result<T, Error>) -> Void)? = nil,
        _ body: @escaping @Sendable (SsyncBindings.Vault) throws -> T) async throws -> T {
        let epoch = sessionLock.withLock { generation }, lease = SessionLease.performing
        return try await BlockingIO.lifecycle.runFenced(admit: { [self] in
            if operation == .create, VaultState(vault.state()) != .notConfigured { throw SsyncClientError.alreadyInitialized }
            try sessionLock.withLock {
                try validate(epoch, lease)
                guard !resetInProgress, activeLifecycleMutations == 0,
                      operation == .updateConnection || unacknowledgedMutations == 0 else { throw SsyncClientError.locked }
                activeLifecycleMutations += 1; unacknowledgedMutations += 1
            }
        }, release: { [self] in
            sessionLock.withLock { activeLifecycleMutations -= 1; unacknowledgedMutations -= 1 }
        }, onAbandoned: onAbandoned) { [self] in
            let result = Result { try body(vault) }
            do { try sessionLock.withLock { try validate(epoch, lease) } }
            catch {
                // Create may have installed a handle after the retiring lock returned.
                if shouldCloseOnFailure() { try? vault.lock() }
                throw SsyncClientError.locked
            }
            return try result.mapError(Self.map).get()
        }
    }

    private func control<T: Sendable>(on executor: BlockingIO = .control, _ body: @escaping @Sendable (SsyncBindings.Vault) throws -> T) async throws -> T {
        try await executor.run { [vault] in do { return try body(vault) } catch { throw Self.map(error) } }
    }

    private static func map(_ error: Error) -> Error {
        if let e = error as? SsyncBindings.SsyncError { return SsyncClientError(e) }
        if let e = error as? SsyncClientError { return e }
        return SsyncClientError.internalError
    }

    // MARK: Setup / connection

    public func probeServer(url: String, token: String) async throws -> ServerInfo {
        let url = try ServerAddress.normalize(url)
        let token = SecretBytes.utf8(token)
        return try await control(on: .probe) { vault in try token.withNative { ServerInfo(try probeServerSecret(vault: vault, url: url, token: $0)) } }
    }

    public func serverStats() async throws -> ServerInfo {
        try await run(on: .stats, retirement: .discardReply) { ServerInfo(try $0.serverStats()) }
    }

    public func createVault(url: String, token: String, deviceName: String, password: String) async throws -> SecretBytes {
        let url = try ServerAddress.normalize(url)
        let token = SecretBytes.utf8(token), password = SecretBytes.utf8(password)
        try beforeOpen(); dropManaged()
        // Cancellation cannot roll back a committed remote create. If nobody receives the
        // recovery key, wipe it and close the local handle while successors are still fenced.
        let enteredNativeCreate = OSAllocatedUnfairLock(initialState: false)
        return try await lifecycleMutation(.create, shouldCloseOnFailure: { enteredNativeCreate.withLock { $0 } }, onAbandoned: { [self] result in
            if case .success(let secret) = result { secret.wipe() }
            guard enteredNativeCreate.withLock({ $0 }) else { return }
            if case .failure = result, VaultState(vault.state()) == .notConfigured { return }
            retire(stagingAlreadyRevoked: false)
            try? vault.lock()
        }) { vault in try token.withNative { token in try password.withNative { password in
            guard VaultState(vault.state()) == .notConfigured else { throw SsyncClientError.alreadyInitialized }
            enteredNativeCreate.withLock { $0 = true }
            return try SecretBytes.taking(createVaultSecret(vault: vault, url: url, token: token, deviceName: deviceName, password: password))
        } } }
    }

    /// Joins an existing vault: configures the endpoint, then unlocks (the header is
    /// fetched from the server during unlock).
    public func joinVault(url: String, token: String, deviceName: String, password: String) async throws {
        try await configure(url: url, token: token, deviceName: deviceName)
        try Task.checkCancellation()
        try await unlockWithPassword(password: password)
    }

    public func configure(url: String, token: String, deviceName: String) async throws {
        let url = try ServerAddress.normalize(url)
        let token = SecretBytes.utf8(token)
        try beforeOpen(); dropManaged()
        try await lifecycleMutation(.configure) { vault in try token.withNative { try configureSecret(vault: vault, url: url, token: $0, deviceName: deviceName) } }
    }

    public func updateConnection(url: String, token: String, deviceName: String) async throws {
        let url = try ServerAddress.normalize(url), token = SecretBytes.utf8(token)
        dropManaged()
        try await lifecycleMutation(.updateConnection) { [self] vault in
            // Wait out managed admissions/opens and trust grants already past their check,
            // retire the handle (late replies are discarded) and refuse new ones until done.
            managedOpenLock.withLock { trustLock.withLock {
                sessionLock.withLock { endpointChangeInProgress = true }
                dropManaged()
                // Revoke before the replacement can be published, so nothing (e.g. an already
                // admitted sync) can apply prior consent to the new endpoint.
                vault.setCheckpointTrust(allow: false)
            } }
            defer {
                // Consent never carries across an attempted endpoint change (success or failure).
                managedOpenLock.withLock { trustLock.withLock {
                    vault.setCheckpointTrust(allow: false)
                    dropManaged()
                    sessionLock.withLock { endpointChangeInProgress = false }
                } }
            }
            try token.withNative { try configureSecret(vault: vault, url: url, token: $0, deviceName: deviceName) }
        }
    }

    // MARK: Device pairing

    public func createDevicePairing(nameHint: String?, role: String, ttlSeconds: UInt32) async throws -> VaultPairingCode {
        try await run(on: .stats, retirement: .discardReply) {
            VaultPairingCode(try $0.createDevicePairing(nameHint: nameHint, role: role, ttlSeconds: ttlSeconds))
        }
    }

    // Claims without attaching: native lock() drops an attached-but-never-unlocked endpoint, which
    // would lose the token of an already spent code. The caller keeps it and configures at unlock.
    public func joinWithPairingURI(pairingURI: String, deviceName: String) async throws -> VaultPairedConnection {
        guard PairingLink.serverURL(pairingURI) != nil else { throw SsyncClientError.invalidArgument }
        return try await control(on: .probe) { vault in
            guard VaultState(vault.state()) == .notConfigured else { throw SsyncClientError.alreadyInitialized }
            return VaultPairedConnection(try vault.claimDevicePairing(pairingUri: pairingURI, deviceName: deviceName))
        }
    }

    public func listDevices() async throws -> [VaultDevice] {
        try await run(on: .stats, retirement: .discardReply) { try $0.listDevices().map(VaultDevice.init) }
    }

    public func revokeDevice(deviceId: String) async throws {
        try await run(on: .stats, retirement: .discardReply) { try $0.revokeDevice(deviceId: deviceId) }
    }

    // MARK: Session

    public func state() async -> VaultState {
        (try? await control(on: .query) { VaultState($0.state()) }) ?? .locked
    }

    public func unlockWithPassword(password: String) async throws {
        let secret = SecretBytes.utf8(password)
        try beforeOpen()
        try await control { [self] vault in revokeTrust(vault); try secret.withNative { try unlockWithPasswordSecret(vault: vault, password: $0) } }
    }

    public func unlockWithRecoveryKey(recoveryKey: String) async throws {
        let secret = SecretBytes.utf8(recoveryKey)
        try beforeOpen()
        try await control { [self] vault in revokeTrust(vault); try secret.withNative { try unlockWithRecoveryKeySecret(vault: vault, recoveryKey: $0) } }
    }

    public func unlockWithSessionKey(key: SecretBytes) async throws {
        guard key.count == 32 else { throw SsyncClientError.invalidArgument }
        try beforeOpen()
        try await control { [self] vault in
            revokeTrust(vault)
            let (a,b,c,d) = try key.sessionWords()
            try unlockWithSessionKeyWords(vault: vault, w0: a, w1: b, w2: c, w3: d)
        }
    }

    public func exportSessionKey() async throws -> SecretBytes {
        try await run(on: .query) { vault in
            try SecretBytes.taking(exportSessionKeySecret(vault: vault))
        }
    }

    public func lock() async throws { try await lock(stagingAlreadyRevoked: false) }

    func lock(stagingAlreadyRevoked: Bool) async throws {
        retire(stagingAlreadyRevoked: stagingAlreadyRevoked)
        try await control(on: .session) { [self] vault in
            revokeTrust(vault); defer { revokeTrust(vault) } // The second closes the window before native lock completes.
            try vault.lock()
        }
    }

    public func reset() async throws { try await reset(stagingAlreadyRevoked: false) }

    func reset(stagingAlreadyRevoked: Bool) async throws {
        retire(stagingAlreadyRevoked: stagingAlreadyRevoked)
        try sessionLock.withLock {
            guard activeLifecycleMutations == 0, !resetInProgress else { throw SsyncClientError.locked }
            resetInProgress = true
        }
        defer { sessionLock.withLock { resetInProgress = false } }
        // The native reset removes the scoped GC journal; the Swift-owned managed journal is removed
        // here even when the native step fails, so a retry never meets a stale journal.
        let native: Error?
        do {
            try await control(on: .session) { [self] vault in revokeTrust(vault); defer { revokeTrust(vault) }; try vault.reset() }
            native = nil
        }
        catch { native = error }
        try await BlockingIO.cleanup.run { [paths, journalDirLock] in
            try journalDirLock.withLock {
                try paths.removeManagedJournal()
                try DurableSourceIdentity(directory: paths.dataAnchor).removeAll()
            }
        }
        if let native { throw native }
    }

    public func confirmedState() async throws -> VaultState {
        try await control(on: .session) { VaultState($0.state()) }
    }

    public func changePassword(credential: SecretBytes, recovery: Bool, newPassword: SecretBytes) async throws {
        try await run { vault in try credential.withNative { old in try newPassword.withNative { new in
            if recovery { try changePasswordWithRecoverySecret(vault: vault, recoveryKey: old, newPassword: new) }
            else { try changePasswordWithPasswordSecret(vault: vault, oldPassword: old, newPassword: new) }
        } } }
    }

    public func rotateRecoveryKey(credential: SecretBytes, recovery: Bool) async throws -> SecretBytes {
        try await run { vault in try credential.withNative { old in
            let rotated = if recovery { try rotateRecoveryKeyWithRecoverySecret(vault: vault, recoveryKey: old) }
            else { try rotateRecoveryKeyWithPasswordSecret(vault: vault, password: old) }
            return try SecretBytes.taking(rotated)
        } }
    }

    // MARK: Sync

    public func syncNow() async throws -> SyncResult {
        try await run { SyncResult(try $0.syncNow()) }
    }

    public func lastSyncAtMs() async throws -> Int64? {
        try await run(on: .query) { try $0.lastSyncAtMs() }
    }

    public func waitForChanges(timeoutS: UInt32) async throws -> Bool {
        try await run(on: .poll, retirement: .discardReply) { try $0.waitForChanges(timeoutS: timeoutS) }
    }

    // MARK: Browsing

    public func listChildren(parentId: String, sort: SortKey, descending: Bool, offset: UInt32, limit: UInt32) async throws -> [VaultNode] {
        try await run(on: .query) {
            try $0.listChildren(parentId: parentId, sort: sort.ffi, descending: descending, offset: offset, limit: limit)
                .map(VaultNode.init)
        }
    }

    public func getNode(id: String) async throws -> VaultNode {
        try await run(on: .query) { VaultNode(try $0.getNode(id: id)) }
    }

    public func ancestors(id: String) async throws -> [VaultNode] {
        try await run(on: .query) { try $0.ancestors(id: id).map(VaultNode.init) }
    }

    public func childCount(parentId: String) async throws -> UInt64 {
        try await run(on: .query) { try $0.childCount(parentId: parentId) }
    }

    public func search(query: String, offset: UInt32, limit: UInt32) async throws -> [VaultNode] {
        try await run(on: .query) { try $0.search(query: query, offset: offset, limit: limit).map(VaultNode.init) }
    }

    public func folderStats(id: String) async throws -> FolderStats {
        try await run(on: .query) { FolderStats(try $0.folderStats(id: id)) }
    }

    public func lookupExactChildren(parentId: String, name: String) async throws -> [VaultNode] {
        try await run(on: .query) { try $0.lookupExactChildren(parentId: parentId, name: name).map(VaultNode.init) }
    }

    public func isDescendant(ancestorId: String, candidateId: String) async throws -> Bool {
        try await run(on: .query) { try $0.isDescendant(ancestorId: ancestorId, candidateId: candidateId) }
    }

    public func resolveDirPath(remoteDir: String) async throws -> String? {
        try await run(on: .query) { try $0.resolveDirPath(remoteDir: remoteDir) }
    }

    // MARK: Mutations

    public func createFolder(parentId: String, name: String) async throws -> VaultNode {
        try await run { VaultNode(try $0.createFolder(parentId: parentId, name: name)) }
    }

    public func renameNode(id: String, newName: String) async throws -> VaultNode {
        try await run { VaultNode(try $0.renameNode(id: id, newName: newName)) }
    }

    public func moveNodes(ids: [String], destParentId: String) async throws -> [VaultNode] {
        try await run { try $0.moveNodes(ids: ids, destParentId: destParentId).map(VaultNode.init) }
    }

    public func deleteNodes(ids: [String]) async throws -> UInt64 {
        try await run { try $0.deleteNodes(ids: ids) }
    }

    // MARK: Uploads

    public func checkUploadConflicts(parentId: String, candidates: [UploadCandidate]) async throws -> [UploadConflict] {
        let ffiCandidates = candidates.map {
            SsyncBindings.UploadCandidate(
                relativePath: $0.relativePath, kind: $0.kind.ffi, size: $0.size,
                mtimeMs: $0.mtimeMs, contentHash: $0.contentHash
            )
        }
        return try await run {
            try $0.checkUploadConflicts(parentId: parentId, candidates: ffiCandidates).map(UploadConflict.init)
        }
    }

    static func ffiUploadRequest(_ request: UploadRequest) throws -> SsyncBindings.UploadRequest {
        SsyncBindings.UploadRequest(
            parentId: request.parentID, name: request.name, mime: request.mime, size: request.size,
            mtimeMs: request.mtimeMs, takenAtMs: request.takenAtMs, width: request.width,
            height: request.height, durationMs: request.durationMs, thumb: request.thumb,
            conflictPolicy: try request.conflictPolicy.uploadPolicy()
        )
    }

    public func uploadStream(
        request: UploadRequest,
        source: any VaultByteSource,
        progress: (any VaultTransferProgress)?,
        cancel: any VaultCancelToken
    ) async throws -> UploadOutcome {
        guard request.conflictPolicy != .cancelAll else { throw SsyncClientError.cancelled }
        let ffiRequest = try Self.ffiUploadRequest(request)
        let id = UUID(), token = SsyncBindings.CancelToken(), lease = SessionLease.performing
        let epoch = sessionLock.withLock { uploads[id] = token; return generation }
        defer { sessionLock.withLock { uploads[id] = nil } }
        let registration = cancel.onCancel { token.cancel() }; defer { cancel.removeHandler(registration) }
        return try await BlockingIO.transfer.run { [self] in
            let verified = request.conflictPolicy == .overwrite && request.expectedOverwriteTarget != nil
            try sessionLock.withLock {
                try validate(epoch, lease)
                if verified { prechecks.insert(id); unacknowledgedMutations += 1 }
            }
            @Sendable func releasePrecheck() {
                if verified { sessionLock.withLock {
                    if prechecks.remove(id) != nil { unacknowledgedMutations -= 1 }
                } }
            }
            defer { releasePrecheck() }
            let boundSource: any VaultByteSource = verified ? PrecheckFencedByteSource(source: source, release: releasePrecheck) : source
            let result = Result { try SsyncBindings.uploadStreamVerified(vault: vault, req: ffiRequest,
                expectedOverwriteNodeId: request.expectedOverwriteTarget?.nodeID, expectedOverwriteSeq: request.expectedOverwriteTarget?.sequence,
                source: FFIByteSource(boundSource), progress: FFIProgress(progress), cancel: token) }
            try sessionLock.withLock { try validate(epoch, lease) }
            return UploadOutcome(try result.mapError(Self.map).get())
        }
    }

    public func nodeSource(id: String) async throws -> NodeSourceInfo {
        try await run(on: .query) {
            let src = try $0.nodeSource(id: id)
            return NodeSourceInfo(
                id: src.id, parentID: src.parentId, name: src.name,
                kind: NodeKind(src.kind), mtimeMs: src.mtimeMs, seq: src.seq,
                size: src.file?.size ?? 0, chunkSize: src.file?.chunkSize ?? 0,
                contentHash: src.file?.contentHash ?? Data(), mime: src.file?.media?.mime ?? ""
            )
        }
    }

    // MARK: Content

    public func readFile(id: String, offset: UInt64, len: UInt32) async throws -> Data {
        try await run { try $0.readFile(id: id, offset: offset, len: len) }
    }

    public func readFileRange(id: String, offset: UInt64, len: UInt32) async throws -> Data {
        try await run { try $0.readFileRange(id: id, offset: offset, len: len) }
    }

    public func openFile(id: String) async throws -> any VaultByteReader {
        try await run { FFIReader(inner: try $0.openFile(id: id)) }
    }

    public func openSnapshot(id: String) async throws -> VaultSnapshot {
        try await run { vault in
            let snapshot = try SsyncBindings.openSnapshot(vault: vault, id: id)
            return VaultSnapshot(reader: FFIReader(inner: snapshot.reader), sequence: snapshot.sequence)
        }
    }

    public func thumbnail(id: String) async throws -> Data? {
        try await run { try $0.thumbnail(id: id) }
    }

    // MARK: Pins & storage

    public func setPinned(id: String, pinned: Bool) async throws {
        try await run { try $0.setPinned(id: id, pinned: pinned) }
    }

    public func listPins(offset: UInt32, limit: UInt32) async throws -> [PinInfo] {
        try await run(on: .query) { try $0.listPins(offset: offset, limit: limit).map(PinInfo.init) }
    }

    public func pinCount() async throws -> UInt64 {
        try await run(on: .query) { try $0.pinCount() }
    }

    public func pinDownloadStep(maxBytes: UInt64) async throws -> PinProgress {
        try await checkedPinStep(maxBytes: maxBytes, check: {})
    }
    func checkedPinStep(maxBytes: UInt64, check: @escaping @Sendable () throws -> Void) async throws -> PinProgress {
        try await run { vault in try check(); return PinProgress(try vault.pinDownloadStep(maxBytes: maxBytes)) }
    }

    public func setSpaceReserve(bytes: UInt64) async throws {
        try await run(on: .control) { try $0.setSpaceReserve(bytes: bytes) }
    }

    public func evictCache(bytesToFree: UInt64) async throws -> UInt64 {
        try await run { try $0.evictCache(bytesToFree: bytesToFree) }
    }

    public func clearCache() async throws -> UInt64 {
        try await run { try $0.clearCache() }
    }

    public func storageStats() async throws -> StorageStats {
        try await run(on: .query) { StorageStats(try $0.storageStats()) }
    }

    // MARK: Transfer limits & exports

    public func setTransferLimits(maxUploadBps: UInt64, maxDownloadBps: UInt64) async throws {
        try await run(on: .control) { try $0.setTransferLimits(maxUploadBps: maxUploadBps, maxDownloadBps: maxDownloadBps) }
    }

    // MARK: Phase 3 durable upload queue (CLIENT_API §7.1)

    public func transferEnqueue(request: UploadRequest) async throws -> UInt64 {
        guard request.conflictPolicy != .cancelAll else { throw SsyncClientError.cancelled }
        // The durable API has no expected-node/sequence precondition. Never silently
        // downgrade a reviewed overwrite to an unconditional overwrite.
        guard request.conflictPolicy != .overwrite else { throw SsyncClientError.invalidArgument }
        let ffiRequest = try Self.ffiUploadRequest(request)
        return try await run(on: .control) { try $0.transferEnqueue(req: ffiRequest) }
    }

    public func transferList(offset: UInt32, limit: UInt32) async throws -> [VaultTransferJob] {
        try await run(on: .query) { try $0.transferList(offset: offset, limit: limit).map(VaultTransferJob.init) }
    }

    public func transferCancel(job: UInt64) async throws { try await run(on: .control) { try $0.transferCancel(job: job) } }

    public func transferResume(job: UInt64) async throws { try await run(on: .control) { try $0.transferResume(job: job) } }

    public func transferRemove(job: UInt64) async throws { try await run(on: .control) { try $0.transferRemove(job: job) } }

    func currentReceiptBindGeneration() -> UInt64 {
        sessionLock.withLock { receiptBindGeneration }
    }

    func bindDurableReceipt(job: UInt64, pin: PinnedUploadSource, key: SecretBytes, restored: Bool, lease: SessionLease?) throws {
        let epoch = sessionLock.withLock { generation }
        try lease?.beginNative()
        defer { lease?.endNative() }
        try sessionLock.withLock {
            try validate(epoch, lease)
            guard !resetInProgress else { throw SsyncClientError.locked }
        }
        try journalDirLock.withLock {
            try sessionLock.withLock {
                try validate(epoch, lease)
                guard !resetInProgress else { throw SsyncClientError.locked }
            }
            try DurableSourceIdentity(directory: paths.dataAnchor).bind(job: job, pin: pin, key: key, restored: restored)
            sessionLock.withLock { receiptBindGeneration &+= 1 }
        }
    }

    func removeDurableReceipt(job: UInt64, lease: SessionLease? = nil) throws {
        try lease?.beginNative()
        defer { lease?.endNative() }
        let epoch = sessionLock.withLock { generation }
        try journalDirLock.withLock {
            try sessionLock.withLock {
                try validate(epoch, lease)
                guard !resetInProgress else { throw SsyncClientError.locked }
            }
            try DurableSourceIdentity(directory: paths.dataAnchor).remove(job: job)
        }
    }

    /// Reaps only receipts absent from a serialized queue snapshot while the owning lease
    /// remains admitted. A bind since snapshot acquisition invalidates the sweep.
    func removeOrphanDurableReceipts(activeJobIDs: Set<UInt64>, expectedBindGeneration: UInt64, lease: SessionLease?) throws {
        let epoch = sessionLock.withLock { generation }
        try lease?.beginNative()
        defer { lease?.endNative() }
        try journalDirLock.withLock {
            let bindCurrent = try sessionLock.withLock {
                try validate(epoch, lease)
                guard !resetInProgress else { throw SsyncClientError.locked }
                return receiptBindGeneration == expectedBindGeneration
            }
            guard bindCurrent else { return }
            try DurableSourceIdentity(directory: paths.dataAnchor).removeOrphans(activeJobIDs: activeJobIDs) { _ in
                try sessionLock.withLock {
                    try validate(epoch, lease)
                    guard !resetInProgress else { throw SsyncClientError.locked }
                }
            }
        }
    }

    /// Same fence as `uploadStream`: the driver's token joins `uploads` so `retire()` (lock,
    /// reset, endpoint change) interrupts it, and a late reply is discarded by generation.
    /// Does not hold `unacknowledgedMutations` across non-interruptible network I/O so a stalled
    /// upload cannot starve subsequent `unlockWithPassword` / `open`.
    private func runDriver<T: Sendable>(cancel: any VaultCancelToken,
                                        _ body: @escaping @Sendable (SsyncBindings.Vault, SsyncBindings.CancelToken) throws -> T) async throws -> T {
        let id = UUID(), token = SsyncBindings.CancelToken(), lease = SessionLease.performing
        let epoch = sessionLock.withLock { uploads[id] = token; return generation }
        defer { sessionLock.withLock { uploads[id] = nil } }
        let registration = cancel.onCancel { token.cancel() }; defer { cancel.removeHandler(registration) }
        return try await BlockingIO.transfer.run { [self] in
            try sessionLock.withLock { try validate(epoch, lease) }
            let result = Result { try body(vault, token) }
            try sessionLock.withLock { try validate(epoch, lease) }
            return try result.mapError(Self.map).get()
        }
    }

    public func transferRun(job: UInt64, source: any VaultByteSource, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> VaultTransferJob {
        try await runDriver(cancel: cancel) { vault, token in
            VaultTransferJob(try vault.transferRun(job: job, source: FFIByteSource(source), progress: FFIProgress(progress), cancel: token))
        }
    }

    public func transferRunQueue(maxJobs: UInt32, sources: any VaultTransferSources, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UInt32 {
        try await runDriver(cancel: cancel) { vault, token in
            try vault.transferRunQueue(maxJobs: maxJobs, sources: FFITransferSources(sources), progress: FFIProgress(progress), cancel: token)
        }
    }

    public func transferRunQueueEligible(eligible: [UInt64], maxJobs: UInt32, sources: any VaultTransferSources, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UInt32 {
        try await runDriver(cancel: cancel) { vault, token in
            try vault.transferRunQueueEligible(eligible: eligible, maxJobs: maxJobs, sources: FFITransferSources(sources), progress: FFIProgress(progress), cancel: token)
        }
    }

    // MARK: Phase 3 focus (CLIENT_API §7.2)

    public func setActiveFolder(_ folderID: String?) async throws {
        try await run(on: .control) { try $0.setActiveFolder(folder: folderID) }
    }

    public func activeFolder() async throws -> String? {
        try await run(on: .query) { try $0.activeFolder() }
    }

    // MARK: Phase 3 transfer policy (CLIENT_API §7.3)

    public func setTransferPolicy(_ policy: VaultTransferPolicy) async throws {
        guard policy.isValid else { throw SsyncClientError.invalidArgument }
        try await run(on: .control) { try $0.setTransferPolicy(policy: policy.ffi) }
    }

    public func setNetworkClass(_ network: VaultNetworkClass) async throws {
        try await run(on: .control) { try $0.setNetworkClass(network: network.ffi) }
    }

    public func transferPolicyBlock() async throws -> VaultPolicyBlock? {
        try await run(on: .query) { try $0.transferPolicyBlock().map(VaultPolicyBlock.init) }
    }

    // MARK: Phase 2 storage maintenance

    public func storageFeatures() async throws -> VaultStorageFeatures? {
        try await run(on: .stats, retirement: .discardReply) { try $0.storageFeatures().map(VaultStorageFeatures.init) }
    }

    public func publishCheckpoint() async throws -> VaultPublishOutcome {
        try await run(on: .transfer, retirement: .discardReply) { VaultPublishOutcome(try $0.publishCheckpoint()) }
    }

    /// Session-only consent; never persisted. Revoking is always applied, even while locked.
    public func setCheckpointTrust(_ allow: Bool) async throws {
        if allow {
            let (epoch, endpointRevision) = sessionLock.withLock { (generation, managedEndpointRevision) }
            try await run(on: .control) { [self] vault in
                // Validation and the store are one critical section with every lock/reset/endpoint
                // revocation (each also revokes after its native transition): a grant either
                // lands first and is revoked, or sees the retired session and is refused.
                try trustLock.withLock {
                    guard sessionLock.withLock({ generation == epoch && !endpointChangeInProgress && managedEndpointRevision == endpointRevision }),
                          VaultState(vault.state()) == .unlocked else { throw SsyncClientError.locked }
                    vault.setCheckpointTrust(allow: true)
                }
            }
        } else {
            // Revocation is unconditional and never waits behind an endpoint change.
            try await control { [self] in revokeTrust($0) }
        }
    }

    public func checkpointTrust() async throws -> Bool {
        try await control(on: .query) { $0.checkpointTrust() }
    }

    public func gcLivePreview() async throws -> VaultGcLivePreview {
        try await run(on: .query) { VaultGcLivePreview(try $0.gcLivePreview()) }
    }

    public func gcDeclare() async throws -> VaultGcInspection {
        try await run(on: .transfer, retirement: .discardReply) { VaultGcInspection(try $0.gcDeclare()) }
    }

    /// Opens (once per session generation) the managed journal in protected `dataDir/managed`.
    private func managedHandle(_ vault: SsyncBindings.Vault, endpointRevision: UInt64) throws -> SsyncBindings.ManagedVault {
        let epoch = sessionLock.withLock { generation }
        if let cached = sessionLock.withLock({ managed?.generation == epoch && managed?.endpointRevision == endpointRevision ? managed?.handle : nil }) { return cached }
        // Callers hold managedOpenLock for admission and opening (never for the RPC).
        let handle = try journalDirLock.withLock { () throws -> SsyncBindings.ManagedVault in
            if let cached = try sessionLock.withLock({ () throws -> SsyncBindings.ManagedVault? in
                guard generation == epoch, !endpointChangeInProgress, managedEndpointRevision == endpointRevision else { throw SsyncClientError.locked }
                return managed?.generation == epoch && managed?.endpointRevision == endpointRevision ? managed?.handle : nil
            }) { return cached }
            let journal = try paths.managedJournalAnchor()
            let d = paths.dataAnchor.identity, j = journal.identity
            return try openManaged(vault: vault, dataDir: paths.dataDir.path, dataDev: UInt64(d.device), dataIno: d.inode,
                                   journalDir: journal.url.path, journalDev: UInt64(j.device), journalIno: j.inode)
        }
        return try sessionLock.withLock {
            guard generation == epoch, !endpointChangeInProgress, managedEndpointRevision == endpointRevision else { throw SsyncClientError.locked }
            if let cached = managed, cached.generation == epoch, cached.endpointRevision == endpointRevision { return cached.handle }
            managed = (epoch, endpointRevision, handle); return handle
        }
    }

    private func withManagedHandle<T>(_ vault: SsyncBindings.Vault, endpointRevision: UInt64,
                                      _ body: (SsyncBindings.ManagedVault) throws -> T) throws -> T {
        // Admission and the (network-free) open are serialized; the RPC itself runs unlocked so
        // local journal calls, trust changes and lifecycle transitions never wait on the server.
        let handle = try managedOpenLock.withLock {
            guard managedAdmissible(endpointRevision) else { throw SsyncClientError.locked }
            return try managedHandle(vault, endpointRevision: endpointRevision)
        }
        let result = Result { try body(handle) }
        // A reply from a handle retired by an endpoint change (or lock) mid-call is discarded.
        guard sessionLock.withLock({ managedEndpointRevision == endpointRevision }) else { throw SsyncClientError.locked }
        return try result.get()
    }

    public func managedSweepPending() async throws -> [VaultManagedSweepPending] {
        let endpointRevision = sessionLock.withLock { managedEndpointRevision }
        return try await run(on: .query) { [self] in
            try withManagedHandle($0, endpointRevision: endpointRevision) { try $0.listSweepPending().map(VaultManagedSweepPending.init) }
        }
    }

    public func managedSweepPreview() async throws -> VaultManagedPreview {
        let endpointRevision = sessionLock.withLock { managedEndpointRevision }
        return try await run(on: .transfer, retirement: .discardReply) { [self] in
            try withManagedHandle($0, endpointRevision: endpointRevision) { VaultManagedPreview(try $0.preview()) }
        }
    }

    public func managedSweepConfirm(manifest: String, cancel: VaultCancellationToken) async throws -> VaultManagedSweepOutcome {
        let id = UUID(), token = SsyncBindings.CancelToken()
        let endpointRevision = sessionLock.withLock { sweeps[id] = token; return managedEndpointRevision }
        defer { sessionLock.withLock { sweeps[id] = nil } }
        let registration = cancel.onCancel { token.cancel() }; defer { cancel.removeHandler(registration) }
        // joinLocal: erase drains this journal writer, which retire() has already cancelled.
        return try await run(on: .transfer, retirement: .joinLocal) { [self] vault in
            // A lock between registration and dispatch already removed (and cancelled) this token.
            guard sessionLock.withLock({ sweeps[id] != nil }) else { throw SsyncClientError.locked }
            return try withManagedHandle(vault, endpointRevision: endpointRevision) { VaultManagedSweepOutcome(try $0.sweepConfirm(manifest: manifest, cancel: token)) }
        }
    }

    public func managedSweepCancel(manifest: String) async throws -> VaultManagedSweepPending {
        let endpointRevision = sessionLock.withLock { managedEndpointRevision }
        return try await run(on: .query) { [self] in
            try withManagedHandle($0, endpointRevision: endpointRevision) { VaultManagedSweepPending(try $0.sweepCancel(manifest: manifest)) }
        }
    }

    // MARK: Trash & Version History

    public func versionHistoryLimit() async throws -> UInt32 {
        try await run(on: .query) { try $0.versionHistoryLimit() }
    }

    public func setVersionHistoryLimit(_ limit: UInt32) async throws {
        try await run(on: .control) { try $0.setVersionHistoryLimit(limit: limit) }
    }

    public func trashNodes(ids: [String]) async throws -> UInt64 {
        try await run { try $0.trashNodes(ids: ids) }
    }

    public func trashCount() async throws -> UInt64 {
        try await run(on: .query) { try $0.trashCount() }
    }

    public func listTrash(offset: UInt32, limit: UInt32) async throws -> [VaultTrashItem] {
        try await run(on: .query) { try $0.listTrash(offset: offset, limit: limit).map(VaultTrashItem.init) }
    }

    public func restoreTrashNodes(ids: [String]) async throws -> [VaultNode] {
        try await run { try $0.restoreTrashNodes(ids: ids).map(VaultNode.init) }
    }

    public func purgeTrashNodes(ids: [String]) async throws -> UInt64 {
        try await run { try $0.purgeTrashNodes(ids: ids) }
    }

    public func emptyTrash() async throws -> UInt64 {
        try await run { try $0.emptyTrash() }
    }

    public func listNodeVersions(id: String) async throws -> [VaultNodeVersion] {
        try await run(on: .query) { try $0.listNodeVersions(id: id).map(VaultNodeVersion.init) }
    }

    public func deletedNodeCount(parentId: String?) async throws -> UInt64 {
        try await run(on: .query) { try $0.deletedNodeCount(parentId: parentId) }
    }

    public func listDeletedNodes(
        parentId: String?, query: String?, offset: UInt32, limit: UInt32
    ) async throws -> [VaultDeletedNode] {
        try await run(on: .query) { try $0.listDeletedNodes(parentId: parentId, query: query, offset: offset, limit: limit).map(VaultDeletedNode.init) }
    }

    public func restoreNodeVersion(id: String, versionSeq: UInt64) async throws -> VaultNode {
        try await run { VaultNode(try $0.restoreNodeVersion(id: id, versionSeq: versionSeq)) }
    }

    public func openNodeVersion(id: String, versionSeq: UInt64) async throws -> any VaultByteReader {
        try await run(on: .query) { FFIReader(inner: try $0.openNodeVersion(id: id, versionSeq: versionSeq)) }
    }

    public func readNodeVersionRange(id: String, versionSeq: UInt64, offset: UInt64, len: UInt32) async throws -> Data {
        try await run(on: .query) { try $0.readNodeVersionRange(id: id, versionSeq: versionSeq, offset: offset, len: len) }
    }

    public func nodeVersionThumbnail(id: String, versionSeq: UInt64) async throws -> Data? {
        try await run(on: .query) { try $0.nodeVersionThumbnail(id: id, versionSeq: versionSeq) }
    }
}
