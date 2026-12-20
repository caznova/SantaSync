@preconcurrency import FileProvider
import Foundation
import SsyncIOSCore
import UniformTypeIdentifiers

private struct UncheckedIOSBox<T>: @unchecked Sendable {
    let value: T
}

/// File-backed `VaultByteSource` streaming coordinator-provided file URLs directly into `VaultClient.uploadStream`
/// without loading multi-MiB files into RAM at once.
public final class FileProviderURLByteSource: VaultByteSource, @unchecked Sendable {
    private let lock = NSLock()
    private let handle: FileHandle
    private let totalLength: UInt64

    public init(url: URL) throws {
        let accessed = url.startAccessingSecurityScopedResource()
        defer { if accessed { url.stopAccessingSecurityScopedResource() } }
        let attrs = try FileManager.default.attributesOfItem(atPath: url.path)
        self.totalLength = (attrs[.size] as? NSNumber)?.uint64Value ?? 0
        self.handle = try FileHandle(forReadingFrom: url)
    }

    deinit {
        try? handle.close()
    }

    public func len() throws -> UInt64 {
        totalLength
    }

    public func read(offset: UInt64, len: UInt32) throws -> Data {
        try lock.withLock {
            guard offset < totalLength, len > 0 else { return Data() }
            try handle.seek(toOffset: offset)
            let want = Int(min(UInt64(len), totalLength - offset))
            return try handle.read(upToCount: want) ?? Data()
        }
    }
}

/// Maps `SsyncClientError` onto `NSFileProviderError` so iOS `Files.app` displays the unlock prompt
/// (`.notAuthenticated`) when the vault is locked and handles collisions/missing items natively.
public func mapIOSFileProviderError(_ error: any Error, itemIdentifier: NSFileProviderItemIdentifier? = nil) -> NSError {
    if let ns = error as NSError?, ns.domain == NSFileProviderErrorDomain {
        return ns
    }
    if error is CancellationError {
        return NSError(domain: NSCocoaErrorDomain, code: NSUserCancelledError)
    }
    if let ce = error as? SsyncClientError {
        switch ce {
        case .locked, .notConfigured, .unauthorized, .wrongPassword:
            return NSFileProviderError(.notAuthenticated) as NSError
        case .notFound, .missingFile:
            if let itemIdentifier {
                return NSError.fileProviderErrorForNonExistentItem(withIdentifier: itemIdentifier)
            }
            return NSFileProviderError(.noSuchItem) as NSError
        case .conflict, .nameExists:
            return NSFileProviderError(.filenameCollision) as NSError
        case .noSpace:
            return NSFileProviderError(.insufficientQuota) as NSError
        case .network, .rateLimited, .uploadBusy, .policyBlocked:
            return NSFileProviderError(.serverUnreachable) as NSError
        default:
            return NSFileProviderError(.cannotSynchronize) as NSError
        }
    }
    return NSFileProviderError(.cannotSynchronize) as NSError
}

/// `NSFileProviderItem` representation of an iOS `VaultNode`.
public final class SsyncIOSFileProviderItem: NSObject, NSFileProviderItem, @unchecked Sendable {
    public let node: VaultNode
    public let inTrashContainer: Bool

    public init(node: VaultNode, inTrashContainer: Bool = false) {
        self.node = node
        self.inTrashContainer = inTrashContainer
    }

    public static func rootItem() -> SsyncIOSFileProviderItem {
        SsyncIOSFileProviderItem(
            node: VaultNode(
                id: VaultNode.rootID,
                parentID: VaultNode.rootID,
                name: "",
                displayName: "sSync",
                kind: .dir,
                size: 0,
                mtimeMs: Int64(Date().timeIntervalSince1970 * 1000)
            )
        )
    }

    public var itemIdentifier: NSFileProviderItemIdentifier {
        node.id == VaultNode.rootID ? .rootContainer : NSFileProviderItemIdentifier(node.id)
    }

    public var parentItemIdentifier: NSFileProviderItemIdentifier {
        if node.id == VaultNode.rootID { return .rootContainer }
        if inTrashContainer { return .trashContainer }
        if node.parentID == VaultNode.rootID || node.parentID.isEmpty { return .rootContainer }
        return NSFileProviderItemIdentifier(node.parentID)
    }

    public var filename: String {
        node.id == VaultNode.rootID ? "sSync" : node.displayName
    }

    public var contentType: UTType {
        if node.kind == .dir { return .folder }
        if !node.mime.isEmpty, let byMime = UTType(mimeType: node.mime) { return byMime }
        let ext = (node.displayName as NSString).pathExtension
        if !ext.isEmpty, let byExt = UTType(filenameExtension: ext) { return byExt }
        return .data
    }

    public var documentSize: NSNumber? {
        node.kind == .dir ? nil : NSNumber(value: node.size)
    }

    public var contentModificationDate: Date? {
        node.mtimeMs > 0 ? Date(timeIntervalSince1970: Double(node.mtimeMs) / 1000.0) : nil
    }

    public var creationDate: Date? {
        let ts = node.takenAtMs > 0 ? node.takenAtMs : node.mtimeMs
        return ts > 0 ? Date(timeIntervalSince1970: Double(ts) / 1000.0) : nil
    }

    public var capabilities: NSFileProviderItemCapabilities {
        if node.id == VaultNode.rootID {
            return [.allowsReading, .allowsContentEnumerating, .allowsAddingSubItems]
        }
        if node.kind == .dir {
            return [
                .allowsReading, .allowsContentEnumerating, .allowsAddingSubItems,
                .allowsRenaming, .allowsReparenting, .allowsTrashing, .allowsDeleting,
            ]
        }
        return [
            .allowsReading, .allowsWriting, .allowsRenaming,
            .allowsReparenting, .allowsTrashing, .allowsDeleting,
        ]
    }

    public var itemVersion: NSFileProviderItemVersion {
        let contentTag = Data("\(node.id):\(node.size):\(node.mtimeMs)".utf8)
        let metaTag = Data("\(node.parentID):\(node.displayName):\(inTrashContainer):\(node.mtimeMs)".utf8)
        return NSFileProviderItemVersion(contentVersion: contentTag, metadataVersion: metaTag)
    }
}

/// Paginated `NSFileProviderEnumerator` for iOS `Files.app`.
public final class SsyncIOSFileProviderEnumerator: NSObject, NSFileProviderEnumerator, @unchecked Sendable {
    private let containerIdentifier: NSFileProviderItemIdentifier
    private let clientProvider: @Sendable () async throws -> any VaultClient
    private let pageSize: UInt32

    public init(
        containerIdentifier: NSFileProviderItemIdentifier,
        clientProvider: @escaping @Sendable () async throws -> any VaultClient,
        pageSize: UInt32 = 200
    ) {
        self.containerIdentifier = containerIdentifier
        self.clientProvider = clientProvider
        self.pageSize = max(1, pageSize)
    }

    public func invalidate() {}

    public func enumerateItems(
        for observer: any NSFileProviderEnumerationObserver,
        startingAt page: NSFileProviderPage
    ) {
        let offset = Self.decodeOffset(page)
        let container = containerIdentifier
        let provider = self.clientProvider
        let limit = self.pageSize
        let obs = UncheckedIOSBox(value: observer)
        Task {
            do {
                let client = try await provider()
                guard await client.state() == .unlocked else {
                    throw SsyncClientError.locked
                }
                if container == .trashContainer {
                    let trashed = try await client.listTrash(offset: offset, limit: limit)
                    obs.value.didEnumerate(trashed.map { SsyncIOSFileProviderItem(node: $0.node, inTrashContainer: true) })
                    if UInt32(trashed.count) == limit {
                        obs.value.finishEnumerating(upTo: Self.encodeOffset(offset + limit))
                    } else {
                        obs.value.finishEnumerating(upTo: nil)
                    }
                    return
                }
                let parentID = (container == .rootContainer || container == .workingSet)
                    ? VaultNode.rootID
                    : container.rawValue
                let children = try await client.listChildren(
                    parentId: parentID, sort: .name, descending: false, offset: offset, limit: limit)
                obs.value.didEnumerate(children.map { SsyncIOSFileProviderItem(node: $0, inTrashContainer: false) })
                if UInt32(children.count) == limit {
                    obs.value.finishEnumerating(upTo: Self.encodeOffset(offset + limit))
                } else {
                    obs.value.finishEnumerating(upTo: nil)
                }
            } catch {
                obs.value.finishEnumeratingWithError(mapIOSFileProviderError(error, itemIdentifier: container))
            }
        }
    }

    public func enumerateChanges(
        for observer: any NSFileProviderChangeObserver,
        from syncAnchor: NSFileProviderSyncAnchor
    ) {
        let provider = self.clientProvider
        let container = containerIdentifier
        let obs = UncheckedIOSBox(value: observer)
        Task {
            do {
                let client = try await provider()
                guard await client.state() == .unlocked else {
                    throw SsyncClientError.locked
                }
                let synced = try? await client.syncNow()
                let anchorSeq = synced?.headSeq ?? 0
                if container == .trashContainer {
                    let trashed = try await client.listTrash(offset: 0, limit: 500)
                    obs.value.didUpdate(trashed.map { SsyncIOSFileProviderItem(node: $0.node, inTrashContainer: true) })
                } else {
                    let parentID = (container == .rootContainer || container == .workingSet)
                        ? VaultNode.rootID
                        : container.rawValue
                    let children = try await client.listChildren(
                        parentId: parentID, sort: .name, descending: false, offset: 0, limit: 500)
                    obs.value.didUpdate(children.map { SsyncIOSFileProviderItem(node: $0, inTrashContainer: false) })
                }
                obs.value.finishEnumeratingChanges(upTo: Self.encodeAnchor(anchorSeq), moreComing: false)
            } catch {
                obs.value.finishEnumeratingWithError(mapIOSFileProviderError(error, itemIdentifier: container))
            }
        }
    }

    public func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        let provider = self.clientProvider
        let done = UncheckedIOSBox(value: completionHandler)
        Task {
            let client = try? await provider()
            let seq = (try? await client?.serverStats().logHead) ?? 0
            done.value(Self.encodeAnchor(seq))
        }
    }

    static func encodeOffset(_ offset: UInt32) -> NSFileProviderPage {
        var be = offset.bigEndian
        return NSFileProviderPage(Data(bytes: &be, count: MemoryLayout<UInt32>.size))
    }

    static func decodeOffset(_ page: NSFileProviderPage) -> UInt32 {
        let raw = page.rawValue
        guard raw.count == MemoryLayout<UInt32>.size else { return 0 }
        return raw.withUnsafeBytes { $0.loadUnaligned(as: UInt32.self).bigEndian }
    }

    static func encodeAnchor(_ seq: UInt64) -> NSFileProviderSyncAnchor {
        var be = seq.bigEndian
        return NSFileProviderSyncAnchor(Data(bytes: &be, count: MemoryLayout<UInt64>.size))
    }
}

private actor LazyIOSVaultClientHolder {
    private var cached: (any VaultClient)?

    func resolve() async throws -> any VaultClient {
        if let cached { return cached }
        let appGroupDir = FileManager.default
            .containerURL(forSecurityApplicationGroupIdentifier: "group.io.acaz.ssync")
            ?? FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first!
        let paths = try VaultStoragePaths(
            applicationSupport: appGroupDir,
            temporary: FileManager.default.temporaryDirectory
        )
        let opened = try await RealVaultClient.open(paths: paths)
        cached = opened
        return opened
    }
}

/// On-demand iOS `NSFileProviderReplicatedExtension` for `Files.app` integration.
/// Streams decrypted chunks directly from `VaultClient.openFile` (`256 KiB` chunks) into
/// FileProvider-managed temporary files with `complete` file protection on iOS.
open class SsyncIOSFileProviderReplicatedExtension: NSObject, NSFileProviderReplicatedExtension, @unchecked Sendable {
    public let domain: NSFileProviderDomain
    private let clientProvider: @Sendable () async throws -> any VaultClient
    private let stagingRoot: URL

    public required convenience init(domain: NSFileProviderDomain) {
        let holder = LazyIOSVaultClientHolder()
        self.init(domain: domain, clientProvider: { try await holder.resolve() })
    }

    public convenience init(domain: NSFileProviderDomain, client: any VaultClient, stagingRoot: URL? = nil) {
        self.init(domain: domain, clientProvider: { client }, stagingRoot: stagingRoot)
    }

    public init(
        domain: NSFileProviderDomain,
        clientProvider: @escaping @Sendable () async throws -> any VaultClient,
        stagingRoot: URL? = nil
    ) {
        self.domain = domain
        self.clientProvider = clientProvider
        self.stagingRoot = stagingRoot
            ?? FileManager.default.temporaryDirectory
                .appendingPathComponent("ssync-ios-fp-\(domain.identifier.rawValue)", isDirectory: true)
        super.init()
    }

    public func invalidate() {
        try? FileManager.default.removeItem(at: stagingRoot)
    }

    public func item(
        for identifier: NSFileProviderItemIdentifier,
        request: NSFileProviderRequest,
        completionHandler: @escaping (NSFileProviderItem?, (any Error)?) -> Void
    ) -> Progress {
        if identifier == .rootContainer {
            completionHandler(SsyncIOSFileProviderItem.rootItem(), nil)
            return Progress(totalUnitCount: 1)
        }
        let progress = Progress(totalUnitCount: 1)
        let prog = UncheckedIOSBox(value: progress)
        let done = UncheckedIOSBox(value: completionHandler)
        let provider = self.clientProvider
        let task = Task {
            do {
                let client = try await provider()
                guard await client.state() == .unlocked else { throw SsyncClientError.locked }
                let node = try await client.getNode(id: identifier.rawValue)
                prog.value.completedUnitCount = 1
                done.value(SsyncIOSFileProviderItem(node: node), nil)
            } catch {
                let client = try? await provider()
                if let trashMatch = try? await client?.listTrash(offset: 0, limit: 500)
                    .first(where: { $0.node.id == identifier.rawValue })
                {
                    prog.value.completedUnitCount = 1
                    done.value(SsyncIOSFileProviderItem(node: trashMatch.node, inTrashContainer: true), nil)
                } else {
                    done.value(nil, mapIOSFileProviderError(error, itemIdentifier: identifier))
                }
            }
        }
        progress.cancellationHandler = { task.cancel() }
        return progress
    }

    public func fetchContents(
        for itemIdentifier: NSFileProviderItemIdentifier,
        version requestedVersion: NSFileProviderItemVersion?,
        request: NSFileProviderRequest,
        completionHandler: @escaping (URL?, NSFileProviderItem?, (any Error)?) -> Void
    ) -> Progress {
        let progress = Progress(totalUnitCount: 100)
        let prog = UncheckedIOSBox(value: progress)
        let done = UncheckedIOSBox(value: completionHandler)
        let provider = self.clientProvider
        let root = self.stagingRoot
        let task = Task {
            var outURL: URL?
            do {
                let client = try await provider()
                guard await client.state() == .unlocked else { throw SsyncClientError.locked }
                try FileManager.default.createDirectory(
                    at: root, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
                let node = try await client.getNode(id: itemIdentifier.rawValue)
                let reader = try await client.openFile(id: node.id)
                let total = max(1, Int64(node.size))
                prog.value.totalUnitCount = total

                let dst = root.appendingPathComponent("\(UUID().uuidString)-\(node.id)", isDirectory: false)
                outURL = dst
                #if os(iOS)
                FileManager.default.createFile(
                    atPath: dst.path,
                    contents: nil,
                    attributes: [.posixPermissions: 0o600, .protectionKey: FileProtectionType.complete]
                )
                #else
                FileManager.default.createFile(
                    atPath: dst.path,
                    contents: nil,
                    attributes: [.posixPermissions: 0o600]
                )
                #endif
                let fh = try FileHandle(forWritingTo: dst)
                defer { try? fh.close() }

                var written: Int64 = 0
                let chunkLen: UInt32 = 262_144
                while !Task.isCancelled {
                    let chunk = try reader.readNext(len: chunkLen)
                    if chunk.isEmpty { break }
                    try fh.write(contentsOf: chunk)
                    written += Int64(chunk.count)
                    prog.value.completedUnitCount = min(total, written)
                }
                try Task.checkCancellation()
                prog.value.completedUnitCount = total
                done.value(dst, SsyncIOSFileProviderItem(node: node), nil)
            } catch {
                if let outURL { try? FileManager.default.removeItem(at: outURL) }
                done.value(nil, nil, mapIOSFileProviderError(error, itemIdentifier: itemIdentifier))
            }
        }
        progress.cancellationHandler = { task.cancel() }
        return progress
    }

    public func createItem(
        basedOn itemTemplate: NSFileProviderItem,
        fields: NSFileProviderItemFields,
        contents url: URL?,
        options: NSFileProviderCreateItemOptions = [],
        request: NSFileProviderRequest,
        completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, (any Error)?) -> Void
    ) -> Progress {
        let progress = Progress(totalUnitCount: 100)
        let prog = UncheckedIOSBox(value: progress)
        let done = UncheckedIOSBox(value: completionHandler)
        let parentID = itemTemplate.parentItemIdentifier == .rootContainer
            ? VaultNode.rootID
            : itemTemplate.parentItemIdentifier.rawValue
        let filename = itemTemplate.filename
        let isFolder = itemTemplate.contentType?.conforms(to: .folder) == true
        let mime = itemTemplate.contentType?.preferredMIMEType ?? "application/octet-stream"
        let provider = self.clientProvider
        let root = self.stagingRoot
        let cancelToken = VaultCancellationToken()
        let task = Task {
            do {
                let client = try await provider()
                guard await client.state() == .unlocked else { throw SsyncClientError.locked }
                let created: VaultNode
                if isFolder {
                    created = try await client.createFolder(parentId: parentID, name: filename)
                } else {
                    let sourceURL: URL
                    var tempEmpty: URL?
                    if let url {
                        sourceURL = url
                    } else {
                        try FileManager.default.createDirectory(
                            at: root, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
                        let empty = root.appendingPathComponent("empty-\(UUID().uuidString)")
                        try Data().write(to: empty)
                        tempEmpty = empty
                        sourceURL = empty
                    }
                    defer { if let tempEmpty { try? FileManager.default.removeItem(at: tempEmpty) } }
                    let byteSource = try FileProviderURLByteSource(url: sourceURL)
                    let size = try byteSource.len()
                    let outcome = try await client.uploadStream(
                        request: UploadRequest(
                            parentID: parentID,
                            name: filename,
                            mime: mime,
                            size: size,
                            mtimeMs: Int64(Date().timeIntervalSince1970 * 1000),
                            conflictPolicy: options.contains(.mayAlreadyExist) ? .overwrite : .keepBoth
                        ),
                        source: byteSource,
                        progress: nil,
                        cancel: cancelToken
                    )
                    created = outcome.node
                }
                prog.value.completedUnitCount = 100
                done.value(SsyncIOSFileProviderItem(node: created), [], false, nil)
            } catch {
                done.value(nil, [], false, mapIOSFileProviderError(error))
            }
        }
        progress.cancellationHandler = {
            cancelToken.cancel()
            task.cancel()
        }
        return progress
    }

    public func modifyItem(
        _ item: NSFileProviderItem,
        baseVersion version: NSFileProviderItemVersion,
        changedFields: NSFileProviderItemFields,
        contents newContents: URL?,
        options: NSFileProviderModifyItemOptions = [],
        request: NSFileProviderRequest,
        completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, (any Error)?) -> Void
    ) -> Progress {
        let progress = Progress(totalUnitCount: 100)
        let prog = UncheckedIOSBox(value: progress)
        let done = UncheckedIOSBox(value: completionHandler)
        let itemID = item.itemIdentifier
        let id = itemID.rawValue
        let newParent = item.parentItemIdentifier
        let newName = item.filename
        let provider = self.clientProvider
        let cancelToken = VaultCancellationToken()
        let task = Task {
            do {
                let client = try await provider()
                guard await client.state() == .unlocked else { throw SsyncClientError.locked }
                var current: VaultNode?
                var isTrashed = false

                if changedFields.contains(.parentItemIdentifier) {
                    if newParent == .trashContainer {
                        _ = try await client.trashNodes(ids: [id])
                        isTrashed = true
                        current = try? await client.listTrash(offset: 0, limit: 500)
                            .first(where: { $0.node.id == id })?.node
                    } else {
                        let targetParentID = newParent == .rootContainer ? VaultNode.rootID : newParent.rawValue
                        if let restored = try? await client.restoreTrashNodes(ids: [id]),
                           let first = restored.first
                        {
                            current = first
                            if first.parentID != targetParentID {
                                let moved = try await client.moveNodes(ids: [first.id], destParentId: targetParentID)
                                current = moved.first
                            }
                        } else {
                            let moved = try await client.moveNodes(ids: [id], destParentId: targetParentID)
                            current = moved.first
                        }
                    }
                }

                if changedFields.contains(.filename), !isTrashed {
                    let targetID = current?.id ?? id
                    current = try await client.renameNode(id: targetID, newName: newName)
                }

                if changedFields.contains(.contents), let newContents {
                    let base = try await (current != nil ? current! : client.getNode(id: id))
                    let byteSource = try FileProviderURLByteSource(url: newContents)
                    let outcome = try await client.uploadStream(
                        request: UploadRequest(
                            parentID: base.parentID,
                            name: changedFields.contains(.filename) ? newName : base.displayName,
                            mime: base.mime,
                            size: try byteSource.len(),
                            mtimeMs: Int64(Date().timeIntervalSince1970 * 1000),
                            conflictPolicy: .overwrite,
                            expectedOverwriteTarget: nil
                        ),
                        source: byteSource,
                        progress: nil,
                        cancel: cancelToken
                    )
                    current = outcome.node
                }

                let finalNode: VaultNode
                if let current {
                    finalNode = current
                } else {
                    finalNode = try await client.getNode(id: id)
                }
                prog.value.completedUnitCount = 100
                done.value(SsyncIOSFileProviderItem(node: finalNode, inTrashContainer: isTrashed), [], false, nil)
            } catch {
                done.value(nil, [], false, mapIOSFileProviderError(error, itemIdentifier: itemID))
            }
        }
        progress.cancellationHandler = {
            cancelToken.cancel()
            task.cancel()
        }
        return progress
    }

    public func deleteItem(
        identifier: NSFileProviderItemIdentifier,
        baseVersion version: NSFileProviderItemVersion,
        options: NSFileProviderDeleteItemOptions = [],
        request: NSFileProviderRequest,
        completionHandler: @escaping ((any Error)?) -> Void
    ) -> Progress {
        let progress = Progress(totalUnitCount: 1)
        let prog = UncheckedIOSBox(value: progress)
        let done = UncheckedIOSBox(value: completionHandler)
        let provider = self.clientProvider
        let task = Task {
            do {
                let client = try await provider()
                guard await client.state() == .unlocked else { throw SsyncClientError.locked }
                let inTrash = (try? await client.listTrash(offset: 0, limit: 500)
                    .contains(where: { $0.node.id == identifier.rawValue })) ?? false
                if inTrash {
                    _ = try await client.purgeTrashNodes(ids: [identifier.rawValue])
                } else {
                    _ = try await client.deleteNodes(ids: [identifier.rawValue])
                }
                prog.value.completedUnitCount = 1
                done.value(nil)
            } catch SsyncClientError.notFound {
                prog.value.completedUnitCount = 1
                done.value(nil)
            } catch {
                done.value(mapIOSFileProviderError(error, itemIdentifier: identifier))
            }
        }
        progress.cancellationHandler = { task.cancel() }
        return progress
    }

    public func enumerator(
        for containerItemIdentifier: NSFileProviderItemIdentifier,
        request: NSFileProviderRequest
    ) throws -> any NSFileProviderEnumerator {
        SsyncIOSFileProviderEnumerator(
            containerIdentifier: containerItemIdentifier,
            clientProvider: clientProvider
        )
    }
}

/// Manages iOS `NSFileProviderDomain` registration and signals `Files.app` on sync / lock changes.
public struct SsyncIOSFileProviderDomainController: Sendable {
    public let domain: NSFileProviderDomain

    public init(identifier: String = "default", displayName: String = "sSync") {
        self.domain = NSFileProviderDomain(
            identifier: NSFileProviderDomainIdentifier(rawValue: identifier),
            displayName: displayName
        )
    }

    public func registerDomain() async throws {
        try await NSFileProviderManager.add(domain)
    }

    public func unregisterDomain() async throws {
        try await NSFileProviderManager.remove(domain)
    }

    public func signalCatalogChanged() async {
        guard let manager = NSFileProviderManager(for: domain) else { return }
        try? await manager.signalEnumerator(for: .workingSet)
        try? await manager.signalEnumerator(for: .rootContainer)
    }
}
