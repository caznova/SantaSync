import Darwin
import Foundation

public struct VaultStoragePaths: Sendable, Hashable {
    public let dataDir: URL
    public let cacheDir: URL
    public let shareStagingDir: URL
    public let exportStagingDir: URL
    let exportStaging: StagingCoordinator
    let metadataAnchor: AnchoredDirectory
    let dataAnchor: AnchoredDirectory
    let cacheAnchor: AnchoredDirectory
    let stagingAnchor: AnchoredDirectory
    let staging: StagingCoordinator
    /// Lets a session created from the existing protected-path API bind the actual
    /// pinned layout (including demo/custom vaults) rather than opening the live vault.
    final class ExportWorkspace: Sendable {
        let staging: StagingCoordinator, protected: [AnchoredDirectory]
        init(_ staging: StagingCoordinator, protected: [AnchoredDirectory]) { self.staging = staging; self.protected = protected }
    }
    private final class WeakWorkspace { weak var value: ExportWorkspace?; init(_ value: ExportWorkspace) { self.value = value } }
    let exportWorkspace: ExportWorkspace
    private static let layoutLock = NSLock()
    private static let workspaceLock = NSLock()
    nonisolated(unsafe) private static var workspaces: [String: WeakWorkspace] = [:]
    static func workspace(forDataDir url: URL) -> ExportWorkspace? {
        workspaceLock.withLock { workspaces[url.standardizedFileURL.path]?.value }
    }

    public init(applicationSupport: URL, temporary: URL, fileManager: FileManager = .default) throws {
        let root = applicationSupport.appendingPathComponent("sSync")
        try self.init(dataDir: root.appendingPathComponent("vault"), cacheDir: root.appendingPathComponent("vault-cache"), shareStagingDir: temporary.appendingPathComponent("ssync-share-staging"), fileManager: fileManager)
        try Self.protect(AnchoredDirectory.open(root))
    }
    // Production layouts derive the staging leaf from the trusted temporary directory.
    init(dataDir: URL, cacheDir: URL, shareStagingDir: URL, fileManager: FileManager = .default) throws {
        do {
            Self.layoutLock.lock(); defer { Self.layoutLock.unlock() }
            exportStagingDir = shareStagingDir.deletingLastPathComponent().appendingPathComponent("ssync-export-staging")
            let metadata = dataDir.deletingLastPathComponent().appendingPathComponent("staging-ownership")
            let plans = try [dataDir, cacheDir, shareStagingDir, exportStagingDir, metadata].map(AnchoredDirectory.inspect)
            for (i, a) in plans.enumerated() {
                for (j, b) in plans.enumerated() where i != j {
                    let sameBase = a.existing.identity == b.existing.identity
                    let prefix = b.missing.map { $0.lowercased() }.starts(with: a.missing.map { $0.lowercased() })
                    guard !(sameBase && prefix), !(a.missing.isEmpty && b.existing.containsAncestor(a.existing.identity)) else { throw SsyncClientError.destinationInsideVault }
                }
            }
            // A prefix shared by two plans may be one we just created. Any other EEXIST
            // means the layout changed after preflight: fail instead of adopting a foreign root.
            var created: [FileIdentity: [String: AnchoredDirectory]] = [:]
            let dirs = try plans.map { plan in
                try plan.missing.reduce(plan.existing) { parent, component in
                    if let own = created[parent.identity]?[component] { try own.verify(); return own }
                    let dir = try parent.mkdir(component, exclusive: true)
                    created[parent.identity, default: [:]][component] = dir
                    return dir
                }
            }
            for (i, a) in dirs.enumerated() {
                for (j, b) in dirs.enumerated() where i != j && a.containsAncestor(b.identity) { throw SsyncClientError.destinationInsideVault }
                try a.verify()
            }
            for dir in dirs {
                try Self.protect(dir)
            }
            // Retain Foundation's system-root spelling for path-based Rust and export clients.
            self.dataDir = dataDir; self.cacheDir = cacheDir; self.shareStagingDir = shareStagingDir
            dataAnchor = dirs[0]; cacheAnchor = dirs[1]
            stagingAnchor = dirs[2]
            metadataAnchor = dirs[4]
            staging = try StagingCoordinator.acquire(dirs[2], metadata: dirs[4], manifest: "share")
            exportStaging = try StagingCoordinator.acquire(dirs[3], metadata: dirs[4], manifest: "export")
        }
        try staging.ensureAttachedAndRecovered()
        try exportStaging.ensureAttachedAndRecovered()
        let dirs = [dataAnchor, cacheAnchor, stagingAnchor, exportStaging.dir, metadataAnchor]
        do {
            Self.workspaceLock.lock(); defer { Self.workspaceLock.unlock() }
            Self.workspaces = Self.workspaces.filter { $0.value.value != nil }
            let key = dataDir.standardizedFileURL.path
            if let live = Self.workspaces[key]?.value {
                guard live.protected.map(\.identity) == dirs.map(\.identity) else { throw SsyncClientError.io }
                exportWorkspace = live
            } else {
                exportWorkspace = ExportWorkspace(exportStaging, protected: dirs)
                Self.workspaces[key] = WeakWorkspace(exportWorkspace)
            }
        }
    }
    public static func isVerifiedLayoutObstruction(_ error: Error) -> Bool {
        if case SsyncClientError.destinationInsideVault = error { return true }; return false
    }
    private static func protect(_ dir: AnchoredDirectory) throws {
        try dir.verify()
        guard fchmodat(dir.fd, ".", 0o700, 0) == 0 else { throw SsyncClientError.io }
        try (dir.url as NSURL).setResourceValue(true, forKey: .isExcludedFromBackupKey)
        #if os(iOS)
        try FileManager.default.setAttributes([.protectionKey: FileProtectionType.complete], ofItemAtPath: dir.url.path)
        #if !targetEnvironment(simulator)
        guard try FileManager.default.attributesOfItem(atPath: dir.url.path)[.protectionKey] as? FileProtectionType == .complete else { throw SsyncClientError.io }
        #endif
        #endif
        guard try dir.url.resourceValues(forKeys: [.isExcludedFromBackupKey]).isExcludedFromBackup == true else { throw SsyncClientError.io }
        try dir.verify()
    }
    public static func standard(fileManager: FileManager = .default) throws -> VaultStoragePaths {
        let support = try fileManager.url(for: .applicationSupportDirectory, in: .userDomainMask, appropriateFor: nil, create: false)
        return try Self(applicationSupport: support, temporary: fileManager.temporaryDirectory, fileManager: fileManager)
    }
    public static func prepareStandard() async throws -> VaultStoragePaths {
        try await BlockingIO.cleanup.run { try standard() }
    }
    public static func forInstance(_ slotID: String, fileManager: FileManager = .default) throws -> VaultStoragePaths {
        guard VaultInstanceSlot.isValidSlotID(slotID) else { throw SsyncClientError.invalidArgument }
        if slotID == VaultInstanceSlot.defaultID {
            return try standard(fileManager: fileManager)
        }
        let support = try fileManager.url(for: .applicationSupportDirectory, in: .userDomainMask, appropriateFor: nil, create: false)
        let instanceSupport = support.appendingPathComponent("sSync-instances").appendingPathComponent(slotID)
        let instanceTemp = fileManager.temporaryDirectory.appendingPathComponent("ssync-instances").appendingPathComponent(slotID)
        return try Self(applicationSupport: instanceSupport, temporary: instanceTemp, fileManager: fileManager)
    }
    public static func prepareInstance(_ slotID: String) async throws -> VaultStoragePaths {
        try await BlockingIO.cleanup.run { try forInstance(slotID) }
    }
    /// Removes the isolated container directories (`sSync-instances/<slotID>` and `ssync-instances/<slotID>`)
    /// for a cancelled or forgotten non-default host instance slot after its handle has been evicted.
    public static func removeInstanceDirectories(
        _ slotID: String,
        applicationSupport: URL? = nil,
        temporary: URL? = nil
    ) async {
        guard VaultInstanceSlot.isValidSlotID(slotID), slotID != VaultInstanceSlot.defaultID else { return }
        _ = try? await BlockingIO.cleanup.run {
            let fm = FileManager.default
            if let support = applicationSupport ?? (try? fm.url(for: .applicationSupportDirectory, in: .userDomainMask, appropriateFor: nil, create: false)) {
                let instanceSupport = support.appendingPathComponent("sSync-instances").appendingPathComponent(slotID)
                try? fm.removeItem(at: instanceSupport)
            }
            let tempRoot = temporary ?? fm.temporaryDirectory
            let instanceTemp = tempRoot.appendingPathComponent("ssync-instances").appendingPathComponent(slotID)
            try? fm.removeItem(at: instanceTemp)
        }
    }
    public var hasUnsupportedMetadata: Bool { staging.hasUnsupportedMetadata || exportStaging.hasUnsupportedMetadata }
    public var hasAmbiguousExportPublishes: Bool { exportStaging.hasAmbiguousPublishes }
    /// After checking Files, acknowledge only interrupted renames whose pinned private directory is empty.
    public func acknowledgeAmbiguousPublishes() throws { try exportStaging.acknowledgeAmbiguousPublishes() }
    public func sweepExportStaging() throws { try exportStaging.invalidate() }
    func revokeStaging() { staging.revoke(); exportStaging.revoke() }
    func verifyStagingEmpty() throws {
        var firstError: Error?
        for owner in [staging, exportStaging] {
            do { try owner.retryCleanup(requireEmpty: true) }
            catch { if firstError == nil { firstError = error } }
        }
        do { try staging.verifyMetadataDirectoryClean(otherOwner: exportStaging) }
        catch { if firstError == nil { firstError = error } }
        if let firstError { throw firstError }
    }
    public func sweepShareStaging() throws { try staging.invalidate() }

    /// Fixed names owned by the native managed journal; the main file is removed last.
    static let managedJournalFiles = ["pending.db-wal", "pending.db-shm", "pending.db-journal", "pending.db"]
    static let managedJournalLeaf = "managed"
    /// Create (or adopt) the protected `dataDir/managed` journal directory, pinned by identity.
    func managedJournalAnchor() throws -> AnchoredDirectory {
        try dataAnchor.verify()
        let dir = try dataAnchor.mkdir(Self.managedJournalLeaf, exclusive: false)
        try Self.protect(dir)
        return dir
    }
    /// Remove the managed journal directory. Unknown entries are never deleted: they fail the erase.
    func removeManagedJournal() throws {
        try dataAnchor.verify()
        guard let entry = try dataAnchor.statEntry(Self.managedJournalLeaf) else { return }
        guard entry.isDirectory else { throw SsyncClientError.io }
        let dir = try dataAnchor.child(Self.managedJournalLeaf)
        guard dir.identity == entry.identity else { throw SsyncClientError.io }
        for name in Self.managedJournalFiles {
            guard let file = try dir.statEntry(name) else { continue }
            guard !file.isDirectory, try dir.remove(name, identity: file.identity) || dir.entry(name) == nil else { throw SsyncClientError.io }
        }
        guard try dir.entries().isEmpty else { throw SsyncClientError.io }
        try dataAnchor.remove(Self.managedJournalLeaf, identity: entry.identity, directory: true)
        guard try dataAnchor.entry(Self.managedJournalLeaf) == nil else { throw SsyncClientError.io }
    }
    public static func == (lhs: Self, rhs: Self) -> Bool { lhs.dataDir == rhs.dataDir && lhs.cacheDir == rhs.cacheDir && lhs.staging === rhs.staging }
    public func hash(into hasher: inout Hasher) { hasher.combine(dataDir); hasher.combine(cacheDir); hasher.combine(ObjectIdentifier(staging)) }
}

// The macOS recovery probe stops a real owner at these on-disk boundaries.
package enum DisposalStep: String, CaseIterable, Sendable {
    case manifestCandidateSynced, quarantineCreated, detaching, detached, sanitized, disposing, unlinked, released, removedDirectory
    #if os(macOS)
    @TaskLocal package static var observe: (@Sendable (DisposalStep) -> Void)?
    #endif
}

final class StagingCoordinator: @unchecked Sendable {
    #if os(macOS)
    @TaskLocal static var metadataStatOverride: (@Sendable (String) -> Int32?)?
    @TaskLocal static var metadataSyncOverride: (@Sendable (String) -> Int32?)?
    enum CanonicalReadPhase: Sendable { case beforeOpen, afterOpenBeforeEOF, beforeFinalSlotStat }
    @TaskLocal static var canonicalReadOverride: (@Sendable (CanonicalReadPhase, String) -> Int32?)?
    private let observe = DisposalStep.observe
    #endif
    private func checkpoint(_ step: DisposalStep) {
        #if os(macOS)
        observe?(step)
        #endif
    }
    private final class Weak { weak var value: StagingCoordinator?; init(_ value: StagingCoordinator) { self.value = value } }
    private static let registryLock = NSLock()
    private struct Key: Hashable { let metadata: FileIdentity; let manifest: String }
    nonisolated(unsafe) private static var registry: [Key: Weak] = [:]
    static func acquire(_ dir: AnchoredDirectory, metadata: AnchoredDirectory, manifest: String) throws -> StagingCoordinator {
        try registryLock.withLock {
            registry = registry.filter { $0.value.value != nil }
            let key = Key(metadata: metadata.identity, manifest: manifest)
            if let existing = registry[key]?.value {
                guard existing.dir.identity == dir.identity else { throw SsyncClientError.io }
                return existing
            }
            let owner = StagingCoordinator(dir, metadata: metadata, manifest: manifest)
            registry[key] = Weak(owner)
            return owner
        }
    }
    let dir: AnchoredDirectory
    // The epoch lock never encloses filesystem calls. Lock intent can revoke a writer even
    // when protected storage or a file provider is stalled on another queue.
    private let epochLock = NSLock(), lock = NSLock(), statusLock = NSLock()
    private var ambiguousCached = false
    private var unsupportedMetadataCached = false
    private var unownedStagingCached = false, missingAcceptedManifestCached = false
    private var manifestObstructed = false
    private var journalAuthFailed = false
    var hasUnsupportedMetadata: Bool { statusLock.withLock { unsupportedMetadataCached || unownedStagingCached || missingAcceptedManifestCached || recoveryCapObstructedCached } }
    private var epoch: UInt64 = 0
    private var generation: UInt64 { epochLock.withLock { epoch } }
    private var initialRecoveryAttempted = false
    private var recoveryCapObstructedCached = false
    private var foundUnownedInStage = false
    private var recovered: UInt64?
    private var active: [String: OwnedLeaf] = [:] { didSet { refreshStatus() } }
    private var pendingOwned: [OwnedLeaf] = [] { didSet { refreshStatus() } }
    // A concurrent sweep must not treat a rename in flight (or awaiting its durable
    // commit receipt) as an unpublished leaf. Only its publisher can resolve it live.
    private var publishing: Set<String> = [] { didSet { refreshStatus() } }
    private var pending = true
    enum StagePhase: String, Codable { case allocated, active, detaching, disposing, publishing, leafReleased }
    private struct Record: Codable {
        var phase: StagePhase
        var directory: FileIdentity?
        var leaf: FileIdentity?
        var disposalDirectory: FileIdentity?
        var disposalName: String?
        var exposedName: String?
        var zeroOnly: Bool?
        init(phase: StagePhase, directory: FileIdentity? = nil, leaf: FileIdentity? = nil,
             disposalDirectory: FileIdentity? = nil, disposalName: String? = nil,
             exposedName: String? = nil, zeroOnly: Bool? = nil) {
            self.phase = phase; self.directory = directory; self.leaf = leaf
            self.disposalDirectory = disposalDirectory; self.disposalName = disposalName
            self.exposedName = exposedName; self.zeroOnly = zeroOnly
        }
        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            directory = try c.decodeIfPresent(FileIdentity.self, forKey: .directory)
            leaf = try c.decodeIfPresent(FileIdentity.self, forKey: .leaf)
            disposalDirectory = try c.decodeIfPresent(FileIdentity.self, forKey: .disposalDirectory)
            disposalName = try c.decodeIfPresent(String.self, forKey: .disposalName)
            exposedName = try c.decodeIfPresent(String.self, forKey: .exposedName)
            if let exposedName { try AnchoredDirectory.validateLeaf(exposedName) }
            zeroOnly = try c.decodeIfPresent(Bool.self, forKey: .zeroOnly)
            // Older manifests recorded an identity pair, clearing leaf only upon release.
            phase = try c.contains(.phase) ? c.decode(StagePhase.self, forKey: .phase) : (leaf == nil ? .leafReleased : .active)
            guard phase == .allocated || directory != nil,
                  [.active, .detaching, .disposing, .publishing].contains(phase) == (leaf != nil),
                  disposalDirectory == nil || disposalName != nil,
                  disposalName == nil || phase == .detaching || disposalDirectory != nil,
                  phase != .detaching || disposalName != nil,
                  disposalName == nil || [.detaching, .disposing, .leafReleased].contains(phase) else { throw SsyncClientError.io }
        }
    }
    private let metadata: AnchoredDirectory, manifest: String
    private var records: [String: Record] = [:] { didSet { refreshStatus() } }
    static let maxAdmissionManifestBytes = 512 * 1024
    static let maxManifestBytes = 2 * 1024 * 1024
    private struct ManifestCapExceeded: Error {}
    private struct ManifestSnapshot: Equatable {
        let identity: FileIdentity
        let bytes: Data
    }
    private enum ManifestRead {
        case ok(ManifestSnapshot)
        case obstructed, absent
    }
    private struct PendingInstall {
        let snapshot: ManifestSnapshot
        let records: [String: Record]
    }
    private var pendingInstall: PendingInstall?
    private var acceptedManifest: ManifestSnapshot?
    private var manifestNeedsSync = false
    private init(_ dir: AnchoredDirectory, metadata: AnchoredDirectory, manifest: String) {
        self.dir = dir; self.metadata = metadata; self.manifest = manifest
    }
    private var attached = false, attachFailed = false
    private func attach() throws {
        let entries = try metadata.entries()
        let unsupported = entries.contains { classifyEntry($0) == .unsupported }
        statusLock.withLock { unsupportedMetadataCached = unsupported }
        let exact = entries.contains { $0.utf8.elementsEqual(manifest.utf8) }
        switch try manifestSlot(exact: exact) {
        case .regular: break
        case .absent: return
        case .obstructed: markManifestObstructed(); return
        }
        let snapshot: ManifestSnapshot
        switch try readCanonicalManifest(maxBytes: Self.maxManifestBytes) {
        case .ok(let read): snapshot = read
        case .absent: throw SsyncClientError.io
        case .obstructed: markManifestObstructed(); return
        }
        guard Self.hasUniqueJSONObjectKeys(in: snapshot.bytes) else { markManifestObstructed(); return }
        let decoded: [String: Record]
        do { decoded = try JSONDecoder().decode([String: Record].self, from: snapshot.bytes) }
        catch { markManifestObstructed(); return }
        let ownedNames = Array(decoded.keys) + decoded.values.compactMap(\.disposalName)
        guard Set(ownedNames).count == ownedNames.count,
              ownedNames.allSatisfy({ UUID(uuidString: $0)?.uuidString == $0 }) else {
            markManifestObstructed(); return
        }
        manifestNeedsSync = true
        acceptedManifest = snapshot
        records = decoded
        refreshStatus()
    }
    private static func sameTimespec(_ a: timespec, _ b: timespec) -> Bool {
        a.tv_sec == b.tv_sec && a.tv_nsec == b.tv_nsec
    }
    private func readCanonicalManifest(maxBytes: Int) throws -> ManifestRead {
        #if os(macOS)
        if let err = Self.canonicalReadOverride?(.beforeOpen, manifest) { errno = err; throw SsyncClientError.io }
        #endif
        let fd = openat(metadata.fd, manifest, O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC)
        guard fd >= 0 else { throw SsyncClientError.io }
        defer { close(fd) }
        var s = stat()
        guard fstat(fd, &s) == 0, s.st_mode & S_IFMT == S_IFREG else { throw SsyncClientError.io }
        guard s.st_nlink == 1 else { return .obstructed }
        let identity = FileIdentity(s)
        if s.st_size > Int64(maxBytes) { return .obstructed }
        #if os(macOS)
        if let err = Self.canonicalReadOverride?(.afterOpenBeforeEOF, manifest) { errno = err; throw SsyncClientError.io }
        #endif
        var data = Data(), buf = [UInt8](repeating: 0, count: 16 * 1024)
        data.reserveCapacity(min(max(Int(s.st_size), 0), maxBytes))
        while true {
            let toRead = min(buf.count, maxBytes + 1 - data.count)
            let n = Darwin.read(fd, &buf, toRead)
            if n < 0 && errno == EINTR { continue }
            guard n >= 0 else { throw SsyncClientError.io }
            if n == 0 { break }
            data.append(contentsOf: buf.prefix(n))
            if data.count > maxBytes { return .obstructed }
        }
        var bytesRechecked = false, baselineCtime = s.st_ctimespec
        while true {
            try metadata.verify()
            var post = stat()
            guard fstat(fd, &post) == 0, post.st_mode & S_IFMT == S_IFREG else { throw SsyncClientError.io }
            let exact = try hasExactEntry(manifest)
            #if os(macOS)
            if !bytesRechecked, let err = Self.canonicalReadOverride?(.beforeFinalSlotStat, manifest) { errno = err; throw SsyncClientError.io }
            #endif
            var slot = stat()
            guard fstatat(metadata.fd, manifest, &slot, AT_SYMLINK_NOFOLLOW) == 0 else {
                guard errno == ENOENT, !exact else { throw SsyncClientError.io }; return .absent
            }
            guard exact, slot.st_mode & S_IFMT == S_IFREG, FileIdentity(post) == identity, FileIdentity(slot) == identity,
                  post.st_nlink == 1, slot.st_nlink == 1 else { return .obstructed }
            guard s.st_size == Int64(data.count), post.st_size == Int64(data.count), slot.st_size == Int64(data.count),
                  Self.sameTimespec(post.st_mtimespec, s.st_mtimespec), Self.sameTimespec(slot.st_mtimespec, s.st_mtimespec) else { throw SsyncClientError.io }
            if !Self.sameTimespec(post.st_ctimespec, baselineCtime) || !Self.sameTimespec(slot.st_ctimespec, baselineCtime) {
                guard !bytesRechecked else { throw SsyncClientError.io }
                // APFS xattr updates can advance ctime alone. Pin ctime before re-reading bytes, then confirm the slot once more.
                var pre = stat()
                guard fstat(fd, &pre) == 0, pre.st_mode & S_IFMT == S_IFREG else { throw SsyncClientError.io }
                guard FileIdentity(pre) == identity, pre.st_nlink == 1 else { return .obstructed }
                baselineCtime = pre.st_ctimespec
                guard try Self.preadMatches(fd: fd, expected: data) else { throw SsyncClientError.io }
                bytesRechecked = true
                continue
            }
            return .ok(ManifestSnapshot(identity: identity, bytes: data))
        }
    }

    // Check keys before keyed decoding can coalesce them. Decode string tokens with
    // the same decoder as the records so escaped spellings compare identically.
    private static func hasUniqueJSONObjectKeys(in data: Data) -> Bool {
        let bytes = Array(data), decoder = JSONDecoder()
        var index = 0
        func peek() -> UInt8? { index < bytes.count ? bytes[index] : nil }
        func take(_ byte: UInt8) -> Bool {
            guard peek() == byte else { return false }; index += 1; return true
        }
        func whitespace() {
            while let b = peek(), b == 32 || b == 9 || b == 10 || b == 13 { index += 1 }
        }
        func string() -> String? {
            let start = index
            guard take(0x22) else { return nil }
            while let b = peek(), b >= 0x20 {
                index += 1
                if b == 0x22 { return try? decoder.decode(String.self, from: Data(bytes[start..<index])) }
                if b == 0x5c {
                    guard index < bytes.count else { return nil }; index += 1
                }
            }
            return nil
        }
        func digits() -> Bool {
            let start = index
            while let b = peek(), (48...57).contains(b) { index += 1 }
            return index > start
        }
        func number() -> Bool {
            _ = take(45) // minus
            guard take(48) || digits() else { return false }
            if take(46), !digits() { return false }
            if take(69) || take(101) {
                _ = take(43) || take(45)
                return digits()
            }
            return true
        }
        func value(depth: Int) -> Bool {
            guard depth <= 16 else { return false }
            whitespace()
            if take(123) { // object
                whitespace(); if take(125) { return true }
                var seen = Set<String>()
                repeat {
                    whitespace(); guard let key = string(), seen.insert(key).inserted else { return false }
                    whitespace(); guard take(58), value(depth: depth + 1) else { return false }
                    whitespace()
                } while take(44)
                return take(125)
            }
            if take(91) { // array
                whitespace(); if take(93) { return true }
                repeat {
                    guard value(depth: depth + 1) else { return false }; whitespace()
                } while take(44)
                return take(93)
            }
            if peek() == 0x22 { return string() != nil }
            for literal in ["true", "false", "null"] where bytes[index...].starts(with: literal.utf8) {
                index += literal.utf8.count; return true
            }
            return number()
        }
        whitespace(); guard peek() == 123, value(depth: 0) else { return false }
        whitespace(); return index == bytes.count
    }

    private var candidateName: String { manifest + ".tmp" }
    private func hasExactEntry(_ name: String) throws -> Bool {
        try metadata.entries().contains { $0.utf8.elementsEqual(name.utf8) }
    }
    private static func isCanonicalManifest(_ name: String) -> Bool {
        name.utf8.elementsEqual("share".utf8) || name.utf8.elementsEqual("export".utf8)
    }
    private enum EntryClassification { case compatible, unsupported, unverified }
    private func statMetadataEntry(_ name: String, _ out: inout stat) -> Int32 {
        #if os(macOS)
        if let err = Self.metadataStatOverride?(name) { errno = err; return -1 }
        #endif
        return fstatat(metadata.fd, name, &out, AT_SYMLINK_NOFOLLOW)
    }
    private func classifyEntry(_ name: String) -> EntryClassification {
        let candidate = name.utf8.elementsEqual("share.tmp".utf8) || name.utf8.elementsEqual("export.tmp".utf8)
        guard candidate || Self.isCanonicalManifest(name) else { return .unsupported }
        var s = stat()
        guard statMetadataEntry(name, &s) == 0 else { return .unverified }
        return (s.st_mode & S_IFMT != S_IFREG || s.st_nlink != 1) ? .unsupported : .compatible
    }

    private enum ManifestSlot { case absent, regular, obstructed }

    // Aliases, multiple links and non-regular files obstruct this owner.
    // Inconsistent lookups and stat failures remain retryable I/O errors.
    private func manifestSlot(exact: Bool) throws -> ManifestSlot {
        guard try metadata.entry(manifest) != nil else {
            guard !exact else { throw SsyncClientError.io }
            return .absent
        }
        guard exact else { return .obstructed }
        var s = stat()
        guard fstatat(metadata.fd, manifest, &s, AT_SYMLINK_NOFOLLOW) == 0 else { throw SsyncClientError.io }
        return s.st_mode & S_IFMT == S_IFREG && s.st_nlink == 1 ? .regular : .obstructed
    }

    private func markManifestObstructed() {
        statusLock.withLock { manifestObstructed = true; unsupportedMetadataCached = true }
    }

    private func checkCanonicalManifestUnobstructed() throws {
        journalAuthFailed = true
        try metadata.verify()
        guard try authenticateCanonical(exact: hasExactEntry(manifest)) == .verified else { throw SsyncClientError.io }
        journalAuthFailed = false
    }

    private func authenticateCanonical(exact: Bool) throws -> FinalState {
        guard !statusLock.withLock({ manifestObstructed }) else { return .obstructed }
        switch try canonicalSnapshot(exact: exact) {
        case .absent:
            statusLock.withLock { missingAcceptedManifestCached = acceptedManifest != nil }
            return acceptedManifest == nil ? .verified : .missingExpected
        case .ok(let snapshot) where snapshot == acceptedManifest:
            statusLock.withLock { missingAcceptedManifestCached = false }; return .verified
        default: markManifestObstructed(); return .obstructed
        }
    }

    private func canonicalSnapshot(exact: Bool) throws -> ManifestRead {
        switch try manifestSlot(exact: exact) {
        case .absent: return .absent
        case .obstructed: return .obstructed
        case .regular: return try readCanonicalManifest(maxBytes: Self.maxManifestBytes)
        }
    }

    private func confirmPendingInstall() throws {
        guard let pending = pendingInstall else { return }
        try metadata.verify()
        switch try canonicalSnapshot(exact: hasExactEntry(manifest)) {
        case .absent:
            statusLock.withLock { missingAcceptedManifestCached = true }; throw SsyncClientError.io
        case .ok(let installed) where installed == pending.snapshot:
            acceptedManifest = installed; records = pending.records; manifestNeedsSync = true; pendingInstall = nil
            statusLock.withLock { missingAcceptedManifestCached = false }
        default:
            pendingInstall = nil; markManifestObstructed(); throw SsyncClientError.io
        }
    }

    // The canonical manifest alone is authoritative. Discard an interrupted write
    // without decoding it, but never unlink a candidate still containing names.
    private func sanitizeAndRemoveCandidate() throws {
        try metadata.verify()
        let exact = try hasExactEntry(candidateName)
        guard let id = try metadata.entry(candidateName) else {
            guard !exact else { throw SsyncClientError.io }; return
        }
        // A case-insensitive lookup can resolve a different directory-entry spelling.
        guard exact else { throw SsyncClientError.io }
        let fd = openat(metadata.fd, candidateName, O_RDWR | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        guard fd >= 0 else { throw SsyncClientError.io }
        defer { close(fd) }
        try sanitizeAndRemoveCandidate(fd: fd, identity: id)
    }
    private func sanitizeAndRemoveCandidate(fd: Int32, identity: FileIdentity) throws {
        var s = stat()
        try metadata.verify()
        guard try hasExactEntry(candidateName), try metadata.entry(candidateName) == identity, fstat(fd, &s) == 0,
              s.st_mode & S_IFMT == S_IFREG, FileIdentity(s) == identity, s.st_nlink == 1 else { throw SsyncClientError.io }
        guard ftruncate(fd, 0) == 0, fsync(fd) == 0,
              fstat(fd, &s) == 0, s.st_size == 0, s.st_nlink == 1, FileIdentity(s) == identity else { throw SsyncClientError.io }
        guard try hasExactEntry(candidateName), try metadata.entry(candidateName) == identity,
              try metadata.remove(candidateName, identity: identity), fstat(fd, &s) == 0,
              s.st_nlink == 0, fsync(metadata.fd) == 0 else { throw SsyncClientError.io }
    }
    func verifyMetadataDirectoryClean(otherOwner: StagingCoordinator) throws {
        let owners = self === otherOwner ? [self] : [self, otherOwner].sorted { $0.manifest < $1.manifest }
        for owner in owners { owner.lock.lock() }
        defer { for owner in owners.reversed() { owner.lock.unlock() } }
        try metadata.verify()
        let entries = try metadata.entries()
        var nonCanonical = false, unsupported = false, unverified = false
        for name in entries {
            if !Self.isCanonicalManifest(name) { nonCanonical = true }
            switch classifyEntry(name) {
            case .compatible: break
            case .unsupported: unsupported = true
            case .unverified: unverified = true
            }
        }
        // Both owners cached this directory at attach. Refresh both from one scan,
        // without clearing either owner's latched refusal to use its manifest.
        let states = owners.map { $0.verifyCanonicalInFinalScan(entries: entries) }
        unverified = unverified || states.contains(.unverified)
        for owner in owners {
            owner.statusLock.withLock {
                owner.unsupportedMetadataCached = unsupported || owner.manifestObstructed || (unverified && owner.unsupportedMetadataCached)
            }
        }
        guard !nonCanonical, !unsupported, !unverified, states.allSatisfy({ $0 == .verified }) else { throw SsyncClientError.io }
    }
    private enum FinalState { case verified, dirty, obstructed, unverified, missingExpected }
    private func verifyCanonicalInFinalScan(entries: [String]) -> FinalState {
        do {
            try confirmPendingInstall()
            let state = try authenticateCanonical(exact: entries.contains { $0.utf8.elementsEqual(manifest.utf8) })
            guard state == .verified else { return state }
        } catch {
            if statusLock.withLock({ manifestObstructed }) { return .obstructed }
            if pendingInstall != nil && statusLock.withLock({ missingAcceptedManifestCached }) { return .missingExpected }
            return .unverified
        }
        return pendingInstall == nil && active.isEmpty && pendingOwned.isEmpty && records.isEmpty && !pending && !manifestNeedsSync ? .verified : .dirty
    }

    private func verifyCandidateForCommit(temp: OwnedLeaf, expected: Data) throws {
        try metadata.verify()
        let fd = temp.handle.fileDescriptor
        var s = stat()
        guard try hasExactEntry(candidateName), try metadata.entry(candidateName) == temp.identity,
              fstat(fd, &s) == 0, s.st_mode & S_IFMT == S_IFREG, FileIdentity(s) == temp.identity,
              s.st_nlink == 1, s.st_size == Int64(expected.count) else { throw SsyncClientError.io }
        guard try Self.preadMatches(fd: fd, expected: expected) else { throw SsyncClientError.io }
    }

    private static func preadMatches(fd: Int32, expected: Data) throws -> Bool {
        var actual = Data(), buffer = [UInt8](repeating: 0, count: 16 * 1024)
        while actual.count <= expected.count {
            let count = min(buffer.count, expected.count + 1 - actual.count)
            let n = Darwin.pread(fd, &buffer, count, off_t(actual.count))
            if n < 0 && errno == EINTR { continue }
            guard n >= 0 else { throw SsyncClientError.io }
            if n == 0 { break }
            actual.append(contentsOf: buffer.prefix(n))
        }
        return actual == expected
    }
    private func persist(_ updated: [String: Record], allowRecovery: Bool = false) throws {
        try confirmPendingInstall()
        try checkCanonicalManifestUnobstructed()
        try sanitizeAndRemoveCandidate()
        let encoded = try JSONEncoder().encode(updated)
        let limit = allowRecovery ? Self.maxManifestBytes : Self.maxAdmissionManifestBytes
        if encoded.count > limit { throw allowRecovery ? ManifestCapExceeded() : SsyncClientError.io }
        let temp = try OwnedLeaf(parent: metadata, name: candidateName)
        let url = metadata.url.appendingPathComponent(temp.name)
        var renamed = false
        defer { if !renamed { try? sanitizeAndRemoveCandidate(fd: temp.handle.fileDescriptor, identity: temp.identity) } }
        guard fchmod(temp.handle.fileDescriptor, 0o600) == 0 else { throw SsyncClientError.io }
        #if os(iOS)
        try FileManager.default.setAttributes([.protectionKey: FileProtectionType.complete], ofItemAtPath: url.path)
        #if !targetEnvironment(simulator)
        guard try FileManager.default.attributesOfItem(atPath: url.path)[.protectionKey] as? FileProtectionType == .complete else { throw SsyncClientError.io }
        #endif
        #endif
        try (url as NSURL).setResourceValue(true, forKey: .isExcludedFromBackupKey)
        guard try url.resourceValues(forKeys: [.isExcludedFromBackupKey]).isExcludedFromBackup == true else { throw SsyncClientError.io }
        try temp.handle.write(contentsOf: encoded); try temp.handle.synchronize()
        if updated.values.contains(where: { $0.exposedName != nil }) { checkpoint(.manifestCandidateSynced) }
        try checkCanonicalManifestUnobstructed()
        try verifyCandidateForCommit(temp: temp, expected: encoded)
        guard renameat(metadata.fd, temp.name, metadata.fd, manifest) == 0 else { throw SsyncClientError.io }
        renamed = true
        pendingInstall = PendingInstall(snapshot: ManifestSnapshot(identity: temp.identity, bytes: encoded), records: updated)
        try confirmPendingInstall()
        try confirmManifestSync()
    }
    private func confirmManifestSync() throws {
        // rename succeeded even if fsync failed. Keep the new state, but do not
        // advance a destructive transition on its authority until the sync succeeds.
        guard manifestNeedsSync else { return }
        #if os(macOS)
        if let err = Self.metadataSyncOverride?(manifest) { errno = err; throw SsyncClientError.io }
        #endif
        guard fsync(metadata.fd) == 0 else { throw SsyncClientError.io }; manifestNeedsSync = false
    }
    func ensureAttachedAndRecovered() throws {
        try lock.withLock {
            guard !attachFailed else { throw SsyncClientError.io }
            if !attached {
                do { try attach(); attached = true }
                catch {
                    attachFailed = true
                    Self.registryLock.withLock {
                        let key = Key(metadata: metadata.identity, manifest: manifest)
                        if Self.registry[key]?.value === self { Self.registry[key] = nil }
                    }
                    throw error
                }
            }
            guard !initialRecoveryAttempted else { return }
            initialRecoveryAttempted = true
            try? recoverLocked()
        }
    }
    private func requireAuthority() throws {
        guard !statusLock.withLock({ manifestObstructed || missingAcceptedManifestCached }), !journalAuthFailed, pendingInstall == nil else { throw SsyncClientError.io }
    }
    private func requireDisposalAuthority() throws {
        try requireAuthority()
        guard !manifestNeedsSync else { throw SsyncClientError.io }
    }
    private func recoverLocked(rescan: Bool = false) throws {
        try confirmPendingInstall()
        try confirmManifestSync()
        try sanitizeAndRemoveCandidate()
        try checkCanonicalManifestUnobstructed()
        let current = generation
        guard rescan || pending || recovered != current else { return }
        pending = true
        if recovered != current {
            pendingOwned.append(contentsOf: active.values)
            active.removeAll(); recovered = current
        }
        let tracked = Set(Array(active.keys) + pendingOwned.map { $0.parent.name })
        foundUnownedInStage = false
        var unresolved: Error?
        var hitCap = false, progressed = false
        let maxPasses = records.count + 2
        for _ in 0..<maxPasses {
            let startBytes = acceptedManifest?.bytes.count ?? 0
            var madeProgress = false
            unresolved = nil; hitCap = false
            func note(_ error: Error) {
                if error is ManifestCapExceeded { hitCap = true }
                if unresolved == nil { unresolved = error is ManifestCapExceeded ? SsyncClientError.io : error }
            }
            pendingOwned = pendingOwned.filter { leaf in
                do { try requireAuthority(); try removeOwned(leaf); madeProgress = true; return false }
                catch { note(error); return true }
            }
            try requireAuthority()
            try dir.verify()
            var updated = records
            for (name, record) in records where !tracked.contains(name) && record.disposalName == nil
                && (record.phase == .allocated || record.phase == .leafReleased) {
                do { if try dir.entry(name) == nil { updated[name] = nil } }
                catch { note(error) }
            }
            if updated.count != records.count {
                do { try persist(updated, allowRecovery: true); madeProgress = true }
                catch { note(error) }
            }
            try requireAuthority()
            try confirmManifestSync()
            func priority(_ record: Record) -> Int {
                record.disposalName != nil ? 0 : record.phase == .leafReleased ? 1 : record.phase == .allocated ? 2 : 3
            }
            let ordered = records.sorted { (priority($0.value), $0.key) < (priority($1.value), $1.key) }
            for (name, record) in ordered where !tracked.contains(name) {
                try requireAuthority()
                do { try recoverRecord(name, record); madeProgress = true }
                catch SsyncClientError.ambiguousExportPublication { unresolved = SsyncClientError.ambiguousExportPublication }
                catch { note(error) }
                try requireAuthority()
                try confirmManifestSync()
            }
            let shrank = (acceptedManifest?.bytes.count ?? 0) < startBytes
            progressed = madeProgress || shrank
            if !progressed || !hitCap { break }
        }
        statusLock.withLock { recoveryCapObstructedCached = hitCap && !progressed }
        // Unknown entries (including old UUID spellings) are not deletion authority.
        let owned = Set(records.keys).union(records.values.compactMap(\.disposalName))
        let stageEntries = try dir.entries()
        let hasUnowned = foundUnownedInStage || !Set(stageEntries).isSubset(of: owned)
        statusLock.withLock { unownedStagingCached = hasUnowned }
        if let unresolved { throw unresolved }
        guard pendingOwned.isEmpty, !hasUnowned,
              try metadata.entry(candidateName) == nil else { throw SsyncClientError.io }
        pending = false
    }
    private func removeOwned(_ leaf: OwnedLeaf) throws {
        try confirmPendingInstall()
        try confirmManifestSync()
        try requireDisposalAuthority()
        let key = leaf.parent.name
        guard let record = records[key] else { return } // already retired
        guard !publishing.contains(key), record.directory == leaf.parent.identity else { throw SsyncClientError.io }
        try dir.verify()
        let slot = try dir.statEntry(key)
        if let slot, !slot.isDirectory || slot.identity != leaf.parent.identity {
            foundUnownedInStage = true; throw SsyncClientError.io
        }
        if let expected = record.leaf {
            leaf.handle.stopWriting()
            let fd = leaf.handle.fileDescriptor
            var s = stat()
            guard expected == leaf.identity, fstat(fd, &s) == 0, FileIdentity(s) == expected else { throw SsyncClientError.io }
            if s.st_nlink == 0 && record.disposalName == nil {
                // Only a live descriptor can prove that an externally moved file was later unlinked.
                try recordReleased(key)
            } else {
                try leaf.parent.verify()
                let names = try leaf.parent.entries()
                var exposed: String?
                for entryName in names {
                    if let entryID = try leaf.parent.entry(entryName) {
                        if entryID == expected {
                            if exposed == nil { exposed = entryName }
                        } else {
                            foundUnownedInStage = true
                        }
                    }
                }
                try dispose(exposed, in: leaf.parent, liveFD: fd, identity: expected, record: record)
            }
        } else if slot != nil {
            try leaf.parent.verify()
            if try !leaf.parent.entries().isEmpty { foundUnownedInStage = true; throw SsyncClientError.io }
        }
        try removeChild(leaf.parent)
    }
    /// A reservation can own an empty directory, but only a bound identity can hold the leaf.
    private func prepareQuarantine(_ name: String?, in child: AnchoredDirectory, identity: FileIdentity, intent: inout Record) throws -> AnchoredDirectory {
        let reserved = intent.disposalName != nil
        if !reserved {
            // Old disposing records certify a zero-byte leaf. Never upgrade a nonempty
            // one (or an unfinished, unbound allocation) to truncation authority.
            let isZeroOnly = [.allocated, .disposing].contains(intent.phase)
            var s = stat()
            guard let name, fstatat(child.fd, name, &s, AT_SYMLINK_NOFOLLOW) == 0,
                  FileIdentity(s) == identity, s.st_mode & S_IFMT == S_IFREG, s.st_nlink == 1,
                  !isZeroOnly || s.st_size == 0 else { throw SsyncClientError.io }
            try child.verify()
            let qName = UUID().uuidString
            guard records[qName] == nil, !records.values.contains(where: { $0.disposalName == qName }),
                  try dir.entry(qName) == nil else { throw SsyncClientError.io }
            intent = Record(phase: .detaching, directory: child.identity, leaf: identity,
                            disposalName: qName, exposedName: name, zeroOnly: isZeroOnly)
            try store(intent, for: child.name, allowRecovery: true)
        }
        guard let key = intent.disposalName else { throw SsyncClientError.io }
        if let bound = intent.disposalDirectory {
            guard let slot = try dir.statEntry(key) else { throw SsyncClientError.io }
            guard slot.isDirectory, slot.identity == bound else { foundUnownedInStage = true; throw SsyncClientError.io }
            let quarantine = try dir.child(key)
            guard quarantine.identity == bound else { foundUnownedInStage = true; throw SsyncClientError.io }
            return quarantine
        }
        let quarantine: AnchoredDirectory
        if reserved, let slot = try dir.statEntry(key) {
            guard slot.isDirectory else { foundUnownedInStage = true; throw SsyncClientError.io }
            quarantine = try dir.child(key)
        } else {
            quarantine = try dir.mkdir(key, exclusive: true)
            checkpoint(.quarantineCreated)
        }
        try quarantine.verify()
        guard try quarantine.entries().isEmpty else { foundUnownedInStage = true; throw SsyncClientError.io }
        intent.disposalDirectory = quarantine.identity
        try store(intent, for: child.name, allowRecovery: true)
        return quarantine
    }
    /// The descriptor alone is not disposal authority: a published/moved inode can still be open.
    private func dispose(_ name: String?, in child: AnchoredDirectory, liveFD: Int32? = nil, identity: FileIdentity, record: Record) throws {
        try requireDisposalAuthority()
        let tomb = "tombstone"
        var intent = record
        let quarantine = try prepareQuarantine(name, in: child, identity: identity, intent: &intent)
        var detachedHere = false
        try quarantine.verify()
        if try quarantine.entries().contains(where: { $0 != tomb }) { foundUnownedInStage = true }
        if try quarantine.entry(tomb) == nil {
            var liveStat = stat()
            let unlinked = liveFD.map { fstat($0, &liveStat) == 0 && liveStat.st_nlink == 0 } ?? false
            if intent.phase == .disposing || unlinked {
                // Absence proves the interrupted unlink only inside the journalled
                // quarantine. A reappearing exposed link contradicts that receipt.
                if try !quarantine.entries().isEmpty { foundUnownedInStage = true; throw SsyncClientError.io }
                guard try !child.entries().contains(where: { try child.entry($0) == identity }) else { throw SsyncClientError.io }
                return try recordReleased(child.name)
            }
            // If cold recovery finds the identity in neither directory, retain intent.
            guard let name else { throw SsyncClientError.io }
            try child.verify()
            guard try child.entry(name) == identity else { throw SsyncClientError.io }
            if intent.exposedName?.utf8.elementsEqual(name.utf8) != true {
                intent.exposedName = name; try store(intent, for: child.name, allowRecovery: true)
            }
            if record.disposalDirectory == nil { checkpoint(.detaching) }
            // Keep the bound intent even if the source disappears during rename.
            try requireDisposalAuthority()
            guard renameatx_np(child.fd, name, quarantine.fd, tomb, UInt32(RENAME_EXCL)) == 0 else { throw SsyncClientError.io }
            detachedHere = true
            checkpoint(.detached)
        }
        guard let movedID = try quarantine.entry(tomb) else { throw SsyncClientError.io }
        if movedID != identity {
            foundUnownedInStage = true
            guard detachedHere else { throw SsyncClientError.io }
            try child.verify(); try quarantine.verify()
            if let restoreName = intent.exposedName ?? name, try child.entry(restoreName) == nil {
                try requireDisposalAuthority()
                _ = renameatx_np(quarantine.fd, tomb, child.fd, restoreName, UInt32(RENAME_EXCL))
            }
            throw SsyncClientError.io
        }
        // An older bound detaching receipt with no zeroOnly bit is ambiguous, not permission to truncate.
        let mode = intent.phase == .disposing || intent.zeroOnly != false ? O_RDONLY : O_RDWR
        let fd = liveFD ?? openat(quarantine.fd, tomb, mode | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        guard fd >= 0 else { throw SsyncClientError.io }
        defer { if liveFD == nil { close(fd) } }
        var s = stat()
        func verifyIsolated() throws {
            try quarantine.verify()
            guard try quarantine.entry(tomb) == identity, fstat(fd, &s) == 0,
                  s.st_mode & S_IFMT == S_IFREG, FileIdentity(s) == identity, s.st_nlink == 1 else { throw SsyncClientError.io }
        }
        try verifyIsolated()
        if intent.phase == .detaching {
            if intent.zeroOnly == false {
                try requireDisposalAuthority()
                guard ftruncate(fd, 0) == 0, fsync(fd) == 0 else { throw SsyncClientError.io }
                try verifyIsolated()
            }
            guard s.st_size == 0 else { throw SsyncClientError.io }
            checkpoint(.sanitized)
            intent.phase = .disposing; intent.exposedName = nil
            try store(intent, for: child.name, allowRecovery: true)
            checkpoint(.disposing)
        }
        try verifyIsolated()
        try requireDisposalAuthority()
        guard s.st_size == 0, try quarantine.remove(tomb, identity: identity),
              fstat(fd, &s) == 0, s.st_nlink == 0 else { throw SsyncClientError.io }
        checkpoint(.unlinked)
        try recordReleased(child.name)
    }
    private func recordReleased(_ key: String) throws {
        try confirmPendingInstall()
        guard let record = records[key] else { throw SsyncClientError.io }
        try store(Record(phase: .leafReleased, directory: record.directory,
                         disposalDirectory: record.disposalDirectory, disposalName: record.disposalName), for: key, allowRecovery: true)
        checkpoint(.released)
    }
    private func store(_ record: Record?, for key: String, allowRecovery: Bool = false) throws {
        try confirmPendingInstall()
        var updated = records; updated[key] = record; try persist(updated, allowRecovery: allowRecovery)
    }
    private func removeQuarantine(_ record: Record) throws {
        guard let key = record.disposalName else { return }
        guard let identity = record.disposalDirectory else { throw SsyncClientError.io }
        try requireDisposalAuthority()
        guard let slot = try dir.statEntry(key) else {
            guard record.phase == .leafReleased else { throw SsyncClientError.io }; return
        }
        guard slot.isDirectory, slot.identity == identity else { foundUnownedInStage = true; throw SsyncClientError.io }
        do { guard try dir.remove(key, identity: identity, directory: true) else { throw SsyncClientError.io } }
        catch {
            guard let post = try dir.statEntry(key) else { throw error }
            guard post.isDirectory, post.identity == identity else { foundUnownedInStage = true; throw SsyncClientError.io }
            let q = try dir.child(key)
            guard q.identity == identity else { foundUnownedInStage = true; throw SsyncClientError.io }
            if try !q.entries().isEmpty { foundUnownedInStage = true }
            throw error
        }
    }
    private func removeChild(_ child: AnchoredDirectory) throws {
        try confirmPendingInstall()
        try confirmManifestSync()
        try requireDisposalAuthority()
        if let record = records[child.name] { try removeQuarantine(record) }
        try requireDisposalAuthority()
        do {
            if try !dir.remove(child.name, identity: child.identity, directory: true) {
                if let slot = try dir.statEntry(child.name) {
                    if !slot.isDirectory || slot.identity != child.identity { foundUnownedInStage = true }
                    throw SsyncClientError.io
                }
                guard records[child.name]?.phase == .leafReleased else { throw SsyncClientError.io }
            }
        } catch {
            try child.verify()
            if try !child.entries().isEmpty { foundUnownedInStage = true }
            throw error
        }
        checkpoint(.removedDirectory)
        try store(nil, for: child.name, allowRecovery: true)
    }
    private func recoverRecord(_ name: String, _ record: Record) throws {
        guard let slot = try dir.statEntry(name) else {
            guard record.phase == .allocated || record.phase == .leafReleased else { throw SsyncClientError.io }
            try removeQuarantine(record)
            return try store(nil, for: name, allowRecovery: true)
        }
        guard slot.isDirectory, record.directory == nil || slot.identity == record.directory else { foundUnownedInStage = true; throw SsyncClientError.io }
        let child = try dir.child(name)
        guard record.directory == nil || child.identity == record.directory else { foundUnownedInStage = true; throw SsyncClientError.io }
        let names = try child.entries()
        if record.phase == .allocated && (names.count > 1 || (record.directory == nil && !names.isEmpty)) { foundUnownedInStage = true; throw SsyncClientError.io }
        if let leaf = record.leaf {
            for name in names { if let entry = try child.entry(name), entry != leaf { foundUnownedInStage = true } }
        }
        if record.phase == .leafReleased && !names.isEmpty { foundUnownedInStage = true; throw SsyncClientError.io }
        switch record.phase {
        case .allocated where names.isEmpty, .leafReleased: break
        case .publishing where names.isEmpty:
            throw SsyncClientError.ambiguousExportPublication
        case _ where record.disposalName != nil:
            guard let identity = record.leaf else { throw SsyncClientError.io }
            let exposed = try names.first { try child.entry($0) == identity }
            try dispose(exposed, in: child, identity: identity, record: record)
        case .disposing where names.isEmpty: try recordReleased(name) // Legacy, pre-quarantine journal.
        case .allocated, .active, .publishing, .disposing:
            guard record.directory != nil, record.phase != .disposing || names.count == 1 else { throw SsyncClientError.io }
            let leaf: String
            if record.phase == .allocated {
                guard names.count == 1, let only = names.first else { throw SsyncClientError.io }; leaf = only
            } else {
                guard let identity = record.leaf, let owned = try names.first(where: { try child.entry($0) == identity }) else { throw SsyncClientError.io }
                leaf = owned // A foreign blocker prevents rmdir, but not removal of our verified file.
            }
            guard let identity = try record.leaf ?? child.entry(leaf) else { throw SsyncClientError.io }
            try dispose(leaf, in: child, identity: identity, record: record)
        case .detaching: throw SsyncClientError.io // Missing isolation metadata.
        }
        try removeChild(child)
    }
    // Called under lock: live ownership must never become eligible for acknowledgement.
    private func isAmbiguousPublish(_ name: String, _ record: Record) -> Bool {
        record.phase == .publishing && active[name] == nil && !publishing.contains(name)
            && !pendingOwned.contains { $0.parent.name == name }
    }
    private func refreshStatus() {
        let ambiguous = records.contains { isAmbiguousPublish($0.key, $0.value) }
        statusLock.withLock { ambiguousCached = ambiguous }
    }
    var hasAmbiguousPublishes: Bool { statusLock.withLock { ambiguousCached } }
    private func withOwnerLock<T>(_ body: () throws -> T) throws -> T {
        do { return try lock.withLock(body) }
        catch is ManifestCapExceeded { throw SsyncClientError.io }
    }
    func acknowledgeAmbiguousPublishes() throws {
        try withOwnerLock {
            try confirmPendingInstall()
            try confirmManifestSync()
            try checkCanonicalManifestUnobstructed()
            try dir.verify()
            for (name, record) in records where isAmbiguousPublish(name, record) {
                try requireDisposalAuthority()
                let child = try dir.child(name)
                guard child.identity == record.directory, try child.entries().isEmpty else { throw SsyncClientError.io }
                try recordReleased(name); try removeChild(child)
            }
            try recoverLocked(rescan: true)
        }
    }
    private func allocate() throws -> AnchoredDirectory {
        let key = UUID().uuidString
        try store(Record(phase: .allocated), for: key)
        let child = try dir.mkdir(key, exclusive: true)
        try store(Record(phase: .allocated, directory: child.identity), for: key)
        return child
    }
    /// Only the private UUID name may be rolled back. After the move, absence is a
    /// complete allocation-cleanup receipt: this directory never held private bytes.
    func withEmptyDirectory<T>(_ publish: (AnchoredDirectory) throws -> T) throws -> T {
        try withOwnerLock {
            try recoverLocked()
            do {
                let child = try allocate()
                let result = try publish(child)
                try store(nil, for: child.name, allowRecovery: true)
                return result
            } catch { pending = true; try recoverLocked(); throw error }
        }
    }
    func retryCleanup(requireEmpty: Bool = false) throws {
        try withOwnerLock {
            try recoverLocked(rescan: requireEmpty)
            if requireEmpty && !active.isEmpty { throw SsyncClientError.io }
            guard recovered == generation else { throw CancellationError() }
        }
    }
    func ticket() throws -> UInt64 {
        try withOwnerLock {
            try recoverLocked(); try dir.verify()
            guard let recovered, recovered == generation else { throw CancellationError() }
            return recovered
        }
    }
    func begin(_ name: String, ticket: UInt64) throws -> OwnedLeaf {
        try withOwnerLock {
            guard generation == ticket else { throw CancellationError() }
            guard !pending, recovered == ticket else { throw SsyncClientError.io }
            try dir.verify()
            do {
                let child = try allocate()
                let leaf = try OwnedLeaf(parent: child, name: name)
                try store(Record(phase: .active, directory: child.identity, leaf: leaf.identity), for: child.name)
                active[child.name] = leaf; return leaf
            } catch { pending = true; throw error }
        }
    }
    func finish(_ leaf: OwnedLeaf, ticket: UInt64) throws -> URL {
        try withOwnerLock {
            guard generation == ticket, active[leaf.parent.name] === leaf else { throw CancellationError() }
            try leaf.parent.verify(); guard try leaf.parent.entry(leaf.name) == leaf.identity else { throw SsyncClientError.io }
            return leaf.parent.url.appendingPathComponent(leaf.name)
        }
    }
    func delete(_ url: URL) throws {
        try withOwnerLock {
            let key = url.deletingLastPathComponent().lastPathComponent
            guard let leaf = active[key] else {
                if pendingOwned.contains(where: { $0.parent.name == key }) { try recoverLocked() }
                return
            }
            guard url.path == leaf.parent.url.appendingPathComponent(leaf.name).path else { return }
            active[key] = nil
            do {
                try confirmPendingInstall()
                try confirmManifestSync()
                try checkCanonicalManifestUnobstructed()
                try removeOwned(leaf)
            } catch { pendingOwned.append(leaf); pending = true; throw error }
        }
    }
    func willPublishByRename(_ leaf: OwnedLeaf) throws {
        try withOwnerLock {
            guard active[leaf.parent.name] === leaf else { throw CancellationError() }
            try store(Record(phase: .publishing, directory: leaf.parent.identity, leaf: leaf.identity), for: leaf.parent.name)
            publishing.insert(leaf.parent.name)
        }
    }
    func cancelPublishByRename(_ leaf: OwnedLeaf) throws {
        try withOwnerLock {
            publishing.remove(leaf.parent.name) // a failed syscall did not transfer ownership
            guard try leaf.parent.entry(leaf.name) == leaf.identity else { throw SsyncClientError.io }
            try store(Record(phase: .active, directory: leaf.parent.identity, leaf: leaf.identity), for: leaf.parent.name)
        }
    }
    // The same-volume rename transferred the inode to the user. Never unlink it.
    func didPublishByRename(_ leaf: OwnedLeaf) throws {
        try withOwnerLock {
            guard active[leaf.parent.name] === leaf || pendingOwned.contains(where: { $0 === leaf }) else { throw SsyncClientError.io }
            try recordReleased(leaf.parent.name); publishing.remove(leaf.parent.name)
        }
    }
    func revoke() { epochLock.withLock { epoch &+= 1 } }
    func invalidate() throws { revoke(); try retryCleanup() }
}
