import Foundation
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

private final class ExportReaderClient: FakeVaultClient, @unchecked Sendable {
    let reader: CheckedTestReader
    init(_ reader: CheckedTestReader) { self.reader = reader; super.init(seedSamples: false) }
    override func openSnapshot(id: String) async throws -> VaultSnapshot {
        VaultSnapshot(reader: reader, sequence: try await nodeSource(id: id).seq)
    }
}
private final class PendingUpload: FakeVaultClient, @unchecked Sendable {
    let gate = TestGate()
    private let mutex = NSLock()
    private var token: (any VaultCancelToken)?
    var activeCancelled: Bool { mutex.withLock { token?.isCancelled() == true } }
    override func uploadStream(request: UploadRequest, source: any VaultByteSource, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UploadOutcome {
        mutex.withLock { token = cancel }
        progress?.onProgress(bytesDone: 1, totalBytes: request.size)
        await gate.enter()
        return try await super.uploadStream(request: request, source: source, progress: progress, cancel: cancel)
    }
}
/// Delay the *reply*, not cancellation polling. A successful append already exists
/// on the server before the UI can ask to pause/cancel it.
private final class DelayedReply: FakeVaultClient, @unchecked Sendable {
    let gate = TestGate(), returned = TestSignal(), attempts = TestValue(0)
    let fail: Bool
    init(fail: Bool = false) { self.fail = fail; super.init() }
    override func uploadStream(request: UploadRequest, source: any VaultByteSource, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UploadOutcome {
        attempts.update { $0 += 1 }; defer { returned.signal() }
        if fail { await gate.enter(); throw SsyncClientError.network }
        let result = try await super.uploadStream(request: request, source: source, progress: progress, cancel: cancel)
        await gate.enter(); return result
    }
}
private final class LostAppendReply: FakeVaultClient, @unchecked Sendable {
    let failure: SsyncClientError, attempts = TestValue(0)
    init(_ failure: SsyncClientError) { self.failure = failure; super.init() }
    override func uploadStream(request: UploadRequest, source: any VaultByteSource, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UploadOutcome {
        attempts.update { $0 += 1 }
        _ = try await super.uploadStream(request: request, source: source, progress: progress, cancel: cancel)
        throw failure
    }
}
private final class ThumbnailUploads: FakeVaultClient, @unchecked Sendable {
    let thumbnails = TestValue<[Data?]>([])
    override func uploadStream(request: UploadRequest, source: any VaultByteSource, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UploadOutcome {
        thumbnails.update { $0.append(request.thumb) }; return try await super.uploadStream(request: request, source: source, progress: progress, cancel: cancel)
    }
}
private final class PagedListing: FakeVaultClient, @unchecked Sendable {
    let gate = TestGate(), returned = TestSignal(), reads = TestValue(0)
    let fail: Bool
    init(fail: Bool) { self.fail = fail; super.init() }
    override func childCount(parentId: String) async throws -> UInt64 { 101 }
    override func listChildren(parentId: String, sort: SortKey, descending: Bool, offset: UInt32, limit: UInt32) async throws -> [VaultNode] {
        if offset != 0 { defer { returned.signal() }; await gate.enter(); if fail { throw SsyncClientError.network }; return [] }
        return (0..<100).map { VaultNode(id: "f\($0)", parentID: parentId, name: "f\($0)", displayName: "f\($0)", kind: .file) }
    }
    override func openSnapshot(id: String) async throws -> VaultSnapshot {
        reads.update { $0 += 1 }; return try await super.openSnapshot(id: id)
    }
}
/// A deletion before the next offset removes the already-visited head and shifts the tail.
private final class ShiftingListing: FakeVaultClient, @unchecked Sendable {
    let attempts = TestValue(0), repeatDrift: Bool
    init(repeatDrift: Bool) { self.repeatDrift = repeatDrift; super.init() }
    override func nodeSource(id: String) async throws -> NodeSourceInfo {
        NodeSourceInfo(id: id, parentID: "dir", name: "n" + id.dropFirst(), kind: .file, mtimeMs: 0, seq: 1)
    }
    override func childCount(parentId: String) async throws -> UInt64 { repeatDrift || attempts.value == 0 ? 101 : 100 }
    override func listChildren(parentId: String, sort: SortKey, descending: Bool, offset: UInt32, limit: UInt32) async throws -> [VaultNode] {
        if offset != 0 { attempts.update { $0 += 1 }; return [] }
        let start = attempts.value > 0 ? 1 : 0
        return (start..<start + Int(limit)).map { VaultNode(id: "f\($0)", parentID: parentId, name: "n\($0)", displayName: "n", kind: .file) }
    }
}
private final class DriftingConflict: FakeVaultClient, @unchecked Sendable {
    let continuous: Bool, checks = TestValue(0), authorized = TestValue<VerifiedOverwriteTarget?>(nil)
    init(continuous: Bool) { self.continuous = continuous; super.init() }
    override func checkUploadConflicts(parentId: String, candidates: [UploadCandidate]) async throws -> [UploadConflict] {
        let entries = try await super.checkUploadConflicts(parentId: parentId, candidates: candidates)
        checks.update { $0 += 1 }; let n = checks.value
        if n == 1 || continuous {
            let data = Data(repeating: 42, count: n)
            _ = try await super.uploadStream(request: UploadRequest(parentID: parentId, name: "notes.txt", size: UInt64(n), mtimeMs: Int64(n), conflictPolicy: .overwrite), source: DataByteSource(data: data), progress: nil, cancel: VaultCancellationToken())
        }
        return entries
    }
    override func uploadStream(request: UploadRequest, source: any VaultByteSource, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UploadOutcome {
        authorized.update { $0 = request.expectedOverwriteTarget }
        return try await super.uploadStream(request: request, source: source, progress: progress, cancel: cancel)
    }
}
private final class SiblingWalk: FakeVaultClient, @unchecked Sendable {
    let gate = TestGate(), held = TestValue("")
    override func childCount(parentId: String) async throws -> UInt64 {
        if parentId == held.value { await gate.enter() }
        return try await super.childCount(parentId: parentId)
    }
}
private final class PendingPreflight: FakeVaultClient, @unchecked Sendable {
    let gate = TestGate()
    override func checkUploadConflicts(parentId: String, candidates: [UploadCandidate]) async throws -> [UploadConflict] {
        let result = try await super.checkUploadConflicts(parentId: parentId, candidates: candidates); await gate.enter(); return result
    }
}

@Suite @MainActor struct TransferManagerTests {
    @Test func acknowledgeInterruptedExportRetiresPublicationRecord() async throws {
        let tmp = try TempDirectory()
        let key = try StageCrashLayout.publishingEmpty.prepare(in: tmp)
        let paths = try tmp.paths(), client = try await unlockedFake()
        let manager = TransferManager(client: client, storagePaths: paths)
        #expect(paths.hasAmbiguousExportPublishes)
        let destination = try TempDirectory(), node = try await client.getNode(id: "sample-notes")
        await manager.exportNodes([node], to: destination.url)
        #expect(manager.lastError == SsyncClientError.ambiguousExportPublication.message)
        await #expect(throws: SsyncClientError.ambiguousExportPublication) { try await manager.retryExportCleanup() }
        #expect(manager.hasAmbiguousExportPublication)

        await manager.acknowledgeAmbiguousExportPublications()
        #expect(!manager.hasAmbiguousExportPublication && !paths.hasAmbiguousExportPublishes)
        #expect(manager.lastError == nil)
        let manifest = try Data(contentsOf: paths.metadataAnchor.url.appendingPathComponent("export"))
        #expect(try JSONSerialization.jsonObject(with: manifest) as? [String: String] == [:])
        #expect(!FileManager.default.fileExists(atPath: paths.exportStagingDir.appendingPathComponent(key).path))
        #expect(try Data(contentsOf: tmp.url.appendingPathComponent("published")) == Data([42]))
        try await manager.retryExportCleanup()
    }

    @Test func ambiguityReadAndLockDoNotJoinDirectoryPublisher() async throws {
        let paths = try paths, entered = TestSignal(), release = DispatchSemaphore(value: 0)
        let vault = VaultViewModel(client: FakeVaultClient(), preferences: TestSettings().prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let manager = TransferManager(vault: vault, storagePaths: paths)
        let publisher = Task.detached {
            do {
                try paths.exportStaging.withEmptyDirectory { _ in
                    entered.signal(); #expect(release.wait(timeout: .now() + 5) == .success)
                    throw CancellationError()
                }
            } catch is CancellationError { }
        }
        await entered.wait()
        // Neither operation may wait for the semaphore's timeout on the filesystem lane.
        #expect(!paths.hasAmbiguousExportPublishes); vault.lock(); #expect(vault.gate.lease == nil)
        release.signal(); try await publisher.value
        #expect(await vault.awaitPendingCleanup()); await vault.waitForClose()
        withExtendedLifetime(manager) {}
    }

    @Test func cleanReceiptSurvivesManagerDeallocation() async throws {
        let vault = VaultViewModel(client: FakeVaultClient(), preferences: TestSettings().prefs)
        final class WeakOwner { weak var value: ExportCleanupOwner?; init(_ value: ExportCleanupOwner) { self.value = value } }
        var owners: [WeakOwner] = []
        for _ in 0..<5 {
            let manager = TransferManager(vault: vault, storagePaths: try paths)
            owners.append(WeakOwner(manager.cleanupOwner))
        }
        #expect(owners.allSatisfy { $0.value != nil }); vault.lock()
        #expect(await vault.awaitPendingCleanup()); #expect(vault.cleanupStatus == .confirmed); await vault.waitForClose()
        #expect(owners.allSatisfy { $0.value == nil })
    }

    @Test(arguments: [false, true]) func retainedOwnerDrainsObstructedJournalAfterDeinit(published: Bool) async throws {
        let destination = try TempDirectory(), paths = try paths, fm = FileManager.default
        let entered = TestSignal(), release = DispatchSemaphore(value: 0), releases = TestValue(0)
        let fake = ExportReaderClient(CheckedTestReader(data: Data([7])) {
            entered.signal(); #expect(release.wait(timeout: .now() + 30) == .success)
        })
        let vault = VaultViewModel(client: fake, preferences: TestSettings().prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let file = VaultNode(id: "f", parentID: root, name: "f", displayName: "f", kind: .file); fake.insertNode(file)
        let blocker: URL
        weak var released: TransferManager?, retained: ExportCleanupOwner?
        do {
            let manager = TransferManager(vault: vault, storagePaths: paths); released = manager; retained = manager.cleanupOwner
            let job = Task { await manager.exportNodes([file], to: destination.url) { releases.update { $0 += 1 } } }
            await entered.wait(); defer { release.signal() }
            blocker = try privatePartial().deletingLastPathComponent().appendingPathComponent("blocker")
            try Data([42]).write(to: blocker)
            if !published { manager.cancelAll() }; release.signal(); await job.value
            #expect(manager.rows.first?.status == (published ? .finished : .failed))
            #expect(await !manager.awaitCleanupReceipt())
        }
        #expect(released == nil); #expect(releases.value == 0)
        vault.lock(); #expect(await !vault.awaitPendingCleanup()); #expect(vault.cleanupStatus == .failed)
        #expect(retained != nil); #expect(releases.value == 0); #expect(try Data(contentsOf: blocker) == Data([42]))
        try fm.removeItem(at: blocker); await vault.waitForClose(); vault.lock()
        #expect(await vault.awaitPendingCleanup()); #expect(vault.cleanupStatus == .confirmed)
        try await eventually { releases.value == 1 }; await vault.waitForClose(); #expect(retained == nil)
        if published { #expect(try Data(contentsOf: destination.url.appendingPathComponent("f")) == Data([7])) }
    }

    typealias Spec = TransferManager.UploadUploadSpec
    private let root = VaultNode.rootID
    private let sandbox = try! TempDirectory()
    private var paths: VaultStoragePaths { get throws { try sandbox.paths() } }
    private func privatePartial() throws -> URL {
        let dir = try paths.exportStagingDir
        let children = try FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil)
        let child = try #require(children.count == 1 ? children.first : nil)
        #expect(try FileManager.default.attributesOfItem(atPath: child.path)[.posixPermissions] as? Int == 0o700)
        return child.appendingPathComponent("payload.ssync-part")
    }

    @Test func mixedConflictBatchAndCancelAll() async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fake = try await unlockedFake()
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths)
        let file = tmp.url.appendingPathComponent("local.txt"), bytes = Data("new bytes".utf8); try bytes.write(to: file)
        let specs = ["Documents", "notes.txt", "fresh.txt"].map { Spec(sourceURL: file, name: $0, size: UInt64(bytes.count)) }
        try await manager.beginUpload(parentID: root, specs: specs)
        #expect(manager.pendingConflicts.map(\.conflictKind) == [.kindMismatch, .sameName]); #expect(manager.items.isEmpty)
        manager.applyConflictPolicy(.overwrite, to: 0); #expect(manager.conflictPolicies[0] == .skip)
        manager.applyConflictPolicy(.cancelAll, to: 1); manager.confirmConflictChoices()
        #expect(!manager.isAwaitingConflictDecision); #expect(manager.pendingConflicts.isEmpty); #expect(manager.items.isEmpty)
        try await manager.beginUpload(parentID: root, specs: specs)
        manager.applyConflictPolicy(.keepBoth, toAll: true); #expect(manager.conflictPolicies == [0: .skip, 1: .keepBoth]); manager.confirmConflictChoices()
        await manager.drainWorker(); #expect(manager.items.count == 2 && manager.items.allSatisfy { $0.status == .finished })
        for name in ["notes (2).txt", "fresh.txt"] {
            let uploaded = try #require(fake.allNodes.first { $0.name == name }); #expect(fake.content(for: uploaded.id) == bytes)
        }
        #expect(fake.content(for: "sample-notes") == Data("hello world\n".utf8)); #expect(fake.content(for: "sample-docs") == nil)
        #expect(manager.conflictPolicies.isEmpty); manager.clearFinished(); #expect(manager.items.isEmpty)
    }
    @Test func chunkedUploadPauseRequiresReconciliation() async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fake = PendingUpload(); _ = try await unlockedFake(fake)
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths)
        let file = tmp.url.appendingPathComponent("large"), bytes = Data((0..<1024).map { UInt8($0 % 251) })
        var large = Data(); for _ in 0..<600 { large.append(bytes) }; try large.write(to: file)
        let source = try FileHandleByteSource(url: file)
        #expect(try source.len() == UInt64(large.count)); #expect(try source.read(offset: 210_001, len: 13) == large.subdata(in: 210_001..<210_014))
        try await manager.beginUpload(parentID: root, specs: [Spec(sourceURL: file, name: "large.bin", size: UInt64(large.count))])
        await fake.gate.waitForEntry(); try await eventually { manager.items.first?.bytesDone == 1 }
        let id = try #require(manager.items.first?.id); #expect(manager.items(matching: .active).count == 1)
        manager.pause(id); #expect(fake.activeCancelled); #expect(manager.items.first?.status == .pausing)
        await fake.gate.release(); await manager.drainWorker(); #expect(manager.items.first?.status == .unconfirmed)
        await manager.resume(id); #expect(manager.items.first?.status == .unconfirmed)
        #expect(!fake.allNodes.contains { $0.name == "large.bin" })
        await manager.reconcileUnconfirmed(id: id); #expect(manager.rows.first?.observation == .absentAtDestination)
        await manager.retryItem(id); #expect(manager.rows.first?.status == .unconfirmed); #expect(manager.rows.first?.canRetry == false)
        manager.clearFinished(); #expect(manager.rows.first?.id == id)
        await manager.startFreshUploadFromUnconfirmed(id: id); await manager.drainWorker(); #expect(manager.rows.last?.status == .finished)
        manager.discardUnconfirmed(id: id); #expect(manager.rows.count == 1)
        let node = try #require(fake.allNodes.first { $0.name == "large.bin" }); #expect(fake.content(for: node.id) == large)
    }
    @Test func missingSourceRequiresExplicitReselection() async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fake = try await unlockedFake(), manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths)
        let missing = tmp.url.appendingPathComponent("later"), bytes = Data("restored".utf8)
        let spec = Spec(sourceURL: missing, name: "retry.txt", mime: "text/plain", size: UInt64(bytes.count))
        try await manager.beginUpload(parentID: "sample-docs", specs: [spec]); await manager.drainWorker(); #expect(manager.items.first?.status == .failed)
        #expect(!fake.allNodes.contains { $0.name == spec.name }); let id = try #require(manager.items.first?.id)
        try bytes.write(to: missing); try await manager.beginUpload(parentID: root, specs: [spec]); await manager.drainWorker(); #expect(manager.items.last?.status == .finished)
        await manager.retryItem(id); #expect(manager.items.first?.status == .failed)
        #expect(try await fake.lookupExactChildren(parentId: "sample-docs", name: spec.name).isEmpty)
    }
    @Test(arguments: [true, false]) func activeTokenCancelledByLockOrCancelAll(_ lock: Bool) async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fake = PendingUpload(); _ = try await unlockedFake(fake)
        let vault = VaultViewModel(client: fake, preferences: settings.prefs), manager = TransferManager(vault: vault, storagePaths: try paths)
        #expect(await vault.unlockWithPassword("test-password"))
        let file = tmp.url.appendingPathComponent("secret"), bytes = Data("never commit".utf8); try bytes.write(to: file)
        try await manager.beginUpload(parentID: root, specs: [Spec(sourceURL: file, name: "secret", size: UInt64(bytes.count))]); await fake.gate.waitForEntry()
        if lock { vault.lock(); #expect(manager.items.isEmpty); #expect(!manager.isProcessing); #expect(manager.lastError == nil) }
        else { manager.cancelAll(); #expect(manager.items.first?.status == .cancelling) }
        #expect(fake.activeCancelled); await fake.gate.release()
        await manager.drainWorker(); #expect(!fake.allNodes.contains { $0.name == "secret" })
    }
    @Test(arguments: [false, true], [false, true])
    func committedReplyWinsOverStop(pause: Bool, overwrite: Bool) async throws {
        let tmp = try TempDirectory(), fake = DelayedReply(), settings = TestSettings(); _ = try await unlockedFake(fake)
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths), file = tmp.url.appendingPathComponent("source")
        try Data([1]).write(to: file)
        try await manager.beginUpload(parentID: root, specs: [Spec(sourceURL: file, name: "notes.txt", size: 1)])
        manager.applyConflictPolicy(overwrite ? .overwrite : .keepBoth, toAll: true); manager.confirmConflictChoices()
        await fake.gate.waitForEntry(); let id = try #require(manager.items.first?.id)
        if pause { manager.pause(id) } else { manager.cancelItem(id) }
        #expect(manager.items.first?.status == (pause ? .pausing : .cancelling))
        await manager.resume(id); manager.clearFinished(); #expect(manager.items.count == 1)
        await fake.gate.release(); await fake.returned.wait(); await manager.drainWorker()
        #expect(manager.items.first?.status == .finished); await manager.resume(id); await manager.retryItem(id)
        #expect(fake.attempts.value == 1)
        let node = try #require(fake.allNodes.first { $0.name == (overwrite ? "notes.txt" : "notes (2).txt") })
        #expect(fake.content(for: node.id) == Data([1])); #expect(!fake.allNodes.contains { $0.name == "notes (3).txt" })
    }
    @Test func stopWithUnknownAppendOutcomeDoesNotReplay() async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fake = DelayedReply(fail: true); _ = try await unlockedFake(fake)
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths), file = tmp.url.appendingPathComponent("local")
        try Data([1]).write(to: file); try await manager.beginUpload(parentID: root, specs: [Spec(sourceURL: file, name: "new", size: 1)])
        await fake.gate.waitForEntry(); let id = try #require(manager.items.first?.id); manager.pause(id)
        await fake.gate.release(); await fake.returned.wait(); await manager.drainWorker()
        #expect(manager.items.first?.status == .unconfirmed); await manager.retryItem(id); await manager.resume(id); #expect(fake.attempts.value == 1)
    }
    @Test(arguments: [SsyncClientError.io, .corrupt, .notFound, .cancelled])
    func lostAppendReplyReconcilesWithoutReplay(_ failure: SsyncClientError) async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), client = LostAppendReply(failure)
        _ = try await unlockedFake(client)
        let manager = TransferManager(client: client, preferences: settings.prefs, storagePaths: try paths), file = tmp.url.appendingPathComponent("source")
        try Data([17]).write(to: file)
        var changes = 0; manager.onIndexMayHaveChanged = { changes += 1 }
        try await manager.beginUpload(parentID: root, specs: [Spec(sourceURL: file, name: "new", size: 1)])
        await manager.drainWorker(); let row = try #require(manager.items.first)
        #expect(row.status == .unconfirmed); #expect(changes == 1)
        await manager.retryItem(row.id); await manager.resume(row.id)
        await manager.reconcileUnconfirmed(id: row.id)
        #expect(manager.rows.first?.status == .unconfirmed); #expect(manager.rows.first?.observation == .matchingContentPresent)
        let node = try #require(client.allNodes.first { $0.name == "new" }); _ = try await client.renameNode(id: node.id, newName: "moved")
        await manager.reconcileUnconfirmed(id: row.id); #expect(manager.rows.first?.observation == .absentAtDestination)
        manager.clearFinished(); await manager.retryItem(row.id)
        #expect(manager.rows.first?.status == .unconfirmed); #expect(manager.rows.first?.canRetry == false); #expect(client.attempts.value == 1)
    }
    @Test func preexistingIdenticalContentIsNotAPublicationReceipt() async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fake = DelayedReply(fail: true)
        _ = try await unlockedFake(fake)
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths)
        let url = tmp.url.appendingPathComponent("source"), bytes = try #require(fake.content(for: "sample-notes")); try bytes.write(to: url)
        try await manager.beginUpload(parentID: root, specs: [Spec(sourceURL: url, name: "notes.txt", size: UInt64(bytes.count))])
        manager.applyConflictPolicy(.overwrite, toAll: true); manager.confirmConflictChoices()
        await fake.gate.waitForEntry(); await fake.gate.release(); await manager.drainWorker()
        let id = try #require(manager.rows.first?.id); await manager.reconcileUnconfirmed(id: id)
        #expect(manager.rows.first?.observation == .matchingContentPresent); #expect(manager.rows.first?.status == .unconfirmed)
        await manager.startFreshUploadFromUnconfirmed(id: id)
        #expect(manager.isAwaitingConflictDecision); #expect(manager.conflictPolicies[0] == .skip); #expect(fake.attempts.value == 1)
    }
    @Test(arguments: [false, true]) func overwriteCannotFollowAReplacedOrEditedTarget(replace: Bool) async throws {
        let tmp = try TempDirectory(), fake = try await unlockedFake(), settings = TestSettings()
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths)
        let url = tmp.url.appendingPathComponent("source"); try Data([1]).write(to: url)
        try await manager.beginUpload(parentID: root, specs: [Spec(sourceURL: url, name: "notes.txt", size: 1)])
        manager.applyConflictPolicy(.overwrite, toAll: true)
        if replace { _ = try await fake.renameNode(id: "sample-notes", newName: "moved") }
        let intervening = try await fake.uploadStream(request: UploadRequest(parentID: root, name: "notes.txt", size: 1, conflictPolicy: .overwrite), source: DataByteSource(data: Data([42])), progress: nil, cancel: VaultCancellationToken())
        manager.confirmConflictChoices(); await manager.drainWorker()
        #expect(manager.rows.first?.status == .failed); #expect(manager.rows.first?.canRetry == false)
        #expect(manager.lastError == SsyncClientError.conflict.message); #expect(fake.content(for: intervening.node.id) == Data([42]))
    }
    @Test(arguments: [false, true]) func preflightAuthorizesOnlyDisplayedVersion(continuous: Bool) async throws {
        let tmp = try TempDirectory(), fake = DriftingConflict(continuous: continuous); _ = try await unlockedFake(fake)
        let manager = TransferManager(client: fake, storagePaths: try paths), input = tmp.url.appendingPathComponent("input")
        let a = try await fake.getNode(id: "sample-notes"); try Data(repeating: 9, count: Int(a.size)).write(to: input)
        let specs = [Spec(sourceURL: input, name: a.name, size: a.size, mtimeMs: a.mtimeMs)]
        if continuous {
            await #expect(throws: SsyncClientError.conflict) { try await manager.beginUpload(parentID: root, specs: specs) }
            #expect(!manager.isAwaitingConflictDecision); #expect(manager.pendingConflicts.isEmpty); #expect(fake.authorized.value == nil)
        } else {
            try await manager.beginUpload(parentID: root, specs: specs)
            let sheet = try #require(manager.pendingConflicts.first), b = try await fake.nodeSource(id: a.id)
            #expect(b.size != a.size && b.mtimeMs != a.mtimeMs); #expect(sheet.existingNode.size == b.size && sheet.existingNode.mtimeMs == b.mtimeMs)
            #expect(!sheet.likelyIdentical); manager.applyConflictPolicy(.overwrite, toAll: true); manager.confirmConflictChoices(); await manager.drainWorker()
            #expect(manager.rows.first?.status == .finished); #expect(fake.authorized.value == VerifiedOverwriteTarget(nodeID: b.id, sequence: b.seq))
        }
        #expect(fake.checks.value == 2)
    }
    @Test func revisionFenceRestartsAcrossSiblings() async throws {
        let tmp = try TempDirectory(), fake = SiblingWalk(), vault = VaultViewModel(client: fake, preferences: TestSettings().prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let manager = TransferManager(vault: vault, storagePaths: try paths)
        let top = try await fake.createFolder(parentId: root, name: "top")
        let a = try await fake.createFolder(parentId: top.id, name: "A"), b = try await fake.createFolder(parentId: top.id, name: "B")
        let file = VaultNode(id: "moved", parentID: b.id, name: "f", displayName: "f", kind: .file)
        fake.insertNode(file, content: Data([42])); fake.held.update { $0 = b.id }
        let walk = Task { await manager.exportNodes([top], to: tmp.url) }; await fake.gate.waitForEntry()
        _ = try await fake.moveNodes(ids: [file.id], destParentId: a.id); vault.gate.invalidateContent(); await fake.gate.release(); await walk.value
        #expect(try Data(contentsOf: tmp.url.appendingPathComponent("top/A/f")) == Data([42]))
        #expect(try FileManager.default.contentsOfDirectory(atPath: tmp.url.appendingPathComponent("top/B").path).isEmpty)
        #expect(manager.rows.allSatisfy { $0.status == .finished })
    }
    @Test(arguments: [false, true]) func queuedExportRejectsChangedLeaf(rename: Bool) async throws {
        let tmp = try TempDirectory(), fake = PendingUpload(); _ = try await unlockedFake(fake)
        let manager = TransferManager(client: fake, storagePaths: try paths), input = sandbox.url.appendingPathComponent("input")
        try Data([9]).write(to: input); try await manager.beginUpload(parentID: root, specs: [Spec(sourceURL: input, name: "held", size: 1)])
        await fake.gate.waitForEntry()
        let file = try await fake.getNode(id: "sample-notes"), export = Task { await manager.exportNodes([file], to: tmp.url) }
        try await eventually { manager.rows.last?.direction == .download && manager.rows.last?.status == .queued }
        if rename { _ = try await fake.renameNode(id: file.id, newName: "changed") } else { fake.insertNode(file, content: Data([2])) }
        await fake.gate.release(); await export.value
        #expect(manager.rows.last?.status == .failed); #expect(manager.lastError == SsyncClientError.conflict.message)
        #expect(try FileManager.default.contentsOfDirectory(atPath: tmp.url.path).isEmpty)
    }
    @Test func descriptorCacheAndSelectionLimit() async throws {
        let tmp = try TempDirectory(), cache = ParentAnchorCache(), fm = FileManager.default
        let nested = tmp.url.appendingPathComponent("a/b/c/d/e")
        try fm.createDirectory(at: nested, withIntermediateDirectories: true)
        var sources: [PinnedUploadSource] = []
        for i in 0..<32 {
            let name = "f\(i)", url = nested.appendingPathComponent(name); try Data([42]).write(to: url)
            sources.append(try PinnedUploadSource.open(url: url, displayName: name, mime: "", cache: cache))
        }
        #expect(cache.descriptorCount == 32 + (try AnchoredDirectory.components(nested)).count + 1)
        let url = nested.appendingPathComponent("f0")
        #expect(throws: SsyncClientError.invalidArgument) {
            for _ in 0..<64 { sources.append(try PinnedUploadSource.open(url: url, displayName: "f", mime: "", cache: cache)) }
        }
        #expect(cache.descriptorCount == 64); sources.removeAll(); try await eventually { cache.descriptorCount == 0 }
        let fake = try await unlockedFake(), manager = TransferManager(client: fake, preferences: TestSettings().prefs, storagePaths: try paths)
        let specs = Array(repeating: Spec(sourceURL: url, name: "new", size: 1), count: 65)
        await #expect(throws: SsyncClientError.invalidArgument) { try await manager.beginUpload(parentID: root, specs: specs) }
        #expect(manager.rows.isEmpty); #expect(!fake.allNodes.contains { $0.name == "new" })
    }
    @Test func unlinkedPhotoDescriptorUploadsBytesAndThumbnail() async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), client = ThumbnailUploads(); _ = try await unlockedFake(client)
        let manager = TransferManager(client: client, preferences: settings.prefs, storagePaths: try paths), url = tmp.url.appendingPathComponent("no-extension")
        let jpeg = try TestImages.photo("photo.jpg"); try jpeg.write(to: url)
        let handle = try FileHandle(forReadingFrom: url); try FileManager.default.removeItem(at: url)
        let pin = try PinnedUploadSource.openOwnedDescriptor(fd: handle.fileDescriptor, displayName: "selected.jpg", mime: "image/jpeg")
        try handle.close(); #expect(pin.originalURL == nil)
        try await manager.beginUpload(parentID: root, sources: [pin]); await manager.drainWorker()
        #expect(manager.items.first?.status == .finished)
        let node = try #require(client.allNodes.first { $0.name == "selected.jpg" }); #expect(client.content(for: node.id) == jpeg)
        let thumb = try #require(client.thumbnails.value.first ?? nil); #expect(try ViewerBudget.decode(thumb, maxSide: 256).cgImage.width > 0)
    }
    @Test(arguments: [false, true]) func selectionCannotBeReplacedDuringConflictOrQueue(queued: Bool) async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fake = PendingUpload(); _ = try await unlockedFake(fake)
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths), url = tmp.url.appendingPathComponent("selected")
        try Data([1]).write(to: url)
        if queued {
            let other = tmp.url.appendingPathComponent("other"); try Data([9]).write(to: other)
            try await manager.beginUpload(parentID: root, specs: [Spec(sourceURL: other, name: "first", size: 1)])
            await fake.gate.waitForEntry()
        }
        try await manager.beginUpload(parentID: root, specs: [Spec(sourceURL: url, name: queued ? "second" : "notes.txt", size: 1)])
        #expect(manager.isAwaitingConflictDecision == !queued)
        try Data([2]).write(to: url, options: .atomic)
        if !queued { manager.applyConflictPolicy(.keepBoth, toAll: true); manager.confirmConflictChoices() }
        await fake.gate.release(); await manager.drainWorker(); let row = try #require(manager.items.last)
        #expect(row.status == .failed); await manager.retryItem(row.id); #expect(manager.items.last?.status == .failed)
        #expect(!fake.allNodes.contains { $0.name == (queued ? "second" : "notes (2).txt") })
    }
    @Test func thumbnailUsesCompleteBoundedInputNotFirstChunk() async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fake = ThumbnailUploads(); _ = try await unlockedFake(fake)
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths)
        let jpeg = try TestImages.photo("photo.jpg"); var padded = Data(jpeg.prefix(2))
        for _ in 0..<5 { padded.append(contentsOf: [255, 254, 255, 255]); padded.append(Data(repeating: 0, count: 65_533)) }
        padded.append(jpeg.dropFirst(2)); #expect(padded.count > FileHandleByteSource.chunkSize)
        let inputs = [padded, padded.dropLast(2), Data(repeating: 0, count: ViewerBudget.encodedCap + 1)]
        let specs = try inputs.enumerated().map { i, bytes in
            let url = tmp.url.appendingPathComponent("\(i).jpg"); try bytes.write(to: url)
            return Spec(sourceURL: url, name: url.lastPathComponent, size: UInt64(bytes.count))
        }
        try await manager.beginUpload(parentID: root, specs: specs); await manager.drainWorker()
        #expect(manager.items.map(\.status) == [.finished, .finished, .finished]); let thumbs = fake.thumbnails.value
        try #require(thumbs.count == 3); let first = try #require(thumbs[0]); #expect(first.count <= RamJPEGThumbnailer.maxBytes)
        #expect(thumbs[1] == Data() && thumbs[2] == nil)
    }
    @Test(arguments: [false, true], [false, true])
    func delayedReplyCannotPublishAfterWipe(reset: Bool, fail: Bool) async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fake = DelayedReply(fail: fail); _ = try await unlockedFake(fake)
        let vault = VaultViewModel(client: fake, preferences: settings.prefs), manager = TransferManager(vault: vault, storagePaths: try paths)
        try #require(await vault.unlockWithPassword("test-password"))
        let file = tmp.url.appendingPathComponent("secret"); try Data([1]).write(to: file)
        try await manager.beginUpload(parentID: root, specs: [Spec(sourceURL: file, name: "secret", size: 1)])
        await fake.gate.waitForEntry()
        if reset { await vault.resetVault() } else { vault.lock(); await vault.waitForClose() }
        #expect(manager.items.isEmpty); #expect(manager.lastError == nil)
        if reset { try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p")) }
        else { try #require(await vault.unlockWithPassword("test-password")) }
        let revision = vault.gate.contentRevision
        await fake.gate.release(); await fake.returned.wait(); await manager.drainWorker()
        #expect(vault.gate.contentRevision == revision); #expect(manager.items.isEmpty); #expect(!manager.isProcessing); #expect(manager.lastError == nil)
        #expect(fake.allNodes.contains { $0.name == "secret" } == (!fail && !reset))
    }
    @Test(arguments: ["edit", "grow", "truncate", "replace"]) func changedSourceFailsAttemptAndRetry(change: String) async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fake = PendingUpload(); _ = try await unlockedFake(fake)
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths), url = tmp.url.appendingPathComponent("source")
        try Data([1,2,3,4]).write(to: url); let pinned = try FileHandleByteSource(url: url)
        try await manager.beginUpload(parentID: root, specs: [Spec(sourceURL: url, name: "new", size: 4)])
        await fake.gate.waitForEntry(); let writer = try FileHandle(forWritingTo: url)
        switch change {
        case "edit": try writer.write(contentsOf: Data([2,1]))
        case "grow": try writer.seekToEnd(); try writer.write(contentsOf: Data([5]))
        case "truncate": try writer.truncate(atOffset: 1)
        default: try Data([4,3,2,1]).write(to: url, options: .atomic)
        }
        try writer.close()
        #expect(throws: SsyncClientError.io) { try pinned.len() }
        #expect(throws: SsyncClientError.io) { try pinned.read(offset: 0, len: 1) }
        await fake.gate.release(); await manager.drainWorker(); let row = try #require(manager.items.first); #expect(row.status == .unconfirmed)
        await manager.reconcileUnconfirmed(id: row.id); #expect(manager.rows.first?.observation == .absentAtDestination)
        await manager.retryItem(row.id); #expect(manager.items.first?.status == .unconfirmed); #expect(!fake.allNodes.contains { $0.name == "new" })
        let link = tmp.url.appendingPathComponent("link"); try FileManager.default.createSymbolicLink(at: link, withDestinationURL: url)
        #expect(throws: SsyncClientError.io) { try FileHandleByteSource(url: link) }
    }
    @Test(arguments: ["cancel", "error", "lock"]) func discoveryAbortsOnDelayedSecondPage(stop: String) async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fake = PagedListing(fail: stop == "error"); _ = try await unlockedFake(fake)
        let vault = VaultViewModel(client: fake, preferences: settings.prefs), manager = TransferManager(vault: vault, storagePaths: try paths)
        try #require(await vault.unlockWithPassword("test-password"))
        let folder = try await fake.getNode(id: "sample-docs"), existing = tmp.url.appendingPathComponent(folder.name)
        try Data([42]).write(to: existing)
        let pending = Task { await manager.exportNodes([folder], to: tmp.url) }
        await fake.gate.waitForEntry()
        // Wake the queue for a different batch. The first 100 children must not run.
        let file = try await fake.getNode(id: "sample-notes"); await manager.exportNodes([file], to: tmp.url)
        if stop == "cancel" { manager.cancelAll() } else if stop == "lock" { vault.lock(); await vault.waitForClose() }
        await fake.gate.release(); await fake.returned.wait(); await pending.value; await manager.drainWorker()
        #expect(fake.reads.value == 1); #expect(manager.items.count == (stop == "lock" ? 0 : 1))
        #expect(manager.lastError == (stop == "error" ? SsyncClientError.network.message : nil))
        #expect(try Data(contentsOf: existing) == Data([42]))
        #expect(try Set(FileManager.default.contentsOfDirectory(atPath: tmp.url.path)) == Set([file.name, folder.name]))
    }
    @Test(arguments: [false, true]) func driftRestartsBoundedly(repeated: Bool) async throws {
        let client = ShiftingListing(repeatDrift: repeated)
        let discovery = ExportDiscovery(permit: TransferPermit(token: VaultCancellationToken(), lease: nil))
        let folder = VaultNode(id: "dir", parentID: root, name: "d", displayName: "d", kind: .dir)
        if repeated {
            await #expect(throws: SsyncClientError.conflict) { try await discovery.discover([folder], client: client) }
            #expect(client.attempts.value == 3)
        } else {
            let plan = try await discovery.discover([folder], client: client)
            #expect(plan.count == 100); #expect(plan.map(\.node.id) == (1...100).map { "f\($0)" })
        }
    }
    @Test func discoveryRejectsOverBudgetBeforeMaterializing() async throws {
        let fake = try await unlockedFake(), d = ExportDiscovery(permit: TransferPermit(token: VaultCancellationToken(), lease: nil))
        let file = try await fake.getNode(id: "sample-notes")
        await #expect(throws: SsyncClientError.invalidArgument) { try await d.discover(Array(repeating: file, count: 5001), client: fake) }
        let folder = try await fake.createFolder(parentId: root, name: "deep"); var parent = folder.id
        for _ in 0..<64 { parent = try await fake.createFolder(parentId: parent, name: "child").id }
        await #expect(throws: SsyncClientError.invalidArgument) { try await d.discover([folder], client: fake) }
        let wide = try await fake.createFolder(parentId: root, name: "wide")
        for i in 0..<64 { _ = try await fake.createFolder(parentId: wide.id, name: "dir\(i)") }
        await #expect(throws: SsyncClientError.invalidArgument) { try await d.discover([wide], client: fake) }
    }
    @Test func clearDuringPreflightDropsLateFileNames() async throws {
        let client = PendingPreflight(), settings = TestSettings(); _ = try await unlockedFake(client)
        let manager = TransferManager(client: client, preferences: settings.prefs, storagePaths: try paths)
        let tmp = try TempDirectory(), source = tmp.url.appendingPathComponent("source"); try Data().write(to: source)
        let pending = Task { try await manager.beginUpload(parentID: root, specs: [Spec(sourceURL: source, name: "notes.txt", size: 0)]) }
        await client.gate.waitForEntry(); manager.clearOnLock(); await client.gate.release(); try await pending.value
        #expect(manager.items.isEmpty); #expect(manager.pendingConflicts.isEmpty); #expect(manager.conflictPolicies.isEmpty); #expect(!manager.isAwaitingConflictDecision)
    }
    @Test func recursiveExportCollisionsAndSymlinkGuards() async throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), fake = try await unlockedFake(), settings = TestSettings()
        let manager = TransferManager(client: fake, preferences: settings.prefs, protectedPaths: [paths.dataDir, paths.cacheDir], storagePaths: paths)
        let file = try await fake.getNode(id: "sample-notes"), folder = try await fake.getNode(id: "sample-docs")
        let alias = tmp.url.appendingPathComponent("alias"); try FileManager.default.createSymbolicLink(at: alias, withDestinationURL: paths.cacheDir)
        for dir in [paths.dataDir, paths.cacheDir] {
            await manager.exportNodes([file, folder], to: dir); #expect(manager.lastError == SsyncClientError.destinationInsideVault.message)
        }
        for dir in [paths.cacheDir.appendingPathComponent("inner"), alias] {
            // A missing or symlink leaf cannot even vend a picker capability.
            await manager.exportNodes([file, folder], to: dir); #expect(manager.lastError == SsyncClientError.io.message)
        }
        // A destination cannot be an ancestor of a protected root either.
        await manager.exportNodes([file], to: tmp.url); #expect(manager.lastError == SsyncClientError.destinationInsideVault.message)
        let output = tmp.url.appendingPathComponent("output"); try FileManager.default.createDirectory(at: output, withIntermediateDirectories: false)
        try FileManager.default.createSymbolicLink(at: paths.cacheDir.appendingPathComponent("out"), withDestinationURL: output)
        await manager.exportNodes([file], to: alias.appendingPathComponent("out")); #expect(manager.items.isEmpty)
        await manager.exportNodes([file], to: paths.cacheDir.appendingPathComponent("out")); #expect(manager.items.isEmpty)
        #expect(try FileManager.default.contentsOfDirectory(atPath: output.path).isEmpty)
        let existing = output.appendingPathComponent(file.name); try Data("do not replace".utf8).write(to: existing)
        await manager.exportNodes([file, file, folder], to: output); #expect(manager.items.count == 2); #expect(manager.items.allSatisfy { $0.status == .finished })
        #expect(try Data(contentsOf: existing) == Data("do not replace".utf8))
        #expect(try Data(contentsOf: output.appendingPathComponent("notes (2).txt")) == fake.content(for: file.id))
        #expect(!FileManager.default.fileExists(atPath: output.appendingPathComponent("notes (3).txt").path))
        #expect(try Data(contentsOf: output.appendingPathComponent("Documents/README.md")) == fake.content(for: "sample-readme"))
    }
    @Test(arguments: [false, true]) func swappedParentCleansPinnedPartialNotReplacement(replaceLeaf: Bool) async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), started = TestSignal(), release = DispatchSemaphore(value: 0)
        let fake = ExportReaderClient(CheckedTestReader(data: Data([1])) {
            started.signal(); #expect(release.wait(timeout: .now() + 30) == .success)
        })
        _ = try await unlockedFake(fake)
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths), fm = FileManager.default
        let output = tmp.url.appendingPathComponent("output"), moved = tmp.url.appendingPathComponent("moved")
        try fm.createDirectory(at: output, withIntermediateDirectories: false)
        let file = VaultNode(id: "f", parentID: root, name: "file", displayName: "file", kind: .file)
        fake.insertNode(file)
        let pending = Task { await manager.exportNodes([file], to: output) }; await started.wait(); defer { release.signal() }
        #expect(try fm.contentsOfDirectory(atPath: output.path).isEmpty)
        let name = "sentinel"
        try fm.moveItem(at: output, to: moved); try fm.createDirectory(at: output, withIntermediateDirectories: false)
        try Data([42]).write(to: output.appendingPathComponent(name))
        let leaf = try privatePartial()
        if replaceLeaf { try Data([43]).write(to: leaf, options: .atomic) }
        release.signal(); await pending.value; #expect(manager.items.first?.status == .failed)
        #expect(try fm.contentsOfDirectory(atPath: output.path) == [name]); #expect(try Data(contentsOf: output.appendingPathComponent(name)) == Data([42]))
        #expect(try fm.contentsOfDirectory(atPath: moved.path).isEmpty)
        #expect(manager.rows.first?.canRetry == false)
        if replaceLeaf { #expect(try Data(contentsOf: leaf) == Data([43])) }
    }
    @Test(arguments: [false, true]) func publishRevalidatesPartialAndDoesNotClobberLateCollision(replacePartial: Bool) async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), started = TestSignal(), release = DispatchSemaphore(value: 0)
        let fake = ExportReaderClient(CheckedTestReader(data: Data([7])) {
            started.signal(); #expect(release.wait(timeout: .now() + 30) == .success)
        }); _ = try await unlockedFake(fake)
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths), fm = FileManager.default
        let file = VaultNode(id: "f", parentID: root, name: "file", displayName: "file", kind: .file)
        fake.insertNode(file)
        let pending = Task { await manager.exportNodes([file], to: tmp.url) }; await started.wait(); defer { release.signal() }
        #expect(try fm.contentsOfDirectory(atPath: tmp.url.path).isEmpty)
        let final = tmp.url.appendingPathComponent("file"), second = tmp.url.appendingPathComponent("file (2)"), part = try privatePartial()
        try Data([42]).write(to: final); if replacePartial { try Data([43]).write(to: part, options: .atomic) }
        release.signal(); await pending.value
        #expect(try Data(contentsOf: final) == Data([42])); #expect(manager.items.first?.status == (replacePartial ? .failed : .finished))
        #expect(try Set(fm.contentsOfDirectory(atPath: tmp.url.path)) == (replacePartial ? ["file"] : ["file", "file (2)"]))
        #expect(try Data(contentsOf: replacePartial ? part : second) == Data([replacePartial ? 43 : 7]))
    }
    @Test func exportDarwinBackslashAndMaxLengthCollision() async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fake = try await unlockedFake()
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths)
        let long = String(repeating: "界", count: 85), slash = #"notes\2026.txt"#
        let nodes = [long, slash].map { name in VaultNode(id: name, parentID: root, name: name, displayName: name, kind: .file) }
        for node in nodes { fake.insertNode(node, content: Data([7])) }
        try Data([42]).write(to: tmp.url.appendingPathComponent(long)); await manager.exportNodes(nodes, to: tmp.url)
        #expect(manager.items.map(\.status) == [.finished, .finished])
        #expect(try Data(contentsOf: tmp.url.appendingPathComponent(long)) == Data([42]))
        for name in [NameValidator.collisionCandidate(long, index: 2), slash] {
            #expect(try Data(contentsOf: tmp.url.appendingPathComponent(name)) == Data([7]))
        }
    }
    @Test func exportRequiresOriginalPickerIdentity() async throws {
        let tmp = try TempDirectory(), fake = try await unlockedFake(), fm = FileManager.default
        let manager = TransferManager(client: fake, storagePaths: try paths)
        let a = tmp.url.appendingPathComponent("A"), b = tmp.url.appendingPathComponent("B")
        try fm.createDirectory(at: a, withIntermediateDirectories: false)
        let selected = try SelectedExportDirectory.open(url: a)
        try fm.moveItem(at: a, to: b); try fm.createDirectory(at: a, withIntermediateDirectories: false)
        await manager.exportNodes([try await fake.getNode(id: "sample-notes")], to: selected)
        #expect(manager.lastError == SsyncClientError.exportDestinationChanged.message); #expect(manager.rows.isEmpty)
        for dir in [a,b] { #expect(try fm.contentsOfDirectory(atPath: dir.path).isEmpty) }
    }
    @Test(arguments: [false, true]) func renameCommitBoundary(exdev: Bool) async throws {
        let tmp = try TempDirectory(), fake = try await unlockedFake(), paths = try paths, fm = FileManager.default
        let manager = TransferManager(client: fake, storagePaths: paths)
        let a = tmp.url.appendingPathComponent("A"), b = tmp.url.appendingPathComponent("B")
        try fm.createDirectory(at: a, withIntermediateDirectories: false)
        manager.exportHooks.simulateEXDEV = exdev
        manager.exportHooks.afterRename = { do { try FileManager.default.moveItem(at: a, to: b) } catch { Issue.record(error) } }
        let file = try await fake.getNode(id: "sample-notes"); await manager.exportNodes([file], to: a)
        let row = try #require(manager.rows.first); #expect(!row.canRetry)
        if exdev {
            #expect(row.status == .failed); #expect(manager.lastError == SsyncClientError.crossVolumeExportUnsupported.message)
            #expect(try fm.contentsOfDirectory(atPath: a.path).isEmpty)
        } else {
            #expect(row.status == .finished); #expect(manager.lastError?.contains("Verify the exported file in Files") == true)
            #expect(try Data(contentsOf: b.appendingPathComponent(file.name)) == fake.content(for: file.id))
        }
        #expect(try paths.exportStaging.dir.entries().isEmpty)
        let manifest = try Data(contentsOf: paths.metadataAnchor.url.appendingPathComponent("export"))
        #expect(try JSONDecoder().decode([String: String].self, from: manifest).isEmpty)
        try paths.exportStaging.retryCleanup(requireEmpty: true)
    }
    @Test(arguments: [false, true]) func stageCleanupFailureCannotTurnPublicationIntoRetry(notification: Bool) async throws {
        let tmp = try TempDirectory(), started = TestSignal(), release = DispatchSemaphore(value: 0)
        let client = ExportReaderClient(CheckedTestReader(data: Data([7])) { started.signal(); #expect(release.wait(timeout: .now() + 30) == .success) })
        _ = try await unlockedFake(client)
        let vault = VaultViewModel(client: client, preferences: TestSettings().prefs)
        try #require(await vault.unlockWithPassword("test-password"))
        let manager = TransferManager(vault: vault, storagePaths: try paths)
        let file = VaultNode(id: "file", parentID: root, name: "f", displayName: "f", kind: .file)
        client.insertNode(file)
        let task = Task { await manager.exportNodes([file], to: tmp.url) }; await started.wait(); defer { release.signal() }
        let blocker = try privatePartial().deletingLastPathComponent().appendingPathComponent("blocker")
        try Data([9]).write(to: blocker); release.signal(); await task.value
        let row = try #require(manager.rows.first); #expect(row.status == .finished); #expect(!row.canRetry)
        #expect(await !manager.awaitCleanupReceipt()); await manager.retryItem(row.id)
        #expect(try FileManager.default.contentsOfDirectory(atPath: tmp.url.path) == ["f"]); #expect(try Data(contentsOf: tmp.url.appendingPathComponent("f")) == Data([7]))
        vault.lock(); #expect(await !vault.awaitPendingCleanup()); #expect(vault.cleanupStatus == .failed)
        try FileManager.default.removeItem(at: blocker)
        if notification {
            let center = NotificationCenter(), controller = AutoLockController(notificationCenter: center), retried = TestSignal()
            controller.onProtectedDataAvailable = { Task { _ = await vault.retryPendingCleanup(); retried.signal() } }
            controller.start(withTimer: false); center.post(name: AutoLockNotifications.protectedDataAvailable, object: nil)
            await retried.wait(); controller.stop()
        } else { #expect(await vault.retryPendingCleanup()) }
        #expect(vault.cleanupStatus == .confirmed); #expect(try paths.exportStaging.dir.entries().isEmpty)
    }
    @Test func forgetJoinsExportUnlinkReceiptWithoutJoiningTheReader() async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), started = TestSignal(), release = DispatchSemaphore(value: 0)
        let fake = ExportReaderClient(CheckedTestReader(data: Data([7])) { started.signal(); #expect(release.wait(timeout: .now() + 30) == .success) })
        let vault = VaultViewModel(client: fake, preferences: settings.prefs), manager = TransferManager(vault: vault, storagePaths: try paths)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let file = VaultNode(id: "file", parentID: root, name: "f", displayName: "f", kind: .file)
        fake.insertNode(file)
        let task = Task { await manager.exportNodes([file], to: tmp.url) }; await started.wait(); defer { release.signal() }
        let moved = tmp.url.appendingPathComponent("relocated"); try FileManager.default.moveItem(at: privatePartial(), to: moved)
        await vault.resetVault(); #expect(settings.prefs.pendingErase); #expect(vault.eraseIncomplete); #expect(manager.rows.isEmpty)
        try FileManager.default.removeItem(at: moved); await vault.resetVault()
        #expect(!settings.prefs.pendingErase); #expect(!vault.eraseIncomplete)
        release.signal(); await task.value; #expect(manager.rows.isEmpty)
    }
    @Test func relocatedPartialIsUnconfirmedAndRetryNeverDeletesReplacement() async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), started = TestSignal(), release = DispatchSemaphore(value: 0)
        let fake = ExportReaderClient(CheckedTestReader(data: Data([7])) {
            started.signal(); #expect(release.wait(timeout: .now() + 30) == .success)
        }); _ = try await unlockedFake(fake)
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths), fm = FileManager.default
        let file = VaultNode(id: "f", parentID: root, name: "f", displayName: "f", kind: .file)
        fake.insertNode(file)
        let pending = Task { await manager.exportNodes([file], to: tmp.url) }; await started.wait(); defer { release.signal() }
        let partial = try privatePartial()
        let relocated = tmp.url.appendingPathComponent("relocated"); try fm.moveItem(at: partial, to: relocated)
        try Data([42]).write(to: partial); manager.cancelAll()
        await #expect(throws: ExportCleanupError.self) { try await manager.drainPartialCleanup() }
        #expect(manager.items.first?.status == .failed); #expect(manager.lastError == ExportCleanupError.message)
        #expect(try Data(contentsOf: partial) == Data([42])); #expect(try Data(contentsOf: relocated) == Data([7]))
        try fm.removeItem(at: partial) // Even an empty old namespace cannot certify the moved inode's unlink.
        await #expect(throws: ExportCleanupError.self) { try await manager.retryExportCleanup() }
        try fm.removeItem(at: relocated); try await manager.retryExportCleanup()
        #expect(try fm.contentsOfDirectory(atPath: tmp.url.path).isEmpty) // Reader is still blocked.
        release.signal(); await pending.value; #expect(manager.items.first?.status != .cancelled)
    }
    @Test(arguments: [false, true]) func recursiveRollbackRetainsCapabilityUntilClean(obstruct: Bool) async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), started = TestSignal(), release = DispatchSemaphore(value: 0)
        let fake = ExportReaderClient(CheckedTestReader(data: Data([7])) {
            started.signal(); #expect(release.wait(timeout: .now() + 30) == .success)
        }); _ = try await unlockedFake(fake)
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths), fm = FileManager.default
        let folder = try await fake.createFolder(parentId: root, name: "Documents"), releases = TestValue(0)
        fake.insertNode(VaultNode(id: "f", parentID: folder.id, name: "f", displayName: "f", kind: .file))
        let nested = try await fake.createFolder(parentId: folder.id, name: "empty")
        fake.insertNode(VaultNode(id: "queued", parentID: nested.id, name: "queued", displayName: "queued", kind: .file))
        let pending = Task { await manager.exportNodes([folder], to: tmp.url) { releases.update { $0 += 1 } } }
        await started.wait(); defer { release.signal() }
        #expect(try fm.contentsOfDirectory(atPath: tmp.url.path).isEmpty)
        let userEntry = try privatePartial().deletingLastPathComponent().appendingPathComponent("private-blocker")
        if obstruct { try Data([42]).write(to: userEntry) }; manager.cancelAll()
        if obstruct {
            await #expect(throws: ExportCleanupError.self) { try await manager.drainPartialCleanup() }
            #expect(manager.lastError == ExportCleanupError.message); #expect(try Data(contentsOf: userEntry) == Data([42]))
        } else {
            try await manager.drainPartialCleanup(); #expect(try fm.contentsOfDirectory(atPath: tmp.url.path).isEmpty)
        }
        #expect(releases.value == 0); release.signal(); await pending.value
        if obstruct {
            manager.clearFinished(); #expect(releases.value == 0)
            try fm.removeItem(at: userEntry); try await manager.retryExportCleanup()
        }
        try await eventually { releases.value == 1 }; #expect(try fm.contentsOfDirectory(atPath: tmp.url.path).isEmpty)
    }
    enum FolderDrift: CaseIterable, Sendable { case delete, rename, move, populate, replace, changeVersion }
    private func mutateFolder(_ folder: VaultNode, client: FakeVaultClient, drift: FolderDrift) async throws {
        switch drift {
        case .delete: _ = try await client.deleteNodes(ids: [folder.id])
        case .rename: _ = try await client.renameNode(id: folder.id, newName: "renamed")
        case .move:
            let other = try await client.createFolder(parentId: root, name: "other")
            _ = try await client.moveNodes(ids: [folder.id], destParentId: other.id)
        case .populate: _ = try await client.createFolder(parentId: folder.id, name: "new")
        case .replace:
            _ = try await client.deleteNodes(ids: [folder.id]); _ = try await client.createFolder(parentId: folder.parentID, name: folder.name)
        case .changeVersion: client.insertNode(folder)
        }
    }
    @Test(arguments: FolderDrift.allCases) func queuedEmptyFolderRechecksSource(drift: FolderDrift) async throws {
        let destination = try TempDirectory(), entered = TestSignal(), release = DispatchSemaphore(value: 0)
        let client = ExportReaderClient(CheckedTestReader(data: Data([7])) {
            entered.signal(); #expect(release.wait(timeout: .now() + 30) == .success)
        }); _ = try await unlockedFake(client)
        let manager = TransferManager(client: client, storagePaths: try paths)
        let file = VaultNode(id: "file", parentID: root, name: "file", displayName: "file", kind: .file); client.insertNode(file)
        let folder = try await client.createFolder(parentId: root, name: "empty")
        let job = Task { await manager.exportNodes([file, folder], to: destination.url) }
        await entered.wait(); defer { release.signal() }; #expect(manager.rows.map(\.status) == [.active, .queued])
        try await mutateFolder(folder, client: client, drift: drift); release.signal(); await job.value
        #expect(manager.rows.map(\.status) == [.finished, .failed]); #expect(manager.rows.last?.errorMessage == SsyncClientError.conflict.message)
        #expect(try FileManager.default.contentsOfDirectory(atPath: destination.url.path) == [file.name])
    }
    @Test(arguments: [FolderDrift.move, .rename, .replace, .changeVersion]) func mergeApprovalCannotFollowFolderDrift(drift: FolderDrift) async throws {
        let fake = try await unlockedFake(), manager = TransferManager(client: fake, storagePaths: try paths)
        let folder = try await fake.createFolder(parentId: root, name: "reviewed")
        let reviewed = try await TransferManager.sampleFolderMergeTarget(client: fake, existing: folder, expectedParentID: root)
        #expect(try await TransferManager.verifyFolderMergeTarget(client: fake, reviewed: reviewed, expectedParentID: root).id == folder.id)
        try await mutateFolder(folder, client: fake, drift: drift)
        let source = sandbox.url.appendingPathComponent("import"); try Data([7]).write(to: source)
        await #expect(throws: SsyncClientError.conflict) {
            let target = try await TransferManager.verifyFolderMergeTarget(client: fake, reviewed: reviewed, expectedParentID: root)
            try await manager.beginUpload(parentID: target.id, specs: [Spec(sourceURL: source, name: "import", size: 1)])
        }
        await manager.drainWorker(); #expect(manager.rows.isEmpty)
        if drift != .replace { #expect(try await fake.childCount(parentId: folder.id) == 0) }
    }
    @Test(arguments: [FolderDrift.move, .rename, .changeVersion]) func childConflictSheetRetainsReviewedAncestors(drift: FolderDrift) async throws {
        let client = ThumbnailUploads(); _ = try await unlockedFake(client)
        let manager = TransferManager(client: client, storagePaths: try paths)
        let folder = try await client.createFolder(parentId: root, name: "merge")
        let child = try await client.createFolder(parentId: folder.id, name: "nested")
        let existing = VaultNode(id: "existing", parentID: child.id, name: "reviewed", displayName: "reviewed", kind: .file)
        client.insertNode(existing, content: Data([42]))
        let ancestors = try await [client.nodeSource(id: folder.id), client.nodeSource(id: child.id)]
        let pins = try ["reviewed", "sibling"].map { name in
            let url = sandbox.url.appendingPathComponent(name); try Data([7]).write(to: url)
            return try PinnedUploadSource.open(url: url, displayName: name, mime: "")
        }
        try await manager.beginUpload(parentID: child.id, sources: pins, expectedAncestors: ancestors)
        try #require(manager.isAwaitingConflictDecision); manager.applyConflictPolicy(.overwrite, toAll: true)
        try await mutateFolder(folder, client: client, drift: drift); manager.confirmConflictChoices()
        await manager.drainWorker(); #expect(manager.rows.count == 2)
        #expect(manager.rows.allSatisfy { $0.status == .failed && $0.errorMessage == SsyncClientError.conflict.message && !$0.canRetry })
        #expect(client.thumbnails.value.isEmpty); #expect(client.content(for: existing.id) == Data([42]))
        await #expect(throws: SsyncClientError.conflict) {
            try await manager.beginUpload(parentID: child.id, sources: pins, expectedAncestors: ancestors)
        }
        #expect(!manager.isAwaitingConflictDecision)
    }

    @Test(arguments: [false, true]) func movedCreatedIntermediateFencesDescendants(keepBoth: Bool) async throws {
        let client = LostAppendReply(.network); _ = try await unlockedFake(client)
        let a = try await client.createFolder(parentId: root, name: "A")
        let reviewedA = try await TransferManager.sampleFolderMergeTarget(client: client, existing: a, expectedParentID: root)
        if keepBoth { _ = try await client.createFolder(parentId: a.id, name: "B") }
        let (b, chain) = try await TransferManager.createFencedChildFolder(client: client, parentID: a.id,
            name: keepBoth ? "B (2)" : "B", ancestors: [reviewedA])
        try #require(chain.map(\.id) == [a.id, b.id])
        let c = try await client.createFolder(parentId: b.id, name: "C")
        let reviewedC = try await TransferManager.sampleFolderMergeTarget(client: client, existing: c, expectedParentID: b.id)
        let outside = try await client.createFolder(parentId: root, name: "Outside")
        let source = sandbox.url.appendingPathComponent("file"); try Data([7]).write(to: source)
        let pin = try PinnedUploadSource.open(url: source, displayName: "file", mime: "")

        // The first append is real but its receipt is lost. Its row retains the original chain.
        let fresh = TransferManager(client: client, storagePaths: try paths)
        try await fresh.beginUpload(parentID: b.id, sources: [pin], expectedAncestors: chain)
        await fresh.drainWorker(); let row = try #require(fresh.items.first)
        try #require(row.status == .unconfirmed && client.attempts.value == 1)
        client.insertNode(VaultNode(id: "nested-file", parentID: c.id, name: "file", displayName: "file", kind: .file), content: Data([42]))

        let direct = TransferManager(client: client, storagePaths: try paths), nested = TransferManager(client: client, storagePaths: try paths)
        try await direct.beginUpload(parentID: b.id, sources: [pin], expectedAncestors: chain)
        try await nested.beginUpload(parentID: c.id, sources: [pin], expectedAncestors: chain + [reviewedC])
        try #require(direct.isAwaitingConflictDecision && nested.isAwaitingConflictDecision)
        _ = try await client.moveNodes(ids: [b.id], destParentId: outside.id)
        #expect(try await client.nodeSource(id: a.id) == reviewedA)
        #expect(try await client.nodeSource(id: c.id) == reviewedC)
        let nodes = Set(client.allNodes.map(\.id))
        for manager in [direct, nested] {
            manager.applyConflictPolicy(.overwrite, toAll: true); manager.confirmConflictChoices(); await manager.drainWorker()
            #expect(manager.items.map(\.status) == [.failed]); #expect(manager.lastError == SsyncClientError.conflict.message)
        }
        await fresh.startFreshUploadFromUnconfirmed(id: row.id); await fresh.drainWorker()
        #expect(fresh.items.map(\.status) == [.unconfirmed]); #expect(!fresh.isAwaitingConflictDecision)
        #expect(fresh.lastError == SsyncClientError.conflict.message)
        await #expect(throws: SsyncClientError.conflict) {
            try await TransferManager.createFencedChildFolder(client: client, parentID: b.id, name: "refused", ancestors: chain)
        }
        await #expect(throws: SsyncClientError.conflict) {
            try await TransferManager.verifyFolderMergeAncestors(client: client, ancestors: [reviewedA], expectedDestinationParentID: b.id)
        }
        await #expect(throws: SsyncClientError.conflict) {
            try await TransferManager.verifyFolderMergeAncestors(client: client, ancestors: [reviewedA, reviewedC], expectedDestinationParentID: c.id)
        }
        #expect(client.attempts.value == 1); #expect(Set(client.allNodes.map(\.id)) == nodes)
    }

    @Test func directoryOnlyDiscoverySharesBudgetAcrossListings() throws {
        #expect(ImportDirectoryBudget.maxDepth == 64); #expect(ImportDirectoryBudget.maxEntries == 5_000)
        let fm = FileManager.default
        for i in 0..<3 {
            let dir = sandbox.url.appendingPathComponent("dir-\(i)")
            for j in 0..<6 { try fm.createDirectory(at: dir.appendingPathComponent("empty-\(j)"), withIntermediateDirectories: true) }
        }
        func discover(_ url: URL, depth: Int, budget: ImportDirectoryBudget) throws {
            for child in try ImportDirectoryScanner.children(of: url, depth: depth, budget: budget) {
                try discover(child, depth: depth + 1, budget: budget)
            }
        }
        // 1 root + 3 folders + 18 empty descendants. Discovery precedes remote creation.
        for (depth, entries) in [(3, 22), (3, 20), (2, 22)] {
            let budget = ImportDirectoryBudget(maxDepth: depth, maxEntries: entries); try budget.countEntry(depth: 1)
            if depth == 3 && entries == 22 { try discover(sandbox.url, depth: 1, budget: budget) }
            else { #expect(throws: ImportDirectoryBudget.LimitExceeded.self) { try discover(sandbox.url, depth: 1, budget: budget) } }
        }
    }

    @Test func scanPreservesByteDistinctLeadingBOMAndChargesFiles() throws {
        let names = ["notes", "\u{FEFF}notes"]
        for name in names { try Data([42]).write(to: sandbox.url.appendingPathComponent(name)) }
        let listed = try ImportDirectoryScanner.children(of: sandbox.url, depth: 1, budget: ImportDirectoryBudget())
        #expect(Set(listed.map(\.lastPathComponent)) == Set(names))
        #expect(throws: ImportDirectoryBudget.LimitExceeded.self) {
            try ImportDirectoryScanner.children(of: sandbox.url, depth: 1, budget: ImportDirectoryBudget(maxDepth: 2, maxEntries: 1))
        }
    }

    @Test func directoryEnumerationChecksCancellationBetweenEntries() throws {
        for i in 0..<20 { try FileManager.default.createDirectory(at: sandbox.url.appendingPathComponent("empty-\(i)"), withIntermediateDirectories: false) }
        var checks = 0
        #expect(throws: CancellationError.self) {
            try ImportDirectoryScanner.children(of: sandbox.url, depth: 1, budget: ImportDirectoryBudget()) {
                checks += 1; if checks == 7 { throw CancellationError() }
            }
        }
        #expect(checks == 7)
    }

    @Test func intentionallyEmptySelectionPublishesAnExclusiveDirectory() async throws {
        let tmp = try TempDirectory(), fake = try await unlockedFake(), fm = FileManager.default
        let manager = TransferManager(client: fake, storagePaths: try paths)
        let folder = try await fake.createFolder(parentId: root, name: "empty")
        let collision = tmp.url.appendingPathComponent(folder.name); try Data([42]).write(to: collision)
        await manager.exportNodes([folder], to: tmp.url)
        #expect(manager.rows.count == 1 && manager.rows.first?.status == .finished)
        #expect(try Data(contentsOf: collision) == Data([42]))
        #expect(try fm.contentsOfDirectory(atPath: tmp.url.appendingPathComponent("empty (2)").path).isEmpty)
        #expect(try paths.exportStaging.dir.entries().isEmpty)
    }
    @Test func failedRecursiveExportPreservesOnlyCommittedAncestors() async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fake = try await unlockedFake()
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths)
        let folder = try await fake.createFolder(parentId: root, name: "export")
        let ok = try await fake.createFolder(parentId: folder.id, name: "A"), bad = try await fake.createFolder(parentId: folder.id, name: "B")
        fake.insertNode(VaultNode(id: "ok", parentID: ok.id, name: "ok", displayName: "ok", kind: .file), content: Data([42]))
        fake.insertNode(VaultNode(id: "bad", parentID: bad.id, name: "bad", displayName: "bad", kind: .file))
        await manager.exportNodes([folder], to: tmp.url)
        #expect(manager.items.map(\.status) == [.finished, .failed])
        #expect(try Data(contentsOf: tmp.url.appendingPathComponent("export/A/ok")) == Data([42]))
        #expect(try FileManager.default.contentsOfDirectory(atPath: tmp.url.appendingPathComponent("export").path) == ["A"])
    }
    @Test func corruptFinalChunkLeavesNoPartialFile() async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fake = ExportReaderClient(CheckedTestReader(data: Data(repeating: 0xaa, count: 16_000), corrupt: true))
        _ = try await unlockedFake(fake)
        let manager = TransferManager(client: fake, preferences: settings.prefs, storagePaths: try paths)
        let file = VaultNode(id: "bad", parentID: root, name: "damaged", displayName: "damaged", kind: .file)
        fake.insertNode(file)
        await manager.exportNodes([file], to: tmp.url); #expect(manager.items.first?.status == .failed)
        #expect(manager.lastError == SsyncClientError.corrupt.message)
        #expect(try FileManager.default.contentsOfDirectory(atPath: tmp.url.path).isEmpty)
    }
    @Test(arguments: [false, true]) func unlinkBeforeBlockedReadReturns(lock: Bool) async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), started = TestSignal(), release = DispatchSemaphore(value: 0), returned = TestSignal()
        let fake = ExportReaderClient(CheckedTestReader(data: Data(repeating: 1, count: 128)) {
            started.signal(); #expect(release.wait(timeout: .now() + 30) == .success); returned.signal()
        })
        // Charging these local bytes would delay the EOF barrier by 128 seconds.
        settings.prefs.maxDownloadBps = 1
        let vault = VaultViewModel(client: fake, preferences: settings.prefs), manager = TransferManager(vault: vault, storagePaths: try paths)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let file = VaultNode(id: "f", parentID: root, name: "local", displayName: "local", kind: .file)
        fake.insertNode(file)
        let pending = Task { await manager.exportNodes([file], to: tmp.url) }
        await started.wait(); defer { release.signal() }
        let row = try #require(manager.items.first); #expect(row.bytesDone == 128)
        let names = try FileManager.default.contentsOfDirectory(atPath: tmp.url.path)
        #expect(names.isEmpty); #expect(try Data(contentsOf: privatePartial()).count == 128)
        if lock { vault.lock() } else { manager.cancelItem(row.id); #expect(manager.items.first?.status == .cancelling) }
        try await manager.drainPartialCleanup()
        #expect(try FileManager.default.contentsOfDirectory(atPath: tmp.url.path).isEmpty)
        release.signal(); await returned.wait(); await pending.value
        if lock { #expect(manager.items.isEmpty); await vault.waitForClose() } else { #expect(manager.items.first?.status == .cancelled) }
        #expect(try FileManager.default.contentsOfDirectory(atPath: tmp.url.path).isEmpty)
    }
}
