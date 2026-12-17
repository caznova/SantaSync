import Darwin
import Foundation
import Testing
@testable import SsyncIOSCore
import SsyncIOSFake

/// Lay out the exact disk prefix of a stopped process. Never carry live owners into recovery.
enum StageCrashLayout: String, CaseIterable, Sendable {
    case allocatedAbsent, unboundEmpty, unboundNonempty, allocatedEmpty, allocatedZero, allocatedWithBytes
    case activeIntact, activeMoved, activeSanitized, publishingPresent, publishingEmpty, releasedPresent, releasedAbsent, releasedForeign
    case disposingPresent, disposingEmpty, disposingNonzero, disposingForeign, disposingAbsent, disposingHardLinked

    func prepare(in tmp: TempDirectory) throws -> String {
        let paths = try tmp.paths(), owner = paths.exportStaging, fm = FileManager.default
        switch self {
        case .allocatedAbsent, .unboundEmpty, .unboundNonempty, .allocatedEmpty, .allocatedZero, .allocatedWithBytes:
            struct Allocation: Encodable { let phase = "allocated"; var directory: FileIdentity? }
            let uuid = UUID().uuidString
            var allocation = Allocation()
            if self != .allocatedAbsent {
                let child = try owner.dir.mkdir(uuid, exclusive: true)
                if self != .unboundEmpty && self != .unboundNonempty { allocation.directory = child.identity }
                if [.allocatedZero, .allocatedWithBytes, .unboundNonempty].contains(self) {
                    try (self == .allocatedZero ? Data() : Data([42])).write(to: child.url.appendingPathComponent("payload"))
                }
            }
            try JSONEncoder().encode([uuid: allocation]).write(to: paths.metadataAnchor.url.appendingPathComponent("export"), options: .atomic)
            return uuid
        default:
            let leaf = try owner.begin("payload", ticket: owner.ticket()), key = leaf.parent.name
            try leaf.handle.write(contentsOf: Data([42]))
            let path = leaf.parent.url.appendingPathComponent(leaf.name)
            if self == .activeIntact { return key }
            if self == .activeSanitized { try #require(ftruncate(leaf.handle.fileDescriptor, 0) == 0); return key }
            if [.disposingPresent, .disposingEmpty, .disposingNonzero, .disposingForeign, .disposingAbsent, .disposingHardLinked].contains(self) {
                struct Disposing: Encodable { let phase = "disposing"; let directory: FileIdentity, leaf: FileIdentity }
                let record = Disposing(directory: leaf.parent.identity, leaf: leaf.identity)
                if self != .disposingNonzero { try #require(ftruncate(leaf.handle.fileDescriptor, 0) == 0) }
                try JSONEncoder().encode([key: record]).write(to: paths.metadataAnchor.url.appendingPathComponent("export"), options: .atomic)
                switch self {
                case .disposingEmpty: try fm.removeItem(at: path)
                case .disposingForeign: try fm.moveItem(at: path, to: tmp.url.appendingPathComponent("pinned")); try Data([42]).write(to: path)
                case .disposingAbsent: try fm.removeItem(at: leaf.parent.url)
                case .disposingHardLinked: try fm.linkItem(at: path, to: tmp.url.appendingPathComponent("linked"))
                default: break
                }
                return key
            }
            if self != .activeMoved { try owner.willPublishByRename(leaf) }
            if self == .publishingPresent { return key }
            try fm.moveItem(at: path, to: tmp.url.appendingPathComponent("published"))
            if self == .activeMoved || self == .publishingEmpty { return key }
            try owner.didPublishByRename(leaf)
            if self == .releasedAbsent { try fm.removeItem(at: leaf.parent.url) }
            if self == .releasedForeign {
                try fm.moveItem(at: leaf.parent.url, to: tmp.url.appendingPathComponent("retired"))
                try fm.createDirectory(at: leaf.parent.url, withIntermediateDirectories: false); try Data([42]).write(to: path)
            }
            return key
        }
    }
}

/// Read the journal directly: opening an owner would already attempt recovery.
struct DisposalJournalEntry: Codable {
    let phase: String
    let disposalName: String
    let disposalDirectory: FileIdentity?
    let exposedName: String?
    let zeroOnly: Bool?

    static func load(_ manifest: URL) throws -> [String: Self] {
        try JSONDecoder().decode([String: Self].self, from: Data(contentsOf: manifest))
    }
}

// The alias tests require the lowercase lookup to resolve the uppercase directory entry.
let caseInsensitiveTestVolume = (try? FileManager.default.temporaryDirectory.resourceValues(
    forKeys: [.volumeSupportsCaseSensitiveNamesKey]).volumeSupportsCaseSensitiveNames) == false

@Suite struct SecurityAndModelsTests {
    @Test func launchForgetRequiresPersistenceReceipt() async throws {
        final class FailingDefaults: UserDefaults {
            override func synchronize() -> Bool { false }
        }
        let suite = UUID().uuidString
        let defaults = try #require(FailingDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let failing = AppPreferences(defaults: defaults, suiteName: suite)
        var state = LaunchRecoveryState(pendingErase: false, verifiedObstruction: true, pendingKeyDeletion: true)
        let failed = await state.confirmForget { await failing.requestLaunchErase() }
        #expect(!failed && state.eraseRecordFailed && state.verifiedObstruction && !state.pendingErase)
        let working = AppPreferences(suiteName: suite)
        let recorded = await state.confirmForget { await working.requestLaunchErase() }
        #expect(recorded && !state.eraseRecordFailed && working.pendingErase)
    }

    @Test func authHasNoPrintableSecrets() {
        for auth in [PasswordChangeAuth.currentPassword("old-password-canary"), .recoveryKey("recovery-key-canary")] {
            #expect(String(describing: auth) == "PasswordChangeAuth([REDACTED])")
            #expect(String(reflecting: auth) == auth.description)
        }
    }
    @Test func addresses() throws {
        #expect(try ServerAddress.normalize(" \nHTTPS://EXAMPLE.Test:442/path \t") == "https://EXAMPLE.Test:442/path")
        #expect(try ServerAddress.normalize("HTTPS://EXAMPLE.TEST/") == "https://EXAMPLE.TEST/")
        #expect(ServerAddress.warnIfPlainHTTP(" HTTP://localhost:8000/"))
        #expect(!ServerAddress.warnIfPlainHTTP("https://localhost"))
        for bad in ["", "example.test", "ftp://example.test", "https://", "http://bad host"] {
            #expect(throws: SsyncClientError.self) { try ServerAddress.normalize(bad) }
        }
    }
    @Test func names() throws {
        let normalized = try NameValidator.validate("cafe\u{301}.txt")
        #expect(Array(normalized.utf8) == Array("caf\u{e9}.txt".utf8))
        #expect(try NameValidator.validate("งบประมาณ.xlsx") == "งบประมาณ.xlsx")
        for bad in ["", ".", "..", "a/b", "a\0b", String(repeating: "ก", count: 86)] {
            #expect(throws: SsyncClientError.self) { try NameValidator.validate(bad) }
        }
        #expect(throws: SsyncClientError.self) { try NameValidator.checkCollision("cafe\u{301}.txt", siblings: [normalized]) }
        try NameValidator.checkCollision(normalized, siblings: [normalized], ignoring: normalized)
        for (name, base) in [("archive.tar.gz", "archive.tar"), (".gitignore", ".gitignore"), ("ทดสอบ.jpg", "ทดสอบ"), ("folder", "folder")] {
            #expect(String(name[NameValidator.baseNameRange(in: name)]) == base)
        }
    }
    @Test func darwinCollisionNamesRespectByteAndGraphemeBoundaries() throws {
        #expect(try NameValidator.exportLeaf(#"a\b.txt"#) == #"a\b.txt"#)
        for cluster in ["ก้", "👨‍👩‍👧‍👦"] {
            let count = 251 / cluster.utf8.count, padding = String(repeating: "x", count: 251 % cluster.utf8.count)
            let base = padding + String(repeating: cluster, count: count), original = base + ".txt"
            #expect(original.utf8.count == 255)
            #expect(try NameValidator.exportLeaf(original) == original)
            #expect(throws: SsyncClientError.invalidName) { try NameValidator.exportLeaf(original + "x") }
            let candidate = NameValidator.collisionCandidate(original, index: 2)
            #expect(candidate == String(base.dropLast()) + " (2).txt")
            #expect(candidate.utf8.count <= 255)
        }
        #expect(NameValidator.collisionCandidate(".config", index: 3) == ".config (3)")
        #expect(NameValidator.collisionCandidate("a.long-extension", index: 2, maxUTF8Bytes: 8) == "a (2)")
    }

    @Test func anchoredWalkPinsEveryByteDelimitedComponent() throws {
        let tmp = try TempDirectory(), root = try AnchoredDirectory.open(tmp.url)
        let components = ["parent", "\u{0301}acute", "\u{FE0F}vs", "\u{FEFF}bom", "child"]
        let target = components.reduce(tmp.url) { $0.appendingPathComponent($1, isDirectory: true) }
        let plan = try AnchoredDirectory.inspect(target)
        #expect(plan.existing.identity == root.identity); #expect(plan.missing == components)
        try FileManager.default.createDirectory(at: target, withIntermediateDirectories: true)
        var anchor = try AnchoredDirectory.open(target)
        for expected in components.reversed() {
            #expect(anchor.name.utf8.elementsEqual(expected.utf8)); #expect(!anchor.name.utf8.contains(0x2f))
            let parent = try #require(anchor.parent)
            #expect(try parent.entry(expected) == anchor.identity); anchor = parent
        }
        #expect(anchor.identity == root.identity)
        for bad in ["", ".", "..", "a\0b", "parent/\u{0301}acute"] {
            #expect(throws: SsyncClientError.io) { try root.child(bad) }
            #expect(throws: SsyncClientError.io) { try root.mkdir(bad, exclusive: true) }
            #expect(throws: SsyncClientError.io) { try root.entry(bad) }
            #expect(throws: SsyncClientError.io) { try root.remove(bad, identity: root.identity) }
            #expect(throws: SsyncClientError.io) { try OwnedLeaf(parent: root, name: bad) }
        }
    }

    @Test func invalidByteInPOSIXComponentIsNotMissing() throws {
        let tmp = try TempDirectory(), parent = try AnchoredDirectory.open(tmp.url)
        let raw: [CChar] = [CChar(bitPattern: 0xe9), 0]
        let made = mkdirat(parent.fd, raw, 0o700)
        // APFS rejects the raw name at creation; byte-transparent volumes retain it.
        if made == -1 { #expect(errno == EILSEQ) }
        defer { if made == 0 { _ = unlinkat(parent.fd, raw, AT_REMOVEDIR) } }
        let url = try #require(URL(string: "%E9", relativeTo: parent.url)?.absoluteURL)
        #expect(throws: SsyncClientError.io) { try AnchoredDirectory.inspect(url) }
        #expect(throws: SsyncClientError.io) { try AnchoredDirectory.open(url) }
    }

    @Test func movedLeafIsNotAnUnlinkReceipt() throws {
        let tmp = try TempDirectory(), root = try AnchoredDirectory.open(tmp.url), fm = FileManager.default
        let leaf = try OwnedLeaf(parent: root, name: "owned"), original = tmp.url.appendingPathComponent(leaf.name)
        let moved = tmp.url.appendingPathComponent("relocated"), sentinel = Data([7])
        try fm.moveItem(at: original, to: moved); try sentinel.write(to: original)
        #expect(throws: SsyncClientError.io) { try leaf.remove() }
        #expect(try Data(contentsOf: original) == sentinel)
        try fm.removeItem(at: moved); try leaf.removeConfirmingUnlink()
        #expect(try Data(contentsOf: original) == sentinel)
    }

    @Test func viewerBudget() throws {
        for (mime, ext) in [("image/jpeg", "jpg"), ("image/png", "png"), ("image/webp", "webp"), ("image/heif", "heif")] {
            try ViewerBudget.check(encodedLen: 8 << 20, width: 1000, height: 1000, mime: mime, fileExtension: ext)
        }
        for (mime, ext) in [("image/gif", "jpg"), ("image/avif", "heic"), ("image/tiff", "jpg")] {
            #expect(throws: SsyncClientError.self) { try ViewerBudget.check(encodedLen: 32, width: 1, height: 1, mime: mime, fileExtension: ext) }
        }
        #expect(throws: SsyncClientError.self) { try ViewerBudget.check(encodedLen: (8 << 20) + 1, width: 1, height: 1, mime: "image/png", fileExtension: "") }
        for side in [4096, Int.max] {
            #expect(throws: SsyncClientError.self) { try ViewerBudget.check(encodedLen: 1, width: side, height: side, mime: "image/png", fileExtension: "") }
        }
        #expect(ViewerBudget.estimatedDecodedBytes(encodedLen: 10, width: 33, height: 1) == (4 << 20) + 30 + 64 * 32 * 32)
    }
    @MainActor @Test func defaultsContainOnlyNonVaultOptions() async throws {
        let settings = TestSettings(), p = settings.prefs
        let url = "https://private-host-canary.test", secret = "private-token-canary", password = "password-canary", name = "private-file-canary"
        let vault = VaultViewModel(client: FakeVaultClient(), preferences: p)
        #expect(await vault.createVault(url: url, token: secret, deviceName: name, password: password))
        let recovery = try #require(vault.pendingRecoveryKey)
        p.autoLockSeconds = 60; p.lockOnBackground = true; p.biometricEnabled = true; p.spaceReserveBytes = 1024
        p.maxUploadBps = 5; p.maxDownloadBps = 6; p.wifiOnlyPins = true; p.viewMode = name; p.sortKey = password; p.sortDescending = true; p.lockedMark = false
        let domain = try #require(settings.defaults.persistentDomain(forName: settings.suite))
        #expect(Set(domain.keys).isSubset(of: AppPreferences.allowedKeys))
        #expect(p.viewMode == "list"); #expect(p.sortKeyValue == .name)
        #expect(AppPreferences(suiteName: settings.suite).maxDownloadBps == 0)
        let bytes = try PropertyListSerialization.data(fromPropertyList: domain, format: .xml, options: 0)
        for marker in [url, secret, password, name, recovery] { #expect(bytes.range(of: Data(marker.utf8)) == nil) }
    }
    @Test func overlappingAndAliasedLayoutFailsBeforeMutation() throws {
        let tmp = try TempDirectory(), fm = FileManager.default
        let vault = tmp.url.appendingPathComponent("vault"), cache = tmp.url.appendingPathComponent("not-created")
        try fm.createDirectory(at: vault, withIntermediateDirectories: false)
        let marker = vault.appendingPathComponent("unrelated"), original = Data([7, 8, 9]); try original.write(to: marker)
        let alias = tmp.url.appendingPathComponent("alias"); try fm.createSymbolicLink(at: alias, withDestinationURL: vault)
        let excluded = try vault.resourceValues(forKeys: [.isExcludedFromBackupKey]).isExcludedFromBackup
        for staging in [vault, tmp.url, vault.appendingPathComponent("new"), alias, alias.appendingPathComponent("child"), cache.appendingPathComponent("nested")] {
            #expect(throws: SsyncClientError.destinationInsideVault) {
                try VaultStoragePaths(dataDir: vault, cacheDir: cache, shareStagingDir: staging)
            }
            #expect(try Data(contentsOf: marker) == original)
            #expect(try fm.contentsOfDirectory(atPath: vault.path) == ["unrelated"])
            #expect(!fm.fileExists(atPath: cache.path))
            #expect(try vault.resourceValues(forKeys: [.isExcludedFromBackupKey]).isExcludedFromBackup == excluded)
        }
    }

    @MainActor @Test func independentShareOwnersShareRevocationNotLaunchRecovery() async throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), client = try await unlockedFake()
        let node = try await client.getNode(id: "sample-notes"), first = TransientShareExporter(paths: paths, client: client)
        let url = try await first.stage(node: node)
        let otherPaths = try tmp.paths(); #expect(otherPaths.staging === paths.staging)
        let second = TransientShareExporter(paths: otherPaths, client: client), otherURL = try await second.stage(node: node)
        #expect(try Data(contentsOf: url) == Data("hello world\n".utf8)); #expect(url != otherURL)
        try await second.deleteOnCompletion(url).get(); #expect(FileManager.default.fileExists(atPath: otherURL.path))
        let oldTicket = try paths.staging.ticket()
        try await first.sweepAll().get(); #expect(!FileManager.default.fileExists(atPath: otherURL.path))
        #expect(throws: CancellationError.self) { try otherPaths.staging.begin("late", ticket: oldTicket) }
    }

    @Test func verifyStagingRejectsUnknownMetadataButSanitizesCandidate() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), metadata = paths.metadataAnchor
        let stray = metadata.url.appendingPathComponent(UUID().uuidString)
        let candidate = metadata.url.appendingPathComponent("share.tmp")
        let bytes = Data("CanarySecretShareName".utf8)
        try bytes.write(to: stray); try bytes.write(to: candidate)
        let reader = try FileHandle(forReadingFrom: candidate); defer { try? reader.close() }
        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        #expect(try Data(contentsOf: stray) == bytes)
        #expect(try metadata.entry("share.tmp") == nil)
        var s = stat(); #expect(fstat(reader.fileDescriptor, &s) == 0); #expect(s.st_size == 0 && s.st_nlink == 0)
    }

    @Test func caseVariantCandidateIsPreservedWhileExactExportCandidateIsSanitized() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), metadata = paths.metadataAnchor.url
        let foreign = metadata.appendingPathComponent("SHARE.TMP"), bytes = Data("foreign-sentinel".utf8)
        let candidate = metadata.appendingPathComponent("export.tmp")
        try bytes.write(to: foreign); try Data("CanaryExport".utf8).write(to: candidate)
        let reader = try FileHandle(forReadingFrom: candidate); defer { try? reader.close() }

        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        #expect(try Data(contentsOf: foreign) == bytes)
        var s = stat(); #expect(fstat(reader.fileDescriptor, &s) == 0); #expect(s.st_size == 0 && s.st_nlink == 0)
        #expect(paths.hasUnsupportedMetadata)
    }

    @Test(.enabled(if: caseInsensitiveTestVolume), arguments: ["{}", "not-json"])
    func caseVariantManifestBlocksOnlyItsOwner(_ contents: String) throws {
        let tmp = try TempDirectory(), metadata = try tmp.paths().metadataAnchor
        let foreign = metadata.url.appendingPathComponent("SHARE"), bytes = Data(contents.utf8)
        let candidate = metadata.url.appendingPathComponent("export.tmp")
        try bytes.write(to: foreign); try Data("CanaryExport".utf8).write(to: candidate)
        try #require(try metadata.entry("share") == metadata.entry("SHARE"))
        let reader = try FileHandle(forReadingFrom: candidate); defer { try? reader.close() }

        let paths = try tmp.paths()
        #expect(paths.hasUnsupportedMetadata)
        #expect(throws: SsyncClientError.io) { try paths.staging.begin("test", ticket: paths.staging.ticket()) }
        #expect(try Data(contentsOf: foreign) == bytes)
        var s = stat(); try #require(fstat(reader.fileDescriptor, &s) == 0)
        #expect(s.st_size == 0 && s.st_nlink == 0)
        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        #expect(try metadata.entries() == ["SHARE"]); #expect(try Data(contentsOf: foreign) == bytes)
    }

    @Test(arguments: [false, true], ["not-json", "", #"{"not-a-uuid":{"phase":"allocated"}}"#])
    func malformedCanonicalManifestBlocksOnlyItsOwner(export: Bool, contents: String) throws {
        let tmp = try TempDirectory(), metadata = try tmp.paths().metadataAnchor
        let name = export ? "export" : "share", bytes = Data(contents.utf8)
        let manifest = metadata.url.appendingPathComponent(name)
        let candidate = metadata.url.appendingPathComponent(export ? "share.tmp" : "export.tmp")
        try bytes.write(to: manifest); try Data("CanaryCandidate".utf8).write(to: candidate)
        let reader = try FileHandle(forReadingFrom: candidate); defer { try? reader.close() }

        let paths = try tmp.paths(), obstructed = export ? paths.exportStaging : paths.staging
        let unaffected = export ? paths.staging : paths.exportStaging
        #expect(paths.hasUnsupportedMetadata)
        #expect(throws: SsyncClientError.io) { try obstructed.ticket() }
        var s = stat(); try #require(fstat(reader.fileDescriptor, &s) == 0)
        #expect(s.st_size == 0 && s.st_nlink == 0)
        _ = try unaffected.ticket()
        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        #expect(paths.hasUnsupportedMetadata)
        #expect(try metadata.entries() == [name]); #expect(try Data(contentsOf: manifest) == bytes)
    }

    private func exportCanary(_ metadata: AnchoredDirectory) throws -> FileHandle {
        let candidate = metadata.url.appendingPathComponent("export.tmp")
        try Data("CanaryExport".utf8).write(to: candidate)
        return try FileHandle(forReadingFrom: candidate)
    }

    private func expectSanitized(_ handle: FileHandle) throws {
        var s = stat(); try #require(fstat(handle.fileDescriptor, &s) == 0)
        #expect(s.st_size == 0 && s.st_nlink == 0)
    }

    @Test(arguments: ["inPlace", "replacement", "identicalReplacement"])
    func warmCanonicalManifestMutationBlocksEraseReceipt(mutation: String) throws {
        let replaceInode = mutation != "inPlace"
        let tmp = try TempDirectory(), paths = try tmp.paths(), metadata = paths.metadataAnchor
        let owner = paths.staging, ticket = try owner.ticket(), leaf = try owner.begin("test", ticket: ticket)
        try owner.delete(owner.finish(leaf, ticket: ticket)); try paths.verifyStagingEmpty()
        let share = metadata.url.appendingPathComponent("share"), original = try #require(try metadata.entry("share"))
        #expect(try Data(contentsOf: share) == Data("{}".utf8))
        if replaceInode {
            let payload = mutation == "identicalReplacement" ? "{}" : #"{"\#(UUID().uuidString)":{"phase":"allocated"}}"#
            try Data(payload.utf8).write(to: share, options: .atomic)
        } else {
            let handle = try FileHandle(forWritingTo: share)
            try handle.write(contentsOf: Data("not-json".utf8)); try handle.close()
        }
        let identity = try #require(try metadata.entry("share")), bytes = try Data(contentsOf: share)
        #expect((identity != original) == replaceInode)
        let reader = try exportCanary(metadata)
        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        #expect(paths.hasUnsupportedMetadata)
        #expect(throws: SsyncClientError.io) { try owner.ticket() }
        try expectSanitized(reader)
        #expect(try metadata.entry("share") == identity); #expect(try Data(contentsOf: share) == bytes)
    }

    @Test func warmUnexpectedManifestAppearanceIsPreserved() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), metadata = paths.metadataAnchor
        let share = metadata.url.appendingPathComponent("share"), bytes = Data("{}".utf8)
        try bytes.write(to: share); let original = try #require(try metadata.entry("share"))
        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        #expect(paths.hasUnsupportedMetadata)
        #expect(try metadata.entry("share") == original); #expect(try Data(contentsOf: share) == bytes)
    }

    @Test func warmMissingJournalAndRestoration() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), owner = paths.staging
        let ticket = try owner.ticket(), leaf = try owner.begin("test", ticket: ticket)
        try owner.delete(owner.finish(leaf, ticket: ticket))
        let share = paths.metadataAnchor.url.appendingPathComponent("share"), saved = tmp.url.appendingPathComponent("saved-share")
        try FileManager.default.moveItem(at: share, to: saved)
        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        #expect(paths.hasUnsupportedMetadata)
        try FileManager.default.moveItem(at: saved, to: share)
        try paths.verifyStagingEmpty(); #expect(!paths.hasUnsupportedMetadata)
    }

    private func writeDetachingFixture(_ tmp: TempDirectory) throws -> URL {
        let paths = try tmp.paths(), owner = paths.staging, name = "CanaryExposedName.txt"
        let leaf = try owner.begin(name, ticket: owner.ticket()), quarantine = try owner.dir.mkdir(UUID().uuidString, exclusive: true)
        try leaf.handle.write(contentsOf: Data([42]))
        struct Intent: Encodable {
            let phase = "detaching", zeroOnly = false
            let directory, leaf, disposalDirectory: FileIdentity
            let exposedName, disposalName: String
        }
        let intent = Intent(directory: leaf.parent.identity, leaf: leaf.identity, disposalDirectory: quarantine.identity,
                            exposedName: name, disposalName: quarantine.name)
        let bytes = try JSONEncoder().encode([leaf.parent.name: intent])
        let share = paths.metadataAnchor.url.appendingPathComponent("share")
        try bytes.write(to: share, options: .atomic); return share
    }

    @Test func multiLinkCanonicalManifestIsRefusedAndPreserved() throws {
        let tmp = try TempDirectory(), share = try writeDetachingFixture(tmp), bytes = try Data(contentsOf: share)
        let link = tmp.url.appendingPathComponent("leaked-journal-link"), root = try AnchoredDirectory.open(tmp.url)
        try FileManager.default.linkItem(at: share, to: link)
        let identity = try #require(try root.entry(link.lastPathComponent))
        do {
            let paths = try tmp.paths()
            #expect(paths.hasUnsupportedMetadata); #expect(throws: SsyncClientError.io) { try paths.staging.ticket() }
            #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }; _ = try paths.exportStaging.ticket()
            #expect(try paths.metadataAnchor.entry("share") == identity); #expect(try root.entry(link.lastPathComponent) == identity)
            #expect(try Data(contentsOf: share) == bytes); #expect(try Data(contentsOf: link) == bytes)
        }
        try FileManager.default.removeItem(at: link)
        let fresh = try tmp.paths(); try fresh.verifyStagingEmpty()
        #expect(!fresh.hasUnsupportedMetadata); #expect(try fresh.staging.dir.entries().isEmpty)
    }

    @Test func batchedRetirementOfAbsentAllocatedRecordsIsLinear() throws {
        let tmp = try TempDirectory(), share = try tmp.paths().metadataAnchor.url.appendingPathComponent("share")
        let records = Dictionary(uniqueKeysWithValues: (0..<5000).map { _ in (UUID().uuidString, ["phase": "allocated"]) })
        try JSONEncoder().encode(records).write(to: share)
        let paths = try tmp.paths(); try paths.verifyStagingEmpty()
        #expect(!paths.hasUnsupportedMetadata); #expect(try Data(contentsOf: share) == Data("{}".utf8))
    }

    @Test(arguments: ["legacy", "legacyActive", "twoUnbound", "linked", "bound", "capBlocked"])
    func compactLegacyAndMultiTransitionNearOneMiBJournalsRecoverToEmpty(layout: String) throws {
        let tmp = try TempDirectory(), legacy = layout == "legacy" || layout == "legacyActive"
        let linked = layout == "linked", capBlocked = layout == "capBlocked"
        let target = capBlocked ? StagingCoordinator.maxManifestBytes : 1024 * 1024 + (layout == "bound" ? 2048 : 0)
        let share: URL, link = tmp.url.appendingPathComponent("external-link")
        var readers: [FileHandle] = [], healthyKeys: [String] = []
        do {
            let paths = try tmp.paths(), owner = paths.staging
            share = paths.metadataAnchor.url.appendingPathComponent("share")
            var records: [String: [String: Any]] = [:]
            let realCount = layout == "twoUnbound" ? 3 : capBlocked ? 1 : 2
            for i in 0..<realCount {
                let leaf = try owner.begin("payload", ticket: owner.ticket()), parent = leaf.parent
                let url = parent.url.appendingPathComponent(leaf.name)
                try leaf.handle.write(contentsOf: Data([42]))
                let encoded = try JSONEncoder().encode(["leaf": leaf.identity, "directory": parent.identity])
                var record = try #require(try JSONSerialization.jsonObject(with: encoded) as? [String: Any])
                if !legacy { record["phase"] = "active" }
                if i > 0 && !legacy {
                    record["phase"] = "detaching"; record["zeroOnly"] = false
                    let key = UUID().uuidString; record["disposalName"] = key
                    if layout != "twoUnbound" {
                        let q = try owner.dir.mkdir(key, exclusive: true)
                        record["disposalDirectory"] = try JSONSerialization.jsonObject(with: JSONEncoder().encode(q.identity))
                        if linked {
                            let tomb = q.url.appendingPathComponent("tombstone")
                            try FileManager.default.moveItem(at: url, to: tomb); try FileManager.default.linkItem(at: tomb, to: link)
                        }
                    }
                }
                if !(linked && i > 0) { readers.append(try FileHandle(forReadingFrom: url)); healthyKeys.append(parent.name) }
                records[parent.name] = record
            }
            var bytes = try JSONSerialization.data(withJSONObject: records); bytes.removeLast()
            // Non-retirable fillers keep the journal above 1 MiB throughout transitions so
            // multi-transition, legacy-expansion, and cap-exhaustion paths are directly exercised.
            let base: String = switch layout {
            case "legacy": #"{"directory":{"device":1,"inode":1}}"#
            case "legacyActive": #"{"directory":{"device":1,"inode":1},"leaf":{"device":1,"inode":2}}"#
            default: #"{"phase":"active","directory":{"device":1,"inode":1},"leaf":{"device":1,"inode":2}}"#
            }
            while true {
                let entry = Data(#","\#(UUID().uuidString)":\#(base)"#.utf8)
                guard bytes.count + entry.count + 1 <= target else { break }; bytes.append(entry)
            }
            bytes.append(125); #expect(target - bytes.count < 160); try bytes.write(to: share)
        }
        let paths = try tmp.paths()
        if capBlocked {
            #expect(paths.hasUnsupportedMetadata)
            #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
            var s = stat(); try #require(fstat(readers[0].fileDescriptor, &s) == 0); #expect(s.st_size == 1 && s.st_nlink == 1)
            return
        }
        #expect(!paths.hasUnsupportedMetadata)
        for reader in readers { try expectSanitized(reader) }
        if layout == "legacy" {
            try paths.verifyStagingEmpty(); #expect(try Data(contentsOf: share) == Data("{}".utf8))
        } else {
            let remaining = try #require(try JSONSerialization.jsonObject(with: Data(contentsOf: share)) as? [String: Any])
            for key in healthyKeys { #expect(remaining[key] == nil); #expect(try paths.staging.dir.entry(key) == nil) }
            if linked { #expect(try Data(contentsOf: link) == Data([42])) }
        }
    }

    #if os(macOS)
    @Test(arguments: [false, true])
    func transientPostRenameReadbackErrorRecoversWithoutLatching(replace: Bool) throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), owner = paths.staging
        let leaf = try owner.begin("payload", ticket: owner.ticket()), url = leaf.parent.url.appendingPathComponent(leaf.name)
        let share = paths.metadataAnchor.url.appendingPathComponent("share"), bytes = Data("replacement".utf8)
        let original = try paths.metadataAnchor.entry("share"), fired = TestValue(false)
        StagingCoordinator.$canonicalReadOverride.withValue({ phase, name in
            guard phase == .beforeOpen, name == "share", !fired.value,
                  (try? paths.metadataAnchor.entry(name)) != original else { return nil }
            fired.update { $0 = true }
            if replace { do { try bytes.write(to: share, options: .atomic) } catch { Issue.record(error) }; return nil }
            return EIO
        }) { #expect(throws: SsyncClientError.io) { try owner.delete(url) } }
        #expect(fired.value); #expect(paths.hasUnsupportedMetadata == replace)
        if replace {
            #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }; #expect(try Data(contentsOf: share) == bytes)
        } else { try paths.verifyStagingEmpty(); #expect(try Data(contentsOf: share) == Data("{}".utf8)) }
    }

    @Test func midReadCanonicalReplacementIsRejectedBeforeEOF() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), owner = paths.staging
        let ticket = try owner.ticket(), leaf = try owner.begin("payload", ticket: ticket)
        try owner.delete(owner.finish(leaf, ticket: ticket))
        let share = paths.metadataAnchor.url.appendingPathComponent("share"), bytes = Data("not-json".utf8)
        // Replace only during the final receipt scan, after retryCleanup's read.
        // No subsequent canonical read can mask a missing EOF recheck.
        let reads = TestValue(0)
        StagingCoordinator.$canonicalReadOverride.withValue({ phase, name in
            if name == "share" && phase == .afterOpenBeforeEOF {
                reads.update { $0 += 1 }; guard reads.value == 2 else { return nil }
                do { try bytes.write(to: share, options: .atomic) } catch { Issue.record(error) }
            }
            return nil
        }) { #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() } }
        #expect(paths.hasUnsupportedMetadata); #expect(try Data(contentsOf: share) == bytes)
    }

    @Test func failingBatchStatDoesNotSkipActivePlaintextCleanup() throws {
        let tmp = try TempDirectory(), allocated = UUID().uuidString, reader: FileHandle, share: URL
        do {
            let paths = try tmp.paths(), owner = paths.staging, leaf = try owner.begin("payload", ticket: owner.ticket())
            try leaf.handle.write(contentsOf: Data([42])); reader = try FileHandle(forReadingFrom: leaf.parent.url.appendingPathComponent(leaf.name))
            share = paths.metadataAnchor.url.appendingPathComponent("share")
            var bytes = try Data(contentsOf: share); bytes.removeLast(); bytes.append(Data(#","\#(allocated)":{"phase":"allocated"}}"#.utf8)); try bytes.write(to: share)
        }
        try AnchoredDirectory.$entryStatOverride.withValue({ $0 == allocated ? EIO : nil }) {
            let paths = try tmp.paths(); #expect(throws: SsyncClientError.io) { try paths.staging.retryCleanup(requireEmpty: true) }
            try expectSanitized(reader); #expect(try paths.staging.dir.entries().isEmpty)
            let remaining = try #require(try JSONSerialization.jsonObject(with: Data(contentsOf: share)) as? [String: Any]); #expect(Set(remaining.keys) == [allocated])
        }
    }

    @Test func concurrentInitialAttachJoinsUnownedScan() throws {
        let tmp = try TempDirectory(), root = try tmp.paths().shareStagingDir
        try FileManager.default.createDirectory(at: root.appendingPathComponent("foreign"), withIntermediateDirectories: false)
        let paused = DispatchSemaphore(value: 0), resume = DispatchSemaphore(value: 0), second = DispatchSemaphore(value: 0)
        let group = DispatchGroup(), flags = TestValue<[Bool]>([]), entered = TestValue(false)
        DispatchQueue.global().async(group: group) {
            AnchoredDirectory.$entryStatOverride.withValue({ name in
                if name == "share.tmp" && !entered.value {
                    entered.update { $0 = true }; paused.signal(); #expect(resume.wait(timeout: .now() + 10) == .success)
                }
                return nil
            }) {
                do { let p = try tmp.paths(), flag = p.hasUnsupportedMetadata; flags.update { $0.append(flag) } } catch { Issue.record(error) }
            }
        }
        try #require(paused.wait(timeout: .now() + 10) == .success)
        let attaching = DispatchSemaphore(value: 0)
        DispatchQueue.global().async(group: group) {
            AnchoredDirectory.$entryStatOverride.withValue({ name in
                if name == "staging-ownership" { attaching.signal() }; return nil
            }) {
                do { let p = try tmp.paths(), flag = p.hasUnsupportedMetadata; flags.update { $0.append(flag) } } catch { Issue.record(error) }
            }
            second.signal()
        }
        try #require(attaching.wait(timeout: .now() + 10) == .success)
        #expect(second.wait(timeout: .now() + 0.2) == .timedOut); resume.signal()
        try #require(group.wait(timeout: .now() + 10) == .success); #expect(flags.value == [true, true])
    }
    #endif

    @Test func foreignFileInsideReleasedStageDirectorySurfacesRemediationAndClears() throws {
        let tmp = try TempDirectory(), key = try StageCrashLayout.releasedPresent.prepare(in: tmp)
        let url = tmp.url.appendingPathComponent("tmp/ssync-export-staging/" + key + "/foreign-remnant.txt")
        try Data([99]).write(to: url); let paths = try tmp.paths()
        #expect(paths.hasUnsupportedMetadata); #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        #expect(try Data(contentsOf: url) == Data([99])); try FileManager.default.removeItem(at: url)
        try paths.verifyStagingEmpty(); #expect(!paths.hasUnsupportedMetadata)
    }

    @Test func oversizeCanonicalManifestIsIsolatedWithoutOOM() throws {
        let tmp = try TempDirectory(), metadata = try tmp.paths().metadataAnchor
        let size = Int64(StagingCoordinator.maxManifestBytes + 4096)
        let fd = openat(metadata.fd, "share", O_RDWR | O_CREAT | O_EXCL, 0o600)
        try #require(fd >= 0); defer { close(fd) }
        try #require(ftruncate(fd, size) == 0)
        let original = try #require(try metadata.entry("share")), reader = try exportCanary(metadata)
        let paths = try tmp.paths()
        #expect(paths.hasUnsupportedMetadata); #expect(throws: SsyncClientError.io) { try paths.staging.ticket() }
        try expectSanitized(reader); _ = try paths.exportStaging.ticket()
        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        #expect(try metadata.entry("share") == original)
        var s = stat(); try #require(fstat(fd, &s) == 0); #expect(s.st_size == size)
    }

    @Test func duplicateJSONKeysAndInvalidRecordShapesObstructOnlyTheirOwner() throws {
        let u = "A0000000-0000-0000-0000-000000000000", allocated = #"{"phase":"allocated"}"#
        let id = #"{"device":1,"inode":2}"#
        for payload in [
            #"{"\#(u)":\#(allocated),"\#(u)":\#(allocated)}"#,
            #"{"\#(u)":\#(allocated),"\u0041\#(u.dropFirst())":\#(allocated)}"#,
            #"{"\#(u)":{"phase":"allocated","phase":"allocated"}}"#,
            #"{"\#(u)":{"phase":"active"}}"#,
            #"{"\#(u)":{"phase":"detaching","directory":\#(id),"leaf":\#(id),"disposalName":"\#(u)"}}"#
        ] {
            let tmp = try TempDirectory(), metadata = try tmp.paths().metadataAnchor
            let share = metadata.url.appendingPathComponent("share"), bytes = Data(payload.utf8)
            try bytes.write(to: share)
            let original = try #require(try metadata.entry("share")), reader = try exportCanary(metadata)
            let paths = try tmp.paths()
            #expect(paths.hasUnsupportedMetadata); #expect(throws: SsyncClientError.io) { try paths.staging.ticket() }
            try expectSanitized(reader); _ = try paths.exportStaging.ticket()
            #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
            #expect(try metadata.entry("share") == original); #expect(try Data(contentsOf: share) == bytes)
        }
    }

    @Test func unreadableCanonicalManifestRemainsRetryableIO() throws {
        let tmp = try TempDirectory(), shareURL = try tmp.paths().metadataAnchor.url.appendingPathComponent("share")
        try Data("{}".utf8).write(to: shareURL)
        try #require(chmod(shareURL.path, 0o000) == 0); defer { _ = chmod(shareURL.path, 0o600) }
        let fd = open(shareURL.path, O_RDONLY)
        if fd >= 0 { close(fd) }
        try #require(fd < 0)
        #expect(throws: SsyncClientError.io) { _ = try tmp.paths() }
        try #require(chmod(shareURL.path, 0o600) == 0)
        let paths = try tmp.paths(); #expect(!paths.hasUnsupportedMetadata)
        try paths.verifyStagingEmpty()
    }

    @Test(arguments: ["share.tmp", "share", "export.tmp", "export"])
    func nonRegularMetadataSlotsArePreserved(_ name: String) throws {
        let tmp = try TempDirectory(), metadata = try tmp.paths().metadataAnchor, fm = FileManager.default
        let slot = metadata.url.appendingPathComponent(name), target = tmp.url.appendingPathComponent("target")
        let bytes = Data([42]); try bytes.write(to: target)
        if name.hasPrefix("share") { try fm.createDirectory(at: slot, withIntermediateDirectories: false) }
        else { try fm.createSymbolicLink(at: slot, withDestinationURL: target) }
        let original = try #require(try metadata.entry(name))
        let paths = try tmp.paths()
        #expect(paths.hasUnsupportedMetadata)
        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        #expect(paths.hasUnsupportedMetadata); #expect(try metadata.entry(name) == original)
        if name.hasPrefix("share") { #expect(try fm.contentsOfDirectory(atPath: slot.path).isEmpty) }
        else { #expect(try fm.destinationOfSymbolicLink(atPath: slot.path) == target.path) }
        #expect(try Data(contentsOf: target) == bytes)
    }

    @Test func multiLinkCandidateIsUnsupportedOnRescan() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), metadata = paths.metadataAnchor
        let slot = metadata.url.appendingPathComponent("share.tmp"), target = tmp.url.appendingPathComponent("target")
        let bytes = Data([42]); try bytes.write(to: target); try FileManager.default.linkItem(at: target, to: slot)
        #expect(!paths.hasUnsupportedMetadata)
        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        #expect(paths.hasUnsupportedMetadata); #expect(try Data(contentsOf: slot) == bytes)
        #expect(try Data(contentsOf: target) == bytes)
    }

    @Test func coldUnsupportedStatusClearsWhenCandidateBecomesSingleLink() throws {
        let tmp = try TempDirectory(), metadata = try tmp.paths().metadataAnchor
        let slot = metadata.url.appendingPathComponent("share.tmp"), target = tmp.url.appendingPathComponent("target")
        try Data([42]).write(to: target); try FileManager.default.linkItem(at: target, to: slot)
        let paths = try tmp.paths()
        #expect(paths.hasUnsupportedMetadata)
        try FileManager.default.removeItem(at: target)
        try paths.verifyStagingEmpty()
        #expect(!paths.hasUnsupportedMetadata); #expect(try metadata.entries().isEmpty)
    }

    #if os(macOS)
    @Test(arguments: [false, true]) func finalScanReauthenticatesCanonicalManifestAfterOwnerProbe(unexpectedAppearance: Bool) throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), owner = unexpectedAppearance ? paths.exportStaging : paths.staging
        let ticket = try owner.ticket(), leaf = try owner.begin("test", ticket: ticket)
        try owner.delete(owner.finish(leaf, ticket: ticket))
        let share = paths.metadataAnchor.url.appendingPathComponent("share"), bytes = Data("not-json".utf8)
        StagingCoordinator.$metadataStatOverride.withValue({ name in
            if name == (unexpectedAppearance ? "export" : "share") {
                do { try bytes.write(to: share) } catch { Issue.record(error) }
            }
            return nil
        }) { #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() } }
        #expect(paths.hasUnsupportedMetadata); #expect(try Data(contentsOf: share) == bytes)
    }

    @Test(arguments: [false, true]) func recheckManifestSourceAfterCandidateSync(replaceInode: Bool) throws {
        let tmp = try TempDirectory(), metadata = try tmp.paths().metadataAnchor, slot = metadata.url.appendingPathComponent("share.tmp")
        let tampered = Data("tampered".utf8)
        let paths = try DisposalStep.$observe.withValue({ step in
            guard step == .manifestCandidateSynced else { return }
            do {
                if replaceInode { try tampered.write(to: slot, options: .atomic) }
                else {
                    let handle = try FileHandle(forWritingTo: slot)
                    try handle.write(contentsOf: tampered); try handle.close() // Same size and inode, different bytes.
                }
            } catch { Issue.record(error) }
        }) { try tmp.paths() }
        let owner = paths.staging, ticket = try owner.ticket(), leaf = try owner.begin("test", ticket: ticket)
        let url = try owner.finish(leaf, ticket: ticket), identity = try metadata.entry("share")
        let share = metadata.url.appendingPathComponent("share"), bytes = try Data(contentsOf: share)
        #expect(throws: SsyncClientError.io) { try owner.delete(url) }
        #expect(try metadata.entry("share") == identity); #expect(try Data(contentsOf: share) == bytes)
        if replaceInode { #expect(try Data(contentsOf: slot) == tampered) }
    }

    @Test func finalMetadataScanFailureFailsClosedWithoutReinstallWarning() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), owner = paths.staging, metadata = paths.metadataAnchor
        let ticket = try owner.ticket(), leaf = try owner.begin("test", ticket: ticket)
        try owner.delete(owner.finish(leaf, ticket: ticket))
        try paths.verifyStagingEmpty(); #expect(!paths.hasUnsupportedMetadata)
        let share = metadata.url.appendingPathComponent("share"), bytes = try Data(contentsOf: share)
        let identity = try #require(try metadata.entry("share"))
        try StagingCoordinator.$metadataStatOverride.withValue({ $0 == "share" ? EIO : nil }) {
            #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
            #expect(!paths.hasUnsupportedMetadata)
            #expect(try metadata.entry("share") == identity); #expect(try Data(contentsOf: share) == bytes)
            _ = try owner.ticket()
        }
        try paths.verifyStagingEmpty(); #expect(!paths.hasUnsupportedMetadata)

        let slot = metadata.url.appendingPathComponent("share.tmp"), link = tmp.url.appendingPathComponent("extra-link")
        try Data([42]).write(to: slot); try FileManager.default.linkItem(at: slot, to: link)
        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        #expect(paths.hasUnsupportedMetadata)
        StagingCoordinator.$metadataStatOverride.withValue({ $0 == "share.tmp" ? EIO : nil }) {
            #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
            #expect(paths.hasUnsupportedMetadata)
        }
        try FileManager.default.removeItem(at: link)
        try paths.verifyStagingEmpty(); #expect(!paths.hasUnsupportedMetadata)
    }

    @Test(.enabled(if: caseInsensitiveTestVolume)) func recheckManifestDestinationAfterCandidateSync() throws {
        let tmp = try TempDirectory(), metadata = try tmp.paths().metadataAnchor
        let canonical = metadata.url.appendingPathComponent("share"), foreign = metadata.url.appendingPathComponent("SHARE")
        let bytes = Data("foreign-manifest".utf8)
        let paths = try DisposalStep.$observe.withValue({ step in
            guard step == .manifestCandidateSynced else { return }
            do {
                try FileManager.default.removeItem(at: canonical)
                try bytes.write(to: foreign)
            } catch { Issue.record(error) }
        }) { try tmp.paths() }
        let ticket = try paths.staging.ticket(), leaf = try paths.staging.begin("test", ticket: ticket)
        let url = try paths.staging.finish(leaf, ticket: ticket)
        #expect(throws: SsyncClientError.io) { try paths.staging.delete(url) }
        #expect(paths.hasUnsupportedMetadata)
        #expect(try metadata.entries() == ["SHARE"]); #expect(try Data(contentsOf: foreign) == bytes)
    }
    #endif

    @Test func shareObstructionDoesNotSuppressExportCleanup() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), fm = FileManager.default
        let outside = tmp.url.appendingPathComponent("moved")
        let share = try paths.staging.begin("share", ticket: paths.staging.ticket())
        try share.handle.write(contentsOf: Data([42]))
        try fm.moveItem(at: share.parent.url.appendingPathComponent(share.name), to: outside)
        let disposable = try paths.exportStaging.begin("export", ticket: paths.exportStaging.ticket())
        try disposable.handle.write(contentsOf: Data([7])); paths.revokeStaging()
        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        #expect(try Data(contentsOf: outside) == Data([42])); #expect(try paths.exportStaging.dir.entries().isEmpty)
        var s = stat(); #expect(fstat(disposable.handle.fileDescriptor, &s) == 0); #expect(s.st_size == 0 && s.st_nlink == 0)
    }

    @Test func sweepDeclinesMovedShareWithoutAdoptingReplacementUUID() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), fm = FileManager.default, owner = paths.staging
        let ticket = try owner.ticket(), leaf = try owner.begin("private.txt", ticket: ticket)
        try leaf.handle.write(contentsOf: Data([42]))
        let uuid = leaf.parent.url, moved = tmp.url.appendingPathComponent("moved"), sentinel = uuid.appendingPathComponent(leaf.name)
        try fm.moveItem(at: uuid, to: moved); try fm.createDirectory(at: uuid, withIntermediateDirectories: false)
        try Data([9]).write(to: sentinel)
        #expect(throws: SsyncClientError.io) { try paths.sweepShareStaging() }
        #expect(try Data(contentsOf: moved.appendingPathComponent(leaf.name)) == Data([42]))
        #expect(throws: SsyncClientError.io) { try owner.ticket() }; #expect(try Data(contentsOf: sentinel) == Data([9]))
        try fm.moveItem(at: uuid, to: tmp.url.appendingPathComponent("replacement")); try fm.moveItem(at: moved, to: uuid)
        _ = try owner.ticket(); #expect(!fm.fileExists(atPath: uuid.path))
    }

    @Test(arguments: StageCrashLayout.allCases) func restartAtStagingTransition(_ layout: StageCrashLayout) throws {
        let tmp = try TempDirectory(), fm = FileManager.default
        let key = try layout.prepare(in: tmp)
        let paths = try tmp.paths(), owner = paths.exportStaging
        let manifest = paths.metadataAnchor.url.appendingPathComponent("export")
        func records() throws -> [String: Any] { try #require(try JSONSerialization.jsonObject(with: Data(contentsOf: manifest)) as? [String: Any]) }
        switch layout {
        case .disposingAbsent, .disposingHardLinked:
            #expect(throws: SsyncClientError.io) { try owner.retryCleanup(requireEmpty: true) }
            #expect(try records()[key] != nil)
            if layout == .disposingHardLinked { #expect(fm.fileExists(atPath: paths.exportStagingDir.appendingPathComponent(key + "/payload").path)) }
        case .allocatedWithBytes, .activeMoved, .releasedForeign, .unboundNonempty, .disposingNonzero, .disposingForeign:
            #expect(throws: SsyncClientError.io) { try owner.retryCleanup(requireEmpty: true) }
            #expect(try records()[key] != nil)
            let sentinel = layout == .activeMoved ? tmp.url.appendingPathComponent("published") : paths.exportStagingDir.appendingPathComponent(key + "/payload")
            #expect(try Data(contentsOf: sentinel) == Data([42]))
        case .publishingEmpty:
            #expect(throws: SsyncClientError.ambiguousExportPublication) { try owner.retryCleanup(requireEmpty: true) }
            #expect(try records()[key] != nil)
            try paths.acknowledgeAmbiguousPublishes(); try owner.retryCleanup(requireEmpty: true)
            #expect(try Data(contentsOf: tmp.url.appendingPathComponent("published")) == Data([42]))
            #expect(try records().isEmpty); #expect(try owner.dir.entries().isEmpty)
        default:
            try owner.retryCleanup(requireEmpty: true); #expect(try owner.dir.entries().isEmpty); #expect(try records().isEmpty)
            if [.releasedPresent, .releasedAbsent].contains(layout) {
                #expect(fm.fileExists(atPath: tmp.url.appendingPathComponent("published").path))
            }
        }
    }

    @Test(arguments: [true, false]) func disposalCannotTruncateAHardLinkedFile(live: Bool) throws {
        let tmp = try TempDirectory(), fm = FileManager.default, link = tmp.url.appendingPathComponent("user-link")
        do {
            let paths = try tmp.paths(), owner = paths.exportStaging, leaf = try owner.begin("private", ticket: owner.ticket())
            let path = leaf.parent.url.appendingPathComponent(leaf.name)
            try leaf.handle.write(contentsOf: Data([42])); try fm.linkItem(at: path, to: link)
            if live { #expect(throws: SsyncClientError.io) { try owner.delete(path) } }
            else { try owner.willPublishByRename(leaf) }
        }
        let paths = try tmp.paths()
        #expect(throws: SsyncClientError.io) { try paths.exportStaging.retryCleanup(requireEmpty: true) }
        #expect(try Data(contentsOf: link) == Data([42]))
        try fm.removeItem(at: link); try paths.exportStaging.retryCleanup(requireEmpty: true)
    }

    #if os(macOS)
    @Test(arguments: [true, false]) func competingNamespaceChangeDuringDetachPreservesUserFile(move: Bool) throws {
        let tmp = try TempDirectory(), exposed = TestValue<URL?>(nil), outside = tmp.url.appendingPathComponent("user-file")
        let paths = try DisposalStep.$observe.withValue({ step in
            guard step == .detaching, let url = exposed.value else { return }
            do {
                if move { try FileManager.default.moveItem(at: url, to: outside) }
                else { try FileManager.default.linkItem(at: url, to: outside) }
            } catch { Issue.record(error) }
        }) { try tmp.paths() }
        let owner = paths.staging, ticket = try owner.ticket(), leaf = try owner.begin("exposed", ticket: ticket)
        let bytes = Data("must remain intact".utf8); try leaf.handle.write(contentsOf: bytes)
        let url = try owner.finish(leaf, ticket: ticket); exposed.update { $0 = url }
        #expect(throws: SsyncClientError.io) { try owner.delete(url) }
        #expect(throws: SsyncClientError.io) { try owner.retryCleanup(requireEmpty: true) }
        #expect(try Data(contentsOf: outside) == bytes)
        let manifest = paths.metadataAnchor.url.appendingPathComponent("share")
        if move {
            let intent = try #require(try DisposalJournalEntry.load(manifest)[leaf.parent.name])
            let quarantine = try owner.dir.child(intent.disposalName)
            #expect(intent.phase == "detaching" && intent.exposedName == leaf.name)
            #expect(intent.disposalDirectory == quarantine.identity); #expect(try quarantine.entries().isEmpty)
            try FileManager.default.moveItem(at: outside, to: url)
        } else { try FileManager.default.removeItem(at: outside) }
        try owner.retryCleanup(requireEmpty: true)
        var s = stat(); #expect(fstat(leaf.handle.fileDescriptor, &s) == 0); #expect(s.st_size == 0 && s.st_nlink == 0)
        #expect(try owner.dir.entries().isEmpty); #expect(try DisposalJournalEntry.load(manifest).isEmpty)
    }

    @Test(arguments: [StageCrashLayout.allocatedZero, .disposingPresent], [DisposalStep.quarantineCreated, .detaching, .disposing])
    func legacyDisposalRefusesGrowth(layout: StageCrashLayout, boundary: DisposalStep) throws {
        let tmp = try TempDirectory(), key = try layout.prepare(in: tmp)
        let url = tmp.url.appendingPathComponent("tmp/ssync-export-staging/" + key + "/payload")
        let writer = try FileHandle(forWritingTo: url), bytes = Data([23, 45])
        defer { try? writer.close() }
        let paths = try DisposalStep.$observe.withValue({ step in
            if step == boundary { do { try writer.write(contentsOf: bytes) } catch { Issue.record(error) } }
        }) { try tmp.paths() }
        let owner = paths.exportStaging, manifest = paths.metadataAnchor.url.appendingPathComponent("export")
        #expect(throws: SsyncClientError.io) { try owner.retryCleanup(requireEmpty: true) }
        let record = try #require(try DisposalJournalEntry.load(manifest)[key])
        #expect(record.phase == (boundary == .disposing ? "disposing" : "detaching")); #expect(record.zeroOnly == true)
        let quarantine = try owner.dir.child(record.disposalName)
        #expect(try Data(contentsOf: quarantine.url.appendingPathComponent("tombstone")) == bytes)
    }

    @Test(arguments: [true, false], [true, false])
    func upgradedBoundDetachingRequiresExplicitTruncateAuthority(detached: Bool, grown: Bool) throws {
        // Exact 29c9f62 receipt: neither zeroOnly nor exposedName was recorded.
        struct BoundIntent: Encodable {
            let phase = "detaching"; let directory, leaf, disposalDirectory: FileIdentity; let disposalName: String
        }
        let tmp = try TempDirectory(), bytes = Data([11, 22, 33]), tomb: URL, manifest: URL
        do {
            let paths = try tmp.paths(), root = paths.exportStaging.dir
            let child = try root.mkdir(UUID().uuidString, exclusive: true)
            let quarantine = try root.mkdir(UUID().uuidString, exclusive: true)
            tomb = quarantine.url.appendingPathComponent("tombstone")
            let leaf = try OwnedLeaf(parent: child, name: "payload")
            let intent = BoundIntent(directory: child.identity, leaf: leaf.identity, disposalDirectory: quarantine.identity, disposalName: quarantine.name)
            manifest = paths.metadataAnchor.url.appendingPathComponent("export")
            try JSONEncoder().encode([child.name: intent]).write(to: manifest)
            if detached { try FileManager.default.moveItem(at: child.url.appendingPathComponent(leaf.name), to: tomb) }
            if grown { try leaf.handle.write(contentsOf: bytes) }
            else { try #require(fchmod(leaf.handle.fileDescriptor, 0o400) == 0) } // Recovery needs only a reader.
        }
        let owner = try tmp.paths().exportStaging
        if grown {
            #expect(throws: SsyncClientError.io) { try owner.retryCleanup(requireEmpty: true) }
            #expect(try Data(contentsOf: tomb) == bytes)
        } else {
            try owner.retryCleanup(requireEmpty: true)
            #expect(try owner.dir.entries().isEmpty); #expect(try DisposalJournalEntry.load(manifest).isEmpty)
        }
    }

    @Test(arguments: [StageCrashLayout.allocatedZero, .disposingPresent], [true, false])
    func failedLegacyDetachRemainsZeroOnly(layout: StageCrashLayout, grown: Bool) throws {
        let tmp = try TempDirectory(), key = try layout.prepare(in: tmp), outside = tmp.url.appendingPathComponent("moved")
        let url = tmp.url.appendingPathComponent("tmp/ssync-export-staging/" + key + "/payload"), fm = FileManager.default
        let writer = try FileHandle(forWritingTo: url), bytes = Data([13, 57])
        defer { try? writer.close() }
        do {
            let paths = try DisposalStep.$observe.withValue({ step in
                if step == .detaching { do { try FileManager.default.moveItem(at: url, to: outside) } catch { Issue.record(error) } }
            }) { try tmp.paths() }
            let record = try #require(try DisposalJournalEntry.load(paths.metadataAnchor.url.appendingPathComponent("export"))[key])
            #expect(record.phase == "detaching" && record.zeroOnly == true)
            let quarantine = try paths.exportStaging.dir.child(record.disposalName)
            #expect(record.disposalDirectory == quarantine.identity); #expect(try quarantine.entries().isEmpty)
        }
        if grown { try writer.write(contentsOf: bytes) }
        try fm.moveItem(at: outside, to: url)
        let paths = try tmp.paths(), manifest = paths.metadataAnchor.url.appendingPathComponent("export")
        if grown {
            #expect(throws: SsyncClientError.io) { try paths.exportStaging.retryCleanup(requireEmpty: true) }
            let record = try #require(try DisposalJournalEntry.load(manifest)[key])
            let tomb = paths.exportStagingDir.appendingPathComponent(record.disposalName + "/tombstone")
            #expect(try Data(contentsOf: tomb) == bytes)
            try writer.truncate(atOffset: 0)
        }
        try paths.exportStaging.retryCleanup(requireEmpty: true)
        #expect(try DisposalJournalEntry.load(manifest).isEmpty); #expect(try paths.exportStaging.dir.entries().isEmpty)
    }

    @Test func detachRestoresForeignReplacement() throws {
        let tmp = try TempDirectory(), exposed = TestValue<URL?>(nil), outside = tmp.url.appendingPathComponent("owned")
        let foreign = tmp.url.appendingPathComponent("foreign"), bytes = Data([99, 88, 77])
        try bytes.write(to: foreign)
        let foreignID = try #require(try AnchoredDirectory.open(tmp.url).entry("foreign"))
        let paths = try DisposalStep.$observe.withValue({ step in
            guard step == .detaching, let url = exposed.value else { return }
            let fm = FileManager.default
            do { try fm.moveItem(at: url, to: outside); try fm.moveItem(at: foreign, to: url) } catch { Issue.record(error) }
        }) { try tmp.paths() }
        let owner = paths.staging, leaf = try owner.begin("payload", ticket: owner.ticket())
        let url = leaf.parent.url.appendingPathComponent(leaf.name); exposed.update { $0 = url }
        #expect(throws: SsyncClientError.io) { try owner.delete(url) }
        #expect(try leaf.parent.entry(leaf.name) == foreignID); #expect(try Data(contentsOf: url) == bytes)
        let record = try #require(try DisposalJournalEntry.load(paths.metadataAnchor.url.appendingPathComponent("share"))[leaf.parent.name])
        #expect(record.phase == "detaching"); #expect(try owner.dir.child(record.disposalName).entries().isEmpty)
    }

    @Test(arguments: [false, true]) func coldRecoveryPreservesForeignTombstoneInPlaceWithoutRelocating(occupied: Bool) throws {
        let tmp = try TempDirectory(), bytes = Data([99, 88, 77]), third = Data([7]), fm = FileManager.default
        let outside = tmp.url.appendingPathComponent("owned")
        let child: AnchoredDirectory, quarantine: AnchoredDirectory, name = "payload", tomb = "tombstone"
        do {
            let paths = try tmp.paths(), owner = paths.exportStaging, leaf = try owner.begin(name, ticket: owner.ticket())
            child = leaf.parent; quarantine = try owner.dir.mkdir(UUID().uuidString, exclusive: true)
            struct Detaching: Encodable {
                let phase = "detaching"; let directory, leaf, disposalDirectory: FileIdentity; let disposalName, exposedName: String
            }
            let intent = Detaching(directory: child.identity, leaf: leaf.identity, disposalDirectory: quarantine.identity,
                                   disposalName: quarantine.name, exposedName: name)
            try JSONEncoder().encode([child.name: intent]).write(to: paths.metadataAnchor.url.appendingPathComponent("export"), options: .atomic)
            try fm.moveItem(at: child.url.appendingPathComponent(name), to: outside)
        }
        let source = child.url.appendingPathComponent(name), detached = quarantine.url.appendingPathComponent(tomb)
        try bytes.write(to: detached); if occupied { try third.write(to: source) }
        let foreignID = try #require(try quarantine.entry(tomb)), thirdID = try child.entry(name)
        let paths = try tmp.paths()
        #expect(throws: SsyncClientError.io) { try paths.exportStaging.retryCleanup(requireEmpty: true) }
        #expect(paths.hasUnsupportedMetadata)
        #expect(try quarantine.entry(tomb) == foreignID); #expect(try Data(contentsOf: detached) == bytes)
        #expect(try child.entry(name) == thirdID)
        if occupied { #expect(try Data(contentsOf: source) == third) }
        let record = try #require(try DisposalJournalEntry.load(paths.metadataAnchor.url.appendingPathComponent("export"))[child.name])
        #expect(record.phase == "detaching")
    }

    @Test(arguments: [nil, .activeIntact, .publishingPresent, .allocatedZero] as [StageCrashLayout?])
    func privateDisposalUsesSameDurableSteps(recovering layout: StageCrashLayout?) throws {
        let tmp = try TempDirectory(), steps = TestValue<[DisposalStep]>([])
        if let layout { _ = try layout.prepare(in: tmp) }
        let paths = try DisposalStep.$observe.withValue({ step in steps.update { $0.append(step) } }) { try tmp.paths() }
        if layout == nil {
            let owner = paths.exportStaging, leaf = try owner.begin("payload", ticket: owner.ticket())
            try leaf.handle.write(contentsOf: Data([42])); try owner.delete(leaf.parent.url.appendingPathComponent(leaf.name))
            #expect(throws: CancellationError.self) { try leaf.handle.write(contentsOf: Data([7])) }
            var s = stat(); #expect(fstat(leaf.handle.fileDescriptor, &s) == 0); #expect(s.st_size == 0); #expect(s.st_nlink == 0)
        }
        // Both the reservation and its subsequent directory binding contain the exposed name.
        #expect(steps.value == [.manifestCandidateSynced, .quarantineCreated, .manifestCandidateSynced,
                                .detaching, .detached, .sanitized, .disposing, .unlinked, .released, .removedDirectory])
        try paths.exportStaging.retryCleanup(requireEmpty: true)
    }
    #endif

    @Test(arguments: [true, false]) func restartUsesManifestNotUUIDSpelling(export: Bool) throws {
        let tmp = try TempDirectory(), fm = FileManager.default, name = "private-name-canary"
        let moved = tmp.url.appendingPathComponent("moved")
        let original: URL
        do {
            let paths = try tmp.paths(), owner = export ? paths.exportStaging : paths.staging
            let leaf = try owner.begin(name, ticket: owner.ticket()); try leaf.handle.write(contentsOf: Data([42]))
            let manifest = paths.metadataAnchor.url.appendingPathComponent(export ? "export" : "share")
            #expect(try Data(contentsOf: manifest).range(of: Data(name.utf8)) == nil)
            #expect(try manifest.resourceValues(forKeys: [.isExcludedFromBackupKey]).isExcludedFromBackup == true)
            #expect(try fm.attributesOfItem(atPath: manifest.path)[.posixPermissions] as? Int == 0o600)
            original = leaf.parent.url
            try fm.moveItem(at: original, to: moved); try fm.createDirectory(at: original, withIntermediateDirectories: false)
            try Data([9]).write(to: original.appendingPathComponent(name))
        }
        let paths = try tmp.paths(), owner = export ? paths.exportStaging : paths.staging
        #expect(throws: SsyncClientError.io) { try owner.ticket() }
        #expect(try Data(contentsOf: original.appendingPathComponent(name)) == Data([9]))
        #expect(try Data(contentsOf: moved.appendingPathComponent(name)) == Data([42]))
        try fm.moveItem(at: original, to: tmp.url.appendingPathComponent("sentinel")); try fm.moveItem(at: moved, to: original)
        try owner.retryCleanup(requireEmpty: true); #expect(!fm.fileExists(atPath: original.path))
    }

    @Test func externalDirectoryRemovalIsVerifiedByLiveDescriptors() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), fm = FileManager.default
        let owner = paths.staging, leaf = try owner.begin("share", ticket: owner.ticket())
        let url = leaf.parent.url.appendingPathComponent(leaf.name), elsewhere = tmp.url.appendingPathComponent("moved")
        try fm.moveItem(at: url, to: elsewhere); try fm.removeItem(at: leaf.parent.url)
        #expect(throws: SsyncClientError.io) { try owner.delete(url) }
        try fm.removeItem(at: elsewhere); try owner.retryCleanup(requireEmpty: true)
    }

    @Test func unconfirmedDeleteRetainsLeafAndBlocksAnAlreadyIssuedTicket() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), owner = paths.staging, fm = FileManager.default
        let ticket = try owner.ticket(), leaf = try owner.begin("share", ticket: ticket)
        let original = try owner.finish(leaf, ticket: ticket), moved = tmp.url.appendingPathComponent("relocated")
        try fm.moveItem(at: original, to: moved)
        #expect(throws: SsyncClientError.io) { try owner.delete(original) }
        #expect(throws: SsyncClientError.io) { try owner.begin("late", ticket: ticket) }
        #expect(throws: SsyncClientError.io) { try owner.retryCleanup() }
        try fm.removeItem(at: moved); try owner.retryCleanup()
        #expect(try owner.ticket() == ticket); #expect(!fm.fileExists(atPath: leaf.parent.url.path))
    }

    @Test func sweepWaitsForPinnedStagingRootBeforeDetaching() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), fm = FileManager.default
        let leaf = try paths.staging.begin("test", ticket: paths.staging.ticket()), moved = tmp.url.appendingPathComponent("old-root")
        try fm.moveItem(at: paths.shareStagingDir, to: moved)
        #expect(throws: SsyncClientError.io) { try paths.sweepShareStaging() }
        #expect(fm.fileExists(atPath: moved.appendingPathComponent(leaf.parent.name).appendingPathComponent(leaf.name).path))
        try fm.moveItem(at: moved, to: paths.shareStagingDir); _ = try paths.staging.ticket()
        #expect(try paths.staging.dir.entries().isEmpty)
    }

    @MainActor @Test func eraseWaitsForStagingReceiptAndSyncNotifiesOnError() async throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), fm = FileManager.default, settings = TestSettings()
        let fake = try await unlockedFake(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        let exporter = TransientShareExporter(paths: paths, vault: vault)
        try #require(await vault.unlockWithPassword("test-password"))
        var notified = 0; vault.onIndexMayHaveChanged = { notified += 1 }
        fake.nextError = .network; await vault.syncNow(); #expect(notified == 1)
        let foreign = paths.shareStagingDir.appendingPathComponent("foreign-dir")
        try fm.createDirectory(at: foreign, withIntermediateDirectories: false)
        await vault.resetVault(); #expect(vault.eraseIncomplete); #expect(settings.prefs.pendingErase)
        #expect(await !exporter.awaitCleanupReceipt())
        try fm.removeItem(at: foreign)
        await vault.resetVault(); #expect(!vault.eraseIncomplete); #expect(!settings.prefs.pendingErase)
        #expect(await exporter.awaitCleanupReceipt())
    }

    @Test func failedSweepSurfacesAndRetriesWithoutFollowingLinks() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), fm = FileManager.default
        let unexpected = paths.shareStagingDir.appendingPathComponent("foreign-dir"), marker = unexpected.appendingPathComponent("unrelated")
        try fm.createDirectory(at: unexpected, withIntermediateDirectories: false); try Data([99]).write(to: marker)
        let ticket = try paths.staging.ticket()
        let shares = try ["one", "two"].map { name in
            let leaf = try paths.staging.begin(name, ticket: ticket)
            try leaf.handle.write(contentsOf: Data([42])); return try paths.staging.finish(leaf, ticket: ticket)
        }
        // Also exercise scan progress on entries left behind by a previous process.
        let abandoned = try ["a", "b"].map { name in
            let child = paths.shareStagingDir.appendingPathComponent(UUID().uuidString)
            try fm.createDirectory(at: child, withIntermediateDirectories: false)
            try Data([42]).write(to: child.appendingPathComponent(name)); return child
        }
        #expect(throws: SsyncClientError.io) { try paths.sweepShareStaging() }; #expect(try Data(contentsOf: marker) == Data([99]))
        for url in shares { #expect(!fm.fileExists(atPath: url.path)) }
        for url in abandoned { #expect(fm.fileExists(atPath: url.path)); try fm.removeItem(at: url) }
        #expect(throws: SsyncClientError.io) { try paths.staging.ticket() }
        let outside = tmp.url.appendingPathComponent("safe"); try fm.moveItem(at: unexpected, to: outside)
        try fm.createSymbolicLink(at: unexpected, withDestinationURL: outside)
        #expect(throws: SsyncClientError.io) { try paths.staging.ticket() }
        try fm.removeItem(at: unexpected); _ = try paths.staging.ticket()
        #expect(try Data(contentsOf: outside.appendingPathComponent("unrelated")) == Data([99]))
    }

    @Test func storageLayoutProtectionAndSweep() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths()
        #expect(paths.dataDir.path.hasSuffix("Application Support/sSync/vault"))
        #expect(paths.cacheDir.path.hasSuffix("Application Support/sSync/vault-cache"))
        for dir in [paths.dataDir.deletingLastPathComponent(), paths.dataDir, paths.cacheDir, paths.shareStagingDir, paths.exportStagingDir, paths.metadataAnchor.url] {
            #expect(try dir.resourceValues(forKeys: [.isExcludedFromBackupKey]).isExcludedFromBackup == true)
            #if os(iOS) && !targetEnvironment(simulator)
            #expect(try FileManager.default.attributesOfItem(atPath: dir.path)[.protectionKey] as? FileProtectionType == .complete)
            #endif
        }
        let left = paths.shareStagingDir.appendingPathComponent("abandoned")
        // A separate installation has no live coordinator yet: simulate a previous launch.
        let fresh = try TempDirectory(), launchDir = fresh.url.appendingPathComponent("tmp/ssync-share-staging")
        try FileManager.default.createDirectory(at: launchDir, withIntermediateDirectories: true)
        let abandoned = launchDir.appendingPathComponent("abandoned")
        try Data([42]).write(to: abandoned); let owner = try fresh.paths().staging
        #expect(throws: SsyncClientError.io) { try owner.ticket() }; #expect(try Data(contentsOf: abandoned) == Data([42]))
        try Data([42]).write(to: left); #expect(throws: SsyncClientError.io) { try paths.sweepShareStaging() }
        #expect(try Data(contentsOf: left) == Data([42]))
    }
}

@Suite(.serialized) struct ColdJournalRecoveryTests {
    @Test func verifiedLayoutObstructionIsDistinctFromTransientIO() throws {
        let tmp = try TempDirectory(), metadata = try tmp.paths().metadataAnchor.url
        try FileManager.default.removeItem(at: metadata); try Data().write(to: metadata)
        do { _ = try tmp.paths(); Issue.record("Unexpected layout adoption") }
        catch { #expect(VaultStoragePaths.isVerifiedLayoutObstruction(error)) }
        #expect(!VaultStoragePaths.isVerifiedLayoutObstruction(SsyncClientError.io))
    }

    @Test(arguments: ["quarantine", "active", "replaced"])
    func foreignRemnantsInQuarantineReplacedSlotAndActiveChildSurfaceRemediation(layout: String) throws {
        let tmp = try TempDirectory(), fm = FileManager.default, foreign: URL
        do {
            let paths = try tmp.paths(), owner = paths.staging
            let leaf = try owner.begin("payload", ticket: owner.ticket()), child = leaf.parent
            let original = child.url.appendingPathComponent(leaf.name)
            if layout == "quarantine" {
                let q = try owner.dir.mkdir(UUID().uuidString, exclusive: true)
                struct Released: Encodable { let phase = "leafReleased"; let directory, disposalDirectory: FileIdentity; let disposalName: String }
                let record = Released(directory: child.identity, disposalDirectory: q.identity, disposalName: q.name)
                try JSONEncoder().encode([child.name: record]).write(to: paths.metadataAnchor.url.appendingPathComponent("share"))
                try fm.removeItem(at: original); foreign = q.url.appendingPathComponent("foreign")
            } else {
                let moved = tmp.url.appendingPathComponent("saved")
                if layout == "replaced" {
                    try fm.moveItem(at: child.url, to: moved); try fm.createDirectory(at: child.url, withIntermediateDirectories: false)
                } else { try fm.moveItem(at: original, to: moved) }
                foreign = child.url.appendingPathComponent("foreign")
            }
            try Data([7]).write(to: foreign)
        }
        let paths = try tmp.paths()
        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }
        #expect(paths.hasUnsupportedMetadata); #expect(try Data(contentsOf: foreign) == Data([7]))
        if layout == "quarantine" {
            try fm.removeItem(at: foreign); try paths.verifyStagingEmpty(); #expect(!paths.hasUnsupportedMetadata)
        }
    }

    #if os(macOS)
    private func boundTombstone(_ tmp: TempDirectory, absentAllocation: Bool) throws -> (URL, URL) {
        let paths = try tmp.paths(), root = paths.staging.dir
        let child = try root.mkdir(UUID().uuidString, exclusive: true), q = try root.mkdir(UUID().uuidString, exclusive: true)
        let tomb = q.url.appendingPathComponent("tombstone"), share = paths.metadataAnchor.url.appendingPathComponent("share")
        try Data([42, 43, 44]).write(to: tomb)
        let id = try #require(try q.entry("tombstone"))
        let toJSON = { (id: FileIdentity) in try JSONSerialization.jsonObject(with: JSONEncoder().encode(id)) }
        var records: [String: [String: Any]] = [child.name: ["phase": "detaching", "zeroOnly": false, "leaf": try toJSON(id),
            "directory": try toJSON(child.identity), "disposalDirectory": try toJSON(q.identity), "disposalName": q.name]]
        if absentAllocation { records[UUID().uuidString] = ["phase": "allocated"] }
        try JSONSerialization.data(withJSONObject: records).write(to: share, options: .atomic)
        return (share, tomb)
    }

    @Test func batchInstallMismatchStopsSubsequentBoundTruncation() throws {
        let tmp = try TempDirectory(), (share, tomb) = try boundTombstone(tmp, absentAllocation: true)
        // Defer automatic recovery so the explicit retry is the pass under test.
        let paths = try StagingCoordinator.$metadataSyncOverride.withValue({ $0 == "share" ? EIO : nil }) { try tmp.paths() }
        let original = try paths.metadataAnchor.entry("share"), bytes = Data("replacement".utf8)
        StagingCoordinator.$canonicalReadOverride.withValue({ phase, name in
            if phase == .beforeOpen, name == "share", (try? paths.metadataAnchor.entry(name)) != original {
                do { try bytes.write(to: share, options: .atomic) } catch { Issue.record(error) }
            }
            return nil
        }) { #expect(throws: SsyncClientError.io) { try paths.staging.retryCleanup(requireEmpty: true) } }
        #expect(paths.hasUnsupportedMetadata); #expect(try Data(contentsOf: share) == bytes)
        var s = stat(); try #require(lstat(tomb.path, &s) == 0); #expect(s.st_size == 3 && s.st_nlink == 1)
        #expect(try Data(contentsOf: tomb) == Data([42, 43, 44]))
    }

    @Test func batchInstallMissingAcceptedJournalStopsSubsequentBoundTruncation() throws {
        let tmp = try TempDirectory(), (share, tomb) = try boundTombstone(tmp, absentAllocation: true)
        let records = try #require(try JSONSerialization.jsonObject(with: Data(contentsOf: share)) as? [String: [String: Any]])
        let absent = try #require(records.first { $0.value["phase"] as? String == "allocated" }?.key)
        let paths = try StagingCoordinator.$metadataSyncOverride.withValue({ $0 == "share" ? EIO : nil }) { try tmp.paths() }
        let saved = tmp.url.appendingPathComponent("saved"), fm = FileManager.default
        let reader = try FileHandle(forReadingFrom: tomb); defer { try? reader.close() }
        AnchoredDirectory.$entryStatOverride.withValue({ leaf in
            if leaf == absent {
                do { try FileManager.default.moveItem(at: share, to: saved) } catch { Issue.record(error) }
            }
            return nil
        }) { #expect(throws: SsyncClientError.io) { try paths.staging.retryCleanup(requireEmpty: true) } }
        #expect(paths.hasUnsupportedMetadata)
        var s = stat(); try #require(lstat(tomb.path, &s) == 0); #expect(s.st_size == 3 && s.st_nlink == 1)
        #expect(try Data(contentsOf: tomb) == Data([42, 43, 44]))
        try fm.moveItem(at: saved, to: share); try paths.staging.retryCleanup(requireEmpty: true)
        #expect(!paths.hasUnsupportedMetadata); #expect(try Data(contentsOf: share) == Data("{}".utf8))
        try #require(fstat(reader.fileDescriptor, &s) == 0); #expect(s.st_size == 0 && s.st_nlink == 0)
    }

    enum ForeignLayout: CaseIterable { case stageFile, liveStageFile, quarantineFile, stray }

    @Test(arguments: ForeignLayout.allCases) func foreignRemnantsAtBoundSlots(layout: ForeignLayout) throws {
        let tmp = try TempDirectory(), fm = FileManager.default, saved = tmp.url.appendingPathComponent("saved")
        let foreign: URL, displaced: URL, retained: VaultStoragePaths?
        if layout == .stageFile || layout == .liveStageFile {
            let paths = try tmp.paths(), owner = paths.staging
            let leaf = try owner.begin("payload", ticket: owner.ticket())
            try leaf.handle.write(contentsOf: Data([42]))
            displaced = leaf.parent.url
            foreign = displaced
            retained = layout == .liveStageFile ? paths : nil
        } else {
            let (_, tomb) = try boundTombstone(tmp, absentAllocation: false)
            let quarantine = tomb.deletingLastPathComponent()
            displaced = layout == .stray ? tomb : quarantine
            foreign = layout == .stray ? quarantine.appendingPathComponent("stray") : quarantine
            retained = nil
        }
        try fm.moveItem(at: displaced, to: saved); try Data([7]).write(to: foreign)
        let paths: VaultStoragePaths
        if let retained {
            paths = retained
            paths.staging.revoke()
        } else {
            paths = try tmp.paths()
        }
        #expect(throws: SsyncClientError.io) { try paths.staging.retryCleanup(requireEmpty: true) }
        #expect(paths.hasUnsupportedMetadata); #expect(try Data(contentsOf: foreign) == Data([7]))
        try fm.removeItem(at: foreign); try fm.moveItem(at: saved, to: displaced)
        try paths.staging.retryCleanup(requireEmpty: true); #expect(!paths.hasUnsupportedMetadata)
        #expect(try paths.staging.dir.entries().isEmpty)
    }

    @Test func liveRenamedLeafWithForeignReplacementScrubsOwnedAndFlagsObstruction() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), owner = paths.staging, fm = FileManager.default
        let leaf = try owner.begin("payload", ticket: owner.ticket())
        try leaf.handle.write(contentsOf: Data([42, 43, 44]))
        let original = leaf.parent.url.appendingPathComponent("payload")
        let renamed = leaf.parent.url.appendingPathComponent("renamed")
        let reader = try FileHandle(forReadingFrom: original); defer { try? reader.close() }
        try fm.moveItem(at: original, to: renamed)
        try Data([99, 88]).write(to: original)
        #expect(throws: SsyncClientError.io) { try owner.delete(original) }
        #expect(throws: SsyncClientError.io) { try owner.retryCleanup(requireEmpty: true) }
        #expect(paths.hasUnsupportedMetadata)
        #expect(try Data(contentsOf: original) == Data([99, 88]))
        var s = stat(); try #require(fstat(reader.fileDescriptor, &s) == 0); #expect(s.st_size == 0 && s.st_nlink == 0)
        try fm.removeItem(at: original)
        try owner.retryCleanup(requireEmpty: true)
        #expect(!paths.hasUnsupportedMetadata); #expect(try owner.dir.entries().isEmpty)
        #expect(try Data(contentsOf: paths.metadataAnchor.url.appendingPathComponent("share")) == Data("{}".utf8))
    }

    @Test func directDeleteOfReleasedExportRespectsMissingCanonicalAuthority() throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), owner = paths.exportStaging, fm = FileManager.default
        let leaf = try owner.begin("payload", ticket: owner.ticket())
        try leaf.handle.write(contentsOf: Data([42]))
        let staged = leaf.parent.url.appendingPathComponent("payload"), published = tmp.url.appendingPathComponent("published")
        try owner.willPublishByRename(leaf)
        try fm.moveItem(at: staged, to: published)
        try owner.didPublishByRename(leaf)
        let manifest = paths.metadataAnchor.url.appendingPathComponent("export"), saved = tmp.url.appendingPathComponent("saved-export")
        try fm.moveItem(at: manifest, to: saved)
        #expect(throws: SsyncClientError.io) { _ = try owner.ticket() }
        #expect(throws: SsyncClientError.io) { try owner.delete(staged) }
        #expect(fm.fileExists(atPath: leaf.parent.url.path))
        #expect(paths.hasUnsupportedMetadata); #expect(try Data(contentsOf: published) == Data([42]))
        try fm.moveItem(at: saved, to: manifest)
        try owner.retryCleanup(requireEmpty: true)
        #expect(!fm.fileExists(atPath: leaf.parent.url.path))
        #expect(!paths.hasUnsupportedMetadata); #expect(try Data(contentsOf: manifest) == Data("{}".utf8))
    }

    @Test func coldReattachSyncsMetadataDirectoryBeforeDestructiveCleanup() throws {
        let tmp = try TempDirectory(), (share, tomb) = try boundTombstone(tmp, absentAllocation: false)
        let paths = try StagingCoordinator.$metadataSyncOverride.withValue({ $0 == "share" ? EIO : nil }) {
            let paths = try tmp.paths(); #expect(throws: SsyncClientError.io) { try paths.staging.retryCleanup(requireEmpty: true) }
            var s = stat(); try #require(lstat(tomb.path, &s) == 0); #expect(s.st_size == 3 && s.st_nlink == 1)
            #expect(try Data(contentsOf: tomb) == Data([42, 43, 44])); return paths
        }
        try paths.staging.retryCleanup(requireEmpty: true); #expect(try Data(contentsOf: share) == Data("{}".utf8))
    }

    @Test func resizedWithForgedMtimeRejectsColdSnapshot() throws {
        let tmp = try TempDirectory(), metadata = try tmp.paths().metadataAnchor
        let share = metadata.url.appendingPathComponent("share")
        try Data("{}".utf8).write(to: share)
        let replacement = Data("{\"\(UUID().uuidString)\":{\"phase\":\"allocated\"}}".utf8)
        StagingCoordinator.$canonicalReadOverride.withValue({ phase, name in
            guard name == "share", phase == .afterOpenBeforeEOF else { return nil }
            do {
                var s = stat(); try #require(lstat(share.path, &s) == 0)
                let h = try FileHandle(forWritingTo: share); try h.write(contentsOf: replacement); try h.close()
                #expect(utimensat(metadata.fd, name, [s.st_atimespec, s.st_mtimespec], AT_SYMLINK_NOFOLLOW) == 0)
            } catch { Issue.record(error) }
            return nil
        }) { #expect(throws: SsyncClientError.io) { try tmp.paths() } }
        #expect(try Data(contentsOf: share) == replacement)
    }

    enum FinalReadChange: CaseIterable { case hardLink, sameInodeWrite, forgedMtimeWrite, benignCtimeBump }

    @Test(arguments: FinalReadChange.allCases)
    func sameInodeMutationAndLateHardLinkDuringFinalRead(change: FinalReadChange) throws {
        let hardLink = change == .hardLink
        let tmp = try TempDirectory(), share = try tmp.paths().metadataAnchor.url.appendingPathComponent("share")
        try Data("{}".utf8).write(to: share, options: .atomic)
        let paths = try tmp.paths(), link = tmp.url.appendingPathComponent("link"), reads = TestValue(0)
        try StagingCoordinator.$canonicalReadOverride.withValue({ phase, name in
            // Change bytes after the initial read for the forged-mtime case, so pread must detect it.
            let late = hardLink || change == .forgedMtimeWrite
            guard name == "share", phase == (late ? .beforeFinalSlotStat : .afterOpenBeforeEOF) else { return nil }
            reads.update { $0 += 1 }; guard reads.value == 2 else { return nil }
            do {
                switch change {
                case .hardLink: try FileManager.default.linkItem(at: share, to: link)
                case .benignCtimeBump:
                    #expect(setxattr(share.path, "user.ssync.test", "1", 1, 0, XATTR_NOFOLLOW) == 0)
                case .sameInodeWrite, .forgedMtimeWrite:
                    var s = stat(); try #require(lstat(share.path, &s) == 0)
                    let h = try FileHandle(forWritingTo: share); try h.write(contentsOf: Data("[]".utf8)); try h.close()
                    var mtime = s.st_mtimespec
                    if change == .sameInodeWrite { mtime.tv_sec += 1 }
                    #expect(utimensat(paths.metadataAnchor.fd, name, [s.st_atimespec, mtime], AT_SYMLINK_NOFOLLOW) == 0)
                }
            } catch { Issue.record(error) }
            return nil
        }) {
            if change == .benignCtimeBump { try paths.verifyStagingEmpty() }
            else { #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() } }
        }
        #expect(reads.value >= 2)
        #expect(paths.hasUnsupportedMetadata == hardLink)
        if change == .benignCtimeBump { #expect(try Data(contentsOf: share) == Data("{}".utf8)); return }
        #expect(throws: SsyncClientError.io) { try paths.verifyStagingEmpty() }; #expect(paths.hasUnsupportedMetadata)
        #expect(try Data(contentsOf: share) == Data((hardLink ? "{}" : "[]").utf8))
        if hardLink { var s = stat(); try #require(lstat(link.path, &s) == 0); #expect(s.st_nlink == 2) }
    }

    @Test func committedJournalShrinkUnblocksCapBlockedRecordDespiteCleanupError() throws {
        let tmp = try TempDirectory(), share: URL, reader: FileHandle, unbound: String, blockedQ: String
        do {
            let paths = try tmp.paths(), owner = paths.staging
            share = paths.metadataAnchor.url.appendingPathComponent("share")
            let keys = [UUID().uuidString, UUID().uuidString].sorted()
            unbound = keys[0]; blockedQ = UUID().uuidString
            var records: [String: [String: Any]] = [:]
            let toJSON = { (id: FileIdentity) in try JSONSerialization.jsonObject(with: JSONEncoder().encode(id)) }
            var handles: [FileHandle] = []
            for key in keys {
                let child = try owner.dir.mkdir(key, exclusive: true), qName = key == unbound ? UUID().uuidString : blockedQ
                let exposed = key == unbound ? "payload" : String(repeating: "x", count: 200)
                let url = child.url.appendingPathComponent(exposed); try Data([42]).write(to: url)
                handles.append(try FileHandle(forReadingFrom: url))
                let id = try #require(try child.entry(exposed))
                var r: [String: Any] = ["phase": "detaching", "zeroOnly": false, "directory": try toJSON(child.identity),
                                        "leaf": try toJSON(id), "exposedName": exposed, "disposalName": qName]
                if key != unbound {
                    let q = try owner.dir.mkdir(qName, exclusive: true); r["disposalDirectory"] = try toJSON(q.identity)
                    try FileManager.default.moveItem(at: url, to: q.url.appendingPathComponent("tombstone"))
                }
                records[key] = r
            }
            reader = handles[0]
            var data = try JSONSerialization.data(withJSONObject: records); data.removeLast()
            // Leave exactly one byte free. Fillers have absent stage directories and can never retire.
            let target = StagingCoordinator.maxManifestBytes - 1
            func filler(extra: Int = 0) -> Data {
                let name = String(repeating: "x", count: 1 + extra)
                return Data(#","\#(UUID().uuidString)":{"phase":"active","leaf":{"device":1,"inode":2},"directory":{"device":1,"inode":1},"exposedName":"\#(name)"}"#.utf8)
            }
            let stride = filler().count
            while data.count + 2 * stride + 1 <= target { data.append(filler()) }
            data.append(filler(extra: target - data.count - stride - 1)); data.append(125)
            try #require(data.count == target); try data.write(to: share)
        }
        let released = TestValue(false), blocked = TestValue(false)
        let paths = try DisposalStep.$observe.withValue({ if $0 == .released { released.update { $0 = true } } }) {
            try StagingCoordinator.$metadataSyncOverride.withValue({ $0 == "share" ? EIO : nil }) { try tmp.paths() }
        }
        AnchoredDirectory.$entryStatOverride.withValue({ name in
            if name == blockedQ && released.value { blocked.update { $0 = true }; return EIO }; return nil
        }) { #expect(throws: SsyncClientError.io) { try paths.staging.retryCleanup() } }
        #expect(blocked.value); #expect(!paths.hasUnsupportedMetadata)
        var st = stat(); try #require(fstat(reader.fileDescriptor, &st) == 0); #expect(st.st_size == 0 && st.st_nlink == 0)
        let remaining = try #require(try JSONSerialization.jsonObject(with: Data(contentsOf: share)) as? [String: Any])
        #expect(remaining[unbound] == nil); #expect(try paths.staging.dir.entry(unbound) == nil)
    }

    @Test func coldManifestReadDoesNotBlockUnrelatedLayoutAttach() throws {
        let a = try TempDirectory(), b = try TempDirectory(), existing = try b.paths()
        try Data("{}".utf8).write(to: a.paths().metadataAnchor.url.appendingPathComponent("share"))
        let paused = DispatchSemaphore(value: 0), resume = DispatchSemaphore(value: 0), group = DispatchGroup(), entered = TestValue(false)
        DispatchQueue.global().async(group: group) {
            StagingCoordinator.$canonicalReadOverride.withValue({ phase, name in
                if phase == .beforeOpen, name == "share", !entered.value {
                    entered.update { $0 = true }; paused.signal(); #expect(resume.wait(timeout: .now() + 10) == .success)
                }
                return nil
            }) { do { _ = try a.paths() } catch { Issue.record(error) } }
        }
        try #require(paused.wait(timeout: .now() + 10) == .success)
        #expect(VaultStoragePaths.workspace(forDataDir: existing.dataDir) === existing.exportWorkspace)
        _ = try b.paths(); resume.signal(); #expect(group.wait(timeout: .now() + 10) == .success)
    }
    #endif
}
