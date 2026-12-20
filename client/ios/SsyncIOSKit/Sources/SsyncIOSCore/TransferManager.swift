import Foundation
import func SsyncBindings.blake3Digest

public enum UnconfirmedObservation: String, Sendable, Equatable {
    case none, matchingContentPresent, differentContentPresent, absentAtDestination
}

/// Immutable UI snapshot. Retry authority belongs to live work, not a status spelling.
@dynamicMemberLookup public struct TransferRow: Identifiable, Sendable, RedactedDiagnostics {
    public let item: TransferItem
    public let canRetry: Bool
    public let observation: UnconfirmedObservation
    public var id: UUID { item.id }
    public subscript<T>(dynamicMember key: KeyPath<TransferItem, T>) -> T { item[keyPath: key] }
}

private enum UploadPhase { case preDispatch, dispatched }

private enum TransferWork: RedactedDiagnostics {
    case upload(PinnedUploadSource, UploadRequest, expectedName: String?, expectedAncestors: [NodeSourceInfo])
    case export(ExportDiscovery.Entry, ExportDirectory, operation: ExportDirectoryJournal)

    var exportOperation: ExportDirectoryJournal? {
        if case .export(_, _, let operation) = self { return operation }; return nil
    }
}

/// The vault retains the cleanup authority, not the presentation model. All journal
/// bookkeeping is main-actor isolated; filesystem operations stay on the cleanup lane.
@MainActor final class ExportCleanupOwner {
    weak var manager: TransferManager?
    weak var vault: VaultViewModel?
    let participantID = "export-cleanup-\(UUID())"
    var publicationCleanups: [UUID: ExportDirectoryJournal] = [:]
    var pendingRollbacks: [UUID: ExportDirectoryJournal] = [:]
    private(set) var workspace: VaultStoragePaths.ExportWorkspace?
    private let dataDir: URL?

    init(workspace: VaultStoragePaths.ExportWorkspace?, dataDir: URL?) {
        self.workspace = workspace; self.dataDir = dataDir
    }
    func resolveWorkspace() async throws -> VaultStoragePaths.ExportWorkspace {
        if let workspace { return workspace }
        let resolved = try await BlockingIO.cleanup.run { [dataDir] in
            if let dataDir, let live = VaultStoragePaths.workspace(forDataDir: dataDir) { return live }
            return try VaultStoragePaths.standard().exportWorkspace
        }
        workspace = resolved; return resolved
    }
    func verifyStagingEmpty() async throws {
        let owner = try await resolveWorkspace().staging
        try await BlockingIO.cleanup.run { try owner.retryCleanup(requireEmpty: true) }
    }
    func receipt() async -> Bool {
        if let manager {
            guard await manager.awaitCleanupReceipt() else { return false }
        } else {
            for (id, journal) in publicationCleanups {
                do { try await BlockingIO.cleanup.run { try journal.removePartial(id) }; publicationCleanups[id] = nil }
                catch { continue }
            }
            for (id, journal) in pendingRollbacks {
                do { try await BlockingIO.cleanup.run { try journal.rollback() }; pendingRollbacks[id] = nil }
                catch { continue }
            }
            do { try await verifyStagingEmpty() } catch { return false }
            guard publicationCleanups.isEmpty, pendingRollbacks.isEmpty else { return false }
        }
        if manager == nil { vault?.unregisterCleanupParticipant(id: participantID) }
        return true
    }
}

@MainActor
@Observable
public final class TransferManager {
    public private(set) var items: [TransferItem] = []
    public private(set) var isProcessing = false
    public private(set) var pendingConflicts: [UploadConflict] = []
    public private(set) var isAwaitingConflictDecision = false
    public private(set) var conflictPolicies: [UInt64: ConflictPolicy] = [:]
    public private(set) var lastError: String?
    public private(set) var hasAmbiguousExportPublication = false
    public let client: any VaultClient
    public let preferences: AppPreferences
    public let protectedPaths: [URL]
    /// Phase 3 durable driver (`transferEnqueue` + scoped drain with an identity-verified
    /// source) instead of one-shot `uploadStream`. Default: only for the real client; tests
    /// opt the fake in explicitly.
    public let durableUploads: Bool

    public var onIndexMayHaveChanged: (@MainActor () -> Void)?
    private struct Selection { let pin: PinnedUploadSource; let mtimeMs: Int64 }
    private var batch: (parent: String, specs: [Selection], expectedAncestors: [NodeSourceInfo])?
    private var reviewedVersions: [UInt64: VerifiedOverwriteTarget] = [:]
    var exportHooks = ExportDirectory.Hooks()
    let cleanupOwner: ExportCleanupOwner
    private let uploadCache: ParentAnchorCache
    private var observations: [UUID: UnconfirmedObservation] = [:]
    private var preflightID: UUID?
    private var work: [UUID: TransferWork] = [:]
    // Phase 3 durable queue: row -> Core job id, plus the host-owned source registry.
    private var durableJobs: [UUID: UInt64] = [:]
    private var durableEnqueues: [UUID: Task<Void, Never>] = [:]
    private var durableAdoptions: Set<UInt64> = []
    private var durableCancels: Set<UUID> = []
    private var durableDriver: (token: VaultCancellationToken, task: Task<UInt32, Error>)?
    /// Orders restore snapshots/reaping against other restores.
    private var durableQueueTail: Task<Void, Never>?
    private var durableQueueRevision = 0
    public let durableSources = DurableUploadSources()
    /// Job ids of rows restored from Core after unlock; their descriptors were released on lock.
    public private(set) var restoredJobIDs: Set<UInt64> = []
    public func durableJobID(for rowID: UUID) -> UInt64? { durableJobs[rowID] }
    public var hasPendingDurableEnqueues: Bool { !durableEnqueues.isEmpty }
    private var tokens: [UUID: VaultCancellationToken] = [:]
    private var discoveries: [UUID: ExportDirectoryJournal] = [:]
    private var cleanups: [UUID: Task<Void, Error>] = [:]
    private var rollbackTasks: [UUID: Task<Void, Error>] = [:]
    /// Counts admission changes (`resumePolicyBlocked`). An attempt that Core refused with
    /// `policyBlocked` compares it with the value it started under: a wake-up that scanned the
    /// queue while that row was still active would otherwise be lost.
    private var admissionEpoch: UInt64 = 0
    /// Consecutive immediate re-runs of a row after a policy refusal (bounded: never spins).
    private var policyReadmits: [UUID: Int] = [:]
    static let policyReadmitLimit = 3
    private enum PauseReason { case policyBlocked, uploadBusy }
    private var pauseReasons: [UUID: PauseReason] = [:]
    /// Retired durable job IDs whose Core entry was already removed by `transferRemove`,
    /// pending receipt deletion if `removeDurableReceipt` threw.
    private var retiredReceiptJobs: [UUID: UInt64] = [:]
    var onDurableQueueWaitForTail: (@MainActor () -> Void)?
    var onDurableQueueEmpty: (@MainActor () -> Void)?
    var onBeforeAdoptDurableJob: (@MainActor (UInt64) async -> Void)?
    var onBeforeVerifyDurableSource: (@MainActor (UInt64) async -> Void)?
    var removeDurableReceiptOverride: (@Sendable (UInt64, SessionLease?) async throws -> Void)?
    private var generation = 0
    private var vault: VaultViewModel?
    private var workers: [Int: Task<Void, Never>] = [:]

    func drainWorker() async { for worker in Array(workers.values) { await worker.value } }
    // Snapshot before lock so tests can join retired enqueues, not poll a negative assertion.
    func durableEnqueueBarrier() -> Task<Void, Never> {
        let tasks = Array(durableEnqueues.values)
        return Task { for task in tasks { await task.value } }
    }
    func drainDurableQueue() async {
        let enqueues = durableEnqueues.values
        for task in enqueues { await task.value }
        await durableQueueTail?.value
    }
    func drainPartialCleanup() async throws {
        for task in Array(cleanups.values) + Array(rollbackTasks.values) { try await task.value }
        if !cleanupOwner.pendingRollbacks.isEmpty || !cleanupOwner.publicationCleanups.isEmpty { throw ExportCleanupError() }
    }

    init(client: any VaultClient, preferences: AppPreferences = AppPreferences(), protectedPaths: [URL] = [], storagePaths: VaultStoragePaths? = nil, uploadCache: ParentAnchorCache = ParentAnchorCache(), durableUploads: Bool? = nil) {
        self.client = client; self.preferences = preferences
        self.durableUploads = durableUploads ?? (client is RealVaultClient)
        let dataDir = (client as? RealVaultClient).map { URL(fileURLWithPath: $0.dataDir, isDirectory: true) } ?? protectedPaths.first
        cleanupOwner = ExportCleanupOwner(workspace: storagePaths?.exportWorkspace, dataDir: dataDir); self.uploadCache = uploadCache
        hasAmbiguousExportPublication = storagePaths?.hasAmbiguousExportPublishes ?? false
        var paths = protectedPaths
        if let real = client as? RealVaultClient {
            paths += [real.dataDir, real.cacheDir].map { URL(fileURLWithPath: $0) }
        }
        self.protectedPaths = paths
    }

    public convenience init(vault: VaultViewModel, protectedPaths: [URL] = [], storagePaths: VaultStoragePaths? = nil, durableUploads: Bool? = nil) {
        self.init(client: vault.client, preferences: vault.preferences, protectedPaths: protectedPaths, storagePaths: storagePaths, uploadCache: .shared, durableUploads: durableUploads)
        self.vault = vault
        cleanupOwner.manager = self; cleanupOwner.vault = vault
        vault.registerCleanupParticipant(id: cleanupOwner.participantID) { [cleanupOwner] in
            await cleanupOwner.receipt()
        }
        vault.observeWipe(self) { [weak self] in self?.clearOnLock() }
    }
    public var rows: [TransferRow] { items(matching: .all) }
    public func items(matching filter: TransferFilter) -> [TransferRow] {
        items.filter(filter.matches).map { item in
            TransferRow(item: item, canRetry: canRetry(item),
                        observation: observations[item.id] ?? .none)
        }
    }
    private func canRetry(_ item: TransferItem) -> Bool {
        item.status == .failed && tokens[item.id] == nil && work[item.id] != nil && item.direction == .upload
    }
    public func awaitCleanupReceipt() async -> Bool {
        do {
            try await retryExportCleanup(); try await drainPartialCleanup()
            try await cleanupOwner.verifyStagingEmpty()
            return true
        } catch { return false }
    }

    public struct UploadUploadSpec: Sendable, Hashable {
        public var sourceURL: URL
        public var name: String
        public var mime: String
        public var size: UInt64
        public var mtimeMs: Int64
        public init(sourceURL: URL, name: String, mime: String = "", size: UInt64, mtimeMs: Int64 = 0) {
            self.sourceURL = sourceURL; self.name = name; self.mime = mime; self.size = size; self.mtimeMs = mtimeMs
        }
    }

    /// Selection at first open, not continuity with an earlier picker event. The app passes coordinated pins to `beginUpload(parentID:sources:)`.
    public func beginUpload(parentID: String, specs: [UploadUploadSpec]) async throws {
        guard specs.count <= ParentAnchorCache.maxDescriptors else { throw SsyncClientError.invalidArgument }
        try await preflight(parentID: parentID) { id in
            var selected: [Selection] = [], failures: [TransferItem] = []
            for spec in specs {
                do {
                    let pin = try await BlockingIO.transfer.run { [uploadCache] in
                        try PinnedUploadSource.open(url: spec.sourceURL, displayName: spec.name, mime: spec.mime, cache: uploadCache)
                    }
                    guard pin.size == spec.size else { throw SsyncClientError.io }
                    selected.append(Selection(pin: pin, mtimeMs: spec.mtimeMs))
                } catch {
                    guard preflightID == id else { return [] }
                    if error as? SsyncClientError == .invalidArgument { throw error }
                    let message = SsyncClientError.safeMessage(error)
                    failures.append(TransferItem(name: spec.name, direction: .upload, status: .failed, bytesTotal: spec.size, errorMessage: message))
                }
                guard preflightID == id else { return [] }
            }
            items.append(contentsOf: failures)
            if let message = failures.last?.errorMessage { lastError = message }
            return selected
        }
    }
    public func beginUpload(parentID: String, sources: [PinnedUploadSource], expectedAncestors: [NodeSourceInfo] = []) async throws {
        guard sources.count <= ParentAnchorCache.maxDescriptors else { throw SsyncClientError.invalidArgument }
        try await preflight(parentID: parentID, expectedAncestors: expectedAncestors) { _ in sources.map { Selection(pin: $0, mtimeMs: $0.version.mtimeMs) } }
    }
    private func preflight(parentID: String, expectedAncestors: [NodeSourceInfo] = [], select: (UUID) async throws -> [Selection]) async throws {
        let lease = try vault?.gate.acquire()
        guard preflightID == nil, batch == nil else { throw SsyncClientError.conflict }
        let id = UUID(); preflightID = id
        defer { if preflightID == id { preflightID = nil } }
        let specs = try await select(id)
        guard preflightID == id, !specs.isEmpty else { return }
        try lease?.check()
        let candidates = specs.map { UploadCandidate(relativePath: $0.pin.displayName, kind: .file, size: $0.pin.size, mtimeMs: $0.mtimeMs) }
        attempts: for _ in 0..<2 {
            var conflicts = try await SessionLease.$performing.withValue(lease) { try await client.checkUploadConflicts(parentId: parentID, candidates: candidates) }
            try lease?.check(); guard preflightID == id else { return }
            var versions: [UInt64: VerifiedOverwriteTarget] = [:]
            for i in conflicts.indices where conflicts[i].existingNode.kind == .file {
                let existing = conflicts[i].existingNode, index = conflicts[i].index
                guard index < specs.count else { throw SsyncClientError.protocolError }
                let source: NodeSourceInfo
                do { source = try await SessionLease.$performing.withValue(lease) { try await client.nodeSource(id: existing.id) } }
                catch SsyncClientError.notFound { try lease?.check(); guard preflightID == id else { return }; continue attempts }
                try lease?.check(); guard preflightID == id else { return }
                guard source.kind == .file, source.id == existing.id, source.parentID == parentID, source.parentID == existing.parentID,
                      source.name == existing.name, source.size == existing.size, source.mtimeMs == existing.mtimeMs else { continue attempts }
                let spec = specs[Int(index)]
                conflicts[i].existingNode = VaultNode(id: source.id, parentID: source.parentID, name: source.name, displayName: source.name,
                                                      kind: source.kind, size: source.size, mtimeMs: source.mtimeMs, mime: source.mime)
                conflicts[i].likelyIdentical = spec.pin.size == source.size && spec.mtimeMs == source.mtimeMs && spec.mtimeMs > 0
                versions[index] = VerifiedOverwriteTarget(nodeID: source.id, sequence: source.seq)
            }
            try await SessionLease.$performing.withValue(lease) {
                try await Self.verifyFolderMergeAncestors(client: client, ancestors: expectedAncestors, expectedDestinationParentID: parentID)
            }
            try lease?.check(); guard preflightID == id else { return }
            reviewedVersions = versions
            batch = (parentID, specs, expectedAncestors); pendingConflicts = conflicts
            conflictPolicies = Dictionary(conflicts.map { ($0.index, ConflictPolicy.skip) }, uniquingKeysWith: { a, _ in a })
            isAwaitingConflictDecision = !conflicts.isEmpty
            if conflicts.isEmpty { startBatch() }; return
        }
        throw SsyncClientError.conflict
    }
    public static func verifyFolderMergeAncestors(client: any VaultClient, ancestors: [NodeSourceInfo], expectedDestinationParentID: String? = nil) async throws {
        guard let last = ancestors.last else { return }
        for (parent, child) in zip(ancestors, ancestors.dropFirst()) {
            guard child.parentID == parent.id else { throw SsyncClientError.conflict }
        }
        if let expectedDestinationParentID, last.id != expectedDestinationParentID { throw SsyncClientError.conflict }
        for ancestor in ancestors {
            _ = try await verifyFolderMergeTarget(client: client, reviewed: ancestor, expectedParentID: ancestor.parentID)
        }
    }
    public static func createFencedChildFolder(client: any VaultClient, parentID: String, name: String,
                                               ancestors: [NodeSourceInfo]) async throws -> (folder: VaultNode, childAncestors: [NodeSourceInfo]) {
        try await verifyFolderMergeAncestors(client: client, ancestors: ancestors, expectedDestinationParentID: ancestors.isEmpty ? nil : parentID)
        try Task.checkCancellation(); try SessionLease.performing?.check()
        let folder = try await client.createFolder(parentId: parentID, name: name)
        guard !ancestors.isEmpty else { return (folder, []) }
        let sampled = try await sampleFolderMergeTarget(client: client, existing: folder, expectedParentID: parentID)
        return (folder, ancestors + [sampled])
    }
    public static func sampleFolderMergeTarget(client: any VaultClient, existing: VaultNode, expectedParentID: String) async throws -> NodeSourceInfo {
        do {
            let source = try await client.nodeSource(id: existing.id)
            guard source.kind == .dir, source.id == existing.id, source.parentID == expectedParentID,
                  source.name == existing.name else { throw SsyncClientError.conflict }
            return source
        } catch SsyncClientError.notFound { throw SsyncClientError.conflict }
    }
    public static func verifyFolderMergeTarget(client: any VaultClient, reviewed: NodeSourceInfo, expectedParentID: String) async throws -> VaultNode {
        do {
            let current = try await client.nodeSource(id: reviewed.id)
            guard current.kind == .dir, current.id == reviewed.id, reviewed.parentID == expectedParentID,
                  current.parentID == expectedParentID, current.name == reviewed.name, current.seq == reviewed.seq else { throw SsyncClientError.conflict }
            return VaultNode(id: current.id, parentID: current.parentID, name: current.name, displayName: current.name, kind: .dir,
                             size: current.size, mtimeMs: current.mtimeMs, mime: current.mime)
        } catch SsyncClientError.notFound { throw SsyncClientError.conflict }
    }
    public func applyConflictPolicy(_ policy: ConflictPolicy, to conflictIndex: UInt64? = nil, toAll: Bool = false) {
        for conflict in pendingConflicts where toAll || conflict.index == conflictIndex {
            conflictPolicies[conflict.index] = conflict.conflictKind == .kindMismatch && policy != .cancelAll ? .skip : policy
        }
    }
    public func confirmConflictChoices() {
        guard isAwaitingConflictDecision else { return }
        if conflictPolicies.values.contains(.cancelAll) { cancelConflictResolution() } else { startBatch() }
    }
    public func cancelConflictResolution() { clearBatch(); if vault == nil || vault?.gate.lease != nil { lastError = "Upload cancelled." } }
    private func clearBatch() {
        batch = nil; reviewedVersions = [:]; preflightID = nil; pendingConflicts = []; isAwaitingConflictDecision = false; conflictPolicies = [:]
    }
    private func startBatch() {
        guard let batch else { return }
        var skips = 0
        for (index, spec) in batch.specs.enumerated() {
            let choice = conflictPolicies[UInt64(index)]
            if choice == .skip { skips += 1; continue }
            let pin = spec.pin
            let row = TransferItem(name: pin.displayName, direction: .upload, bytesTotal: pin.size)
            let reviewed = choice == .overwrite ? reviewedVersions[UInt64(index)] : nil
            guard choice != .overwrite || reviewed != nil else {
                items.append(TransferItem(name: pin.displayName, direction: .upload, status: .failed, bytesTotal: pin.size, errorMessage: SsyncClientError.conflict.message))
                continue
            }
            let request = UploadRequest(parentID: batch.parent, name: pin.displayName, mime: pin.mime,
                                        size: pin.size, mtimeMs: spec.mtimeMs,
                                        takenAtMs: pin.takenAtMs, width: pin.pixelWidth, height: pin.pixelHeight,
                                        conflictPolicy: choice ?? .skip,
                                        expectedOverwriteTarget: reviewed)
            work[row.id] = .upload(pin, request, expectedName: nil, expectedAncestors: batch.expectedAncestors); items.append(row)
            enqueueDurable(row.id, request: request, lease: vault?.gate.lease)
        }
        clearBatch(); scheduleWorker()
        for _ in 0..<skips { indexMayHaveChanged() }
    }

    /// Core queue administration waits for the current driver and other queue administration.
    private func serializedDurableQueueTask<T: Sendable>(
        _ operation: @escaping @MainActor () async throws -> T
    ) -> Task<T, Error> {
        durableQueueRevision &+= 1
        let previous = durableQueueTail, driver = durableDriver?.task
        let task = Task { @MainActor in
            await previous?.value
            _ = await driver?.result
            try Task.checkCancellation()
            return try await operation()
        }
        durableQueueTail = Task { @MainActor in _ = try? await task.value }
        return task
    }

    private func enqueueDurable(_ id: UUID, request: UploadRequest, lease: SessionLease?) {
        guard durableUploads, request.conflictPolicy != .overwrite,
              case .upload(let pin, _, _, let ancestors) = work[id], ancestors.isEmpty,
              vault == nil || lease?.isValid == true else { return }
        let gen = generation
        durableEnqueues[id] = Task { @MainActor in
            await SessionLease.$performing.withValue(lease) {
                var newJob: UInt64?
                defer {
                    if generation == gen { durableEnqueues[id] = nil }
                }
                do {
                    let expected = try await expectedUploadName(request, permit: TransferPermit(token: VaultCancellationToken(), lease: lease))
                    let seen = try await durableSnapshot(lease: lease)
                    let restoredBefore = restoredJobIDs
                    try Task.checkCancellation(); try lease?.check()
                    var enqueueRequest = request
                    if enqueueRequest.thumbnailPolicy == .auto,
                       (InMemoryVideoPoster.isAppleVideo(name: pin.displayName, mime: pin.mime)
                        || InMemoryVideoPoster.isAppleHEIFImage(name: pin.displayName, mime: pin.mime)
                        || Self.isStrictDecodeImage(name: pin.displayName, mime: pin.mime)) {
                        if let source = try? await BlockingIO.transfer.run({
                            try lease?.check()
                            return try FileHandleByteSource(pinned: pin)
                        }) {
                            await Self.populateAppleMediaUploadPreview(
                                &enqueueRequest,
                                pin: pin,
                                source: source,
                                check: { try Task.checkCancellation(); try lease?.check() }
                            )
                        }
                    }
                    try Task.checkCancellation(); try lease?.check()
                    let job = try await client.transferEnqueue(request: enqueueRequest)
                    try lease?.check()
                    guard generation == gen else { return }
                    if let hook = onBeforeAdoptDurableJob { await hook(job) }
                    try lease?.check()
                    guard generation == gen else { return }
                    guard canAdopt(job), durableAdoptions.insert(job).inserted else { throw SsyncClientError.conflict }
                    defer { if generation == gen { durableAdoptions.remove(job) } }
                    if seen[job] == nil && !restoredBefore.contains(job) { newJob = job }
                    if let hook = onBeforeVerifyDurableSource { await hook(job) }
                    try await BlockingIO.transfer.run {
                        try lease?.check()
                        _ = try DurableUploadSources.verify(pin: pin, request: request)
                    }
                    if let real = client as? RealVaultClient {
                        let key = try await client.exportSessionKey(); defer { key.wipe() }
                        let restored = newJob == nil
                        try await BlockingIO.transfer.run {
                            try lease?.check()
                            try real.bindDurableReceipt(job: job, pin: pin, key: key, restored: restored, lease: lease)
                        }
                    } else if newJob == nil {
                        throw SsyncClientError.missingFile
                    }
                    try lease?.check()
                    guard generation == gen, row(id) != nil else { return }
                    if durableCancels.contains(id) { throw SsyncClientError.cancelled }
                    guard canAdopt(job) else { throw SsyncClientError.conflict }
                    work[id] = .upload(pin, enqueueRequest, expectedName: expected, expectedAncestors: ancestors)
                    claimDurableOwnership(job, for: id)
                    durableSources.register(job: job, pin: pin, request: enqueueRequest)
                    if let i = row(id), items[i].status == .queued { durableDriver?.token.cancel() }
                } catch {
                    guard generation == gen, lease?.isValid != false, row(id) != nil else { return }
                    let cancelled = durableCancels.remove(id) != nil
                    if let job = newJob, canAdopt(job) {
                        cancelCommittedDurable(job, rowID: id, lease: lease, cancelled: cancelled)
                    } else if cancelled, let i = row(id) {
                        items[i].status = .cancelled
                    }
                    work[id] = nil
                    if !cancelled, let i = row(id) {
                        failDurable(at: i, SsyncClientError.safeMessage(error))
                    }
                }
            }
        }
    }

    private func claimDurableOwnership(_ job: UInt64, for rowID: UUID) {
        for staleID in durableJobs.keys where staleID != rowID && durableJobs[staleID] == job {
            if let i = row(staleID) { items.remove(at: i) }
            durableJobs[staleID] = nil
            pauseReasons[staleID] = nil
            policyReadmits[staleID] = nil
            observations[staleID] = nil
        }
        durableJobs[rowID] = job
        restoredJobIDs.remove(job)
    }

    private func canAdopt(_ job: UInt64) -> Bool {
        guard let owner = durableJobs.first(where: { $0.value == job }) else { return true }
        return restoredJobIDs.contains(job) && row(owner.key).map { items[$0].status == .paused } == true
    }

    private func durableSnapshot(lease: SessionLease?, matching ids: Set<UInt64>? = nil) async throws -> [UInt64: VaultTransferJob] {
        var jobs: [UInt64: VaultTransferJob] = [:], offset: UInt32 = 0
        while true {
            try Task.checkCancellation(); try lease?.check()
            let page = try await client.transferList(offset: offset, limit: 1000)
            try lease?.check()
            for job in page where ids?.contains(job.id) != false { jobs[job.id] = job }
            if page.count < 1000 || jobs.count == ids?.count { return jobs }
            offset += 1000
        }
    }

    @discardableResult public func restoreDurableUploads() async -> Int {
        let lease = try? vault?.gate.acquire()
        guard vault == nil || lease != nil else { return 0 }
        let gen = generation
        do {
            guard durableUploads else { return 0 }
            let jobs = try await serializedDurableQueueTask { @MainActor [client] in
                try await SessionLease.$performing.withValue(lease) {
                    let bindGen = (client as? RealVaultClient)?.currentReceiptBindGeneration() ?? 0
                    let snapshot = try await self.durableSnapshot(lease: lease)
                    let jobs = snapshot.values.filter { $0.state.isUnfinished && $0.state != .cancelled }
                    // Keep terminal rows still owned by this manager until it reconciles them.
                    for job in snapshot.values where job.state == .done || job.state == .cancelled {
                        let jobID = job.id
                        guard !self.durableJobs.values.contains(jobID), !self.durableAdoptions.contains(jobID) else { continue }
                        try lease?.check()
                        try await client.transferRemove(job: jobID)
                        try await self.removeDurableReceipt(job: jobID, lease: lease)
                    }
                    if let real = client as? RealVaultClient {
                        let activeSnapshot = Set(jobs.map(\.id)).union(self.durableJobs.values).union(self.durableAdoptions)
                        try await BlockingIO.cleanup.run {
                            try real.removeOrphanDurableReceipts(activeJobIDs: activeSnapshot, expectedBindGeneration: bindGen, lease: lease)
                        }
                    }
                    return jobs.sorted { $0.id > $1.id }
                }
            }.value
            try lease?.check(); guard generation == gen else { return 0 }
            var added = 0
            for job in jobs where !durableJobs.values.contains(job.id) && !durableAdoptions.contains(job.id) {
                let row = TransferItem(name: job.name, direction: .upload, status: .paused, bytesDone: job.bytesDone,
                                       bytesTotal: job.size, errorMessage: Self.restoredSourceMessage)
                items.append(row); durableJobs[row.id] = job.id; restoredJobIDs.insert(job.id); added += 1
            }
            return added
        } catch { if generation == gen { lastError = SsyncClientError.safeMessage(error) }; return 0 }
    }
    /// Row message for a Core job restored from the secure queue; the app localizes it through `VaultMessage`
    /// from a nonisolated context, so like `uploadBusyExhaustedMessage` it is not main-actor-isolated.
    public nonisolated static let restoredSourceMessage = "Restored from the secure queue. Upload the same file to the same folder to resume, or Cancel to discard."

    /// Row message once `uploadBusy` is surfaced; requires explicit Resume.
    public nonisolated static let uploadBusyExhaustedMessage = "The server is still busy with other uploads. The upload is kept. Resume to try again."

    /// Row/banner message when "Start fresh" cannot find the retained Core job in the queue snapshot.
    public nonisolated static let unconfirmedJobMissingMessage = "Upload job is no longer in the queue. Check the vault, or discard this item."

    /// Suspends a row after Core surfaces `uploadBusy`: nothing was committed and the journal is
    /// intact, so the row pauses with its descriptor kept until an explicit Resume.
    private func pauseUploadBusy(at i: Int) {
        let id = items[i].id
        pauseReasons[id] = .uploadBusy
        items[i].status = .paused; items[i].speedBps = 0
        items[i].errorMessage = Self.uploadBusyExhaustedMessage
        lastError = items[i].errorMessage
    }

    @discardableResult private func scheduleWorker() -> Task<Void, Never>? {
        let gen = generation, lease = vault?.gate.lease
        if let worker = workers[gen] { return worker }
        guard vault == nil || lease != nil, items.contains(where: { $0.status == .queued }) else { return nil }
        isProcessing = true
        let worker = Task {
            await SessionLease.$performing.withValue(lease) {
                await processQueue(generation: gen, lease: lease)
            }
        }
        workers[gen] = worker; return worker
    }

    private func processQueue(generation gen: Int, lease: SessionLease?) async {
        defer {
            workers[gen] = nil
            if generation == gen { isProcessing = false }
        }
        while gen == generation, let index = items.firstIndex(where: { $0.status == .queued }) {
            let id = items[index].id
            if durableEnqueues[id] != nil || durableJobs[id] != nil {
                for item in items where item.status == .queued { await durableEnqueues[item.id]?.value }
                guard gen == generation, lease?.isValid != false else { return }
                if let next = items.first(where: { $0.status == .queued }), durableJobs[next.id] != nil {
                    await runDurableQueue(generation: gen, lease: lease)
                }
                continue
            }
            let token = VaultCancellationToken()
            guard let descriptor = work[id] else { items[index].status = .failed; continue }
            let permit = TransferPermit(token: token, lease: lease, parent: descriptor.exportOperation?.token)
            tokens[id] = token; items[index].status = .active
            let start = Date.now
            let progress = ProgressRelay { [weak self] done, total in
                Task { @MainActor [weak self] in
                    self?.progress(id, token: token, start: start, done: done, total: total)
                }
            }
            var phase = UploadPhase.preDispatch
            do {
                let status: TransferStatus
                switch descriptor {
                case .upload(let pin, var request, _, let ancestors):
                    let source = try await BlockingIO.transfer.run {
                        try permit.check(); return try FileHandleByteSource(pinned: pin)
                    }
                    if request.thumbnailPolicy == .auto {
                        await Self.populateAppleMediaUploadPreview(&request, pin: pin, source: source, check: permit.check)
                    }
                    let expected = try await expectedUploadName(request, permit: permit)
                    _ = try await BlockingIO.transfer.run { try source.len() }
                    try await Self.verifyFolderMergeAncestors(client: client, ancestors: ancestors, expectedDestinationParentID: request.parentID)
                    try permit.check(); guard gen == generation else { return }
                    work[id] = .upload(pin, request, expectedName: expected, expectedAncestors: ancestors)
                    phase = .dispatched
                    let outcome = try await client.uploadStream(request: request, source: source, progress: progress, cancel: token)
                    try lease?.check()
                    guard gen == generation else { return }
                    status = outcome.status == .skipped ? .skipped : .finished
                case .export(let node, let directory, let journal):
                    if let vault, let lease {
                        try await DownloadGuard.run(vault: vault, lease: lease, checkPolicy: permit.check) {
                            try await export(node, to: directory, journal: journal, id: id, permit: permit, start: start)
                        }
                    } else {
                        try await client.setSpaceReserve(bytes: preferences.spaceReserveBytes)
                        try await export(node, to: directory, journal: journal, id: id, permit: permit, start: start)
                    }
                    status = .finished
                }
                if gen == generation, let i = row(id) { finish(id, at: i, status: status) }
            } catch {
                // A stopped reader can return before the independent rollback lane. Do not
                // acknowledge cancellation until both its partial and the directory journal agree.
                var rollbackFailed = false
                if let journal = descriptor.exportOperation, journal.token.isCancelled() {
                    if case .failure = await scheduleRollback(journal, rowID: id).result { rollbackFailed = true }
                }
                if gen == generation, let i = row(id), case .uploadBusy? = error as? SsyncClientError,
                   items[i].status == .cancelling || durableCancels.contains(id) {
                    // A cancellation racing the server refusal wins.
                    items[i].status = .cancelled; work[id] = nil
                } else if gen == generation, let i = row(id), case .uploadBusy? = error as? SsyncClientError,
                          items[i].status == .pausing {
                    // Respect the explicit pause.
                    items[i].status = .paused; items[i].speedBps = 0
                } else if gen == generation, let i = row(id), case .uploadBusy? = error as? SsyncClientError {
                    // Core surfaced a 429 upload_busy: nothing was committed, so pause without
                    // automatic Swift retry until an explicit Resume.
                    pauseUploadBusy(at: i)
                } else if gen == generation, let i = row(id) {
                    if case .upload = descriptor, error as? SsyncClientError == .readOnly {
                        // A definite 403 refusal committed nothing, even after dispatch.
                        items[i].status = .failed; items[i].errorMessage = SsyncClientError.readOnly.message
                        lastError = items[i].errorMessage; work[id] = nil
                        if let lease, lease.isValid { vault?.markReadOnlySession() }
                    } else if case .upload(_, let request, _, _) = descriptor, error as? SsyncClientError == .conflict,
                       phase == .preDispatch || request.expectedOverwriteTarget != nil {
                        items[i].status = .failed; items[i].errorMessage = SsyncClientError.conflict.message
                        lastError = items[i].errorMessage; work[id] = nil // Consent is stale; require fresh preflight.
                    } else if phase == .dispatched {
                        items[i].status = .unconfirmed
                        items[i].errorMessage = "Upload outcome unknown. Check the vault before uploading again."
                        lastError = items[i].errorMessage
                    } else if rollbackFailed || error is ExportCleanupError || items[i].errorMessage == ExportCleanupError.message {
                        reportCleanupFailure(id)
                    } else if error as? SsyncClientError == .exportFolderOnly {
                        items[i].status = .failed; items[i].errorMessage = SsyncClientError.exportFolderOnly.message; lastError = items[i].errorMessage
                    } else if permit.isCancelled {
                        items[i].status = items[i].status == .pausing ? .paused : .cancelled
                        if items[i].status == .cancelled { work[id] = nil }
                    } else {
                        if case .upload = descriptor, error as? SsyncClientError == .io { work[id] = nil }
                        items[i].status = .failed; items[i].errorMessage = SsyncClientError.safeMessage(error); lastError = items[i].errorMessage
                    }
                }
            }
            if phase == .dispatched, generation == gen { indexMayHaveChanged() }
            if let journal = descriptor.exportOperation {
                if let i = row(id), items[i].status == .failed {
                    work[id] = nil
                    _ = await abort(journal, rowID: id).result
                } else if journal.needsFinalRollback, !work.values.contains(where: { $0.exportOperation === journal }) {
                    _ = await scheduleRollback(journal, rowID: id).result
                }
            }
            tokens[id] = nil
        }
    }
    private func runDurableQueue(generation gen: Int, lease: SessionLease?) async {
        var revision: Int
        repeat {
            revision = durableQueueRevision
            if let tail = durableQueueTail {
                onDurableQueueWaitForTail?()
                await tail.value
            }
            guard gen == generation, lease?.isValid != false else { return }
        } while revision != durableQueueRevision
        let candidates = items.compactMap { item -> (UUID, UInt64)? in
            guard item.status == .queued, work[item.id] != nil, let job = durableJobs[item.id],
                  !restoredJobIDs.contains(job), durableSources.contains(job: job) else { return nil }
            return (item.id, job)
        }
        // ponytail: Core accepts 1,000 IDs; global focus across larger sets needs a larger Core scope.
        let members = Dictionary(uniqueKeysWithValues: candidates.sorted { $0.1 < $1.1 }.prefix(1000).map { ($0.1, $0.0) })
        guard !members.isEmpty else {
            if let i = items.firstIndex(where: { $0.status == .queued && durableJobs[$0.id] != nil }) {
                failDurable(at: i, SsyncClientError.missingFile.message)
            }
            onDurableQueueEmpty?()
            return
        }
        let token = VaultCancellationToken(), admission = admissionEpoch
        for id in members.values { tokens[id] = token }
        if members.count == 1, let id = members.values.first, let i = row(id) { items[i].status = .active }
        defer { for id in members.values where tokens[id] === token { tokens[id] = nil } }
        let start = Date.now, ids = Set(members.keys)
        let sources = ScopedUploadSources(registry: durableSources, eligible: ids, permit: TransferPermit(token: token, lease: lease)) { [weak self] job in
            Task { @MainActor [weak self] in
                guard let self, let id = members[job], self.tokens[id] === token, !token.isCancelled(),
                      let i = self.row(id), self.items[i].status == .queued else { return }
                for j in self.items.indices where j != i && self.tokens[self.items[j].id] === token && self.items[j].status == .active {
                    self.items[j].status = .queued; self.items[j].speedBps = 0
                }
                self.items[i].status = .active
            }
        }
        // One-job groups make Core's group progress attribution unambiguous: at most one
        // opened source can own the group's progress. Call-level uploadBusy pauses all
        // eligible unfinished members uniformly.
        let scopedGroupLimit: UInt32 = 1
        let progress = ProgressRelay { [weak self] done, total in
            guard let job = sources.lastOpened, let id = members[job] else { return }
            Task { @MainActor [weak self] in
                guard let self, sources.lastOpened == job, let i = self.row(id), self.items[i].bytesTotal == total else { return }
                self.progress(id, token: token, start: start, done: done, total: total)
            }
        }
        let task = Task { try await client.transferRunQueueEligible(eligible: ids.sorted(), maxJobs: scopedGroupLimit, sources: sources, progress: progress, cancel: token) }
        durableDriver = (token, task)
        let result = await task.result
        if durableDriver?.token === token { durableDriver = nil }
        guard gen == generation, lease?.isValid != false else { return }
        let failure: Error?
        if case .failure(let error) = result { failure = error } else { failure = nil }
        var jobs: [UInt64: VaultTransferJob] = [:]
        do {
            jobs = try await durableSnapshot(lease: lease, matching: ids)
            let missing = ids.subtracting(jobs.keys)
            if !missing.isEmpty {
                let retry = try await durableSnapshot(lease: lease, matching: missing)
                jobs.merge(retry) { _, new in new }
            }
        } catch {
            // Preserve any jobs already observed before a partial snapshot failure; missing
            // members are handled below without publishing terminal or resumable outcomes.
        }
        guard gen == generation, lease?.isValid != false else { return }
        var reason: VaultPolicyBlock?, admissionOpen = false
        if failure as? SsyncClientError == .policyBlocked {
            do { reason = try await client.transferPolicyBlock(); admissionOpen = reason == nil } catch {}
        }
        guard gen == generation, lease?.isValid != false else { return }
        let open = sources.lastOpened
        for job in ids.sorted() {
            guard let id = members[job], tokens[id] === token, durableJobs[id] == job, let i = row(id) else { continue }
            let core = jobs[job]
            items[i].speedBps = 0
            if let core { items[i].bytesDone = core.bytesDone }
            if core?.state == .done {
                durableCancels.remove(id)
                items[i].nodeID = core?.nodeID
                finish(id, at: i, status: .finished)
            } else if durableCancels.contains(id) || items[i].status == .cancelling {
                cancelCommittedDurable(job, rowID: id, lease: lease, confirmSnapshot: core == nil)
                continue
            } else if core == nil {
                markDurableUnconfirmed(at: i)
            } else if items[i].status == .pausing || items[i].status == .paused {
                pauseReasons[id] = nil
                items[i].status = .paused; items[i].errorMessage = nil; policyReadmits[id] = nil
            } else if core?.state == .failed {
                let message = core?.error ?? SsyncClientError.internalError.message
                failDurable(at: i, message == "protocol: forbidden" ? SsyncClientError.readOnly.message : message)
            } else if core?.state == .cancelled {
                failDurable(at: i, SsyncClientError.notFound.message)
                work[id] = nil
                durableSources.remove(job: job)
            } else if let failure {
                let error = failure as? SsyncClientError
                switch error {
                case .policyBlocked:
                    let readmits = policyReadmits[id] ?? 0
                    if (admissionOpen || admission != admissionEpoch), readmits < Self.policyReadmitLimit {
                        policyReadmits[id] = readmits + 1; items[i].status = .queued
                    } else {
                        pauseReasons[id] = .policyBlocked
                        policyReadmits[id] = nil; items[i].status = .paused
                        items[i].errorMessage = reason?.message ?? SsyncClientError.policyBlocked.message; lastError = items[i].errorMessage
                    }
                case .uploadBusy:
                    pauseUploadBusy(at: i)
                case .network, .protocolError, .io, .internalError:
                    if sources.hasOpened(job) { markDurableUnconfirmed(at: i) }
                    else if open != nil { items[i].status = .queued }
                    else { failDurable(at: i, SsyncClientError.safeMessage(failure)) }
                case .cancelled where token.isCancelled():
                    items[i].status = .queued
                default:
                    if failure is CancellationError && token.isCancelled() { items[i].status = .queued }
                    else { failDurable(at: i, SsyncClientError.safeMessage(failure)) }
                }
            } else if token.isCancelled() {
                items[i].status = .queued
            } else {
                failDurable(at: i, SsyncClientError.conflict.message)
            }
        }
        indexMayHaveChanged()
    }

    private func markDurableUnconfirmed(at i: Int) {
        items[i].status = .unconfirmed
        items[i].errorMessage = "Upload outcome unknown. Check the vault before uploading again."
        lastError = items[i].errorMessage
    }

    private func failDurable(at i: Int, _ message: String) {
        let id = items[i].id
        pauseReasons[id] = nil
        items[i].status = .failed; items[i].errorMessage = message; lastError = message
        if message == SsyncClientError.readOnly.message {
            work[id] = nil
            if let job = durableJobs[id] { durableSources.remove(job: job) }
            vault?.markReadOnlySession()
        }
    }

    private func finish(_ id: UUID, at i: Int, status: TransferStatus) {
        items[i].status = status
        policyReadmits[id] = nil
        let wasBusy = pauseReasons.removeValue(forKey: id) == .uploadBusy
        if wasBusy || items[i].errorMessage == Self.uploadBusyExhaustedMessage { items[i].errorMessage = nil }
        if lastError == Self.uploadBusyExhaustedMessage {
            lastError = items.first(where: {
                $0.id != id && !$0.status.isTerminal && $0.status != .cancelling &&
                (pauseReasons[$0.id] == .uploadBusy || $0.errorMessage == Self.uploadBusyExhaustedMessage)
            })?.errorMessage
        }
        items[i].bytesDone = items[i].bytesTotal; work[id] = nil
        if let job = durableJobs[id] {
            durableSources.remove(job: job)
        }
    }

    private func indexMayHaveChanged() {
        vault?.gate.invalidateContent(); onIndexMayHaveChanged?()
    }

    private func cancelCommittedDurable(_ job: UInt64, rowID: UUID, lease: SessionLease?, cancelled: Bool = true, confirmSnapshot: Bool = false) {
        // Never borrow the successor's authority (including via a nil task-local lease).
        guard vault == nil || lease?.isValid == true, row(rowID) != nil else { return }
        let gen = generation
        durableCancels.remove(rowID)
        durableDriver?.token.cancel()
        claimDurableOwnership(job, for: rowID)
        durableSources.remove(job: job)
        if cancelled, let i = row(rowID) {
            items[i].status = .cancelling
            if !confirmSnapshot { work[rowID] = nil }
        }
        // Core's queue-admin lane uses try_lock. Concurrent Cancel All calls must
        // not race one another and silently discard a conflict.
        _ = serializedDurableQueueTask { @MainActor [client] in
            do {
                guard self.generation == gen else { return }
                try lease?.check()
                try await SessionLease.$performing.withValue(lease) {
                    try await client.transferCancel(job: job)
                }
                try lease?.check()
                guard self.generation == gen else { return }
                if cancelled {
                    if confirmSnapshot {
                        let snap = try await self.durableSnapshot(lease: lease, matching: [job])
                        guard self.generation == gen, let i = self.row(rowID) else { return }
                        if snap[job]?.state == .done {
                            self.items[i].nodeID = snap[job]?.nodeID
                            self.finish(rowID, at: i, status: .finished)
                            self.indexMayHaveChanged()
                        } else if snap[job]?.state == .cancelled {
                            self.work[rowID] = nil
                            self.items[i].status = .cancelled
                        } else {
                            self.markDurableUnconfirmed(at: i)
                        }
                    } else if let i = self.row(rowID) {
                        self.items[i].status = .cancelled
                    }
                }
            } catch {
                guard self.generation == gen, lease?.isValid != false else { return }
                if let i = self.row(rowID) {
                    if confirmSnapshot {
                        self.markDurableUnconfirmed(at: i)
                    } else {
                        self.items[i].status = .paused
                        self.items[i].errorMessage = SsyncClientError.safeMessage(error)
                    }
                }
            }
        }
    }

    /// Native chooses Keep Both's suffix under its own mutation lock. Remember a name
    /// observed absent before dispatch for positive reconciliation only. A concurrent
    /// writer may have made native choose a different name; absence is never a receipt.
    private func expectedUploadName(_ request: UploadRequest, permit: TransferPermit) async throws -> String? {
        guard request.conflictPolicy == .keepBoth else { return request.name }
        // Limit speculative lookup work; the upload itself doesn't require a prediction.
        for n in 1...32 {
            try permit.check()
            let name = n == 1 ? request.name : NameValidator.collisionCandidate(request.name, index: n)
            if try await client.lookupExactChildren(parentId: request.parentID, name: name).isEmpty { return name }
        }
        return nil
    }
    private var reconciling: Set<UUID> = []
    public func reconcileUnconfirmed(id: UUID) async {
        guard let i = row(id), items[i].status == .unconfirmed, case .upload(let pin, let request, let expectedName, _) = work[id], reconciling.insert(id).inserted else { return }
        observations[id] = nil
        defer { reconciling.remove(id) }
        let gen = generation
        do {
            let lease = try vault?.gate.acquire()
            defer { if generation == gen { indexMayHaveChanged() } }
            let observed: UnconfirmedObservation = try await SessionLease.$performing.withValue(lease) {
                _ = try await client.syncNow(); try lease?.check()
                // Keep Both can commit under a server-selected suffix. Without an append receipt,
                // absence of the original name cannot authorize replay of that policy.
                guard let expectedName else { return .none }
                let nodes = try await client.lookupExactChildren(parentId: request.parentID, name: expectedName)
                if nodes.isEmpty { return .absentAtDestination }
                guard nodes.count == 1, let node = nodes.first else { return .none }
                let info = try await client.nodeSource(id: node.id)
                guard info.id == node.id, info.parentID == request.parentID, info.name == expectedName else { return .none }
                guard info.kind == .file, info.size == pin.size else { return .differentContentPresent }
                // The binding only exposes a one-shot BLAKE3. Never buffer an unbounded
                // provider file to infer a receipt; compare a verified snapshot in chunks instead.
                if pin.size <= ViewerBudget.encodedCap {
                    let digest = try await BlockingIO.transfer.run {
                        let source = try FileHandleByteSource(pinned: pin)
                        return blake3Digest(data: try source.read(offset: 0, len: UInt32(pin.size)))
                    }
                    return digest == info.contentHash ? .matchingContentPresent : .differentContentPresent
                }
                let snapshot = try await client.openSnapshot(id: node.id)
                guard snapshot.sequence == info.seq else { return .none }
                return try await BlockingIO.transfer.run {
                    let source = try FileHandleByteSource(pinned: pin); var offset: UInt64 = 0
                    while true {
                        try lease?.check()
                        let bytes = try snapshot.reader.readNext(len: FileHandleByteSource.chunkSize)
                        if bytes.isEmpty { return offset == pin.size ? .matchingContentPresent : .differentContentPresent }
                        guard bytes == (try source.read(offset: offset, len: UInt32(bytes.count))) else { return .differentContentPresent }
                        offset += UInt64(bytes.count)
                    }
                }
            }
            try lease?.check()
            guard generation == gen, let i = row(id), items[i].status == .unconfirmed else { return }
            observations[id] = observed
        } catch { if generation == gen { lastError = SsyncClientError.safeMessage(error) } }
    }
    public func startFreshUploadFromUnconfirmed(id: UUID) async {
        guard let i = row(id), items[i].status == .unconfirmed, case .upload(let pin, let request, _, let ancestors) = work[id] else { return }
        let gen = generation
        if let job = durableJobs[id] {
            let lease = vault?.gate.lease
            guard vault == nil || lease?.isValid == true else { return }
            do {
                enum Outcome { case settled, retired, missing }
                let outcome: Outcome = try await SessionLease.$performing.withValue(lease) {
                    try await serializedDurableQueueTask { @MainActor [client] in
                        let requireActiveUnconfirmed: () throws -> Int = {
                            try lease?.check()
                            guard self.generation == gen, self.durableJobs[id] == job,
                                  let current = self.row(id), self.items[current].status == .unconfirmed else {
                                throw SsyncClientError.cancelled
                            }
                            return current
                        }
                        _ = try requireActiveUnconfirmed()
                        let initial = try await self.durableSnapshot(lease: lease, matching: [job])
                        let current = try requireActiveUnconfirmed()
                        guard let core = initial[job] else {
                            self.items[current].errorMessage = Self.unconfirmedJobMissingMessage
                            self.lastError = Self.unconfirmedJobMissingMessage
                            return .missing
                        }
                        if core.state == .done {
                            self.items[current].nodeID = core.nodeID
                            self.finish(id, at: current, status: .finished)
                            self.indexMayHaveChanged()
                            return .settled
                        }
                        if core.state.isUnfinished && core.state != .cancelled {
                            try await client.transferCancel(job: job)
                            _ = try requireActiveUnconfirmed()
                            let after = try await self.durableSnapshot(lease: lease, matching: [job])
                            let latest = try requireActiveUnconfirmed()
                            if after[job]?.state == .done {
                                self.items[latest].nodeID = after[job]?.nodeID
                                self.finish(id, at: latest, status: .finished)
                                self.indexMayHaveChanged()
                                return .settled
                            }
                        }
                        try await client.transferRemove(job: job)
                        _ = try requireActiveUnconfirmed()
                        // Core has removed `job`; retire Swift ownership immediately so a receipt
                        // deletion error cannot dead-end "Start fresh" on `.missing`, and retain
                        // the retired job ID until its receipt is deleted.
                        self.durableJobs.removeValue(forKey: id)
                        self.restoredJobIDs.remove(job)
                        self.durableSources.remove(job: job)
                        self.retiredReceiptJobs[id] = job
                        try await self.removeDurableReceipt(job: job, lease: lease)
                        self.retiredReceiptJobs.removeValue(forKey: id)
                        try lease?.check()
                        guard self.generation == gen, let current = self.row(id), self.items[current].status == .unconfirmed else {
                            throw SsyncClientError.cancelled
                        }
                        return .retired
                    }.value
                }
                guard gen == generation, outcome == .retired,
                      durableJobs[id] == nil, retiredReceiptJobs[id] == nil,
                      let current = row(id), items[current].status == .unconfirmed else { return }
            } catch {
                if gen == generation, row(id) != nil, (durableJobs[id] == job || retiredReceiptJobs[id] == job) {
                    lastError = SsyncClientError.safeMessage(error)
                }
                return
            }
        } else if let retiredJob = retiredReceiptJobs[id] {
            let lease = vault?.gate.lease
            guard vault == nil || lease?.isValid == true else { return }
            do {
                try await SessionLease.$performing.withValue(lease) {
                    try await serializedDurableQueueTask { @MainActor in
                        try lease?.check()
                        guard self.generation == gen, self.retiredReceiptJobs[id] == retiredJob,
                              let current = self.row(id), self.items[current].status == .unconfirmed else {
                            throw SsyncClientError.cancelled
                        }
                        try await self.removeDurableReceipt(job: retiredJob, lease: lease)
                        self.retiredReceiptJobs.removeValue(forKey: id)
                        try lease?.check()
                        guard self.generation == gen, let latest = self.row(id), self.items[latest].status == .unconfirmed else {
                            throw SsyncClientError.cancelled
                        }
                    }.value
                }
                guard gen == generation, retiredReceiptJobs[id] == nil,
                      let current = row(id), items[current].status == .unconfirmed else { return }
            } catch {
                if gen == generation, row(id) != nil, retiredReceiptJobs[id] == retiredJob {
                    lastError = SsyncClientError.safeMessage(error)
                }
                return
            }
        }
        do { try await beginUpload(parentID: request.parentID, sources: [pin], expectedAncestors: ancestors) }
        catch { if gen == generation { lastError = SsyncClientError.safeMessage(error) } }
    }
    public func discardUnconfirmed(id: UUID) {
        guard let i = row(id), items[i].status == .unconfirmed else { return }
        if let job = durableJobs.removeValue(forKey: id) { durableSources.remove(job: job); forgetDurable(job) }
        if let retiredJob = retiredReceiptJobs.removeValue(forKey: id) {
            let lease = vault?.gate.lease, gen = generation
            if vault == nil || lease?.isValid == true {
                _ = serializedDurableQueueTask { @MainActor [lease] in
                    guard self.generation == gen else { return }
                    try lease?.check()
                    try? await SessionLease.$performing.withValue(lease) {
                        try await self.removeDurableReceipt(job: retiredJob, lease: lease)
                    }
                }
            }
        }
        pauseReasons[id] = nil; work[id] = nil; observations[id] = nil; items.remove(at: i)
    }
    private func row(_ id: UUID) -> Int? { items.firstIndex { $0.id == id } }
    private func progress(_ id: UUID, token: VaultCancellationToken, start: Date, done: UInt64, total: UInt64) {
        guard tokens[id] === token, !token.isCancelled(), let i = row(id), items[i].status == .active else { return }
        items[i].bytesDone = max(done, items[i].bytesDone); items[i].bytesTotal = total
        items[i].speedBps = Double(items[i].bytesDone) / max(Date.now.timeIntervalSince(start), 0.001)
    }

    /// URL convenience: selection at first open. Picker callers should synchronously take and pass the capability instead.
    public func exportNodes(_ nodes: [VaultNode], to destinationDirectory: URL, releaseScope: (@Sendable () -> Void)? = nil) async {
        do { await exportNodes(nodes, to: try .open(url: destinationDirectory, releaseScope: releaseScope)) }
        catch { lastError = SsyncClientError.safeMessage(error) }
    }
    public func exportNodes(_ nodes: [VaultNode], to selection: SelectedExportDirectory) async {
        let journal = ExportDirectoryJournal(selection: selection)
        let gen = generation, token = journal.token
        discoveries[journal.id] = journal
        defer { discoveries[journal.id] = nil }
        do {
            let lease = try vault?.gate.acquire(), permit = TransferPermit(token: token, lease: lease)
            let discovery = ExportDiscovery(permit: permit, contentRevision: { [gate = vault?.gate] in gate?.currentContentRevision ?? 0 })
            try await withTaskCancellationHandler {
                let workspace = try await cleanupOwner.resolveWorkspace()
                let root = try await BlockingIO.shared.run { [protectedPaths, exportHooks] in
                    try permit.check(); return try ExportDirectory(selection: selection, excluding: protectedPaths, workspace: workspace, hooks: exportHooks)
                }
                try await retryExportCleanup()
                try await SessionLease.$performing.withValue(lease) {
                    _ = try await discovery.discover(nodes, client: client) { entries in
                        for entry in entries {
                            let node = entry.node, row = TransferItem(name: node.name, direction: .download, bytesTotal: node.size, nodeID: node.id)
                            work[row.id] = .export(entry, root, operation: journal); items.append(row)
                        }
                    }
                }
                discoveries[journal.id] = nil // Queue descriptors now own the operation (including paused rows).
                await scheduleWorker()?.value
            } onCancel: {
                token.cancel(); Task { @MainActor in _ = abort(journal) }
            }
        } catch {
            if error as? SsyncClientError == .ambiguousExportPublication { hasAmbiguousExportPublication = true }
            if generation == gen, !token.isCancelled(), vault == nil || vault?.gate.lease != nil {
                lastError = error is ExportCleanupError ? ExportCleanupError.message : SsyncClientError.safeMessage(error)
            }
            _ = await scheduleRollback(journal).result // Task records unresolved ownership and reports errors.
        }
    }
    // Picker hint only. Export authorization uses descriptor identities, not this path string.
    public func isProtectedPath(_ url: URL) async -> Bool {
        let roots = protectedPaths + (cleanupOwner.workspace?.protected.map(\.url) ?? [])
        return (try? await BlockingIO.shared.run {
            let path = url.resolvingSymlinksInPath().standardizedFileURL.path.lowercased()
            return roots.contains {
                let root = $0.resolvingSymlinksInPath().standardizedFileURL.path.lowercased()
                return path == root || path.hasPrefix(root + "/")
            }
        }) ?? true
    }

    private func reportCleanupFailure(_ id: UUID?) {
        lastError = ExportCleanupError.message
        if let id, let i = row(id), items[i].status != .finished { items[i].status = .failed; items[i].errorMessage = lastError }
    }
    @discardableResult private func scheduleRollback(_ journal: ExportDirectoryJournal, rowID: UUID? = nil) -> Task<Void, Error> {
        if let task = rollbackTasks[journal.id] { return task }
        cleanupOwner.pendingRollbacks[journal.id] = journal
        let task = Task {
            defer { rollbackTasks[journal.id] = nil }
            do {
                try await BlockingIO.cleanup.run(evenIfCancelled: true) { try journal.rollback() }
                cleanupOwner.pendingRollbacks[journal.id] = nil
                finishStoppedRows(journal, failed: false)
            } catch {
                finishStoppedRows(journal, failed: true)
                reportCleanupFailure(rowID); throw ExportCleanupError()
            }
        }
        rollbackTasks[journal.id] = task; return task
    }
    private func finishStoppedRows(_ journal: ExportDirectoryJournal, failed: Bool) {
        for i in items.indices where work[items[i].id]?.exportOperation === journal && items[i].status == .cancelling {
            let id = items[i].id
            if failed { reportCleanupFailure(id) }
            if tokens[id] == nil {
                if !failed { items[i].status = .cancelled }; work[id] = nil
            }
        }
    }
    private func retryPublication(_ id: UUID, journal: ExportDirectoryJournal) -> Task<Void, Error> {
        if let task = cleanups[id] { return task }
        let task = Task {
            defer { cleanups[id] = nil }
            do { try await BlockingIO.cleanup.run(evenIfCancelled: true) { try journal.removePartial(id) }; cleanupOwner.publicationCleanups[id] = nil }
            catch { reportCleanupFailure(nil); throw ExportCleanupError() }
        }
        cleanups[id] = task; return task
    }
    public func acknowledgeAmbiguousExportPublications() async {
        do {
            let owner = try await cleanupOwner.resolveWorkspace().staging
            try await BlockingIO.cleanup.run { try owner.acknowledgeAmbiguousPublishes() }
            hasAmbiguousExportPublication = false
            try await retryExportCleanup()
            lastError = nil
        } catch {
            hasAmbiguousExportPublication = cleanupOwner.workspace?.staging.hasAmbiguousPublishes ?? hasAmbiguousExportPublication
            lastError = error is ExportCleanupError ? ExportCleanupError.message : SsyncClientError.safeMessage(error)
        }
    }
    public func retryExportCleanup() async throws {
        var failed = false
        for (id, journal) in cleanupOwner.publicationCleanups {
            if case .failure = await retryPublication(id, journal: journal).result { failed = true }
        }
        let tasks = cleanupOwner.pendingRollbacks.values.map { scheduleRollback($0) }
        for task in tasks { if case .failure = await task.result { failed = true } }
        do {
            let owner = try await cleanupOwner.resolveWorkspace().staging
            defer { hasAmbiguousExportPublication = owner.hasAmbiguousPublishes }
            try await BlockingIO.cleanup.run { try owner.retryCleanup() }
        } catch SsyncClientError.ambiguousExportPublication {
            hasAmbiguousExportPublication = true
            throw SsyncClientError.ambiguousExportPublication
        } catch { failed = true }
        guard !failed, cleanupOwner.publicationCleanups.isEmpty, cleanupOwner.pendingRollbacks.isEmpty else { throw ExportCleanupError() }
        if lastError == ExportCleanupError.message || lastError == SsyncClientError.ambiguousExportPublication.message { lastError = nil }
    }
    private func export(_ entry: ExportDiscovery.Entry, to target: ExportDirectory, journal: ExportDirectoryJournal, id: UUID, permit: TransferPermit, start: Date) async throws {
        try permit.check()
        let node = entry.node, snapshot: VaultSnapshot
        do {
            let source = try await client.nodeSource(id: node.id)
            guard source.id == node.id, source.kind == node.kind, source.parentID == node.parentID,
                  source.name == node.name, source.seq == entry.sequence else { throw SsyncClientError.conflict }
            if node.kind == .dir {
                guard try await client.childCount(parentId: node.id) == 0 else { throw SsyncClientError.conflict }
                return try await BlockingIO.shared.run { try journal.exportEmptyFolder(entry.path, root: target, permit: permit) }
            }
            snapshot = try await client.openSnapshot(id: node.id)
            guard snapshot.sequence == entry.sequence else { throw SsyncClientError.conflict }
        } catch SsyncClientError.notFound { throw SsyncClientError.conflict }
        let reader = snapshot.reader
        let size = try await BlockingIO.shared.run { try permit.check(); return try reader.size() }
        do {
            let pin = try await BlockingIO.shared.run { try journal.begin(id, in: target, permit: permit) }
            var done: UInt64 = 0
            while true {
                try permit.check()
                // Native pacing applies only on a remote cache miss. Read through verified EOF.
                let chunk = try await BlockingIO.shared.run {
                    try permit.check(); return try reader.readNext(len: FileHandleByteSource.chunkSize)
                }
                try permit.check()
                if chunk.isEmpty { break }
                guard UInt64(chunk.count) <= size - done else { throw SsyncClientError.contentHashMismatch }
                try await BlockingIO.shared.run {
                    try target.verify(); try pin.parent.verify()
                    guard try pin.parent.entry(pin.name) == pin.identity else { throw SsyncClientError.io }
                    try permit.check(); try pin.handle.write(contentsOf: chunk)
                }
                done += UInt64(chunk.count)
                progress(id, token: permit.token, start: start, done: done, total: size)
            }
            guard done == size else { throw SsyncClientError.contentHashMismatch }
            let receipt = try await BlockingIO.shared.run { try journal.publish(id, pin: pin, as: node.name, path: entry.path, root: target, permit: permit) }
            guard receipt.published else { throw SsyncClientError.io }
            if receipt.cleanupPending { cleanupOwner.publicationCleanups[id] = journal; lastError = ExportCleanupError.message }
            if receipt.locationUncertain { lastError = "File was exported, but the destination folder changed immediately afterward. Verify the exported file in Files." }
        } catch {
            if let task = cleanups[id] { _ = await task.result }
            do { try await BlockingIO.cleanup.run(evenIfCancelled: true) { try journal.removePartial(id) } }
            catch { throw ExportCleanupError() }
            throw error
        }
    }

    public func pause(_ id: UUID) {
        guard let i = row(id), [.active, .queued].contains(items[i].status) else { return }
        pauseReasons[id] = nil
        items[i].status = tokens[id] == nil ? .paused : .pausing
        if durableJobs[id] != nil || durableEnqueues[id] != nil { items[i].errorMessage = nil; items[i].speedBps = 0 }
        stopAttempt(id)
    }
    private func restart(_ id: UUID, from status: TransferStatus) async {
        guard let i = row(id), tokens[id] == nil, work[id] != nil, items[i].status == status else { return }
        let gen = generation
        if let job = durableJobs[id], status == .failed {
            let lease = SessionLease.performing ?? vault?.gate.lease
            do {
                _ = try await SessionLease.$performing.withValue(lease) {
                    try await serializedDurableQueueTask {
                        try lease?.check()
                        guard self.generation == gen, self.durableJobs[id] == job,
                              let i = self.row(id), self.items[i].status == status else { throw SsyncClientError.cancelled }
                        try await self.client.transferResume(job: job)
                    }.value
                }
            }
            catch SsyncClientError.invalidArgument { /* already queued */ }
            catch {
                if generation == gen, lease?.isValid != false { lastError = SsyncClientError.safeMessage(error) }
                return
            }
        }
        guard generation == gen, let current = row(id), tokens[id] == nil, work[id] != nil, items[current].status == status else { return }
        pauseReasons[id] = nil
        items[current].status = .queued; items[current].speedBps = 0; items[current].errorMessage = nil
        if durableJobs[id] != nil { durableDriver?.token.cancel() }
        await scheduleWorker()?.value
    }
    public func resume(_ id: UUID) async { await restart(id, from: .paused) }
    /// Re-admits rows that Core's policy suspended (paused / network / schedule). Called after
    /// the policy or connectivity changed natively; a still-blocked row just pauses again.
    /// Busy-paused rows are intentionally excluded and require an explicit Resume.
    public func resumePolicyBlocked() {
        let lease = vault?.gate.lease
        admissionEpoch &+= 1 // Seen by attempts that are active right now and not yet paused.
        for i in items.indices where items[i].status == .paused && pauseReasons[items[i].id] == .policyBlocked && work[items[i].id] != nil {
            let id = items[i].id
            Task { @MainActor in
                await SessionLease.$performing.withValue(lease) {
                    await restart(id, from: .paused)
                }
            }
        }
    }
    public func retryItem(_ id: UUID) async {
        guard let i = row(id), canRetry(items[i]) else { return }; await restart(id, from: .failed)
    }
    public func cancelItem(_ id: UUID) {
        if let i = row(id) { cancelRow(at: i) }
    }
    private func cancelRow(at i: Int) {
        guard !items[i].status.isTerminal, items[i].status != .cancelling else { return }; let id = items[i].id
        pauseReasons[id] = nil
        let lease = vault?.gate.lease
        guard vault == nil || lease?.isValid == true else { return }
        if durableEnqueues[id] != nil {
            durableCancels.insert(id); items[i].status = .cancelling
            return
        }
        if let job = durableJobs[id] {
            durableCancels.insert(id)
            if tokens[id] == nil {
                cancelCommittedDurable(job, rowID: id, lease: lease)
                return
            }
        }
        if let journal = work[id]?.exportOperation {
            journal.needsFinalRollback = true
            let otherRowsRemain = items.contains {
                $0.id != id && work[$0.id]?.exportOperation === journal && [.active, .queued, .paused, .pausing].contains($0.status)
            }
            if !otherRowsRemain { abort(journal, rowID: id); return }
        }
        items[i].status = tokens[id] == nil ? .cancelled : .cancelling
        stopAttempt(id)
        if items[i].status == .cancelled { work[id] = nil }
    }
    private func stopAttempt(_ id: UUID) {
        tokens[id]?.cancel()
        if tokens[id] != nil, let journal = work[id]?.exportOperation, cleanups[id] == nil {
            cleanups[id] = Task {
                defer { cleanups[id] = nil }
                do { try await BlockingIO.cleanup.run(evenIfCancelled: true) { try journal.removePartial(id) } }
                catch { reportCleanupFailure(id); abort(journal); throw ExportCleanupError() }
            }
        }
    }
    @discardableResult private func abort(_ journal: ExportDirectoryJournal, rowID: UUID? = nil) -> Task<Void, Error> {
        journal.token.cancel()
        for i in items.indices where work[items[i].id]?.exportOperation === journal && !items[i].status.isTerminal {
            items[i].status = .cancelling; tokens[items[i].id]?.cancel()
        }
        return scheduleRollback(journal, rowID: rowID)
    }
    public func cancelAll() {
        for (id, journal) in cleanupOwner.publicationCleanups { _ = retryPublication(id, journal: journal) }
        var journals = discoveries.merging(cleanupOwner.pendingRollbacks) { current, _ in current }
        for descriptor in work.values {
            if let journal = descriptor.exportOperation { journals[journal.id] = journal }
        }
        for journal in journals.values { abort(journal) }
        for i in items.indices where work[items[i].id]?.exportOperation == nil { cancelRow(at: i) }
        clearBatch()
    }
    public func clearFinished() {
        items.removeAll { item in
            guard item.status.isTerminal, item.status != .unconfirmed else { return false }
            work[item.id] = nil; policyReadmits[item.id] = nil; pauseReasons[item.id] = nil
            if let job = durableJobs.removeValue(forKey: item.id) {
                restoredJobIDs.remove(job); durableSources.remove(job: job); forgetDurable(job)
            }
            return true
        }
    }
    private func removeDurableReceipt(job: UInt64, lease: SessionLease?) async throws {
        if let override = removeDurableReceiptOverride {
            try await override(job, lease)
            return
        }
        guard let real = client as? RealVaultClient else { return }
        try await BlockingIO.cleanup.run { try real.removeDurableReceipt(job: job, lease: lease) }
    }
    /// Forgetting a finished job drops its encrypted journal; published nodes and remote blobs stay.
    private func forgetDurable(_ job: UInt64) {
        let lease = vault?.gate.lease, gen = generation
        guard vault == nil || lease?.isValid == true else { return }
        // Removal shares Core's try-lock admin lane with cancellation and restore.
        _ = serializedDurableQueueTask { @MainActor [client, lease] in
            guard self.generation == gen else { return }
            try lease?.check()
            let removed: Void? = try? await SessionLease.$performing.withValue(lease) {
                try await client.transferRemove(job: job)
            }
            guard removed != nil else { return }
            // Core dropped the row: its identity receipt can never be consulted again.
            try? await self.removeDurableReceipt(job: job, lease: lease)
        }
    }
    private nonisolated static func isStrictDecodeImage(name: String, mime: String) -> Bool {
        let lowerMime = mime.lowercased()
        if ["image/jpeg", "image/png", "image/webp"].contains(lowerMime) { return true }
        let ext = (name as NSString).pathExtension.lowercased()
        return ["jpg", "jpeg", "png", "webp"].contains(ext)
    }

    private nonisolated static func populateAppleMediaUploadPreview(
        _ request: inout UploadRequest,
        pin: PinnedUploadSource,
        source: FileHandleByteSource,
        check: @escaping @Sendable () throws -> Void
    ) async {
        let size = pin.size
        guard size > 0 else { return }
        let isHEIF = InMemoryVideoPoster.isAppleHEIFImage(name: pin.displayName, mime: pin.mime)
        let isStrict = isStrictDecodeImage(name: pin.displayName, mime: pin.mime)
        if isHEIF || isStrict {
            // Respect ViewerBudget.encodedCap before reading any image into a single Data buffer.
            // Oversized files stay `.auto` (nil) without allocating unbounded RAM.
            guard size <= UInt64(ViewerBudget.encodedCap) else { return }
            guard let bytes = try? await BlockingIO.transfer.run({
                try check()
                return try source.read(offset: 0, len: UInt32(size))
            }) else { return }
            let thumb = try? await BlockingIO.images.run({ () -> Data? in
                try check()
                if let strict = RamJPEGThumbnailer.makeThumbnail(from: bytes, check: check) {
                    return strict
                }
                if isHEIF {
                    return RamJPEGThumbnailer.makeGalleryFormatThumbnail(from: bytes, maxPixelSize: 320, check: check)
                }
                return nil
            })
            request.thumbnailPolicy = thumb.map(UploadThumbnailPolicy.provided) ?? .none
        } else if InMemoryVideoPoster.isAppleVideo(name: pin.displayName, mime: pin.mime) {
            guard let poster = await InMemoryVideoPoster.extractUploadPoster(
                from: source,
                displayName: pin.displayName,
                mime: pin.mime,
                size: size,
                check: check
            ) else { return }
            if request.width == 0 && poster.width > 0 { request.width = poster.width }
            if request.height == 0 && poster.height > 0 { request.height = poster.height }
            if request.durationMs == 0 && poster.durationMs > 0 { request.durationMs = poster.durationMs }
            request.thumbnailPolicy = .provided(poster.jpeg)
        }
    }

    public func clearOnLock() {
        generation &+= 1
        // Lock stops attempts, not durable jobs. Explicit Cancel remains a separate action.
        durableDriver?.token.cancel(); durableDriver = nil
        durableQueueTail = nil; durableQueueRevision &+= 1
        for token in tokens.values { token.cancel() }
        // Remove every durable cancellation route before export/one-shot cleanup.
        // A late enqueue reply is fenced by the generation captured in enqueueDurable.
        for task in durableEnqueues.values { task.cancel() }
        durableEnqueues.removeAll(); durableAdoptions.removeAll(); durableCancels.removeAll(); durableJobs.removeAll()
        retiredReceiptJobs.removeAll()
        policyReadmits.removeAll(); pauseReasons.removeAll()
        cancelAll()
        discoveries.removeAll(); tokens.removeAll(); work.removeAll(); items.removeAll(); observations.removeAll(); isProcessing = false
        restoredJobIDs.removeAll(); durableSources.removeAll()
        if lastError != ExportCleanupError.message || (cleanupOwner.publicationCleanups.isEmpty && cleanupOwner.pendingRollbacks.isEmpty) { lastError = nil }
    }
}

private final class ScopedUploadSources: VaultTransferSources, @unchecked Sendable {
    private let registry: DurableUploadSources, eligible: Set<UInt64>, permit: TransferPermit
    private let lock = NSLock()
    private var opened: UInt64?
    private var attempted: Set<UInt64> = []
    private let onOpen: @Sendable (UInt64) -> Void
    var lastOpened: UInt64? { lock.withLock { opened } }
    func hasOpened(_ job: UInt64) -> Bool { lock.withLock { attempted.contains(job) } }

    init(registry: DurableUploadSources, eligible: Set<UInt64>, permit: TransferPermit, onOpen: @escaping @Sendable (UInt64) -> Void) {
        self.registry = registry; self.eligible = eligible; self.permit = permit; self.onOpen = onOpen
    }

    func open(job: UInt64) throws -> any VaultByteSource {
        guard !permit.isCancelled else { throw SsyncClientError.cancelled }
        try permit.check()
        guard eligible.contains(job) else { throw SsyncClientError.missingFile }
        let source = try registry.open(job: job)
        lock.withLock { opened = job; attempted.insert(job) }
        onOpen(job)
        return source
    }
}

final class ProgressRelay: VaultTransferProgress, Sendable {
    private let handler: @Sendable (UInt64, UInt64) -> Void
    init(_ handler: @escaping @Sendable (UInt64, UInt64) -> Void) { self.handler = handler }
    func onProgress(bytesDone: UInt64, totalBytes: UInt64) { handler(bytesDone, totalBytes) }
}
public final class DataByteSource: VaultByteSource, Sendable {
    private let data: Data
    public init(data: Data) { self.data = data }
    public func len() throws -> UInt64 { UInt64(data.count) }
    public func read(offset: UInt64, len: UInt32) throws -> Data {
        guard offset < UInt64(data.count) else { return Data() }
        return data.dropFirst(Int(offset)).prefix(Int(len))
    }
}
