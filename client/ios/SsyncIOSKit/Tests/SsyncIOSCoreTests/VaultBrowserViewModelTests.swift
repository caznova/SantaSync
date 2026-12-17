import Foundation
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

private final class ScriptedPins: FakeVaultClient, @unchecked Sendable {
    private let mutex = NSLock()
    private var events: [String] = []
    private var failures: Int
    init(failures: Int) { self.failures = failures; super.init() }
    var history: [String] { mutex.withLock { events } }
    override func setSpaceReserve(bytes: UInt64) async throws { mutex.withLock { events.append("reserve \(bytes)") } }
    override func evictCache(bytesToFree: UInt64) async throws -> UInt64 {
        mutex.withLock { events.append("evict \(bytesToFree)") }; return 0
    }
    override func pinDownloadStep(maxBytes: UInt64) async throws -> PinProgress {
        try mutex.withLock {
            events.append("step \(maxBytes)")
            if failures > 0 { failures -= 1; throw SsyncClientError.noSpace }
            return PinProgress(done: true)
        }
    }
}
private final class LateSearch: FakeVaultClient, @unchecked Sendable {
    let gate = TestGate()
    override func search(query: String, offset: UInt32, limit: UInt32) async throws -> [VaultNode] {
        let results = try await super.search(query: query, offset: offset, limit: limit)
        await gate.enter(); return results
    }
}

@Suite @MainActor struct VaultBrowserViewModelTests {
    @Test func navigationListingSelectionAndSort() async throws {
        let settings = TestSettings(), fake = try await unlockedFake(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        #expect(await vault.unlockWithPassword("test-password"))
        let browser = VaultBrowserViewModel(vault: vault); browser.pageSize = 2
        await browser.openRoot(); #expect(browser.items.count == 2); #expect(browser.hasMore); #expect(!browser.canGoUp)
        let firstIDs = Set(browser.items.map(\.id)); await browser.loadMore(); #expect(browser.items.count == 4); #expect(!browser.hasMore)
        browser.setSelection(firstIDs); #expect(Set(browser.selectedNodes.map(\.id)) == firstIDs)
        browser.toggleSelection("sample-notes"); #expect(browser.selectedIDs.count == 3); browser.clearSelection()
        browser.setSort(.size, descending: true); await browser.reload(); #expect(browser.items.first?.kind == .dir)
        browser.setViewMode(grid: true); #expect(settings.prefs.viewMode == "grid"); #expect(settings.prefs.sortKeyValue == .size)
        await browser.openFolder(id: "sample-photos"); #expect(browser.ancestors.map(\.name) == ["รูปภาพ"]); #expect(browser.currentFolderName == "รูปภาพ")
        #expect(browser.items.first?.name == "ทะเล.jpg"); #expect(browser.canGoUp)
        await browser.goUp(); #expect(browser.currentFolder == nil); #expect(browser.currentFolderName == "Vault")
    }
    @Test func crudRejectsCyclesAndDestinationCollisions() async throws {
        let settings = TestSettings(), fake = try await unlockedFake(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        #expect(await vault.unlockWithPassword("test-password"))
        let browser = VaultBrowserViewModel(vault: vault); await browser.openRoot()
        #expect(await browser.createFolder(named: "..") == nil)
        let folder = try #require(await browser.createFolder(named: "new"))
        #expect(await !browser.renameNode(folder, to: "Documents")); #expect(await browser.renameNode(folder, to: "renamed"))
        await browser.openFolder(id: folder.id)
        let sub = try #require(await browser.createFolder(named: "Documents"))
        #expect(await !browser.moveNodes([folder.id], to: folder.id)); #expect(await !browser.moveNodes([folder.id], to: sub.id))
        #expect(await !browser.moveNodes([sub.id], to: VaultNode.rootID))
        #expect(await browser.moveNodes([sub.id], to: "sample-photos")); #expect(browser.items.isEmpty)
        await browser.openFolder(id: "sample-photos"); #expect(browser.containsItem(sub.id))
        browser.select(sub.id); #expect(await browser.deleteNodes([sub.id])); #expect(!browser.containsItem(sub.id)); #expect(browser.selectedIDs.isEmpty)
    }
    @Test func debounceShowInFolderAndSynchronousWipe() async throws {
        let settings = TestSettings(), fake = try await unlockedFake(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        #expect(await vault.unlockWithPassword("test-password"))
        let browser = VaultBrowserViewModel(vault: vault)
        browser.searchDebounceNanos = 5_000_000; browser.search("notes"); browser.search("ทะเล")
        #expect(browser.isSearching); try await eventually { !browser.isSearching }
        let photo = try #require(browser.searchResults.first); #expect(photo.id == "sample-photo1")
        await browser.showInFolder(photo); #expect(browser.currentFolder?.id == photo.parentID); #expect(browser.selectedIDs == [photo.id])
        browser.setActivePreview(photo); await browser.setPinned(photo, pinned: true); #expect(browser.pins.map(\.id) == [photo.id])
        await browser.refreshStorageStats(); await browser.loadFolderStats(for: photo.parentID)
        #expect(browser.folderStats?.fileCount == 1); #expect(browser.storageStats != nil)
        let gen = browser.lockGeneration; vault.lock()
        #expect(browser.lockGeneration != gen); #expect(browser.searchQuery.isEmpty); #expect(browser.searchResults.isEmpty)
        #expect(browser.items.isEmpty); #expect(browser.ancestors.isEmpty); #expect(browser.selectedIDs.isEmpty)
        #expect(browser.activePreview == nil); #expect(browser.pins.isEmpty); #expect(browser.storageStats == nil); #expect(browser.folderStats == nil)
    }
    @Test func lateSuccessfulReplyAfterLockIsDropped() async throws {
        let settings = TestSettings(), fake = LateSearch(); _ = try await unlockedFake(fake)
        let vault = VaultViewModel(client: fake, preferences: settings.prefs), browser = VaultBrowserViewModel(vault: vault)
        #expect(await vault.unlockWithPassword("test-password"))
        let task = Task { await browser.performSearchNow("notes") }
        await fake.gate.waitForEntry(); vault.lock(); await fake.gate.release(); await task.value
        #expect(browser.searchResults.isEmpty); #expect(browser.searchQuery.isEmpty); #expect(!browser.isSearching); #expect(browser.lastError == nil)
    }
    @Test func thumbnailLRUEvictsByRecencyAndBytes() async throws {
        var cache = ThumbnailCache()
        let pixel = try TestImages.bitmap(1)
        for i in 0..<200 { cache["\(i)"] = pixel }; _ = cache["0"]; cache["new"] = pixel
        #expect(cache.count == 200); let eldest = cache["1"], touched = cache["0"]; #expect(eldest == nil); #expect(touched != nil)
        let large = try TestImages.bitmap(1024, height: 1024)
        for i in 0..<9 { cache["large\(i)"] = large }; #expect(cache.count == 8); #expect(cache.totalBytes == 32 << 20)
        cache["large1"] = pixel; #expect(cache.totalBytes == (28 << 20) + pixel.bytesPerRow); cache.removeAll(); #expect(cache.totalBytes == 0)
        let fake = try await unlockedFake(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        #expect(await vault.unlockWithPassword("test-password"))
        let browser = VaultBrowserViewModel(vault: vault)
        let node = VaultNode(id: "thumb", parentID: VaultNode.rootID, name: "photo.jpg", displayName: "photo.jpg", kind: .file, hasThumb: true)
        fake.insertNode(node, content: Data([9])); await browser.loadThumbnail(for: node); #expect(browser.thumbnail(for: node.id) != nil)
        vault.lock(); #expect(browser.thumbnailCacheCount == 0); #expect(browser.thumbnailCacheBytes == 0)
    }
    @Test(arguments: [1, 2]) func noSpaceEvictsOnceThenRetries(_ failures: Int) async throws {
        let fake = ScriptedPins(failures: failures), settings = TestSettings(); _ = try await unlockedFake(fake)
        settings.prefs.spaceReserveBytes = 123
        let vault = VaultViewModel(client: fake, preferences: settings.prefs, volumeSpace: { _ in 23 }), browser = VaultBrowserViewModel(vault: vault, monitor: AlwaysWiFiMonitor())
        #expect(await vault.unlockWithPassword("test-password"))
        await browser.downloadPinsNow()
        let step = "step \(32 << 20)"
        #expect(fake.history == ["reserve 123", "reserve 123", step, "evict \((16 << 20) + 100)", step]); #expect(!browser.isDownloadingPins)
        if failures == 1 { #expect(browser.pinDownloadProgress?.done == true) }
        else { #expect(browser.lastError == SsyncClientError.noSpace.message); #expect(browser.pinDownloadProgress == nil) }
    }
    @Test func wifiOnlyGuard() async throws {
        let fake = ScriptedPins(failures: 0), settings = TestSettings(); _ = try await unlockedFake(fake)
        let browser = VaultBrowserViewModel(vault: VaultViewModel(client: fake, preferences: settings.prefs), monitor: NeverWiFiMonitor())
        #expect(await browser.vault.unlockWithPassword("test-password"))
        await browser.downloadPinsNow(); #expect(fake.history.allSatisfy { !$0.hasPrefix("step") }); #expect(browser.lastError?.contains("Wi-Fi") == true)
        let notifications = TestValue(0)
        withObservationTracking { _ = browser.wifiOnlyPins } onChange: { notifications.update { $0 += 1 } }
        browser.setWifiOnlyPins(false); #expect(notifications.value == 1); #expect(!settings.prefs.wifiOnlyPins)
        await browser.downloadPinsNow(); #expect(browser.pinDownloadProgress?.done == true)
        settings.prefs.wifiOnlyPins = true; #expect(browser.wifiOnlyPins)
        await browser.downloadPinsNow(); #expect(browser.pinRunFailureKey == "wifi")
    }
}
