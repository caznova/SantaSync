import Darwin
import Foundation
import zlib
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

private enum MutationBoundary: CaseIterable, Sendable {
    case moveLookup, createLookup, renameLookup, moveReload, createReload, renameReload, deleteReload
    var isLookup: Bool { [.moveLookup, .createLookup, .renameLookup].contains(self) }
}

/// Hold a successful reply, not the underlying fake's native operation. This lets a new
/// session open while the old caller still has the decrypted lookup/page on its stack.
private final class DelayedMutationReply: FakeVaultClient, @unchecked Sendable {
    let gate = TestGate(), calls = TestValue<[String]>([])
    let boundary: MutationBoundary
    init(_ boundary: MutationBoundary) { self.boundary = boundary; super.init() }
    override func lookupExactChildren(parentId: String, name: String) async throws -> [VaultNode] {
        let rows = try await super.lookupExactChildren(parentId: parentId, name: name)
        if boundary.isLookup { await gate.enter() }; return rows
    }
    override func listChildren(parentId: String, sort: SortKey, descending: Bool, offset: UInt32, limit: UInt32) async throws -> [VaultNode] {
        let rows = try await super.listChildren(parentId: parentId, sort: sort, descending: descending, offset: offset, limit: limit)
        if !boundary.isLookup { await gate.enter() }; return rows
    }
    override func createFolder(parentId: String, name: String) async throws -> VaultNode {
        calls.update { $0.append("create") }; return try await super.createFolder(parentId: parentId, name: name)
    }
    override func moveNodes(ids: [String], destParentId: String) async throws -> [VaultNode] {
        calls.update { $0.append("move") }; return try await super.moveNodes(ids: ids, destParentId: destParentId)
    }
    override func renameNode(id: String, newName: String) async throws -> VaultNode {
        calls.update { $0.append("rename") }; return try await super.renameNode(id: id, newName: newName)
    }
    override func deleteNodes(ids: [String]) async throws -> UInt64 {
        calls.update { $0.append("delete") }; return try await super.deleteNodes(ids: ids)
    }
}

private final class NavigationReplies: FakeVaultClient, @unchecked Sendable {
    let photos = TestGate(), rejectPhotos = TestValue(false)
    override func listChildren(parentId: String, sort: SortKey, descending: Bool, offset: UInt32, limit: UInt32) async throws -> [VaultNode] {
        let rows = try await super.listChildren(parentId: parentId, sort: sort, descending: descending, offset: offset, limit: limit)
        if parentId == "sample-photos" {
            if rejectPhotos.value { throw SsyncClientError.io }
            await photos.enter()
        }
        return rows
    }
}

private final class FixedThumbnail: FakeVaultClient, @unchecked Sendable {
    let bytes: Data
    init(_ bytes: Data) { self.bytes = bytes; super.init() }
    override func thumbnail(id: String) async throws -> Data? { bytes }
}

/// Two untouched demand-zero pages act as read witnesses in the first and last IDAT.
/// This observes the real browser parser, without changing its callback or timing a decode.
private struct ThumbnailWalkProbe {
    let bytes: Data, first: Int, last: Int

    init() throws {
        // 255 gray pixels plus a zero filter byte per row. Store rather than compress the
        // scanlines so whole pages of the encoded input really are zero.
        let rows = [UInt8](repeating: 0, count: 256 * 512)
        var size = compressBound(UInt(rows.count)), coded = [UInt8](repeating: 0, count: Int(size))
        try #require(compress2(&coded, &size, rows, UInt(rows.count), Z_NO_COMPRESSION) == Z_OK)
        let stream = Data(coded.prefix(Int(size))), page = Int(getpagesize())
        var png = Data([137,80,78,71,13,10,26,10])
        png += TestImages.chunk("IHDR", TestImages.u32(255) + TestImages.u32(512) + Data([8,0,0,0,0]))
        first = page
        png += TestImages.chunk("IDAT", stream.prefix(stream.count / 2))
        // Empty consecutive IDATs are legal and give the test a long chunk/CRC walk.
        let empty = TestImages.chunk("IDAT", Data())
        for _ in 0..<30_000 { png += empty }
        last = ((png.count + 8) / page + 1) * page
        png += TestImages.chunk("IDAT", stream.dropFirst(stream.count / 2)) + TestImages.chunk("IEND", Data())
        try #require(ViewerBudget.decode(png, browsing: true).cgImage.width == 255)

        let ptr = try #require(mmap(nil, png.count, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0))
        try #require(ptr != MAP_FAILED)
        bytes = Data(bytesNoCopy: ptr, count: png.count, deallocator: .unmap)
        for offset in stride(from: 0, to: png.count, by: page) {
            let range = offset..<min(offset + page, png.count)
            if offset == first || offset == last {
                let isZeroPage = png[range].allSatisfy { $0 == 0 }
                try #require(isZeroPage)
            } else {
                png.copyBytes(to: ptr.advanced(by: offset).assumingMemoryBound(to: UInt8.self), from: range)
            }
        }
    }

    func touched(_ offset: Int) -> Bool {
        bytes.withUnsafeBytes { buffer in
            var state: CChar = 0
            #expect(mincore(UnsafeMutableRawPointer(mutating: buffer.baseAddress! + offset), 1, &state) == 0)
            return Int32(state) & MINCORE_INCORE != 0
        }
    }
}

private final class ThumbnailVersions: FakeVaultClient, @unchecked Sendable {
    let gate = TestGate(), delay = TestValue(false), reads = TestValue(0), partialSync = TestValue(false)
    override func thumbnail(id: String) async throws -> Data? {
        reads.update { $0 += 1 }
        let bytes = try await readFile(id: id, offset: 0, len: 1)
        if delay.value { await gate.enter() }; return try TestImages.png(width: Int(bytes[0]))
    }
    override func syncNow() async throws -> SyncResult {
        if partialSync.value {
            insertNode(try await getNode(id: "sample-photo1"), content: Data([7])); throw SsyncClientError.network
        }
        return SyncResult(headSeq: 9, appliedRecords: 1, rejectedRecords: 0, changed: true)
    }
    override func uploadStream(request: UploadRequest, source: any VaultByteSource,
                               progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UploadOutcome {
        if request.conflictPolicy == .skip {
            // A conflict appeared during uploadStream's internal sync, after preflight.
            let node = try await getNode(id: "sample-photo1"); insertNode(node, content: Data([8]))
            return UploadOutcome(status: .skipped, node: node)
        }
        return try await super.uploadStream(request: request, source: source, progress: progress, cancel: cancel)
    }
}

private final class ExactLookups: FakeVaultClient, @unchecked Sendable {
    let names = TestValue<[String]>([]), creates = TestValue(0)
    override func lookupExactChildren(parentId: String, name: String) async throws -> [VaultNode] {
        names.update { $0.append(name) }; return try await super.lookupExactChildren(parentId: parentId, name: name)
    }
    override func createFolder(parentId: String, name: String) async throws -> VaultNode {
        creates.update { $0 += 1 }; return try await super.createFolder(parentId: parentId, name: name)
    }
}

/// A scripted raw order puts directories *between* files regardless of the fake's usual directories-first sort.
private final class SparseLightboxFolder: FakeVaultClient, @unchecked Sendable {
    let rows: [VaultNode], pageLimits = TestValue<[UInt32]>([])
    init(gap: Int) {
        rows = (0...gap + 1).map { i in
            let file = i == 0 || i == gap + 1, name = file ? "\(i).jpg" : "dir-\(i)"
            return VaultNode(id: name, parentID: "sample-docs", name: name, displayName: name, kind: file ? .file : .dir)
        }
        super.init()
    }
    override func listChildren(parentId: String, sort: SortKey, descending: Bool, offset: UInt32, limit: UInt32) async throws -> [VaultNode] {
        if parentId == "sample-docs" {
            pageLimits.update { $0.append(limit) }
            return Array(rows.dropFirst(Int(offset)).prefix(Int(limit)))
        }
        return try await super.listChildren(parentId: parentId, sort: sort, descending: descending, offset: offset, limit: limit)
    }
    override func getNode(id: String) async throws -> VaultNode {
        if let node = rows.first(where: { $0.id == id }) { return node }
        return try await super.getNode(id: id)
    }
}

private final class RetryableLookup: FakeVaultClient, @unchecked Sendable {
    let failLookup = TestValue(true)
    override func getNode(id: String) async throws -> VaultNode {
        if failLookup.value, id == "sample-photo1" { throw SsyncClientError.network }
        return try await super.getNode(id: id)
    }
}

@Suite @MainActor struct BrowserBoundaryTests {
    @Test(arguments: MutationBoundary.allCases) fileprivate func staleCommandCannotContinue(_ boundary: MutationBoundary) async throws {
        let fake = DelayedMutationReply(boundary), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let browser = VaultBrowserViewModel(vault: vault), node = try await fake.getNode(id: "sample-notes")
        let command = Task {
            switch boundary {
            case .createReload, .createLookup: return await browser.createFolder(named: "new") != nil
            case .renameReload, .renameLookup: return await browser.renameNode(node, to: "renamed")
            case .moveLookup, .moveReload: return await browser.moveNodes([node.id], to: "sample-photos")
            case .deleteReload: return await browser.deleteNodes([node.id])
            }
        }
        await fake.gate.waitForEntry(); let issued = fake.calls.value
        #expect(issued.count == (boundary.isLookup ? 0 : 1))
        vault.lock(); await vault.waitForClose(); try #require(await vault.unlockWithPassword("p"))
        await fake.gate.release(); #expect(await !command.value); #expect(fake.calls.value == issued)
        #expect(browser.items.isEmpty); #expect(browser.lastError == nil)
    }

    @Test func reversedAndFailedFolderRepliesPreserveCommittedListing() async throws {
        let fake = NavigationReplies(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        _ = try await fake.createFolder(parentId: "sample-docs", name: "extra")
        let browser = VaultBrowserViewModel(vault: vault); browser.pageSize = 1
        let first = Task { await browser.openFolder(id: "sample-photos") }
        await fake.photos.waitForEntry(); await browser.openFolder(id: "sample-docs")
        let expected = browser.items
        #expect(expected.count == 1); #expect(expected.first?.parentID == "sample-docs")
        await fake.photos.release(); #expect(await !first.value)
        #expect(browser.items == expected); #expect(browser.ancestors.map(\.id) == ["sample-docs"])
        fake.rejectPhotos.update { $0 = true }; #expect(await !browser.openFolder(id: "sample-photos"))
        let selected = try #require(expected.first?.id); browser.select(selected)
        let target = try await fake.getNode(id: "sample-photo1")
        #expect(await !browser.showInFolder(target)); #expect(browser.selectedIDs == [selected])
        #expect(browser.lastError == SsyncClientError.io.message); #expect(browser.items == expected)
        #expect(browser.currentFolder?.id == "sample-docs"); #expect(browser.hasMore)
        await browser.loadMore(); #expect(browser.items.count == 2); #expect(Set(browser.items.map(\.parentID)) == ["sample-docs"])
    }

    @Test func duplicatePageAfterInsertionRecoversAndLightboxDoesNotExtendListing() async throws {
        let fake = FakeVaultClient(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let folder = try await fake.createFolder(parentId: VaultNode.rootID, name: "window")
        func insert(_ id: String) {
            fake.insertNode(VaultNode(id: id, parentID: folder.id, name: id, displayName: id, kind: .file, mime: "image/jpeg"))
        }
        ["B", "C", "D", "E", "F", "G"].forEach(insert)
        let browser = VaultBrowserViewModel(vault: vault); browser.pageSize = 1
        try #require(await browser.openFolder(id: folder.id)); #expect(browser.items.map(\.id) == ["B"])
        insert("A"); await browser.loadMore(); #expect(browser.items.map(\.id) == ["A"])
        await browser.loadMore(); await browser.loadMore(); #expect(browser.items.map(\.id) == ["A", "B", "C"])
        #expect(await browser.loadLightboxWindow(around: "C", radius: 1).map(\.id) == ["B", "C", "D"])
        #expect(await browser.loadLightboxWindow(around: "D", radius: 1).map(\.id) == ["C", "D", "E"])
        #expect(browser.items.map(\.id) == ["A", "B", "C"]); await browser.loadMore(); #expect(browser.items.last?.id == "D")
    }

    @Test(arguments: [40, 620]) func sparseLightboxWalksBothDirectionsWithinBudget(gap: Int) async throws {
        let fake = SparseLightboxFolder(gap: gap), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let browser = VaultBrowserViewModel(vault: vault), left = try #require(fake.rows.first), right = try #require(fake.rows.last)
        browser.pageSize = 1; try #require(await browser.openFolder(id: left.parentID))
        func assertBudget() {
            #expect(fake.pageLimits.value.count <= 10); #expect(fake.pageLimits.value.allSatisfy { $0 <= 50 })
            fake.pageLimits.update { $0.removeAll() }
        }
        fake.pageLimits.update { $0.removeAll() }
        for (anchor, direction) in [(left, LightboxDirection.next), (right, .previous)] {
            guard case let .found(initial, previous, next) = await browser.loadLightboxAnchor(node: anchor) else {
                Issue.record("Expected a window containing the anchor"); return
            }
            assertBudget()
            if gap == 40 {
                #expect(initial == [left, right]); #expect(!previous && !next)
            } else {
                #expect(initial == [anchor]); #expect(direction == .next ? next : previous)
            }
            guard case let .found(window, hasPrevious, hasNext) = await browser.extendLightboxWindow(direction: direction) else {
                Issue.record("Could not extend across directory gap"); return
            }
            assertBudget(); #expect(window == [left, right]); #expect(!hasPrevious && !hasNext)
            #expect(browser.items == [left]) // the swiped-to right edge was never on an Explorer page
        }
    }

    @Test func deepSearchAnchorResumesAndSurvivesExplorerRefresh() async throws {
        let fake = FakeVaultClient(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let folder = try await fake.createFolder(parentId: VaultNode.rootID, name: "deep")
        func insert(_ name: String, kind: NodeKind, mtime: Int64 = 0) {
            fake.insertNode(VaultNode(id: name, parentID: folder.id, name: name, displayName: name, kind: kind, mtimeMs: mtime))
        }
        for i in 0..<510 { insert("d\(i)", kind: .dir) }
        let names = ["a.jpg", "target.jpg", "z.jpg"]
        for name in names { insert(name, kind: .file) }
        let browser = VaultBrowserViewModel(vault: vault); browser.pageSize = 10
        try #require(await browser.openFolder(id: folder.id)); await browser.performSearchNow("target.jpg")
        let hit = try #require(browser.searchResults.first)
        guard case .lookupFailed(.budgetExceeded) = await browser.loadLightboxAnchor(node: hit) else {
            Issue.record("Expected bounded, resumable anchor lookup"); return
        }
        guard case let .found(window, _, _) = await browser.loadLightboxAnchor(node: hit) else {
            Issue.record("Expected resumed anchor lookup to reach the matching page"); return
        }
        #expect(window.map(\.id) == names)
        insert("z.jpg", kind: .file, mtime: 12); try #require(await browser.reload())
        guard case let .found(refreshed, _, _) = await browser.extendLightboxWindow(direction: .next) else {
            Issue.record("Lost off-page edge after Explorer refresh"); return
        }
        #expect(refreshed.map(\.id) == names); #expect(refreshed.last?.mtimeMs == 12)
        #expect(browser.items.count == 10); #expect(!browser.containsItem(hit.id))
    }

    @Test func lightboxSeparatesRetryableLookupFromDeletion() async throws {
        let fake = RetryableLookup(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let browser = VaultBrowserViewModel(vault: vault), node = try #require(FakeVaultClient.seedSampleNodes().first { $0.id == "sample-photo1" })
        guard case .lookupFailed(.network) = await browser.loadLightboxAnchor(node: node) else {
            Issue.record("Network error was not reported as retryable"); return
        }
        fake.failLookup.update { $0 = false }
        guard case .found = await browser.loadLightboxAnchor(node: node) else { Issue.record("Retry failed"); return }
        _ = try await fake.deleteNodes(ids: [node.id])
        guard case .deleted = await browser.loadLightboxAnchor(node: node) else { Issue.record("Expected confirmed deletion"); return }
    }

    enum IndexMutation: CaseIterable { case browserSync, pullToRefresh, uploadSkip }
    @Test(arguments: IndexMutation.allCases) func refreshedListingDropsThumbnailAfterPartialSyncOrNativeSkip(_ mutation: IndexMutation) async throws {
        let fake = ThumbnailVersions(), settings = TestSettings(), tmp = try TempDirectory()
        let vault = VaultViewModel(client: fake, preferences: settings.prefs), browser = VaultBrowserViewModel(vault: vault)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let node = try await fake.getNode(id: "sample-photo1"); fake.insertNode(node, content: Data([1]))
        await browser.openFolder(id: node.parentID); await browser.loadThumbnail(for: node)
        #expect(browser.thumbnail(for: node.id)?.width == 1)
        var notices = 0
        vault.onIndexMayHaveChanged = { notices += 1; browser.invalidateThumbnailsForIndexMutation() }
        if mutation == .uploadSkip {
            let manager = TransferManager(vault: vault), source = tmp.url.appendingPathComponent("incoming")
            manager.onIndexMayHaveChanged = { notices += 1; browser.invalidateThumbnailsForIndexMutation() }
            try Data([2]).write(to: source)
            try await manager.beginUpload(parentID: node.parentID, specs: [.init(sourceURL: source, name: "appears-after-preflight", size: 1)])
            await manager.drainWorker(); #expect(manager.items.first?.status == .skipped)
        } else {
            fake.partialSync.update { $0 = true }
            if mutation == .browserSync {
                await browser.syncNow(); #expect(browser.thumbnail(for: node.id) == nil)
            } else { await vault.syncNow() }
            #expect(vault.isOffline)
        }
        #expect(notices == 1); #expect(browser.thumbnail(for: node.id) == nil)
        // Match the explorer's pull-to-refresh / end-of-transfer callback. Even identical
        // size and mtime are insufficient as a content version when a sync was attempted.
        await browser.reload(); #expect(browser.thumbnail(for: node.id) == nil)
        await browser.loadThumbnail(for: node); #expect(browser.thumbnail(for: node.id)?.width == (mutation == .uploadSkip ? 8 : 7))
    }

    @Test func invalidatedBrowsingParseYieldsImageLaneBeforeFinalIDAT() async throws {
        // Other suites share the main actor. If it missed the entire walk, that wasn't
        // an in-flight revocation; start with fresh pages rather than testing a cache hit.
        for _ in 0..<3 {
            if try await revokeDuringThumbnailWalk() { return }
        }
        Issue.record("Did not observe an in-flight thumbnail walk")
    }

    private func revokeDuringThumbnailWalk() async throws -> Bool {
        let probe = try await BlockingIO.images.run { try ThumbnailWalkProbe() }
        let fake = FixedThumbnail(probe.bytes), settings = TestSettings()
        let vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let browser = VaultBrowserViewModel(vault: vault), node = try await fake.getNode(id: "sample-photo1")
        let lane = try await BlockingIO.images.run { try #require(OperationQueue.current) }
        let successor = try TestImages.png(width: 2), decoded = TestSignal()
        try #require(!probe.touched(probe.first) && !probe.touched(probe.last))
        let retired = Task { await browser.loadThumbnail(for: node) }
        // An optimized parser can finish the whole walk within eventually's 5 ms poll.
        let clock = ContinuousClock(), deadline = clock.now + .seconds(5)
        while !probe.touched(probe.first), clock.now < deadline { await Task.yield() }
        try #require(probe.touched(probe.first))
        guard !probe.touched(probe.last) else { await retired.value; return false }
        // Queue the successor while the first decode owns the lane. Change only the
        // revision: a valid lease and the late cache-publication check cannot pass this test alone.
        lane.addOperation {
            defer { decoded.signal() }
            do { #expect(try ViewerBudget.decode(successor, browsing: true).cgImage.width == 2) }
            catch { Issue.record(error) }
        }
        vault.gate.invalidateContent()
        await decoded.wait(); await retired.value
        #expect(!probe.touched(probe.last))
        #expect(browser.thumbnailCacheCount == 0); #expect(browser.thumbnail(for: node) == nil)
        return true
    }

    @Test func thumbnailVersionKeysSeparateConcurrentLoadsAndCoalesceIdenticalOnes() async throws {
        let fake = ThumbnailVersions(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let browser = VaultBrowserViewModel(vault: vault), old = try await fake.getNode(id: "sample-photo1")
        let new = VaultNode(id: old.id, parentID: old.parentID, name: old.name, displayName: old.name, kind: .file,
                            size: old.size, mtimeMs: old.mtimeMs + 1, hasThumb: true)
        fake.delay.update { $0 = true }; fake.insertNode(old, content: Data([1]))
        let stale = Task { await browser.loadThumbnail(for: old) }; await fake.gate.waitForEntry()
        let duplicate = Task { await browser.loadThumbnail(for: old) }
        fake.delay.update { $0 = false }; fake.insertNode(new, content: Data([2])); await browser.openFolder(id: old.parentID)
        await browser.loadThumbnail(for: new); #expect(browser.thumbnail(for: new)?.width == 2)
        await fake.gate.release(); await stale.value; await duplicate.value
        #expect(fake.reads.value == 2); #expect(browser.thumbnail(for: new.id)?.width == 2)
    }

    @Test func sameIDOverwriteChangedSyncAndInFlightCacheClear() async throws {
        let fake = ThumbnailVersions(), settings = TestSettings(), tmp = try TempDirectory()
        let vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let browser = VaultBrowserViewModel(vault: vault), transfers = TransferManager(vault: vault)
        let node = try await fake.getNode(id: "sample-photo1")
        fake.insertNode(node, content: Data([1])); await browser.loadThumbnail(for: node)
        #expect(browser.thumbnail(for: node.id)?.width == 1)
        let source = tmp.url.appendingPathComponent("replacement"); try Data([2]).write(to: source)
        try await transfers.beginUpload(parentID: node.parentID, specs: [.init(sourceURL: source, name: node.name, size: 1)])
        try #require(transfers.isAwaitingConflictDecision)
        transfers.applyConflictPolicy(.overwrite, toAll: true); transfers.confirmConflictChoices(); await transfers.drainWorker()
        #expect(transfers.items.first?.status == .finished); #expect(browser.thumbnail(for: node.id) == nil)
        await browser.loadThumbnail(for: node); #expect(browser.thumbnail(for: node.id)?.width == 2)
        fake.insertNode(node, content: Data([3])); await vault.syncNow(); #expect(browser.thumbnail(for: node.id) == nil)
        await browser.loadThumbnail(for: node); #expect(browser.thumbnail(for: node.id)?.width == 3)
        _ = await browser.clearCache(); fake.delay.update { $0 = true }
        let stale = Task { await browser.loadThumbnail(for: node) }; await fake.gate.waitForEntry()
        _ = await browser.clearCache(); await fake.gate.release(); await stale.value
        #expect(browser.thumbnailCacheCount == 0); #expect(browser.thumbnail(for: node.id) == nil)
    }

    @Test func exactLookupNotVisiblePageDeterminesCollision() async throws {
        let fake = ExactLookups(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        _ = try await fake.createFolder(parentId: VaultNode.rootID, name: "000-first")
        let browser = VaultBrowserViewModel(vault: vault); browser.pageSize = 1
        let plain = try #require(await browser.createFolder(named: "cafe"))
        let accented = try #require(await browser.createFolder(named: "cafe\u{301}"))
        #expect(plain.id != accented.id); #expect(await browser.renameNode(plain, to: #"left\right"#))
        await browser.openRoot(); #expect(!browser.containsItem(accented.id))
        let before = fake.creates.value
        #expect(await browser.createFolder(named: "caf\u{e9}") == nil)
        #expect(fake.creates.value == before); #expect(browser.lastError == SsyncClientError.nameExists.message)
        #expect(fake.names.value == ["cafe", "caf\u{e9}", #"left\right"#, "caf\u{e9}"])
    }
}
