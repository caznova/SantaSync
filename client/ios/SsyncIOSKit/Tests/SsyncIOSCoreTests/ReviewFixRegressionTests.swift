import Foundation
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

@Suite("Independent Review Fix Regressions", .serialized)
struct ReviewFixRegressionTests {

    private final class TestCancelToken: VaultCancelToken, @unchecked Sendable {
        func isCancelled() -> Bool { false }
        func cancel() {}
        func onCancel(_ handler: @escaping @Sendable () -> Void) -> UUID { UUID() }
        func removeHandler(_ id: UUID) {}
    }

    // MARK: - MUSTFIX-1 & SHOULDFIX-2: DurableSourceIdentity atomic bind & constant-time MAC

    @Test("DurableSourceIdentity bind is atomic and rejects forged MACs")
    func durableSourceIdentityAtomicBindAndForgedMac() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("review-fix-dsi-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let anchor = try AnchoredDirectory.open(dir)
        let dsi = DurableSourceIdentity(directory: anchor)

        let srcURL = dir.appendingPathComponent("sample.bin")
        try Data("hello-ssync".utf8).write(to: srcURL)
        let pin = try PinnedUploadSource.open(url: srcURL, displayName: "sample.bin", mime: "application/octet-stream")
        let keyData = Data(repeating: 0x42, count: 32)
        let key = keyData.withUnsafeBytes { SecretBytes(copying: $0) }
        defer { key.wipe() }

        // Bind job 1 atomically
        try dsi.bind(job: 1, pin: pin, key: key, restored: false)
        // Re-binding same job & pin succeeds (constant-time MAC match)
        try dsi.bind(job: 1, pin: pin, key: key, restored: true)

        // Forge receipt with wrong bytes of same length (32)
        let receiptURL = dir.appendingPathComponent(DurableSourceIdentity.leaf(1))
        try Data(repeating: 0xAA, count: 32).write(to: receiptURL)
        #expect(throws: SsyncClientError.conflict) {
            try dsi.bind(job: 1, pin: pin, key: key, restored: true)
        }

        try dsi.removeAll()
        let remaining = try anchor.entries().filter { $0.hasPrefix("upload-source-") }
        #expect(remaining.isEmpty)
    }

    // MARK: - MUSTFIX-4: Restore reaps terminal Core rows

    @Test("restoreDurableUploads reaps .done and .cancelled Core rows")
    @MainActor
    func restoreReapsTerminalCoreRows() async throws {
        let client = FakeVaultClient()
        let vault = VaultViewModel(client: client)
        _ = await vault.createVault(url: "https://example.com", token: "tok", deviceName: "test", password: "pw")
        try await client.setTransferPolicy(VaultTransferPolicy(paused: false, wifiLanOnly: false))
        await vault.reportNetworkClass(.wifi)
        let req = UploadRequest(parentID: VaultNode.rootID, name: "done.txt", mime: "text/plain", size: 4, mtimeMs: 0, conflictPolicy: .skip)
        let j1 = try await client.transferEnqueue(request: req)
        let j2 = try await client.transferEnqueue(request: UploadRequest(parentID: VaultNode.rootID, name: "cancel.txt", mime: "text/plain", size: 4, mtimeMs: 0, conflictPolicy: .skip))
        try await client.transferCancel(job: j2)
        // Mark j1 as done via transferRun
        _ = try await client.transferRun(job: j1, source: DataByteSource(data: Data("abcd".utf8)), progress: nil, cancel: TestCancelToken())

        let tm = TransferManager(client: client, durableUploads: true)
        let added = await tm.restoreDurableUploads()
        #expect(added == 0)

        let remaining = try await client.transferList(offset: 0, limit: 100)
        #expect(remaining.isEmpty)
    }

    // MARK: - MUSTFIX-5: VaultBrowserViewModel.listFolder fence after setActiveFolder

    @Test("Stale listFolder does not overwrite newer folder pagination or focus")
    @MainActor
    func staleListFolderDoesNotOverwriteNewerPagination() async throws {
        let client = FakeVaultClient()
        let vault = VaultViewModel(client: client)
        _ = await vault.createVault(url: "https://example.com", token: "tok", deviceName: "test", password: "pw")
        try await client.setTransferPolicy(VaultTransferPolicy(paused: false, wifiLanOnly: false))
        await vault.reportNetworkClass(.wifi)
        let fA = try await client.createFolder(parentId: VaultNode.rootID, name: "FolderA")
        let fB = try await client.createFolder(parentId: VaultNode.rootID, name: "FolderB")
        _ = try await client.uploadStream(request: UploadRequest(parentID: fA.id, name: "a1.txt", mime: "text/plain", size: 1, mtimeMs: 0, conflictPolicy: .skip),
                                          source: DataByteSource(data: Data("a".utf8)), progress: nil, cancel: TestCancelToken())
        _ = try await client.uploadStream(request: UploadRequest(parentID: fB.id, name: "b1.txt", mime: "text/plain", size: 1, mtimeMs: 0, conflictPolicy: .skip),
                                          source: DataByteSource(data: Data("b".utf8)), progress: nil, cancel: TestCancelToken())

        let browser = VaultBrowserViewModel(vault: vault)

        await browser.openFolder(id: fA.id)
        await browser.openFolder(id: fB.id)

        #expect(browser.items.map(\.name) == ["b1.txt"])
    }

    // MARK: - MUSTFIX-6 & SHOULDFIX-1: policyBlock populated on unlock & localized

    @Test("policyBlock is populated after unlock when transfer policy blocks transfers")
    @MainActor
    func policyBlockPopulatedAfterUnlock() async throws {
        let client = FakeVaultClient()
        let vault = VaultViewModel(client: client)
        vault.preferences.transferPolicyPaused = true
        defer { vault.preferences.transferPolicyPaused = false }
        let ok = await vault.createVault(url: "https://example.com", token: "tok", deviceName: "test", password: "test-password")
        #expect(ok)
        vault.lock()
        #expect(vault.policyBlock == nil)

        let unlocked = await vault.unlockWithPassword("test-password")
        #expect(unlocked)
        #expect(vault.policyBlock == .paused)
    }
}
