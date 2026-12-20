@preconcurrency import FileProvider
import Foundation
import SsyncMacCore
import UniformTypeIdentifiers

/// Backend abstraction bridging `NSFileProviderReplicatedExtension` to `ssync-mac-daemon` (or test fakes).
public protocol SsyncFileProviderBackend: Sendable {
    func headSequence() async throws -> UInt64
    func getNode(id: String) async throws -> VaultNode
    func listChildren(parentID: String, offset: UInt32, limit: UInt32) async throws -> [VaultNode]
    func listTrash(offset: UInt32, limit: UInt32) async throws -> [TrashItem]
    func materializeFile(id: String, destinationURL: URL) async throws
    func createFolder(parentID: String, name: String) async throws -> VaultNode
    func uploadFile(localURL: URL, parentID: String, name: String, overwrite: Bool) async throws -> VaultNode
    func renameNode(id: String, newName: String) async throws -> VaultNode
    func moveNodes(ids: [String], targetParentID: String) async throws
    func trashNodes(ids: [String]) async throws
    func restoreTrashNodes(ids: [String]) async throws -> [VaultNode]
    func purgeNodes(ids: [String], inTrash: Bool) async throws
    func shutdown()
}

/// Live `DaemonTransport`-backed adapter for macOS FileProvider Cloud Drive domains.
public final class DaemonFileProviderBackend: SsyncFileProviderBackend {
    private let transport: any DaemonTransport

    public init(transport: any DaemonTransport = DaemonClient()) {
        self.transport = transport
    }

    private func ensureUnlocked() async throws -> DaemonStatus {
        try await transport.start()
        let status = try await transport.status()
        guard status.vaultState == .unlocked else {
            throw DaemonError(code: .locked, message: "Vault is locked")
        }
        return status
    }

    public func headSequence() async throws -> UInt64 {
        let status = try await ensureUnlocked()
        return status.headSeq
    }

    public func getNode(id: String) async throws -> VaultNode {
        _ = try await ensureUnlocked()
        return try await transport.getNode(id: id)
    }

    public func listChildren(parentID: String, offset: UInt32, limit: UInt32) async throws -> [VaultNode] {
        _ = try await ensureUnlocked()
        let page = try await transport.listChildren(
            parentID: parentID, sort: .name, descending: false, offset: offset, limit: limit)
        return page.items
    }

    public func listTrash(offset: UInt32, limit: UInt32) async throws -> [TrashItem] {
        _ = try await ensureUnlocked()
        return try await transport.listTrash(offset: offset, limit: limit).items
    }

    public func materializeFile(id: String, destinationURL: URL) async throws {
        _ = try await ensureUnlocked()
        _ = try await transport.exportFile(id: id, destPath: destinationURL.path)
    }

    public func createFolder(parentID: String, name: String) async throws -> VaultNode {
        _ = try await ensureUnlocked()
        return try await transport.createFolder(parentID: parentID, name: name)
    }

    public func uploadFile(localURL: URL, parentID: String, name: String, overwrite: Bool) async throws -> VaultNode {
        _ = try await ensureUnlocked()
        let stagedDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("ssync-fp-upload-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(
            at: stagedDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        defer { try? FileManager.default.removeItem(at: stagedDir) }
        let namedCopy = stagedDir.appendingPathComponent(name, isDirectory: false)
        try FileManager.default.copyItem(at: localURL, to: namedCopy)
        let res = try await transport.uploadFile(
            localPath: namedCopy.path,
            parentID: parentID,
            remoteDir: nil,
            relativePath: nil,
            conflictPolicy: overwrite ? .overwrite : .keepBoth,
            thumbnails: true,
            jobID: UUID().uuidString.lowercased()
        )
        return res.node
    }

    public func renameNode(id: String, newName: String) async throws -> VaultNode {
        _ = try await ensureUnlocked()
        return try await transport.renameNode(id: id, newName: newName)
    }

    public func moveNodes(ids: [String], targetParentID: String) async throws {
        _ = try await ensureUnlocked()
        _ = try await transport.moveNodes(ids: ids, targetParentID: targetParentID)
    }

    public func trashNodes(ids: [String]) async throws {
        _ = try await ensureUnlocked()
        _ = try await transport.trashNodes(ids: ids)
    }

    public func restoreTrashNodes(ids: [String]) async throws -> [VaultNode] {
        _ = try await ensureUnlocked()
        return try await transport.restoreTrashNodes(ids: ids).items
    }

    public func purgeNodes(ids: [String], inTrash: Bool) async throws {
        _ = try await ensureUnlocked()
        if inTrash {
            _ = try await transport.purgeTrashNodes(ids: ids)
        } else {
            _ = try await transport.deleteNodes(ids: ids)
        }
    }

    public func shutdown() {
        transport.stop()
    }
}

/// Maps `DaemonError` / vault state errors onto Apple `NSFileProviderError` codes so Finder
/// gates locked vaults cleanly (`NSFileProviderError(.notAuthenticated)`) and missing nodes as `.noSuchItem`.
public func mapToFileProviderError(_ error: any Error, itemIdentifier: NSFileProviderItemIdentifier? = nil) -> NSError {
    if let ns = error as NSError?, ns.domain == NSFileProviderErrorDomain {
        return ns
    }
    if error is CancellationError {
        return NSError(domain: NSCocoaErrorDomain, code: NSUserCancelledError)
    }
    if let de = error as? DaemonError {
        switch de.code {
        case .locked, .notConfigured, .unauthorized, .wrongPassword:
            return NSFileProviderError(.notAuthenticated) as NSError
        case .notFound:
            if let itemIdentifier {
                return NSError.fileProviderErrorForNonExistentItem(withIdentifier: itemIdentifier)
            }
            return NSFileProviderError(.noSuchItem) as NSError
        case .conflict:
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

/// `NSFileProviderItem` representation of a decrypted `VaultNode`.
public final class SsyncFileProviderItem: NSObject, NSFileProviderItem, @unchecked Sendable {
    public let node: VaultNode
    public let inTrashContainer: Bool

    public init(node: VaultNode, inTrashContainer: Bool = false) {
        self.node = node
        self.inTrashContainer = inTrashContainer
    }

    public static func rootItem() -> SsyncFileProviderItem {
        SsyncFileProviderItem(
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
        node.id == VaultNode.rootID
            ? .rootContainer
            : NSFileProviderItemIdentifier(node.id)
    }

    public var parentItemIdentifier: NSFileProviderItemIdentifier {
        if node.id == VaultNode.rootID {
            return .rootContainer
        }
        if inTrashContainer {
            return .trashContainer
        }
        if node.parentID == VaultNode.rootID || node.parentID.isEmpty {
            return .rootContainer
        }
        return NSFileProviderItemIdentifier(node.parentID)
    }

    public var filename: String {
        node.id == VaultNode.rootID ? "sSync" : node.displayName
    }

    public var contentType: UTType {
        if node.kind == .dir {
            return .folder
        }
        if !node.mime.isEmpty, let byMime = UTType(mimeType: node.mime) {
            return byMime
        }
        let ext = (node.displayName as NSString).pathExtension
        if !ext.isEmpty, let byExt = UTType(filenameExtension: ext) {
            return byExt
        }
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

/// Bridges Objective-C FileProvider completion blocks and observers (which are documented thread-safe
/// by Apple's FileProvider contract, though imported without `@Sendable`) across Swift 6 Tasks.
private struct UncheckedSendableBox<T>: @unchecked Sendable {
    let value: T
}

/// Paginated `NSFileProviderEnumerator` for root, folder, trash, and working-set containers.
public final class SsyncFileProviderEnumerator: NSObject, NSFileProviderEnumerator, @unchecked Sendable {
    private let containerIdentifier: NSFileProviderItemIdentifier
    private let backend: any SsyncFileProviderBackend
    private let pageSize: UInt32

    public init(
        containerIdentifier: NSFileProviderItemIdentifier,
        backend: any SsyncFileProviderBackend,
        pageSize: UInt32 = 200
    ) {
        self.containerIdentifier = containerIdentifier
        self.backend = backend
        self.pageSize = max(1, pageSize)
    }

    public func invalidate() {}

    public func enumerateItems(
        for observer: any NSFileProviderEnumerationObserver,
        startingAt page: NSFileProviderPage
    ) {
        let offset = Self.decodeOffset(page)
        let container = containerIdentifier
        let backend = self.backend
        let limit = self.pageSize
        let obs = UncheckedSendableBox(value: observer)
        Task {
            do {
                if container == .trashContainer {
                    let trashed = try await backend.listTrash(offset: offset, limit: limit)
                    let items: [any NSFileProviderItemProtocol] = trashed.map {
                        SsyncFileProviderItem(node: $0.node, inTrashContainer: true)
                    }
                    obs.value.didEnumerate(items)
                    if UInt32(trashed.count) == limit {
                        obs.value.finishEnumerating(upTo: Self.encodeOffset(offset + limit))
                    } else {
                        obs.value.finishEnumerating(upTo: nil)
                    }
                    return
                }
                let parentID: String
                if container == .rootContainer || container == .workingSet {
                    parentID = VaultNode.rootID
                } else {
                    parentID = container.rawValue
                }
                let children = try await backend.listChildren(parentID: parentID, offset: offset, limit: limit)
                let items: [any NSFileProviderItemProtocol] = children.map {
                    SsyncFileProviderItem(node: $0, inTrashContainer: false)
                }
                obs.value.didEnumerate(items)
                if UInt32(children.count) == limit {
                    obs.value.finishEnumerating(upTo: Self.encodeOffset(offset + limit))
                } else {
                    obs.value.finishEnumerating(upTo: nil)
                }
            } catch {
                obs.value.finishEnumeratingWithError(mapToFileProviderError(error, itemIdentifier: container))
            }
        }
    }

    public func enumerateChanges(
        for observer: any NSFileProviderChangeObserver,
        from syncAnchor: NSFileProviderSyncAnchor
    ) {
        let backend = self.backend
        let container = containerIdentifier
        let obs = UncheckedSendableBox(value: observer)
        Task {
            do {
                let head = try await backend.headSequence()
                let parentID = (container == .rootContainer || container == .workingSet)
                    ? VaultNode.rootID
                    : container.rawValue
                if container == .trashContainer {
                    let trashed = try await backend.listTrash(offset: 0, limit: 500)
                    obs.value.didUpdate(trashed.map { SsyncFileProviderItem(node: $0.node, inTrashContainer: true) })
                } else {
                    let children = try await backend.listChildren(parentID: parentID, offset: 0, limit: 500)
                    obs.value.didUpdate(children.map { SsyncFileProviderItem(node: $0, inTrashContainer: false) })
                }
                obs.value.finishEnumeratingChanges(upTo: Self.encodeAnchor(head), moreComing: false)
            } catch {
                obs.value.finishEnumeratingWithError(mapToFileProviderError(error, itemIdentifier: container))
            }
        }
    }

    public func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        let backend = self.backend
        let done = UncheckedSendableBox(value: completionHandler)
        Task {
            let head = (try? await backend.headSequence()) ?? 0
            done.value(Self.encodeAnchor(head))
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

/// On-demand macOS `NSFileProviderReplicatedExtension` for Finder Cloud Drive integration.
open class SsyncFileProviderReplicatedExtension: NSObject, NSFileProviderReplicatedExtension, @unchecked Sendable {
    public let domain: NSFileProviderDomain
    public let backend: any SsyncFileProviderBackend
    private let stagingRoot: URL

    public required convenience init(domain: NSFileProviderDomain) {
        let slotID = domain.identifier.rawValue.isEmpty ? HostInstanceSlot.defaultID : domain.identifier.rawValue
        let client = DaemonClient(initialSlotID: slotID)
        self.init(domain: domain, backend: DaemonFileProviderBackend(transport: client))
    }

    public init(
        domain: NSFileProviderDomain,
        backend: any SsyncFileProviderBackend,
        stagingRoot: URL? = nil
    ) {
        self.domain = domain
        self.backend = backend
        self.stagingRoot = stagingRoot
            ?? FileManager.default.temporaryDirectory
                .appendingPathComponent("ssync-fileprovider-\(domain.identifier.rawValue)", isDirectory: true)
        super.init()
    }

    public func invalidate() {
        try? FileManager.default.removeItem(at: stagingRoot)
        backend.shutdown()
    }

    public func item(
        for identifier: NSFileProviderItemIdentifier,
        request: NSFileProviderRequest,
        completionHandler: @escaping (NSFileProviderItem?, (any Error)?) -> Void
    ) -> Progress {
        if identifier == .rootContainer {
            completionHandler(SsyncFileProviderItem.rootItem(), nil)
            return Progress(totalUnitCount: 1)
        }
        let progress = Progress(totalUnitCount: 1)
        let prog = UncheckedSendableBox(value: progress)
        let done = UncheckedSendableBox(value: completionHandler)
        let backend = self.backend
        let task = Task {
            do {
                let node = try await backend.getNode(id: identifier.rawValue)
                prog.value.completedUnitCount = 1
                done.value(SsyncFileProviderItem(node: node), nil)
            } catch {
                let trashMatch = try? await backend.listTrash(offset: 0, limit: 500)
                    .first(where: { $0.node.id == identifier.rawValue })
                if let trashMatch {
                    prog.value.completedUnitCount = 1
                    done.value(SsyncFileProviderItem(node: trashMatch.node, inTrashContainer: true), nil)
                } else {
                    done.value(nil, mapToFileProviderError(error, itemIdentifier: identifier))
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
        let prog = UncheckedSendableBox(value: progress)
        let done = UncheckedSendableBox(value: completionHandler)
        let backend = self.backend
        let root = self.stagingRoot
        let task = Task {
            do {
                try FileManager.default.createDirectory(
                    at: root, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
                let node = try await backend.getNode(id: itemIdentifier.rawValue)
                let outURL = root.appendingPathComponent("\(UUID().uuidString)-\(node.id)", isDirectory: false)
                try await backend.materializeFile(id: node.id, destinationURL: outURL)
                prog.value.completedUnitCount = 100
                done.value(outURL, SsyncFileProviderItem(node: node), nil)
            } catch {
                done.value(nil, nil, mapToFileProviderError(error, itemIdentifier: itemIdentifier))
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
        let prog = UncheckedSendableBox(value: progress)
        let done = UncheckedSendableBox(value: completionHandler)
        let parentID = itemTemplate.parentItemIdentifier == .rootContainer
            ? VaultNode.rootID
            : itemTemplate.parentItemIdentifier.rawValue
        let filename = itemTemplate.filename
        let isFolder = itemTemplate.contentType?.conforms(to: .folder) == true
        let backend = self.backend
        let root = self.stagingRoot
        let task = Task {
            do {
                let created: VaultNode
                if isFolder {
                    created = try await backend.createFolder(parentID: parentID, name: filename)
                } else {
                    let sourceURL: URL
                    var tempEmpty: URL?
                    if let url {
                        sourceURL = url
                    } else {
                        try FileManager.default.createDirectory(
                            at: root, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
                        let empty = root.appendingPathComponent("empty-\(UUID().uuidString)", isDirectory: false)
                        try Data().write(to: empty)
                        tempEmpty = empty
                        sourceURL = empty
                    }
                    defer {
                        if let tempEmpty { try? FileManager.default.removeItem(at: tempEmpty) }
                    }
                    created = try await backend.uploadFile(
                        localURL: sourceURL,
                        parentID: parentID,
                        name: filename,
                        overwrite: options.contains(.mayAlreadyExist)
                    )
                }
                prog.value.completedUnitCount = 100
                done.value(SsyncFileProviderItem(node: created), [], false, nil)
            } catch {
                done.value(nil, [], false, mapToFileProviderError(error))
            }
        }
        progress.cancellationHandler = { task.cancel() }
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
        let prog = UncheckedSendableBox(value: progress)
        let done = UncheckedSendableBox(value: completionHandler)
        let itemID = item.itemIdentifier
        let id = itemID.rawValue
        let newParent = item.parentItemIdentifier
        let newName = item.filename
        let backend = self.backend
        let task = Task {
            do {
                var current: VaultNode?
                var isTrashed = false

                if changedFields.contains(.parentItemIdentifier) {
                    if newParent == .trashContainer {
                        try await backend.trashNodes(ids: [id])
                        isTrashed = true
                        current = try? await backend.listTrash(offset: 0, limit: 500)
                            .first(where: { $0.node.id == id })?.node
                    } else {
                        let targetParentID = newParent == .rootContainer ? VaultNode.rootID : newParent.rawValue
                        if let restored = try? await backend.restoreTrashNodes(ids: [id]),
                           let first = restored.first
                        {
                            current = first
                            if first.parentID != targetParentID {
                                try await backend.moveNodes(ids: [first.id], targetParentID: targetParentID)
                                current = try await backend.getNode(id: first.id)
                            }
                        } else {
                            try await backend.moveNodes(ids: [id], targetParentID: targetParentID)
                            current = try await backend.getNode(id: id)
                        }
                    }
                }

                if changedFields.contains(.filename), !isTrashed {
                    let targetID = current?.id ?? id
                    current = try await backend.renameNode(id: targetID, newName: newName)
                }

                if changedFields.contains(.contents), let newContents {
                    let base = try await (current != nil ? current! : backend.getNode(id: id))
                    current = try await backend.uploadFile(
                        localURL: newContents,
                        parentID: base.parentID,
                        name: changedFields.contains(.filename) ? newName : base.displayName,
                        overwrite: true
                    )
                }

                let finalNode: VaultNode
                if let current {
                    finalNode = current
                } else {
                    finalNode = try await backend.getNode(id: id)
                }
                prog.value.completedUnitCount = 100
                done.value(SsyncFileProviderItem(node: finalNode, inTrashContainer: isTrashed), [], false, nil)
            } catch {
                done.value(nil, [], false, mapToFileProviderError(error, itemIdentifier: itemID))
            }
        }
        progress.cancellationHandler = { task.cancel() }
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
        let prog = UncheckedSendableBox(value: progress)
        let done = UncheckedSendableBox(value: completionHandler)
        let backend = self.backend
        let task = Task {
            do {
                let inTrash = (try? await backend.listTrash(offset: 0, limit: 500)
                    .contains(where: { $0.node.id == identifier.rawValue })) ?? false
                try await backend.purgeNodes(ids: [identifier.rawValue], inTrash: inTrash)
                prog.value.completedUnitCount = 1
                done.value(nil)
            } catch let de as DaemonError where de.code == .notFound {
                prog.value.completedUnitCount = 1
                done.value(nil)
            } catch {
                done.value(mapToFileProviderError(error, itemIdentifier: identifier))
            }
        }
        progress.cancellationHandler = { task.cancel() }
        return progress
    }

    public func enumerator(
        for containerItemIdentifier: NSFileProviderItemIdentifier,
        request: NSFileProviderRequest
    ) throws -> any NSFileProviderEnumerator {
        SsyncFileProviderEnumerator(containerIdentifier: containerItemIdentifier, backend: backend)
    }
}

/// Manages macOS `NSFileProviderDomain` registration, working-set signaling on vault sync,
/// and domain disconnection / lock gating when the vault locks.
public struct SsyncFileProviderDomainController: Sendable {
    public let domain: NSFileProviderDomain

    public init(slotID: String = HostInstanceSlot.defaultID, displayName: String = "sSync") {
        let id = NSFileProviderDomainIdentifier(rawValue: slotID)
        self.domain = NSFileProviderDomain(identifier: id, displayName: displayName)
    }

    public func registerDomain() async throws {
        try await NSFileProviderManager.add(domain)
    }

    public func unregisterDomain() async throws {
        try await NSFileProviderManager.remove(domain)
    }

    public func signalCatalogChanged() async throws {
        guard let manager = NSFileProviderManager(for: domain) else { return }
        try await manager.signalEnumerator(for: .workingSet)
        try await manager.signalEnumerator(for: .rootContainer)
    }

    public func notifyVaultLocked() async {
        guard let manager = NSFileProviderManager(for: domain) else { return }
        try? await manager.disconnect(reason: "sSync vault is locked", options: [])
    }

    public func notifyVaultUnlocked() async {
        guard let manager = NSFileProviderManager(for: domain) else { return }
        try? await manager.reconnect()
        try? await manager.signalEnumerator(for: .workingSet)
    }
}
