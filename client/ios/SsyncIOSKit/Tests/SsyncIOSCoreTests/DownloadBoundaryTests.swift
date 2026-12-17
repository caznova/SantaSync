import Foundation
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

private final class AdmissionClient: FakeVaultClient, @unchecked Sendable {
    let reserve = TestGate(), limits = TestGate(), stats = TestGate()
    let reads = TestValue(0), failReserve: Bool
    init(failReserve: Bool) { self.failReserve = failReserve; super.init() }
    override func setSpaceReserve(bytes: UInt64) async throws {
        await reserve.enter(); if failReserve { throw SsyncClientError.io }; try await super.setSpaceReserve(bytes: bytes)
    }
    override func setTransferLimits(maxUploadBps: UInt64, maxDownloadBps: UInt64) async throws {
        await limits.enter(); try await super.setTransferLimits(maxUploadBps: maxUploadBps, maxDownloadBps: maxDownloadBps)
    }
    override func serverStats() async throws -> ServerInfo { await stats.enter(); return try await super.serverStats() }
    override func thumbnail(id: String) async throws -> Data? { reads.update { $0 += 1 }; return try await super.thumbnail(id: id) }
}

private final class SpaceLimitedExport: FakeVaultClient, @unchecked Sendable {
    let evictions = TestValue<[UInt64]>([]), attempts = TestValue(0), needsFetch: Bool
    init(needsFetch: Bool) { self.needsFetch = needsFetch; super.init() }
    override func openSnapshot(id: String) async throws -> VaultSnapshot {
        attempts.update { $0 += 1 }; if needsFetch && evictions.value.isEmpty { throw SsyncClientError.noSpace }
        return try await super.openSnapshot(id: id)
    }
    override func evictCache(bytesToFree: UInt64) async throws -> UInt64 {
        evictions.update { $0.append(bytesToFree) }; return bytesToFree
    }
}

private final class ChangingPins: FakeVaultClient, @unchecked Sendable {
    let heldPage = TestGate(), offsets = TestValue<[UInt32]>([]), counts = TestValue<[UInt64]>([])
    let holdAt: UInt32
    init(holdAt: UInt32 = 199) { self.holdAt = holdAt; super.init() }
    override func listPins(offset: UInt32, limit: UInt32) async throws -> [PinInfo] {
        let page = try await super.listPins(offset: offset, limit: limit)
        offsets.update { $0.append(offset) }; if offset == holdAt { await heldPage.enter() }; return page
    }
    override func pinCount() async throws -> UInt64 {
        let count = try await super.pinCount(); counts.update { $0.append(count) }; return count
    }
}

private final class LateStorageStats: FakeVaultClient, @unchecked Sendable {
    let emptyStats = TestGate()
    override func storageStats() async throws -> StorageStats {
        let result = try await super.storageStats()
        if result.pinnedBytes == 0 { await emptyStats.enter() }; return result
    }
}

private final class PartlyFailedPins: FakeVaultClient, @unchecked Sendable {
    let steps = TestValue(0), repeatedBytes: UInt64
    init(repeatedBytes: UInt64) { self.repeatedBytes = repeatedBytes; super.init() }
    override func pinDownloadStep(maxBytes: UInt64) async throws -> PinProgress {
        steps.update { $0 += 1 }
        switch steps.value {
        case 1: return PinProgress(downloadedBytes: 100, storedBytes: 50, remainingBytes: 200, remainingFiles: 2, failedFiles: 1)
        case 2: return PinProgress(downloadedBytes: 100, storedBytes: 50, remainingBytes: 100, remainingFiles: 1, failedFiles: 1)
        case 3: return PinProgress(downloadedBytes: repeatedBytes, remainingBytes: 100, remainingFiles: 1, failedFiles: 1)
        default: throw SsyncClientError.internalError // bounded tripwire against an infinite retry regression
        }
    }
}

private final class MissingOnlyPins: FakeVaultClient, @unchecked Sendable {
    let steps = TestValue(0)
    override func pinDownloadStep(maxBytes: UInt64) async throws -> PinProgress {
        steps.update { $0 += 1 }
        switch steps.value {
        case 1: return PinProgress(downloadedBytes: 74, storedBytes: 0, remainingBytes: 10, remainingFiles: 1, failedFiles: 1)
        default: throw SsyncClientError.internalError // bounded tripwire against an infinite retry regression
        }
    }
}

private final class FailureCappedPins: FakeVaultClient, @unchecked Sendable {
    let steps = TestValue(0)
    override func pinDownloadStep(maxBytes: UInt64) async throws -> PinProgress {
        steps.update { $0 += 1 }
        switch steps.value {
        case 1: return PinProgress(downloadedBytes: 37, storedBytes: 0, remainingBytes: 65, remainingFiles: 305, failedFiles: 256)
        case 2: return PinProgress(downloadedBytes: 40, storedBytes: 30, remainingBytes: 62, remainingFiles: 300, failedFiles: 44)
        case 3: return PinProgress(downloadedBytes: 37, storedBytes: 0, remainingBytes: 62, remainingFiles: 300, failedFiles: 256)
        default: throw SsyncClientError.internalError // bounded tripwire against an infinite retry regression
        }
    }
}

private final class MultiStepPins: FakeVaultClient, @unchecked Sendable {
    let steps = TestValue(0), second = TestGate(), third = TestGate(), fourth = TestGate()
    override func pinDownloadStep(maxBytes: UInt64) async throws -> PinProgress {
        steps.update { $0 += 1 }
        switch steps.value {
        case 1: return PinProgress(downloadedBytes: 100, storedBytes: 50, remainingBytes: 500, remainingFiles: 4, failedFiles: 1)
        case 2: await second.enter(); return PinProgress(downloadedBytes: 320, storedBytes: 200, remainingBytes: 300, remainingFiles: 3)
        case 3: await third.enter(); return PinProgress(downloadedBytes: 360, storedBytes: 300, remainingBytes: 0, remainingFiles: 1)
        case 4: await fourth.enter(); return PinProgress(downloadedBytes: 80, done: true)
        default: return PinProgress(done: true)
        }
    }
}

private final class RecordingQueue: OperationQueue, @unchecked Sendable {
    let submissions = TestValue(0), holdNext = TestValue<Operation?>(nil)
    override func addOperation(_ op: Operation) {
        holdNext.update { if let dependency = $0 { op.addDependency(dependency); $0 = nil } }
        super.addOperation(op); submissions.update { $0 += 1 }
    }
}

/// Suspend the real dispatch adapter between enqueue and admission; no timing assumptions
/// about when a fake async method happens to hop off the actor.
private final class QueuedDownloads: FakeVaultClient, NativeDownloadClient, @unchecked Sendable {
    let queue: RecordingQueue
    let downloadWorker: BlockingIO
    let reserves = TestValue<[UInt64]>([]), evictions = TestValue<[UInt64]>([]), steps = TestValue(0)
    enum Pause { case none, beforeStep, beforeEviction }
    let pauseAt: Pause
    init(_ pauseAt: Pause) {
        self.pauseAt = pauseAt
        let queue = RecordingQueue(); self.queue = queue
        downloadWorker = BlockingIO("download-test", width: 1, queue: queue); super.init()
    }
    func nativeReserve(_ bytes: UInt64) throws {
        reserves.update { $0.append(bytes) }; if pauseAt == .beforeStep { queue.isSuspended = true }
    }
    func nativePinStep(_ bytes: UInt64) throws -> PinProgress {
        steps.update { $0 += 1 }
        if pauseAt == .beforeEviction && steps.value == 1 { queue.isSuspended = true; throw SsyncClientError.noSpace }
        return PinProgress(done: true)
    }
    func nativeEvict(_ bytes: UInt64) throws -> UInt64 { evictions.update { $0.append(bytes) }; return bytes }
}

private struct LiveNetwork: NetworkPathMonitor {
    let wifi = TestValue(true)
    var isWiFi: Bool { wifi.value }
}

private final class MutatingPinPages: FakeVaultClient, @unchecked Sendable {
    enum Mutation: CaseIterable { case membership, reorder, boundary, tail }
    let mutation: Mutation, persistent: Bool, changes = TestValue(0)
    init(_ mutation: Mutation, persistent: Bool) { self.mutation = mutation; self.persistent = persistent; super.init() }
    override func pinCount() async throws -> UInt64 { mutation == .tail ? 1003 : 6 }
    override func storageStats() async throws -> StorageStats { StorageStats(pinnedBytes: 42) }
    var ids: [String] {
        let original = mutation == .tail ? (0..<1003).map(String.init) : ["a", "b", "c", "d", "e", "f"]
        guard !changes.value.isMultiple(of: 2) else { return original }
        switch mutation {
        case .membership: return ["x", "b", "c", "d", "e", "f"]
        case .reorder: return ["b", "a", "c", "d", "e", "f"]
        case .boundary: return ["a", "b", "c", "e", "d", "f"]
        case .tail: return original.dropLast() + ["replacement"]
        }
    }
    override func listPins(offset: UInt32, limit: UInt32) async throws -> [PinInfo] {
        if offset == (mutation == .membership || mutation == .reorder ? 1 : 3), persistent || changes.value == 0 { changes.update { $0 += 1 } }
        return ids.dropFirst(Int(offset)).prefix(Int(limit)).map {
            PinInfo(node: VaultNode(id: $0, parentID: VaultNode.rootID, name: $0, displayName: $0, kind: .dir), localBytes: 42)
        }
    }
}

@Suite @MainActor struct DownloadBoundaryTests {
    @Test func progressAndPartialFailureBelongToWholeRun() async throws {
        let fake = MultiStepPins(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let browser = VaultBrowserViewModel(vault: vault, monitor: AlwaysWiFiMonitor()), run = Task { await browser.downloadPinsNow() }
        await fake.second.waitForEntry()
        #expect(browser.pinRunBaselineRemainingBytes == 500); #expect(browser.pinRunTotalReceivedBytes == 100)
        #expect(browser.pinRunLogicalProgress == 0)
        #expect(browser.pinRunRemainingBytes == 500); #expect(browser.pinRunRemainingFiles == 4)
        await fake.second.release(); await fake.third.waitForEntry()
        #expect(browser.pinRunInitialRemainingBytes == 500); #expect(browser.pinRunDownloadedBytes == 200)
        #expect(browser.pinRunTotalReceivedBytes == 420); #expect(browser.pinRunLogicalProgress == 0.4)
        #expect(browser.pinRunRemainingBytes == 300); #expect(browser.pinRunRemainingFiles == 3)
        #expect(browser.pinRunFailureMessage != nil)
        await fake.third.release(); await fake.fourth.waitForEntry()
        #expect(browser.pinRunRemainingBytes == 0); #expect(browser.pinRunRemainingFiles == 1)
        #expect(browser.pinRunLogicalProgress == nil); #expect(browser.pinRunTotalReceivedBytes == 780)
        await fake.fourth.release(); await run.value
        #expect(browser.pinDownloadProgress?.done == true); #expect(browser.pinRunLogicalProgress == 1)
        #expect(browser.pinRunTotalReceivedBytes == 860)
        #expect(browser.pinRunRemainingBytes == 0); #expect(browser.pinRunRemainingFiles == 0); #expect(browser.pinRunFailureKey != nil)
        await browser.downloadPinsNow(); #expect(browser.pinRunTotalReceivedBytes == 0)
        #expect(browser.pinRunBaselineRemainingBytes == nil); #expect(browser.pinRunFailureMessage == nil)
    }

    @Test func olderQueuedReserveCannotLowerSettingsFloor() async throws {
        let fake = QueuedDownloads(.none), settings = TestSettings()
        settings.prefs.spaceReserveBytes = 100
        let vault = VaultViewModel(client: fake, preferences: settings.prefs), browser = VaultBrowserViewModel(vault: vault)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let node = try await fake.getNode(id: "sample-photo1")
        let barrier = BlockOperation(); fake.queue.holdNext.update { $0 = barrier }
        let old = Task { await browser.loadThumbnail(for: node) }
        try await eventually { fake.queue.submissions.value == 1 }
        await browser.setSpaceReserve(500)
        #expect(fake.reserves.value == [500]); barrier.start(); await old.value
        #expect(fake.reserves.value == [500]); #expect(browser.thumbnail(for: node) != nil)
    }

    enum BlockReason: CaseIterable { case stop, wifiSetting, path }
    @Test(arguments: BlockReason.allCases, [false, true]) func queuedPinWorkChecksLivePermit(_ reason: BlockReason, eviction: Bool) async throws {
        let fake = QueuedDownloads(eviction ? .beforeEviction : .beforeStep), settings = TestSettings(), monitor = LiveNetwork()
        let vault = VaultViewModel(client: fake, preferences: settings.prefs), browser = VaultBrowserViewModel(vault: vault, monitor: monitor)
        browser.setWifiOnlyPins(reason != .wifiSetting); monitor.wifi.update { $0 = reason != .wifiSetting }
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let run = Task { await browser.downloadPinsNow() }; defer { fake.queue.isSuspended = false }
        try await eventually { fake.queue.submissions.value == (eviction ? 3 : 2) }
        switch reason {
        case .stop: browser.stopPinDownload()
        case .wifiSetting: browser.setWifiOnlyPins(true); #expect(browser.wifiOnlyPins && settings.prefs.wifiOnlyPins)
        case .path: monitor.wifi.update { $0 = false }
        }
        fake.queue.isSuspended = false; await run.value
        #expect(fake.evictions.value.isEmpty); #expect(fake.steps.value == (eviction ? 1 : 0)); #expect(!browser.isDownloadingPins)
    }

    @Test func queuedEvictionRemeasuresRaisedReserve() async throws {
        let fake = QueuedDownloads(.beforeEviction), settings = TestSettings(), probes = TestValue(0)
        settings.prefs.spaceReserveBytes = 100
        let vault = VaultViewModel(client: fake, preferences: settings.prefs, volumeSpace: { _ in probes.update { $0 += 1 }; return UInt64(10 * probes.value) })
        let browser = VaultBrowserViewModel(vault: vault, monitor: AlwaysWiFiMonitor())
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let run = Task { await browser.downloadPinsNow() }; defer { fake.queue.isSuspended = false }
        try await eventually { fake.queue.submissions.value == 3 }
        let raise = Task { await browser.setSpaceReserve(500) }
        try await eventually { fake.queue.submissions.value == 4 }
        fake.queue.isSuspended = false; await raise.value; await run.value
        #expect(probes.value == 2); #expect(fake.evictions.value == [DownloadGuard.evictTarget(deficit: 480)])
        #expect(fake.steps.value == 2)
    }

    @Test(arguments: MutatingPinPages.Mutation.allCases, [false, true]) fileprivate func equalCountMutation(_ mutation: MutatingPinPages.Mutation, persistent: Bool) async throws {
        let fake = MutatingPinPages(mutation, persistent: persistent), settings = TestSettings()
        let vault = VaultViewModel(client: fake, preferences: settings.prefs), browser = VaultBrowserViewModel(vault: vault)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        browser.pinPageSize = mutation == .tail ? 1000 : 2; await browser.listPins()
        #expect(browser.pinInventoryMayBeStale == persistent); #expect(fake.changes.value == (persistent ? 3 : 1))
        #expect(browser.pins.map(\.id) == (persistent ? [] : fake.ids)); #expect(browser.authoritativePinnedBytes == 42)
    }

    @Test(arguments: [false, true]) func admissionWaitsForReserveAndLimitsButNotStats(failReserve: Bool) async throws {
        let fake = AdmissionClient(failReserve: failReserve), settings = TestSettings()
        settings.prefs.maxUploadBps = 7; settings.prefs.maxDownloadBps = 11
        let vault = VaultViewModel(client: fake, preferences: settings.prefs), browser = VaultBrowserViewModel(vault: vault)
        let node = try #require(FakeVaultClient.seedSampleNodes().last { $0.hasThumb })
        let auth = Task { await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p") }
        await fake.reserve.waitForEntry(); #expect(vault.gate.lease == nil); #expect(vault.screen != .unlocked)
        await browser.loadThumbnail(for: node); #expect(fake.reads.value == 0); await fake.reserve.release()
        if failReserve {
            #expect(await !auth.value); await vault.waitForClose(); #expect(vault.currentError == SsyncClientError.io.message)
            #expect(await fake.state() == .locked); #expect(vault.gate.lease == nil); #expect(fake.reads.value == 0); return
        }
        await fake.limits.waitForEntry(); #expect(vault.gate.lease == nil); #expect(vault.screen != .unlocked)
        await browser.loadThumbnail(for: node); #expect(fake.reads.value == 0); await fake.limits.release()
        await fake.stats.waitForEntry(); #expect(vault.screen == .unlocked)
        #expect(fake.recordedTransferLimits.upload == 7); #expect(fake.recordedTransferLimits.download == 11)
        await browser.loadThumbnail(for: node); #expect(fake.reads.value == 1)
        await fake.stats.release(); #expect(await auth.value)
    }

    @Test(arguments: [UInt64(0), 200, 512, 2048], [false, true])
    func exportEvictsMeasuredDeficitOnlyOnMiss(freeMiB: UInt64, miss: Bool) async throws {
        let fake = SpaceLimitedExport(needsFetch: miss), settings = TestSettings(), dir = try TempDirectory()
        let reserve: UInt64 = 512 << 20, free = freeMiB << 20, probes = TestValue(0)
        settings.prefs.spaceReserveBytes = reserve
        let vault = VaultViewModel(client: fake, preferences: settings.prefs, volumeSpace: { _ in probes.update { $0 += 1 }; return free })
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let manager = TransferManager(vault: vault), node = try await fake.getNode(id: "sample-notes")
        await manager.exportNodes([node], to: dir.url)
        #expect(manager.items.first?.status == .finished); #expect(try Data(contentsOf: dir.url.appendingPathComponent(node.name)) == fake.content(for: node.id))
        let expected = (reserve > free ? reserve - free : 0) + (16 << 20)
        #expect(fake.evictions.value == (miss ? [expected] : [])); #expect(probes.value == (miss ? 1 : 0)); #expect(fake.attempts.value == (miss ? 2 : 1))
    }

    @Test func singlePageInventoryResamplesStatsEvenAtEqualCount() async throws {
        let fake = ChangingPins(holdAt: 0), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let browser = VaultBrowserViewModel(vault: vault), notes = try await fake.getNode(id: "sample-notes")
        try await fake.setPinned(id: notes.id, pinned: true)
        let run = Task { await browser.listPins() }
        await fake.heldPage.waitForEntry()
        try await fake.setPinned(id: notes.id, pinned: false)
        let replacement = try await fake.getNode(id: "sample-photo1")
        try #require(notes.size != replacement.size)
        try await fake.setPinned(id: replacement.id, pinned: true)
        await fake.heldPage.release(); await run.value
        #expect(fake.counts.value == [1, 1, 1, 1]); #expect(fake.offsets.value == [0, 0])
        #expect(browser.pins.map(\.id) == [replacement.id]); #expect(browser.authoritativePinnedBytes == replacement.size)
        #expect(!browser.pinInventoryMayBeStale)
    }

    @Test(arguments: [false, true]) func inventoryRestartsIfCountChangesMidPage(changeCount: Bool) async throws {
        let fake = ChangingPins(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        var expected = Set<String>()
        for n in 0..<402 {
            let id = "pin-\(n)"; expected.insert(id)
            fake.insertNode(VaultNode(id: id, parentID: VaultNode.rootID, name: id, displayName: id, kind: .file), content: Data([1]))
            try await fake.setPinned(id: id, pinned: true)
        }
        let browser = VaultBrowserViewModel(vault: vault); browser.pinPageSize = 200
        let task = Task { await browser.listPins() }
        await fake.heldPage.waitForEntry(); #expect(browser.pins.isEmpty)
        if changeCount { try await fake.setPinned(id: "pin-0", pinned: false); expected.remove("pin-0") }
        await fake.heldPage.release(); await task.value
        #expect(fake.offsets.value == (changeCount ? [0, 199, 399, 0, 199, 399, 0, 201] : [0, 199, 399, 0, 202]))
        #expect(fake.counts.value.first == 402); #expect(fake.counts.value.last == UInt64(expected.count))
        #expect(Set(browser.pins.map(\.id)) == expected); #expect(browser.pins.count == expected.count); #expect(browser.storageStats != nil)
    }

    @Test func lateInventoryStatsCannotReplaceNewerPinnedTotals() async throws {
        let fake = LateStorageStats(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let browser = VaultBrowserViewModel(vault: vault), node = try await fake.getNode(id: "sample-notes")
        let old = Task { await browser.listPins() }; await fake.emptyStats.waitForEntry()
        await browser.setPinned(node, pinned: true); await fake.emptyStats.release(); await old.value
        #expect(browser.pins.map(\.id) == [node.id]); #expect(browser.storageStats?.pinnedBytes == node.size)
    }

    @Test(arguments: [UInt64(0), 1]) func onlyPermanentFailureRemains(repeatedBytes: UInt64) async throws {
        let fake = PartlyFailedPins(repeatedBytes: repeatedBytes), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        for id in ["sample-notes", "sample-budget"] { try await fake.setPinned(id: id, pinned: true) }
        let browser = VaultBrowserViewModel(vault: vault, monitor: AlwaysWiFiMonitor()); await browser.downloadPinsNow()
        #expect(fake.steps.value == 3); #expect(!browser.isDownloadingPins); #expect(browser.pinDownloadProgress?.done == false)
        #expect(browser.pinDownloadProgress?.remainingFiles == 1); #expect(browser.lastError?.contains("could not be downloaded") == true)
        #expect(browser.pins.count == 2); #expect(browser.storageStats != nil)
        #expect(browser.pinRunInitialRemainingBytes == 200); #expect(browser.pinRunTotalReceivedBytes == 200 + repeatedBytes)
        #expect(browser.pinRunLogicalProgress == 0.5)
        #expect(browser.pinRunRemainingBytes == 100); #expect(browser.pinRunRemainingFiles == 1)
        #expect(browser.pinRunFailureKey == "partial"); await browser.listPins()
        #expect(browser.pinRunFailureMessage?.contains("could not be downloaded") == true)
        browser.dismissPinRunFailure(); #expect(browser.pinRunFailureKey == nil); #expect(browser.pinRunFailureMessage == nil)
    }

    @Test func missingOnlyRunStopsAfterOneStep() async throws {
        let fake = MissingOnlyPins(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let browser = VaultBrowserViewModel(vault: vault, monitor: AlwaysWiFiMonitor()); await browser.downloadPinsNow()
        #expect(fake.steps.value == 1)
        #expect(browser.pinRunTotalReceivedBytes == 74)
        #expect(browser.pinRunRemainingBytes == 10); #expect(browser.pinRunRemainingFiles == 1)
        #expect(browser.pinRunFailureKey == "partial")
    }

    @Test func failureCappedStepStillDownloadsUntriedWork() async throws {
        let fake = FailureCappedPins(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let browser = VaultBrowserViewModel(vault: vault, monitor: AlwaysWiFiMonitor()); await browser.downloadPinsNow()
        #expect(fake.steps.value == 3)
        #expect(browser.pinRunTotalReceivedBytes == 37 + 40 + 37)
        #expect(browser.pinRunRemainingBytes == 62); #expect(browser.pinRunRemainingFiles == 300)
        #expect(browser.pinRunFailureKey == "partial")
    }
}
