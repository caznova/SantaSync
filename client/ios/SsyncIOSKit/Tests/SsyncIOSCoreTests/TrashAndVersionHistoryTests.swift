import Foundation
import Testing
@testable import SsyncIOSCore
import SsyncIOSFake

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
}
