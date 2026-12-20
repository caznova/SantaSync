import Darwin
import Foundation

/// Sidebar sections of the Vault Browser window.
public enum BrowserSection: String, Sendable, Hashable, CaseIterable, Identifiable {
    case files
    case search
    case pins
    case trash
    case storage

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .files: "Files"
        case .search: "Search"
        case .pins: "Offline Pins"
        case .trash: "Trash"
        case .storage: "Storage & Server"
        }
    }

    public var symbol: String {
        switch self {
        case .files: "folder"
        case .search: "magnifyingglass"
        case .pins: "pin"
        case .trash: "trash"
        case .storage: "internaldrive"
        }
    }
}

/// Decrypted preview of the selected file. Held in memory only and never written to disk.
public struct FilePreviewData: Sendable, Hashable {
    public enum Content: Sendable, Hashable {
        /// Encoded image bytes (decoded by the view).
        case image(Data)
        case text(String)
        /// Nothing to render; the inspector shows metadata (and the thumbnail when there is one).
        case unavailable(String)
    }

    public var nodeID: String
    public var content: Content
    public var mime: String
    public var size: UInt64
    public var truncated: Bool

    public init(nodeID: String, content: Content, mime: String, size: UInt64, truncated: Bool) {
        self.nodeID = nodeID
        self.content = content
        self.mime = mime
        self.size = size
        self.truncated = truncated
    }
}

/// Live state of a "Download Now" run over all pins.
public struct PinDownloadStatus: Sendable, Hashable {
    public var downloadedBytes: UInt64
    public var remainingBytes: UInt64
    public var remainingFiles: UInt64
    public var failedFiles: UInt64

    public init(downloadedBytes: UInt64 = 0, remainingBytes: UInt64 = 0, remainingFiles: UInt64 = 0, failedFiles: UInt64 = 0) {
        self.downloadedBytes = downloadedBytes
        self.remainingBytes = remainingBytes
        self.remainingFiles = remainingFiles
        self.failedFiles = failedFiles
    }

    public var fraction: Double {
        let total = downloadedBytes &+ remainingBytes
        return total == 0 ? 0 : min(1, Double(downloadedBytes) / Double(total))
    }
}

/// State behind the Vault Browser window: folders, search, thumbnails, preview, offline pins and storage policy.
///
/// Everything it holds is decrypted vault metadata or content, so all of it is wiped the moment the vault stops
/// being unlocked (`VaultViewModel.onScreenChange`), and late replies from before the wipe are dropped.
@MainActor
public final class VaultBrowserViewModel: ObservableObject {
    public static let pageSize: UInt32 = 200
    public static let searchPageSize: UInt32 = 100
    public static let pinPageSize: UInt32 = 200
    /// Largest single-RPC preview read (images); larger images up to `maxLargeImagePreviewBytes` stream by range.
    public static let maxPreviewBytes: UInt32 = 8 * 1024 * 1024
    public static let maxLargeImagePreviewBytes: UInt64 = 256 * 1024 * 1024
    private static let previewRangeChunk: UInt32 = 2 * 1024 * 1024
    public static let maxTextPreviewBytes: UInt32 = 256 * 1024
    /// Bytes per `pin_download_step` call; small enough that Stop reacts quickly.
    public static let pinStepBytes: UInt64 = 32 * 1024 * 1024
    /// Slack added to an eviction after `no_space`, like Android's `DownloadGuard`.
    public static let evictionSlack: UInt64 = 16 * 1024 * 1024
    public static let maxCachedThumbnails = 600
    public static let maxConcurrentThumbnails = 6

    // MARK: Navigation

    @Published public var section: BrowserSection = .files {
        didSet {
            if oldValue != section { clearSelection() }
        }
    }
    @Published public private(set) var currentFolderId: String = VaultNode.rootID
    /// Folders from the first one under the root down to the current folder (empty at the root).
    @Published public private(set) var breadcrumbs: [VaultNode] = []
    @Published public private(set) var items: [VaultNode] = []
    @Published public private(set) var total: UInt64 = 0
    @Published public private(set) var isLoading = false
    @Published public private(set) var loadError: String?
    @Published public private(set) var sortKey: SortKey
    @Published public private(set) var descending: Bool
    @Published public var viewMode: BrowserViewMode {
        didSet { preferences.browserViewMode = viewMode }
    }

    // MARK: Search

    @Published public var searchQuery = ""
    @Published public private(set) var searchResults: [VaultNode] = []
    @Published public private(set) var isSearching = false
    @Published public private(set) var searchHasMore = false
    /// The query the results belong to (empty when none ran).
    @Published public private(set) var searchedQuery = ""

    // MARK: Thumbnails & preview

    @Published public private(set) var thumbnailCache: [String: Data] = [:]
    /// The single selected node (shown in the Inspector); nil when nothing or several items are selected.
    @Published public private(set) var selectedNode: VaultNode?
    /// Every selected item of the Files (or Search) list. Kept in sync with `selectedNode`.
    @Published public private(set) var selectedIDs: Set<String> = []
    /// Anchor for ⇧-click range selection in the grid.
    public private(set) var selectionAnchorID: String?
    @Published public private(set) var selectedPreview: FilePreviewData?
    @Published public private(set) var isLoadingPreview = false

    // MARK: Cut & move

    /// Items marked with Cut (⌘X), waiting for Move Items Here (⌥⌘V). Cleared on lock.
    @Published public private(set) var cutNodeIDs: Set<String> = []
    /// The cut nodes as last seen (so a paste still works after navigating to another folder).
    public private(set) var cutNodes: [VaultNode] = []

    // MARK: History

    /// Folders visited before the current one (most recent last).
    @Published public private(set) var backStack: [String] = []
    /// Folders left with Back (most recent last).
    @Published public private(set) var forwardStack: [String] = []

    // MARK: Pins & storage

    @Published public private(set) var pins: [PinInfo] = []
    @Published public private(set) var pinTotal: UInt64 = 0
    @Published public private(set) var isDownloadingPins = false
    @Published public private(set) var pinDownload: PinDownloadStatus?
    /// Set when downloads stopped because the reserve could not be kept even after evicting cache.
    @Published public private(set) var pausedForSpace = false
    @Published public private(set) var isApplyingReserve = false

    // MARK: Trash & Version History

    public static let trashPageSize: UInt32 = 200
    public static let deletedPageSize: UInt32 = 100
    @Published public private(set) var trashItems: [TrashItem] = []
    @Published public private(set) var trashTotal: UInt64 = 0
    @Published public private(set) var isLoadingTrash = false
    @Published public private(set) var deletedItems: [DeletedVaultNode] = []
    @Published public private(set) var deletedTotal: UInt64 = 0
    @Published public var deletedSearchQuery = ""
    @Published public private(set) var searchedDeletedQuery = ""
    @Published public private(set) var isLoadingDeleted = false
    @Published public private(set) var versionHistoryLimit: UInt32 = VersionHistoryLimits.defaultMaxVersions
    @Published public private(set) var isApplyingVersionLimit = false

    /// Continue pin downloads after a pin is added and after a sync that changed something.
    public var autoDownloadPins = true

    public let vault: VaultViewModel
    public var preferences: AppPreferences { vault.preferences }
    private var transport: any DaemonTransport { vault.transport }
    private let localFreeBytes: @Sendable () -> UInt64?

    /// Bumped on every wipe and every navigation; replies for an older value are dropped.
    private var generation: UInt64 = 0
    private var folderGeneration: UInt64 = 0
    private var searchGeneration: UInt64 = 0
    private var trashGeneration: UInt64 = 0
    private var deletedGeneration: UInt64 = 0
    private var thumbnailOrder: [String] = []
    private var thumbnailsInFlight: Set<String> = []
    private var activeThumbnailRPCs = 0
    private var thumbnailWaiters: [(id: UUID, continuation: CheckedContinuation<Bool, Never>)] = []
    private var stopRequested = false
    private var unlockTask: Task<Void, Never>?

    public init(vault: VaultViewModel, localFreeBytes: @escaping @Sendable () -> UInt64? = VaultBrowserViewModel.homeVolumeFreeBytes) {
        self.vault = vault
        self.localFreeBytes = localFreeBytes
        sortKey = vault.preferences.browserSort
        descending = vault.preferences.browserDescending
        viewMode = vault.preferences.browserViewMode
        vault.onScreenChange = { [weak self] screen in self?.screenChanged(screen) }
        vault.onContentChanged = { [weak self] in
            guard let self else { return }
            Task { await self.contentChanged() }
        }
    }

    // MARK: Derived

    public var isUnlocked: Bool { vault.screen == .unlocked }
    public var currentGeneration: UInt64 { generation }
    public var currentFolder: VaultNode? { breadcrumbs.last }
    public var currentFolderName: String { currentFolder?.displayName ?? "Vault" }
    public var hasMore: Bool { UInt64(items.count) < total }
    public var pinCount: UInt64 { max(pinTotal, vault.status?.pinCount ?? 0) }
    public var trashCount: UInt64 { max(trashTotal, vault.status?.trashCount ?? 0) }
    public var hasMoreTrash: Bool { UInt64(trashItems.count) < trashTotal }
    public var hasMoreDeleted: Bool { UInt64(deletedItems.count) < deletedTotal }
    /// Vault path of the current folder, `/` at the root (used as the upload target).
    public var currentRemotePath: String { "/" + breadcrumbs.map(\.displayName).joined(separator: "/") }
    public var freeBytes: UInt64? { vault.status?.freeBytes ?? localFreeBytes() }
    public var enforcedReserveBytes: UInt64? { vault.status?.spaceReserveBytes }
    public var canGoBack: Bool { !backStack.isEmpty }
    public var canGoForward: Bool { !forwardStack.isEmpty }

    /// The selected nodes in list order (from the folder listing, then search results).
    public var selectedNodes: [VaultNode] {
        guard !selectedIDs.isEmpty else { return [] }
        var seen: Set<String> = []
        var out: [VaultNode] = []
        for n in items + searchResults where selectedIDs.contains(n.id) && !seen.contains(n.id) {
            seen.insert(n.id)
            out.append(n)
        }
        if let s = selectedNode, !seen.contains(s.id), selectedIDs.contains(s.id) { out.append(s) }
        return out
    }

    /// Sum of the sizes of the selected files (folders count as 0).
    public var selectedTotalBytes: UInt64 {
        selectedNodes.reduce(0) { $0 &+ ($1.isDirectory ? 0 : $1.size) }
    }

    public nonisolated static func homeVolumeFreeBytes() -> UInt64? {
        let url = FileManager.default.homeDirectoryForCurrentUser
        guard let v = try? url.resourceValues(forKeys: [.volumeAvailableCapacityForImportantUsageKey]),
            let n = v.volumeAvailableCapacityForImportantUsage, n >= 0
        else { return nil }
        return UInt64(n)
    }

    // MARK: Lifecycle

    private func screenChanged(_ screen: VaultScreen) {
        if screen == .unlocked {
            unlockTask = Task { await self.loadAfterUnlock() }
        } else {
            wipe()
        }
    }

    /// Drops every decrypted name, thumbnail and byte held for the UI.
    public func wipe() {
        generation &+= 1
        folderGeneration &+= 1
        searchGeneration &+= 1
        trashGeneration &+= 1
        deletedGeneration &+= 1
        stopRequested = true
        unlockTask?.cancel()
        unlockTask = nil
        items = []
        total = 0
        breadcrumbs = []
        currentFolderId = VaultNode.rootID
        searchResults = []
        searchQuery = ""
        searchedQuery = ""
        searchHasMore = false
        isSearching = false
        pins = []
        pinTotal = 0
        pinDownload = nil
        isDownloadingPins = false
        trashItems = []
        trashTotal = 0
        isLoadingTrash = false
        deletedItems = []
        deletedTotal = 0
        deletedSearchQuery = ""
        searchedDeletedQuery = ""
        isLoadingDeleted = false
        versionHistoryLimit = VersionHistoryLimits.defaultMaxVersions
        isApplyingVersionLimit = false
        thumbnailCache = [:]
        thumbnailOrder = []
        thumbnailsInFlight = []
        let waiters = thumbnailWaiters
        thumbnailWaiters = []
        activeThumbnailRPCs = 0
        for w in waiters { w.continuation.resume(returning: false) }
        selectedNode = nil
        selectedIDs = []
        selectionAnchorID = nil
        selectedPreview = nil
        isLoadingPreview = false
        cutNodeIDs = []
        cutNodes = []
        backStack = []
        forwardStack = []
        isLoading = false
        loadError = nil
        pausedForSpace = false
    }

    /// Loads the root folder and the pins after an unlock (waits for the load started by the unlock itself).
    public func didUnlock() async {
        if let unlockTask {
            await unlockTask.value
        } else {
            await loadAfterUnlock()
        }
    }

    private func loadAfterUnlock() async {
        guard isUnlocked else { return }
        await openFolder(VaultNode.rootID)
        await refreshPins()
    }

    /// Refreshes what is on screen after a sync changed the index or an upload finished.
    public func contentChanged() async {
        guard isUnlocked else { return }
        await reloadCurrentFolder()
        if !searchedQuery.isEmpty { await runSearch() }
        if !cutNodes.isEmpty { await pruneMissingCutNodes() }
        if section == .trash {
            await refreshTrash()
            await refreshDeletedNodes()
        }
        await refreshPins()
        if autoDownloadPins && pinCount > 0 && !isDownloadingPins && !pausedForSpace {
            await downloadPinsNow()
        }
    }

    // MARK: Folders

    /// Opens folder `id`. A move to a different folder is recorded for Back unless `recordHistory` is false.
    public func openFolder(_ id: String, select: VaultNode? = nil, recordHistory: Bool = true) async {
        guard isUnlocked else { return }
        if id != currentFolderId {
            if recordHistory {
                backStack.append(currentFolderId)
                forwardStack.removeAll()
            }
            if select == nil { clearSelection() }
        }
        folderGeneration &+= 1
        let fg = folderGeneration
        let g = generation
        currentFolderId = id
        items = []
        total = 0
        loadError = nil
        isLoading = true
        defer { if fg == folderGeneration { isLoading = false } }
        do {
            var crumbs: [VaultNode] = []
            if id != VaultNode.rootID {
                async let chain = transport.ancestors(id: id)
                async let node = transport.getNode(id: id)
                crumbs = try await chain.items.filter { !$0.isRoot } + [node]
            }
            let page = try await transport.listChildren(
                parentID: id, sort: sortKey, descending: descending, offset: 0, limit: Self.pageSize)
            guard g == generation, fg == folderGeneration else { return }
            breadcrumbs = crumbs
            items = page.items
            total = page.total
            if let select { self.select(select) }
        } catch {
            guard g == generation, fg == folderGeneration else { return }
            fail(error, inline: true)
        }
    }

    public func open(_ node: VaultNode) async {
        if node.isDirectory {
            await openFolder(node.id)
        } else {
            select(node)
        }
    }

    /// Enclosing folder (⌘↑).
    public func goUp() async {
        guard !breadcrumbs.isEmpty else { return }
        let parent = breadcrumbs.count >= 2 ? breadcrumbs[breadcrumbs.count - 2].id : VaultNode.rootID
        await openFolder(parent)
    }

    /// Goes back to the previously visited folder.
    public func goBack() async {
        guard let target = backStack.popLast() else { return }
        forwardStack.append(currentFolderId)
        await openFolder(target, recordHistory: false)
    }

    /// Goes forward again after `goBack`.
    public func goForward() async {
        guard let target = forwardStack.popLast() else { return }
        backStack.append(currentFolderId)
        await openFolder(target, recordHistory: false)
    }

    public func reloadCurrentFolder() async {
        let oldByID = Dictionary(uniqueKeysWithValues: items.map { ($0.id, $0) })
        let keep = selectedNode
        await openFolder(currentFolderId, recordHistory: false)
        guard isUnlocked else { return }
        for fresh in items {
            if let old = oldByID[fresh.id], Self.contentMetadataChanged(from: old, to: fresh) {
                invalidateThumbnail(for: fresh.id)
            }
        }
        guard section == .files else { return }
        let presentIDs = Set(items.map(\.id))
        let surviving = selectedIDs.intersection(presentIDs)
        if surviving != selectedIDs {
            selectedIDs = surviving
            if let anchor = selectionAnchorID, !surviving.contains(anchor) {
                selectionAnchorID = surviving.first
            }
        }
        if let keep {
            if let fresh = items.first(where: { $0.id == keep.id }), surviving.contains(fresh.id) {
                if Self.contentMetadataChanged(from: keep, to: fresh)
                    || (!fresh.isDirectory && selectedPreview == nil && !isLoadingPreview)
                {
                    setPrimary(fresh)
                } else {
                    selectedNode = fresh
                }
            } else if surviving.count == 1, let onlyID = surviving.first,
                let onlyNode = items.first(where: { $0.id == onlyID })
            {
                setPrimary(onlyNode)
            } else {
                setPrimary(nil)
            }
        } else if surviving.count == 1, let onlyID = surviving.first,
            let onlyNode = items.first(where: { $0.id == onlyID })
        {
            setPrimary(onlyNode)
        }
    }

    public func loadMore() async {
        guard isUnlocked, hasMore, !isLoading else { return }
        let g = generation
        let fg = folderGeneration
        isLoading = true
        defer { if fg == folderGeneration { isLoading = false } }
        do {
            let page = try await transport.listChildren(
                parentID: currentFolderId, sort: sortKey, descending: descending,
                offset: UInt32(clamping: items.count), limit: Self.pageSize)
            guard g == generation, fg == folderGeneration else { return }
            let known = Set(items.map(\.id))
            items.append(contentsOf: page.items.filter { !known.contains($0.id) })
            total = page.total
        } catch {
            guard g == generation, fg == folderGeneration else { return }
            fail(error, inline: false)
        }
    }

    public func setSort(_ key: SortKey, descending: Bool? = nil) async {
        sortKey = key
        if let descending { self.descending = descending }
        preferences.browserSort = sortKey
        preferences.browserDescending = self.descending
        await reloadCurrentFolder()
    }

    public func setDescending(_ value: Bool) async {
        await setSort(sortKey, descending: value)
    }

    // MARK: Search

    /// Runs `searchQuery` (names of files and folders only) from the first page.
    public func runSearch() async {
        let q = searchQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        searchGeneration &+= 1
        let sg = searchGeneration
        let g = generation
        guard isUnlocked, !q.isEmpty else {
            searchResults = []
            searchedQuery = ""
            searchHasMore = false
            isSearching = false
            return
        }
        isSearching = true
        defer { if sg == searchGeneration { isSearching = false } }
        do {
            let oldByID = Dictionary(uniqueKeysWithValues: searchResults.map { ($0.id, $0) })
            let keep = selectedNode
            let r = try await transport.search(query: q, offset: 0, limit: Self.searchPageSize)
            guard g == generation, sg == searchGeneration else { return }
            searchResults = r.items
            searchedQuery = q
            searchHasMore = r.items.count >= Int(Self.searchPageSize)
            for fresh in searchResults {
                if let old = oldByID[fresh.id], Self.contentMetadataChanged(from: old, to: fresh) {
                    invalidateThumbnail(for: fresh.id)
                }
            }
            if section == .search {
                let presentIDs = Set(searchResults.map(\.id))
                let surviving = selectedIDs.intersection(presentIDs)
                if surviving != selectedIDs {
                    selectedIDs = surviving
                    if let anchor = selectionAnchorID, !surviving.contains(anchor) {
                        selectionAnchorID = surviving.first
                    }
                }
                if let keep {
                    if let fresh = searchResults.first(where: { $0.id == keep.id }), surviving.contains(fresh.id) {
                        if Self.contentMetadataChanged(from: keep, to: fresh)
                            || (!fresh.isDirectory && selectedPreview == nil && !isLoadingPreview)
                        {
                            setPrimary(fresh)
                        } else {
                            selectedNode = fresh
                        }
                    } else if surviving.count == 1, let onlyID = surviving.first,
                        let onlyNode = searchResults.first(where: { $0.id == onlyID })
                    {
                        setPrimary(onlyNode)
                    } else {
                        setPrimary(nil)
                    }
                } else if surviving.count == 1, let onlyID = surviving.first,
                    let onlyNode = searchResults.first(where: { $0.id == onlyID })
                {
                    setPrimary(onlyNode)
                }
            }
        } catch {
            guard g == generation, sg == searchGeneration else { return }
            fail(error, inline: false)
        }
    }

    public func loadMoreSearch() async {
        guard isUnlocked, searchHasMore, !isSearching, !searchedQuery.isEmpty else { return }
        let sg = searchGeneration
        let g = generation
        isSearching = true
        defer { if sg == searchGeneration { isSearching = false } }
        do {
            let r = try await transport.search(
                query: searchedQuery, offset: UInt32(clamping: searchResults.count), limit: Self.searchPageSize)
            guard g == generation, sg == searchGeneration else { return }
            let known = Set(searchResults.map(\.id))
            searchResults.append(contentsOf: r.items.filter { !known.contains($0.id) })
            searchHasMore = r.items.count >= Int(Self.searchPageSize)
        } catch {
            guard g == generation, sg == searchGeneration else { return }
            fail(error, inline: false)
        }
    }

    public func clearSearch() {
        searchGeneration &+= 1
        searchQuery = ""
        searchedQuery = ""
        searchResults = []
        searchHasMore = false
        isSearching = false
    }

    /// Opens the folder that holds `node` in the Files pane and selects it.
    public func openContainingFolder(_ node: VaultNode) async {
        section = .files
        await openFolder(node.parentID, select: node)
    }

    // MARK: Selection & preview

    /// Selects exactly `node` (or nothing).
    public func select(_ node: VaultNode?) {
        selectedIDs = node.map { [$0.id] } ?? []
        selectionAnchorID = node?.id
        setPrimary(node)
    }

    /// Replaces the selection with `ids` (e.g. from a multi-selection `Table`).
    public func setSelection(_ ids: Set<String>) {
        guard ids != selectedIDs else { return }
        selectedIDs = ids
        if ids.count == 1, let id = ids.first {
            selectionAnchorID = id
            let node = items.first(where: { $0.id == id }) ?? searchResults.first(where: { $0.id == id })
            if node?.id != selectedNode?.id { setPrimary(node) }
        } else if selectedNode != nil {
            setPrimary(nil)
        }
    }

    /// ⌘-click: adds or removes `node` from the selection.
    public func toggleSelection(_ node: VaultNode) {
        var ids = selectedIDs
        if ids.contains(node.id) { ids.remove(node.id) } else { ids.insert(node.id) }
        setSelection(ids)
        selectionAnchorID = node.id
    }

    /// ⇧-click: selects every item of the folder between the anchor and `node`.
    public func extendSelection(to node: VaultNode) {
        guard let anchor = selectionAnchorID, let a = items.firstIndex(where: { $0.id == anchor }),
            let b = items.firstIndex(where: { $0.id == node.id })
        else {
            select(node)
            return
        }
        let range = min(a, b)...max(a, b)
        let anchorKeep = selectionAnchorID
        setSelection(Set(items[range].map(\.id)))
        selectionAnchorID = anchorKeep
    }

    /// ⌘A: selects every item listed in the current folder.
    public func selectAll() {
        let ids = Set(items.map(\.id))
        setSelection(ids)
        if ids.count == 1, let id = ids.first { selectionAnchorID = id }
    }

    /// Non-directory items of the visible list (folder or search results), for Previous / Next in the lightbox.
    public var previewableFiles: [VaultNode] {
        let source = section == .search ? searchResults : items
        return source.filter { !$0.isDirectory }
    }

    // MARK: Cut & paste move

    /// ⌘X: marks the selection to be moved by the next Move Items Here.
    public func cutSelection() {
        let nodes = selectedNodes
        guard isUnlocked, !nodes.isEmpty else { return }
        cutNodes = nodes
        cutNodeIDs = Set(nodes.map(\.id))
    }

    public func clearCut() {
        cutNodeIDs = []
        cutNodes = []
    }

    /// True when the cut items can be moved into the current folder.
    public var canPasteMove: Bool {
        guard isUnlocked, !cutNodes.isEmpty else { return false }
        let target = currentFolderId
        if cutNodes.contains(where: { $0.id == target }) { return false }
        if breadcrumbs.contains(where: { cutNodeIDs.contains($0.id) }) { return false }
        return !cutNodes.allSatisfy { $0.parentID == target }
    }

    /// ⌥⌘V: moves the cut items into the current folder. Clears the cut on success.
    @discardableResult
    public func pasteMoveIntoCurrentFolder() async -> Bool {
        guard isUnlocked, !cutNodes.isEmpty else { return false }
        if breadcrumbs.contains(where: { cutNodeIDs.contains($0.id) }) {
            vault.showError("A folder can’t be moved into itself.")
            return false
        }
        let nodes = cutNodes
        let ok = await moveNodes(nodes, to: currentFolderId)
        if ok { clearCut() }
        return ok
    }

    /// Moves the nodes with `ids` (from a drag) into `targetID`. Nodes are resolved from the visible lists.
    @discardableResult
    public func moveDropped(ids: [String], to targetID: String) async -> Bool {
        guard isUnlocked else { return false }
        var byID: [String: VaultNode] = [:]
        for n in cutNodes + searchResults + items { byID[n.id] = n }
        let nodes = ids.compactMap { byID[$0] }
        guard !nodes.isEmpty else { return false }
        let path = breadcrumbs.firstIndex(where: { $0.id == targetID }).map { breadcrumbs[...$0].map(\.id) } ?? []
        if let problem = MoveValidation.problem(moving: nodes, into: targetID, targetPath: path) {
            if !nodes.allSatisfy({ $0.parentID == targetID }) { vault.showError(problem) }
            return false
        }
        return await moveNodes(nodes, to: targetID)
    }

    // MARK: Folder tree & ranged reads

    /// Every subfolder of `parentID`, paging through `list_children` (for the Move sheet).
    public func listSubfolders(in parentID: String) async throws -> [VaultNode] {
        guard isUnlocked else { throw DaemonError(code: .locked, message: "") }
        var out: [VaultNode] = []
        var offset: UInt32 = 0
        while true {
            let page = try await transport.listChildren(
                parentID: parentID, sort: .name, descending: false, offset: offset, limit: Self.pageSize)
            out.append(contentsOf: page.items.filter(\.isDirectory))
            offset = offset &+ UInt32(clamping: page.items.count)
            // Folders sort first: once a page holds files, no folders follow.
            if page.items.isEmpty || UInt64(offset) >= page.total || page.items.contains(where: { !$0.isDirectory }) {
                break
            }
        }
        return out
    }

    /// Decrypted bytes `offset..<offset+length` of file `id`, held in memory only.
    public func readFileRange(id: String, offset: UInt64, length: UInt32) async throws -> FileRangeResult {
        guard isUnlocked else { throw DaemonError(code: .locked, message: "") }
        return try await guardedDownload { try await self.transport.readFileRange(id: id, offset: offset, length: length) }
    }

    public func clearSelection() {
        selectedIDs = []
        selectionAnchorID = nil
        if selectedNode != nil { setPrimary(nil) }
    }

    private func setPrimary(_ node: VaultNode?) {
        selectedNode = node
        selectedPreview = nil
        isLoadingPreview = false
        guard let node, !node.isDirectory else { return }
        Task { await loadPreview(for: node) }
    }

    public func loadPreview(for node: VaultNode) async {
        guard isUnlocked, !node.isDirectory else { return }
        let g = generation
        if node.isImage && node.size > UInt64(Self.maxPreviewBytes) && node.size <= Self.maxLargeImagePreviewBytes {
            isLoadingPreview = true
            defer { if g == generation, selectedNode?.id == node.id { isLoadingPreview = false } }
            do {
                var data = Data()
                data.reserveCapacity(Int(clamping: node.size))
                var offset: UInt64 = 0
                var total = node.size
                var mime = node.mime
                while offset < total {
                    let len = UInt32(min(UInt64(Self.previewRangeChunk), total - offset))
                    let r = try await readFileRange(id: node.id, offset: offset, length: len)
                    guard g == generation, selectedNode?.id == node.id else { return }
                    if r.size > 0 { total = r.size }
                    if !r.mime.isEmpty { mime = r.mime }
                    let chunk = r.data
                    data.append(chunk)
                    offset += UInt64(chunk.count)
                    if r.eof || chunk.isEmpty { break }
                }
                selectedPreview = FilePreviewData(
                    nodeID: node.id, content: .image(data), mime: mime, size: total, truncated: false)
            } catch {
                guard g == generation, selectedNode?.id == node.id else { return }
                selectedPreview = FilePreviewData(
                    nodeID: node.id, content: .unavailable(UserMessages.describe(error)), mime: node.mime,
                    size: node.size, truncated: false)
                if let e = error as? DaemonError, e.code == .locked { vault.report(e) }
            }
            return
        }
        let maxBytes: UInt32
        if node.isText {
            maxBytes = Self.maxTextPreviewBytes
        } else if node.isImage && node.size <= UInt64(Self.maxPreviewBytes) {
            maxBytes = Self.maxPreviewBytes
        } else {
            let reason =
                node.isImage
                ? "This image exceeds the in-memory preview limit (\(UserMessages.bytes(Self.maxLargeImagePreviewBytes)))."
                : "No preview for this kind of file."
            selectedPreview = FilePreviewData(
                nodeID: node.id, content: .unavailable(reason), mime: node.mime, size: node.size, truncated: false)
            if node.hasThumb { await loadThumbnail(for: node) }
            return
        }
        isLoadingPreview = true
        defer { if g == generation, selectedNode?.id == node.id { isLoadingPreview = false } }
        do {
            let r = try await guardedDownload { try await self.transport.readFilePreview(id: node.id, maxBytes: maxBytes) }
            guard g == generation, selectedNode?.id == node.id else { return }
            guard let data = Data(base64Encoded: r.dataB64) else {
                throw DaemonError(code: .protocol, message: "")
            }
            let content: FilePreviewData.Content
            if node.isText {
                if data.contains(0) {
                    content = .unavailable("This file does not look like text.")
                } else {
                    content = .text(String(decoding: data, as: UTF8.self))
                }
            } else if r.truncated {
                content = .unavailable("The image could not be read in full. Export a copy to view it.")
            } else {
                content = .image(data)
            }
            selectedPreview = FilePreviewData(
                nodeID: node.id, content: content, mime: r.mime.isEmpty ? node.mime : r.mime, size: r.size,
                truncated: r.truncated)
        } catch {
            guard g == generation, selectedNode?.id == node.id else { return }
            selectedPreview = FilePreviewData(
                nodeID: node.id, content: .unavailable(UserMessages.describe(error)), mime: node.mime, size: node.size,
                truncated: false)
            if let e = error as? DaemonError, e.code == .locked { vault.report(e) }
        }
    }

    // MARK: File Explorer actions

    /// Creates a folder named `name` in the current folder and selects it.
    @discardableResult
    public func createFolder(named name: String) async -> VaultNode? {
        guard isUnlocked, !vault.refuseIfReadOnly("create folders") else { return nil }
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        if let problem = NodeNameValidation.problem(trimmed) {
            vault.showError(problem)
            return nil
        }
        let g = generation
        let parent = currentFolderId
        do {
            let node = try await transport.createFolder(parentID: parent, name: trimmed)
            guard g == generation else { return nil }
            if currentFolderId == parent { await reloadCurrentFolder() }
            select(items.first(where: { $0.id == node.id }) ?? node)
            vault.showInfo("Created folder “\(node.displayName)”.")
            return node
        } catch {
            guard g == generation else { return nil }
            vault.report(error)
            return nil
        }
    }

    /// Renames `node` to `newName`. Returns true when the helper accepted it.
    @discardableResult
    public func renameNode(_ node: VaultNode, to newName: String) async -> Bool {
        guard isUnlocked, !vault.refuseIfReadOnly("rename items") else { return false }
        let trimmed = newName.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed == node.displayName { return true }
        if let problem = NodeNameValidation.problem(trimmed) {
            vault.showError(problem)
            return false
        }
        let g = generation
        do {
            let updated = try await transport.renameNode(id: node.id, newName: trimmed)
            guard g == generation else { return false }
            replace(updated)
            await reloadCurrentFolder()
            if !searchedQuery.isEmpty { await runSearch() }
            vault.showInfo("Renamed to “\(updated.displayName)”.")
            return true
        } catch {
            guard g == generation else { return false }
            vault.report(error)
            return false
        }
    }

    /// Deletes `nodes` from the vault (on every device). Returns true on success.
    @discardableResult
    public func deleteNodes(_ nodes: [VaultNode]) async -> Bool {
        guard isUnlocked, !nodes.isEmpty, !vault.refuseIfReadOnly("delete items") else { return false }
        let ids = nodes.map(\.id)
        let g = generation
        do {
            let r = try await transport.deleteNodes(ids: ids)
            guard g == generation else { return false }
            let gone = Set(ids)
            for id in gone { invalidateThumbnail(for: id) }
            items.removeAll { gone.contains($0.id) }
            searchResults.removeAll { gone.contains($0.id) }
            setSelection(selectedIDs.subtracting(gone))
            if let s = selectedNode, gone.contains(s.id) { setPrimary(nil) }
            if !cutNodeIDs.isDisjoint(with: gone) {
                cutNodeIDs.subtract(gone)
                cutNodes.removeAll { gone.contains($0.id) }
            }
            // Deleting a folder on the current path leaves it; go to the nearest surviving ancestor.
            if let i = breadcrumbs.firstIndex(where: { gone.contains($0.id) }) {
                let target = i == 0 ? VaultNode.rootID : breadcrumbs[i - 1].id
                await openFolder(target, recordHistory: false)
            } else {
                await reloadCurrentFolder()
            }
            backStack.removeAll { gone.contains($0) }
            forwardStack.removeAll { gone.contains($0) }
            if !searchedQuery.isEmpty { await runSearch() }
            if !cutNodes.isEmpty && nodes.contains(where: \.isDirectory) {
                await pruneMissingCutNodes()
            }
            await refreshPins()
            await vault.refreshStorage()
            let count = max(r.deletedCount, UInt64(nodes.count))
            vault.showInfo(
                nodes.count == 1 ? "Deleted “\(nodes[0].displayName)”." : "Deleted \(UserMessages.count(count, "item")).")
            return true
        } catch {
            guard g == generation else { return false }
            vault.report(error)
            return false
        }
    }

    /// Moves `nodes` into folder `targetParentID`. Returns true on success.
    @discardableResult
    public func moveNodes(_ nodes: [VaultNode], to targetParentID: String) async -> Bool {
        guard isUnlocked, !nodes.isEmpty, !vault.refuseIfReadOnly("move items") else { return false }
        if nodes.contains(where: { $0.id == targetParentID }) {
            vault.showError("A folder can’t be moved into itself.")
            return false
        }
        let ids = nodes.map(\.id)
        let g = generation
        do {
            let r = try await transport.moveNodes(ids: ids, targetParentID: targetParentID)
            guard g == generation else { return false }
            let moved = Set(ids)
            setSelection(selectedIDs.subtracting(moved))
            if !cutNodeIDs.isDisjoint(with: moved) {
                cutNodeIDs.subtract(moved)
                cutNodes.removeAll { moved.contains($0.id) }
            }
            await reloadCurrentFolder()
            if !searchedQuery.isEmpty { await runSearch() }
            vault.showInfo("Moved \(UserMessages.count(max(r.movedCount, UInt64(nodes.count)), "item")).")
            return true
        } catch {
            guard g == generation else { return false }
            vault.report(error)
            return false
        }
    }

    // MARK: Thumbnails

    public func thumbnail(for node: VaultNode) -> Data? { thumbnailCache[node.id] }

    /// Stores a session-only in-memory generated poster (such as an on-the-fly video first frame) in RAM.
    /// Wiped automatically on vault lock or generation change.
    public func cacheGeneratedThumbnail(_ data: Data, for node: VaultNode, expectedGeneration: UInt64) {
        guard isUnlocked, expectedGeneration == generation, !data.isEmpty else { return }
        if thumbnailCache[node.id] == nil {
            thumbnailOrder.append(node.id)
            if thumbnailOrder.count > Self.maxCachedThumbnails {
                let drop = thumbnailOrder.removeFirst()
                thumbnailCache[drop] = nil
            }
        }
        thumbnailCache[node.id] = data
    }

    public func loadThumbnail(for node: VaultNode) async {
        guard isUnlocked, node.hasThumb, thumbnailCache[node.id] == nil, !thumbnailsInFlight.contains(node.id) else {
            return
        }
        let g = generation
        thumbnailsInFlight.insert(node.id)
        defer { if g == generation { thumbnailsInFlight.remove(node.id) } }
        guard await acquireThumbnailSlot(generation: g) else { return }
        defer { releaseThumbnailSlot(generation: g) }
        guard !Task.isCancelled, isUnlocked, g == generation, thumbnailCache[node.id] == nil else { return }
        guard let r = try? await guardedDownload({ try await self.transport.thumbnail(id: node.id) }),
            g == generation, let data = r.data
        else { return }
        if thumbnailCache[node.id] == nil {
            thumbnailOrder.append(node.id)
            if thumbnailOrder.count > Self.maxCachedThumbnails {
                let drop = thumbnailOrder.removeFirst()
                thumbnailCache[drop] = nil
            }
        }
        thumbnailCache[node.id] = data
    }

    private func acquireThumbnailSlot(generation g: UInt64) async -> Bool {
        if Task.isCancelled || !isUnlocked || g != generation { return false }
        if activeThumbnailRPCs < Self.maxConcurrentThumbnails {
            activeThumbnailRPCs += 1
            return true
        }
        let waiterID = UUID()
        return await withTaskCancellationHandler {
            await withCheckedContinuation { (cont: CheckedContinuation<Bool, Never>) in
                if Task.isCancelled || !self.isUnlocked || g != self.generation {
                    cont.resume(returning: false)
                } else if self.activeThumbnailRPCs < Self.maxConcurrentThumbnails {
                    self.activeThumbnailRPCs += 1
                    cont.resume(returning: true)
                } else {
                    self.thumbnailWaiters.append((id: waiterID, continuation: cont))
                }
            }
        } onCancel: {
            Task { @MainActor [weak self] in
                self?.cancelThumbnailWaiter(waiterID)
            }
        }
    }

    private func cancelThumbnailWaiter(_ id: UUID) {
        if let idx = thumbnailWaiters.firstIndex(where: { $0.id == id }) {
            let waiter = thumbnailWaiters.remove(at: idx)
            waiter.continuation.resume(returning: false)
        }
    }

    private func releaseThumbnailSlot(generation g: UInt64) {
        guard g == generation else { return }
        if !thumbnailWaiters.isEmpty {
            let next = thumbnailWaiters.removeFirst()
            next.continuation.resume(returning: true)
        } else {
            activeThumbnailRPCs = max(0, activeThumbnailRPCs - 1)
        }
    }

    // MARK: Export & reveal

    /// Writes a decrypted copy of `node` to `destination`, a path the user chose in a save panel.
    public func exportFile(_ node: VaultNode, to destination: URL) async {
        await exportFile(id: node.id, destPath: destination.path, displayName: node.displayName)
    }

    public func exportFile(id: String, destPath: String, displayName: String? = nil) async {
        await performSafeExport(
            destPath: destPath,
            successMessage: "Exported \(displayName ?? (destPath as NSString).lastPathComponent)."
        ) { targetPath in
            try await self.transport.exportFile(id: id, destPath: targetPath)
        }
    }

    private func performSafeExport(
        destPath: String,
        successMessage: String,
        exportRPC: @MainActor (String) async throws -> OkResult
    ) async {
        guard isUnlocked else { return }
        var st = stat()
        let destinationExists = lstat(destPath, &st) == 0
        let targetPath: String
        if destinationExists {
            let destURL = URL(fileURLWithPath: destPath)
            let filename = destURL.lastPathComponent
            targetPath = destURL
                .deletingLastPathComponent()
                .appendingPathComponent(".\(filename).ssync-export-\(UUID().uuidString).part")
                .path
        } else {
            targetPath = destPath
        }
        do {
            let r = try await guardedDownload { try await exportRPC(targetPath) }
            guard r.ok else {
                if destinationExists { try? FileManager.default.removeItem(atPath: targetPath) }
                return
            }
            if destinationExists {
                if Darwin.rename(targetPath, destPath) != 0 {
                    try? FileManager.default.removeItem(atPath: targetPath)
                    vault.showError("The existing file could not be replaced. Choose another name.")
                    return
                }
            }
            vault.showInfo(successMessage)
        } catch {
            if destinationExists { try? FileManager.default.removeItem(atPath: targetPath) }
            vault.report(error)
        }
    }

    /// Path of `node` inside the Finder mount, or nil when the vault is not mounted.
    public func mountedPath(for node: VaultNode) async -> String? {
        guard vault.isMounted else { return nil }
        var chain: [VaultNode]
        if node.parentID == currentFolderId {
            chain = breadcrumbs
        } else {
            guard let a = try? await transport.ancestors(id: node.id) else { return nil }
            chain = a.items.filter { !$0.isRoot }
        }
        chain.append(node)
        var path = vault.mountPath
        for n in chain { path = (path as NSString).appendingPathComponent(n.displayName) }
        return path
    }

    public func revealInMount(_ node: VaultNode) async {
        guard let path = await mountedPath(for: node) else {
            vault.showError("Mount the vault to show files in Finder.")
            return
        }
        vault.workspace.reveal(path)
    }

    // MARK: Pins

    /// Pins (Keep Offline) or unpins `node`. A file pinned through its folder is pinned on its own.
    public func togglePin(_ node: VaultNode) async {
        await setPinned(node, pinned: node.pin != .pinned)
    }

    public func setPinned(_ node: VaultNode, pinned: Bool) async {
        guard isUnlocked else { return }
        let g = generation
        do {
            let updated = try await transport.setPinned(id: node.id, pinned: pinned)
            guard g == generation else { return }
            replace(updated, checkContentChange: false)
            // Children of an open folder inherit the change; refresh what is shown below it.
            if node.isDirectory, breadcrumbs.contains(where: { $0.id == node.id }) {
                await reloadCurrentFolder()
            }
            await refreshPins()
            await vault.refreshStorage()
            if pinned && autoDownloadPins && !isDownloadingPins {
                Task { await self.downloadPinsNow() }
            }
        } catch {
            vault.report(error)
        }
    }

    public func refreshPins() async {
        guard isUnlocked else { return }
        let g = generation
        do {
            let page = try await transport.listPins(offset: 0, limit: Self.pinPageSize)
            guard g == generation else { return }
            pins = page.items
            pinTotal = page.total
        } catch {
            guard g == generation else { return }
            if let e = error as? DaemonError, e.code == .locked { vault.report(e) }
        }
    }

    public func loadMorePins() async {
        guard isUnlocked, UInt64(pins.count) < pinTotal else { return }
        let g = generation
        guard let page = try? await transport.listPins(offset: UInt32(clamping: pins.count), limit: Self.pinPageSize),
            g == generation
        else { return }
        let known = Set(pins.map(\.id))
        pins.append(contentsOf: page.items.filter { !known.contains($0.id) })
        pinTotal = page.total
    }

    /// Downloads every missing file of every pin, step by step, until done, stopped, or an error.
    public func downloadPinsNow() async {
        guard isUnlocked, !isDownloadingPins else { return }
        let g = generation
        stopRequested = false
        pausedForSpace = false
        isDownloadingPins = true
        var status = PinDownloadStatus()
        pinDownload = status
        defer {
            if g == generation {
                isDownloadingPins = false
            }
        }
        var prior: PinProgress?
        var steps = 0
        while !stopRequested, g == generation, isUnlocked {
            let step: PinProgress
            do {
                step = try await guardedDownload { try await self.transport.pinDownloadStep(maxBytes: Self.pinStepBytes) }
            } catch {
                guard g == generation else { return }
                if let e = error as? DaemonError, e.code == .noSpace {
                    vault.showError(UserMessages.noSpaceAfterEviction)
                } else {
                    vault.report(error)
                }
                break
            }
            guard g == generation else { return }
            steps += 1
            status.downloadedBytes &+= step.downloadedBytes
            status.remainingBytes = step.remainingBytes
            status.remainingFiles = step.remainingFiles
            status.failedFiles = step.failedFiles
            pinDownload = status
            if step.done || steps % 4 == 0 { await refreshPins() }
            if step.done {
                if step.failedFiles > 0 {
                    vault.showError(
                        "\(UserMessages.count(step.failedFiles, "file")) could not be downloaded. They will be tried again next time.")
                }
                break
            }
            if let stored = step.storedBytes {
                if stored == 0 {
                    let stuck = prior.map {
                        step.remainingFiles >= $0.remainingFiles && step.remainingBytes >= $0.remainingBytes
                    } ?? false
                    if step.remainingFiles <= step.failedFiles || stuck { break }
                }
            } else if let prior, step.remainingFiles >= prior.remainingFiles && step.remainingBytes >= prior.remainingBytes {
                break
            }
            prior = step
        }
        guard g == generation else { return }
        await refreshPins()
        await vault.refreshStorage()
    }

    /// Stops the "Download Now" loop after the step in flight; complete files are kept.
    public func stopPinDownload() {
        stopRequested = true
    }

    // MARK: Storage policy

    /// Changes "Minimum free space to keep" and pushes it to the helper right away.
    public func setSpaceReserve(_ bytes: UInt64) async {
        preferences.minFreeBytes = bytes
        isApplyingReserve = true
        defer { isApplyingReserve = false }
        await vault.applySpaceReserve()
        if pausedForSpace { pausedForSpace = false }
    }

    public func clearCache() async {
        await vault.clearCache()
        thumbnailCache = [:]
        thumbnailOrder = []
        pausedForSpace = false
    }

    // MARK: Trash & Version History

    public func refreshTrash() async {
        guard isUnlocked else { return }
        trashGeneration &+= 1
        let tg = trashGeneration
        let g = generation
        isLoadingTrash = true
        defer { if tg == trashGeneration { isLoadingTrash = false } }
        do {
            let page = try await transport.listTrash(offset: 0, limit: Self.trashPageSize)
            guard g == generation, tg == trashGeneration else { return }
            trashItems = page.items
            trashTotal = page.total
        } catch {
            guard g == generation, tg == trashGeneration else { return }
            if let e = error as? DaemonError, e.code == .locked { vault.report(e) }
        }
    }

    public func loadMoreTrash() async {
        guard isUnlocked, hasMoreTrash, !isLoadingTrash else { return }
        let tg = trashGeneration
        let g = generation
        isLoadingTrash = true
        defer { if tg == trashGeneration { isLoadingTrash = false } }
        guard let page = try? await transport.listTrash(
            offset: UInt32(clamping: trashItems.count), limit: Self.trashPageSize),
            g == generation, tg == trashGeneration
        else { return }
        let known = Set(trashItems.map(\.id))
        trashItems.append(contentsOf: page.items.filter { !known.contains($0.id) })
        trashTotal = page.total
    }

    public func refreshDeletedNodes(parentID: String? = nil) async {
        guard isUnlocked else { return }
        deletedGeneration &+= 1
        let dg = deletedGeneration
        let g = generation
        let query = deletedSearchQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        isLoadingDeleted = true
        defer { if dg == deletedGeneration { isLoadingDeleted = false } }
        do {
            let page = try await transport.listDeletedNodes(
                parentID: parentID, query: query.isEmpty ? nil : query, offset: 0, limit: Self.deletedPageSize)
            guard g == generation, dg == deletedGeneration else { return }
            searchedDeletedQuery = query
            deletedItems = page.items
            deletedTotal = page.total
        } catch {
            guard g == generation, dg == deletedGeneration else { return }
            if let e = error as? DaemonError, e.code == .locked { vault.report(e) }
        }
    }

    public func loadMoreDeletedNodes(parentID: String? = nil) async {
        guard isUnlocked, hasMoreDeleted, !isLoadingDeleted else { return }
        let dg = deletedGeneration
        let g = generation
        let query = searchedDeletedQuery
        isLoadingDeleted = true
        defer { if dg == deletedGeneration { isLoadingDeleted = false } }
        guard let page = try? await transport.listDeletedNodes(
            parentID: parentID, query: query.isEmpty ? nil : query, offset: UInt32(clamping: deletedItems.count),
            limit: Self.deletedPageSize),
            g == generation, dg == deletedGeneration
        else { return }
        let known = Set(deletedItems.map(\.id))
        deletedItems.append(contentsOf: page.items.filter { !known.contains($0.id) })
        deletedTotal = page.total
    }

    /// Moves `nodes` into Trash instead of permanently deleting them. Returns true on success.
    @discardableResult
    public func trashNodes(_ nodes: [VaultNode]) async -> Bool {
        guard isUnlocked, !nodes.isEmpty, !vault.refuseIfReadOnly("move items to Trash") else { return false }
        let ids = nodes.map(\.id)
        let g = generation
        do {
            let r = try await transport.trashNodes(ids: ids)
            guard g == generation else { return false }
            let gone = Set(ids)
            items.removeAll { gone.contains($0.id) }
            searchResults.removeAll { gone.contains($0.id) }
            setSelection(selectedIDs.subtracting(gone))
            if let s = selectedNode, gone.contains(s.id) { setPrimary(nil) }
            if !cutNodeIDs.isDisjoint(with: gone) {
                cutNodeIDs.subtract(gone)
                cutNodes.removeAll { gone.contains($0.id) }
            }
            for id in gone { invalidateThumbnail(for: id) }
            if let i = breadcrumbs.firstIndex(where: { gone.contains($0.id) }) {
                let target = i == 0 ? VaultNode.rootID : breadcrumbs[i - 1].id
                await openFolder(target, recordHistory: false)
            } else {
                await reloadCurrentFolder()
            }
            backStack.removeAll { gone.contains($0) }
            forwardStack.removeAll { gone.contains($0) }
            if !searchedQuery.isEmpty { await runSearch() }
            if !cutNodes.isEmpty && nodes.contains(where: \.isDirectory) {
                await pruneMissingCutNodes()
            }
            await refreshPins()
            await refreshTrash()
            await vault.refreshStorage()
            let count = max(r.trashedCount, UInt64(nodes.count))
            vault.showInfo(
                nodes.count == 1
                    ? "Moved “\(nodes[0].displayName)” to Trash."
                    : "Moved \(UserMessages.count(count, "item")) to Trash.")
            return true
        } catch {
            guard g == generation else { return false }
            vault.report(error)
            return false
        }
    }

    /// Restores selected Trash items back to their original folder (or Vault root if gone).
    @discardableResult
    public func restoreTrashNodes(_ targets: [TrashItem]) async -> Bool {
        guard isUnlocked, !targets.isEmpty, !vault.refuseIfReadOnly("restore items from Trash") else { return false }
        let ids = targets.map(\.id)
        let g = generation
        do {
            let r = try await transport.restoreTrashNodes(ids: ids)
            guard g == generation else { return false }
            await refreshTrash()
            await reloadCurrentFolder()
            if !searchedQuery.isEmpty { await runSearch() }
            await vault.refreshStorage()
            let count = max(UInt64(r.items.count), UInt64(targets.count))
            vault.showInfo(
                targets.count == 1
                    ? "Restored “\(r.items.first?.displayName ?? targets[0].node.displayName)”."
                    : "Restored \(UserMessages.count(count, "item")).")
            return true
        } catch {
            guard g == generation else { return false }
            vault.report(error)
            return false
        }
    }

    /// Permanently removes selected items from Trash (`RemoveNode`). Their version history remains recoverable.
    @discardableResult
    public func purgeTrashNodes(_ targets: [TrashItem]) async -> Bool {
        guard isUnlocked, !targets.isEmpty, !vault.refuseIfReadOnly("permanently delete items") else { return false }
        let ids = targets.map(\.id)
        let g = generation
        do {
            let r = try await transport.purgeTrashNodes(ids: ids)
            guard g == generation else { return false }
            await refreshTrash()
            await refreshDeletedNodes()
            await vault.refreshStorage()
            let count = max(r.purgedCount, UInt64(targets.count))
            vault.showInfo(
                targets.count == 1
                    ? "Permanently deleted “\(targets[0].node.displayName)”."
                    : "Permanently deleted \(UserMessages.count(count, "item")).")
            return true
        } catch {
            guard g == generation else { return false }
            vault.report(error)
            return false
        }
    }

    /// Empties the entire Trash. Emptied items remain visible in Deleted History for version restore.
    @discardableResult
    public func emptyTrash() async -> Bool {
        guard isUnlocked, !vault.refuseIfReadOnly("empty Trash") else { return false }
        let g = generation
        do {
            let r = try await transport.emptyTrash()
            guard g == generation else { return false }
            await refreshTrash()
            await refreshDeletedNodes()
            await vault.refreshStorage()
            vault.showInfo(
                r.emptiedCount == 0
                    ? "Trash is already empty."
                    : "Emptied Trash (\(UserMessages.count(r.emptiedCount, "item"))).")
            return true
        } catch {
            guard g == generation else { return false }
            vault.report(error)
            return false
        }
    }

    public func refreshVersionHistoryLimit() async {
        guard isUnlocked else { return }
        let g = generation
        if let r = try? await transport.versionHistoryLimit(), g == generation {
            versionHistoryLimit = r.maxVersions
        }
    }

    @discardableResult
    public func setVersionHistoryLimit(_ limit: UInt32) async -> Bool {
        guard isUnlocked else { return false }
        let clamped = min(max(limit, VersionHistoryLimits.minVersions), VersionHistoryLimits.maxVersions)
        let g = generation
        isApplyingVersionLimit = true
        defer { if g == generation { isApplyingVersionLimit = false } }
        do {
            let r = try await transport.setVersionHistoryLimit(clamped)
            guard g == generation else { return false }
            versionHistoryLimit = r.maxVersions
            return true
        } catch {
            guard g == generation else { return false }
            vault.report(error)
            return false
        }
    }

    public func listNodeVersions(id: String) async throws -> NodeVersionList {
        guard isUnlocked else { throw DaemonError(code: .locked, message: "") }
        let list = try await transport.listNodeVersions(id: id)
        versionHistoryLimit = list.maxVersions
        return list
    }

    @discardableResult
    public func restoreNodeVersion(id: String, versionSeq: UInt64, displayName: String? = nil) async -> VaultNode? {
        guard isUnlocked, !vault.refuseIfReadOnly("restore version") else { return nil }
        let g = generation
        do {
            let restored = try await transport.restoreNodeVersion(id: id, versionSeq: versionSeq)
            guard g == generation else { return nil }
            invalidateThumbnail(for: id)
            let wasSelected = selectedNode?.id == id
            if wasSelected {
                selectedPreview = nil
                isLoadingPreview = false
            }
            replace(restored)
            await reloadCurrentFolder()
            if !searchedQuery.isEmpty { await runSearch() }
            if wasSelected, let current = selectedNode, current.id == id, !current.isDirectory,
                selectedPreview == nil, !isLoadingPreview
            {
                setPrimary(current)
            }
            await refreshTrash()
            await refreshDeletedNodes()
            await vault.refreshStorage()
            vault.showInfo("Restored “\(displayName ?? restored.displayName)” (seq #\(versionSeq)) as current Head.")
            return restored
        } catch {
            guard g == generation else { return nil }
            vault.report(error)
            return nil
        }
    }

    public func readNodeVersionPreview(
        id: String, versionSeq: UInt64, maxBytes: UInt32
    ) async throws -> FilePreviewResult {
        guard isUnlocked else { throw DaemonError(code: .locked, message: "") }
        return try await guardedDownload {
            try await self.transport.readNodeVersionPreview(id: id, versionSeq: versionSeq, maxBytes: maxBytes)
        }
    }

    public func exportNodeVersion(
        id: String, versionSeq: UInt64, destPath: String, displayName: String? = nil
    ) async {
        await performSafeExport(
            destPath: destPath,
            successMessage: "Exported \(displayName ?? (destPath as NSString).lastPathComponent) (seq #\(versionSeq))."
        ) { targetPath in
            try await self.transport.exportNodeVersion(id: id, versionSeq: versionSeq, destPath: targetPath)
        }
    }

    // MARK: Helpers

    /// Runs a call that may download. On `no_space` it evicts cache (the reserve deficit plus slack) and tries
    /// once more; a second `no_space` sets `pausedForSpace` and is rethrown.
    func guardedDownload<T: Sendable>(_ call: @MainActor () async throws -> T) async throws -> T {
        do {
            let r = try await call()
            if pausedForSpace { pausedForSpace = false }
            return r
        } catch let e as DaemonError where e.code == .noSpace {
            let free = freeBytes
            let reserve = preferences.minFreeBytes
            let deficit = free.map { reserve > $0 ? reserve - $0 : 0 } ?? 0
            _ = try? await transport.evictCache(bytesToFree: deficit &+ Self.evictionSlack)
            do {
                let r = try await call()
                pausedForSpace = false
                return r
            } catch let e2 as DaemonError where e2.code == .noSpace {
                pausedForSpace = true
                throw e2
            }
        }
    }

    private nonisolated static func contentMetadataChanged(from old: VaultNode, to fresh: VaultNode) -> Bool {
        old.size != fresh.size || old.mtimeMs != fresh.mtimeMs || old.hasThumb != fresh.hasThumb
            || old.mime != fresh.mime || old.width != fresh.width || old.height != fresh.height
            || old.durationMs != fresh.durationMs
    }

    private func invalidateThumbnail(for id: String) {
        thumbnailCache.removeValue(forKey: id)
        thumbnailOrder.removeAll { $0 == id }
    }

    private func pruneMissingCutNodes() async {
        guard isUnlocked, !cutNodes.isEmpty else { return }
        let g = generation
        var liveByID: [String: VaultNode] = [:]
        for n in searchResults + items { liveByID[n.id] = n }
        var kept: [VaultNode] = []
        kept.reserveCapacity(cutNodes.count)
        for cut in cutNodes {
            if let visible = liveByID[cut.id] {
                kept.append(visible)
                continue
            }
            do {
                let fresh = try await transport.getNode(id: cut.id)
                guard g == generation, isUnlocked else { return }
                kept.append(fresh)
            } catch let e as DaemonError where e.code == .notFound {
                guard g == generation, isUnlocked else { return }
                invalidateThumbnail(for: cut.id)
            } catch {
                guard g == generation, isUnlocked else { return }
                kept.append(cut)
            }
        }
        guard g == generation, isUnlocked else { return }
        cutNodes = kept
        cutNodeIDs = Set(kept.map(\.id))
    }

    private func replace(_ node: VaultNode, checkContentChange: Bool = true) {
        let old = items.first(where: { $0.id == node.id })
            ?? searchResults.first(where: { $0.id == node.id })
            ?? (selectedNode?.id == node.id ? selectedNode : nil)
        let changed = checkContentChange && (old.map { Self.contentMetadataChanged(from: $0, to: node) } ?? false)
        if changed {
            invalidateThumbnail(for: node.id)
        }
        if let i = items.firstIndex(where: { $0.id == node.id }) { items[i] = node }
        if let i = searchResults.firstIndex(where: { $0.id == node.id }) { searchResults[i] = node }
        if let i = breadcrumbs.firstIndex(where: { $0.id == node.id }) { breadcrumbs[i] = node }
        if selectedNode?.id == node.id {
            if changed {
                setPrimary(node)
            } else {
                selectedNode = node
            }
        }
    }

    private func fail(_ error: any Error, inline: Bool) {
        if let e = error as? DaemonError, e.code == .locked || e.code == .cancelled {
            vault.report(e)
            return
        }
        if inline {
            loadError = UserMessages.describe(error)
        } else {
            vault.report(error)
        }
    }
}
