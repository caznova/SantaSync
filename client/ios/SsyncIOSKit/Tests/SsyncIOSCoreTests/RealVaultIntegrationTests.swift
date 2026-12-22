#if os(macOS)
import Foundation
import Testing
@testable import SsyncIOSCore

private enum FixtureFailure: Error { case handshake, unexpectedFileType, plaintextAtRest }

private func runRecoveryProbe(_ arguments: [String]) async throws -> Int32 {
    try await BlockingIO.cleanup.run {
        let info = ProcessInfo.processInfo, child = Process()
        let product: URL
        if let path = info.environment["SSYNC_RECOVERY_PROBE"] { product = URL(fileURLWithPath: path) }
        else {
            // XCTest may pass the bundle path as an argument, or execute its binary in Contents/MacOS.
            let bundle = info.arguments.lazy.map { URL(fileURLWithPath: $0) }.compactMap { url -> URL? in
                var path = url
                while path.pathComponents.count > 1 {
                    if path.pathExtension == "xctest" { return path }; path.deleteLastPathComponent()
                }
                return nil
            }.first
            let tests = bundle ?? URL(fileURLWithPath: info.arguments[0])
            product = tests.deletingLastPathComponent().appendingPathComponent("SsyncRecoveryProbe")
        }
        try #require(FileManager.default.isExecutableFile(atPath: product.path), "Missing active product: \(product.path)")
        child.executableURL = product; child.arguments = arguments
        try child.run(); child.waitUntilExit(); return child.terminationStatus
    }
}
private func probeRecovery(root: URL, suite: String, pending: Bool, retry: Bool = false) async throws {
    let status = try await runRecoveryProbe([root.path, suite, pending ? "pending" : "clean", retry ? "retry" : "initial"])
    try #require(status == 0, "Recovery probe: pending=\(pending), retry=\(retry)")
}

/// The child owns the server and its scratch directories until stdin reaches EOF.
func withFixture(empty: Bool, mode: String? = nil, _ body: @Sendable ([String]) async throws -> Void) async throws {
    let flags = empty ? ["--empty"] : mode.map { [$0] } ?? []
    let lines = empty || mode == "--managed" ? 2 : 4
    let repo = (0..<5).reduce(URL(fileURLWithPath: #filePath)) { url, _ in url.deletingLastPathComponent() }
    let cargo = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".cargo/bin/cargo")
    let child = Process(), input = Pipe(), output = Pipe()
    child.executableURL = cargo; child.currentDirectoryURL = repo
    var environment = ProcessInfo.processInfo.environment
    environment["PATH"] = cargo.deletingLastPathComponent().path + ":" + (environment["PATH"] ?? "")
    child.environment = environment
    child.arguments = ["run", "--locked", "-p", "ssync-ffi", "--example", "binding_fixture"] + (flags.isEmpty ? [] : ["--"] + flags)
    if let fixture = ProcessInfo.processInfo.environment["SSYNC_BINDING_FIXTURE"] {
        child.executableURL = URL(fileURLWithPath: fixture); child.arguments = flags
    } else if let target = ProcessInfo.processInfo.environment["CARGO_TARGET_DIR"] {
        let executable = URL(fileURLWithPath: target).appendingPathComponent("debug/examples/binding_fixture")
        if FileManager.default.isExecutableFile(atPath: executable.path) {
            child.executableURL = executable; child.arguments = flags
        }
     }
    child.standardInput = input; child.standardOutput = output
    let stopped = TestSignal()
    child.terminationHandler = { _ in stopped.signal() }
    try child.run()
    do {
        var fields: [String] = [], current = Data()
        while fields.count < lines {
            guard let byte = try output.fileHandleForReading.read(upToCount: 1)?.first else { throw FixtureFailure.handshake }
            if byte == 10 { fields.append(String(decoding: current, as: UTF8.self)); current.removeAll() } else { current.append(byte) }
        }
        try await body(fields)
    } catch { input.fileHandleForWriting.closeFile(); await stopped.wait(); throw error }
    input.fileHandleForWriting.closeFile(); await stopped.wait()
}

/// Include every filename and every byte (including SQLCipher journal/WAL and cached blobs).
/// Fail closed on enumeration or read errors; never print the marker that was found.
@discardableResult private func auditDirectory(_ directory: URL, markers: [Data]) throws -> Int {
    func inspect(_ directory: URL) throws -> Int {
        var count = 0
        for url in try FileManager.default.contentsOfDirectory(at: directory, includingPropertiesForKeys: [.isDirectoryKey, .isRegularFileKey, .isSymbolicLinkKey]) {
            try check(Data(url.lastPathComponent.utf8))
            let info = try url.resourceValues(forKeys: [.isDirectoryKey, .isRegularFileKey, .isSymbolicLinkKey])
            guard info.isSymbolicLink != true else { throw FixtureFailure.unexpectedFileType }
            if info.isDirectory == true { count += try inspect(url) }
            else if info.isRegularFile == true { try check(Data(contentsOf: url)); count += 1 }
            else { throw FixtureFailure.unexpectedFileType }
        }
        return count
    }
    func check(_ bytes: Data) throws {
        for marker in markers where bytes.range(of: marker) != nil { throw FixtureFailure.plaintextAtRest }
    }
    return try inspect(directory)
}

private func audit(_ paths: VaultStoragePaths, markers: [Data]) throws {
    #expect(try auditDirectory(paths.dataDir, markers: markers) > 0)
    #expect(try auditDirectory(paths.cacheDir, markers: markers) > 0)
}

private struct BrokenSource: VaultByteSource {
    let failLen: Bool, foundation: Bool
    var error: Error { foundation ? NSError(domain: "/private/secret-provider-path", code: 7) : SsyncClientError.io }
    func len() throws -> UInt64 { if failLen { throw error }; return 1 }
    func read(offset: UInt64, len: UInt32) throws -> Data { throw error }
}

private final class HeldSource: VaultByteSource, Sendable {
    let entered = TestSignal(), release = DispatchSemaphore(value: 0)
    func len() throws -> UInt64 { 1 }
    func read(offset: UInt64, len: UInt32) throws -> Data {
        entered.signal(); guard release.wait(timeout: .now() + 10) == .success else { Issue.record("close joined provider"); throw SsyncClientError.io }; return Data([1])
    }
}

/// Arm after authentication. A marker is written only after a request reaches the
/// HTTP handler, i.e. after native session capture (not just after Swift dispatch).
@MainActor private final class FixtureRelay {
    private let child = Process(), dir = try! TempDirectory()
    func start(_ upstream: String) async throws -> String {
        child.executableURL = URL(fileURLWithPath: "/usr/bin/python3")
        child.arguments = [try #require(Bundle.module.url(forResource: "FixtureRelay", withExtension: "py")).path, upstream, dir.url.path]
        try child.run()
        let port = dir.url.appendingPathComponent("port")
        try await eventually { (try? String(contentsOf: port, encoding: .utf8)).flatMap(Int.init) != nil }
        var parts = try #require(URLComponents(string: upstream))
        parts.port = try Int(String(contentsOf: port, encoding: .utf8)); return try #require(parts.string)
    }
    func arm(count: Int, path: String = "/", mode: String = "503") throws {
        try Data("\(count) \(path) \(mode)".utf8).write(to: dir.url.appendingPathComponent("arm"), options: .atomic)
    }
    func wait(count: Int) async throws {
        try await eventually { FileManager.default.fileExists(atPath: self.dir.url.appendingPathComponent(String(count)).path) }
    }
    func release() throws {
        #expect(!FileManager.default.fileExists(atPath: dir.url.appendingPathComponent("timeout").path))
        try Data().write(to: dir.url.appendingPathComponent("release"))
    }
    func stop() { if child.isRunning { child.terminate(); child.waitUntilExit() } }
}

@Suite(.serialized) struct RealVaultIntegrationTests {
    @Test func retiredUploadsBeforeFirstSourceAndLongPollDoNotStarveSuccessor() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let relay = FixtureRelay(); defer { relay.stop() }
            let url = try await relay.start(fields[0]), vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: url, token: fields[1], deviceName: "d", password: "p"))
            try await eventually { vm.serverStats != nil }
            let lease = try vm.gate.acquire(); try relay.arm(count: 5)
            let poll = Task { try await lease.call { try await client.waitForChanges(timeoutS: 30) } }
            let uploads = (0..<4).map { i in Task { try await lease.call {
                try await client.uploadStream(request: UploadRequest(parentID: VaultNode.rootID, name: "old-\(i)", size: 1), source: DataByteSource(data: Data([1])), progress: nil, cancel: VaultCancellationToken())
            } } }
            try await relay.wait(count: 5)
            vm.lock(); await vm.waitForClose(); try #require(await vm.unlockWithPassword("p"))
            try await client.setSpaceReserve(bytes: 100); try await client.setTransferLimits(maxUploadBps: 10, maxDownloadBps: 10)
            await vm.resetVault(); #expect(!vm.eraseIncomplete)
            try relay.release()
            await #expect(throws: SsyncClientError.locked) { try await poll.value }
            for upload in uploads { await #expect(throws: SsyncClientError.locked) { try await upload.value } }
        }
    }

    @Test(arguments: [false, true]) func heldNativeMutationAcrossCloseAndErase(pin: Bool) async throws {
        try await withFixture(empty: false) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let relay = FixtureRelay(); defer { relay.stop() }
            let url = try await relay.start(fields[0]), vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.joinVault(url: url, token: fields[1], deviceName: "d", password: fields[2]))
            if pin {
                _ = try await client.syncNow()
                let photo = try #require(try await client.search(query: "ทะเล", offset: 0, limit: 1).first)
                try await client.setPinned(id: photo.id, pinned: true)
            }
            try await eventually { vm.serverStats != nil }
            let lease = try vm.gate.acquire(); try relay.arm(count: 1)
            let mutation = Task { try await lease.call {
                if pin { _ = try await client.pinDownloadStep(maxBytes: 1 << 20) }
                else { try await client.changePassword(auth: .currentPassword(fields[2]), newPassword: "not-committed") }
            } }
            try await relay.wait(count: 1); vm.lock(); await vm.waitForClose()
            // Vault::lock() actively interrupts the session's transport socket and drains
            // the writer fence during waitForClose(): the retired mutation fails closed
            // without committing, and a successor unlock is not starved.
            try await client.unlockWithPassword(password: fields[2])
            try await client.lock()
            await vm.resetVault(); #expect(vm.screen == .setup); #expect(!vm.eraseIncomplete)
            try relay.release(); await #expect(throws: SsyncClientError.locked) { try await mutation.value }
        }
    }

    @Test(arguments: [false, true]) func heldEndpointChangeRefusesReopenAndErase(configured: Bool) async throws {
        try await withFixture(empty: false) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let relay = FixtureRelay(); defer { relay.stop() }
            let url = try await relay.start(fields[0]), vm = VaultViewModel(client: client, preferences: settings.prefs)
            if configured { try #require(await vm.joinVault(url: url, token: fields[1], deviceName: "d", password: fields[2])) }
            try relay.arm(count: 1, path: "/v1/vault")
            let configure = Task {
                if configured { #expect(await !vm.updateConnection(url: url, token: fields[1], deviceName: "new")) }
                else { await #expect(throws: SsyncClientError.locked) { try await client.configure(url: url, token: fields[1], deviceName: "new") } }
            }
            try await relay.wait(count: 1); vm.lock(); await vm.waitForClose()
            await #expect(throws: SsyncClientError.locked) { try await client.unlockWithPassword(password: fields[2]) }
            await vm.resetVault(); #expect(vm.eraseIncomplete); #expect(settings.prefs.pendingErase)
            try relay.release(); await configure.value
            await vm.resetVault(); #expect(!vm.eraseIncomplete); #expect(!settings.prefs.pendingErase); #expect(vm.screen == .setup)
        }
    }

    @Test func saturatedProbesLeaveOpenAndPolicyLaneAvailable() async throws {
        try await withFixture(empty: false) { @MainActor fields in
            let tmp = try TempDirectory(), client = try await RealVaultClient.open(paths: tmp.paths())
            try await client.configure(url: fields[0], token: fields[1], deviceName: "d")
            let relay = FixtureRelay(); defer { relay.stop() }; let url = try await relay.start(fields[0])
            try relay.arm(count: 2, path: "/v1/stats")
            let probes = (0..<2).map { _ in Task { try? await client.probeServer(url: url, token: fields[1]) } }
            try await relay.wait(count: 2)
            try await client.unlockWithPassword(password: fields[2]); try await client.setSpaceReserve(bytes: 4096)
            try await client.setTransferLimits(maxUploadBps: 1000, maxDownloadBps: 1000)
            try relay.release(); for probe in probes { _ = await probe.value }
        }
    }

    @Test func retiredStatsDoNotKeepSuccessorBusy() async throws {
        try await withFixture(empty: false) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let relay = FixtureRelay(); defer { relay.stop() }; let url = try await relay.start(fields[0])
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.joinVault(url: url, token: fields[1], deviceName: "d", password: fields[2]))
            try await eventually { vm.serverStats != nil }; try relay.arm(count: 2, path: "/v1/stats")
            let stats = (0..<2).map { _ in Task { await vm.refreshServerStats() } }
            try await relay.wait(count: 2); vm.lock(); await vm.waitForClose()
            try #require(await vm.unlockWithPassword(fields[2])); #expect(!vm.isBusy)
            try relay.release(); for task in stats { await task.value }
            try await eventually { vm.serverStats != nil }
        }
    }

    @Test func heldOverwritePrecheckFencesReopen() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let relay = FixtureRelay(); defer { relay.stop() }; let url = try await relay.start(fields[0])
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: url, token: fields[1], deviceName: "first", password: "p"))
            let source = DataByteSource(data: Data([3])), root = VaultNode.rootID
            var req = UploadRequest(parentID: root, name: "reviewed", size: 1)
            let id = try await client.uploadStream(request: req, source: source, progress: nil, cancel: VaultCancellationToken()).node.id
            req.conflictPolicy = .overwrite; req.expectedOverwriteTarget = .init(nodeID: id, sequence: try await client.nodeSource(id: id).seq)
            let otherTmp = try TempDirectory(), other = try await RealVaultClient.open(paths: otherTmp.paths())
            try await other.joinVault(url: fields[0], token: fields[1], deviceName: "second", password: "p")
            let lease = try vm.gate.acquire(); try relay.arm(count: 1, path: "/v1/log")
            let precheck = Task { try await lease.call { try await client.uploadStream(request: req, source: source, progress: nil, cancel: VaultCancellationToken()) } }
            try await relay.wait(count: 1); vm.lock(); await vm.waitForClose()
            // TransportInterrupt retires the held /v1/log precheck during waitForClose() so
            // the retired overwrite fails closed while a successor open remains responsive.
            try await client.unlockWithPassword(password: "p")
            try await client.lock()
            let folder = try await other.createFolder(parentId: root, name: "new-record")
            try relay.release(); await #expect(throws: SsyncClientError.locked) { try await precheck.value }
            try #require(await vm.unlockWithPassword("p")); #expect(try await client.syncNow().changed)
            #expect(try await client.getNode(id: folder.id).name == folder.name)
        }
    }

    @Test func lostAppendReplyIsObservedNotReplayed() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings(), client = try await RealVaultClient.open(paths: paths)
            let relay = FixtureRelay(); defer { relay.stop() }; let url = try await relay.start(fields[0])
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: url, token: fields[1], deviceName: "d", password: "p"))
            let transfers = TransferManager(vault: vm, storagePaths: paths), root = VaultNode.rootID
            let file = tmp.url.appendingPathComponent("single-copy"); try Data([1,2,3]).write(to: file)
            let initial = try await client.serverStats().logHead
            // Core retries this same sealed record twice. Lose all three acknowledgments.
            try relay.arm(count: 3, path: "/v1/log", mode: "drop_reply")
            try await transfers.beginUpload(parentID: root, specs: [.init(sourceURL: file, name: file.lastPathComponent, size: 3)])
            try await relay.wait(count: 3); await transfers.drainWorker()
            let row = try #require(transfers.rows.first); #expect(row.status == .unconfirmed); #expect(!row.canRetry)
            #expect(try await client.serverStats().logHead == initial + 1)
            await transfers.reconcileUnconfirmed(id: row.id)
            #expect(transfers.rows.first?.observation == .matchingContentPresent); #expect(transfers.rows.first?.status == .unconfirmed)
            #expect(try await client.lookupExactChildren(parentId: root, name: file.lastPathComponent).count == 1)
            #expect(try await client.serverStats().logHead == initial + 1)
        }
    }

    @Test func failedMarkLocksRealHandleWithoutErasing() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings(), client = try await RealVaultClient.open(paths: paths)
            let prefs = AppPreferences(defaults: settings.defaults, suiteName: TestSettings().suite) // Fault durable read-back.
            let vm = VaultViewModel(client: client, preferences: prefs)
            try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            let lease = try vm.gate.acquire(); await vm.resetVault()
            #expect(try await client.confirmedState() == .locked); #expect(!lease.isValid); #expect(vm.screen == .unlock)
            #expect(!vm.eraseIncomplete); #expect(!vm.closeUnconfirmed); #expect(!prefs.pendingErase)
            #expect(vm.currentError == "Could not record Forget Local Vault; vault is locked.")
            for name in ["header", "store.db"] { #expect(FileManager.default.fileExists(atPath: paths.dataDir.appendingPathComponent(name).path)) }
        }
    }

    @Test func unresolvedExportStagingPreventsStandaloneErase() async throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings()
        let unresolved = paths.exportStagingDir.appendingPathComponent(UUID().uuidString)
        try Data([42]).write(to: unresolved)
        let client = try await RealVaultClient.open(paths: paths)
        let vm = await VaultViewModel(client: client, preferences: settings.prefs)
        await vm.resetVault(); #expect(await vm.eraseIncomplete); #expect(settings.prefs.pendingErase)
        try FileManager.default.removeItem(at: unresolved)
        await vm.resetVault(); #expect(await !vm.eraseIncomplete); #expect(!settings.prefs.pendingErase)
    }

    @Test func callbackErrorsDoNotLeakDiagnostics() async throws {
        try await withFixture(empty: true) { fields in
            let tmp = try TempDirectory(), client = try await RealVaultClient.open(paths: tmp.paths())
            _ = try await client.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "pass")
            let path = tmp.url.appendingPathComponent("stderr"); try Data().write(to: path)
            let log = try FileHandle(forWritingTo: path), original = dup(STDERR_FILENO)
            try #require(original >= 0); defer { close(original) }
            try #require(dup2(log.fileDescriptor, STDERR_FILENO) >= 0)
            do {
                defer { fflush(nil); _ = dup2(original, STDERR_FILENO) }
                for failLen in [true, false] { for foundation in [true, false] {
                    await #expect(throws: SsyncClientError.io) {
                        try await client.uploadStream(request: UploadRequest(parentID: VaultNode.rootID, name: "broken", size: 1), source: BrokenSource(failLen: failLen, foundation: foundation), progress: nil, cancel: VaultCancellationToken())
                    }
                } }
            }
            let output = try String(contentsOf: path, encoding: .utf8)
            for forbidden in ["UnexpectedUniFFICallbackError", "panic", "/private/secret-provider-path"] { #expect(!output.contains(forbidden)) }
        }
    }

    @MainActor private func checkObstructedForget(vm: VaultViewModel, backend: TestKeychain, manifest: URL, settings: TestSettings, bytes: Data = Data("not-json".utf8)) async throws {
        backend.setDeleteFailure(true)
        await vm.resetVault()
        #expect(vm.screen == .unlock && backend.exists())
        #expect(vm.eraseIncomplete && vm.hasUnsupportedMetadata && vm.erasePendingKeyDeletion)
        #expect(!vm.canEscalateUnsupportedMetadataToReinstall)
        #expect(vm.currentError == "Saved Keychain session key has not been deleted yet, and private app storage cleanup is also blocked. Tap Retry Erase before reinstalling the app.")
        #expect(try Data(contentsOf: manifest) == bytes)

        backend.setDeleteFailure(false)
        await vm.resetVault()
        #expect(!backend.exists() && !vm.erasePendingKeyDeletion)
        #expect(vm.eraseIncomplete && vm.hasUnsupportedMetadata && vm.canEscalateUnsupportedMetadataToReinstall)
        #expect(settings.prefs.pendingErase)
        #expect(vm.currentError == "Local cleanup is blocked in private app storage. Tap Retry Erase, or delete and reinstall the app if retrying does not resolve this.")
        #expect(try Data(contentsOf: manifest) == bytes)
    }

    @Test func keychainOnlyFailureSurfacesKeychainWarningOnRetryRoute() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), backend = TestKeychain()
            let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs),
                                             probe: TestBiometry(status: .faceID), service: settings.suite)
            let paths = try tmp.paths(), client = try await RealVaultClient.open(paths: paths)
            let vm = VaultViewModel(client: client, preferences: settings.prefs, sessionStore: store)
            try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            try #require(backend.exists())
            backend.setDeleteFailure(true)
            await vm.resetVault()
            #expect(vm.eraseIncomplete && !vm.hasUnsupportedMetadata && vm.erasePendingKeyDeletion)
            #expect(!vm.canEscalateUnsupportedMetadataToReinstall)
            #expect(vm.currentError == "Saved Keychain session key has not been deleted yet. Tap Retry Erase to finish removing it.")
            backend.setDeleteFailure(false)
            await vm.resetVault()
            #expect(!vm.eraseIncomplete && vm.screen == .setup)
        }
    }

    @Test func warmCanonicalManifestCorruptionPreventsCleanForget() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), backend = TestKeychain()
            let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs),
                                             probe: TestBiometry(status: .faceID), service: settings.suite)
            let paths = try tmp.paths(), client = try await RealVaultClient.open(paths: paths)
            let vm = VaultViewModel(client: client, preferences: settings.prefs, sessionStore: store)
            try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            try #require(backend.exists())
            let owner = paths.staging, ticket = try owner.ticket(), leaf = try owner.begin("test", ticket: ticket)
            try owner.delete(owner.finish(leaf, ticket: ticket)); try paths.verifyStagingEmpty()
            let share = paths.metadataAnchor.url.appendingPathComponent("share")
            try Data("not-json".utf8).write(to: share)
            try await checkObstructedForget(vm: vm, backend: backend, manifest: share, settings: settings)
        }
    }

    @Test func missingJournalWithLeftoverStageEscalatesThroughKeychainGateWarmAndCold() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), backend = TestKeychain()
            let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs),
                                             probe: TestBiometry(status: .faceID), service: settings.suite)
            let url: URL, bytes = Data([42, 43])
            do {
                let paths = try tmp.paths(), client = try await RealVaultClient.open(paths: paths)
                let vm = VaultViewModel(client: client, preferences: settings.prefs, sessionStore: store)
                try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
                let owner = paths.staging, ticket = try owner.ticket(), leaf = try owner.begin("share.txt", ticket: ticket)
                try leaf.handle.write(contentsOf: bytes); url = try owner.finish(leaf, ticket: ticket)
                try FileManager.default.removeItem(at: paths.metadataAnchor.url.appendingPathComponent("share"))
                try await checkObstructedForget(vm: vm, backend: backend, manifest: url, settings: settings, bytes: bytes)
            }
            let paths = try tmp.paths(); #expect(try paths.metadataAnchor.entry("share") == nil)
            let client = try await RealVaultClient.open(paths: paths)
            let fresh = VaultViewModel(client: client, preferences: settings.prefs, sessionStore: store)
            await fresh.setup()
            #expect(fresh.eraseIncomplete && fresh.hasUnsupportedMetadata && fresh.canEscalateUnsupportedMetadataToReinstall)
            #expect(try Data(contentsOf: url) == bytes)
        }
    }

    @MainActor @Test func unconfiguredSetupExposesObstructionAndRoutesToKeychainGatedForget() async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), backend = TestKeychain()
        let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs),
                                         probe: TestBiometry(status: .faceID), service: settings.suite)
        try store.save(sessionKey: Data(repeating: 42, count: 32))
        let paths = try tmp.paths(), export = paths.metadataAnchor.url.appendingPathComponent("export")
        let client = try await RealVaultClient.open(paths: paths)
        let vm = VaultViewModel(client: client, preferences: settings.prefs, sessionStore: store)
        #expect(!vm.hasUnsupportedMetadata)
        try Data("not-json".utf8).write(to: export)
        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        await vm.setup()
        #expect(vm.screen == .setup && !vm.eraseIncomplete && vm.hasUnsupportedMetadata)
        try await checkObstructedForget(vm: vm, backend: backend, manifest: export, settings: settings)
    }

    @Test func coldClientRoutesMalformedCanonicalManifestThroughKeychainGatedForget() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), backend = TestKeychain()
            let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs),
                                             probe: TestBiometry(status: .faceID), service: settings.suite)
            let share: URL, bytes = Data("not-json".utf8)
            do {
                let paths = try tmp.paths(), client = try await RealVaultClient.open(paths: paths)
                share = paths.metadataAnchor.url.appendingPathComponent("share")
                let vm = VaultViewModel(client: client, preferences: settings.prefs, sessionStore: store)
                try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
                try #require(vm.hasSavedSession && backend.exists())
                vm.lock(); await vm.waitForClose(); try #require(await vm.awaitPendingCleanup())
            }
            do {
                try bytes.write(to: share)
                let client = try await RealVaultClient.open(paths: tmp.paths())
                let vm = VaultViewModel(client: client, preferences: settings.prefs, sessionStore: store)
                #expect(client.hasUnsupportedMetadata && vm.hasUnsupportedMetadata)
                backend.setDeleteFailure(true)
                await vm.resetVault()
                #expect(backend.exists() && store.isLockedMarkSet && vm.sessionRevocationStatus == .confirmed)
                #expect(vm.eraseIncomplete && vm.hasUnsupportedMetadata && vm.erasePendingKeyDeletion)
                #expect(!vm.canEscalateUnsupportedMetadataToReinstall)
                #expect(vm.currentError == "Saved Keychain session key has not been deleted yet, and private app storage cleanup is also blocked. Tap Retry Erase before reinstalling the app.")
                #expect(try Data(contentsOf: share) == bytes)

                backend.setDeleteFailure(false)
                await vm.resetVault()
                #expect(!backend.exists() && !vm.erasePendingKeyDeletion)
                #expect(vm.eraseIncomplete && vm.hasUnsupportedMetadata && vm.canEscalateUnsupportedMetadataToReinstall)
                #expect(vm.currentError == "Local cleanup is blocked in private app storage. Tap Retry Erase, or delete and reinstall the app if retrying does not resolve this.")
                #expect(try Data(contentsOf: share) == bytes)
            }
            let freshClient = try await RealVaultClient.open(paths: tmp.paths())
            let fresh = VaultViewModel(client: freshClient, preferences: settings.prefs, sessionStore: store)
            #expect(fresh.erasePendingKeyDeletion && !fresh.canEscalateUnsupportedMetadataToReinstall)
            await fresh.setup()
            #expect(fresh.canEscalateUnsupportedMetadataToReinstall && fresh.eraseIncomplete && fresh.hasUnsupportedMetadata)
            #expect(try Data(contentsOf: share) == bytes)
        }
    }

    @Test func unsupportedMetadataSurvivesLockEraseRetryAndRelaunch() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), bytes = Data("legacy-candidate".utf8)
            let warning = "Local cleanup is blocked in private app storage. Tap Retry Erase, or delete and reinstall the app if retrying does not resolve this."
            let backend = TestKeychain()
            let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs),
                                             probe: TestBiometry(status: .faceID), service: settings.suite)
            let stray: URL
            do {
                let paths = try tmp.paths(), client = try await RealVaultClient.open(paths: paths)
                let vm = VaultViewModel(client: client, preferences: settings.prefs, sessionStore: store)
                try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
                try #require(vm.hasSavedSession && backend.exists())
                backend.setDeleteFailure(true)
                stray = paths.metadataAnchor.url.appendingPathComponent(UUID().uuidString)
                try bytes.write(to: stray)
                vm.lock(); await vm.waitForClose()
                #expect(await vm.awaitPendingCleanup() == false)
                #expect(vm.cleanupStatus == .failed && vm.hasUnsupportedMetadata)
                #expect(!vm.eraseIncomplete && !vm.canEscalateUnsupportedMetadataToReinstall)
                #expect(vm.currentError == "Private app storage cleanup is blocked. Use Forget Local Vault if you want to remove local data.")
                #expect(try Data(contentsOf: stray) == bytes)

                await vm.resetVault()
                #expect(backend.exists() && store.isLockedMarkSet && vm.sessionRevocationStatus == .confirmed)
                #expect(vm.eraseIncomplete && vm.hasUnsupportedMetadata && vm.erasePendingKeyDeletion)
                #expect(!vm.canEscalateUnsupportedMetadataToReinstall)
                #expect(vm.currentError == "Saved Keychain session key has not been deleted yet, and private app storage cleanup is also blocked. Tap Retry Erase before reinstalling the app.")
                #expect(try Data(contentsOf: stray) == bytes)

                backend.setDeleteFailure(false)
                await vm.resetVault()
                #expect(!backend.exists() && !vm.erasePendingKeyDeletion)
                #expect(vm.eraseIncomplete && vm.hasUnsupportedMetadata && vm.canEscalateUnsupportedMetadataToReinstall)
                #expect(vm.currentError == warning)
                #expect(try Data(contentsOf: stray) == bytes)
            }
            let freshClient = try await RealVaultClient.open(paths: tmp.paths())
            let fresh = VaultViewModel(client: freshClient, preferences: settings.prefs, sessionStore: store)
            #expect(fresh.eraseIncomplete && fresh.hasUnsupportedMetadata)
            #expect(fresh.erasePendingKeyDeletion && !fresh.canEscalateUnsupportedMetadataToReinstall)
            await fresh.setup()
            #expect(fresh.canEscalateUnsupportedMetadataToReinstall)
            #expect(fresh.eraseIncomplete && fresh.hasUnsupportedMetadata)
            await fresh.resetVault()
            #expect(fresh.eraseIncomplete && fresh.hasUnsupportedMetadata)
            #expect(fresh.currentError == warning)
            #expect(try Data(contentsOf: stray) == bytes)
        }
    }

    @MainActor @Test(.enabled(if: caseInsensitiveTestVolume))
    func coldClientPreservesUndecodableCaseVariantAcrossForget() async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), metadata = try tmp.paths().metadataAnchor
        let foreign = metadata.url.appendingPathComponent("SHARE"), bytes = Data("not-json".utf8)
        try bytes.write(to: foreign)
        try #require(try metadata.entry("share") == metadata.entry("SHARE"))
        let client = try await RealVaultClient.open(paths: tmp.paths())
        let vm = VaultViewModel(client: client, preferences: settings.prefs)
        #expect(client.hasUnsupportedMetadata && vm.hasUnsupportedMetadata)
        await vm.resetVault()
        #expect(vm.eraseIncomplete && vm.canEscalateUnsupportedMetadataToReinstall)
        #expect(try metadata.entries() == ["SHARE"]); #expect(try Data(contentsOf: foreign) == bytes)
    }

    @Test func scopedCloseAndReopenDoNotJoinProvider() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "pass"))
            let lease = try vm.gate.acquire(), source = HeldSource()
            let upload = Task { try await lease.call {
                try await client.uploadStream(request: UploadRequest(parentID: VaultNode.rootID, name: "held", size: 1), source: source, progress: nil, cancel: VaultCancellationToken())
            } }
            await source.entered.wait()
            _ = try? await lease.call { vm.lock(); await vm.waitForClose() }
            #expect(await client.state() == .locked); #expect(!vm.closeUnconfirmed)
            #expect(await vm.unlockWithPassword("pass")); source.release.signal()
            await #expect(throws: (any Error).self) { try await upload.value }
            #expect(try await client.lookupExactChildren(parentId: VaultNode.rootID, name: "held").isEmpty)
            _ = try? await vm.gate.acquire().call { await vm.resetVault() }
            #expect(await client.state() == .notConfigured); #expect(vm.screen == .setup)
        }
    }

    @Test(arguments: [true, false], [true, false]) func changedRootRejected(data: Bool, replace: Bool) async throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), fm = FileManager.default
        let dir = data ? paths.dataDir : paths.cacheDir
        try fm.moveItem(at: dir, to: tmp.url.appendingPathComponent("retired"))
        if replace { try fm.createDirectory(at: dir, withIntermediateDirectories: false) }
        await #expect(throws: (any Error).self) { try await RealVaultClient.open(paths: paths) }
        #expect(fm.fileExists(atPath: dir.path) == replace)
    }

    @Test func saturatedPollLaneDoesNotBlockState() async throws {
        let tmp = try TempDirectory(), client = try await RealVaultClient.open(paths: tmp.paths())
        let release = DispatchSemaphore(value: 0)
        let entered = (0..<4).map { _ in TestSignal() }
        let polls = entered.map { signal in Task { try await BlockingIO.poll.run {
            signal.signal(); #expect(release.wait(timeout: .now() + 10) == .success)
        } } }
        for signal in entered { await signal.wait() }
        #expect(await client.state() == .notConfigured)
        for _ in polls { release.signal() }
        for task in polls { try await task.value }
    }

    @Test(arguments: [StageCrashLayout.releasedAbsent, .activeMoved]) func processRestartAtStageTransition(layout: StageCrashLayout) async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), fm = FileManager.default
            do {
                let client = try await RealVaultClient.open(paths: tmp.paths())
                let vm = VaultViewModel(client: client, preferences: settings.prefs)
                try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
                vm.lock(); await vm.waitForClose(); try #require(await vm.awaitPendingCleanup())
            }
            let key = try layout.prepare(in: tmp)
            let moved = layout == .activeMoved
            try await probeRecovery(root: tmp.url, suite: settings.suite, pending: moved)
            let sentinel = tmp.url.appendingPathComponent("published")
            #expect(try Data(contentsOf: sentinel) == Data([42]))
            if moved {
                let stage = tmp.url.appendingPathComponent("tmp/ssync-export-staging/" + key + "/payload")
                try fm.moveItem(at: sentinel, to: stage)
                try await probeRecovery(root: tmp.url, suite: settings.suite, pending: false, retry: true)
            }
            // Inspect directly: reopening paths in the parent would itself run another recovery.
            let support = tmp.url.appendingPathComponent("Application Support/sSync")
            #expect(try fm.contentsOfDirectory(atPath: tmp.url.appendingPathComponent("tmp/ssync-export-staging").path).isEmpty)
            let manifest = try Data(contentsOf: support.appendingPathComponent("staging-ownership/export"))
            #expect(try JSONDecoder().decode([String: String].self, from: manifest).isEmpty)
            #expect(!fm.fileExists(atPath: support.appendingPathComponent("vault/header").path))
        }
    }
    private func stopLiveDisposal(in tmp: TempDirectory, suite: String, at step: String) async throws {
        try await withFixture(empty: true) { @MainActor fields in
            do {
                let client = try await RealVaultClient.open(paths: tmp.paths())
                let model = VaultViewModel(client: client, preferences: AppPreferences(suiteName: suite))
                try #require(await model.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
                _ = try await client.uploadStream(request: UploadRequest(parentID: VaultNode.rootID, name: "CanarySecretShareName.txt", size: 1),
                                                  source: DataByteSource(data: Data([42])), progress: nil, cancel: VaultCancellationToken())
                model.lock(); await model.waitForClose(); try #require(await model.awaitPendingCleanup())
            }
            try #require(try await runRecoveryProbe([tmp.url.path, suite, "live", step]) == 86)
        }
    }
    @Test(arguments: ["live", "cold"], DisposalStep.allCases)
    func processRestartAtStageTransitionDuringDisposal(mode: String, step: DisposalStep) async throws {
        try await runStoppedDisposalTrial(mode: mode, step: step, recoverCandidateFirst: true)
        if step == .manifestCandidateSynced {
            // Forget gets its own stopped writer, not a fixture already cleaned by recovery.
            try await runStoppedDisposalTrial(mode: mode, step: step, recoverCandidateFirst: false)
        }
    }
    private func runStoppedDisposalTrial(mode: String, step: DisposalStep, recoverCandidateFirst: Bool) async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fm = FileManager.default
        if mode == "cold" {
            _ = try StageCrashLayout.activeIntact.prepare(in: tmp)
            try #require(try await runRecoveryProbe([tmp.url.path, settings.suite, mode, step.rawValue]) == 86)
        } else { try await stopLiveDisposal(in: tmp, suite: settings.suite, at: step.rawValue) }
        // Inspect the stopped process's actual prefix without opening a new staging owner.
        let stage = mode == "live" ? "share" : "export"
        let manifest = tmp.url.appendingPathComponent("Application Support/sSync/staging-ownership/" + stage)
        let root = tmp.url.appendingPathComponent("tmp/ssync-" + stage + "-staging")
        if step == .manifestCandidateSynced {
            let metadata = manifest.deletingLastPathComponent(), candidate = metadata.appendingPathComponent(stage + ".tmp")
            let marker = Data((mode == "live" ? "CanarySecretShareName" : "payload").utf8)
            let candidateBytes = try Data(contentsOf: candidate)
            try #require(candidateBytes.range(of: marker) != nil)
            let intent = try #require(try DisposalJournalEntry.load(candidate).values.first)
            #expect(intent.phase == "detaching" && intent.disposalDirectory == nil)
            #expect(try Data(contentsOf: manifest).range(of: marker) == nil) // Not renamed yet.

            func verifyClean() throws {
                #expect(Set(try fm.contentsOfDirectory(atPath: metadata.path)).isSubset(of: ["share", "export"]))
                try auditDirectory(metadata, markers: [marker])
                try auditDirectory(tmp.url.appendingPathComponent("tmp"), markers: [marker])
                #expect(try fm.contentsOfDirectory(atPath: root.path).isEmpty)
                #expect(try DisposalJournalEntry.load(manifest).isEmpty)
            }
            if recoverCandidateFirst {
                try #require(try await runRecoveryProbe([tmp.url.path, settings.suite, "recover", "initial"]) == 0)
                try verifyClean()
            }
            try await probeRecovery(root: tmp.url, suite: settings.suite, pending: false)
            try verifyClean()
            return
        }
        let records = try DisposalJournalEntry.load(manifest)
        let (key, record) = try #require(records.first)
        let child = root.appendingPathComponent(key), quarantine = root.appendingPathComponent(record.disposalName)
        let tomb = quarantine.appendingPathComponent("tombstone")
        if step == .quarantineCreated {
            #expect(record.disposalDirectory == nil)
        } else if step != .removedDirectory {
            #expect(try AnchoredDirectory.open(quarantine).identity == record.disposalDirectory)
            if step != .detaching { #expect(try fm.contentsOfDirectory(atPath: child.path).isEmpty) }
        }
        switch step {
        case .manifestCandidateSynced: Issue.record("Candidate stop must be checked before decoding a quarantine record")
        case .quarantineCreated, .detaching:
            #expect(record.phase == "detaching"); #expect(try fm.contentsOfDirectory(atPath: quarantine.path).isEmpty)
            let entries = try fm.contentsOfDirectory(at: child, includingPropertiesForKeys: nil)
            #expect(entries.count == 1); #expect(record.exposedName == entries.first?.lastPathComponent)
            #expect(try Data(contentsOf: #require(entries.first)) == Data([42]))
        case .detached:
            #expect(record.phase == "detaching"); #expect(try Data(contentsOf: tomb) == Data([42]))
        case .sanitized, .disposing:
            #expect((record.exposedName == nil) == (step == .disposing))
            #expect(record.phase == (step == .sanitized ? "detaching" : "disposing")); #expect(try Data(contentsOf: tomb).isEmpty)
        case .unlinked, .released:
            #expect(record.phase == (step == .unlinked ? "disposing" : "leafReleased")); #expect(try fm.contentsOfDirectory(atPath: quarantine.path).isEmpty)
        case .removedDirectory:
            #expect(record.phase == "leafReleased"); #expect(!fm.fileExists(atPath: child.path)); #expect(!fm.fileExists(atPath: quarantine.path))
        }
        try await probeRecovery(root: tmp.url, suite: settings.suite, pending: false)
        #expect(try fm.contentsOfDirectory(atPath: root.path).isEmpty)
        #expect(try DisposalJournalEntry.load(manifest).isEmpty)
    }
    @Test(arguments: [true, false]) func recoveryOnlyBindsAnEmptyReservedQuarantine(obstructed: Bool) async throws {
        let tmp = try TempDirectory(), settings = TestSettings(), fm = FileManager.default
        let key = try StageCrashLayout.activeIntact.prepare(in: tmp)
        try #require(try await runRecoveryProbe([tmp.url.path, settings.suite, "cold", DisposalStep.quarantineCreated.rawValue]) == 86)
        let manifest = tmp.url.appendingPathComponent("Application Support/sSync/staging-ownership/export")
        let record = try #require(try DisposalJournalEntry.load(manifest)[key])
        let root = tmp.url.appendingPathComponent("tmp/ssync-export-staging"), quarantine = root.appendingPathComponent(record.disposalName)
        if obstructed {
            let foreign = quarantine.appendingPathComponent("tombstone"); try Data([17]).write(to: foreign)
            try await probeRecovery(root: tmp.url, suite: settings.suite, pending: true)
            let retained = try #require(try DisposalJournalEntry.load(manifest)[key])
            #expect(retained.disposalDirectory == nil); #expect(retained.phase == "detaching")
            #expect(try Data(contentsOf: foreign) == Data([17]))
            #expect(try Data(contentsOf: root.appendingPathComponent(key + "/payload")) == Data([42]))
            try fm.removeItem(at: foreign)
        } else {
            // Same disk prefix as process death after reservation but before mkdir.
            try fm.removeItem(at: quarantine)
        }
        try await probeRecovery(root: tmp.url, suite: settings.suite, pending: false, retry: obstructed)
        #expect(try fm.contentsOfDirectory(atPath: root.path).isEmpty); #expect(try DisposalJournalEntry.load(manifest).isEmpty)
    }
    @Test(arguments: ["moved", "linked"]) func processRestartAtStageTransitionAfterCompetingDetach(_ action: String) async throws {
        let tmp = try TempDirectory(), settings = TestSettings()
        try await stopLiveDisposal(in: tmp, suite: settings.suite, at: action)
        try await probeRecovery(root: tmp.url, suite: settings.suite, pending: true)
        let outside = tmp.url.appendingPathComponent(action)
        #expect(try Data(contentsOf: outside) == Data([42]))
        if action == "moved" {
            let root = try AnchoredDirectory.open(tmp.url.appendingPathComponent("tmp/ssync-share-staging"))
            let manifest = tmp.url.appendingPathComponent("Application Support/sSync/staging-ownership/share")
            let (key, record) = try #require(try DisposalJournalEntry.load(manifest).first)
            let quarantine = try root.child(record.disposalName), child = try root.child(key)
            #expect(record.phase == "detaching"); #expect(quarantine.identity == record.disposalDirectory)
            #expect(try quarantine.entries().isEmpty); #expect(try child.entries().isEmpty)
            let reader = try FileHandle(forReadingFrom: outside); defer { try? reader.close() }
            try FileManager.default.moveItem(at: outside, to: child.url.appendingPathComponent(try #require(record.exposedName)))
            try await probeRecovery(root: tmp.url, suite: settings.suite, pending: false, retry: true)
            var s = stat(); #expect(fstat(reader.fileDescriptor, &s) == 0); #expect(s.st_size == 0 && s.st_nlink == 0)
            #expect(try root.entries().isEmpty); #expect(try DisposalJournalEntry.load(manifest).isEmpty)
        }
    }
    @Test func postHeaderEraseFaultRequiresRetryOnFreshLaunch() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings()
            let fm = FileManager.default, obstruction = paths.dataDir.appendingPathComponent("store.db-journal")
            do {
                let client = try await RealVaultClient.open(paths: paths)
                let vm = VaultViewModel(client: client, preferences: settings.prefs)
                try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
                vm.lock(); await vm.waitForClose(); try #require(await vm.awaitPendingCleanup())
                // A directory in place of a SQLite side file makes the native sweep fail
                // *after* deleting the header, when state() already says notConfigured.
                try fm.createDirectory(at: obstruction, withIntermediateDirectories: false)
                await vm.resetVault()
                #expect(!fm.fileExists(atPath: paths.dataDir.appendingPathComponent("header").path))
                #expect(await client.state() == .notConfigured); #expect(settings.prefs.pendingErase)
            }
            try await probeRecovery(root: tmp.url, suite: settings.suite, pending: true, retry: true)
            do {
                let client = try await RealVaultClient.open(paths: paths)
                let prefs = AppPreferences(suiteName: settings.suite)
                let fresh = VaultViewModel(client: client, preferences: prefs, stagingCleanupJoin: { false })
                await fresh.setup(); #expect(fresh.eraseIncomplete); #expect(fresh.screen == .unlock)
                #expect(await !fresh.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
                try fm.removeItem(at: obstruction)
                await fresh.resetVault(); #expect(fresh.eraseIncomplete); #expect(prefs.pendingErase)
            }
            try await probeRecovery(root: tmp.url, suite: settings.suite, pending: false, retry: true)
        }
    }

    @Test func emptyServerMutationsAndAudit() async throws {
        try await withFixture(empty: true) { fields in
            let tmp = try TempDirectory(), paths = try tmp.paths()
            let client = try await RealVaultClient.open(paths: paths)
            let url = fields[0], token = fields[1], password = "initial-pass-canary", changed = "changed-pass-canary"
            let root = VaultNode.rootID
            #expect(await client.state() == .notConfigured)
            #expect(try await !client.probeServer(url: url, token: token).vaultInitialized)
            let recovery = try await client.createVault(url: url, token: token, deviceName: "device-canary", password: password)
            let key = try await client.exportSessionKey()
            #expect(key.count == 32)
            try await client.lock(); try await client.unlockWithRecoveryKey(recoveryKey: try #require(recovery.displayString()))
            try await client.lock(); try await client.unlockWithSessionKey(key: key)
            try await client.updateConnection(url: url, token: token, deviceName: "device-new-canary")
            try await client.setSpaceReserve(bytes: 1024)
            try await client.setTransferLimits(maxUploadBps: 0, maxDownloadBps: 0)
            let album = try await client.createFolder(parentId: root, name: "album-private-canary")
            let folder = try await client.createFolder(parentId: root, name: "move-target-canary")
            let name = "ทะเล-secret-canary.txt", renamed = "renamed-canary.txt"
            let content = Data("confidential-content-canary".utf8)
            let request = UploadRequest(parentID: album.id, name: name, mime: "text/plain", size: UInt64(content.count))
            let candidate = UploadCandidate(relativePath: name, kind: .file, size: request.size, mtimeMs: 0)
            #expect(try await client.checkUploadConflicts(parentId: album.id, candidates: [candidate]).isEmpty)
            let upload = try await client.uploadStream(request: request, source: DataByteSource(data: content), progress: nil, cancel: VaultCancellationToken())
            let id = upload.node.id
            #expect(upload.status == .uploaded)
            let conflicts = try await client.checkUploadConflicts(parentId: album.id, candidates: [candidate])
            #expect(conflicts.first?.existingNode.id == id)
            #expect(try await client.search(query: "ทะเล", offset: 0, limit: 10).first?.id == id)
            #expect(try await client.listChildren(parentId: album.id, sort: .name, descending: false, offset: 0, limit: 10).map(\.id) == [id])
            let snapshot = try await client.openSnapshot(id: id)
            #expect(try snapshot.reader.read(offset: 4, len: 6) == content.subdata(in: 4..<10))
            #expect(try await client.readFileRange(id: id, offset: 3, len: 7) == content.subdata(in: 3..<10))
            #expect(try await InMemoryMediaLoader(client: client).loadText(node: upload.node) == content)
            try checkExportConfinement(paths: paths)
            let destination = tmp.url.appendingPathComponent("user-chosen-export")
            try FileManager.default.createDirectory(at: destination, withIntermediateDirectories: false)
            let exports = await TransferManager(client: client, storagePaths: paths)
            await exports.exportNodes([upload.node], to: destination); await exports.drainWorker()
            #expect(try Data(contentsOf: destination.appendingPathComponent(name)) == content)
            try await client.setPinned(id: id, pinned: true)
            #expect(try await client.pinCount() == 1)
            #expect(try await client.listPins(offset: 0, limit: 1).first?.id == id)
            #expect(try await client.pinDownloadStep(maxBytes: 1 << 20).done)
            #expect(try await client.storageStats().pinnedBytes > 0)
            #expect(try await client.serverStats().blobCount > 0)
            #expect(try await client.renameNode(id: id, newName: renamed).name == renamed)
            #expect(try await client.moveNodes(ids: [id], destParentId: folder.id).first?.parentID == folder.id)
            try await client.changePassword(auth: .currentPassword(password), newPassword: changed)
            _ = try await client.syncNow()
            let markers = [album.name, folder.name, name, renamed, url, token, password, changed, try #require(recovery.displayString()), "device-canary", "device-new-canary"].map { Data($0.utf8) } + [content, try key.withData { Data([UInt8]($0)) }]
            try audit(paths, markers: markers)
            try await client.lock()
            #expect(await client.state() == .locked)
            try audit(paths, markers: markers)
            await #expect(throws: SsyncClientError.wrongPassword) { try await client.unlockWithPassword(password: password) }
            try await client.unlockWithPassword(password: changed)
            try await client.setPinned(id: id, pinned: false)
            #expect(try await client.deleteNodes(ids: [id]) == 1)
            try await client.reset(); #expect(await client.state() == .notConfigured)
        }
    }

    @Test func realClientContractAndForgetOvertakenByLock() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings()
            let client = try await RealVaultClient.open(paths: paths)
            _ = try await client.createVault(url: fields[0], token: fields[1], deviceName: "contract", password: "password")
            try await checkClientContract(client, password: "password")
            let vault = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vault.unlockWithPassword("password"))
            let lease = try vault.gate.acquire(), wiped = TestSignal()
            try lease.beginNative() // Hold reset behind an already-admitted worker.
            vault.onLockWipe = { wiped.signal() }
            let erase = Task { await vault.resetVault() }
            await wiped.wait(); vault.lock()
            let header = paths.dataDir.appendingPathComponent("header"), index = paths.dataDir.appendingPathComponent("store.db")
            let blobs = paths.cacheDir.appendingPathComponent("blobs")
            #expect(FileManager.default.fileExists(atPath: header.path)); #expect(FileManager.default.fileExists(atPath: index.path))
            #expect(FileManager.default.fileExists(atPath: blobs.path))
            lease.endNative(); await erase.value
            #expect(vault.screen == .setup); #expect(!vault.eraseIncomplete); #expect(await client.state() == .notConfigured)
            #expect(!FileManager.default.fileExists(atPath: header.path)); #expect(!FileManager.default.fileExists(atPath: index.path))
            #expect(!FileManager.default.fileExists(atPath: blobs.path))
            for suffix in ["-shm", "-wal", "-journal"] { #expect(!FileManager.default.fileExists(atPath: index.path + suffix)) }
        }
    }

    @Test func joinPrepopulatedAndSeekAcrossChunks() async throws {
        try await withFixture(empty: false) { fields in
            let tmp = try TempDirectory(), paths = try tmp.paths()
            let client = try await RealVaultClient.open(paths: paths)
            #expect(try await client.probeServer(url: fields[0], token: fields[1]).vaultInitialized)
            try await client.joinVault(url: fields[0], token: fields[1], deviceName: "ios-join-canary", password: fields[2])
            _ = try await client.syncNow()
            let photo = try #require(try await client.search(query: "ทะเล", offset: 0, limit: 5).first)
            #expect(photo.name == "ทะเล.jpg")
            let image = try await InMemoryMediaLoader(client: client).loadImage(node: photo)
            #expect(!image.isEmpty)
            let large = try #require(try await client.lookupExactChildren(parentId: photo.parentID, name: "many-chunks.bin").first)
            let source = URL(fileURLWithPath: fields[3]).appendingPathComponent("ภาพถ่าย/2025/many-chunks.bin")
            let expected = try Data(contentsOf: source)
            let snapshot = try await client.openSnapshot(id: large.id)
            let start = 4 * 1024 * 1024 - 7
            #expect(try snapshot.reader.read(offset: UInt64(start), len: 20) == expected.subdata(in: start..<start+20))
            try await client.lock()
            try audit(paths, markers: [photo.name, "ภาพถ่าย", large.name, "cache-only.txt", fields[0], fields[1], fields[2]].map { Data($0.utf8) } + [image, expected.subdata(in: start..<start+128)])
        }
    }

    // MARK: Phase 2 (P3-I1): storage extensions, managed sweep, erase

    @Test func storageFixtureFeaturesCheckpointGcAndTrustResetOnLock() async throws {
        try await withFixture(empty: false, mode: "--storage") { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings(), client = try await RealVaultClient.open(paths: paths)
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.joinVault(url: fields[0], token: fields[1], deviceName: "d", password: fields[2], trustCheckpoint: true))
            #expect(vm.checkpointTrust); #expect(try await client.checkpointTrust())
            await vm.syncNow()
            let features = try #require(try await client.storageFeatures())
            #expect(features == VaultStorageFeatures(checkpoint: true, maxCheckpointBytes: 16 << 20, gc: .plan))
            await vm.refreshMaintenance(); #expect(vm.maintenanceFeatures == features); #expect(!vm.isReadOnlySession)
            let head = try await client.serverStats().logHead
            guard case .published(let seq, let etag) = try await client.publishCheckpoint() else { Issue.record("expected publication"); return }
            #expect(seq == head); #expect(!etag.isEmpty)
            let preview = try await client.gcLivePreview(); #expect(preview.liveIds >= 1)
            guard case .done(let report) = try await client.gcDeclare() else { Issue.record("expected GC report"); return }
            #expect(!report.status.sweepable); #expect(report.status.reason == "legacy_v1"); #expect(report.declaredIds == preview.liveIds)
            #expect(String(describing: report).contains("REDACTED")); #expect(Mirror(reflecting: report).children.isEmpty)
            await vm.declareGcPlan(); guard case .done = vm.gcInspection else { Issue.record("vm GC"); return }
            // Core keeps the encrypted declaration journal under a scoped name (never the legacy `gc-declare.db`).
            #expect(try FileManager.default.contentsOfDirectory(atPath: paths.dataDir.path).contains { $0.hasPrefix("gc-declare-scoped-") })
            #expect(!FileManager.default.fileExists(atPath: paths.dataDir.appendingPathComponent("gc-declare.db").path))
            vm.lock(); await vm.waitForClose()
            #expect(!vm.checkpointTrust); #expect(vm.gcInspection == nil); #expect(vm.maintenanceFeatures == nil)
            #expect(try await client.checkpointTrust() == false)
            try #require(await vm.unlockWithPassword(fields[2])); #expect(try await client.checkpointTrust() == false)
            await vm.resetVault(); #expect(!vm.eraseIncomplete); #expect(vm.screen == .setup)
            for suffix in ["", "-shm", "-wal", "-journal"] {
                #expect(!FileManager.default.fileExists(atPath: paths.dataDir.appendingPathComponent("gc-declare.db" + suffix).path))
            }
        }
    }

    @Test func connectionUpdateRevokesNativeTrustAndRestoresMaintenance() async throws {
        try await withFixture(empty: false, mode: "--storage") { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.joinVault(url: fields[0], token: fields[1], deviceName: "d", password: fields[2], trustCheckpoint: true))
            #expect(try await client.checkpointTrust())
            #expect(await vm.updateConnection(url: fields[0], token: fields[1], deviceName: "renamed"))
            #expect(try await client.checkpointTrust() == false); #expect(!vm.checkpointTrust)
            #expect(vm.maintenanceFeatures != nil) // Restored without a lock/unlock cycle.
            await vm.setSessionCheckpointTrust(true); #expect(try await client.checkpointTrust())
            // A rejected replacement (wrong bearer) also never keeps prior-endpoint consent.
            #expect(await !vm.updateConnection(url: fields[0], token: "wrong-token", deviceName: "x"))
            #expect(try await client.checkpointTrust() == false); #expect(!vm.checkpointTrust)
            #expect(vm.maintenanceFeatures != nil)
        }
    }

    @Test func heldConnectionUpdateRefusesManagedOpenAndTrustGrant() async throws {
        try await withFixture(empty: false, mode: "--managed") { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let relay = FixtureRelay(); defer { relay.stop() }
            let url = try await relay.start(fields[0]), vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: url, token: fields[1], deviceName: "d", password: "p"))
            #expect(try await client.managedSweepPending().isEmpty) // Caches a handle for the current endpoint.
            try relay.arm(count: 1, path: "/v1/vault")
            let update = Task { try await client.updateConnection(url: url, token: fields[1], deviceName: "next") }
            try await relay.wait(count: 1)
            // While the replacement is in flight, neither the retired handle nor a fresh open
            // (which would capture the outgoing credentials) is usable, and nothing blocks.
            await #expect(throws: SsyncClientError.locked) { try await client.managedSweepPending() }
            await #expect(throws: SsyncClientError.locked) { try await client.setCheckpointTrust(true) }
            try await client.setCheckpointTrust(false) // Revocation is never refused.
            try relay.release(); _ = try? await update.value
            #expect(try await client.checkpointTrust() == false)
            #expect(try await client.managedSweepPending().isEmpty) // Reopened for the settled endpoint.
        }
    }

    @Test func connectionUpdateRevokesTrustBeforeReplacementIsPublished() async throws {
        try await withFixture(empty: false, mode: "--storage") { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let relay = FixtureRelay(); defer { relay.stop() }
            let url = try await relay.start(fields[0]), vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.joinVault(url: url, token: fields[1], deviceName: "d", password: fields[2], trustCheckpoint: true))
            #expect(try await client.checkpointTrust())
            try relay.arm(count: 1, path: "/v1/vault")
            let update = Task { try await client.updateConnection(url: url, token: fields[1], deviceName: "next") }
            try await relay.wait(count: 1)
            // configureSecret is still in flight: consent is already gone natively.
            #expect(try await client.checkpointTrust() == false)
            try relay.release(); _ = try? await update.value
        }
    }

    /// Supplementary stress coverage: many grants race each lock/reset; only the final native
    /// value is asserted. `grantPastValidationCannotReEnableTrustAfterRetirement` pins the
    /// decisive interleaving deterministically.
    @Test func racingTrustGrantsNeverSurviveLockOrReset() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), client = try await RealVaultClient.open(paths: tmp.paths())
            _ = try await client.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p")
            for round in 0..<40 {
                if round > 0 { try await client.unlockWithPassword(password: "p") }
                let grants = (0..<8).map { _ in Task.detached { try? await client.setCheckpointTrust(true) } }
                try await client.lock()
                for grant in grants { await grant.value }
                #expect(try await client.checkpointTrust() == false, "round \(round)")
            }
            try await client.unlockWithPassword(password: "p")
            let grants = (0..<8).map { _ in Task.detached { try? await client.setCheckpointTrust(true) } }
            try await client.reset()
            for grant in grants { await grant.value }
            #expect(try await client.checkpointTrust() == false)
        }
    }

    @Test func grantPastValidationCannotReEnableTrustAfterRetirement() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            // createVault's unjoined startup maintenance registers a leased `managedSweepPending`
            // worker too; the stats published after it are the barrier, then nothing is registered.
            try await eventually { vm.serverStats != nil }
            let lease = try vm.gate.acquire(), held = TestSignal(), resume = DispatchSemaphore(value: 0)
            let sessionHeld = TestSignal(), sessionResume = DispatchSemaphore(value: 0)
            #expect(lease.nativeWorkers == 0)
            defer { resume.signal(); sessionResume.signal() }
            let generation = client.sessionGeneration
            // Occupy the single-slot session executor: `lock()` retires synchronously, but its own
            // revocation stays queued, so the retired grant becomes the only trust-lock waiter.
            let sessionProbe = Task { try await BlockingIO.session.run { sessionHeld.signal(); sessionResume.wait() } }
            await sessionHeld.wait()
            // Hold the grant/revocation lock, so a grant that passes admission pauses exactly
            // before its critical section (validation and the store share that lock).
            let holder = Task {
                try await BlockingIO.shared.run { client.trustLock.lock(); held.signal(); resume.wait(); client.trustLock.unlock() }
            }
            await held.wait()
            let grant = Task { try await lease.call { try await client.setCheckpointTrust(true) } }
            // Barrier: through the lease, `.joinLocal` registers the worker only after `validate`
            // passed, and its very next step is the held lock.
            try await eventually { lease.nativeWorkers == 1 }
            let locking = Task { try await client.lock() }
            // Barrier: retirement has advanced the generation while no revocation has run yet.
            try await eventually { client.sessionGeneration == generation &+ 1 }
            resume.signal(); _ = try? await holder.value
            // The validated grant now stores unopposed unless it re-checks the session itself.
            await #expect(throws: SsyncClientError.locked) { try await grant.value }
            #expect(try await client.checkpointTrust() == false)
            sessionResume.signal(); _ = try? await sessionProbe.value
            _ = try await locking.value
            #expect(await client.state() == .locked)
        }
    }

    @Test func lostReclaimReplyRetriesSavedRequestAcrossRelock() async throws {
        try await withFixture(empty: false, mode: "--managed") { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let relay = FixtureRelay(); defer { relay.stop() }
            let url = try await relay.start(fields[0]), vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: url, token: fields[1], deviceName: "d", password: "p"))
            guard case .done(let sealed) = try await client.managedSweepPreview() else { Issue.record("expected seal"); return }
            // The server commits the reclaim, but every reply (initial + 3 transport retries) is lost.
            try relay.arm(count: 4, path: "/v2/managed/sweeps/\(sealed.manifest)/reclaim", mode: "drop_reply")
            await vm.confirmManagedSweep(manifest: sealed.manifest)
            try await relay.wait(count: 4); #expect(vm.sweepOutcome == nil)
            let saved = try #require(vm.managedPending.first { $0.manifest == sealed.manifest })
            vm.lock(); await vm.waitForClose(); try #require(await vm.unlockWithPassword("p"))
            await vm.refreshMaintenance(); #expect(vm.managedPending.contains(saved))
            // The UI Retry action: same manifest, same journaled request identity.
            await vm.confirmManagedSweep(manifest: saved.manifest)
            guard case .done(let receipt) = vm.sweepOutcome else { Issue.record("expected original receipt"); return }
            #expect(receipt.manifest == saved.manifest); #expect(receipt.request == saved.requestId)
            #expect(vm.managedPending.isEmpty)
        }
    }

    @Test func heldManagedRpcDoesNotBlockJournalCallsLockOrErase() async throws {
        try await withFixture(empty: false, mode: "--managed") { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings(), client = try await RealVaultClient.open(paths: paths)
            let relay = FixtureRelay(); defer { relay.stop() }
            let url = try await relay.start(fields[0]), vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: url, token: fields[1], deviceName: "d", password: "p"))
            #expect(try await client.managedSweepPending().isEmpty)
            try relay.arm(count: 1, path: "/managed/sweeps")
            let preview = Task { try await client.managedSweepPreview() }
            try await relay.wait(count: 1)
            // The preview RPC is held by the server; local journal work, trust, lock and
            // erase all complete without waiting for it.
            #expect(try await client.managedSweepPending().isEmpty)
            try await client.setCheckpointTrust(true); try await client.setCheckpointTrust(false)
            vm.lock(); await vm.waitForClose()
            await vm.resetVault(); #expect(!vm.eraseIncomplete); #expect(vm.screen == .setup)
            #expect(!FileManager.default.fileExists(atPath: paths.dataDir.appendingPathComponent("managed").path))
            try relay.release()
            await #expect(throws: SsyncClientError.locked) { try await preview.value }
            #expect(!FileManager.default.fileExists(atPath: paths.dataDir.appendingPathComponent("managed").path))
        }
    }

    /// Through the lease (unlike the bare preview call in `heldManagedRpcDoesNotBlock…`), a
    /// confirm is a drained journal writer: the lock is immediate and, since Core 3119d7c binds
    /// disposable managed sends to their cancellation owner, interrupts the held request, so the
    /// drain completes without the server ever replying; the reply released later is discarded.
    @Test func heldSweepConfirmNeverBlocksTheLockAndItsLateReplyIsDiscarded() async throws {
        try await withFixture(empty: false, mode: "--managed") { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings(), client = try await RealVaultClient.open(paths: paths)
            let relay = FixtureRelay(); defer { relay.stop() }
            let url = try await relay.start(fields[0]), vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: url, token: fields[1], deviceName: "d", password: "p"))
            guard case .done(let sealed) = try await client.managedSweepPreview() else { Issue.record("expected seal"); return }
            // createVault's unjoined startup maintenance also registers leased workers; wait for the
            // stats it publishes afterwards, so the confirm below is the only one counted.
            try await eventually { vm.serverStats != nil }
            let lease = try vm.gate.acquire(), finished = TestSignal()
            #expect(lease.nativeWorkers == 0)
            try relay.arm(count: 1, path: "/v2/managed/sweeps/\(sealed.manifest)/reclaim")
            // Through the session lease, so `.joinLocal` registers this journal writer with the
            // very lease that close and erase drain (a bare client call registers nothing).
            let confirm = Task {
                defer { finished.signal() }
                _ = try await lease.call { try await client.managedSweepConfirm(manifest: sealed.manifest, cancel: VaultCancellationToken()) }
            }
            try await relay.wait(count: 1)
            #expect(lease.nativeWorkers == 1) // Registered: close and erase wait for exactly this worker.
            // The vault itself locks at once (keys wiped) while the server still holds the reply:
            // no Swift lock spans the request and the native lock runs on its own executor.
            vm.lock()
            try await eventually { await client.state() == .locked }
            // The held request is interrupted (TransportInterrupt on the managed send), not left
            // for the transport's 75 s read timeout: the worker and the close drain finish while
            // the server is still holding the reply.
            try await eventually { lease.nativeWorkers == 0 }
            await vm.waitForClose(); await finished.wait()
            await #expect(throws: SsyncClientError.locked) { try await confirm.value }
            try relay.release() // A late reply now has no reader.
            await vm.resetVault(); #expect(!vm.eraseIncomplete); #expect(vm.screen == .setup)
            #expect(!FileManager.default.fileExists(atPath: paths.dataDir.appendingPathComponent("managed").path))
        }
    }

    @Test func lateManagedReplyAcrossEndpointReplacementIsDiscarded() async throws {
        try await withFixture(empty: false, mode: "--managed") { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let relay = FixtureRelay(); defer { relay.stop() }
            let url = try await relay.start(fields[0]), vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: url, token: fields[1], deviceName: "d", password: "p"))
            #expect(try await client.managedSweepPending().isEmpty) // A handle bound to the outgoing endpoint.
            try relay.arm(count: 1, path: "/managed/sweeps")
            let preview = Task { try await client.managedSweepPreview() }
            try await relay.wait(count: 1)
            // The replacement neither waits for the held RPC nor accepts its late reply.
            try await client.updateConnection(url: url, token: fields[1], deviceName: "next")
            #expect(try await client.managedSweepPending().isEmpty) // Reopened for the settled endpoint.
            try relay.release()
            await #expect(throws: SsyncClientError.locked) { try await preview.value }
            guard case .done = try await client.managedSweepPreview() else { Issue.record("expected settled preview"); return }
        }
    }

    @Test func retirementBetweenAdmissionAndJournalCreationNeverRecreatesTheDirectory() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), client = try await RealVaultClient.open(paths: paths)
            _ = try await client.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p")
            let journal = paths.dataDir.appendingPathComponent("managed")
            #expect(!FileManager.default.fileExists(atPath: journal.path))
            // Hold the creation/removal lock as a concurrent removal would, so the first managed
            // call is admitted for this session and then paused before it can create anything.
            let held = TestSignal(), resume = DispatchSemaphore(value: 0)
            defer { resume.signal() } // Never strand the creation lock if a barrier check throws.
            let holder = Task {
                try await BlockingIO.shared.run { client.journalDirLock.lock(); held.signal(); resume.wait(); client.journalDirLock.unlock() }
            }
            await held.wait()
            let pending = Task { try await client.managedSweepPending() }
            // Barrier: the admission lock is held only between admission and the (held) creation
            // lock, so a failed try() proves the worker is paused exactly at the creation boundary.
            func admitted() -> Bool {
                guard client.managedOpenLock.`try`() else { return true }
                client.managedOpenLock.unlock(); return false
            }
            try await eventually { admitted() }
            // Retirement lands while that worker is between admission and creation.
            try await client.lock()
            resume.signal(); _ = try? await holder.value
            await #expect(throws: SsyncClientError.locked) { try await pending.value }
            #expect(!FileManager.default.fileExists(atPath: journal.path))
            try await client.reset(); try await client.verifyErase()
            #expect(!FileManager.default.fileExists(atPath: journal.path))
        }
    }

    @Test func managedFixtureAnchoredPreviewConfirmCancelAndErase() async throws {
        try await withFixture(empty: false, mode: "--managed") { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings(), client = try await RealVaultClient.open(paths: paths)
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            #expect(try await client.managedSweepPending().isEmpty)
            let journal = paths.dataDir.appendingPathComponent("managed")
            var isDir: ObjCBool = false
            #expect(FileManager.default.fileExists(atPath: journal.path, isDirectory: &isDir) && isDir.boolValue)
            let mode = try #require(try FileManager.default.attributesOfItem(atPath: journal.path)[.posixPermissions] as? Int)
            #expect(mode & 0o777 == 0o700)
            #expect(try journal.resourceValues(forKeys: [.isExcludedFromBackupKey]).isExcludedFromBackup == true)
            #expect(FileManager.default.fileExists(atPath: journal.appendingPathComponent("pending.db").path))
            guard case .done(let manifest) = try await client.managedSweepPreview() else { Issue.record("expected sealed preview"); return }
            #expect(manifest.entries.isEmpty); #expect(manifest.totalDeclaredBytes == 0)
            guard case .done(let receipt) = try await client.managedSweepConfirm(manifest: manifest.manifest, cancel: VaultCancellationToken()) else {
                Issue.record("expected receipt"); return
            }
            #expect(receipt.manifest == manifest.manifest); #expect(receipt.reclaimedDeclaredBytes == 0)
            #expect(try await client.managedSweepPending().isEmpty)
            #expect(try await client.managedSweepConfirm(manifest: manifest.manifest, cancel: VaultCancellationToken()) == .executed)
            await #expect(throws: SsyncClientError.notFound) { try await client.managedSweepCancel(manifest: manifest.manifest) }
            await #expect(throws: SsyncClientError.invalidArgument) { try await client.managedSweepConfirm(manifest: "short", cancel: VaultCancellationToken()) }
            // View-model flow over the same journal.
            await vm.previewManagedSweep(); let sealed = try #require(vm.managedPreview)
            await vm.confirmManagedSweep(manifest: sealed.manifest)
            #expect(!vm.isSweeping); #expect(vm.maintenanceError == nil)
            // The same empty eligible set may reseal to the already-reclaimed manifest.
            #expect(vm.sweepOutcome == .executed || { if case .done = vm.sweepOutcome { true } else { false } }())
            // Lock drops the cached handle; the successor session reopens it.
            vm.lock(); await vm.waitForClose()
            await #expect(throws: SsyncClientError.locked) { try await client.managedSweepPending() }
            try #require(await vm.unlockWithPassword("p")); #expect(try await client.managedSweepPending().isEmpty)
            await vm.resetVault(); #expect(!vm.eraseIncomplete); #expect(vm.screen == .setup)
            #expect(!FileManager.default.fileExists(atPath: journal.path))
            try await client.verifyErase()
        }
    }

    // MARK: Phase 3 (Core 3119d7c): durable receipts, policy and focus across lock/unlock

    /// Exactly one 32-byte receipt per queued job, under the protected data dir; nothing else.
    private func receipts(_ paths: VaultStoragePaths) throws -> [String: Data] {
        var found: [String: Data] = [:]
        for name in try FileManager.default.contentsOfDirectory(atPath: paths.dataDir.path) where name.hasPrefix("upload-source-") {
            found[name] = try Data(contentsOf: paths.dataDir.appendingPathComponent(name))
        }
        return found
    }

    @Test func durableReceiptRestoresAndRebindsOnlyTheSameFileAfterUnlock() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings()
            let client = try await RealVaultClient.open(paths: paths), vm = VaultViewModel(client: client, preferences: settings.prefs)
            settings.prefs.transferPolicyPaused = true // Saved (non-vault) preference; Core must get it again after unlock.
            try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            #expect(try await client.transferPolicyBlock() == .paused)
            let transfers = TransferManager(vault: vm, storagePaths: paths), root = VaultNode.rootID
            #expect(transfers.durableUploads)
            vm.onAdmissionChanged = { [weak transfers] in transfers?.resumePolicyBlocked() }
            let picked = tmp.url.appendingPathComponent("picked-canary-dir"); try FileManager.default.createDirectory(at: picked, withIntermediateDirectories: false)
            let original = picked.appendingPathComponent("receipt-canary-original.bin"), swapped = picked.appendingPathComponent("receipt-canary-swapped.bin")
            let bytes = Data("original-content-canary".utf8), other = Data("swapped!-content-canary".utf8)
            try #require(bytes.count == other.count)
            try bytes.write(to: original); try other.write(to: swapped)
            let name = "durable-canary.bin", size = UInt64(bytes.count)
            func spec(_ url: URL) -> TransferManager.UploadUploadSpec { .init(sourceURL: url, name: name, size: size) }

            // 1. Typed policy error: the durable row pauses, Core keeps the job queued, a receipt binds it.
            try await transfers.beginUpload(parentID: root, specs: [spec(original)]); await transfers.drainWorker()
            let paused = try #require(transfers.rows.first)
            #expect(paused.status == .paused); #expect(paused.errorMessage == VaultPolicyBlock.paused.message)
            let job = try #require(transfers.durableJobID(for: paused.id))
            #expect(try await client.transferList(offset: 0, limit: 10).map(\.id) == [job])
            #expect(try await client.transferList(offset: 0, limit: 10).first?.state == .queued)
            let receipt = try #require(try receipts(paths)[DurableSourceIdentity.leaf(job)]); #expect(receipt.count == 32)
            #expect(try receipts(paths).count == 1)
            // Direct typed error (no host mapping): Core refuses the run before dispatch.
            await #expect(throws: SsyncClientError.policyBlocked) {
                try await client.transferRun(job: job, source: DataByteSource(data: bytes), progress: nil, cancel: VaultCancellationToken())
            }

            // 2. Lock forgets rows, descriptors and Core's session policy; the receipt survives.
            vm.lock(); await vm.waitForClose()
            // Audit the closed store, not live SQLite rollback journals being unlinked by maintenance.
            try auditDirectory(paths.dataDir, markers: ["receipt-canary", "picked-canary-dir", name].map { Data($0.utf8) } + [bytes, other])
            #expect(transfers.rows.isEmpty); #expect(transfers.durableSources.count == 0)
            #expect(try receipts(paths)[DurableSourceIdentity.leaf(job)] == receipt)
            try #require(await vm.unlockWithPassword("p"))
            #expect(try await client.transferPolicyBlock() == .paused) // Re-applied before the session opened.
            #expect(await transfers.restoreDurableUploads() == 1)
            let restored = try #require(transfers.rows.first)
            #expect(restored.status == .paused); #expect(restored.errorMessage == TransferManager.restoredSourceMessage)
            #expect(transfers.restoredJobIDs == [job])

            // 3. A different file presented under the same request dedups into the job but cannot
            // rebind it: the receipt is identity-bound, so the swapped bytes never join the journal.
            try await transfers.beginUpload(parentID: root, specs: [spec(swapped)]); await transfers.drainWorker()
            let refused = try #require(transfers.rows.last)
            #expect(refused.status == .failed); #expect(refused.errorMessage == SsyncClientError.conflict.message)
            #expect(transfers.durableJobID(for: refused.id) == nil); #expect(transfers.restoredJobIDs == [job])
            #expect(try receipts(paths)[DurableSourceIdentity.leaf(job)] == receipt)
            #expect(try await client.lookupExactChildren(parentId: root, name: name).isEmpty)

            // 4. Unpause natively, then re-pick the original: same job, same receipt, published once.
            settings.prefs.transferPolicyPaused = false; await vm.transferPolicyDidChange()
            #expect(try await client.transferPolicyBlock() == nil); #expect(vm.policyBlock == nil)
            try await transfers.beginUpload(parentID: root, specs: [spec(original)]); await transfers.drainWorker()
            let done = try #require(transfers.rows.last)
            #expect(done.status == .finished); #expect(transfers.durableJobID(for: done.id) == job)
            #expect(!transfers.rows.contains { $0.id == restored.id }); #expect(transfers.restoredJobIDs.isEmpty)
            let node = try #require(try await client.lookupExactChildren(parentId: root, name: name).first)
            #expect(try await client.readFileRange(id: node.id, offset: 0, len: UInt32(size)) == bytes)
            #expect(try await client.transferList(offset: 0, limit: 10).first?.state == .done)

            // 5. Clear Finished forgets the Core row, then its receipt.
            transfers.clearFinished()
            try await eventually { (try? self.receipts(paths).isEmpty) == true }
            #expect(try await client.transferList(offset: 0, limit: 10).isEmpty)
            await vm.resetVault(); #expect(!vm.eraseIncomplete); try await client.verifyErase()
        }
    }

    @Test func missingOrForgedReceiptFailsClosedAndEraseRemovesReceipts() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings()
            let client = try await RealVaultClient.open(paths: paths), vm = VaultViewModel(client: client, preferences: settings.prefs)
            settings.prefs.transferPolicyPaused = true
            try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            let transfers = TransferManager(vault: vm, storagePaths: paths), root = VaultNode.rootID
            let files = try (0..<2).map { i in
                let url = tmp.url.appendingPathComponent("src-\(i)"); try Data("payload-\(i)".utf8).write(to: url); return url
            }
            for (i, url) in files.enumerated() {
                try await transfers.beginUpload(parentID: root, specs: [.init(sourceURL: url, name: "job-\(i)", size: 9)]); await transfers.drainWorker()
            }
            let jobs = try transfers.rows.map { try #require(transfers.durableJobID(for: $0.id)) }
            try #require(jobs.count == 2); #expect(try receipts(paths).count == 2)
            vm.lock(); await vm.waitForClose()
            // Crash between Core enqueue and receipt creation (receipt absent), and a tampered receipt.
            try FileManager.default.removeItem(at: paths.dataDir.appendingPathComponent(DurableSourceIdentity.leaf(jobs[0])))
            try Data(repeating: 0xA5, count: 32).write(to: paths.dataDir.appendingPathComponent(DurableSourceIdentity.leaf(jobs[1])))
            try #require(await vm.unlockWithPassword("p")); #expect(await transfers.restoreDurableUploads() == 2)
            for (i, url) in files.enumerated() {
                try await transfers.beginUpload(parentID: root, specs: [.init(sourceURL: url, name: "job-\(i)", size: 9)]); await transfers.drainWorker()
                let row = try #require(transfers.rows.last)
                #expect(row.status == .failed)
                #expect(row.errorMessage == (i == 0 ? SsyncClientError.missingFile : .conflict).message)
            }
            // Fail closed: no receipt was (re)created for the restored job, nothing published.
            #expect(!FileManager.default.fileExists(atPath: paths.dataDir.appendingPathComponent(DurableSourceIdentity.leaf(jobs[0])).path))
            #expect(try await client.listChildren(parentId: root, sort: .name, descending: false, offset: 0, limit: 10).isEmpty)
            // Forget Local Vault removes every receipt; verifyErase would refuse a leftover one.
            await vm.resetVault(); #expect(!vm.eraseIncomplete); #expect(try receipts(paths).isEmpty)
            try await client.verifyErase()
            try Data(repeating: 0, count: 32).write(to: paths.dataDir.appendingPathComponent(DurableSourceIdentity.leaf(1)))
            await #expect(throws: SsyncClientError.io) { try await client.verifyErase() }
        }
    }

    @Test func policyConnectivityAndFocusAreReappliedAfterUnlock() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            let browser = VaultBrowserViewModel(vault: vm, monitor: AlwaysWiFiMonitor())
            settings.prefs.transferPolicyWifiLanOnly = true
            try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            // Unknown connectivity fails closed under Wi-Fi/LAN-only.
            #expect(vm.networkClass == .unknown); #expect(try await client.transferPolicyBlock() == .network)
            var admissions = 0; vm.onAdmissionChanged = { admissions += 1 }
            await vm.reportNetworkClass(.cellular); #expect(vm.policyBlock == .network)
            await vm.reportNetworkClass(.wifi); #expect(vm.policyBlock == nil); #expect(try await client.transferPolicyBlock() == nil)
            #expect(admissions == 2)
            let folder = try await client.createFolder(parentId: VaultNode.rootID, name: "focus")
            #expect(try await client.activeFolder() == nil)
            #expect(await browser.openFolder(id: folder.id)); #expect(try await client.activeFolder() == folder.id)

            vm.lock(); await vm.waitForClose()
            await vm.reportNetworkClass(.cellular) // Locked: recorded host-side, not sent.
            try #require(await vm.unlockWithPassword("p"))
            // Core forgot policy, connectivity and focus on lock; the host re-applied the first two.
            #expect(try await client.transferPolicyBlock() == .network)
            #expect(try await client.activeFolder() == nil)
            await vm.reportNetworkClass(.lan); #expect(try await client.transferPolicyBlock() == nil)
            // Focus is re-established by the next listing after unlock (the browser wiped its focus).
            #expect(await browser.openFolder(id: folder.id)); #expect(try await client.activeFolder() == folder.id)
            #expect(await browser.openRoot()); #expect(try await client.activeFolder() == VaultNode.rootID)
            // A file is not a valid focus target: typed refusal, previous focus kept.
            let file = try await client.uploadStream(request: UploadRequest(parentID: VaultNode.rootID, name: "f", size: 1),
                                                     source: DataByteSource(data: Data([1])), progress: nil, cancel: VaultCancellationToken())
            await #expect(throws: SsyncClientError.invalidArgument) { try await client.setActiveFolder(file.node.id) }
            #expect(try await client.activeFolder() == VaultNode.rootID)
            // Explicit pause outranks connectivity, and the one-shot path gets the same typed error.
            settings.prefs.transferPolicyPaused = true; await vm.transferPolicyDidChange()
            #expect(vm.policyBlock == .paused); #expect(try await client.transferPolicyBlock() == .paused)
            await #expect(throws: SsyncClientError.policyBlocked) {
                try await client.uploadStream(request: UploadRequest(parentID: VaultNode.rootID, name: "g", size: 1),
                                              source: DataByteSource(data: Data([2])), progress: nil, cancel: VaultCancellationToken())
            }
            #expect(try await client.lookupExactChildren(parentId: VaultNode.rootID, name: "g").isEmpty)
        }
    }

    @Test func verifyEraseRejectsLeftoverManagedJournalAndGcDeclaration() async throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), client = try await RealVaultClient.open(paths: paths)
        try await client.verifyErase()
        try FileManager.default.createDirectory(at: paths.dataDir.appendingPathComponent("managed"), withIntermediateDirectories: false)
        await #expect(throws: SsyncClientError.io) { try await client.verifyErase() }
        try await client.reset(); try await client.verifyErase()
        try Data([1]).write(to: paths.dataDir.appendingPathComponent("gc-declare.db-wal"))
        await #expect(throws: SsyncClientError.io) { try await client.verifyErase() }
    }
}
#endif
