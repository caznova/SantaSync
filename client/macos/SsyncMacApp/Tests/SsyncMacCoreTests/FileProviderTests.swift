@preconcurrency import FileProvider
import Foundation
import Synchronization
import Testing
import UniformTypeIdentifiers

@testable import SsyncFileProvider
@testable import SsyncMacCore

private final class InMemoryMacFileProviderBackend: SsyncFileProviderBackend, @unchecked Sendable {
    private struct State {
        var locked = false
        var headSeq: UInt64 = 1
        var nodes: [String: VaultNode] = [:]
        var contents: [String: Data] = [:]
        var trashed: [String: TrashItem] = [:]
        var nextID: Int = 1
    }

    private let state = Mutex(State())

    func setLocked(_ locked: Bool) {
        state.withLock { $0.locked = locked }
    }

    private func requireUnlocked(_ s: State) throws {
        if s.locked {
            throw DaemonError(code: .locked, message: "Vault is locked")
        }
    }

    func headSequence() async throws -> UInt64 {
        try state.withLock {
            try requireUnlocked($0)
            return $0.headSeq
        }
    }

    func getNode(id: String) async throws -> VaultNode {
        try state.withLock {
            try requireUnlocked($0)
            guard $0.trashed[id] == nil, let node = $0.nodes[id] else {
                throw DaemonError(code: .notFound, message: "Not found")
            }
            return node
        }
    }

    func listChildren(parentID: String, offset: UInt32, limit: UInt32) async throws -> [VaultNode] {
        try state.withLock {
            try requireUnlocked($0)
            let trashedIDs = Set($0.trashed.keys)
            let all = $0.nodes.values
                .filter { $0.parentID == parentID && !trashedIDs.contains($0.id) }
                .sorted { $0.displayName < $1.displayName }
            let start = min(Int(offset), all.count)
            let end = min(all.count, start + Int(limit))
            return Array(all[start..<end])
        }
    }

    func listTrash(offset: UInt32, limit: UInt32) async throws -> [TrashItem] {
        try state.withLock {
            try requireUnlocked($0)
            let all = $0.trashed.values.sorted { $0.node.displayName < $1.node.displayName }
            let start = min(Int(offset), all.count)
            let end = min(all.count, start + Int(limit))
            return Array(all[start..<end])
        }
    }

    func materializeFile(id: String, destinationURL: URL) async throws {
        let data = try state.withLock {
            try requireUnlocked($0)
            guard let bytes = $0.contents[id] else {
                throw DaemonError(code: .notFound, message: "Missing content")
            }
            return bytes
        }
        try data.write(to: destinationURL, options: .atomic)
    }

    func createFolder(parentID: String, name: String) async throws -> VaultNode {
        try state.withLock {
            try requireUnlocked($0)
            let id = String(format: "%032x", $0.nextID)
            $0.nextID += 1
            $0.headSeq += 1
            let node = VaultNode(
                id: id, parentID: parentID, name: name, displayName: name,
                kind: .dir, size: 0, mtimeMs: 1_700_000_000_000)
            $0.nodes[id] = node
            return node
        }
    }

    func uploadFile(localURL: URL, parentID: String, name: String, overwrite: Bool) async throws -> VaultNode {
        let bytes = try Data(contentsOf: localURL)
        return try state.withLock {
            try requireUnlocked($0)
            let targetID: String
            if overwrite,
               let match = $0.nodes.values.first(where: { $0.parentID == parentID && $0.displayName == name })
            {
                targetID = match.id
            } else {
                targetID = String(format: "%032x", $0.nextID)
                $0.nextID += 1
            }
            $0.headSeq += 1
            let node = VaultNode(
                id: targetID, parentID: parentID, name: name, displayName: name,
                kind: .file, size: UInt64(bytes.count), mtimeMs: 1_700_000_001_000, mime: "text/plain")
            $0.nodes[targetID] = node
            $0.contents[targetID] = bytes
            return node
        }
    }

    func renameNode(id: String, newName: String) async throws -> VaultNode {
        try state.withLock {
            try requireUnlocked($0)
            guard var node = $0.nodes[id] else { throw DaemonError(code: .notFound, message: "") }
            node.name = newName
            node.displayName = newName
            $0.headSeq += 1
            $0.nodes[id] = node
            return node
        }
    }

    func moveNodes(ids: [String], targetParentID: String) async throws {
        try state.withLock {
            try requireUnlocked($0)
            for id in ids {
                guard var node = $0.nodes[id] else { throw DaemonError(code: .notFound, message: "") }
                node.parentID = targetParentID
                $0.nodes[id] = node
            }
            $0.headSeq += 1
        }
    }

    func trashNodes(ids: [String]) async throws {
        try state.withLock {
            try requireUnlocked($0)
            for id in ids {
                guard let node = $0.nodes[id] else { throw DaemonError(code: .notFound, message: "") }
                $0.trashed[id] = TrashItem(node: node, originalParentID: node.parentID, trashedSeq: $0.headSeq)
            }
            $0.headSeq += 1
        }
    }

    func restoreTrashNodes(ids: [String]) async throws -> [VaultNode] {
        try state.withLock {
            try requireUnlocked($0)
            var out: [VaultNode] = []
            for id in ids {
                guard let item = $0.trashed.removeValue(forKey: id) else {
                    throw DaemonError(code: .notFound, message: "")
                }
                $0.nodes[id] = item.node
                out.append(item.node)
            }
            $0.headSeq += 1
            return out
        }
    }

    func purgeNodes(ids: [String], inTrash: Bool) async throws {
        try state.withLock {
            try requireUnlocked($0)
            for id in ids {
                $0.trashed.removeValue(forKey: id)
                $0.nodes.removeValue(forKey: id)
                $0.contents.removeValue(forKey: id)
            }
            $0.headSeq += 1
        }
    }

    func shutdown() {}
}

private struct ObservedFPItem: Sendable {
    let id: NSFileProviderItemIdentifier
    let parent: NSFileProviderItemIdentifier
    let filename: String
    let size: UInt64?
    let version: NSFileProviderItemVersion

    init(_ item: any NSFileProviderItemProtocol) {
        self.id = item.itemIdentifier
        self.parent = item.parentItemIdentifier
        self.filename = item.filename
        self.size = item.documentSize??.uint64Value
        self.version = (item.itemVersion ?? nil) ?? NSFileProviderItemVersion()
    }
}

private final class EnumerationCollector: NSObject, NSFileProviderEnumerationObserver, @unchecked Sendable {
    let names = Mutex<[String]>([])
    private let continuation: CheckedContinuation<Void, any Error>

    init(continuation: CheckedContinuation<Void, any Error>) {
        self.continuation = continuation
    }

    func didEnumerate(_ updatedItems: [any NSFileProviderItemProtocol]) {
        let batch = updatedItems.map(\.filename)
        names.withLock { $0.append(contentsOf: batch) }
    }

    func finishEnumerating(upTo nextPage: NSFileProviderPage?) {
        continuation.resume()
    }

    func finishEnumeratingWithError(_ error: any Error) {
        continuation.resume(throwing: error)
    }
}

private final class TemplateItem: NSObject, NSFileProviderItem {
    let itemIdentifier: NSFileProviderItemIdentifier
    let parentItemIdentifier: NSFileProviderItemIdentifier
    let filename: String
    let contentType: UTType

    init(
        id: NSFileProviderItemIdentifier = NSFileProviderItemIdentifier("temp"),
        parent: NSFileProviderItemIdentifier,
        filename: String,
        contentType: UTType
    ) {
        self.itemIdentifier = id
        self.parentItemIdentifier = parent
        self.filename = filename
        self.contentType = contentType
    }
}

@Suite("macOS FileProvider Replicated Extension")
struct FileProviderTests {
    @Test("On-demand folder creation, file upload, pagination, hydration, rename, trash, and lock gating")
    func fileProviderEndToEndLifecycle() async throws {
        let backend = InMemoryMacFileProviderBackend()
        let staging = FileManager.default.temporaryDirectory
            .appendingPathComponent("ssync-fp-test-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: staging) }
        let domain = NSFileProviderDomain(
            identifier: NSFileProviderDomainIdentifier("test-slot"),
            displayName: "sSync Test"
        )
        let ext = SsyncFileProviderReplicatedExtension(domain: domain, backend: backend, stagingRoot: staging)
        let req = NSFileProviderRequest()

        // 1. Create folder "Projects" under rootContainer
        let createdFolder: ObservedFPItem = try await withCheckedThrowingContinuation { cont in
            _ = ext.createItem(
                basedOn: TemplateItem(parent: .rootContainer, filename: "Projects", contentType: .folder),
                fields: [.filename, .parentItemIdentifier],
                contents: nil,
                request: req
            ) { item, _, _, err in
                if let err { cont.resume(throwing: err) }
                else if let item { cont.resume(returning: ObservedFPItem(item)) }
            }
        }
        #expect(createdFolder.filename == "Projects")
        #expect(createdFolder.parent == .rootContainer)

        // 2. Upload file "notes.txt" inside "Projects"
        let srcURL = staging.appendingPathComponent("input-notes.txt")
        try FileManager.default.createDirectory(at: staging, withIntermediateDirectories: true)
        let payload = Data("On-demand macOS Cloud Drive content!".utf8)
        try payload.write(to: srcURL)

        let createdFile: ObservedFPItem = try await withCheckedThrowingContinuation { cont in
            _ = ext.createItem(
                basedOn: TemplateItem(
                    parent: createdFolder.id, filename: "notes.txt", contentType: .plainText),
                fields: [.filename, .parentItemIdentifier, .contents],
                contents: srcURL,
                request: req
            ) { item, _, _, err in
                if let err { cont.resume(throwing: err) }
                else if let item { cont.resume(returning: ObservedFPItem(item)) }
            }
        }
        #expect(createdFile.filename == "notes.txt")
        #expect(createdFile.size == UInt64(payload.count))

        // 3. Enumerate "Projects" folder
        let enumerator = try ext.enumerator(for: createdFolder.id, request: req)
        let listedNames: [String] = try await {
            var holder: EnumerationCollector?
            try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, any Error>) in
                let obs = EnumerationCollector(continuation: cont)
                holder = obs
                enumerator.enumerateItems(for: obs, startingAt: NSFileProviderPage(Data()))
            }
            return holder!.names.withLock { $0 }
        }()
        #expect(listedNames == ["notes.txt"])

        // 4. Hydrate (`fetchContents`) on demand
        let hydratedURL: URL = try await withCheckedThrowingContinuation { cont in
            _ = ext.fetchContents(for: createdFile.id, version: nil, request: req) { url, _, err in
                if let err { cont.resume(throwing: err) }
                else if let url { cont.resume(returning: url) }
            }
        }
        #expect(try Data(contentsOf: hydratedURL) == payload)

        // 5. Rename + move to Trash + permanent delete
        let renamedItem: ObservedFPItem = try await withCheckedThrowingContinuation { cont in
            _ = ext.modifyItem(
                TemplateItem(
                    id: createdFile.id,
                    parent: createdFolder.id,
                    filename: "notes-v2.txt",
                    contentType: .plainText
                ),
                baseVersion: createdFile.version,
                changedFields: [.filename],
                contents: nil,
                request: req
            ) { item, _, _, err in
                if let err { cont.resume(throwing: err) }
                else if let item { cont.resume(returning: ObservedFPItem(item)) }
            }
        }
        #expect(renamedItem.filename == "notes-v2.txt")

        let trashedItem: ObservedFPItem = try await withCheckedThrowingContinuation { cont in
            _ = ext.modifyItem(
                TemplateItem(
                    id: renamedItem.id,
                    parent: .trashContainer,
                    filename: "notes-v2.txt",
                    contentType: .plainText
                ),
                baseVersion: renamedItem.version,
                changedFields: [.parentItemIdentifier],
                contents: nil,
                request: req
            ) { item, _, _, err in
                if let err { cont.resume(throwing: err) }
                else if let item { cont.resume(returning: ObservedFPItem(item)) }
            }
        }
        #expect(trashedItem.parent == .trashContainer)

        try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, any Error>) in
            _ = ext.deleteItem(
                identifier: trashedItem.id,
                baseVersion: trashedItem.version,
                request: req
            ) { err in
                if let err { cont.resume(throwing: err) }
                else { cont.resume() }
            }
        }

        // 6. Locked vault immediately maps to NSFileProviderError(.notAuthenticated)
        backend.setLocked(true)
        do {
            _ = try await withCheckedThrowingContinuation { (cont: CheckedContinuation<ObservedFPItem, any Error>) in
                _ = ext.item(for: createdFolder.id, request: req) { item, err in
                    if let err { cont.resume(throwing: err) }
                    else if let item { cont.resume(returning: ObservedFPItem(item)) }
                }
            }
            Issue.record("Expected notAuthenticated error when vault is locked")
        } catch let nsErr as NSError {
            #expect(nsErr.domain == NSFileProviderErrorDomain)
            #expect(nsErr.code == NSFileProviderError.notAuthenticated.rawValue)
        }
        ext.invalidate()
    }
}
