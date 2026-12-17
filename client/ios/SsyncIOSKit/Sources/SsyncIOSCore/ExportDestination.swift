import Darwin
import Foundation

struct TransferPermit: Sendable {
    let token: VaultCancellationToken
    let lease: SessionLease?
    var parent: VaultCancellationToken? = nil
    var isCancelled: Bool { token.isCancelled() || parent?.isCancelled() == true }
    func check() throws {
        try lease?.check()
        if isCancelled { throw CancellationError() }
    }
}

/// Directory authority taken synchronously at selection. Retain it through the final cleanup receipt.
public final class SelectedExportDirectory: @unchecked Sendable {
    let url: URL, identity: FileIdentity
    private let handle: FileHandle, releaseScope: (@Sendable () -> Void)?
    private init(_ url: URL, _ handle: FileHandle, _ identity: FileIdentity, _ release: (@Sendable () -> Void)?) {
        self.url = url; self.handle = handle; self.identity = identity; releaseScope = release
    }
    public static func open(url: URL, releaseScope: (@Sendable () -> Void)? = nil) throws -> SelectedExportDirectory {
        var release = releaseScope
        if release == nil, url.startAccessingSecurityScopedResource() { release = { url.stopAccessingSecurityScopedResource() } }
        do {
            guard url.isFileURL else { throw SsyncClientError.invalidArgument }
            return try url.withUnsafeFileSystemRepresentation { path in
                guard let path else { throw SsyncClientError.io }
                let fd = Darwin.open(path, O_SEARCH | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
                guard fd >= 0 else { throw SsyncClientError.io }
                let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
                var pinned = stat(), current = stat()
                guard fstat(fd, &pinned) == 0, pinned.st_mode & S_IFMT == S_IFDIR,
                      lstat(path, &current) == 0, current.st_mode & S_IFMT == S_IFDIR,
                      FileIdentity(current) == FileIdentity(pinned) else { throw SsyncClientError.exportDestinationChanged }
                return SelectedExportDirectory(url, handle, FileIdentity(pinned), release)
            }
        } catch { release?(); throw error }
    }
    func verifyPinned() throws {
        var s = stat()
        guard fstat(handle.fileDescriptor, &s) == 0, FileIdentity(s) == identity else { throw SsyncClientError.exportDestinationChanged }
    }
    deinit { releaseScope?() }
}

private func coordinated<T>(_ directory: AnchoredDirectory, _ body: () throws -> T) throws -> T {
    var coordinationError: NSError?, result: Result<T, Error>?
    NSFileCoordinator().coordinate(writingItemAt: directory.url, options: [], error: &coordinationError) { location in
        result = Result {
            guard try AnchoredDirectory.open(location).identity == directory.identity else { throw SsyncClientError.exportDestinationChanged }
            return try body()
        }
    }
    guard let result else { throw coordinationError ?? SsyncClientError.io as NSError }; return try result.get()
}

struct ExportDirectory: Sendable {
    struct Hooks: Sendable {
        var simulateEXDEV = false
        var afterRename: (@Sendable () -> Void)?
    }
    let directory: AnchoredDirectory
    private let protected: [AnchoredDirectory]
    let staging: StagingCoordinator
    private let hooks: Hooks
    init(selection: SelectedExportDirectory, excluding paths: [URL], workspace: VaultStoragePaths.ExportWorkspace, hooks: Hooks = Hooks()) throws {
        self.hooks = hooks; staging = workspace.staging
        protected = try workspace.protected + paths.map(AnchoredDirectory.open)
        let anchored: (existing: AnchoredDirectory, missing: [String])
        do { anchored = try AnchoredDirectory.inspect(selection.url) } catch { throw SsyncClientError.exportDestinationChanged }
        try selection.verifyPinned()
        guard anchored.missing.isEmpty, anchored.existing.identity == selection.identity else { throw SsyncClientError.exportDestinationChanged }
        directory = anchored.existing; try verify()
    }
    init(root: URL, excluding paths: [URL], workspace: VaultStoragePaths.ExportWorkspace) throws {
        try self.init(selection: .open(url: root), excluding: paths, workspace: workspace)
    }
    private init(child: AnchoredDirectory, parent: Self) {
        directory = child; protected = parent.protected; staging = parent.staging; hooks = parent.hooks
    }
    func verify() throws {
        try directory.verify()
        for root in protected {
            try root.verify()
            guard !directory.containsAncestor(root.identity), !root.containsAncestor(directory.identity) else {
                throw SsyncClientError.destinationInsideVault
            }
        }
    }
    private func renameExclusive(_ parent: AnchoredDirectory, _ source: String, _ leaf: String) throws {
        if hooks.simulateEXDEV { throw SsyncClientError.crossVolumeExportUnsupported }
        if renameatx_np(parent.fd, source, directory.fd, leaf, UInt32(RENAME_EXCL)) != 0 {
            let code = errno
            if code == EXDEV { throw SsyncClientError.crossVolumeExportUnsupported }
            throw POSIXError(POSIXErrorCode(rawValue: code) ?? .EIO)
        }
    }
    func createFolder(_ name: String, permit: TransferPermit, onCommitted: (Self) -> Void) throws -> Self {
        guard staging.dir.identity.device == directory.identity.device else { throw SsyncClientError.crossVolumeExportUnsupported }
        return try coordinated(directory) {
            try staging.withEmptyDirectory { child in
                try unique(name) { leaf in
                    try verify(); try child.verify()
                    let rebound = try child.rebound(to: directory, name: leaf)
                    try permit.check(); try renameExclusive(staging.dir, child.name, leaf)
                    let result = Self(child: rebound, parent: self); onCommitted(result); return result
                }
            }
        }
    }
    /// Returns location uncertainty, not commit status. No throwing operation after commit escapes this method.
    func publish(_ partial: OwnedLeaf, as name: String, permit: TransferPermit, onCommitted: () -> Void) throws -> Bool {
        guard partial.identity.device == directory.identity.device else { throw SsyncClientError.crossVolumeExportUnsupported }
        return try coordinated(directory) {
            try unique(name) { leaf in
                try verify(); try partial.parent.verify(); try permit.check()
                guard partial.parent.parent?.identity == staging.dir.identity, try partial.parent.entry(partial.name) == partial.identity else { throw SsyncClientError.io }
                try staging.willPublishByRename(partial)
                do { try permit.check(); try renameExclusive(partial.parent, partial.name, leaf) }
                catch { try staging.cancelPublishByRename(partial); throw error }
                onCommitted()
                hooks.afterRename?()
                do { try verify(); return try directory.entry(leaf) != partial.identity } catch { return true }
            }
        }
    }
    private func unique<T>(_ raw: String, _ attempt: (String) throws -> T) throws -> T {
        let name = try NameValidator.exportLeaf(raw)
        var n = 1
        while true {
            do { return try attempt(n == 1 ? name : NameValidator.collisionCandidate(name, index: n, maxUTF8Bytes: 255)) }
            catch let error as POSIXError where error.code == .EEXIST { n += 1 }
        }
    }
}

struct ExportCleanupError: Error {
    static let message = "Export cleanup unconfirmed. Retry cleanup before exporting again."
}

/// Only private stages have rollback authority. Published provider directories are never removed by name.
final class ExportDirectoryJournal: @unchecked Sendable {
    @MainActor var needsFinalRollback = false
    let id = UUID(), token = VaultCancellationToken()
    private let lock = NSLock(), selection: SelectedExportDirectory
    private var folders: [String: ExportDirectory] = [:] // keyed by vault id, not collision-suffixed name
    private struct Stage { let owner: StagingCoordinator; let leaf: OwnedLeaf; var renamed = false }
    struct Receipt: Sendable { let published: Bool; let locationUncertain: Bool; let cleanupPending: Bool }
    private var stages: [UUID: Stage] = [:]
    init(selection: SelectedExportDirectory) { self.selection = selection }

    private func resolve(_ path: [ExportDiscovery.Segment], root: ExportDirectory, permit: TransferPermit) throws -> ExportDirectory {
        try path.reduce(root) { parent, segment in
            if let child = folders[segment.id] { try child.verify(); return child }
            let child = try parent.createFolder(segment.name, permit: permit) { folders[segment.id] = $0 }
            try child.verify(); return child
        }
    }
    func exportEmptyFolder(_ path: [ExportDiscovery.Segment], root: ExportDirectory, permit: TransferPermit) throws {
        try lock.withLock { try reportingNewFolders { try permit.check(); _ = try resolve(path, root: root, permit: permit) } }
    }
    private func reportingNewFolders<T>(_ publish: () throws -> T) throws -> T {
        let before = folders.count
        do { return try publish() }
        catch where folders.count > before { throw SsyncClientError.exportFolderOnly }
    }
    func begin(_ id: UUID, in target: ExportDirectory, permit: TransferPermit) throws -> OwnedLeaf {
        try lock.withLock {
            try target.verify(); try permit.check()
            let owner = target.staging
            let pin = try owner.begin("payload.ssync-part", ticket: owner.ticket())
            stages[id] = Stage(owner: owner, leaf: pin); return pin
        }
    }
    func publish(_ id: UUID, pin: OwnedLeaf, as name: String, path: [ExportDiscovery.Segment], root: ExportDirectory, permit: TransferPermit) throws -> Receipt {
        try permit.check(); try pin.handle.synchronize()
        return try lock.withLock {
            guard stages[id]?.leaf === pin else { throw CancellationError() }
            let uncertain = try reportingNewFolders {
                let target = try resolve(path, root: root, permit: permit)
                return try target.publish(pin, as: name, permit: permit) {
                    stages[id]?.renamed = true
                    // Persist release immediately. On a storage fault retain the live rename
                    // receipt; removeStage retries it without ever rolling back the public inode.
                    if (try? target.staging.didPublishByRename(pin)) != nil { stages[id]?.renamed = false }
                }
            }
            do { try removeStage(id); return Receipt(published: true, locationUncertain: uncertain, cleanupPending: false) }
            catch { return Receipt(published: true, locationUncertain: uncertain, cleanupPending: true) }
        }
    }
    private func removeStage(_ id: UUID) throws {
        guard let stage = stages[id] else { return }
        if stage.renamed { try stage.owner.didPublishByRename(stage.leaf); stages[id]?.renamed = false }
        try stage.owner.delete(stage.leaf.parent.url.appendingPathComponent(stage.leaf.name))
        stages[id] = nil
    }
    func removePartial(_ id: UUID) throws { try lock.withLock { try removeStage(id) } }
    func rollback() throws {
        try lock.withLock {
            var failed = false
            for id in Array(stages.keys) { do { try removeStage(id) } catch { failed = true } }
            if failed { throw ExportCleanupError() }
        }
    }
}
