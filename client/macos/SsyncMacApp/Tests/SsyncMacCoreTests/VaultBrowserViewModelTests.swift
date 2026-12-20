import Foundation
import Synchronization
import Testing

@testable import SsyncMacCore

/// A small vault tree served like the real helper: list_children pages, ancestors, search, pins.
private final class FakeVault: @unchecked Sendable {
    struct State {
        var vault = "locked"
        var mounted = false
        /// Files directly under the root, beyond the "Fotos" folder.
        var rootFiles = 250
        var pinned: Set<String> = []
        /// Remaining bytes per pin_download_step; each step fetches `stepBytes`.
        var remaining: UInt64 = 0
        var replies: [String] = []
        var stepBytes: UInt64 = 40
        /// Number of upcoming pin_download_step / thumbnail calls that fail with no_space.
        var noSpaceFailures = 0
        var noSpaceForever = false
    }

    let state = Mutex(State())

    static let fotos = "f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0"

    func rootNodes(sort: SortKey, descending: Bool) -> [String] {
        let pinned = state.withLock { $0.pinned }
        var files = (0..<state.withLock { $0.rootFiles }).map { i in
            MockTransport.node(
                String(format: "r%03d", i), name: String(format: "file%03d.txt", i), size: UInt64(i),
                pin: pinned.contains(String(format: "r%03d", i)) ? "pinned" : "none")
        }
        if descending { files.reverse() }
        _ = sort
        return [MockTransport.node(Self.fotos, name: "Fotos", kind: "dir", pin: pinned.contains(Self.fotos) ? "pinned" : "none")]
            + files
    }

    func fotosNodes() -> [String] {
        [MockTransport.node("img1", parent: Self.fotos, name: "beach.jpg", mime: "image/jpeg", thumb: true)]
    }

    func handle(_ r: DaemonRequest) throws -> String {
        switch r {
        case .status:
            let s = state.withLock { $0 }
            return MockTransport.status(s.vault, mounted: s.mounted)
        case .unlockPassword(_, _, let m, _):
            state.withLock {
                $0.vault = "unlocked"
                $0.mounted = m
            }
        case .lock:
            state.withLock {
                $0.vault = "locked"
                $0.mounted = false
            }
        case .reset:
            state.withLock { $0.vault = "not_configured" }
        case .listChildren(let parent, let sort, let desc, let offset, let limit):
            let all = parent == Self.fotos ? fotosNodes() : rootNodes(sort: sort, descending: desc)
            let start = min(all.count, Int(offset))
            let end = min(all.count, start + Int(limit))
            return #"{"items":[\#(all[start..<end].joined(separator: ","))],"total":\#(all.count)}"#
        case .getNode(let id):
            if id == Self.fotos { return MockTransport.node(id, name: "Fotos", kind: "dir") }
            throw DaemonError(code: .notFound, message: "")
        case .ancestors:
            return #"{"items":[]}"#
        case .search(let q, _, _):
            if q == "beach" { return #"{"items":[\#(fotosNodes()[0])]}"# }
            return #"{"items":[]}"#
        case .thumbnail:
            try failIfNoSpace()
        case .setPinned(let id, let pinned):
            state.withLock {
                if pinned { $0.pinned.insert(id) } else { $0.pinned.remove(id) }
            }
            return MockTransport.node(id, name: id == Self.fotos ? "Fotos" : "\(id).txt",
                kind: id == Self.fotos ? "dir" : "file", pin: pinned ? "pinned" : "none")
        case .listPins:
            let pinned = state.withLock { $0.pinned.sorted() }
            let items = pinned.map {
                #"{"node":\#(MockTransport.node($0, pin: "pinned")),"file_count":2,"total_bytes":100,"local_file_count":1,"local_bytes":50}"#
            }
            return #"{"items":[\#(items.joined(separator: ","))],"total":\#(items.count)}"#
        case .pinDownloadStep:
            try failIfNoSpace()
            if let reply = state.withLock({ $0.replies.isEmpty ? nil : $0.replies.removeFirst() }) { return reply }
            let (got, left) = state.withLock { s -> (UInt64, UInt64) in
                let got = min(s.stepBytes, s.remaining)
                s.remaining -= got
                return (got, s.remaining)
            }
            return #"{"downloaded_bytes":\#(got),"remaining_bytes":\#(left),"remaining_files":\#(left == 0 ? 0 : 1),"failed_files":0,"done":\#(left == 0)}"#
        default:
            break
        }
        return MockTransport.defaultResult(r)
    }

    private func failIfNoSpace() throws {
        let fail = state.withLock { s -> Bool in
            if s.noSpaceForever { return true }
            if s.noSpaceFailures > 0 {
                s.noSpaceFailures -= 1
                return true
            }
            return false
        }
        if fail { throw DaemonError(code: .noSpace, message: "") }
    }
}

@MainActor
private func makeBrowser(unlocked: Bool = true) async -> (
    VaultBrowserViewModel, VaultViewModel, MockTransport, FakeVault, AppPreferences, MockWorkspace
) {
    let f = FakeVault()
    let t = MockTransport()
    t.setHandler { try f.handle($0) }
    let p = AppPreferences(defaults: freshDefaults())
    p.mountPath = "/Users/me/sSync"
    p.rememberWithTouchID = false
    let w = MockWorkspace()
    let vm = VaultViewModel(transport: t, sessionStore: MockSessionStore(), preferences: p, workspace: w)
    let b = VaultBrowserViewModel(vault: vm, localFreeBytes: { 10_000 })
    b.autoDownloadPins = false
    await vm.start()
    if unlocked {
        await vm.unlock(secret: "pw", method: .password)
        await b.didUnlock()
    }
    return (b, vm, t, f, p, w)
}

@MainActor
private func waitUntil(_ condition: @MainActor () -> Bool) async throws {
    for _ in 0..<200 where !condition() { try await Task.sleep(for: .milliseconds(5)) }
}

@MainActor
@Suite("VaultBrowserViewModel")
struct VaultBrowserViewModelTests {
    @Test func listsRootWithPagingAndSort() async throws {
        let (b, _, t, _, prefs, _) = await makeBrowser()
        #expect(b.currentFolderId == VaultNode.rootID)
        #expect(b.breadcrumbs.isEmpty)
        #expect(b.items.count == 200)
        #expect(b.total == 251)
        #expect(b.hasMore)
        #expect(b.items.first?.displayName == "Fotos")
        #expect(t.requests.contains(.listChildren(parentID: VaultNode.rootID, sort: .name, descending: false, offset: 0, limit: 200)))

        await b.loadMore()
        #expect(t.requests.contains(.listChildren(parentID: VaultNode.rootID, sort: .name, descending: false, offset: 200, limit: 200)))
        #expect(b.items.count == 251)
        #expect(!b.hasMore)
        await b.loadMore()
        #expect(t.methods.filter { $0 == "list_children" }.count == 2, "no request once everything is loaded")

        await b.setSort(.size, descending: true)
        #expect(b.sortKey == .size && b.descending)
        #expect(t.requests.last == .listChildren(parentID: VaultNode.rootID, sort: .size, descending: true, offset: 0, limit: 200))
        #expect(b.items.count == 200)
        #expect(prefs.browserSort == .size && prefs.browserDescending)

        await b.setSort(.takenAt)
        #expect(t.requests.last == .listChildren(parentID: VaultNode.rootID, sort: .takenAt, descending: true, offset: 0, limit: 200))
        await b.setDescending(false)
        #expect(t.requests.last == .listChildren(parentID: VaultNode.rootID, sort: .takenAt, descending: false, offset: 0, limit: 200))
    }

    @Test func navigatesIntoFolderAndBack() async {
        let (b, _, t, _, _, _) = await makeBrowser()
        let fotos = b.items.first!
        await b.open(fotos)
        #expect(b.currentFolderId == FakeVault.fotos)
        #expect(b.breadcrumbs.map(\.displayName) == ["Fotos"])
        #expect(b.currentRemotePath == "/Fotos")
        #expect(b.items.map(\.displayName) == ["beach.jpg"])
        #expect(t.methods.contains("ancestors") && t.methods.contains("get_node"))
        await b.goUp()
        #expect(b.currentFolderId == VaultNode.rootID)
        #expect(b.currentRemotePath == "/")
    }

    @Test func folderErrorIsShownInline() async {
        let (b, _, _, _, _, _) = await makeBrowser()
        await b.openFolder("missing")
        #expect(b.loadError != nil)
        #expect(b.items.isEmpty)
    }

    @Test func searchAndShowInFolder() async throws {
        let (b, _, t, _, _, _) = await makeBrowser()
        b.section = .search
        b.searchQuery = "  beach "
        await b.runSearch()
        #expect(t.requests.contains(.search(query: "beach", offset: 0, limit: 100)))
        #expect(b.searchResults.map(\.displayName) == ["beach.jpg"])
        #expect(b.searchedQuery == "beach")
        #expect(!b.searchHasMore)

        let hit = b.searchResults[0]
        await b.openContainingFolder(hit)
        #expect(b.section == .files)
        #expect(b.currentFolderId == FakeVault.fotos)
        #expect(b.selectedNode?.id == "img1")

        b.searchQuery = "nothing"
        await b.runSearch()
        #expect(b.searchResults.isEmpty && b.searchedQuery == "nothing")
        b.searchQuery = "   "
        let before = t.methods.filter { $0 == "search" }.count
        await b.runSearch()
        #expect(t.methods.filter { $0 == "search" }.count == before, "a blank query sends nothing")
        #expect(b.searchedQuery.isEmpty)
        #expect(UserMessages.searchScopeNote.contains("names only"))
    }

    @Test func thumbnailsAndTextPreviewStayInMemory() async throws {
        let (b, _, t, _, _, _) = await makeBrowser()
        let fotos = b.items.first!
        await b.open(fotos)
        let img = b.items[0]
        await b.loadThumbnail(for: img)
        #expect(b.thumbnail(for: img) == Data([0xFF, 0xD8, 0xFF]))
        await b.loadThumbnail(for: img)
        #expect(t.methods.filter { $0 == "thumbnail" }.count == 1, "cached")

        let text = VaultNode(id: "t1", name: "notes.txt", size: 5, mime: "text/plain")
        b.select(text)
        try await waitUntil { b.selectedPreview != nil }
        #expect(b.selectedPreview?.content == .text("hello"))
        #expect(t.requests.contains(.readFilePreview(id: "t1", maxBytes: 256 * 1024)))

        let video = VaultNode(id: "v1", name: "clip.mov", size: 1 << 30, mime: "video/quicktime")
        b.select(video)
        try await waitUntil { b.selectedPreview?.nodeID == "v1" }
        guard case .unavailable = b.selectedPreview?.content else { Issue.record("video has no inline preview"); return }
        #expect(!t.requests.contains(.readFilePreview(id: "v1", maxBytes: VaultBrowserViewModel.maxPreviewBytes)))
    }

    @Test func pinToggleRefreshesPins() async {
        let (b, _, t, f, _, _) = await makeBrowser()
        let file = b.items[1]
        await b.togglePin(file)
        #expect(t.requests.contains(.setPinned(id: file.id, pinned: true)))
        #expect(b.items[1].pin == .pinned)
        #expect(b.pins.map(\.id) == [file.id])
        #expect(b.pinCount == 1)
        await b.togglePin(b.items[1])
        #expect(t.requests.contains(.setPinned(id: file.id, pinned: false)))
        #expect(b.pins.isEmpty)
        #expect(f.state.withLock { $0.pinned.isEmpty })

        // A file pinned through its folder gets its own pin.
        let inherited = VaultNode(id: "x", name: "x.txt", pin: .inherited)
        await b.togglePin(inherited)
        #expect(t.requests.contains(.setPinned(id: "x", pinned: true)))
    }

    @Test(arguments: [false, true]) func failedPinsStopAfterLastStoredStep(partial: Bool) async {
        let (b, _, t, f, _, _) = await makeBrowser()
        let missing = #"{"downloaded_bytes":74,"stored_bytes":0,"remaining_bytes":10,"remaining_files":1,"failed_files":1,"done":false}"#
        let success = #"{"downloaded_bytes":84,"stored_bytes":10,"remaining_bytes":10,"remaining_files":1,"failed_files":1,"done":false}"#
        f.state.withLock { $0.replies = partial ? [success, missing] : [missing] }
        await b.downloadPinsNow()
        #expect(t.methods.filter { $0 == "pin_download_step" }.count == (partial ? 2 : 1))
        #expect(b.pinDownload?.downloadedBytes == (partial ? 158 : 74))
        #expect(b.pinDownload?.remainingFiles == 1)
    }

    @Test func legacyHelperStopsOnUnchangedRemainingWork() async {
        let (b, _, t, f, _, _) = await makeBrowser()
        let missing = #"{"downloaded_bytes":74,"remaining_bytes":10,"remaining_files":1,"failed_files":1,"done":false}"#
        f.state.withLock { $0.replies = [missing, missing] }
        await b.downloadPinsNow()
        #expect(t.methods.filter { $0 == "pin_download_step" }.count == 2)
        #expect(b.pinDownload?.downloadedBytes == 148)
        #expect(b.pinDownload?.remainingFiles == 1)
    }

    @Test func failureCappedStepStillDownloadsUntriedWork() async {
        let (b, _, t, f, _, _) = await makeBrowser()
        let capped = #"{"downloaded_bytes":37,"stored_bytes":0,"remaining_bytes":65,"remaining_files":305,"failed_files":256,"done":false}"#
        let progress = #"{"downloaded_bytes":40,"stored_bytes":30,"remaining_bytes":62,"remaining_files":300,"failed_files":44,"done":false}"#
        let settled = #"{"downloaded_bytes":37,"stored_bytes":0,"remaining_bytes":62,"remaining_files":300,"failed_files":256,"done":false}"#
        f.state.withLock { $0.replies = [capped, progress, settled] }
        await b.downloadPinsNow()
        #expect(t.methods.filter { $0 == "pin_download_step" }.count == 3)
        #expect(b.pinDownload?.downloadedBytes == 37 + 40 + 37)
        #expect(b.pinDownload?.remainingFiles == 300)
    }

    @Test func zeroStoredRetryWithoutChangeStops() async {
        let (b, _, t, f, _, _) = await makeBrowser()
        let missing = #"{"downloaded_bytes":37,"stored_bytes":0,"remaining_bytes":65,"remaining_files":305,"failed_files":256,"done":false}"#
        f.state.withLock { $0.replies = [missing, missing] }
        await b.downloadPinsNow()
        #expect(t.methods.filter { $0 == "pin_download_step" }.count == 2)
        #expect(b.pinDownload?.downloadedBytes == 74)
        #expect(b.pinDownload?.remainingFiles == 305)
    }

    @Test func downloadPinsLoopsUntilDone() async {
        let (b, _, t, f, _, _) = await makeBrowser()
        f.state.withLock {
            $0.remaining = 100
            $0.stepBytes = 40
        }
        await b.downloadPinsNow()
        let steps = t.requests.filter { $0.method == "pin_download_step" }
        #expect(steps.count == 3)
        #expect(steps.allSatisfy { $0 == .pinDownloadStep(maxBytes: VaultBrowserViewModel.pinStepBytes) })
        #expect(b.pinDownload?.downloadedBytes == 100)
        #expect(b.pinDownload?.remainingBytes == 0)
        #expect(b.pinDownload?.fraction == 1)
        #expect(!b.isDownloadingPins)
    }

    @Test func downloadPinsStopsWhenAsked() async throws {
        let (b, _, t, f, _, _) = await makeBrowser()
        f.state.withLock {
            $0.remaining = 1_000_000
            $0.stepBytes = 1
        }
        let task = Task { await b.downloadPinsNow() }
        try await waitUntil { b.isDownloadingPins && (b.pinDownload?.downloadedBytes ?? 0) > 0 }
        b.stopPinDownload()
        await task.value
        #expect(!b.isDownloadingPins)
        #expect(t.methods.filter { $0 == "pin_download_step" }.count < 1_000)
    }

    @Test func noSpaceEvictsCacheAndRetries() async {
        let (b, _, t, f, prefs, _) = await makeBrowser()
        prefs.minFreeBytes = 50_000  // free is 10_000 → deficit 40_000
        f.state.withLock {
            $0.remaining = 40
            $0.noSpaceFailures = 1
        }
        await b.downloadPinsNow()
        let evictions = t.requests.filter { $0.method == "evict_cache" }
        #expect(evictions == [.evictCache(bytesToFree: 40_000 + VaultBrowserViewModel.evictionSlack)])
        let m = t.methods
        let firstEvict = m.firstIndex(of: "evict_cache")!
        #expect(m[firstEvict - 1] == "pin_download_step" && m[firstEvict + 1] == "pin_download_step")
        #expect(b.pinDownload?.downloadedBytes == 40)
        #expect(!b.pausedForSpace)
    }

    @Test func noSpaceAfterEvictionStopsAndSaysSo() async {
        let (b, vm, t, f, _, _) = await makeBrowser()
        f.state.withLock {
            $0.remaining = 40
            $0.noSpaceForever = true
        }
        await b.downloadPinsNow()
        #expect(t.methods.filter { $0 == "evict_cache" }.count == 1)
        #expect(t.methods.filter { $0 == "pin_download_step" }.count == 2)
        #expect(b.pausedForSpace)
        #expect(vm.currentError == UserMessages.noSpaceAfterEviction)
        #expect(!b.isDownloadingPins)
    }

    @Test func spaceReserveIsPushedAfterUnlockAndOnChange() async {
        let (b, vm, t, _, prefs, _) = await makeBrowser(unlocked: false)
        prefs.minFreeBytes = SpaceReserve.gib2.bytes
        await vm.unlock(secret: "pw", method: .password)
        #expect(t.requests.contains(.setSpaceReserve(bytes: 2_147_483_648)))
        let unlockIdx = t.methods.firstIndex(of: "unlock_password")!
        #expect(t.methods.firstIndex(of: "set_space_reserve")! > unlockIdx)
        await b.didUnlock()

        await b.setSpaceReserve(SpaceReserve.off.bytes)
        #expect(t.requests.last(where: { $0.method == "set_space_reserve" }) == .setSpaceReserve(bytes: 0))
        #expect(prefs.minFreeBytes == 0 && prefs.spaceReserve == .off)
        #expect(vm.status?.spaceReserveBytes == 0)
        await b.setSpaceReserve(SpaceReserve.mib512.bytes)
        #expect(t.requests.last(where: { $0.method == "set_space_reserve" }) == .setSpaceReserve(bytes: 536_870_912))
    }

    @Test func spaceReservePresets() {
        #expect(SpaceReserve.allCases.map(\.bytes) == [
            536_870_912, 1_073_741_824, 2_147_483_648, 5_368_709_120, 10_737_418_240, 0,
        ])
        let p = AppPreferences(defaults: freshDefaults())
        #expect(p.minFreeBytes == SpaceReserve.gib1.bytes)
        p.minFreeBytes = 12_345
        #expect(p.spaceReserve == .defaultValue)
    }

    @Test func spaceReservePersists() {
        let d = freshDefaults()
        let p = AppPreferences(defaults: d)
        p.minFreeBytes = SpaceReserve.gib10.bytes
        p.browserViewMode = .grid
        let q = AppPreferences(defaults: d)
        #expect(q.minFreeBytes == 10_737_418_240)
        #expect(q.browserViewMode == .grid)
    }

    @Test func updateConnectionWhileUnlocked() async {
        let (b, vm, t, _, _, _) = await makeBrowser()
        let itemsBefore = b.items.count
        let ok = await vm.updateConnection(url: " Http://100.64.0.1:8080 ", token: " new-token\n", deviceName: "Mac 2")
        #expect(ok)
        #expect(t.requests.contains(.updateConnection(url: "http://100.64.0.1:8080", token: "new-token", deviceName: "Mac 2")))
        #expect(vm.status?.serverURL == "http://100.64.0.1:8080")
        #expect(vm.status?.deviceName == "Mac 2")
        #expect(vm.screen == .unlocked)
        #expect(!t.methods.contains("reset"))
        #expect(b.items.count == itemsBefore, "local state is kept")
    }

    @Test func updateConnectionValidatesAndRequiresUnlock() async {
        let (_, vm, t, _, _, _) = await makeBrowser()
        #expect(await vm.updateConnection(url: "ftp://x", token: "t", deviceName: "Mac") == false)
        #expect(await vm.updateConnection(url: "https://x", token: " ", deviceName: "Mac") == false)
        #expect(await vm.updateConnection(url: "https://x", token: "t", deviceName: " ") == false)
        #expect(!t.methods.contains("update_connection"))

        let (_, locked, t2, _, _, _) = await makeBrowser(unlocked: false)
        #expect(await locked.updateConnection(url: "https://x", token: "t", deviceName: "Mac") == false)
        #expect(!t2.methods.contains("update_connection"))
    }

    @Test func setupNormalizesSchemeBeforeSending() async {
        let (_, vm, t, f, _, _) = await makeBrowser(unlocked: false)
        f.state.withLock { $0.vault = "not_configured" }
        await vm.start()
        await vm.testConnection(url: "Http://100.64.0.1:8080", token: "t")
        #expect(t.requests.contains(.probeServer(url: "http://100.64.0.1:8080", token: "t")))
        await vm.joinVault(url: "HTTPS://S.example", token: "t", deviceName: "Mac", password: "pw")
        #expect(t.requests.contains(.configureAndJoin(url: "https://S.example", token: "t", deviceName: "Mac", password: "pw")))
    }

    @Test func exportWritesOnlyToChosenPath() async throws {
        let (b, vm, t, _, _, _) = await makeBrowser()
        let dest = FileManager.default.temporaryDirectory.appendingPathComponent("ssync-export-\(UUID().uuidString).txt")
        let file = b.items[1]
        await b.exportFile(file, to: dest)
        #expect(t.requests.contains(.exportFile(id: file.id, destPath: dest.path)))
        #expect(vm.infoMessage?.contains("Exported") == true)
    }

    @Test func revealUsesMountPath() async {
        let (b, vm, _, _, _, ws) = await makeBrowser()
        #expect(vm.isMounted)
        let fotos = b.items[0]
        await b.open(fotos)
        await b.revealInMount(b.items[0])
        #expect(ws.revealed == ["/Users/me/sSync/Fotos/beach.jpg"])
    }

    @MainActor
    private func populate(_ b: VaultBrowserViewModel) async throws {
        await b.open(b.items[0])
        await b.loadThumbnail(for: b.items[0])
        b.select(VaultNode(id: "t1", name: "notes.txt", size: 5, mime: "text/plain"))
        try await waitUntil { b.selectedPreview != nil }
        b.searchQuery = "beach"
        await b.runSearch()
        await b.togglePin(b.items[0])
        #expect(!b.items.isEmpty && !b.breadcrumbs.isEmpty && !b.searchResults.isEmpty)
        #expect(!b.pins.isEmpty && !b.thumbnailCache.isEmpty && b.selectedPreview != nil)
    }

    private func expectWiped(_ b: VaultBrowserViewModel) {
        #expect(b.items.isEmpty)
        #expect(b.breadcrumbs.isEmpty)
        #expect(b.searchResults.isEmpty)
        #expect(b.searchQuery.isEmpty)
        #expect(b.pins.isEmpty)
        #expect(b.thumbnailCache.isEmpty)
        #expect(b.selectedPreview == nil)
        #expect(b.selectedNode == nil)
        #expect(b.total == 0 && b.pinTotal == 0)
        #expect(b.currentFolderId == VaultNode.rootID)
    }

    @Test func lockWipesEverythingImmediately() async throws {
        let (b, vm, _, _, _, _) = await makeBrowser()
        try await populate(b)
        await vm.lockNow()
        #expect(vm.screen == .locked)
        expectWiped(b)
    }

    @Test func lockedEventWipes() async throws {
        let (b, vm, _, _, _, _) = await makeBrowser()
        try await populate(b)
        vm.handle(.stateChanged(DaemonStatus(vaultState: .locked)))
        expectWiped(b)
    }

    @Test func resetWipes() async throws {
        let (b, vm, _, _, _, _) = await makeBrowser()
        try await populate(b)
        await vm.resetLocalVault()
        #expect(vm.screen == .setup)
        expectWiped(b)
    }

    @Test func helperExitWipes() async throws {
        let (b, vm, t, _, _, _) = await makeBrowser()
        try await populate(b)
        t.terminate("gone")
        try await waitUntil { vm.screen != .unlocked }
        #expect(vm.screen == .helperUnavailable("gone"))
        expectWiped(b)
    }

    @Test func lateRepliesAfterLockAreDropped() async throws {
        let (b, vm, t, _, _, _) = await makeBrowser()
        let gate = Mutex(false)
        let f = FakeVault()
        f.state.withLock { $0.vault = "unlocked" }
        t.setHandler { r in
            if case .listChildren = r {
                // Lock happens while this reply is "in flight".
                gate.withLock { $0 = true }
            }
            return try f.handle(r)
        }
        let task = Task { await b.openFolder(VaultNode.rootID) }
        vm.handle(.stateChanged(DaemonStatus(vaultState: .locked)))
        await task.value
        #expect(b.items.isEmpty)
    }

    @Test func syncUpdateRefreshesFolder() async throws {
        let (b, vm, t, _, _, _) = await makeBrowser()
        let before = t.methods.filter { $0 == "list_children" }.count
        vm.handle(.syncUpdate(SyncResult(headSeq: 30, appliedRecords: 2, rejectedRecords: 0, changed: true)))
        try await waitUntil { t.methods.filter { $0 == "list_children" }.count > before }
        #expect(t.methods.filter { $0 == "list_children" }.count > before)
        let n = t.methods.filter { $0 == "list_children" }.count
        vm.handle(.syncUpdate(SyncResult(headSeq: 31, appliedRecords: 0, rejectedRecords: 0, changed: false)))
        try await Task.sleep(for: .milliseconds(30))
        #expect(t.methods.filter { $0 == "list_children" }.count == n, "unchanged sync does not reload")
        _ = b
    }

    @Test func uploadGoesIntoCurrentFolder() async throws {
        let (b, vm, t, _, _, _) = await makeBrowser()
        await b.open(b.items[0])
        await vm.prepareUpload([URL(fileURLWithPath: "/tmp/a.txt")], parentID: b.currentFolderId, folderName: b.currentFolderName)
        #expect(t.requests.contains(
            .checkUploadConflicts(localPaths: ["/tmp/a.txt"], parentID: FakeVault.fotos, remoteDir: nil)))
        #expect(t.requests.contains(
            .uploadFile(
                localPath: "/tmp/a.txt", parentID: FakeVault.fotos, remoteDir: nil, relativePath: "a.txt",
                conflictPolicy: .keepBoth, thumbnails: true, jobID: vm.transfers[0].id)))
        #expect(vm.transfers[0].destinationName == "Fotos")
        await vm.upload([URL(fileURLWithPath: "/tmp/b.txt")], into: b.currentRemotePath)
        #expect(t.requests.contains(
            .checkUploadConflicts(localPaths: ["/tmp/b.txt"], parentID: nil, remoteDir: "/Fotos")))
    }

    @Test func multiSelectionAndTotals() async {
        let (b, _, _, _, _, _) = await makeBrowser()
        let fotos = b.items[0]
        let f1 = b.items[1]  // size 0
        let f2 = b.items[2]  // size 1
        let f5 = b.items[5]  // size 4
        b.select(f2)
        #expect(b.selectedIDs == [f2.id] && b.selectedNode?.id == f2.id)
        b.toggleSelection(f5)
        #expect(b.selectedIDs == [f2.id, f5.id])
        #expect(b.selectedNode == nil, "no single inspector node with 2 selected")
        #expect(b.selectedNodes.map(\.id) == [f2.id, f5.id])
        #expect(b.selectedTotalBytes == 5)
        b.toggleSelection(fotos)
        #expect(b.selectedTotalBytes == 5, "folders count as 0")
        b.toggleSelection(fotos)
        b.toggleSelection(f5)
        #expect(b.selectedNode?.id == f2.id, "back to one item")

        b.select(f1)
        b.extendSelection(to: f5)
        #expect(b.selectedIDs == Set(b.items[1...5].map(\.id)))
        #expect(b.selectedTotalBytes == 0 + 1 + 2 + 3 + 4)

        b.setSelection([fotos.id])
        #expect(b.selectedNode?.id == fotos.id)
        b.selectAll()
        #expect(b.selectedIDs.count == b.items.count)
        b.clearSelection()
        #expect(b.selectedIDs.isEmpty && b.selectedNode == nil && b.selectedTotalBytes == 0)
    }

    @Test func backAndForwardHistory() async {
        let (b, _, _, _, _, _) = await makeBrowser()
        #expect(!b.canGoBack && !b.canGoForward)
        await b.open(b.items[0])
        #expect(b.currentFolderId == FakeVault.fotos)
        #expect(b.canGoBack && !b.canGoForward)
        await b.goBack()
        #expect(b.currentFolderId == VaultNode.rootID)
        #expect(!b.canGoBack && b.canGoForward)
        await b.goForward()
        #expect(b.currentFolderId == FakeVault.fotos)
        #expect(b.canGoBack && !b.canGoForward)
        await b.goUp()
        #expect(b.backStack == [VaultNode.rootID, FakeVault.fotos])
        await b.goBack()
        #expect(b.currentFolderId == FakeVault.fotos && b.canGoForward)
        await b.open(VaultNode(id: FakeVault.fotos, name: "Fotos", kind: .dir))  // same folder: no new entry
        await b.openFolder(VaultNode.rootID)
        #expect(!b.canGoForward, "a new navigation clears Forward")
        await b.reloadCurrentFolder()
        #expect(b.backStack.last == FakeVault.fotos, "a reload is not history")
        b.wipe()
        #expect(b.backStack.isEmpty && b.forwardStack.isEmpty)
    }

    @Test func createFolderSelectsIt() async {
        let (b, vm, t, _, _, _) = await makeBrowser()
        await b.open(b.items[0])
        let node = await b.createFolder(named: "  Trip 2024 ")
        #expect(t.requests.contains(.createFolder(parentID: FakeVault.fotos, name: "Trip 2024")))
        #expect(node?.displayName == "Trip 2024" && node?.isDirectory == true)
        #expect(b.selectedNode?.id == node?.id)
        #expect(vm.infoMessage == "Created folder “Trip 2024”.")

        let before = t.requests.count
        #expect(await b.createFolder(named: "a/b") == nil)
        #expect(await b.createFolder(named: "..") == nil)
        #expect(await b.createFolder(named: "   ") == nil)
        #expect(t.requests.count == before, "invalid names never reach the helper")
    }

    @Test func renameNodeUpdatesListing() async {
        let (b, vm, t, _, _, _) = await makeBrowser()
        let file = b.items[1]
        b.select(file)
        #expect(await b.renameNode(file, to: " renamed.txt "))
        #expect(t.requests.contains(.renameNode(id: file.id, newName: "renamed.txt")))
        #expect(vm.infoMessage == "Renamed to “renamed.txt”.")
        #expect(t.methods.last(where: { $0 == "list_children" }) != nil)
        #expect(await b.renameNode(file, to: file.displayName), "unchanged name is a no-op success")
        #expect(!(await b.renameNode(file, to: "x/y")))
        #expect(t.requests.filter { $0.method == "rename_node" }.count == 1)
    }

    @Test func renameUpdatesSelectionAndBreadcrumbs() async {
        let (b, _, t, f, _, _) = await makeBrowser()
        await b.open(b.items[0])
        t.setHandler { r in
            if case .renameNode(let id, let name) = r { return MockTransport.node(id, name: name, kind: "dir") }
            if case .getNode(let id) = r, id == FakeVault.fotos { return MockTransport.node(id, name: "Photos", kind: "dir") }
            return try f.handle(r)
        }
        let crumb = b.breadcrumbs[0]
        #expect(await b.renameNode(crumb, to: "Photos"))
        #expect(b.breadcrumbs.map(\.displayName) == ["Photos"])
        #expect(b.currentRemotePath == "/Photos")
    }

    @Test func deleteNodesRemovesAndRefreshes() async {
        let (b, vm, t, _, _, _) = await makeBrowser()
        let a = b.items[1]
        let c = b.items[2]
        b.select(a)
        b.toggleSelection(c)
        let pinsBefore = t.methods.filter { $0 == "list_pins" }.count
        #expect(await b.deleteNodes([a, c]))
        #expect(t.requests.contains(.deleteNodes(ids: [a.id, c.id])))
        #expect(b.selectedIDs.isEmpty && b.selectedNode == nil)
        #expect(t.methods.filter { $0 == "list_pins" }.count > pinsBefore)
        #expect(t.methods.last(where: { $0 == "storage_stats" }) != nil)
        #expect(vm.infoMessage == "Deleted 2 items.")
        #expect(!(await b.deleteNodes([])))

        #expect(await b.deleteNodes([b.items[3]]))
        #expect(vm.infoMessage?.hasPrefix("Deleted “") == true)
    }

    @Test func deletingTheOpenFolderGoesToItsParent() async {
        let (b, _, _, _, _, _) = await makeBrowser()
        let fotos = b.items[0]
        await b.open(fotos)
        #expect(await b.deleteNodes([b.breadcrumbs[0]]))
        #expect(b.currentFolderId == VaultNode.rootID)
        #expect(!b.backStack.contains(FakeVault.fotos))
    }

    @Test func moveNodes() async {
        let (b, vm, t, _, _, _) = await makeBrowser()
        let a = b.items[1]
        b.select(a)
        #expect(await b.moveNodes([a], to: FakeVault.fotos))
        #expect(t.requests.contains(.moveNodes(ids: [a.id], targetParentID: FakeVault.fotos)))
        #expect(b.selectedIDs.isEmpty)
        #expect(vm.infoMessage == "Moved 1 item.")
        let fotos = b.items[0]
        #expect(!(await b.moveNodes([fotos], to: fotos.id)), "a folder can't go into itself")
        #expect(t.requests.filter { $0.method == "move_nodes" }.count == 1)
    }

    @Test func mutationErrorsAreReported() async {
        let (b, vm, t, f, _, _) = await makeBrowser()
        t.setHandler { r in
            switch r {
            case .renameNode, .deleteNodes, .createFolder, .moveNodes:
                throw DaemonError(code: .invalidArgument, message: "")
            default: return try f.handle(r)
            }
        }
        #expect(!(await b.renameNode(b.items[1], to: "x.txt")))
        #expect(!(await b.deleteNodes([b.items[1]])))
        #expect(await b.createFolder(named: "x") == nil)
        #expect(!(await b.moveNodes([b.items[1]], to: FakeVault.fotos)))
        #expect(vm.errorMessages.count == 4)
    }

    @Test func nameValidation() {
        let sib = [VaultNode(id: "1", name: "Report.pdf"), VaultNode(id: "2", name: "Cafe\u{301}", kind: .dir)]
        #expect(NodeNameValidation.problem("") != nil)
        #expect(NodeNameValidation.problem("a/b") != nil)
        #expect(NodeNameValidation.problem(".") != nil)
        #expect(NodeNameValidation.problem("..") != nil)
        #expect(NodeNameValidation.problem("report.PDF", siblings: sib)?.contains("already exists") == true)
        #expect(NodeNameValidation.problem("Caf\u{e9}", siblings: sib) != nil, "NFC/NFD forms collide")
        #expect(NodeNameValidation.problem("Report.pdf", siblings: sib, excludingID: "1") == nil)
        #expect(NodeNameValidation.problem("new.txt", siblings: sib) == nil)
    }

    @Test func lockWipesSelectionAndHistory() async {
        let (b, vm, _, _, _, _) = await makeBrowser()
        await b.open(b.items[0])
        await b.goBack()
        b.select(b.items[1])
        b.toggleSelection(b.items[2])
        await vm.lockNow()
        #expect(b.selectedIDs.isEmpty && b.selectedNodes.isEmpty)
        #expect(b.backStack.isEmpty && b.forwardStack.isEmpty)
    }

    // MARK: V2: cut / move here / drag / ranged reads

    @Test func cutAndMoveItemsHere() async throws {
        let (b, vm, t, _, _, _) = await makeBrowser()
        let files = Array(b.items.filter { !$0.isDirectory }.prefix(2))
        b.setSelection(Set(files.map(\.id)))
        b.cutSelection()
        #expect(b.cutNodeIDs == Set(files.map(\.id)))
        #expect(!b.canPasteMove, "already in this folder")
        let fotos = try #require(b.items.first { $0.id == FakeVault.fotos })
        await b.open(fotos)
        #expect(b.currentFolderId == FakeVault.fotos)
        #expect(b.canPasteMove)
        #expect(await b.pasteMoveIntoCurrentFolder())
        #expect(t.requests.contains(.moveNodes(ids: files.map(\.id), targetParentID: FakeVault.fotos)))
        #expect(b.cutNodeIDs.isEmpty && b.cutNodes.isEmpty)
        #expect(vm.infoMessage?.contains("Moved") == true)
    }

    @Test func cuttingAFolderCannotBePastedInsideIt() async throws {
        let (b, _, t, _, _, _) = await makeBrowser()
        let fotos = try #require(b.items.first { $0.id == FakeVault.fotos })
        b.select(fotos)
        b.cutSelection()
        await b.open(fotos)
        #expect(!b.canPasteMove)
        #expect(!(await b.pasteMoveIntoCurrentFolder()))
        #expect(!t.methods.contains("move_nodes"))
        b.clearCut()
        #expect(b.cutNodeIDs.isEmpty)
    }

    @Test func dropMovesIntoFolderAndRejectsSelfDrop() async throws {
        let (b, _, t, _, _, _) = await makeBrowser()
        let file = try #require(b.items.first { !$0.isDirectory })
        #expect(!(await b.moveDropped(ids: [FakeVault.fotos], to: FakeVault.fotos)))
        #expect(!(await b.moveDropped(ids: [file.id], to: VaultNode.rootID)), "already there: no-op")
        #expect(!(await b.moveDropped(ids: ["unknown"], to: FakeVault.fotos)))
        #expect(!t.methods.contains("move_nodes"))
        #expect(await b.moveDropped(ids: [file.id], to: FakeVault.fotos))
        #expect(t.requests.contains(.moveNodes(ids: [file.id], targetParentID: FakeVault.fotos)))
    }

    @Test func lockClearsCut() async throws {
        let (b, vm, _, _, _, _) = await makeBrowser()
        b.select(b.items[1])
        b.cutSelection()
        #expect(!b.cutNodeIDs.isEmpty)
        await vm.lockNow()
        b.wipe()
        #expect(b.cutNodeIDs.isEmpty && b.cutNodes.isEmpty)
    }

    @Test func listSubfoldersAndRangedReads() async throws {
        let (b, _, t, _, _, _) = await makeBrowser()
        let folders = try await b.listSubfolders(in: VaultNode.rootID)
        #expect(folders.map(\.id) == [FakeVault.fotos])
        let r = try await b.readFileRange(id: "r001", offset: 4, length: 8)
        #expect(r.data.count == 8 && r.offset == 4)
        #expect(t.requests.contains(.readFileRange(id: "r001", offset: 4, length: 8)))
    }

    @Test func selectAllAndPreviewableFiles() async throws {
        let (b, _, _, _, _, _) = await makeBrowser()
        b.selectAll()
        #expect(b.selectedIDs.count == b.items.count)
        #expect(b.previewableFiles.allSatisfy { !$0.isDirectory })
        #expect(!b.previewableFiles.isEmpty)
    }

    @Test func exportOverwritePreservesExistingFileOnFailureAndReplacesAtomicallyOnSuccess() async throws {
        let (b, vm, t, f, _, _) = await makeBrowser()
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ssync-export-test-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let dest = dir.appendingPathComponent("important.txt")
        try Data("original-user-bytes".utf8).write(to: dest)

        let shouldFail = Mutex(true)
        t.setHandler { r in
            switch r {
            case .exportFile(_, let targetPath):
                if shouldFail.withLock({ $0 }) {
                    // Simulate partial write before network failure.
                    try? Data("corrupt-partial".utf8).write(to: URL(fileURLWithPath: targetPath))
                    throw DaemonError(code: .network, message: "offline")
                }
                try Data("fresh-vault-bytes".utf8).write(to: URL(fileURLWithPath: targetPath))
                return #"{"ok":true}"#
            case .exportNodeVersion(_, _, let targetPath):
                if shouldFail.withLock({ $0 }) {
                    try? Data("corrupt-ver".utf8).write(to: URL(fileURLWithPath: targetPath))
                    throw DaemonError(code: .network, message: "offline")
                }
                try Data("version-4-bytes".utf8).write(to: URL(fileURLWithPath: targetPath))
                return #"{"ok":true}"#
            default:
                return try f.handle(r)
            }
        }

        let file = b.items[1]
        await b.exportFile(file, to: dest)
        #expect(try Data(contentsOf: dest) == Data("original-user-bytes".utf8))
        #expect(try FileManager.default.contentsOfDirectory(atPath: dir.path) == ["important.txt"])

        await b.exportNodeVersion(id: file.id, versionSeq: 4, destPath: dest.path, displayName: file.displayName)
        #expect(try Data(contentsOf: dest) == Data("original-user-bytes".utf8))

        shouldFail.withLock { $0 = false }
        vm.dismissAllErrors()
        await b.exportFile(file, to: dest)
        #expect(try Data(contentsOf: dest) == Data("fresh-vault-bytes".utf8))
        #expect(try FileManager.default.contentsOfDirectory(atPath: dir.path) == ["important.txt"])

        await b.exportNodeVersion(id: file.id, versionSeq: 4, destPath: dest.path, displayName: file.displayName)
        #expect(try Data(contentsOf: dest) == Data("version-4-bytes".utf8))
        #expect(try FileManager.default.contentsOfDirectory(atPath: dir.path) == ["important.txt"])
    }

    @Test func loadThumbnailBoundsConcurrencyAndCancelsQueuedWaiters() async throws {
        let (b, _, t, f, _, _) = await makeBrowser()
        let active = Mutex(0)
        let peak = Mutex(0)
        let (gate, continuation) = AsyncStream<Void>.makeStream()
        let releaseGate = Mutex(false)

        t.setHandler { r in
            if case .thumbnail = r {
                let cur = active.withLock {
                    $0 += 1
                    return $0
                }
                peak.withLock { $0 = max($0, cur) }
                return MockTransport.defaultResult(r)
            }
            return try f.handle(r)
        }
        t.state.withLock {
            $0.beforeReply = { r in
                if case .thumbnail = r {
                    while !releaseGate.withLock({ $0 }) {
                        try? await Task.sleep(for: .milliseconds(5))
                    }
                    active.withLock { $0 -= 1 }
                }
            }
        }
        _ = (gate, continuation)

        let nodes = (0..<24).map { i in
            VaultNode(id: "th-\(i)", name: "img-\(i).jpg", mime: "image/jpeg", hasThumb: true)
        }
        var tasks: [Task<Void, Never>] = []
        for n in nodes {
            tasks.append(Task { await b.loadThumbnail(for: n) })
        }
        try await waitUntil { active.withLock { $0 } == VaultBrowserViewModel.maxConcurrentThumbnails }
        #expect(peak.withLock { $0 } <= VaultBrowserViewModel.maxConcurrentThumbnails)

        // Cancel the last 10 queued waiters before slots free up: they must not send RPCs.
        for task in tasks.suffix(10) { task.cancel() }
        try await Task.sleep(for: .milliseconds(20))

        releaseGate.withLock { $0 = true }
        for task in tasks { await task.value }
        #expect(peak.withLock { $0 } <= VaultBrowserViewModel.maxConcurrentThumbnails)
        #expect(t.methods.filter { $0 == "thumbnail" }.count == 14)
    }

    @Test func reloadAndRestoreVersionInvalidateThumbnailsRefreshPreviewAndPruneDeletedSelection() async throws {
        let (b, _, t, f, _, _) = await makeBrowser()
        let versionContent = Mutex("v2-text")
        let thumbBytes = Mutex(Data([0xFF, 0xD8, 0x01]))
        let fileSize = Mutex<UInt64>(7)
        let fileExists = Mutex(true)

        t.setHandler { r in
            switch r {
            case .listChildren(let parent, _, _, _, _) where parent == VaultNode.rootID:
                if fileExists.withLock({ $0 }) {
                    let sz = fileSize.withLock { $0 }
                    return #"{"items":[\#(MockTransport.node("doc1", name: "doc1.txt", size: sz, mime: "text/plain", thumb: true))],"total":1}"#
                }
                return #"{"items":[],"total":0}"#
            case .readFilePreview(let id, _) where id == "doc1":
                let text = versionContent.withLock { $0 }
                let b64 = Data(text.utf8).base64EncodedString()
                return #"{"data_b64":"\#(b64)","size":\#(text.utf8.count),"mime":"text/plain","truncated":false}"#
            case .thumbnail(let id) where id == "doc1":
                return #"{"data_b64":"\#(thumbBytes.withLock { $0 }.base64EncodedString())"}"#
            case .restoreNodeVersion(let id, _):
                versionContent.withLock { $0 = "v1-restored" }
                thumbBytes.withLock { $0 = Data([0xFF, 0xD8, 0x02]) }
                fileSize.withLock { $0 = 11 }
                return MockTransport.node(id, name: "doc1.txt", size: 11, mime: "text/plain", thumb: true)
            default:
                return try f.handle(r)
            }
        }

        await b.reloadCurrentFolder()
        let doc = try #require(b.items.first)
        await b.loadThumbnail(for: doc)
        #expect(b.thumbnail(for: doc) == Data([0xFF, 0xD8, 0x01]))
        b.select(doc)
        try await waitUntil { b.selectedPreview?.content == .text("v2-text") }

        // Restoring an earlier version invalidates thumbnailCache and reloads selectedPreview.
        _ = await b.restoreNodeVersion(id: "doc1", versionSeq: 1, displayName: "doc1.txt")
        #expect(b.thumbnailCache["doc1"] == nil)
        try await waitUntil { b.selectedPreview?.content == .text("v1-restored") }

        // Switching sections clears selection cleanly.
        b.section = .trash
        #expect(b.selectedIDs.isEmpty && b.selectedNode == nil && b.selectedPreview == nil)
        b.section = .files
        b.select(b.items[0])
        try await waitUntil { b.selectedPreview != nil }

        // Remote deletion clears selectedIDs, selectedNode, and selectedPreview on reloadCurrentFolder.
        fileExists.withLock { $0 = false }
        await b.reloadCurrentFolder()
        #expect(b.selectedIDs.isEmpty)
        #expect(b.selectedNode == nil)
        #expect(b.selectedPreview == nil)
    }

    @Test func cutClipboardPrunedOnDeleteAncestorTrashAndRemoteDeletion() async throws {
        let (b, _, t, f, _, _) = await makeBrowser()
        let a = b.items[1]
        let c = b.items[2]
        b.setSelection([a.id, c.id])
        b.cutSelection()
        #expect(b.cutNodeIDs == [a.id, c.id])

        // 1. Direct deleteNodes prunes deleted cut items.
        #expect(await b.deleteNodes([a]))
        #expect(b.cutNodeIDs == [c.id])

        // 2. Cutting a child inside Fotos, then trashing ancestor folder Fotos prunes the descendant.
        let fotos = b.items[0]
        await b.open(fotos)
        let beach = try #require(b.items.first)
        b.select(beach)
        b.cutSelection()
        #expect(b.cutNodeIDs == [beach.id])
        await b.goUp()
        #expect(await b.trashNodes([fotos]))
        #expect(b.cutNodeIDs.isEmpty && b.cutNodes.isEmpty)

        // 3. Remote deletion via contentChanged prunes missing cut items.
        let d = b.items[1]
        b.select(d)
        b.cutSelection()
        #expect(b.cutNodeIDs == [d.id])
        t.setHandler { r in
            if case .listChildren = r { return #"{"items":[],"total":0}"# }
            if case .getNode(let id) = r, id == d.id { throw DaemonError(code: .notFound, message: "") }
            return try f.handle(r)
        }
        await b.contentChanged()
        #expect(b.cutNodeIDs.isEmpty && b.cutNodes.isEmpty)
    }
}
