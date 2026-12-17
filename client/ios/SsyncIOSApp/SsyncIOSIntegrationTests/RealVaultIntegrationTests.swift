import Network
import XCTest
@testable import SsyncIOSCore
@testable import SsyncIOS

final class RealVaultIntegrationTests: XCTestCase {
    @MainActor private func waitForInitialStats(_ vault: VaultViewModel) async throws {
        // Join schedules maintenance -> stats asynchronously. Let that initial request
        // settle before issuing another refresh: its statsSeq can supersede our reply.
        // Fail at the deadline rather than silently skipping the remaining assertions.
        let deadline = ContinuousClock.now.advanced(by: .seconds(5))
        while vault.serverStats == nil, ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(20))
        }
        _ = try XCTUnwrap(vault.serverStats, "Post-join stats did not arrive")
    }

    @MainActor func testLockDuringQueuedDurableReceiptBind() async throws {
        let url = try XCTUnwrap(FixtureEnv.string("SSYNC_QUEUE_URL"))
        let credential = try XCTUnwrap(FixtureEnv.string("SSYNC_QUEUE_TOKEN"))
        try await TestSupport.withRealContainer("queued-lock") { container in
            let vault = container.vault
            let client = try XCTUnwrap(container.client as? RealVaultClient)
            vault.preferences.transferPolicyPaused = true
            defer { vault.preferences.transferPolicyPaused = false }
            let created = await vault.createVault(url: url, token: credential, deviceName: "queued-lock", password: "local")
            XCTAssertTrue(created); guard created else { return }
            let transfers = container.transfers
            let source = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
            try Data([1]).write(to: source); defer { try? FileManager.default.removeItem(at: source) }
            for explicit in [false, true] {
                let entered = expectation(description: "receipt lock acquired")
                let release = DispatchSemaphore(value: 0)
                DispatchQueue.global().async {
                    client.journalDirLock.withLock { entered.fulfill(); _ = release.wait(timeout: .now() + 30) }
                }
                await fulfillment(of: [entered], timeout: 5)
                defer { release.signal() }
                try await transfers.beginUpload(parentID: VaultNode.rootID, specs: [
                    .init(sourceURL: source, name: "first-\(explicit)", size: 1),
                    .init(sourceURL: source, name: "second-\(explicit)", size: 1)])
                let deadline = ContinuousClock.now + .seconds(5)
                while try await client.transferList(offset: 0, limit: 100).count != 2 {
                    guard ContinuousClock.now < deadline else { XCTFail("Enqueues never committed"); return }
                    try await Task.sleep(for: .milliseconds(10))
                }
                let barrier = transfers.durableEnqueueBarrier()
                let row = try XCTUnwrap(transfers.rows.first { $0.name == "second-\(explicit)" })
                XCTAssertEqual(row.status, .queued)
                if explicit {
                    transfers.cancelItem(row.id)
                    XCTAssertEqual(transfers.rows.first { $0.id == row.id }?.status, .cancelling)
                    transfers.clearFinished()
                    XCTAssertTrue(transfers.rows.contains { $0.id == row.id })
                }
                vault.lock(); release.signal(); await vault.waitForClose()
                let unlocked = await vault.unlockWithPassword("local")
                XCTAssertTrue(unlocked); guard unlocked else { return }
                await barrier.value; await transfers.drainWorker(); await transfers.drainDurableQueue()
                let jobs = try await client.transferList(offset: 0, limit: 100)
                XCTAssertEqual(jobs.count, 2)
                XCTAssertTrue(jobs.allSatisfy { $0.state == .queued })
                let restored = await transfers.restoreDurableUploads()
                // AppContainer may already have restored them in its onOpen task.
                XCTAssertEqual(transfers.rows.count, 2)
                XCTAssertTrue(transfers.rows.allSatisfy { $0.status == .paused })
                print("QUEUED explicit=\(explicit) states=\(jobs.map(\.state)) restored=\(restored)")
                // Deliberate successor-session cleanup, only after preservation assertions.
                transfers.cancelAll(); await transfers.drainDurableQueue()
                vault.lock(); await vault.waitForClose()
                let cleaned = await vault.unlockWithPassword("local")
                XCTAssertTrue(cleaned)
                _ = await transfers.restoreDurableUploads() // serialized terminal reaping
                let remaining = try await client.transferList(offset: 0, limit: 100)
                XCTAssertTrue(remaining.isEmpty)
            }
        }
    }

    @MainActor func testDurableDriverHeldBlobReply() async throws {
        let url = try XCTUnwrap(FixtureEnv.string("SSYNC_DURABLE_PEER"))
        let credential = try XCTUnwrap(FixtureEnv.string("SSYNC_DURABLE_TOKEN"))
        func control(_ op: String) async throws -> Int {
            let (data, _) = try await URLSession.shared.data(from: XCTUnwrap(URL(string: url + "/probe/" + op)))
            return try XCTUnwrap(Int(String(decoding: data, as: UTF8.self)))
        }
        try await TestSupport.withRealContainer("held-driver") { container in
            let vault = container.vault, client = container.client
            let created = await vault.createVault(url: url, token: credential, deviceName: "held-driver", password: "local")
            XCTAssertTrue(created, vault.errorMessages.joined(separator: "; ")); guard created else { return }
            for explicit in [false, true] {
                let name = "held-\(explicit)", token = VaultCancellationToken()
                let base = try await client.syncNow().headSeq
                let job = try await client.transferEnqueue(request: UploadRequest(parentID: VaultNode.rootID, name: name, size: 1))
                _ = try await control("arm")
                let lease = try vault.gate.acquire()
                let driver = Task { try await lease.call {
                    try await client.transferRun(job: job, source: DataByteSource(data: Data([explicit ? 1 : 2])), progress: nil, cancel: token)
                } }
                let deadline = ContinuousClock.now + .seconds(6)
                while try await control("held") == 0 {
                    guard ContinuousClock.now < deadline else { token.cancel(); XCTFail("Blob reply never reached barrier"); return }
                    try await Task.sleep(for: .milliseconds(10))
                }
                let start = ContinuousClock.now
                if explicit {
                    token.cancel(); _ = await driver.result
                    try await client.transferCancel(job: job)
                }
                vault.lock(); await vault.waitForClose()
                let unlocked = await vault.unlockWithPassword("local")
                XCTAssertTrue(unlocked); guard unlocked else { return }
                _ = await driver.result
                let elapsed = start.duration(to: .now)
                print("HELD explicit=\(explicit) interrupt+lock+unlock=\(elapsed) head=\(base)")
                XCTAssertLessThan(elapsed, .seconds(5))
                // Lock alone retires the driver, not the durable intent. Discard that
                // row under the successor before testing late-reply resurrection.
                if !explicit { try await client.transferCancel(job: job) }
                _ = try await control("release")
                let replyDeadline = ContinuousClock.now + .seconds(2)
                while try await control("replied") == 0 {
                    guard ContinuousClock.now < replyDeadline else { XCTFail("No late reply attempt"); return }
                    try await Task.sleep(for: .milliseconds(10))
                }
                vault.lock(); await vault.waitForClose()
                let reopened = await vault.unlockWithPassword("local"); XCTAssertTrue(reopened)
                let after = try await client.syncNow().headSeq
                let jobs = try await client.transferList(offset: 0, limit: 100)
                let writes = try await control("writes")
                print("REOPEN explicit=\(explicit) head=\(after) lateWrites=\(writes) row=\(String(describing: jobs.first { $0.id == job }?.state))")
                XCTAssertEqual(after, base); XCTAssertEqual(writes, 0)
                XCTAssertFalse(jobs.contains { $0.id == job && $0.state != .cancelled })
            }
        }
    }

    @MainActor func testLateV2MovePreflightAndResealAfterReopen() async throws {
        let token = try XCTUnwrap(FixtureEnv.string("SSYNC_MF4_TOKEN"))
        let ids = (1...1001).map { String(format: "%032x", $0) }
        let dest = String(format: "%032x", 1002)
        for supported in [false, true] {
            let url = try XCTUnwrap(FixtureEnv.string(supported ? "SSYNC_MF4_YES" : "SSYNC_MF4_NO"))
            try await TestSupport.withRealContainer("mf4-\(supported)") { container in
                let vault = container.vault, client = container.client
                let joined = await vault.joinVault(url: url, token: token, deviceName: "mf4-ios", password: "mf4-test-password")
                XCTAssertTrue(joined); guard joined else { return }
                await vault.syncNow()
                func children(_ parent: String) async throws -> [VaultNode] {
                    var nodes: [VaultNode] = []
                    while true {
                        let page = try await client.listChildren(parentId: parent, sort: .name, descending: false, offset: UInt32(nodes.count), limit: 200)
                        if page.isEmpty { return nodes }; nodes += page
                    }
                }
                let root = try await children(VaultNode.rootID)
                XCTAssertEqual(Set(root.map(\.id)), Set(ids + [dest]))
                if supported {
                    let moved = try await client.moveNodes(ids: ids, destParentId: dest)
                    XCTAssertEqual(Set(moved.map(\.id)), Set(ids))
                    _ = try await client.renameNode(id: ids[0], newName: "legacy-renamed")
                    _ = try await client.renameNode(id: ids[1000], newName: "v2-renamed")
                } else {
                    do { _ = try await client.moveNodes(ids: ids, destParentId: dest); XCTFail("Unsupported move accepted") }
                    catch SsyncClientError.invalidArgument { }
                }
                vault.lock(); await vault.waitForClose()
                let reopened = await vault.unlockWithPassword("mf4-test-password")
                XCTAssertTrue(reopened); guard reopened else { return }
                let after = try await children(VaultNode.rootID), inside = try await children(dest)
                if supported {
                    XCTAssertEqual(after.map(\.id), [dest]); XCTAssertEqual(Set(inside.map(\.id)), Set(ids))
                    XCTAssertEqual(inside.first { $0.id == ids[0] }?.name, "legacy-renamed")
                    XCTAssertEqual(inside.first { $0.id == ids[1000] }?.name, "v2-renamed")
                    let legacy = try await client.readFileRange(id: ids[0], offset: 0, len: 1)
                    let boundary = try await client.readFileRange(id: ids[1000], offset: (16 << 20) - 1, len: 2)
                    XCTAssertEqual(legacy, Data([0x4c])); XCTAssertEqual(boundary, Data([0x41, 0x42]))
                } else {
                    XCTAssertEqual(root, after); XCTAssertTrue(inside.isEmpty)
                }
            }
        }
    }

    func testFixtureResponsePreservesEndToEndHeaders() throws {
        let headers = ["ETag": "vault-hash", "Content-Range": "bytes 0-3/10",
                       "X-Ssync-Blob-Hash": "blob-hash", "Content-Type": "application/octet-stream",
                       "Content-Length": "999", "Transfer-Encoding": "chunked",
                       "Connection": "keep-alive, X-Hop", "X-Hop": "private", "Keep-Alive": "timeout=5"]
        let body = Data([0, 1, 2, 255])
        let response = ReadOnlyFixturePeer.responseBytes(status: 206, headers: headers, body: body)
        let delimiter = try XCTUnwrap(response.range(of: Data("\r\n\r\n".utf8)))
        let head = String(decoding: response[..<delimiter.lowerBound], as: UTF8.self)
        for field in ["ETag: vault-hash", "Content-Range: bytes 0-3/10", "X-Ssync-Blob-Hash: blob-hash",
                      "Content-Type: application/octet-stream", "Content-Length: 4", "Connection: close"] {
            XCTAssertTrue(head.contains("\r\n" + field), field)
        }
        for field in ["Transfer-Encoding:", "Keep-Alive:", "X-Hop:", "Content-Length: 999"] {
            XCTAssertFalse(head.contains(field), field)
        }
        XCTAssertEqual(Data(response[delimiter.upperBound...]), body)
        let headResponse = ReadOnlyFixturePeer.responseBytes(status: 200, headers: headers, body: Data(), headLength: 10)
        XCTAssertTrue(String(decoding: headResponse, as: UTF8.self).contains("Content-Length: 10\r\n"))
        XCTAssertTrue(headResponse.suffix(4) == Data("\r\n\r\n".utf8))
    }

    @MainActor func testContainerServerStatsAndReadOnlyToken() async throws {
        let endpoint = try FixtureEndpoint.prepopulated()
        let peer = try ReadOnlyFixturePeer(upstream: endpoint.url)
        defer { peer.cancel() }
        let ready = XCTestExpectation(description: "Loopback peer listening")
        peer.start(ready: ready)
        await fulfillment(of: [ready], timeout: 5)
        let url = try XCTUnwrap(peer.url)

        try await TestSupport.withRealContainer("read-only") { container in
            let client = container.client, vault = container.vault
            let legacy = try await client.probeServer(url: endpoint.url, token: endpoint.token)
            XCTAssertNil(legacy.diskFreeBytes); XCTAssertNil(legacy.diskTotalBytes); XCTAssertNil(legacy.diskWarning)
            XCTAssertNil(legacy.lastScrubMs); XCTAssertNil(legacy.scrubCorruptCount)
            let joined = await vault.joinVault(url: url, token: endpoint.token, deviceName: "read-only-itest", password: endpoint.password)
            XCTAssertTrue(joined)
            guard joined else { return }
            try await waitForInitialStats(vault)
            await vault.syncNow(); await vault.refreshServerStats(); await vault.refreshMaintenance()
            let stats = try XCTUnwrap(vault.serverStats)
            XCTAssertEqual(stats.logHead, legacy.logHead)
            XCTAssertEqual(stats.diskFreeBytes, 1 << 30); XCTAssertEqual(stats.diskTotalBytes, 128 << 30)
            XCTAssertEqual(stats.diskWarning, true)
            XCTAssertEqual(stats.lastScrubMs, 1_700_000_000_000); XCTAssertEqual(stats.scrubCorruptCount, 2)
            XCTAssertNil(vault.maintenanceFeatures)
            XCTAssertFalse(vault.isReadOnlySession)
            XCTAssertFalse(vault.isOffline)

            let denied = await container.browser.createFolder(named: "rejected-" + UUID().uuidString)
            XCTAssertNil(denied)
            XCTAssertTrue(vault.isReadOnlySession)
            XCTAssertEqual(container.browser.lastError, SsyncClientError.readOnly.message)
            XCTAssertEqual(VaultMessage.key(for: SsyncClientError.readOnly), "error.readOnly")
            XCTAssertEqual(VaultMessage.localized(SsyncClientError.readOnly.message), String(localized: "error.readOnly"))
            await vault.publishCheckpoint(); await vault.declareGcPlan()
            XCTAssertNil(vault.checkpointOutcome); XCTAssertNil(vault.gcInspection)

            await container.browser.openRoot()
            XCTAssertTrue(container.browser.items.contains { $0.displayName == "ภาพถ่าย" })
            await container.browser.performSearchNow("ทะเล")
            let photo = try XCTUnwrap(container.browser.searchResults.first { $0.displayName == "ทะเล.jpg" })
            // Exercise range reads through the peer as well as vault ETag validation at join.
            let large = try await TestSupport.lookup(client, path: ["ภาพถ่าย", "2025", "many-chunks.bin"])
            let offset = 4 * 1024 * 1024 - 3
            let range = try await client.readFileRange(id: large.id, offset: UInt64(offset), len: 512)
            XCTAssertEqual(range, FixtureBytes.manyChunksRange(offset: offset, count: 512))
            await container.togglePin(photo)
            let pins = try await client.listPins(offset: 0, limit: 20)
            XCTAssertTrue(pins.contains { $0.node.id == photo.id })
            let staged = try await container.shareExporter.stage(node: photo)
            let image = try Data(contentsOf: staged)
            try await container.shareExporter.deleteOnCompletion(staged).get()
            XCTAssertEqual(Array(image.prefix(2)), [0xff, 0xd8])
            vault.lock(); await vault.waitForClose()
            XCTAssertFalse(vault.isReadOnlySession)
            XCTAssertNil(vault.serverStats)
            let paths = container.paths
            XCTAssertTrue(try FileManager.default.contentsOfDirectory(atPath: paths.shareStagingDir.path).isEmpty)
            let scanner = PlaintextScanner(strings: [url, endpoint.token, endpoint.password, photo.name], binary: [image])
            XCTAssertGreaterThan(try scanner.scan(paths.dataDir), 0)
            _ = try scanner.scan(paths.cacheDir)
        }
    }

    @MainActor func testContainerMaintenanceTrustAndErase() async throws {
        let storage = try FixtureEndpoint.storageIfPresent()
        let endpoint = try storage ?? FixtureEndpoint.prepopulated()
        try await TestSupport.withRealContainer("maintenance") { container in
            let vault = container.vault
            let joined = await vault.joinVault(url: endpoint.url, token: endpoint.token, deviceName: "maintenance-itest",
                                               password: endpoint.password, trustCheckpoint: true)
            XCTAssertTrue(joined)
            XCTAssertTrue(vault.checkpointTrust)
            try await waitForInitialStats(vault)
            await vault.syncNow(); await vault.refreshMaintenance(); await vault.refreshServerStats()
            let stats = try XCTUnwrap(vault.serverStats)
            if storage != nil {
                XCTAssertEqual(vault.maintenanceFeatures, .init(checkpoint: true, maxCheckpointBytes: 16 << 20, gc: .plan))
                await vault.publishCheckpoint()
                guard case .published(let sequence, _) = vault.checkpointOutcome else { return XCTFail("Expected a published checkpoint") }
                XCTAssertEqual(sequence, stats.logHead)
            } else {
                XCTAssertNil(vault.maintenanceFeatures)
            }
            await vault.loadGcLivePreview()
            let preview = try XCTUnwrap(vault.gcPreview)
            XCTAssertGreaterThan(preview.liveIds, 0)
            XCTAssertEqual(preview.cursor, stats.logHead)
            await vault.declareGcPlan()
            if storage != nil {
                guard case .done(let report) = vault.gcInspection else { return XCTFail("Expected a GC report") }
                XCTAssertEqual(report.declaredIds, preview.liveIds)
                XCTAssertFalse(report.status.sweepable)
            } else {
                XCTAssertEqual(vault.gcInspection, .unsupported)
            }
            await vault.previewManagedSweep()
            XCTAssertTrue(vault.managedUnsupported)
            XCTAssertTrue(vault.managedPending.isEmpty)
            vault.lock(); await vault.waitForClose()
            XCTAssertFalse(vault.checkpointTrust)
            XCTAssertNil(vault.maintenanceFeatures); XCTAssertNil(vault.checkpointOutcome)
            XCTAssertNil(vault.gcPreview); XCTAssertNil(vault.gcInspection)
            XCTAssertNil(vault.managedPreview); XCTAssertNil(vault.sweepOutcome)

            let paths = container.paths
            let scanner = PlaintextScanner(strings: [endpoint.url, endpoint.token, endpoint.password, "many-chunks.bin"], binary: [])
            XCTAssertGreaterThan(try scanner.scan(paths.dataDir), 0)
            let unlocked = await vault.unlockWithPassword(endpoint.password)
            XCTAssertTrue(unlocked)
            XCTAssertFalse(vault.checkpointTrust)
        }
    }

    func testJoinPrepopulatedVaultFullAPI() async throws {
        let endpoint = try FixtureEndpoint.prepopulated()
        let paths = try TestSupport.uniquePaths("join")
        let client = try await RealVaultClient.open(paths: paths)
        let root = VaultNode.rootID
        let info = try await client.probeServer(url: endpoint.url, token: endpoint.token)
        XCTAssertTrue(info.vaultInitialized)
        await TestSupport.assertState(client, .notConfigured)
        try await client.joinVault(url: endpoint.url, token: endpoint.token, deviceName: "itest-iphone", password: endpoint.password)
        try await client.lock()
        await TestSupport.assertState(client, .locked)
        try await client.unlockWithPassword(password: endpoint.password)
        await TestSupport.assertState(client, .unlocked)
        let sync = try await client.syncNow()
        XCTAssertEqual(sync.rejectedRecords, 0)

        let folder = try await TestSupport.lookup(client, path: ["ภาพถ่าย", "2025"])
        let children = try await client.listChildren(parentId: folder.id, sort: .name, descending: false, offset: 0, limit: 100)
        let sea = try XCTUnwrap(children.first { $0.displayName == "ทะเล.jpg" })
        XCTAssertEqual(sea.width, 96)
        XCTAssertEqual(sea.height, 72)
        let big = try XCTUnwrap(children.first { $0.displayName == "many-chunks.bin" })
        for (query, id) in [("ทะเล", sea.id), ("chunks", big.id)] {
            let results = try await client.search(query: query, offset: 0, limit: 20)
            XCTAssertTrue(results.contains { $0.id == id })
        }
        XCTAssertEqual(big.size, 3 * 4 * 1024 * 1024 + 123)
        let head = try await client.readFile(id: big.id, offset: 0, len: 4096)
        XCTAssertEqual(head, FixtureBytes.manyChunksRange(offset: 0, count: 4096))
        let offset = 4 * 1024 * 1024 - 3
        let across = try await client.readFileRange(id: big.id, offset: UInt64(offset), len: 512)
        XCTAssertEqual(across, FixtureBytes.manyChunksRange(offset: offset, count: 512))
        let tail = try await client.readFile(id: big.id, offset: big.size - 123, len: 123)
        XCTAssertEqual(tail, FixtureBytes.manyChunksRange(offset: Int(big.size) - 123, count: 123))
        let reader = try await client.openSnapshot(id: big.id).reader
        XCTAssertEqual(try reader.size(), big.size)
        XCTAssertEqual(try reader.read(offset: 0, len: 64), head.prefix(64))
        let jpeg = try await client.readFile(id: sea.id, offset: 0, len: 16)
        XCTAssertEqual(Array(jpeg.prefix(2)), [0xff, 0xd8])

        let parent = try await client.createFolder(parentId: root, name: "itest-work")
        let sub = try await client.createFolder(parentId: parent.id, name: "sub")
        let leaf = try await client.createFolder(parentId: sub.id, name: "leaf")
        let renamed = try await client.renameNode(id: leaf.id, newName: "renamed")
        XCTAssertEqual(renamed.displayName, "renamed")
        do {
            _ = try await client.moveNodes(ids: [sub.id], destParentId: leaf.id)
            XCTFail("cycle accepted")
        } catch let error as SsyncClientError {
            guard case .conflict = error else { throw error }
        }
        let moved = try await client.moveNodes(ids: [leaf.id], destParentId: parent.id)
        XCTAssertEqual(moved.first?.parentID, parent.id)
        let deleted = try await client.deleteNodes(ids: [leaf.id, sub.id])
        XCTAssertEqual(deleted, 2)

        func upload(_ body: String, _ policy: ConflictPolicy) async throws -> UploadOutcome {
            try await TestSupport.upload(client, parent: parent.id, name: "probe.txt", mime: "text/plain", data: Data(body.utf8), policy: policy)
        }
        let initial = try await upload("probe-body", .skip)
        let candidates = ["probe.txt", "fresh.txt"].map { UploadCandidate(relativePath: $0, kind: .file, size: 12, mtimeMs: 0) }
        let conflicts = try await client.checkUploadConflicts(parentId: parent.id, candidates: candidates)
        XCTAssertEqual(conflicts.map(\.relativePath), ["probe.txt"])
        XCTAssertEqual(conflicts.first?.conflictKind, .sameName)
        let skip = try await upload("version-b", .skip)
        XCTAssertEqual(skip.status, .skipped)
        let original = try await client.readFile(id: initial.node.id, offset: 0, len: 64)
        XCTAssertEqual(original, Data("probe-body".utf8))
        let overwrite = try await upload("version-b", .overwrite)
        XCTAssertEqual(overwrite.status, .overwritten)
        let replaced = try await client.readFile(id: overwrite.node.id, offset: 0, len: 64)
        XCTAssertEqual(replaced, Data("version-b".utf8))
        let keep = try await upload("version-c", .keepBoth)
        XCTAssertEqual(keep.status, .keptBoth)
        XCTAssertNotEqual(keep.node.id, overwrite.node.id)
        let cancel = VaultCancellationToken()
        cancel.cancel()
        do {
            _ = try await TestSupport.upload(client, parent: parent.id, name: "cancelled.txt", mime: "text/plain", data: Data("nope".utf8), cancel: cancel)
            XCTFail("cancelled upload succeeded")
        } catch SsyncClientError.cancelled {}

        let password = "itest-new-pass-91827"
        try await client.changePassword(auth: .currentPassword(endpoint.password), newPassword: password)
        try await client.lock()
        try await client.unlockWithPassword(password: password)
        let key = try await client.exportSessionKey()
        XCTAssertEqual(key.count, 32)
        try await client.lock()
        try await client.unlockWithSessionKey(key: key)
        await TestSupport.assertState(client, .unlocked)

        try await client.setPinned(id: sea.id, pinned: true)
        let pins = try await client.listPins(offset: 0, limit: 100)
        XCTAssertTrue(pins.contains { $0.node.displayName == "ทะเล.jpg" })
        let progress = try await client.pinDownloadStep(maxBytes: 32 * 1024 * 1024)
        XCTAssertEqual(progress.failedFiles, 0)
        XCTAssertTrue(progress.done)
        _ = try await client.evictCache(bytesToFree: 1024 * 1024)
        _ = try await client.clearCache()
        let storage = try await client.storageStats()
        XCTAssertGreaterThan(storage.pinnedBytes, 0)
        let server = try await client.serverStats()
        XCTAssertGreaterThanOrEqual(server.protocolVersion, 1)
        try await client.setTransferLimits(maxUploadBps: 0, maxDownloadBps: 0)
        try await client.lock()
        await TestSupport.assertState(client, .locked)
        do {
            _ = try await client.listChildren(parentId: root, sort: .name, descending: false, offset: 0, limit: 100)
            XCTFail("listing while locked succeeded")
        } catch SsyncClientError.locked {}
        try await client.reset()
    }

    // SHOULD-6: change_password via Recovery Key mode (the main test only covers currentPassword).
    func testChangePasswordViaRecoveryKey() async throws {
        let endpoint = try FixtureEndpoint.empty()
        let paths = try TestSupport.uniquePaths("pwrec")
        let client = try await RealVaultClient.open(paths: paths)
        let secret = try await client.createVault(url: endpoint.url, token: endpoint.token, deviceName: "pwrec-iphone", password: endpoint.password)
        defer { secret.wipe() }
        let recovery = try XCTUnwrap(secret.displayString())
        XCTAssertFalse(recovery.isEmpty)
        let next = "recovery-key-pass-5566"
        try await client.changePassword(auth: .recoveryKey(recovery), newPassword: next)
        try await client.lock()
        try await client.unlockWithPassword(password: next)
        await TestSupport.assertState(client, .unlocked)
        try await client.reset()
    }
}

/// The stock loopback fixture omits disk/scrub fields and has only a writable bearer.
/// Enrich its stats and refuse mutations at the HTTP boundary without modifying the fixture.
private final class ReadOnlyFixturePeer: @unchecked Sendable {
    private let listener: NWListener
    private let upstream: URLComponents
    private let queue = DispatchQueue(label: "ssync.read-only-peer")
    private let session: URLSession

    init(upstream: String) throws {
        self.upstream = try XCTUnwrap(URLComponents(string: upstream))
        let params = NWParameters.tcp
        params.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: .any)
        listener = try NWListener(using: params)
        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForRequest = 5
        session = URLSession(configuration: config)
    }

    var url: String? { listener.port.map { "http://127.0.0.1:\($0.rawValue)" } }

    func start(ready: XCTestExpectation) {
        listener.stateUpdateHandler = { if case .ready = $0 { ready.fulfill() } }
        listener.newConnectionHandler = { [weak self] connection in
            guard let self else { connection.cancel(); return }
            connection.start(queue: self.queue)
            self.receiveHeader(connection, Data())
        }
        listener.start(queue: queue)
    }

    func cancel() { listener.cancel(); session.invalidateAndCancel() }

    private func receiveHeader(_ connection: NWConnection, _ received: Data) {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 4096) { [self] chunk, _, complete, error in
            guard error == nil, let chunk, received.count < 16_384 else { connection.cancel(); return }
            let bytes = received + chunk
            if let end = bytes.range(of: Data("\r\n\r\n".utf8))?.lowerBound {
                handle(connection, header: String(decoding: bytes.prefix(end), as: UTF8.self))
            } else if complete { connection.cancel() }
            else { receiveHeader(connection, bytes) }
        }
    }

    private func handle(_ connection: NWConnection, header: String) {
        var lines = header.components(separatedBy: "\r\n")
        let request = lines.removeFirst().split(separator: " ")
        guard request.count == 3, request[1].hasPrefix("/v1/"),
              let target = URLComponents(string: String(request[1])) else { connection.cancel(); return }
        let method = String(request[0])
        guard method == "GET" || method == "HEAD" else {
            let body = Data(#"{"error":{"code":"forbidden","message":"Read-only token"}}"#.utf8)
            respond(connection, status: 403, headers: ["Content-Type": "application/json"], body: body)
            return
        }
        var address = upstream
        address.percentEncodedPath = target.percentEncodedPath
        address.percentEncodedQuery = target.percentEncodedQuery
        guard let url = address.url else { connection.cancel(); return }
        var outgoing = URLRequest(url: url)
        outgoing.httpMethod = method
        outgoing.setValue("identity", forHTTPHeaderField: "Accept-Encoding")
        for line in lines {
            guard let colon = line.firstIndex(of: ":") else { continue }
            let key = line[..<colon].lowercased()
            if ["authorization", "range", "if-none-match"].contains(key) {
                outgoing.setValue(line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces), forHTTPHeaderField: key)
            }
        }
        session.dataTask(with: outgoing) { [self] data, reply, _ in
            guard var data, let http = reply as? HTTPURLResponse else { connection.cancel(); return }
            var headers = http.allHeaderFields.reduce(into: [String: String]()) { result, field in
                result[String(describing: field.key)] = String(describing: field.value)
            }
            if target.path == "/v1/stats", http.statusCode == 200,
               var stats = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] {
                stats["disk_free_bytes"] = 1 << 30
                stats["disk_total_bytes"] = 128 << 30
                stats["disk_warning"] = true
                stats["last_scrub_ms"] = 1_700_000_000_000
                stats["scrub_corrupt_count"] = 2
                guard let enriched = try? JSONSerialization.data(withJSONObject: stats) else { connection.cancel(); return }
                data = enriched
                // Validators for the original representation no longer describe this body.
                headers = headers.filter { !["etag", "content-md5", "digest"].contains($0.key.lowercased()) }
            }
            respond(connection, status: http.statusCode, headers: headers,
                    body: data, headLength: method == "HEAD" ? http.value(forHTTPHeaderField: "Content-Length").flatMap(Int.init) : nil)
        }.resume()
    }

    // Preserve representation metadata (especially ETag and range/hash headers), not
    // hop-by-hop framing. URLSession has already decoded the upstream transfer framing.
    static func responseBytes(status: Int, headers: [String: String], body: Data, headLength: Int? = nil) -> Data {
        let connectionFields = headers.filter { $0.key.lowercased() == "connection" }.values
            .flatMap { $0.lowercased().split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) } }
        let excluded = Set(connectionFields + ["connection", "keep-alive", "proxy-authenticate", "proxy-authorization",
                                               "te", "trailer", "transfer-encoding", "upgrade", "content-length"])
        var header = "HTTP/1.1 \(status) Response\r\n"
        for (key, value) in headers.sorted(by: { $0.key < $1.key }) where !excluded.contains(key.lowercased()) {
            header += "\(key): \(value)\r\n"
        }
        header += "Content-Length: \(headLength ?? body.count)\r\nConnection: close\r\n\r\n"
        return Data(header.utf8) + body
    }

    private func respond(_ connection: NWConnection, status: Int, headers: [String: String], body: Data, headLength: Int? = nil) {
        connection.send(content: Self.responseBytes(status: status, headers: headers, body: body, headLength: headLength),
                        contentContext: .finalMessage, isComplete: true,
                        completion: .contentProcessed { _ in connection.cancel() })
    }
}
