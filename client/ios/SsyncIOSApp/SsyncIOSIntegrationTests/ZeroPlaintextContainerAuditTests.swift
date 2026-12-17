import XCTest
import SsyncIOSCore
import UIKit

// Only fixed, path-free failures leave the audit boundary (including Foundation errors).
private enum AuditFailure: Error { case filesystem, plaintext, unexpectedEntry, invariant, controlNotDetected }

private func safeIO<T>(_ body: () throws -> T) throws -> T {
    do { return try body() }
    catch let e as AuditFailure { throw e }
    catch { throw AuditFailure.filesystem }
}

struct PlaintextScanner {
    let markers: Set<Data>

    init(strings: [String], binary: [Data]) {
        var values = Set<Data>()
        for bytes in strings.map({ Data($0.utf8) }) + binary {
            values.insert(bytes)
            let hex = bytes.map { String(format: "%02x", $0) }.joined()
            var spellings = [bytes.base64EncodedString(), hex, hex.uppercased()]
            if let text = String(data: bytes, encoding: .utf8) { spellings.append(text) }
            for text in spellings {
                for encoding in [String.Encoding.utf8, .utf16LittleEndian, .utf16BigEndian] {
                    if let encoded = text.data(using: encoding), !encoded.isEmpty { values.insert(encoded) }
                }
            }
        }
        markers = values
    }

    func check(_ bytes: Data) throws {
        if markers.contains(where: { $0.count <= bytes.count && bytes.range(of: $0) != nil }) { throw AuditFailure.plaintext }
    }

    func scan(_ root: URL) throws -> Int {
        try safeIO {
            let keys: Set<URLResourceKey> = [.isDirectoryKey, .isRegularFileKey, .isSymbolicLinkKey]
            var files = 0
            for url in try FileManager.default.contentsOfDirectory(at: root, includingPropertiesForKeys: Array(keys)) {
                try check(Data(url.lastPathComponent.utf8))
                let attrs = try url.resourceValues(forKeys: keys)
                if attrs.isSymbolicLink == true {
                    try check(Data(FileManager.default.destinationOfSymbolicLink(atPath: url.path).utf8))
                } else if attrs.isDirectory == true { files += try scan(url) }
                else if attrs.isRegularFile == true { try check(Data(contentsOf: url, options: .mappedIfSafe)); files += 1 }
                else { throw AuditFailure.unexpectedEntry }
            }
            return files
        }
    }

    func positiveControl(_ persistedAddress: String) throws {
        try safeIO {
            let fm = FileManager.default
            let root = fm.temporaryDirectory.appendingPathComponent(UUID().uuidString)
            let file = root.appendingPathComponent("private-control-" + UUID().uuidString)
            try fm.createDirectory(at: root, withIntermediateDirectories: false)
            do {
                try Data(persistedAddress.utf8).write(to: file)
                do { _ = try scan(root); throw AuditFailure.controlNotDetected }
                catch AuditFailure.plaintext { /* typed failure has no URL, bytes or underlying NSError */ }
                try fm.removeItem(at: root)
                // Enumerating this now-missing sensitive path must not expose its NSError URL.
                do { _ = try scan(file); throw AuditFailure.controlNotDetected }
                catch AuditFailure.filesystem { }
            } catch { try fm.removeItem(at: root); throw error }
        }
    }
}

private enum Artifact: String, CaseIterable { case parent, dataDir, cacheDir, store, wal, shm, blob, staged }
private struct Report {
    var visited: [Artifact: Int] = [:], complete: [Artifact: Int] = [:], unavailable = 0
    var absent: Set<Artifact> = []
    var excluded = 0, scanned = 0, stagingClean = false

    mutating func observe(_ kind: Artifact, _ url: URL) throws {
        visited[kind, default: 0] += 1
        let attrs = try safeIO { try FileManager.default.attributesOfItem(atPath: url.path) }
        if attrs[.protectionKey] == nil { unavailable += 1 }
        else if attrs[.protectionKey] as? FileProtectionType == .complete { complete[kind, default: 0] += 1 }
        else { throw AuditFailure.invariant } // A reported wrong class never qualifies for a simulator skip.
    }
}

final class ZeroPlaintextContainerAuditTests: XCTestCase {
    // Both independently selectable checks consume observations of the SAME live files.
    @MainActor private static let audit = Task { @MainActor in try await exerciseVault() }

    func testZeroPlaintextContainerAudit() async throws {
        let report = try await Self.audit.value
        XCTAssertGreaterThan(report.scanned, 0)
        XCTAssertEqual(report.excluded, 3)
        XCTAssertTrue(report.stagingClean)
        for kind in Artifact.allCases where !report.absent.contains(kind) {
            XCTAssertGreaterThan(report.visited[kind, default: 0], 0, kind.rawValue)
        }
    }

    func testProtectionClassesOfLiveArtifacts() async throws {
        let report = try await Self.audit.value
        let counts = Artifact.allCases.map { kind in
            "\(kind.rawValue): " + (report.absent.contains(kind) ? "absent" : "\(report.complete[kind, default: 0]) complete / \(report.visited[kind, default: 0]) visited")
        }.joined(separator: ", ")
        let attachment = XCTAttachment(string: counts); attachment.lifetime = .keepAlways; add(attachment)
        #if targetEnvironment(simulator)
        throw XCTSkip("Hardware data protection requires a physical iOS device (\(report.unavailable) class attributes unavailable on Simulator)")
        #else
        for kind in Artifact.allCases where !report.absent.contains(kind) {
            XCTAssertGreaterThan(report.complete[kind, default: 0], 0, kind.rawValue)
            XCTAssertEqual(report.complete[kind], report.visited[kind], kind.rawValue)
        }
        #endif
    }

    @MainActor private static func exerciseVault() async throws -> Report {
        let endpoint = try FixtureEndpoint.audit()
        let paths = try safeIO { try TestSupport.uniquePaths("audit") }
        let client = try await RealVaultClient.open(paths: paths)
        let secret = try await client.createVault(url: endpoint.url, token: endpoint.token, deviceName: "audit-iphone", password: endpoint.password)
        defer { secret.wipe() }
        guard let recovery = secret.displayString(), !recovery.isEmpty else { throw AuditFailure.invariant }
        try await client.lock(); try await client.unlockWithPassword(password: endpoint.password)
        let root = VaultNode.rootID
        let album = try await client.createFolder(parentId: root, name: "ภาพถ่าย")
        let year = try await client.createFolder(parentId: album.id, name: "ปี-2025-audit")
        let jpeg = try TestSupport.jpegData()
        // Native thumbnail admission re-encodes pixels and strips metadata. Make the pixels
        // themselves unique, then scan for the actual normalized JPEG returned by the vault.
        let mosaic = UIGraphicsImageRenderer(size: CGSize(width: 32, height: 16)).image { ctx in
            for (index, byte) in UUID().uuidString.utf8.prefix(32).enumerated() {
                UIColor(hue: CGFloat(byte) / 80, saturation: 1, brightness: 1, alpha: 1).setFill()
                ctx.fill(CGRect(x: index % 8 * 4, y: index / 8 * 4, width: 4, height: 4))
            }
        }
        guard let thumb = mosaic.jpegData(compressionQuality: 0.9) else { throw AuditFailure.invariant }
        let image = try await TestSupport.upload(client, parent: year.id, name: "ทะเล.jpg", mime: "image/jpeg", data: jpeg, thumb: thumb).node
        let pdf = UIGraphicsPDFRenderer(bounds: CGRect(x: 0, y: 0, width: 64, height: 64)).pdfData { context in
            context.beginPage(); context.cgContext.fill(CGRect(x: 8, y: 8, width: 48, height: 48))
        }
        let document = try await TestSupport.upload(client, parent: root, name: "audit-preview.pdf", mime: "application/pdf", data: pdf).node
        let cacheBody = Data("outside the pinned folder".utf8)
        let cacheFile = try await TestSupport.upload(client, parent: root, name: "cache-only.txt", mime: "text/plain", data: cacheBody).node
        let secretBody = Data("SSYNC_CANARY_PLAINTEXT_BODY_88421".utf8)
        let canary = try await TestSupport.upload(client, parent: root, name: "ssync-canary-secret-filename-991.txt", mime: "text/plain", data: secretBody).node
        _ = try await client.syncNow(); try await client.lock()
        let vault = VaultViewModel(client: client)
        await vault.setup()
        guard await vault.unlockWithRecoveryKey(recovery) else { throw AuditFailure.invariant }
        let loader = InMemoryMediaLoader(vault: vault)
        let lease = try vault.gate.acquire()
        guard try await loader.loadImage(node: image, lease: lease) == jpeg, try await loader.loadPDF(node: document, lease: lease) == pdf,
              try await loader.loadText(node: canary, lease: lease) == secretBody, try await loader.loadText(node: cacheFile, lease: lease) == cacheBody,
              let fetchedThumb = try await client.thumbnail(id: image.id), fetchedThumb != jpeg,
              let decoded = UIImage(data: fetchedThumb), decoded.size.width == 2 * decoded.size.height else { throw AuditFailure.invariant }

        var report = Report()
        let parent = paths.dataDir.deletingLastPathComponent()
        for (kind, url) in [(Artifact.parent, parent), (.dataDir, paths.dataDir), (.cacheDir, paths.cacheDir)] {
            try report.observe(kind, url)
            if try safeIO({ try url.resourceValues(forKeys: [.isExcludedFromBackupKey]).isExcludedFromBackup }) == true { report.excluded += 1 }
        }
        try report.observe(.store, paths.dataDir.appendingPathComponent("store.db"))
        let fm = FileManager.default
        let names = try safeIO { try fm.contentsOfDirectory(atPath: paths.dataDir.path) }
        for (kind, name) in [(Artifact.wal, "store.db-wal"), (.shm, "store.db-shm")] {
            if names.contains(name) { try report.observe(kind, paths.dataDir.appendingPathComponent(name)) }
            else { report.absent.insert(kind) }
        }
        func visitBlobs(_ dir: URL) throws {
            for url in try safeIO({ try fm.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil) }) {
                let attrs = try safeIO { try url.resourceValues(forKeys: [.isDirectoryKey, .isRegularFileKey, .isSymbolicLinkKey]) }
                if attrs.isSymbolicLink == true { throw AuditFailure.unexpectedEntry }
                if attrs.isRegularFile == true { try report.observe(.blob, url) }
                else if attrs.isDirectory == true { try visitBlobs(url) }
                else { throw AuditFailure.unexpectedEntry }
            }
        }
        try visitBlobs(paths.cacheDir.appendingPathComponent("blobs"))
        let exporter = TransientShareExporter(paths: paths, vault: vault)
        let staged = try await exporter.stage(node: canary)
        try report.observe(.staged, staged)
        guard try safeIO({ try Data(contentsOf: staged) }) == secretBody else { throw AuditFailure.invariant }
        try await exporter.deleteOnCompletion(staged).get()
        guard !fm.fileExists(atPath: staged.path) else { throw AuditFailure.invariant }
        let outstanding = try await exporter.stage(node: canary)
        try report.observe(.staged, outstanding)
        vault.lock(); await vault.setup()
        guard await client.state() == .locked, await exporter.awaitCleanupReceipt() else { throw AuditFailure.invariant }
        report.stagingClean = try safeIO { try fm.contentsOfDirectory(atPath: paths.shareStagingDir.path).isEmpty }

        // ssync-net appends /v1 to a bare fixture base when persisting its address.
        let base = endpoint.url.hasSuffix("/") ? String(endpoint.url.dropLast()) : endpoint.url
        let normalized = base.hasSuffix("/v1") ? base : base + "/v1"
        let scanner = PlaintextScanner(strings: [album.name, year.name, image.name, [album.name, year.name, image.name].joined(separator: "/"),
            document.name, cacheFile.name, canary.name, endpoint.password, endpoint.token, recovery, endpoint.url, normalized],
            binary: [secretBody, cacheBody, jpeg, pdf, thumb, fetchedThumb])
        try scanner.positiveControl(normalized)
        let home = URL(fileURLWithPath: NSHomeDirectory(), isDirectory: true).resolvingSymlinksInPath()
        guard [paths.dataDir, paths.cacheDir, paths.shareStagingDir].allSatisfy({ $0.resolvingSymlinksInPath().path.hasPrefix(home.path + "/") }) else { throw AuditFailure.invariant }
        report.scanned = try scanner.scan(home)
        try await client.reset()
        guard await client.state() == .notConfigured else { throw AuditFailure.invariant }
        return report
    }
}
