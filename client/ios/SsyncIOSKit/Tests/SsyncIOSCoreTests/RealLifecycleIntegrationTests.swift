#if os(macOS)
import Foundation
import Testing
@testable import SsyncIOSCore

/// The fixture keeps its loopback server alive until stdin closes.
private func withLifecycleFixture(empty: Bool, _ body: @MainActor ([String]) async throws -> Void) async throws {
    let child = Process(), input = Pipe(), output = Pipe(), stopped = TestSignal()
    let env = ProcessInfo.processInfo.environment
    if let executable = env["SSYNC_BINDING_FIXTURE"] {
        child.executableURL = URL(fileURLWithPath: executable); child.arguments = empty ? ["--empty"] : []
    } else {
        let cargo = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".cargo/bin/cargo")
        child.currentDirectoryURL = (0..<5).reduce(URL(fileURLWithPath: #filePath)) { url, _ in url.deletingLastPathComponent() }
        child.executableURL = cargo
        child.arguments = ["run", "--locked", "-p", "ssync-ffi", "--example", "binding_fixture"] + (empty ? ["--", "--empty"] : [])
        child.environment = env.merging(["PATH": cargo.deletingLastPathComponent().path + ":" + (env["PATH"] ?? "")]) { _, new in new }
    }
    child.standardInput = input; child.standardOutput = output
    child.terminationHandler = { _ in stopped.signal() }; try child.run()
    do {
        let fields = try await BlockingIO.shared.run {
            var fields: [String] = [], line = Data()
            while fields.count < (empty ? 2 : 4) {
                guard let byte = try output.fileHandleForReading.read(upToCount: 1)?.first else { throw CocoaError(.fileReadUnknown) }
                if byte == 10 { fields.append(String(decoding: line, as: UTF8.self)); line.removeAll() } else { line.append(byte) }
            }
            return fields
        }
        try await body(fields)
    } catch { input.fileHandleForWriting.closeFile(); await stopped.wait(); throw error }
    input.fileHandleForWriting.closeFile(); await stopped.wait()
}

/// Unlike the failure-injection relay, hold and then deliver the *successful* upstream reply.
@MainActor private final class FixtureRelay {
    private let child = Process(), dir = try! TempDirectory()
    private static let script = #"""
import http.client, http.server, pathlib, sys, threading, time, urllib.parse
upstream = urllib.parse.urlparse(sys.argv[1])
assert upstream.hostname in ('127.0.0.1', 'localhost')
root, lock, count = pathlib.Path(sys.argv[2]), threading.Lock(), 0
class Relay(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    def log_message(self, *args): pass
    def forward(self):
        global count
        body = self.rfile.read(int(self.headers.get('Content-Length', '0')))
        conn = http.client.HTTPConnection(upstream.hostname, upstream.port, timeout=15)
        try:
            conn.request(self.command, self.path, body, dict(self.headers))
            resp = conn.getresponse()
            data = resp.read()
            hold = None
            with lock:
                if (root/'arm').exists():
                    n, path = (root/'arm').read_text().split()
                    if path in self.path and count < int(n):
                        count += 1
                        hold = root/str(count)
            if hold:
                hold.write_text(str(resp.status))
                deadline = time.monotonic() + 12
                while not (root/'release').exists():
                    if time.monotonic() > deadline:
                        (root/'timeout').touch()
                        break
                    time.sleep(.005)
            self.send_response_only(resp.status)
            self.send_header('Connection', 'close')
            self.close_connection = True
            for k, v in resp.getheaders():
                if k.lower() not in ('connection', 'content-length', 'transfer-encoding'): self.send_header(k, v)
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        finally: conn.close()
    do_GET = do_POST = do_PUT = do_HEAD = forward
server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Relay)
(root/'port').write_text(str(server.server_port))
server.serve_forever()
"""#
    func start(_ upstream: String) async throws -> String {
        child.executableURL = URL(fileURLWithPath: "/usr/bin/python3")
        child.arguments = ["-c", Self.script, upstream, dir.url.path]; try child.run()
        let port = dir.url.appendingPathComponent("port")
        try await eventually { (try? String(contentsOf: port, encoding: .utf8)).flatMap(Int.init) != nil }
        var url = try #require(URLComponents(string: upstream)); url.port = try Int(String(contentsOf: port, encoding: .utf8))
        return try #require(url.string)
    }
    func arm(_ path: String, count: Int = 1) throws {
        try Data("\(count) \(path)".utf8).write(to: dir.url.appendingPathComponent("arm"), options: .atomic)
    }
    func wait(_ count: Int = 1) async throws {
        let receipts = (1...count).map { dir.url.appendingPathComponent(String($0)) }
        // One bounded wait for the entire batch: receipt numbers are assigned before their
        // files are written, so seeing the last receipt does not prove the others are ready.
        try await eventually {
            receipts.allSatisfy { (try? String(contentsOf: $0, encoding: .utf8)).flatMap(Int.init) != nil }
        }
        for receipt in receipts {
            let status = try Int(String(contentsOf: receipt, encoding: .utf8)) ?? 0
            try #require((200..<300).contains(status), "Held receipt \(receipt.lastPathComponent) must be HTTP 2xx")
        }
    }
    func assertHeld(_ count: Int) {
        for index in 1...count {
            #expect(FileManager.default.fileExists(atPath: dir.url.appendingPathComponent(String(index)).path))
        }
        #expect(!FileManager.default.fileExists(atPath: dir.url.appendingPathComponent("release").path))
        #expect(!FileManager.default.fileExists(atPath: dir.url.appendingPathComponent("timeout").path))
    }
    func release() throws {
        #expect(!FileManager.default.fileExists(atPath: dir.url.appendingPathComponent("timeout").path))
        try Data().write(to: dir.url.appendingPathComponent("release"))
    }
    func stop() { if child.isRunning { child.terminate(); child.waitUntilExit() } }
}

private final class RefusedSync: UserDefaults {
    override func synchronize() -> Bool { false }
}

// Serialize with the other real relay tests: several intentionally saturate a whole process-wide lane.
extension RealVaultIntegrationTests {
    @Test func dismissedEndpointWaiterStillAdoptsSuccessfulChange() async throws {
        try await withLifecycleFixture(empty: false) { fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let old = FixtureRelay(), new = FixtureRelay(); defer { old.stop(); new.stop() }
            let first = try await old.start(fields[0]), next = try await new.start(fields[0])
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.joinVault(url: first, token: fields[1], deviceName: "first", password: fields[2]))
            try await eventually { vm.serverStats != nil }; await vm.syncNow(); try #require(vm.lastSync != nil)
            try old.arm("/v1/stats"); var staleFinished = false
            let stale = Task { await vm.refreshServerStats(); staleFinished = true }; try await old.wait()
            var notices = 0; vm.onIndexMayHaveChanged = { notices += 1 }
            let revision = vm.endpointRevision; try new.arm("/v1/vault")
            let caller = Task { await vm.updateConnection(url: next, token: fields[1], deviceName: "next") }
            try await new.wait(); caller.cancel(); #expect(await !caller.value); #expect(vm.isBusy)
            #expect(await !vm.updateConnection(url: first, token: fields[1], deviceName: "other"))
            try new.release(); try await eventually { !vm.isBusy }
            #expect(vm.endpointRevision == revision + 1); #expect(notices == 1); #expect(vm.screen == .unlocked)
            #expect(vm.serverStats == nil); #expect(vm.lastSync == nil); #expect(!vm.isOffline)
            #expect(!staleFinished); try old.release(); await stale.value
            #expect(vm.serverStats == nil); #expect(vm.lastSync == nil); #expect(!vm.isOffline)
        }
    }

    @Test func heldCreateCannotDelayCloseOrCertifyErase() async throws {
        try await withLifecycleFixture(empty: true) { fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let relay = FixtureRelay(); defer { relay.stop() }; let url = try await relay.start(fields[0])
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            // Server has created the vault but native has not received the receipt.
            try relay.arm("/v1/vault")
            let create = Task { await vm.createVault(url: url, token: fields[1], deviceName: "d", password: "p") }
            try await relay.wait(); vm.lock(); await vm.waitForClose(); #expect(await !create.value)
            await #expect(throws: SsyncClientError.locked) { try await client.unlockWithPassword(password: "p") }
            #expect(await !vm.unlockWithPassword("p")); await vm.waitForClose()
            await vm.resetVault(); #expect(vm.eraseIncomplete); #expect(settings.prefs.pendingErase); #expect(vm.screen == .unlock)
            try relay.release(); try await eventually { (try? client.beforeOpen()) != nil }
            #expect(try await client.confirmedState() != .unlocked); #expect(vm.gate.lease == nil)
            await vm.resetVault(); #expect(!settings.prefs.pendingErase); #expect(!vm.eraseIncomplete); #expect(vm.screen == .setup)
        }
    }

    @Test func directlyCancelledCreateClosesBeforeReopen() async throws {
        try await withLifecycleFixture(empty: true) { fields in
            let tmp = try TempDirectory(), client = try await RealVaultClient.open(paths: tmp.paths())
            let relay = FixtureRelay(); defer { relay.stop() }; let url = try await relay.start(fields[0])
            try relay.arm("/v1/vault")
            let create = Task { try await client.createVault(url: url, token: fields[1], deviceName: "d", password: "p") }
            try await relay.wait(); create.cancel()
            await #expect(throws: CancellationError.self) { try await create.value }
            #expect(throws: SsyncClientError.locked) { try client.beforeOpen() }
            try relay.release(); try await eventually { (try? client.beforeOpen()) != nil }
            #expect(try await client.confirmedState() == .locked)
            try await client.unlockWithPassword(password: "p"); #expect(try await client.confirmedState() == .unlocked)
            try await client.lock()
        }
    }

    @Test func cancelledRefusedCreatePreservesOpenLeaseAndLiveQuery() async throws {
        try await withLifecycleFixture(empty: true) { fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let relay = FixtureRelay(); defer { relay.stop() }; let url = try await relay.start(fields[0])
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: url, token: fields[1], deviceName: "owner", password: "p"))
            try #require(vm.screen == .unlocked); let lease = try vm.gate.acquire()
            try #require(try await client.confirmedState() == .unlocked)
            try await eventually { vm.serverStats != nil }; try relay.arm("/v1/stats")
            // A successful reply spanning the refusals also proves the client's generation was not retired.
            let live = Task { try await lease.call { try await client.serverStats() } }; try await relay.wait()
            await #expect(throws: SsyncClientError.alreadyInitialized) {
                try await client.createVault(url: url, token: fields[1], deviceName: "other", password: "p")
            }
            for iteration in 0..<32 {
                let create = Task { try await client.createVault(url: url, token: fields[1], deviceName: "other", password: "p") }
                if !iteration.isMultiple(of: 2) { await Task.yield() }
                create.cancel()
                do { try await create.value.wipe(); Issue.record("Unexpected second create") }
                catch is CancellationError { /* cancellation won the reply */ }
                catch SsyncClientError.alreadyInitialized { /* admission refused first */ }
            }
            try relay.release(); _ = try await live.value
            #expect(try await client.confirmedState() == .unlocked); #expect(vm.gate.lease === lease)
            _ = try await lease.call { try await client.listChildren(parentId: VaultNode.rootID, sort: .name, descending: false, offset: 0, limit: 1) }
            _ = try await lease.call { try await client.serverStats() }
            vm.lock(); await vm.waitForClose()
        }
    }

    @Test func joinAfterResetBypassesFourRetiredUploads() async throws {
        try await withLifecycleFixture(empty: true) { fields in
            let tmp = try TempDirectory(), settings = TestSettings(), client = try await RealVaultClient.open(paths: tmp.paths())
            let relay = FixtureRelay(); defer { relay.stop() }; let url = try await relay.start(fields[0])
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: url, token: fields[1], deviceName: "d", password: "p"))
            try await eventually { vm.serverStats != nil }; let lease = try vm.gate.acquire(); try relay.arm("/", count: 4)
            let uploads = (0..<4).map { i in Task {
                return try await lease.call {
                    try await client.uploadStream(request: UploadRequest(parentID: VaultNode.rootID, name: "old-\(i)", size: 1),
                        source: DataByteSource(data: Data([1])), progress: nil, cancel: VaultCancellationToken())
                }
            } }
            try await relay.wait(4); vm.lock(); await vm.waitForClose(); await vm.resetVault(); try #require(!vm.eraseIncomplete)
            try #require(await vm.joinVault(url: fields[0], token: fields[1], deviceName: "joined", password: "p"))
            // Successor join must finish while the relay still withholds all four old replies.
            // Lock may already have interrupted the retired client sockets; task completion is not
            // evidence of lane starvation, but releasing the held peer replies before join would be.
            relay.assertHeld(4)
            try relay.release()
            for task in uploads { await #expect(throws: SsyncClientError.locked) { try await task.value } }
        }
    }

    @Test func lockConfirmsConcurrentShareCleanupReceipts() async throws {
        try await withLifecycleFixture(empty: true) { fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings()
            let client = try await RealVaultClient.open(paths: paths)
            let vm = VaultViewModel(client: client, preferences: settings.prefs)
            try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            let node = try await client.uploadStream(request: UploadRequest(parentID: VaultNode.rootID, name: "share", size: 1),
                source: DataByteSource(data: Data([42])), progress: nil, cancel: VaultCancellationToken()).node
            let exporter = TransientShareExporter(paths: paths, vault: vm)
            for iteration in 0..<5 {
                if iteration > 0 { try #require(await vm.unlockWithPassword("p")) }
                let staged = try await exporter.stage(node: node)
                vm.lock(); await vm.setup()
                #expect(await client.state() == .locked)
                #expect(await exporter.awaitCleanupReceipt())
                #expect(await vm.awaitPendingCleanup())
                #expect(!FileManager.default.fileExists(atPath: staged.path))
            }
        }
    }

    @MainActor @Test func standaloneLockVerifiesExportStaging() async throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings()
        let unresolved = paths.exportStagingDir.appendingPathComponent(UUID().uuidString); try Data([42]).write(to: unresolved)
        let vm = VaultViewModel(client: try await RealVaultClient.open(paths: paths), preferences: settings.prefs)
        vm.lock(); await vm.waitForClose(); #expect(await !vm.awaitPendingCleanup()); #expect(vm.cleanupStatus == .failed)
        try FileManager.default.removeItem(at: unresolved)
        vm.registerCleanupParticipant(id: "ephemeral") { false }
        #expect(await !vm.retryPendingCleanup()); vm.unregisterCleanupParticipant(id: "ephemeral")
        #expect(await vm.retryPendingCleanup()); #expect(vm.cleanupStatus == .confirmed)
    }

    @Test func firstRefusedButObservableEraseIsNonDestructiveAndRetryable() async throws {
        try await withLifecycleFixture(empty: true) { fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings()
            let client = try await RealVaultClient.open(paths: paths)
            try await client.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p").wipe()
            let header = paths.dataDir.appendingPathComponent("header"), before = try Data(contentsOf: header)
            let index = paths.dataDir.appendingPathComponent("store.db")
            let id = try #require(FileManager.default.attributesOfItem(atPath: index.path)[.systemFileNumber] as? NSNumber)
            let prefs = AppPreferences(defaults: try #require(RefusedSync(suiteName: settings.suite)), suiteName: settings.suite)
            let vm = VaultViewModel(client: client, preferences: prefs)
            try #require(!prefs.pendingErase); await vm.resetVault()
            #expect(try Data(contentsOf: header) == before)
            #expect(try FileManager.default.attributesOfItem(atPath: index.path)[.systemFileNumber] as? NSNumber == id)
            #expect(try await client.confirmedState() == .locked)
            #expect(prefs.pendingErase); #expect(vm.eraseIncomplete); #expect(vm.screen == .unlock)
        }
    }

    @Test(arguments: [false, true]) func repeatMarkFailureKeepsAcceptedQuarantine(headerRemoved: Bool) async throws {
        try await withLifecycleFixture(empty: true) { fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings(), client = try await RealVaultClient.open(paths: paths)
            _ = try await client.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p")
            try #require(settings.prefs.persistPendingErase(true)); try await client.lock()
            if headerRemoved { try await client.reset() }
            #expect(FileManager.default.fileExists(atPath: paths.dataDir.appendingPathComponent("header").path) != headerRemoved)
            let prefs = AppPreferences(defaults: try #require(RefusedSync(suiteName: settings.suite)), suiteName: settings.suite)
            let vm = VaultViewModel(client: client, preferences: prefs); await vm.setup()
            #expect(vm.eraseIncomplete); #expect(vm.closeUnconfirmed); #expect(vm.screen == .unlock); #expect(prefs.pendingErase)
            #expect(vm.errorMessages.contains("Local erase is incomplete. Retry Forget Local Vault."))
            #expect(await !vm.unlockWithPassword("p")); #expect(await !vm.joinVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            #expect(await !vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            #expect(vm.gate.lease == nil); #expect(vm.screen == .unlock)
        }
    }
}
#endif
