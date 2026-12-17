import Foundation

/// Best-effort recursive inventory, fenced against observed local mutations. No provider
/// namespace changes until an individual verified file (or an intentional empty folder) is ready.
struct ExportDiscovery: Sendable {
    struct Segment: Sendable { let id: String; let name: String }
    /// Only files and intentional empty leaves become rows. Both carry a reviewed version.
    struct Entry: Sendable { let node: VaultNode; let path: [Segment]; let sequence: UInt64 }
    static let maxEntries = 5_000, maxDepth = 64, maxPinnedDirectories = 64
    private struct Drift: Error {}
    let permit: TransferPermit
    var contentRevision: @Sendable () -> UInt64 = { 0 }

    @MainActor @discardableResult
    func discover(_ nodes: [VaultNode], client: any VaultClient, enqueue: ([Entry]) -> Void = { _ in }) async throws -> [Entry] {
        for _ in 0..<3 {
            let start = contentRevision()
            do {
                let entries = try await walk(nodes, client: client, revision: start)
                try check(start)
                enqueue(entries) // no suspension between main-actor revision check and queue ownership
                return entries
            } catch is Drift { continue }
        }
        throw SsyncClientError.conflict
    }
    private func check(_ revision: UInt64) throws {
        try permit.check(); guard contentRevision() == revision else { throw Drift() }
    }
    private func entry(for node: VaultNode, path: [Segment], client: any VaultClient) async throws -> Entry {
        let source: NodeSourceInfo
        do { source = try await client.nodeSource(id: node.id) } catch SsyncClientError.notFound { throw Drift() }
        guard source.kind == node.kind, source.id == node.id, source.parentID == node.parentID, source.name == node.name else { throw Drift() }
        return Entry(node: node, path: path, sequence: source.seq)
    }
    private func walk(_ nodes: [VaultNode], client: any VaultClient, revision: UInt64) async throws -> [Entry] {
        guard nodes.count <= Self.maxEntries else { throw SsyncClientError.invalidArgument }
        var visited: Set<String> = [], pinned = 1, i = 0, entries: [Entry] = []
        var plan = nodes.filter { visited.insert($0.id).inserted }.map { (node: $0, path: [Segment]()) }
        while i < plan.count {
            try check(revision)
            let (node, path) = plan[i]; _ = try NameValidator.exportLeaf(node.name)
            if node.kind == .dir {
                pinned += 1
                guard pinned <= Self.maxPinnedDirectories else { throw SsyncClientError.invalidArgument }
                let parent = node.id, count = try await client.childCount(parentId: parent)
                let childPath = path + [Segment(id: parent, name: node.name)]
                guard count <= UInt64(Self.maxEntries - plan.count), count == 0 || childPath.count < Self.maxDepth else { throw SsyncClientError.invalidArgument }
                if count == 0 { try await entries.append(entry(for: node, path: childPath, client: client)) }
                let start = plan.count
                for pass in 0..<(count > 100 ? 2 : 1) {
                    var offset = 0
                    while offset < count {
                        try check(revision)
                        let limit = min(Int(count) - offset, 100)
                        let page = try await client.listChildren(parentId: parent, sort: .name, descending: false, offset: UInt32(offset), limit: UInt32(limit))
                        try check(revision); guard page.count == limit else { throw Drift() }
                        for child in page {
                            guard child.parentID == parent else { throw Drift() }
                            if pass == 0 {
                                guard visited.insert(child.id).inserted else { throw Drift() }
                                plan.append((child, childPath))
                            } else if plan[start + offset].node.id != child.id { throw Drift() }
                            offset += 1
                        }
                    }
                    try check(revision); guard try await client.childCount(parentId: parent) == count else { throw Drift() }
                }
            } else {
                try await entries.append(entry(for: node, path: path, client: client))
            }
            i += 1
        }
        try check(revision); return entries
    }
}
