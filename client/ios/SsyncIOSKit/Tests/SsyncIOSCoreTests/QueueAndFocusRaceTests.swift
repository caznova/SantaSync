import Foundation
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

private final class EnqueueBoundary: FakeVaultClient, @unchecked Sendable {
    let first = TestSignal(), second = TestSignal(), release = TestSignal()
    override func transferEnqueue(request: UploadRequest) async throws -> UInt64 {
        let id = try await super.transferEnqueue(request: request)
        if request.name == "first" { first.signal() } else { second.signal() }
        await release.wait()
        // Models the real enqueue task's next cancellation-aware BlockingIO call
        // (exportSessionKey / receipt bind) after Core already committed the ID.
        try Task.checkCancellation()
        return id
    }
}
private final class FocusBoundary: FakeVaultClient, @unchecked Sendable {
    let entered = TestSignal(), release = TestSignal()
    var heldID: String?
    override func setActiveFolder(_ folderID: String?) async throws {
        if folderID == heldID { entered.signal(); await release.wait() }
        try await super.setActiveFolder(folderID)
    }
}
@Suite(.serialized) struct QueueAndFocusRaceTests {
    @Test @MainActor func cancelledCommittedEnqueueMustNotRestore() async throws {
        let client = EnqueueBoundary(), settings = TestSettings(), tmp = try TempDirectory()
        let vm = VaultViewModel(client: client, preferences: settings.prefs)
        #expect(await vm.createVault(url: "https://example.com", token: "t", deviceName: "d", password: "p"))
        let tm = TransferManager(vault: vm, durableUploads: true)
        let file = tmp.url.appendingPathComponent("source"); try Data([1]).write(to: file)
        try await tm.beginUpload(parentID: VaultNode.rootID, specs: [
            .init(sourceURL: file, name: "first", size: 1), .init(sourceURL: file, name: "second", size: 1)])
        await client.first.wait(); await client.second.wait()
        let row = try #require(tm.rows.first { $0.name == "second" })
        tm.cancelItem(row.id); client.release.signal(); await tm.drainWorker()
        for _ in 0..<20 { await Task.yield() }
        let jobs = try await client.transferList(offset: 0, limit: 100)
        let cancelled = try #require(jobs.first { $0.name == "second" })
        print("PROBE cancelled row=\(tm.rows.first { $0.id == row.id }!.status) core=\(cancelled.state)")
        #expect(cancelled.state == .cancelled)
        tm.clearOnLock()
        let restored = await tm.restoreDurableUploads()
        print("PROBE restored=\(restored) names=\(tm.rows.map(\.name))")
        #expect(!tm.rows.contains { $0.name == "second" })
    }
    @Test @MainActor func lockWhileFocusIsInFlight() async throws {
        let client = FocusBoundary(), settings = TestSettings()
        let vm = VaultViewModel(client: client, preferences: settings.prefs)
        try #require(await vm.createVault(url: "https://example.com", token: "t", deviceName: "d", password: "p"))
        let b = try await client.createFolder(parentId: VaultNode.rootID, name: "B")
        let browser = VaultBrowserViewModel(vault: vm)
        client.heldID = b.id
        let pending = Task { await browser.openFolder(id: b.id) }
        await client.entered.wait(); vm.lock(); client.release.signal()
        #expect(await pending.value == false)
        await vm.waitForClose(); try #require(await vm.unlockWithPassword("p"))
        client.heldID = nil
        #expect(await browser.openFolder(id: VaultNode.rootID))
        #expect(try await client.activeFolder() == VaultNode.rootID)
    }
    @Test @MainActor func focusABAConvergesToVisibleFolder() async throws {
        let client = FocusBoundary(), settings = TestSettings()
        let vm = VaultViewModel(client: client, preferences: settings.prefs)
        #expect(await vm.createVault(url: "https://example.com", token: "t", deviceName: "d", password: "p"))
        let a = try await client.createFolder(parentId: VaultNode.rootID, name: "A")
        let b = try await client.createFolder(parentId: VaultNode.rootID, name: "B")
        let browser = VaultBrowserViewModel(vault: vm)
        #expect(await browser.openFolder(id: a.id))
        client.heldID = b.id
        let pending = Task { await browser.openFolder(id: b.id) }
        await client.entered.wait()
        let back = Task { await browser.openFolder(id: a.id) }
        try await eventually { browser.currentFolder?.id == a.id }
        client.release.signal(); _ = await pending.value
        #expect(await back.value)
        print("PROBE focus visible=\(String(describing: browser.currentFolder?.id)) native=\(String(describing: try await client.activeFolder()))")
        #expect(browser.currentFolder?.id == a.id)
        #expect(try await client.activeFolder() == a.id)
    }
}
