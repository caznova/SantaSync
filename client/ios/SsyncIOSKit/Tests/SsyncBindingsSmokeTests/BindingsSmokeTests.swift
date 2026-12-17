#if os(macOS)
import Foundation
import SsyncBindings
import Testing

private enum FixtureError: Error { case invalidHandshake, missingExecutable }

/// Both smoke tests must launch a real peer or fail; a missing fixture is never a pass.
private final class BindingFixture {
    private let process = Process(), input = Pipe(), output = Pipe()

    init(mode: String, environment: [String: String] = ProcessInfo.processInfo.environment) throws {
        let repo = (0..<5).reduce(URL(fileURLWithPath: #filePath)) { url, _ in url.deletingLastPathComponent() }
        let cargoBin = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".cargo/bin")
        var env = environment
        env["PATH"] = cargoBin.path + ":/usr/sbin:" + (env["PATH"] ?? "")
        env.removeValue(forKey: "SDKROOT") // Host Cargo must not inherit an iPhone SDK.
        process.environment = env
        process.currentDirectoryURL = repo
        process.executableURL = cargoBin.appendingPathComponent("cargo")
        process.arguments = ["run", "--locked", "-p", "ssync-ffi", "--example", "binding_fixture", "--", mode]
        if let path = env["SSYNC_BINDING_FIXTURE"] {
            // An explicit override is authoritative: do not hide a broken build/path with fallback.
            guard FileManager.default.isExecutableFile(atPath: path) else { throw FixtureError.missingExecutable }
            process.executableURL = URL(fileURLWithPath: path)
            process.arguments = [mode]
        } else if let target = env["CARGO_TARGET_DIR"] {
            let executable = URL(fileURLWithPath: target).appendingPathComponent("debug/examples/binding_fixture")
            if FileManager.default.isExecutableFile(atPath: executable.path) {
                process.executableURL = executable
                process.arguments = [mode]
            }
        }
        process.standardInput = input
        process.standardOutput = output
        try process.run()
    }

    func stop() {
        input.fileHandleForWriting.closeFile() // EOF shuts down the loopback peer.
        process.waitUntilExit()
        #expect(process.terminationReason == .exit && process.terminationStatus == 0)
    }

    func line() throws -> String {
        var bytes = Data()
        while let b = try output.fileHandleForReading.read(upToCount: 1)?.first {
            if b == 10 {
                guard !bytes.isEmpty else { throw FixtureError.invalidHandshake }
                return String(decoding: bytes, as: UTF8.self)
            }
            bytes.append(b)
        }
        throw FixtureError.invalidHandshake
    }
}

private final class Source: ByteSource {
    let bytes: Data
    init(bytes: Data) { self.bytes = bytes }
    func len() throws -> UInt64 { UInt64(bytes.count) }
    func read(offset: UInt64, len: UInt32) throws -> Data {
        bytes.dropFirst(Int(offset)).prefix(Int(len))
    }
}

private final class Progress: TransferProgress, @unchecked Sendable {
    private let lock = NSLock()
    private var complete = false
    var completed: Bool { lock.withLock { complete } }
    func onProgress(bytesDone: UInt64, totalBytes: UInt64) {
        if bytesDone == totalBytes { lock.withLock { complete = true } }
    }
}

@Suite struct BindingsSmokeTests {
    @Test func missingExplicitFixtureFails() throws {
        var env = ProcessInfo.processInfo.environment
        env["SSYNC_BINDING_FIXTURE"] = "/nonexistent/ssync-fixture-" + UUID().uuidString
        #expect(throws: FixtureError.self) {
            let fixture = try BindingFixture(mode: "--managed", environment: env)
            fixture.stop()
        }
    }

    @Test func liveVaultRoundTrip() throws {
        let fixture = try BindingFixture(mode: "--empty")
        defer { fixture.stop() }
        let url = try fixture.line(), token = try fixture.line()
        let tmp = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: tmp) }
        let data = tmp.appendingPathComponent("data")
        let vault = try Vault.open(dataDir: data.path, cacheDir: tmp.appendingPathComponent("cache").path)
        let info = try vault.probeServer(url: url, token: token)
        #expect(!info.vaultInitialized)
        _ = try vault.createVault(url: url, token: token, deviceName: "swift", password: "initial")
        try vault.lock()
        try vault.unlockWithPassword(password: "initial")

        let folder = try vault.createFolder(parentId: String(repeating: "0", count: 32), name: "album")
        let filename = "swift-secret-filename-canary.txt", bytes = Data("swift-secret-content-canary".utf8)
        let req = UploadRequest(parentId: folder.id, name: filename, mime: "text/plain", size: UInt64(bytes.count),
                                mtimeMs: 23, takenAtMs: 0, width: 0, height: 0, durationMs: 0, thumb: nil, conflictPolicy: .skip)
        let progress = Progress(), cancel = CancelToken()
        let upload = try vault.uploadStream(req: req, source: Source(bytes: bytes), progress: progress, cancel: cancel)
        #expect(upload.status == .uploaded)
        #expect(progress.completed)
        let node = upload.node
        let snapshot = try openSnapshot(vault: vault, id: node.id)
        #expect(snapshot.sequence == 2)
        let payload = try snapshot.reader.read(offset: 0, len: UInt32(bytes.count))
        #expect(payload == bytes)
        let range = try vault.readFileRange(id: node.id, offset: 2, len: 4)
        #expect(range == bytes.subdata(in: 2..<6))
        try vault.changePassword(auth: .currentPassword(old: "initial"), newPassword: "changed")
        let stats = try vault.serverStats()
        #expect(stats.logHead == snapshot.sequence)
        #expect(stats.blobCount > 0)
        try vault.lock()
        let database = try Data(contentsOf: data.appendingPathComponent("store.db"))
        #expect(!database.isEmpty)
        #expect(database.range(of: Data(filename.utf8)) == nil)
        #expect(database.range(of: bytes) == nil)
        try vault.unlockWithPassword(password: "changed")
        try vault.reset()
        #expect(vault.state() == .notConfigured)
    }

    @Test func anchoredManagedOpenAndPhase2Surface() throws {
        let fixture = try BindingFixture(mode: "--managed")
        defer { fixture.stop() }
        let url = try fixture.line(), token = try fixture.line()
        let tmp = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: tmp) }
        let data = tmp.appendingPathComponent("data"), journal = data.appendingPathComponent("managed")
        let vault = try Vault.open(dataDir: data.path, cacheDir: tmp.appendingPathComponent("cache").path)
        _ = try vault.createVault(url: url, token: token, deviceName: "swift", password: "pw")
        #expect(!vault.checkpointTrust()); vault.setCheckpointTrust(allow: true); #expect(vault.checkpointTrust())
        try FileManager.default.createDirectory(at: journal, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        func identity(_ url: URL) throws -> (UInt64, UInt64) {
            let attrs = try FileManager.default.attributesOfItem(atPath: url.path)
            return (UInt64(try #require(attrs[.systemNumber] as? NSNumber).uint64Value), try #require(attrs[.systemFileNumber] as? NSNumber).uint64Value)
        }
        let (dd, di) = try identity(data), (jd, ji) = try identity(journal)
        // A wrong anchor identity is refused before any credential is read.
        #expect(throws: SsyncError.self) {
            _ = try openManaged(vault: vault, dataDir: data.path, dataDev: dd, dataIno: di &+ 1, journalDir: journal.path, journalDev: jd, journalIno: ji)
        }
        let managed = try openManaged(vault: vault, dataDir: data.path, dataDev: dd, dataIno: di, journalDir: journal.path, journalDev: jd, journalIno: ji)
        #expect(try managed.listSweepPending().isEmpty)
        guard case .done(let manifest) = try managed.preview() else { Issue.record("expected preview"); return }
        guard case .done(let receipt) = try managed.sweepConfirm(manifest: manifest.manifest, cancel: CancelToken()) else { Issue.record("receipt"); return }
        #expect(receipt.manifest == manifest.manifest)
        let pending = try Data(contentsOf: journal.appendingPathComponent("pending.db"))
        #expect(pending.range(of: Data(token.utf8)) == nil)
        try vault.lock(); #expect(!vault.checkpointTrust())
    }
}
#endif
