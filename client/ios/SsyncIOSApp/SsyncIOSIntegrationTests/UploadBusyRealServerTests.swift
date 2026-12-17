import XCTest
@testable import SsyncIOSCore
@testable import SsyncIOS

/// App-hosted qualification of the typed `uploadBusy` path against a real ssync-server
/// (Core 42a7016 / server f5716909). The dedicated server runs with an ops config that caps
/// uploads at one per credential and one global. A raw `POST /v1/log` whose headers arrive but
/// whose 4-byte body never does holds that single permit, exactly like the server's own
/// `limits.rs::upload_cap_refuses_with_upload_busy_and_releases_on_completion`.
///
/// Contract under test: a `429 upload_busy` is a *suspension*, never an unknown outcome.
/// Core commits nothing and keeps the job queued; Swift pauses the row with
/// `TransferManager.uploadBusyExhaustedMessage` (no Swift automatic delayed retry) until
/// explicit `resume(_:)`, and finishes once admitted.
final class UploadBusyRealServerTests: XCTestCase {
    /// Holds the server's only upload permit. The server admits at header time, so the
    /// permit is held until `release()` closes the connection without a body.
    private final class StalledUpload: @unchecked Sendable {
        private var fd: Int32

        init(url: String, token: String) throws {
            guard let u = URL(string: url), let host = u.host, let port = u.port else {
                throw URLError(.badURL)
            }
            var hints = addrinfo()
            hints.ai_socktype = SOCK_STREAM
            var info: UnsafeMutablePointer<addrinfo>?
            guard getaddrinfo(host, String(port), &hints, &info) == 0, let info else {
                throw URLError(.cannotConnectToHost)
            }
            defer { freeaddrinfo(info) }
            let fd = socket(info.pointee.ai_family, info.pointee.ai_socktype, info.pointee.ai_protocol)
            guard fd >= 0 else { throw URLError(.cannotConnectToHost) }
            guard connect(fd, info.pointee.ai_addr, info.pointee.ai_addrlen) == 0 else {
                close(fd); throw URLError(.cannotConnectToHost)
            }
            self.fd = fd
            let head = "POST /v1/log HTTP/1.1\r\nHost: \(host):\(port)\r\nauthorization: Bearer \(token)\r\n"
                + "content-length: 4\r\nx-ssync-record-id: \(String(repeating: "ab", count: 16))\r\nconnection: keep-alive\r\n\r\n"
            let bytes = Array(head.utf8)
            var offset = 0
            while offset < bytes.count {
                let n = bytes.withUnsafeBytes { write(fd, $0.baseAddress!.advanced(by: offset), bytes.count - offset) }
                guard n > 0 else { close(fd); throw URLError(.networkConnectionLost) }
                offset += n
            }
        }

        func release() {
            guard fd >= 0 else { return }
            close(fd)
            fd = -1
        }
    }

    #if targetEnvironment(simulator)
    /// Host APFS may accept this fcntl even though Simulator cannot qualify hardware
    /// data protection. Record the capability, never treat acceptance as a Class A pass.
    /// The separate live-artifact Class A audit remains mandatory on physical devices.
    func testSimulatorDescriptorProtectionCapabilityIsNotHardwareQualification() throws {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        FileManager.default.createFile(atPath: url.path, contents: Data())
        defer { try? FileManager.default.removeItem(at: url) }
        let handle = try FileHandle(forWritingTo: url)
        defer { try? handle.close() }
        let result = fcntl(handle.fileDescriptor, F_SETPROTECTIONCLASS, 1)
        print("Simulator F_SETPROTECTIONCLASS result=\(result) errno=\(errno)")
        let detail = "Simulator F_SETPROTECTIONCLASS result=\(result) errno=\(result == -1 ? errno : 0)"
        let attachment = XCTAttachment(string: detail)
        attachment.lifetime = .keepAlways
        add(attachment)
        throw XCTSkip("\(detail); hardware Class A protection requires a physical device")
    }
    #endif

    @MainActor
    func testUploadBusySuspendsOneShotUploadAndResumesWhenServerAdmits() async throws {
        guard let endpoint = try FixtureEndpoint.uploadBusyIfPresent() else {
            throw XCTSkip("Dedicated SSYNC_UPLOADBUSY_URL/TOKEN/PASSWORD real-server fixture is not configured")
        }
        try await TestSupport.withRealContainer("uploadbusy") { container in
            let vault = container.vault
            let client = try XCTUnwrap(container.client as? RealVaultClient)
            do { _ = try await client.probeServer(url: endpoint.url, token: endpoint.token) }
            catch { XCTFail("UploadBusy fixture probe failed: \(error)"); return }
            let created = await vault.createVault(url: endpoint.url, token: endpoint.token, deviceName: "uploadbusy", password: endpoint.password)
            XCTAssertTrue(created); guard created else { return }

            // Disable queue-backed uploads only in this test: the source descriptor is a file
            // the manager owns, while durable receipt protection depends on simulator file
            // protection behavior. The actual HTTP request, 429, and transfer are
            // still driven by the app-hosted production TransferManager and real server.
            let testTransfers = TransferManager(vault: vault, protectedPaths: [container.paths.dataDir, container.paths.cacheDir],
                                                storagePaths: container.paths, durableUploads: false)
            // Hold the server's single upload permit, then start an app-managed upload through
            // the same production upload path.
            let stalled = try StalledUpload(url: endpoint.url, token: endpoint.token)
            defer { stalled.release() }
            try await Task.sleep(for: .milliseconds(300))
            let source = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
            try Data("payload".utf8).write(to: source); defer { try? FileManager.default.removeItem(at: source) }
            try await testTransfers.beginUpload(parentID: VaultNode.rootID, specs: [
                .init(sourceURL: source, name: "busy.txt", mime: "text/plain", size: 7),
            ])

            let row = try await waitForRow(transfers: testTransfers) { $0.status == .paused }
            // Suspension, not "outcome unknown" and not a hard failure: Core committed nothing.
            XCTAssertEqual(row.status, .paused)
            let busyMessage = TransferManager.uploadBusyExhaustedMessage
            XCTAssertEqual(row.errorMessage, busyMessage)
            XCTAssertEqual(testTransfers.lastError, busyMessage)
            XCTAssertEqual(row.observation, .none)
            XCTAssertFalse(testTransfers.isProcessing)
            // This test uses the one-shot production upload path, not the durable Core queue.
            let queuedJobs = try await client.transferList(offset: 0, limit: 10)
            XCTAssertTrue(queuedJobs.isEmpty)
            // Server side: the refusal was a real `upload_busy` and the slot is still held.
            let held = try await opsStats(endpoint)
            XCTAssertEqual(held["upload_limit"] as? Int, 1)
            XCTAssertEqual(held["active_uploads"] as? Int, 1)
            let firstRejections = held["upload_rejections_total"] as? Int ?? 0
            XCTAssertGreaterThanOrEqual(firstRejections, 1)

            // Release the permit, wait until the server observes active_uploads == 0 so
            // resume does not race connection teardown into a second 429, then resume.
            stalled.release()
            try await waitForActiveUploadsZero(endpoint)
            await testTransfers.resume(row.id)
            let done = try await waitForRow(transfers: testTransfers, timeout: .seconds(25)) { $0.status == .finished || $0.status == .failed }
            XCTAssertEqual(done.status, .finished, "\(done.errorMessage ?? "nil")")
            XCTAssertNil(done.errorMessage)
            XCTAssertNil(testTransfers.lastError)
            let node = try await TestSupport.lookup(client, path: ["busy.txt"])
            let payload = try await client.readFile(id: node.id, offset: 0, len: 7)
            XCTAssertEqual(payload, Data("payload".utf8))
            let completedJobs = try await client.transferList(offset: 0, limit: 10)
            XCTAssertTrue(completedJobs.isEmpty)
            try await assertWireRetryBounds(durable: false)
            let freed = try await opsStats(endpoint)
            XCTAssertEqual(freed["active_uploads"] as? Int, 0)
        }
    }

    @MainActor
    func testUploadBusySuspendsDurableUploadAndResumesSameJobWhenServerAdmits() async throws {
        guard let endpoint = try FixtureEndpoint.uploadBusyIfPresent() else {
            throw XCTSkip("Dedicated SSYNC_UPLOADBUSY_URL/TOKEN/PASSWORD real-server fixture is not configured")
        }
        try await TestSupport.withRealContainer("uploadbusy-durable") { container in
            let vault = container.vault
            let client = try XCTUnwrap(container.client as? RealVaultClient)
            do { _ = try await client.probeServer(url: endpoint.url, token: endpoint.token) }
            catch { XCTFail("UploadBusy fixture probe failed: \(error)"); return }
            let created = await vault.createVault(url: endpoint.url, token: endpoint.token, deviceName: "uploadbusy-durable", password: endpoint.password)
            XCTAssertTrue(created); guard created else { return }

            // Exercise the default app-hosted durable TransferManager (durableUploads: true).
            let testTransfers = TransferManager(vault: vault, protectedPaths: [container.paths.dataDir, container.paths.cacheDir],
                                                storagePaths: container.paths)
            let stalled = try StalledUpload(url: endpoint.url, token: endpoint.token)
            defer { stalled.release() }
            try await Task.sleep(for: .milliseconds(300))
            let source = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
            try Data("durable".utf8).write(to: source); defer { try? FileManager.default.removeItem(at: source) }
            try await testTransfers.beginUpload(parentID: VaultNode.rootID, specs: [
                .init(sourceURL: source, name: "busy-durable.txt", mime: "text/plain", size: 7),
            ])

            let row = try await waitForRow(transfers: testTransfers) { $0.status == .paused }
            XCTAssertEqual(row.status, .paused)
            let busyMessage = TransferManager.uploadBusyExhaustedMessage
            XCTAssertEqual(row.errorMessage, busyMessage)
            XCTAssertEqual(testTransfers.lastError, busyMessage)
            XCTAssertEqual(row.observation, .none)
            XCTAssertFalse(testTransfers.isProcessing)

            let queuedJobs = try await client.transferList(offset: 0, limit: 10)
            XCTAssertEqual(queuedJobs.count, 1)
            let jobID = try XCTUnwrap(queuedJobs.first?.id)
            XCTAssertEqual(queuedJobs.first?.state, .queued)

            let held = try await opsStats(endpoint)
            XCTAssertEqual(held["upload_limit"] as? Int, 1)
            XCTAssertEqual(held["active_uploads"] as? Int, 1)
            let firstRejections = held["upload_rejections_total"] as? Int ?? 0
            XCTAssertGreaterThanOrEqual(firstRejections, 1)

            stalled.release()
            try await waitForActiveUploadsZero(endpoint)
            await testTransfers.resume(row.id)
            let done = try await waitForRow(transfers: testTransfers, timeout: .seconds(25)) { $0.status == .finished || $0.status == .failed }
            XCTAssertEqual(done.status, .finished, "\(done.errorMessage ?? "nil")")
            XCTAssertNil(done.errorMessage)
            XCTAssertNil(testTransfers.lastError)
            let node = try await TestSupport.lookup(client, path: ["busy-durable.txt"])
            let payload = try await client.readFile(id: node.id, offset: 0, len: 7)
            XCTAssertEqual(payload, Data("durable".utf8))
            let completedJobs = try await client.transferList(offset: 0, limit: 10)
            let sameJob = completedJobs.first(where: { $0.id == jobID })
            XCTAssertEqual(sameJob?.state, .done)
            try await assertWireRetryBounds(durable: true)
            let freed = try await opsStats(endpoint)
            XCTAssertEqual(freed["active_uploads"] as? Int, 0)
        }
    }

    /// Waits for the requested state rather than treating an already-paused row as settled.
    /// The dedicated byte-forwarding fixture exposes its monotonic trace on a separate
    /// control port. No app response is synthesized. Missing instrumentation fails configured
    /// runs rather than silently downgrading to polling-based timing assertions.
    private func assertWireRetryBounds(durable: Bool) async throws {
        let address = try XCTUnwrap(FixtureEnv.string("SSYNC_UPLOADBUSY_TRACE_URL"))
        let (data, response) = try await URLSession.shared.data(from: XCTUnwrap(URL(string: address)))
        XCTAssertEqual((response as? HTTPURLResponse)?.statusCode, 200)
        struct Event: Decodable {
            let kind: String
            let conn: Int
            let time: Double
            let method: String?
            let path: String?
            let retry_after: String?
            let body: BusyBody?
            struct BusyBody: Decodable { let error: Code; struct Code: Decodable { let code: String } }
        }
        let events = try JSONDecoder().decode([Event].self, from: data)
        XCTAssertFalse(events.contains { $0.kind == "observer_error" })
        let uploads = events.filter {
            $0.kind == "request" && (durable
                ? $0.method == "POST" && $0.path == "/v1/blobs/batch"
                : $0.method == "PUT" && $0.path?.hasPrefix("/v1/blobs/") == true)
        }
        let refusals = events.filter { $0.kind == "429" }
        let bodies = events.filter { $0.kind == "busy_body" }
        // Neither one-shot `upload_stream` nor small-payload durable `put_blobs_batch` retries
        // `429 upload_busy` inline in Core, and Swift suspends on the first refusal until
        // explicit `resume(_:)`, so the wire trace must show exactly one refusal and one resume.
        XCTAssertEqual(refusals.count, 1)
        XCTAssertEqual(bodies.count, 1)
        XCTAssertEqual(uploads.count, 2)
        guard uploads.count == 2, refusals.count == 1, bodies.count == 1 else { return }
        XCTAssertEqual(uploads[0].conn, refusals[0].conn)
        XCTAssertEqual(refusals[0].conn, bodies[0].conn)
        XCTAssertEqual(refusals[0].retry_after, "1")
        XCTAssertEqual(bodies[0].body?.error.code, "upload_busy")
        XCTAssertLessThanOrEqual(uploads[0].time, refusals[0].time)
        XCTAssertLessThanOrEqual(refusals[0].time, bodies[0].time)
        XCTAssertLessThanOrEqual(bodies[0].time, uploads[1].time)
    }

    private func waitForActiveUploadsZero(_ endpoint: FixtureEndpoint, timeout: Duration = .seconds(5)) async throws {
        let deadline = ContinuousClock.now.advanced(by: timeout)
        while ContinuousClock.now < deadline {
            if (try await opsStats(endpoint)["active_uploads"] as? Int) == 0 { return }
            try await Task.sleep(for: .milliseconds(50))
        }
        XCTFail("Server active_uploads did not reach 0 after releasing stalled upload")
    }

    /// Waits for the requested state rather than treating an already-paused row as settled.
    @MainActor
    private func waitForRow(transfers: TransferManager, timeout: Duration = .seconds(20),
                            where predicate: (TransferRow) -> Bool) async throws -> TransferRow {
        let deadline = ContinuousClock.now.advanced(by: timeout)
        while ContinuousClock.now < deadline {
            if let row = transfers.rows.first, predicate(row) { return row }
            try await Task.sleep(for: .milliseconds(50))
        }
        let row = try XCTUnwrap(transfers.rows.first, "row did not reach requested state before the deadline")
        XCTFail("row timed out in state \(row.status): \(row.errorMessage ?? "nil")")
        return row
    }

    /// Raw `/v1/stats` `ops` section (the typed `ServerInfo` model does not carry it).
    private func opsStats(_ endpoint: FixtureEndpoint) async throws -> [String: Any] {
        var request = URLRequest(url: try XCTUnwrap(URL(string: endpoint.url + "/v1/stats")))
        request.setValue("Bearer " + endpoint.token, forHTTPHeaderField: "Authorization")
        let (data, response) = try await URLSession.shared.data(for: request)
        XCTAssertEqual((response as? HTTPURLResponse)?.statusCode, 200)
        let json = try XCTUnwrap(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        return try XCTUnwrap(json["ops"] as? [String: Any])
    }
}
