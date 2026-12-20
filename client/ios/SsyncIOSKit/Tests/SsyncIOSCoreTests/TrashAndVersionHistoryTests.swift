import Foundation
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

private struct TestMemorySource: VaultByteSource {
    let bytes: Data
    init(_ bytes: Data) { self.bytes = bytes }
    func len() throws -> UInt64 { UInt64(bytes.count) }
    func read(offset: UInt64, len: UInt32) throws -> Data {
        guard offset < UInt64(bytes.count) else { return Data() }
        let start = Int(offset)
        return bytes.subdata(in: start..<min(bytes.count, start + Int(len)))
    }
}

@MainActor
@Suite struct TrashAndVersionHistoryTests {
    @Test func trashEmptyDeletedHistoryVersionLimitAndWipe() async throws {
        let fake = FakeVaultClient()
        _ = try await unlockedFake(fake)
        let settings = TestSettings()
        let vault = VaultViewModel(client: fake, preferences: settings.prefs)
        #expect(await vault.unlockWithPassword("test-password"))
        let browser = VaultBrowserViewModel(vault: vault, monitor: AlwaysWiFiMonitor())

        #expect(await browser.openRoot())
        #expect(browser.items.contains(where: { $0.id == "sample-notes" }))
        #expect(browser.versionHistoryLimit == 5)

        // Overwrite sample-notes twice so it accumulates 3 revisions (v1, v2, v3).
        for payload in ["second revision\n", "third revision\n"] {
            let data = Data(payload.utf8)
            _ = try await fake.uploadStream(
                request: UploadRequest(
                    parentID: VaultNode.rootID, name: "notes.txt", mime: "text/plain",
                    size: UInt64(data.count), conflictPolicy: .overwrite),
                source: TestMemorySource(data),
                progress: nil,
                cancel: VaultCancellationToken()
            )
        }

        // Cap displayed versions at 2 via Settings.
        #expect(await browser.setVersionHistoryLimit(2))
        #expect(browser.versionHistoryLimit == 2)
        let liveVersions = try await browser.listNodeVersions(id: "sample-notes")
        #expect(liveVersions.count == 2)
        #expect(liveVersions[0].isCurrentHead)

        // Move to Trash -> disappears from live folder, appears in Trash.
        #expect(await browser.trashNodes(["sample-notes"]))
        #expect(!browser.items.contains(where: { $0.id == "sample-notes" }))
        #expect(browser.trashItems.count == 1)
        #expect(browser.trashItems[0].id == "sample-notes")

        // Empty Trash -> disappears from Trash, STILL appears in Deleted History!
        #expect(await browser.emptyTrash())
        #expect(browser.trashItems.isEmpty)
        #expect(browser.deletedItems.contains(where: { $0.id == "sample-notes" }))

        // Raise limit back to 5 -> all 3 revisions of the emptied node are visible and previewable.
        #expect(await browser.setVersionHistoryLimit(5))
        let purgedVersions = try await browser.listNodeVersions(id: "sample-notes")
        #expect(purgedVersions.count == 3)
        #expect(purgedVersions.allSatisfy { $0.lifecycle == .purged && !$0.isCurrentHead })
        let oldest = try #require(purgedVersions.last)
        let text = await browser.readVersionTextPreview(id: "sample-notes", versionSeq: oldest.versionSeq)
        #expect(text == "hello world\n")

        // Restore oldest version of the emptied node back to live Head!
        let revived = await browser.restoreNodeVersion(id: "sample-notes", versionSeq: oldest.versionSeq)
        #expect(revived?.id == "sample-notes")
        #expect(browser.items.contains(where: { $0.id == "sample-notes" }))
        #expect(!browser.deletedItems.contains(where: { $0.id == "sample-notes" }))

        // Lock wipes every decrypted Trash, Deleted History, and Version Limit list from RAM.
        vault.lock()
        #expect(browser.trashItems.isEmpty)
        #expect(browser.deletedItems.isEmpty)
        #expect(browser.versionHistoryLimit == VersionHistoryLimits.defaultMaxVersions)
    }

    @Test func utf8BoundaryTruncationAndImageVersionPreview() async throws {
        let fake = FakeVaultClient(seedSamples: false)
        _ = try await unlockedFake(fake)
        let settings = TestSettings()
        let vault = VaultViewModel(client: fake, preferences: settings.prefs)
        #expect(await vault.unlockWithPassword("test-password"))
        let browser = VaultBrowserViewModel(vault: vault, monitor: AlwaysWiFiMonitor())

        // Multi-byte UTF-8 text: 3-byte Thai + 4-byte Emoji + 2-byte Latin
        let multiByte = "สวัสดีชาวโลก🔐🎉🚀éñ" + String(repeating: "ไทย🚀", count: 20)
        let utf8Data = Data(multiByte.utf8)
        let txtOutcome = try await fake.uploadStream(
            request: UploadRequest(
                parentID: VaultNode.rootID, name: "thai.txt", mime: "text/plain",
                size: UInt64(utf8Data.count), conflictPolicy: .overwrite),
            source: TestMemorySource(utf8Data),
            progress: nil,
            cancel: VaultCancellationToken()
        )
        let txtVersions = try await browser.listNodeVersions(id: txtOutcome.node.id)
        let txtVer = try #require(txtVersions.first)

        // Test every possible slice offset across 2-byte, 3-byte, and 4-byte UTF-8 boundaries!
        for cut in 10...45 {
            let preview = await browser.readVersionTextPreview(
                id: txtOutcome.node.id,
                versionSeq: txtVer.versionSeq,
                maxBytes: UInt32(cut)
            )
            let unwrapped = try #require(preview, "Failed UTF-8 boundary decode at maxBytes=\(cut)")
            #expect(multiByte.unicodeScalars.starts(with: unwrapped.unicodeScalars))
            #expect(cut - unwrapped.utf8.count <= 3)
        }

        // Corrupt non-truncated UTF-8 (smaller than maxBytes) must still fail closed (nil).
        let badBytes = Data([0xE0, 0xB8]) // incomplete 3-byte Thai scalar, total file size = 2 < maxBytes (1024)
        let badOutcome = try await fake.uploadStream(
            request: UploadRequest(
                parentID: VaultNode.rootID, name: "corrupt.txt", mime: "text/plain",
                size: UInt64(badBytes.count), conflictPolicy: .overwrite),
            source: TestMemorySource(badBytes),
            progress: nil,
            cancel: VaultCancellationToken()
        )
        let badVer = try #require(try await browser.listNodeVersions(id: badOutcome.node.id).first)
        #expect(await browser.readVersionTextPreview(id: badOutcome.node.id, versionSeq: badVer.versionSeq, maxBytes: 1024) == nil)

        // In-memory image preview for image versions
        let pngData = try TestImages.png(width: 64)
        let imgOutcome = try await fake.uploadStream(
            request: UploadRequest(
                parentID: VaultNode.rootID, name: "snapshot.png", mime: "image/png",
                size: UInt64(pngData.count), conflictPolicy: .overwrite),
            source: TestMemorySource(pngData),
            progress: nil,
            cancel: VaultCancellationToken()
        )
        let imgVer = try #require(try await browser.listNodeVersions(id: imgOutcome.node.id).first)
        #expect(imgVer.isImagePreviewable)
        let cg = try #require(
            await browser.readVersionImagePreview(
                id: imgOutcome.node.id,
                versionSeq: imgVer.versionSeq,
                size: imgVer.size
            )
        )
        #expect(cg.width == 64 && cg.height == 1)
    }

    @Test func searchResultsRefreshOnMutationsAndDebouncedDeletedSearch() async throws {
        let fake = FakeVaultClient()
        _ = try await unlockedFake(fake)
        let settings = TestSettings()
        let vault = VaultViewModel(client: fake, preferences: settings.prefs)
        #expect(await vault.unlockWithPassword("test-password"))
        let browser = VaultBrowserViewModel(vault: vault, monitor: AlwaysWiFiMonitor())
        #expect(await browser.openRoot())

        // Active search query tracks rename, trash, restoreTrash, and restoreNodeVersion.
        await browser.performSearchNow("notes")
        #expect(browser.searchResults.map(\.id) == ["sample-notes"])
        let notes = try #require(browser.searchResults.first)

        #expect(await browser.renameNode(notes, to: "notes-renamed.txt"))
        #expect(browser.searchResults.map(\.name) == ["notes-renamed.txt"])

        #expect(await browser.trashNodes(["sample-notes"]))
        #expect(browser.searchResults.isEmpty)

        #expect(await browser.restoreTrashNodes(["sample-notes"]))
        #expect(browser.searchResults.map(\.id) == ["sample-notes"])

        // Debounced deleted-history search cancels intermediate keystrokes.
        #expect(await browser.trashNodes(["sample-notes"]))
        #expect(await browser.emptyTrash())
        browser.searchDebounceNanos = 30_000_000
        browser.searchDeletedNodes("nomatch-1")
        browser.searchDeletedNodes("nomatch-2")
        browser.searchDeletedNodes("notes-renamed")
        try await eventually {
            !browser.isLoadingDeleted && browser.deletedItems.map(\.id) == ["sample-notes"]
        }
    }

    @Test func duplicatePaginationRowsAdvanceRawOffsetsWithoutInfiniteLoop() async throws {
        final class DuplicatePageFake: FakeVaultClient, @unchecked Sendable {
            override func trashCount() async throws -> UInt64 { 3 }
            override func listTrash(offset: UInt32, limit: UInt32) async throws -> [VaultTrashItem] {
                let a = VaultTrashItem(node: VaultNode(id: "t1", parentID: VaultNode.rootID, name: "a", displayName: "a", kind: .file), trashedSeq: 3)
                let b = VaultTrashItem(node: VaultNode(id: "t2", parentID: VaultNode.rootID, name: "b", displayName: "b", kind: .file), trashedSeq: 2)
                // Simulate concurrent shift: offset 2 returns [b] where b was already on page 1!
                if offset == 0 { return [a, b] }
                if offset == 2 { return [b] }
                return []
            }
            override func deletedNodeCount(parentId: String?) async throws -> UInt64 { 3 }
            override func listDeletedNodes(parentId: String?, query: String?, offset: UInt32, limit: UInt32) async throws -> [VaultDeletedNode] {
                let a = VaultDeletedNode(id: "d1", name: "a", deletedSeq: 3)
                let b = VaultDeletedNode(id: "d2", name: "b", deletedSeq: 2)
                if offset == 0 { return [a, b] }
                if offset == 2 { return [b] }
                return []
            }
        }

        let fake = DuplicatePageFake(seedSamples: false)
        _ = try await unlockedFake(fake)
        let vault = VaultViewModel(client: fake, preferences: TestSettings().prefs)
        #expect(await vault.unlockWithPassword("test-password"))
        let browser = VaultBrowserViewModel(vault: vault, monitor: AlwaysWiFiMonitor())
        browser.pageSize = 2

        await browser.refreshTrash()
        #expect(browser.trashItems.map(\.id) == ["t1", "t2"])
        #expect(browser.hasMoreTrash)
        await browser.loadMoreTrash()
        // Even though page 2 only yielded duplicate "t2" (trashItems.count == 2 < trashTotal == 3),
        // raw nextTrashOffset advanced to 3 >= 3, terminating pagination cleanly!
        #expect(browser.trashItems.map(\.id) == ["t1", "t2"])
        #expect(!browser.hasMoreTrash)

        await browser.refreshDeletedNodes()
        #expect(browser.deletedItems.map(\.id) == ["d1", "d2"])
        #expect(browser.hasMoreDeleted)
        await browser.loadMoreDeletedNodes()
        #expect(browser.deletedItems.map(\.id) == ["d1", "d2"])
        #expect(!browser.hasMoreDeleted)
    }

    @Test func fakeVaultClientParityForAncestorChildTrashAndRestoreVersion() async throws {
        let fake = FakeVaultClient(seedSamples: false)
        _ = try await unlockedFake(fake)

        // 1. Trashing [folder, child] AND [child, folder] deduplicates descendants cleanly.
        for childFirst in [false, true] {
            let dir = try await fake.createFolder(parentId: VaultNode.rootID, name: childFirst ? "DirB" : "DirA")
            let file = try await fake.uploadStream(
                request: UploadRequest(parentID: dir.id, name: "inside.txt", size: 3),
                source: TestMemorySource(Data("abc".utf8)),
                progress: nil,
                cancel: VaultCancellationToken()
            ).node
            let ids = childFirst ? [file.id, dir.id] : [dir.id, file.id]
            let trashedCount = try await fake.trashNodes(ids: ids)
            #expect(trashedCount == 1)
            let listed = try await fake.listTrash(offset: 0, limit: 10)
            #expect(listed.contains(where: { $0.id == dir.id }))
            #expect(!listed.contains(where: { $0.id == file.id }))
        }

        // 2. restoreNodeVersion throws .notFound on unknown versionSeq instead of falling back to last,
        // and removes restored child from trashed ancestor's subtree so purging ancestor leaves child intact!
        let parentDir = try await fake.createFolder(parentId: VaultNode.rootID, name: "ParentTrash")
        let childPayload = Data("precious-child".utf8)
        let childNode = try await fake.uploadStream(
            request: UploadRequest(parentID: parentDir.id, name: "child.txt", size: UInt64(childPayload.count)),
            source: TestMemorySource(childPayload),
            progress: nil,
            cancel: VaultCancellationToken()
        ).node
        let versions = try await fake.listNodeVersions(id: childNode.id)
        let validSeq = try #require(versions.first?.versionSeq)

        _ = try await fake.trashNodes(ids: [parentDir.id])

        await #expect(throws: SsyncClientError.notFound) {
            _ = try await fake.restoreNodeVersion(id: childNode.id, versionSeq: validSeq + 9999)
        }

        let revived = try await fake.restoreNodeVersion(id: childNode.id, versionSeq: validSeq)
        #expect(revived.id == childNode.id)
        #expect(revived.parentID == VaultNode.rootID)

        // Purging the still-trashed parentDir must NOT purge the already-revived child's content!
        _ = try await fake.purgeTrashNodes(ids: [parentDir.id])
        #expect(fake.content(for: childNode.id) == childPayload)
        let deleted = try await fake.listDeletedNodes(parentId: nil, query: nil, offset: 0, limit: 20)
        #expect(!deleted.contains(where: { $0.id == childNode.id }))
    }

    @Test func removeInstanceDirectoriesCleansNonDefaultSlotOnly() async throws {
        let tmp = try TempDirectory()
        let fm = FileManager.default
        let support = tmp.url.appendingPathComponent("Support")
        let tempRoot = tmp.url.appendingPathComponent("Temp")
        let slotID = "inst-0123456789abcdef"

        let slotSupport = support.appendingPathComponent("sSync-instances").appendingPathComponent(slotID)
        let slotTemp = tempRoot.appendingPathComponent("ssync-instances").appendingPathComponent(slotID)
        let defaultSupport = support.appendingPathComponent("sSync")

        try fm.createDirectory(at: slotSupport, withIntermediateDirectories: true)
        try fm.createDirectory(at: slotTemp, withIntermediateDirectories: true)
        try fm.createDirectory(at: defaultSupport, withIntermediateDirectories: true)

        await VaultStoragePaths.removeInstanceDirectories(VaultInstanceSlot.defaultID, applicationSupport: support, temporary: tempRoot)
        #expect(fm.fileExists(atPath: defaultSupport.path))
        #expect(fm.fileExists(atPath: slotSupport.path))

        await VaultStoragePaths.removeInstanceDirectories(slotID, applicationSupport: support, temporary: tempRoot)
        #expect(!fm.fileExists(atPath: slotSupport.path))
        #expect(!fm.fileExists(atPath: slotTemp.path))
        #expect(fm.fileExists(atPath: defaultSupport.path))
    }
}
