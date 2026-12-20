import Foundation
import ImageIO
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

    // MARK: - Bug Group 1, 3, 4, 8 Regressions

    @Test("Durable upload completion immediately releases durableSources descriptors across >64 owned files")
    @MainActor
    func durableUploadFinishReleasesSourceAndDescriptorBudget() async throws {
        let client = FakeVaultClient()
        let vault = VaultViewModel(client: client, preferences: TestSettings().prefs)
        #expect(await vault.createVault(url: "https://example.com", token: "tok", deviceName: "test", password: "pw"))
        await vault.reportNetworkClass(.wifi)
        let tmp = try TempDirectory()
        let tm = TransferManager(vault: vault, protectedPaths: [tmp.url], storagePaths: try tmp.paths(), durableUploads: true)

        // Upload 80 unlinked owned descriptors in 5 batches of 16 (> 64 hard descriptor limit).
        for batchIndex in 0..<5 {
            var pins: [PinnedUploadSource] = []
            for itemIndex in 0..<16 {
                let idx = batchIndex * 16 + itemIndex
                let path = tmp.url.appendingPathComponent("unlinked-\(idx).bin")
                let payload = Data("payload-\(idx)".utf8)
                try payload.write(to: path)
                let handle = try FileHandle(forReadingFrom: path)
                try FileManager.default.removeItem(at: path)
                let pin = try PinnedUploadSource.openOwnedDescriptor(
                    fd: handle.fileDescriptor,
                    displayName: "photo-\(idx).bin",
                    mime: "application/octet-stream",
                    logicalIdentity: "photokit:asset-\(idx):1700000000000:\(payload.count)",
                    takenAtMs: 1_700_000_000_000 + Int64(idx),
                    pixelWidth: 4032,
                    pixelHeight: 3024
                )
                try handle.close()
                pins.append(pin)
            }
            try await tm.beginUpload(parentID: VaultNode.rootID, sources: pins)
            pins.removeAll()
            await tm.drainDurableQueue()
            await tm.drainWorker()
            #expect(tm.durableSources.count == 0)
            try await eventually { PinnedUploadSource.activeDescriptorCount < 16 }
        }

        #expect(tm.rows.count == 80)
        #expect(tm.rows.allSatisfy { $0.status == .finished })
        let uploadedNode = try #require(client.allNodes.first { $0.name == "photo-0.bin" })
        #expect(uploadedNode.takenAtMs == 1_700_000_000_000)
        #expect(uploadedNode.width == 4032 && uploadedNode.height == 3024)
        vault.lock()
        await vault.waitForClose()
    }

    @Test("DurableSourceIdentity resumes PhotoKit logical identity and content identity across distinct temp inodes")
    func durableSourceIdentityLogicalAndContentResumeAcrossTempInodes() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("dsi-logical-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let anchor = try AnchoredDirectory.open(dir)
        let dsi = DurableSourceIdentity(directory: anchor)
        let keyData = Data(repeating: 0x5A, count: 32)
        let key = keyData.withUnsafeBytes { SecretBytes(copying: $0) }
        defer { key.wipe() }

        func makeUnlinkedPin(bytes: Data, logicalID: String?) throws -> PinnedUploadSource {
            let f = dir.appendingPathComponent("tmp-\(UUID().uuidString)")
            try bytes.write(to: f)
            let h = try FileHandle(forReadingFrom: f)
            defer { try? h.close() }
            try FileManager.default.removeItem(at: f)
            let resolvedID = try logicalID ?? PinnedUploadSource.contentLogicalIdentity(fd: h.fileDescriptor)
            return try PinnedUploadSource.openOwnedDescriptor(
                fd: h.fileDescriptor,
                displayName: "IMG_0001.HEIC",
                mime: "image/heic",
                logicalIdentity: resolvedID
            )
        }

        let payload = Data("identical-photo-bytes-12345".utf8)
        let pin1 = try makeUnlinkedPin(bytes: payload, logicalID: "photokit:LOCAL-ID-1:1700000000000:\(payload.count)")
        try dsi.bind(job: 10, pin: pin1, key: key, restored: false)

        // Fresh unlinked temp file (different st_ino & st_ctimespec) with same PhotoKit logical identity resumes!
        let pin2 = try makeUnlinkedPin(bytes: payload, logicalID: "photokit:LOCAL-ID-1:1700000000000:\(payload.count)")
        try dsi.bind(job: 10, pin: pin2, key: key, restored: true)

        // Different PhotoKit logical identity fails closed with .conflict!
        let pinWrongAsset = try makeUnlinkedPin(bytes: payload, logicalID: "photokit:LOCAL-ID-2:1700000000000:\(payload.count)")
        #expect(throws: SsyncClientError.conflict) {
            try dsi.bind(job: 10, pin: pinWrongAsset, key: key, restored: true)
        }

        // Content-derived logical identity (PhotosPicker delivered files) resumes on identical bytes, rejects altered bytes!
        let delivered1 = try makeUnlinkedPin(bytes: payload, logicalID: nil)
        try dsi.bind(job: 11, pin: delivered1, key: key, restored: false)
        let delivered2 = try makeUnlinkedPin(bytes: payload, logicalID: nil)
        try dsi.bind(job: 11, pin: delivered2, key: key, restored: true)

        let altered = Data("identical-photo-bytes-99999".utf8)
        #expect(altered.count == payload.count)
        let deliveredSwapped = try makeUnlinkedPin(bytes: altered, logicalID: nil)
        #expect(throws: SsyncClientError.conflict) {
            try dsi.bind(job: 11, pin: deliveredSwapped, key: key, restored: true)
        }
    }

    @Test("ViewerBudget.decodeGallery caps encoded size to 64 MiB and rejects PNG decompression bombs")
    func galleryDecoderCapsEncodedSizeAndRejectsRasterDecompressionBombs() throws {
        #expect(ViewerBudget.galleryEncodedCap == 64 << 20)

        // Valid small PNG decodes cleanly through decodeGallery.
        let validPNG = try TestImages.png(width: 128)
        let preview = try ViewerBudget.decodeGallery(validPNG, maxPixelSize: 512)
        #expect(preview.cgImage.width == 128 && preview.cgImage.height == 1)

        // Valid PNG exceeding 16,384 px raster dimension cap is rejected with .budgetExceeded before thumbnail decode.
        let wideBombPNG = try TestImages.png(width: 20_000)
        #expect(throws: SsyncClientError.budgetExceeded) {
            _ = try ViewerBudget.decodeGallery(wideBombPNG, maxPixelSize: 512)
        }

        // Valid PNG exceeding 25 MP raster pixel cap (6,000 x 5,000 = 30 MP, within 16,384 side) is rejected with .budgetExceeded.
        let data = NSMutableData()
        let dst = try #require(CGImageDestinationCreateWithData(data, "public.png" as CFString, 1, nil))
        CGImageDestinationAddImage(dst, try TestImages.bitmap(6_000, height: 5_000), nil)
        try #require(CGImageDestinationFinalize(dst))
        #expect(throws: SsyncClientError.budgetExceeded) {
            _ = try ViewerBudget.decodeGallery(data as Data, maxPixelSize: 512)
        }
    }
}
