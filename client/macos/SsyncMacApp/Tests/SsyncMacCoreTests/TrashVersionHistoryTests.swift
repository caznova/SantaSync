import Foundation
import Synchronization
import Testing

@testable import SsyncMacCore

@Suite("Trash & Version History codec")
struct TrashVersionHistoryCodecTests {
    private func line(_ r: DaemonRequest, id: UInt64 = 11) throws -> String {
        String(decoding: try NDJSONCodec.encodeRequest(id: id, r), as: UTF8.self)
    }

    @Test(arguments: [
        (DaemonRequest.versionHistoryLimit, #"{"id":11,"method":"version_history_limit","params":{}}"#),
        (.setVersionHistoryLimit(maxVersions: 7),
         #"{"id":11,"method":"set_version_history_limit","params":{"max_versions":7}}"#),
        (.trashNodes(ids: ["n1", "n2"]),
         #"{"id":11,"method":"trash_nodes","params":{"ids":["n1","n2"]}}"#),
        (.listTrash(offset: 0, limit: 50),
         #"{"id":11,"method":"list_trash","params":{"limit":50,"offset":0}}"#),
        (.restoreTrashNodes(ids: ["n1"]),
         #"{"id":11,"method":"restore_trash_nodes","params":{"ids":["n1"]}}"#),
        (.purgeTrashNodes(ids: ["n2"]),
         #"{"id":11,"method":"purge_trash_nodes","params":{"ids":["n2"]}}"#),
        (.emptyTrash, #"{"id":11,"method":"empty_trash","params":{}}"#),
        (.listNodeVersions(id: "abc123"),
         #"{"id":11,"method":"list_node_versions","params":{"id":"abc123"}}"#),
        (.listDeletedNodes(parentID: nil, query: nil, offset: 0, limit: 100),
         #"{"id":11,"method":"list_deleted_nodes","params":{"limit":100,"offset":0}}"#),
        (.listDeletedNodes(parentID: "p1", query: "report", offset: 10, limit: 25),
         #"{"id":11,"method":"list_deleted_nodes","params":{"limit":25,"offset":10,"parent_id":"p1","query":"report"}}"#),
        (.restoreNodeVersion(id: "abc123", versionSeq: 4),
         #"{"id":11,"method":"restore_node_version","params":{"id":"abc123","version_seq":4}}"#),
        (.readNodeVersionPreview(id: "abc123", versionSeq: 4, maxBytes: 4096),
         #"{"id":11,"method":"read_node_version_preview","params":{"id":"abc123","max_bytes":4096,"version_seq":4}}"#),
        (.exportNodeVersion(id: "abc123", versionSeq: 4, destPath: "/tmp/out.txt"),
         #"{"id":11,"method":"export_node_version","params":{"dest_path":"/tmp/out.txt","id":"abc123","version_seq":4}}"#),
    ])
    func encodesRequests(request: DaemonRequest, expected: String) throws {
        #expect(try line(request) == expected + "\n")
        #expect(DaemonRequest.allMethods.contains(request.method))
        #expect(!request.description.contains("/tmp"))
        #expect(!request.description.contains("report"))
    }
}

@MainActor
@Suite("Trash & Version History view model")
struct TrashVersionHistoryViewModelTests {
    @Test func trashRestoreEmptyAndPurgedVersionRecoveryAndWipe() async throws {
        let trashedStore = Mutex<[TrashItem]>([])
        let purgedStore = Mutex<[DeletedVaultNode]>([])
        let limitStore = Mutex<UInt32>(5)

        let transport = MockTransport { r in
            switch r {
            case .status:
                let tc = trashedStore.withLock { $0.count }
                return """
                {"vault_state":"unlocked","mounted":false,"mount_path":null,"server_url":"https://s.example","device_name":"Mac","head_seq":12,"pending_uploads":0,"syncing":false,"trash_count":\(tc)}
                """
            case .versionHistoryLimit:
                return #"{"max_versions":\#(limitStore.withLock { $0 })}"#
            case .setVersionHistoryLimit(let max):
                limitStore.withLock { $0 = max }
                return #"{"max_versions":\#(max)}"#
            case .trashNodes(let ids):
                trashedStore.withLock { list in
                    for id in ids {
                        list.append(
                            TrashItem(
                                node: VaultNode(id: id, name: "\(id).txt"),
                                originalParentID: VaultNode.rootID,
                                originalParentPath: "/Docs",
                                trashedSeq: 20,
                                trashedAtMs: 1_700_000_000_000
                            ))
                    }
                }
                return #"{"trashed_count":\#(ids.count),"head_seq":20}"#
            case .listTrash:
                let items = trashedStore.withLock { $0 }
                let data = try JSONEncoder().encode(TrashPage(items: items, total: UInt64(items.count)))
                return String(decoding: data, as: UTF8.self)
            case .emptyTrash:
                let count = trashedStore.withLock { list -> Int in
                    let removed = list
                    list.removeAll()
                    purgedStore.withLock { p in
                        for item in removed {
                            p.append(
                                DeletedVaultNode(
                                    id: item.node.id,
                                    name: item.node.displayName,
                                    kind: item.node.kind,
                                    size: item.node.size,
                                    mtimeMs: item.node.mtimeMs,
                                    deletedSeq: 25,
                                    deletedAtMs: 1_700_000_100_000,
                                    deviceName: "Mac",
                                    originalParentID: item.originalParentID,
                                    originalParentPath: item.originalParentPath,
                                    versionCount: 2
                                ))
                        }
                    }
                    return removed.count
                }
                return #"{"emptied_count":\#(count),"head_seq":25}"#
            case .listDeletedNodes(_, let query, _, _):
                let items = purgedStore.withLock { list in
                    if let query, !query.isEmpty {
                        return list.filter { $0.name.localizedCaseInsensitiveContains(query) }
                    }
                    return list
                }
                let data = try JSONEncoder().encode(DeletedNodePage(items: items, total: UInt64(items.count)))
                return String(decoding: data, as: UTF8.self)
            case .listNodeVersions(let id):
                let cap = limitStore.withLock { $0 }
                let all = [
                    VaultNodeVersion(
                        nodeID: id, versionSeq: 12, name: "\(id).txt", parentPath: "/Docs", size: 64,
                        isCurrentHead: false, lifecycle: .purged),
                    VaultNodeVersion(
                        nodeID: id, versionSeq: 5, name: "\(id).txt", parentPath: "/Docs", size: 32,
                        isCurrentHead: false, lifecycle: .purged),
                ]
                let clipped = Array(all.prefix(Int(cap)))
                let data = try JSONEncoder().encode(NodeVersionList(items: clipped, maxVersions: cap))
                return String(decoding: data, as: UTF8.self)
            case .restoreNodeVersion(let id, _):
                purgedStore.withLock { $0.removeAll { $0.id == id } }
                return MockTransport.node(id, name: "\(id).txt")
            default:
                return MockTransport.defaultResult(r)
            }
        }

        let prefs = AppPreferences(defaults: freshDefaults())
        prefs.rememberWithTouchID = false
        let vm = VaultViewModel(
            transport: transport, sessionStore: MockSessionStore(), preferences: prefs, workspace: MockWorkspace())
        let browser = VaultBrowserViewModel(vault: vm, localFreeBytes: { 10_000 })
        browser.autoDownloadPins = false

        await vm.start()
        await browser.didUnlock()

        let target = VaultNode(id: "doc1", name: "doc1.txt")
        #expect(await browser.trashNodes([target]))
        #expect(browser.trashItems.count == 1)
        #expect(browser.trashItems.first?.originalParentPath == "/Docs")

        #expect(await browser.setVersionHistoryLimit(3))
        #expect(browser.versionHistoryLimit == 3)

        #expect(await browser.emptyTrash())
        #expect(browser.trashItems.isEmpty)
        #expect(browser.deletedItems.count == 1)
        #expect(browser.deletedItems.first?.id == "doc1")

        let versions = try await browser.listNodeVersions(id: "doc1")
        #expect(versions.items.count == 2)
        #expect(versions.maxVersions == 3)

        let revived = await browser.restoreNodeVersion(id: "doc1", versionSeq: 5, displayName: "doc1.txt")
        #expect(revived?.id == "doc1")
        #expect(browser.deletedItems.isEmpty)

        // Wipe on lock drops all decrypted Trash, Deleted History, and Version Limit state.
        browser.wipe()
        #expect(browser.trashItems.isEmpty)
        #expect(browser.deletedItems.isEmpty)
        #expect(browser.versionHistoryLimit == VersionHistoryLimits.defaultMaxVersions)
    }

    @Test func loadMoreDeletedNodesUsesSearchedDeletedQueryNotUnappliedDraft() async throws {
        let queriesSeen = Mutex<[(query: String?, offset: UInt32)]>([])
        let transport = MockTransport { r in
            switch r {
            case .status:
                return MockTransport.status("unlocked")
            case .listDeletedNodes(_, let query, let offset, let limit):
                queriesSeen.withLock { $0.append((query, offset)) }
                let total = 150
                let start = Int(offset)
                let end = min(total, start + Int(limit))
                let items = (start..<end).map { i in
                    DeletedVaultNode(
                        id: "del-\(i)",
                        name: "report-\(i).pdf",
                        kind: .file,
                        size: 100,
                        mtimeMs: 1_700_000_000_000,
                        deletedSeq: UInt64(i + 1),
                        deletedAtMs: 1_700_000_100_000,
                        deviceName: "Mac",
                        originalParentID: VaultNode.rootID,
                        originalParentPath: "/",
                        versionCount: 1
                    )
                }
                let data = try JSONEncoder().encode(DeletedNodePage(items: items, total: UInt64(total)))
                return String(decoding: data, as: UTF8.self)
            default:
                return MockTransport.defaultResult(r)
            }
        }
        let prefs = AppPreferences(defaults: freshDefaults())
        prefs.rememberWithTouchID = false
        let vm = VaultViewModel(
            transport: transport, sessionStore: MockSessionStore(), preferences: prefs, workspace: MockWorkspace())
        let browser = VaultBrowserViewModel(vault: vm, localFreeBytes: { 10_000 })
        browser.autoDownloadPins = false

        await vm.start()
        await browser.didUnlock()

        browser.deletedSearchQuery = "  report  "
        await browser.refreshDeletedNodes()
        #expect(browser.searchedDeletedQuery == "report")
        #expect(browser.deletedItems.count == 100)
        #expect(browser.hasMoreDeleted)

        // User edits text field without refreshing yet, then clicks Load More.
        browser.deletedSearchQuery = "unsubmitted-draft"
        await browser.loadMoreDeletedNodes()
        #expect(browser.deletedItems.count == 150)

        let calls = queriesSeen.withLock { $0 }
        #expect(calls.count == 2)
        #expect(calls[0].query == "report" && calls[0].offset == 0)
        #expect(calls[1].query == "report" && calls[1].offset == 100)
    }
}
