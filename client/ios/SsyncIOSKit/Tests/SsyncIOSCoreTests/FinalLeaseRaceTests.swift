import Foundation
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

/// Return a committed ID even after cancellation, as a native call can do.
private final class LateEnqueueClient: FakeVaultClient, @unchecked Sendable {
    let first = TestSignal(), second = TestSignal(), release = TestSignal()
    let cancelEntered = TestSignal(), cancelRelease = TestSignal()
    var holdCancel = false
    var failCancel = false
    private let auditLock = NSLock()
    private var leases: [SessionLease?] = []
    var cancelLeases: [SessionLease?] { auditLock.withLock { leases } }
    override func transferEnqueue(request: UploadRequest) async throws -> UInt64 {
        let job = try await super.transferEnqueue(request: request)
        if request.name == "first" { first.signal() } else { second.signal() }
        await release.wait()
        return job
    }
    override func transferCancel(job: UInt64) async throws {
        auditLock.withLock { leases.append(SessionLease.performing) }
        cancelEntered.signal()
        if holdCancel { await cancelRelease.wait() }
        try SessionLease.performing?.check()
        if failCancel { throw SsyncClientError.network }
        try await super.transferCancel(job: job)
    }
}
private final class FailedNavigationClient: FakeVaultClient, @unchecked Sendable {
    let entered = TestSignal(), release = TestSignal()
    var heldID: String?, failedID: String?
    override func setActiveFolder(_ id: String?) async throws {
        if id == heldID { entered.signal(); await release.wait() }
        try await super.setActiveFolder(id)
    }
    override func listChildren(parentId: String, sort: SortKey, descending: Bool, offset: UInt32, limit: UInt32) async throws -> [VaultNode] {
        if parentId == failedID { throw SsyncClientError.network }
        return try await super.listChildren(parentId: parentId, sort: sort, descending: descending, offset: offset, limit: limit)
    }
}
private final class ThrownReadOnlyClient: FakeVaultClient, @unchecked Sendable {
    override func transferRunQueueEligible(eligible: [UInt64], maxJobs: UInt32, sources: any VaultTransferSources, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UInt32 {
        throw SsyncClientError.readOnly
    }
}

@Suite(.serialized) struct FinalLeaseRaceTests {
    @Test(arguments: [false, true]) @MainActor func retiredEnqueueCannotCancelSuccessor(explicitCancel: Bool) async throws {
        let client = LateEnqueueClient(), settings = TestSettings(), tmp = try TempDirectory()
        let vm = VaultViewModel(client: client, preferences: settings.prefs)
        try #require(await vm.createVault(url: "https://example.com", token: "t", deviceName: "d", password: "p"))
        let tm = TransferManager(vault: vm, durableUploads: true)
        let file = tmp.url.appendingPathComponent("source"); try Data([1]).write(to: file)
        try await tm.beginUpload(parentID: VaultNode.rootID, specs: [
            .init(sourceURL: file, name: "first", size: 1), .init(sourceURL: file, name: "second", size: 1)])
        await client.first.wait(); await client.second.wait()
        let barrier = tm.durableEnqueueBarrier()
        let row = try #require(tm.rows.first { $0.name == "second" })
        if explicitCancel {
            tm.cancelItem(row.id)
            #expect(tm.rows.first { $0.id == row.id }?.status == .cancelling)
            tm.clearFinished()
            #expect(tm.rows.contains { $0.id == row.id })
        }
        vm.lock(); await vm.waitForClose()
        try #require(await vm.unlockWithPassword("p"))
        client.release.signal(); await barrier.value; await tm.drainWorker(); await tm.drainDurableQueue()
        let jobs = try await client.transferList(offset: 0, limit: 100)
        #expect(jobs.count == 2)
        #expect(jobs.allSatisfy { $0.state == .queued })
        #expect(client.cancelLeases.isEmpty)
        #expect(await tm.restoreDurableUploads() == 2)
        #expect(tm.rows.allSatisfy { $0.status == .paused })
    }

    @Test(arguments: [false, true]) @MainActor func queuedCancellationIsNonterminalUntilAcknowledged(fails: Bool) async throws {
        let client = LateEnqueueClient(), settings = TestSettings(), tmp = try TempDirectory()
        client.holdCancel = true; client.failCancel = fails
        let vm = VaultViewModel(client: client, preferences: settings.prefs)
        try #require(await vm.createVault(url: "https://example.com", token: "t", deviceName: "d", password: "p"))
        let lease = try vm.gate.acquire()
        let tm = TransferManager(vault: vm, durableUploads: true)
        let file = tmp.url.appendingPathComponent("source"); try Data([1]).write(to: file)
        try await tm.beginUpload(parentID: VaultNode.rootID, specs: [
            .init(sourceURL: file, name: "first", size: 1), .init(sourceURL: file, name: "second", size: 1)])
        await client.first.wait(); await client.second.wait()
        let row = try #require(tm.rows.first { $0.name == "second" })
        tm.cancelItem(row.id); tm.cancelItem(row.id)
        #expect(tm.rows.first { $0.id == row.id }?.status == .cancelling)
        tm.clearFinished(); #expect(tm.rows.contains { $0.id == row.id })
        client.release.signal(); await client.cancelEntered.wait()
        #expect(client.cancelLeases.allSatisfy { $0 === lease })
        #expect(tm.rows.first { $0.id == row.id }?.status == .cancelling)
        tm.clearFinished(); #expect(tm.rows.contains { $0.id == row.id })
        client.cancelRelease.signal(); await tm.drainWorker(); await tm.drainDurableQueue()
        try await eventually { tm.rows.first { $0.id == row.id }?.status == (fails ? .paused : .cancelled) }
        if fails { #expect(tm.rows.first { $0.id == row.id }?.errorMessage == SsyncClientError.network.message) }
        else {
            #expect(client.cancelLeases.count == 1)
            #expect(try await client.transferList(offset: 0, limit: 100).first { $0.name == "second" }?.state == .cancelled)
            tm.clearFinished(); await tm.drainDurableQueue()
            #expect(!tm.rows.contains { $0.id == row.id })
            #expect(tm.durableJobID(for: row.id) == nil)
            #expect(try await client.transferList(offset: 0, limit: 100).isEmpty)
        }
    }

    @Test @MainActor func serializedCancellationCannotBorrowSuccessorLease() async throws {
        let client = LateEnqueueClient(), settings = TestSettings(), tmp = try TempDirectory()
        client.holdCancel = true
        let vm = VaultViewModel(client: client, preferences: settings.prefs)
        try #require(await vm.createVault(url: "https://example.com", token: "t", deviceName: "d", password: "p"))
        let original = try vm.gate.acquire()
        let tm = TransferManager(vault: vm, durableUploads: true)
        let file = tmp.url.appendingPathComponent("source"); try Data([1]).write(to: file)
        try await tm.beginUpload(parentID: VaultNode.rootID, specs: [
            .init(sourceURL: file, name: "first", size: 1), .init(sourceURL: file, name: "second", size: 1)])
        await client.first.wait(); await client.second.wait()
        tm.cancelAll(); client.release.signal(); await client.cancelEntered.wait()
        await tm.drainWorker() // Both cancellation requests now reserved behind the held call.
        vm.lock(); await vm.waitForClose()
        try #require(await vm.unlockWithPassword("p"))
        client.cancelRelease.signal(); await tm.drainDurableQueue()
        #expect(client.cancelLeases.count == 1)
        #expect(client.cancelLeases.allSatisfy { $0 === original })
        #expect(try await client.transferList(offset: 0, limit: 100).allSatisfy { $0.state == .queued })
        #expect(tm.rows.isEmpty)
    }

    @Test func zeroMtimeStillRejectsChangedPinnedVersion() throws {
        let tmp = try TempDirectory(), file = tmp.url.appendingPathComponent("source")
        try Data([1]).write(to: file)
        let pin = try PinnedUploadSource.open(url: file, displayName: "source", mime: "")
        let sources = DurableUploadSources()
        sources.register(job: 1, pin: pin, request: .init(parentID: VaultNode.rootID, name: "source", size: 1, mtimeMs: 0))
        _ = try sources.open(job: 1)
        // Same size, replaced inode: the weaker dedup key cannot authorize this source.
        try Data([2]).write(to: file, options: .atomic)
        #expect(throws: SsyncClientError.io) { _ = try sources.open(job: 1) }
    }

    @Test @MainActor func focusABAThenFailedC() async throws {
        let client = FailedNavigationClient(), settings = TestSettings()
        let vm = VaultViewModel(client: client, preferences: settings.prefs)
        try #require(await vm.createVault(url: "https://example.com", token: "t", deviceName: "d", password: "p"))
        let a = try await client.createFolder(parentId: VaultNode.rootID, name: "A")
        let b = try await client.createFolder(parentId: VaultNode.rootID, name: "B")
        let c = try await client.createFolder(parentId: VaultNode.rootID, name: "C")
        let browser = VaultBrowserViewModel(vault: vm)
        #expect(await browser.openFolder(id: a.id))
        client.heldID = b.id; client.failedID = c.id
        let pendingB = Task { await browser.openFolder(id: b.id) }
        await client.entered.wait()
        let pendingA = Task { await browser.openFolder(id: a.id) }
        try await eventually { browser.currentFolder?.id == a.id }
        #expect(await browser.openFolder(id: c.id) == false)
        client.release.signal(); _ = await pendingB.value; _ = await pendingA.value
        #expect(browser.currentFolder?.id == a.id)
        #expect(try await client.activeFolder() == a.id)
    }

    @Test(arguments: [false, true]) @MainActor func readOnlyFailureDropsRetry(throwsError: Bool) async throws {
        let client: FakeVaultClient = throwsError ? ThrownReadOnlyClient() : FakeVaultClient()
        let settings = TestSettings(), tmp = try TempDirectory()
        let vm = VaultViewModel(client: client, preferences: settings.prefs)
        try #require(await vm.createVault(url: "https://example.com", token: "t", deviceName: "d", password: "p"))
        client.isReadOnlyToken = true
        let tm = TransferManager(vault: vm, durableUploads: true)
        let file = tmp.url.appendingPathComponent("source"); try Data([1]).write(to: file)
        try await tm.beginUpload(parentID: VaultNode.rootID, specs: [.init(sourceURL: file, name: "readonly", size: 1)])
        await tm.drainWorker()
        #expect(tm.rows.first?.status == .failed)
        #expect(tm.rows.first?.canRetry == false)
        #expect(vm.isReadOnlySession)
    }
}
