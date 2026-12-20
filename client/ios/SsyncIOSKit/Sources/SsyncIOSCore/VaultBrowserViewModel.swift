// VaultBrowserViewModel: folder navigation, CRUD, search, pins and the DownloadGuard.
//
// `@MainActor @Observable`. Every async load captures `lockGeneration` before awaiting and drops
// the reply when the generation moved (lock / reset). `wipe()` bumps the generation and clears
// all in-memory state synchronously.
import CoreGraphics
import Foundation
import Network

/// Fail closed until Network.framework has delivered the first path. Reports the host-side
/// interface classification Core's transfer policy needs (Core never infers connectivity).
public final class SystemWiFiMonitor: NetworkPathMonitor, Sendable {
    private let monitor = NWPathMonitor()
    public init(onChange: (@Sendable (VaultNetworkClass) -> Void)? = nil) {
        monitor.pathUpdateHandler = { path in onChange?(Self.classify(path)) }
        monitor.start(queue: DispatchQueue(label: "io.acaz.ssync.path"))
    }
    public var isWiFi: Bool { networkClass == .wifi }
    public var networkClass: VaultNetworkClass { Self.classify(monitor.currentPath) }
    static func classify(_ path: NWPath) -> VaultNetworkClass {
        guard path.status == .satisfied else { return .offline }
        if path.usesInterfaceType(.wifi) { return .wifi }
        if path.usesInterfaceType(.wiredEthernet) { return .lan }
        if path.usesInterfaceType(.cellular) { return .cellular }
        return .unknown
    }
    deinit { monitor.cancel() }
}

/// Network capability probe for the Wi-Fi-only pin guard and the transfer policy (injectable for tests).
public protocol NetworkPathMonitor: Sendable {
    var isWiFi: Bool { get }
    var networkClass: VaultNetworkClass { get }
}

public extension NetworkPathMonitor {
    /// Monitors that only know Wi-Fi report it; anything else is unknown (blocked when Wi-Fi/LAN-only).
    var networkClass: VaultNetworkClass { isWiFi ? .wifi : .unknown }
}

public struct AlwaysWiFiMonitor: NetworkPathMonitor {
    public init() {}
    public var isWiFi: Bool { true }
}

public struct NeverWiFiMonitor: NetworkPathMonitor {
    public init() {}
    public var isWiFi: Bool { false }
}

private struct ThumbnailKey: Hashable, Sendable {
    let id: String
    let size: UInt64
    let mtimeMs: Int64
    let hasThumb: Bool
    let epoch: UInt64

    init(_ node: VaultNode, epoch: UInt64) {
        id = node.id; size = node.size; mtimeMs = node.mtimeMs; hasThumb = node.hasThumb; self.epoch = epoch
    }
    init(id: String) { self.id = id; size = 0; mtimeMs = 0; hasThumb = true; epoch = 0 }
}

/// Thumbnail LRU cache bounded by count (200) and bytes (32 MiB).
public struct ThumbnailCache: Sendable {
    public static let maxItems = 200
    public static let maxBytes = 32 * 1024 * 1024

    private var storage: [ThumbnailKey: CGImage] = [:]
    private var order: [ThumbnailKey] = []  // least-recently used first
    private(set) var totalBytes = 0

    public init() {}

    public subscript(id: String) -> CGImage? {
        mutating get {
            guard let key = order.last(where: { $0.id == id }) else { return nil }; return self[key]
        }
        set { self[ThumbnailKey(id: id)] = newValue }
    }

    fileprivate subscript(id: ThumbnailKey) -> CGImage? {
        mutating get {
            guard let data = storage[id] else { return nil }
            touch(id)
            return data
        }
        set {
            if let old = storage.removeValue(forKey: id) {
                totalBytes -= old.bytesPerRow * old.height
                order.removeAll { $0 == id }
            }
            if let newValue {
                storage[id] = newValue
                order.append(id)
                totalBytes += newValue.bytesPerRow * newValue.height
                evictIfNeeded()
            }
        }
    }

    public var count: Int { storage.count }

    public mutating func removeAll() {
        storage.removeAll()
        order.removeAll()
        totalBytes = 0
    }

    private mutating func touch(_ id: ThumbnailKey) {
        order.removeAll { $0 == id }
        order.append(id)
    }

    private mutating func evictIfNeeded() {
        while storage.count > Self.maxItems || totalBytes > Self.maxBytes, let oldest = order.first {
            order.removeFirst()
            if let old = storage.removeValue(forKey: oldest) {
                totalBytes -= old.bytesPerRow * old.height
            }
        }
    }
}

public enum LightboxAnchorState: Sendable {
    /// The flags indicate raw pages still available beyond this window (not necessarily viewable rows).
    case found(window: [VaultNode], hasPrevious: Bool, hasNext: Bool)
    case deleted
    case lookupFailed(SsyncClientError)
}

public enum LightboxDirection: Sendable { case previous, next }

private struct LightboxContext: Equatable {
    let folder: String, sort: SortKey, descending: Bool, revision: UInt64
}

private struct LightboxCursor {
    let context: LightboxContext
    var rows: [(offset: Int, node: VaultNode)]
    var lower: Int, next: Int?
    var state: LightboxAnchorState {
        .found(window: rows.map(\.node), hasPrevious: lower > 0, hasNext: next != nil)
    }
}

@MainActor
@Observable
public final class VaultBrowserViewModel {
    // MARK: Observable state

    public private(set) var items: [VaultNode] = []
    public private(set) var ancestors: [VaultNode] = []
    public private(set) var selectedIDs: Set<String> = []
    public private(set) var searchResults: [VaultNode] = []
    public private(set) var searchQuery = ""
    public private(set) var isSearching = false
    public private(set) var searchHasMore = false
    private var searchOffset: UInt32 = 0
    private var searchRevision: UInt64 = 0
    public private(set) var pins: [PinInfo] = []
    public private(set) var pinInventoryMayBeStale = false
    public private(set) var authoritativePinnedBytes: UInt64 = 0
    public private(set) var pinRunBaselineRemainingBytes: UInt64?
    /// Cumulative remote bytes, including framing and thumbnail traffic. Not a logical progress numerator.
    public private(set) var pinRunTotalReceivedBytes: UInt64 = 0
    /// Nil when remaining work has no comparable logical byte measure.
    public private(set) var pinRunLogicalProgress: Double? = nil
    // The legacy view divides these two counters. Keep both in logical units.
    public var pinRunInitialRemainingBytes: UInt64 { pinRunBaselineRemainingBytes ?? 0 }
    public var pinRunDownloadedBytes: UInt64 {
        guard pinRunLogicalProgress != nil else { return 0 }
        return pinRunInitialRemainingBytes - min(pinRunRemainingBytes, pinRunInitialRemainingBytes)
    }
    public private(set) var pinRunRemainingBytes: UInt64 = 0
    public private(set) var pinRunRemainingFiles: UInt64 = 0
    public private(set) var pinRunFailureKey: String?
    public private(set) var pinRunFailureMessage: String?
    public private(set) var wifiOnlyPins: Bool {
        get { access(keyPath: \.wifiOnlyPins); return preferences.wifiOnlyPins }
        set { withMutation(keyPath: \.wifiOnlyPins) { preferences.wifiOnlyPins = newValue } }
    }
    public func setWifiOnlyPins(_ enabled: Bool) {
        wifiOnlyPins = enabled; pinPermit?.policyDidChange()
    }
    public private(set) var activePreview: VaultNode?
    public private(set) var folderStats: FolderStats?
    public private(set) var storageStats: StorageStats?
    public private(set) var pinDownloadProgress: PinProgress?
    public private(set) var isDownloadingPins = false
    public private(set) var lastError: String?

    public private(set) var sortKey: SortKey = .name
    public private(set) var sortDescending = false
    public var viewModeIsGrid = false

    // MARK: Trash & Version History

    public private(set) var trashItems: [VaultTrashItem] = []
    public private(set) var trashTotal: UInt64 = 0
    public private(set) var isLoadingTrash = false
    public private(set) var deletedItems: [VaultDeletedNode] = []
    public private(set) var deletedTotal: UInt64 = 0
    public private(set) var deletedQuery = ""
    public private(set) var isLoadingDeleted = false
    public private(set) var versionHistoryLimit: UInt32 = VersionHistoryLimits.defaultMaxVersions
    private var trashRevision: UInt64 = 0
    private var deletedRevision: UInt64 = 0
    private var nextTrashOffset: UInt32 = 0
    private var nextDeletedOffset: UInt32 = 0
    private var deletedHasMoreFlag = false
    private var deletedSearchDebounce: Task<Void, Never>?

    /// Bumped by `wipe()`; stale async replies are dropped when it changes.
    public private(set) var lockGeneration: UInt64 = 0

    // MARK: Dependencies & configuration

    public let vault: VaultViewModel
    public let client: any VaultClient
    public let preferences: AppPreferences
    public let monitor: any NetworkPathMonitor
    /// Page size for folder listings.
    public var pageSize: UInt32 = 100
    public var pinPageSize: UInt32 = 1000
    private var nextPageOffset: UInt32 = 0
    private var recoveredDuplicatePage = false
    @ObservationIgnored private var listedOffsets: [String: UInt32] = [:]
    @ObservationIgnored private var lightboxCursor: LightboxCursor?
    @ObservationIgnored private var lightboxScan: (context: LightboxContext, id: String, offset: Int)?
    @ObservationIgnored private var lightboxRequest: UInt64 = 0
    /// Debounce window for search-as-you-type.
    public var searchDebounceNanos: UInt64 = 300_000_000

    private var requestedID = VaultNode.rootID
    private var navigationRevision: UInt64 = 0
    private var listedRevision: UInt64?
    private var statsRevision: UInt64 = 0
    private var inventoryRevision: UInt64 = 0
    private var storageRevision: UInt64 = 0
    private var thumbnailCacheEpoch: UInt64 = 0
    @ObservationIgnored private var thumbnailLoads: [ThumbnailKey: Task<Void, Never>] = [:]
    @ObservationIgnored private var videoPosterFailures: Set<ThumbnailKey> = []
    @ObservationIgnored private var activeVideoPosters = 0
    @ObservationIgnored private var videoPosterWaiters: [CheckedContinuation<Void, Never>] = []
    private var currentFolderID = VaultNode.rootID
    /// Last folder natively set as the focus (nil until the session's first navigation).
    private var focusID: String?
    private var pendingFocusTask: Task<Void, Never>?
    private var pendingFocusToken: UUID?
    private var totalChildren: UInt64 = 0
    private var thumbnailCache = ThumbnailCache()
    private var searchDebounce: Task<Void, Never>?
    private var pinPermit: PinPolicyPermit?

    public init(
        vault: VaultViewModel,
        monitor: (any NetworkPathMonitor)? = nil
    ) {
        self.vault = vault
        self.client = vault.client
        self.preferences = vault.preferences
        // The system monitor forwards every path change to the open session's transfer policy.
        self.monitor = monitor ?? SystemWiFiMonitor { [weak vault] network in
            Task { @MainActor [weak vault] in await vault?.reportNetworkClass(network) }
        }
        sortKey = preferences.sortKeyValue
        sortDescending = preferences.sortDescending
        viewModeIsGrid = preferences.viewMode == "grid"
        vault.observeWipe(self) { [weak self] in
            self?.wipe()
        }
    }

    /// Host-reported interface class for the open session's transfer policy.
    public var networkClass: VaultNetworkClass { monitor.networkClass }

    // MARK: Wipe (lock / reset)

    /// Synchronously wipes every piece of in-memory state and invalidates in-flight replies.
    public func wipe() {
        lockGeneration &+= 1
        lastError = nil
        items = []
        ancestors = []
        selectedIDs = []
        cancelSearch()
        pins = []
        activePreview = nil
        folderStats = nil
        storageStats = nil
        pinDownloadProgress = nil
        isDownloadingPins = false
        pinInventoryMayBeStale = false; authoritativePinnedBytes = 0; resetPinRun()
        invalidateThumbnailsForIndexMutation()
        listedOffsets.removeAll(); lightboxCursor = nil; lightboxScan = nil
        currentFolderID = VaultNode.rootID; requestedID = currentFolderID; focusID = nil; pendingFocusTask?.cancel(); pendingFocusTask = nil; pendingFocusToken = nil
        navigationRevision += 1; listedRevision = nil
        totalChildren = 0; nextPageOffset = 0
        trashItems = []; trashTotal = 0; nextTrashOffset = 0; isLoadingTrash = false; trashRevision += 1
        deletedSearchDebounce?.cancel(); deletedSearchDebounce = nil
        deletedItems = []; deletedTotal = 0; nextDeletedOffset = 0; deletedHasMoreFlag = false; deletedQuery = ""; isLoadingDeleted = false; deletedRevision += 1
        versionHistoryLimit = VersionHistoryLimits.defaultMaxVersions
        pinPermit?.stop(); pinPermit = nil
    }

    private func fail(_ error: Error, _ lease: SessionLease) {
        guard lease.isValid else { return }
        if error as? SsyncClientError == .readOnly { vault.markReadOnlySession() }
        lastError = SsyncClientError.safeMessage(error)
    }

    // MARK: Navigation

    public var currentFolder: VaultNode? { ancestors.last }
    public var currentFolderName: String { currentFolder?.displayName ?? "Vault" }
    public var hasMore: Bool { listedRevision == navigationRevision && UInt64(nextPageOffset) < totalChildren }
    public var canGoUp: Bool { !ancestors.isEmpty }

    private func request(_ id: String) -> UInt64 {
        navigationRevision += 1; requestedID = id; folderStats = nil
        return navigationRevision
    }
    @discardableResult public func openFolder(id: String) async -> Bool {
        guard let lease = vault.gate.lease else { return false }
        return await listFolder(id, revision: request(id), lease: lease)
    }
    @discardableResult private func listFolder(_ id: String, revision: UInt64, lease: SessionLease) async -> Bool {
        let key = sortKey, desc = sortDescending
        func current() -> Bool { lease.isValid && revision == navigationRevision && key == sortKey && desc == sortDescending }
        guard current() else { return false }
        do {
            var chain: [VaultNode] = []
            if id != VaultNode.rootID {
                chain = try await lease.call { try await client.ancestors(id: id) }
                guard current() else { return false }
                let node = try await lease.call { try await client.getNode(id: id) }
                guard current() else { return false }
                guard node.isDirectory else { throw SsyncClientError.invalidArgument }
                chain.append(node)
            }
            let page = try await lease.call { try await client.listChildren(parentId: id, sort: key, descending: desc, offset: 0, limit: pageSize) }
            guard current() else { return false }
            let count = try await lease.call { try await client.childCount(parentId: id) }
            guard current() else { return false }
            if currentFolderID != id { selectedIDs = [] }
            currentFolderID = id; ancestors = chain; items = page; totalChildren = count; listedRevision = revision
            listedOffsets.removeAll()
            for (index, node) in page.enumerated() { listedOffsets[node.id] = UInt32(clamping: index) }
            nextPageOffset = UInt32(clamping: page.count); recoveredDuplicatePage = false
            // Phase 3 focus (session-local in Core): the folder in view is Tier 0 for uploads.
            if focusID != id || pendingFocusTask != nil {
                let previousFocus = pendingFocusTask
                let focusToken = UUID()
                let focusTask = Task { @MainActor [client] in
                    _ = await previousFocus?.value
                    // Focus follows the committed visible folder, not a listing request's
                    // revision: a later failed navigation keeps this folder on screen.
                    guard lease.isValid, currentFolderID == id, !Task.isCancelled else { return }
                    let focused = (try? await lease.call { [client] in try await client.setActiveFolder(id) }) != nil
                    if focused && lease.isValid { focusID = id }
                }
                pendingFocusToken = focusToken
                pendingFocusTask = focusTask
                await focusTask.value
                if pendingFocusToken == focusToken {
                    pendingFocusToken = nil
                    pendingFocusTask = nil
                }
                guard current() else { return false }
            }
            return true
        } catch {
            guard current() else { return false }
            // The previous folder/page is still displayed. Rebind it to the new
            // revision so pagination can continue without accepting stale replies.
            requestedID = currentFolderID
            if listedRevision != nil { listedRevision = revision }
            fail(error, lease); return false
        }
    }
    @discardableResult public func openRoot() async -> Bool { await openFolder(id: VaultNode.rootID) }
    @discardableResult public func goUp() async -> Bool { await openFolder(id: currentFolder?.parentID ?? VaultNode.rootID) }
    @discardableResult public func reload() async -> Bool {
        // Pull-to-refresh and transfer completion reload even on a partial sync or skipped upload.
        invalidateThumbnailsForIndexMutation()
        return await openFolder(id: requestedID)
    }
    public func syncNow() async {
        guard let lease = vault.gate.lease else { return }
        defer { if lease.isValid { invalidateThumbnailsForIndexMutation() } }
        await vault.syncNow()
    }
    public func loadMore() async {
        guard let lease = vault.gate.lease, hasMore else { return }
        let offset = nextPageOffset
        let revision = navigationRevision, id = currentFolderID, key = sortKey, desc = sortDescending
        do {
            let page = try await lease.call { try await client.listChildren(parentId: id, sort: key, descending: desc, offset: offset, limit: pageSize) }
            guard lease.isValid, revision == navigationRevision, nextPageOffset == offset else { return }
            let count = try await lease.call { try await client.childCount(parentId: id) }
            guard lease.isValid, revision == navigationRevision, nextPageOffset == offset else { return }
            var added = false
            for (index, node) in page.enumerated() {
                if listedOffsets[node.id] == nil { items.append(node); added = true }
                listedOffsets[node.id] = UInt32(clamping: UInt64(offset) + UInt64(index))
            }
            totalChildren = count
            nextPageOffset = UInt32(clamping: UInt64(offset) + UInt64(page.count))
            if !added && UInt64(items.count) < count && !recoveredDuplicatePage {
                let recovery = request(id)
                _ = await listFolder(id, revision: recovery, lease: lease)
                if recovery == navigationRevision { recoveredDuplicatePage = true }
            } else if page.isEmpty || nextPageOffset == UInt32.max {
                totalChildren = UInt64(nextPageOffset)
            }
        } catch { if revision == navigationRevision { fail(error, lease) } }
    }
    // MARK: Lightbox (independent of the explorer's committed page)

    private func lightboxContext(_ folder: String) -> LightboxContext {
        .init(folder: folder, sort: sortKey, descending: sortDescending, revision: vault.gate.contentRevision)
    }

    private typealias LightboxPage = @MainActor (_ offset: Int, _ limit: Int) async throws -> [VaultNode]
    private func lightboxPages(_ context: LightboxContext, _ request: UInt64, _ lease: SessionLease) -> LightboxPage {
        { [self] offset, limit in
            @MainActor func current() -> Bool {
                lease.isValid && request == lightboxRequest && context == lightboxContext(context.folder) && !Task.isCancelled
            }
            guard current() else { throw SsyncClientError.cancelled }
            guard let rawOffset = UInt32(exactly: offset) else { throw SsyncClientError.budgetExceeded }
            let page = try await lease.call {
                try await client.listChildren(parentId: context.folder, sort: context.sort, descending: context.descending,
                                              offset: rawOffset, limit: UInt32(limit))
            }
            guard current() else { throw SsyncClientError.cancelled }
            return page
        }
    }

    /// Consume raw offsets, not just matches: another request can continue even across a completely sparse budget.
    private func scanLightbox(_ cursor: inout LightboxCursor, _ direction: LightboxDirection, matches: Int,
                              pages: Int, fetch: LightboxPage) async throws {
        var needed = matches
        for _ in 0..<pages where needed > 0 {
            let backward = direction == .previous
            guard let start = backward ? max(0, cursor.lower - 50) : cursor.next else { break }
            let limit = backward ? cursor.lower - start : 50
            guard limit > 0 else { break }
            let page = try await fetch(start, limit)
            // A formerly known offset shifted out from under a backward scan. Re-anchor rather than skip rows.
            if backward && page.count != limit { throw SsyncClientError.conflict }
            for i in page.indices {
                let index = backward ? page.count - 1 - i : i, offset = start + index, row = page[index]
                if backward { cursor.lower = offset } else { cursor.next = offset + 1 }
                if row.isViewable && !cursor.rows.contains(where: { $0.node.id == row.id }) {
                    if backward { cursor.rows.insert((offset, row), at: 0) } else { cursor.rows.append((offset, row)) }
                    needed -= 1
                    if needed == 0 { break }
                }
            }
            if !backward && page.count < limit && cursor.next == start + page.count { cursor.next = nil }
        }
    }

    public func loadLightboxAnchor(node: VaultNode) async -> LightboxAnchorState {
        await loadLightboxAnchor(id: node.id, radius: 25)
    }

    private func loadLightboxAnchor(id: String, radius: Int) async -> LightboxAnchorState {
        guard let lease = vault.gate.lease else { return .lookupFailed(.locked) }
        lightboxRequest += 1
        let request = lightboxRequest, revision = vault.gate.contentRevision
        let previousHint = lightboxCursor.flatMap { cursor in
            cursor.rows.first { $0.node.id == id }.map { (folder: cursor.context.folder, offset: $0.offset) }
        }
        // Extensions belong to this new anchor only after its window commits.
        lightboxCursor = nil
        func current() -> Bool {
            lease.isValid && request == lightboxRequest && revision == vault.gate.contentRevision && !Task.isCancelled
        }
        do {
            let anchor: VaultNode
            do { anchor = try await lease.call { try await client.getNode(id: id) } }
            catch SsyncClientError.notFound where current() { lightboxCursor = nil; lightboxScan = nil; return .deleted }
            guard current() else { throw SsyncClientError.cancelled }
            guard anchor.isViewable else { throw SsyncClientError.unsupportedMedia }
            let context = lightboxContext(anchor.parentID), fetch = lightboxPages(context, request, lease)
            // A previous revision's offset is a hint only. Verify the id before accepting it.
            let hint = previousHint.flatMap { $0.folder == context.folder ? $0.offset : nil }
                ?? (currentFolderID == context.folder ? listedOffsets[id].map(Int.init) : nil)
            var budget = 10, index: Int?
            if let hint {
                budget -= 1
                if try await fetch(hint, 1).first?.id == id { index = hint }
            }
            var offset = lightboxScan.flatMap { $0.context == context && $0.id == id ? $0.offset : nil } ?? 0
            while index == nil && budget > 0 {
                budget -= 1
                let page = try await fetch(offset, 50)
                guard current(), context == lightboxContext(context.folder) else { throw SsyncClientError.cancelled }
                if let i = page.firstIndex(where: { $0.id == id }) { index = offset + i; break }
                if page.count < 50 { lightboxScan = nil; throw SsyncClientError.conflict }
                offset += page.count
            }
            guard let index else {
                lightboxScan = (context, id, offset); throw SsyncClientError.budgetExceeded
            }
            lightboxScan = nil
            var cursor = LightboxCursor(context: context, rows: [(index, anchor)], lower: index, next: index + 1)
            let backwardPages = min((index + 49) / 50, budget / 2)
            try await scanLightbox(&cursor, .previous, matches: radius, pages: backwardPages, fetch: fetch)
            try await scanLightbox(&cursor, .next, matches: radius, pages: budget - backwardPages, fetch: fetch)
            guard current(), lightboxContext(context.folder) == context else { throw SsyncClientError.cancelled }
            lightboxCursor = cursor; return cursor.state
        } catch { return .lookupFailed(current() ? (error as? SsyncClientError ?? .io) : .cancelled) }
    }

    @discardableResult public func extendLightboxWindow(direction: LightboxDirection) async -> LightboxAnchorState {
        guard let lease = vault.gate.lease else { return .lookupFailed(.locked) }
        guard var cursor = lightboxCursor else { return .lookupFailed(.invalidArgument) }
        if cursor.context != lightboxContext(cursor.context.folder) {
            let edge = direction == .previous ? cursor.rows[0] : cursor.rows[cursor.rows.count - 1]
            return await loadLightboxAnchor(node: edge.node)
        }
        lightboxRequest += 1; let request = lightboxRequest
        do {
            try await scanLightbox(&cursor, direction, matches: 25, pages: 10, fetch: lightboxPages(cursor.context, request, lease))
            guard lease.isValid, request == lightboxRequest, cursor.context == lightboxContext(cursor.context.folder),
                  !Task.isCancelled else { throw SsyncClientError.cancelled }
            if cursor.rows.count > 51 {
                if direction == .next {
                    cursor.rows.removeFirst(cursor.rows.count - 51); cursor.lower = cursor.rows[0].offset
                } else {
                    cursor.rows.removeLast(cursor.rows.count - 51); cursor.next = cursor.rows[50].offset + 1
                }
            }
            lightboxCursor = cursor; return cursor.state
        } catch { return .lookupFailed(error as? SsyncClientError ?? .io) }
    }

    public func loadLightboxWindow(around nodeId: String, radius: Int = 25) async -> [VaultNode] {
        if case let .found(window, _, _) = await loadLightboxAnchor(id: nodeId, radius: max(0, min(100, radius))) { return window }
        return []
    }
    public func setSort(_ key: SortKey, descending: Bool? = nil) {
        guard let lease = vault.gate.lease else { return }
        sortKey = key; if let descending { sortDescending = descending }
        preferences.sortKeyValue = key; preferences.sortDescending = sortDescending
        let id = requestedID, revision = request(id)
        items = []; selectedIDs = []; listedRevision = nil
        Task { await listFolder(id, revision: revision, lease: lease) }
    }
    public func setViewMode(grid: Bool) { viewModeIsGrid = grid; preferences.viewMode = grid ? "grid" : "list" }

    public var selectedNodes: [VaultNode] { items.filter { selectedIDs.contains($0.id) } }
    public func select(_ id: String?) { if vault.gate.lease != nil { selectedIDs = id.map { [$0] } ?? [] } }
    public func setSelection(_ ids: Set<String>) { if vault.gate.lease != nil { selectedIDs = ids } }
    public func toggleSelection(_ id: String) {
        guard vault.gate.lease != nil else { return }
        if selectedIDs.contains(id) { selectedIDs.remove(id) } else { selectedIDs.insert(id) }
    }
    public func clearSelection() { selectedIDs = [] }

    // MARK: CRUD

    private func mutateIndex<T: Sendable>(_ lease: SessionLease, _ operation: @MainActor () async throws -> T) async throws -> T {
        defer { if lease.isValid { invalidateThumbnailsForIndexMutation() } }
        return try await lease.call(operation)
    }
    private func refreshAfterMutation(_ lease: SessionLease) async {
        guard lease.isValid else { return }
        await listFolder(requestedID, revision: request(requestedID), lease: lease)
        await refreshActiveSearchIfNeeded(lease)
        await refreshInventory(lease)
    }
    private func refreshActiveSearchIfNeeded(_ lease: SessionLease) async {
        guard lease.isValid else { return }
        let trimmed = searchQuery.trimmingCharacters(in: .whitespaces)
        guard !trimmed.isEmpty else {
            if !searchResults.isEmpty {
                searchResults = []; searchOffset = 0; searchHasMore = false
            }
            return
        }
        searchDebounce?.cancel(); searchDebounce = nil
        searchRevision += 1
        let rev = searchRevision
        searchResults = []; searchOffset = 0; searchHasMore = false
        isSearching = true
        await searchPage(searchQuery, rev, lease)
    }
    private func checkCollision(parent: String, name: String, except: String? = nil, lease: SessionLease) async throws {
        let matches = try await lease.call { try await client.lookupExactChildren(parentId: parent, name: name) }
        if matches.contains(where: { $0.id != except }) { throw SsyncClientError.nameExists }
    }
    public func createFolder(named name: String) async -> VaultNode? {
        guard let lease = vault.gate.lease else { return nil }
        let parent = currentFolderID
        do {
            let valid = try NameValidator.validate(name)
            try await checkCollision(parent: parent, name: valid, lease: lease)
            let node = try await mutateIndex(lease) { try await client.createFolder(parentId: parent, name: valid) }
            await refreshAfterMutation(lease); return lease.isValid ? node : nil
        } catch { fail(error, lease); return nil }
    }
    public func renameNode(_ node: VaultNode, to newName: String) async -> Bool {
        guard let lease = vault.gate.lease else { return false }
        do {
            let valid = try NameValidator.validate(newName)
            try await checkCollision(parent: node.parentID, name: valid, except: node.id, lease: lease)
            _ = try await mutateIndex(lease) { try await client.renameNode(id: node.id, newName: valid) }
            await refreshAfterMutation(lease); return lease.isValid
        } catch { fail(error, lease); return false }
    }
    public func moveNodes(_ ids: [String], to targetParentID: String) async -> Bool {
        guard let lease = vault.gate.lease else { return false }
        do {
            for id in ids {
                guard id != targetParentID else { throw SsyncClientError.cycleDetected }
                if try await lease.call({ try await client.isDescendant(ancestorId: id, candidateId: targetParentID) }) {
                    throw SsyncClientError.cycleDetected
                }
                let node = try await lease.call { try await client.getNode(id: id) }
                try await checkCollision(parent: targetParentID, name: node.name, except: id, lease: lease)
            }
            _ = try await mutateIndex(lease) { try await client.moveNodes(ids: ids, destParentId: targetParentID) }
            await refreshAfterMutation(lease); return lease.isValid
        } catch { fail(error, lease); return false }
    }
    public func deleteNodes(_ ids: [String]) async -> Bool {
        guard let lease = vault.gate.lease else { return false }
        do {
            _ = try await mutateIndex(lease) { try await client.deleteNodes(ids: ids) }
            try lease.check(); selectedIDs.subtract(ids)
            await refreshAfterMutation(lease); return lease.isValid
        } catch { fail(error, lease); return false }
    }

    // MARK: Search & previews

    public func search(_ query: String) {
        guard let lease = vault.gate.lease else { return }
        cancelSearch(); searchQuery = query
        guard !query.trimmingCharacters(in: .whitespaces).isEmpty else { return }
        let revision = searchRevision
        isSearching = true
        searchDebounce = Task {
            try? await Task.sleep(nanoseconds: searchDebounceNanos)
            guard !Task.isCancelled else { return }; await searchPage(query, revision, lease)
        }
    }
    public func performSearchNow(_ query: String) async {
        guard let lease = vault.gate.lease else { return }
        cancelSearch(); searchQuery = query; isSearching = true
        await searchPage(query, searchRevision, lease)
    }
    public func loadMoreSearchResults() async {
        guard let lease = vault.gate.lease, searchHasMore, !isSearching else { return }
        isSearching = true; await searchPage(searchQuery, searchRevision, lease)
    }
    private func searchPage(_ query: String, _ revision: UInt64, _ lease: SessionLease) async {
        let offset = searchOffset, size = 200
        defer { if revision == searchRevision { isSearching = false } }
        do {
            let results = try await lease.call { try await client.search(query: query, offset: offset, limit: UInt32(size + 1)) }
            guard lease.isValid, revision == searchRevision, !Task.isCancelled else { return }
            let page = results.prefix(size)
            var ids = Set(searchResults.map(\.id))
            searchResults.append(contentsOf: page.filter { ids.insert($0.id).inserted })
            searchOffset = UInt32(clamping: UInt64(offset) + UInt64(page.count))
            searchHasMore = results.count > size && searchOffset > offset
        } catch {
            if revision == searchRevision, !Task.isCancelled { fail(error, lease) }
        }
    }
    public func cancelSearch() {
        searchDebounce?.cancel(); searchDebounce = nil; searchRevision += 1
        searchQuery = ""; searchResults = []; isSearching = false; searchOffset = 0; searchHasMore = false
    }
    public func locateInCurrentFolder(nodeID: String, maxPages: Int = 20) async -> Bool {
        guard let lease = vault.gate.lease, listedRevision == navigationRevision else { return false }
        let revision = navigationRevision
        if containsItem(nodeID) { return true }
        for _ in 0..<max(0, maxPages) {
            guard hasMore else { break }
            let offset = nextPageOffset
            await loadMore()
            guard lease.isValid, revision == navigationRevision, !Task.isCancelled else { return false }
            if containsItem(nodeID) { return true }
            if nextPageOffset == offset { break }
        }
        return false
    }
    @discardableResult public func showInFolder(_ node: VaultNode) async -> Bool {
        guard let lease = vault.gate.lease else { return false }
        let revision = request(node.parentID)
        guard await listFolder(node.parentID, revision: revision, lease: lease),
              lease.isValid, revision == navigationRevision, await locateInCurrentFolder(nodeID: node.id),
              lease.isValid, revision == navigationRevision else { return false }
        select(node.id); return true
    }
    public func setActivePreview(_ node: VaultNode?) { activePreview = vault.gate.lease == nil ? nil : node }

    /// Call on *every* return from a potentially mutating sync/upload, even a skip or error.
    public func invalidateThumbnailsForIndexMutation() {
        vault.gate.invalidateContent(); synchronizeThumbnails()
    }
    private func synchronizeThumbnails() {
        if thumbnailCacheEpoch != vault.gate.contentRevision {
            thumbnailCacheEpoch = vault.gate.contentRevision
            thumbnailLoads.values.forEach { $0.cancel() }; thumbnailLoads.removeAll()
            videoPosterFailures.removeAll()
            thumbnailCache.removeAll()
        }
    }
    public func thumbnail(for node: VaultNode) -> CGImage? {
        guard vault.gate.lease != nil, node.hasThumb || node.isVideo || node.viewableKind == .image else { return nil }
        synchronizeThumbnails()
        return thumbnailCache[ThumbnailKey(node, epoch: thumbnailCacheEpoch)]
    }
    public func thumbnail(for id: String) -> CGImage? {
        guard vault.gate.lease != nil else { return nil }; synchronizeThumbnails()
        if let node = items.first(where: { $0.id == id }) ?? searchResults.first(where: { $0.id == id })
            ?? pins.first(where: { $0.id == id })?.node ?? activePreview.flatMap({ $0.id == id ? $0 : nil }) {
            return thumbnail(for: node)
        }
        return thumbnailCache[id]
    }
    public func loadThumbnail(for node: VaultNode) async {
        guard let lease = vault.gate.lease, node.hasThumb, thumbnail(for: node) == nil else { return }
        let key = ThumbnailKey(node, epoch: thumbnailCacheEpoch)
        if let existing = thumbnailLoads[key] { await existing.value; return }
        let task = Task { await fetchThumbnail(key, lease: lease) }
        thumbnailLoads[key] = task; await task.value
    }
    /// Extracts a first-frame poster or downsampled image thumbnail on-the-fly in memory for existing
    /// vault videos (`.mp4`, `.mov`, etc.) and images (`.jpg`, `.heic`, etc.) that lack a pre-sealed
    /// thumbnail blob. Never writes decrypted bytes to disk; wiped on lock.
    public func loadVideoPosterIfNeeded(for node: VaultNode) async {
        let canFallbackImage = node.viewableKind == .image && node.size <= 32 << 20
        guard let lease = vault.gate.lease,
              (node.isVideo || canFallbackImage),
              !node.hasThumb,
              node.size > 0,
              thumbnail(for: node) == nil else { return }
        let key = ThumbnailKey(node, epoch: thumbnailCacheEpoch)
        guard !videoPosterFailures.contains(key) else { return }
        if let existing = thumbnailLoads[key] { await existing.value; return }
        let task = Task { await fetchVideoPoster(node: node, key: key, lease: lease) }
        thumbnailLoads[key] = task; await task.value
    }
    private func fetchVideoPoster(node: VaultNode, key: ThumbnailKey, lease: SessionLease) async {
        defer { thumbnailLoads[key] = nil }
        await acquireVideoPosterSlot()
        defer { releaseVideoPosterSlot() }
        guard !Task.isCancelled, lease.isValid, key.epoch == vault.gate.contentRevision else { return }
        do {
            let image: CGImage
            if node.isVideo {
                image = try await InMemoryVideoPoster.extractVaultPoster(vault: vault, node: node, lease: lease, maxPixelSize: 480)
            } else {
                let loader = InMemoryMediaLoader(vault: vault)
                let preview = try await DownloadGuard.run(vault: vault, lease: lease) {
                    try await loader.loadGalleryPreviewImage(node: node, lease: lease, maxPixelSize: 320)
                }
                image = preview.cgImage
            }
            guard !Task.isCancelled, lease.isValid, key.epoch == vault.gate.contentRevision else { return }
            thumbnailCache[key] = image
        } catch is CancellationError {
        } catch {
            if !Task.isCancelled, lease.isValid, key.epoch == vault.gate.contentRevision {
                videoPosterFailures.insert(key)
            }
        }
    }
    private func acquireVideoPosterSlot() async {
        if activeVideoPosters < 2 {
            activeVideoPosters += 1
            return
        }
        await withCheckedContinuation { cont in
            videoPosterWaiters.append(cont)
        }
    }
    private func releaseVideoPosterSlot() {
        if !videoPosterWaiters.isEmpty {
            let next = videoPosterWaiters.removeFirst()
            next.resume()
        } else {
            activeVideoPosters = max(0, activeVideoPosters - 1)
        }
    }
    private func fetchThumbnail(_ key: ThumbnailKey, lease: SessionLease) async {
        defer { thumbnailLoads[key] = nil }
        guard !Task.isCancelled else { return }
        do {
            guard let bytes = try await DownloadGuard.run(vault: vault, lease: lease, operation: { try await client.thumbnail(id: key.id) }) else { return }
            let token = VaultCancellationToken(), gate = vault.gate
            let image = try await withTaskCancellationHandler {
                try await SessionLease.$performing.withValue(lease) {
                    try await BlockingIO.images.run {
                        try ViewerBudget.decode(bytes, browsing: true) {
                            try lease.check()
                            guard !token.isCancelled(), key.epoch == gate.currentContentRevision else { throw CancellationError() }
                        }.cgImage
                    }
                }
            } onCancel: { token.cancel() }
            guard !Task.isCancelled, lease.isValid, key.epoch == vault.gate.contentRevision else { return }
            thumbnailCache[key] = image
        } catch {
            if !Task.isCancelled, key.epoch == vault.gate.contentRevision {
                if let clientError = error as? SsyncClientError,
                   clientError == .budgetExceeded || clientError == .unsupportedMedia {
                    return
                }
                fail(error, lease)
            }
        }
    }
    public var thumbnailCacheBytes: Int { synchronizeThumbnails(); return thumbnailCache.totalBytes }
    public var thumbnailCacheCount: Int { synchronizeThumbnails(); return thumbnailCache.count }

    // MARK: Pins & storage

    public func setPinned(_ node: VaultNode, pinned: Bool) async {
        guard let lease = vault.gate.lease else { return }
        do {
            try await lease.call { try await client.setPinned(id: node.id, pinned: pinned) }
            await refreshInventory(lease)
        } catch { fail(error, lease) }
    }
    public func listPins() async { if let lease = vault.gate.lease { await refreshInventory(lease) } }
    private func refreshInventory(_ lease: SessionLease) async {
        guard lease.isValid else { return }
        inventoryRevision += 1; let revision = inventoryRevision
        storageRevision += 1; let statsRequest = storageRevision
        do {
            let limit = max(1, min(1000, pinPageSize))
            attempts: for _ in 0..<3 {
                guard revision == inventoryRevision else { return }
                // Sampling detects observed churn; offset pagination is not a native snapshot.
                let beforeCount = try await lease.call { try await client.pinCount() }
                let beforeStats = try await lease.call { try await client.storageStats() }
                let first = try await lease.call { try await client.listPins(offset: 0, limit: limit) }
                var rows = first, ids = Set(first.map(\.id))
                guard ids.count == first.count, first.count == min(UInt64(limit), beforeCount) else { continue }
                while UInt64(rows.count) < beforeCount {
                    guard revision == inventoryRevision else { return }
                    guard let offset = UInt32(exactly: rows.count - 1) else { throw SsyncClientError.invalidArgument }
                    let page = try await lease.call { try await client.listPins(offset: offset, limit: min(1000, limit + 1)) }
                    guard page.count > 1, page.first == rows.last,
                          page.dropFirst().allSatisfy({ ids.insert($0.id).inserted }) else { continue attempts }
                    rows.append(contentsOf: page.dropFirst())
                }
                guard UInt64(rows.count) == beforeCount else { continue }
                if beforeCount > limit {
                    let head = try await lease.call { try await client.listPins(offset: 0, limit: limit) }
                    guard let tailOffset = UInt32(exactly: beforeCount - UInt64(limit)) else { throw SsyncClientError.budgetExceeded }
                    let tail = try await lease.call { try await client.listPins(offset: tailOffset, limit: limit) }
                    guard head == first, tail.elementsEqual(rows.suffix(Int(limit))) else { continue }
                }
                let afterCount = try await lease.call { try await client.pinCount() }
                let afterStats = try await lease.call { try await client.storageStats() }
                guard afterCount == beforeCount, afterStats == beforeStats else { continue }
                guard lease.isValid, revision == inventoryRevision else { return }
                pins = rows; pinInventoryMayBeStale = false
                if statsRequest == storageRevision { publishStats(afterStats) }; return
            }
            throw SsyncClientError.conflict
        } catch {
            guard lease.isValid, revision == inventoryRevision else { return }
            pinInventoryMayBeStale = true; fail(error, lease)
            if statsRequest == storageRevision { await refreshStorageStats(lease) }
        }
    }
    public func downloadPinsNow() async {
        guard let lease = vault.gate.lease, !isDownloadingPins else { return }
        let permit = PinPolicyPermit(preferences, monitor); pinPermit = permit
        isDownloadingPins = true; resetPinRun(); pinDownloadProgress = nil; lastError = nil
        defer { if lease.isValid { isDownloadingPins = false; pinPermit = nil } }
        var prior: PinProgress?
        let partial = "Some pins could not be downloaded. Retry when ready."
        do {
            while true {
                let progress = try await DownloadGuard.pinStep(vault, lease, permit: permit)
                guard lease.isValid else { return }
                pinDownloadProgress = progress
                recordPinStep(progress)
                if progress.failedFiles > 0 { pinFailure("partial", partial) }
                if progress.done { break }
                if progress.storedBytes == 0 {
                    let stuck = prior.map {
                        progress.remainingFiles >= $0.remainingFiles && progress.remainingBytes >= $0.remainingBytes
                    } ?? false
                    if progress.remainingFiles <= progress.failedFiles || stuck {
                        pinFailure("partial", partial); break
                    }
                }
                prior = progress
            }
        } catch is CancellationError { /* Stop still refreshes the inventory below. */ }
        catch PinPolicyPermit.Denied.wifiRequired { if lease.isValid { pinFailure("wifi", "Pinned downloads require Wi-Fi.") } }
        catch { if lease.isValid { pinFailure("download", SsyncClientError.safeMessage(error)) } }
        await refreshInventory(lease)
    }
    private func recordPinStep(_ step: PinProgress) {
        pinRunTotalReceivedBytes = Self.sum(pinRunTotalReceivedBytes, step.downloadedBytes)
        pinRunRemainingBytes = step.remainingBytes; pinRunRemainingFiles = step.remainingFiles
        if pinRunBaselineRemainingBytes == nil, step.remainingBytes > 0 {
            pinRunBaselineRemainingBytes = step.remainingBytes
        }
        if step.done && step.remainingFiles == 0 {
            pinRunLogicalProgress = 1
        } else if let baseline = pinRunBaselineRemainingBytes, step.remainingBytes > 0, step.remainingBytes <= baseline {
            let fraction = Double(baseline - step.remainingBytes) / Double(baseline)
            pinRunLogicalProgress = min(0.99, fraction)
        } else {
            pinRunLogicalProgress = nil
        }
    }
    private static func sum(_ lhs: UInt64, _ rhs: UInt64) -> UInt64 { min(lhs, UInt64.max - rhs) + rhs }
    private func pinFailure(_ key: String, _ message: String) {
        pinRunFailureKey = key; pinRunFailureMessage = message; lastError = message
    }
    public func dismissPinRunFailure() {
        if lastError == pinRunFailureMessage { lastError = nil }
        pinRunFailureKey = nil; pinRunFailureMessage = nil
    }
    private func resetPinRun() {
        pinRunBaselineRemainingBytes = nil; pinRunTotalReceivedBytes = 0; pinRunLogicalProgress = nil
        pinRunRemainingBytes = 0; pinRunRemainingFiles = 0
        dismissPinRunFailure()
    }
    public func stopPinDownload() { pinPermit?.stop() }

    private func publishStats(_ stats: StorageStats?) {
        storageStats = stats; authoritativePinnedBytes = stats?.pinnedBytes ?? 0
    }

    public func refreshStorageStats() async { if let lease = vault.gate.lease { await refreshStorageStats(lease) } }
    private func refreshStorageStats(_ lease: SessionLease) async {
        storageRevision += 1; let revision = storageRevision
        do {
            let stats = try await lease.call { try await client.storageStats() }
            if lease.isValid, revision == storageRevision { publishStats(stats) }
        } catch {
            guard lease.isValid, revision == storageRevision else { return }
            publishStats(nil); fail(error, lease)
        }
    }
    public func loadFolderStats(for id: String) async {
        guard let lease = vault.gate.lease else { return }
        let navigation = navigationRevision; statsRevision += 1; let request = statsRevision; folderStats = nil
        do {
            let stats = try await lease.call { try await client.folderStats(id: id) }
            if lease.isValid, navigation == navigationRevision, request == statsRevision { folderStats = stats }
        } catch { if navigation == navigationRevision, request == statsRevision { fail(error, lease) } }
    }
    @discardableResult public func clearCache() async -> UInt64 {
        guard let lease = vault.gate.lease else { return 0 }; invalidateThumbnailsForIndexMutation()
        do {
            let freed = try await lease.call { try await client.clearCache() }; try lease.check(); invalidateThumbnailsForIndexMutation()
            await refreshInventory(lease); return lease.isValid ? freed : 0
        } catch { if lease.isValid { invalidateThumbnailsForIndexMutation() }; fail(error, lease); return 0 }
    }
    public func setSpaceReserve(_ bytes: UInt64) async {
        guard let lease = vault.gate.lease else { return }; preferences.spaceReserveBytes = bytes
        do { try await DownloadGuard.applyReserve(vault, lease) }
        catch { fail(error, lease) }
    }
    public func containsItem(_ id: String) -> Bool { items.contains { $0.id == id } }

    // MARK: Trash & Version History

    public var hasMoreTrash: Bool { UInt64(nextTrashOffset) < trashTotal }
    public var hasMoreDeleted: Bool { deletedHasMoreFlag }

    public func refreshTrash() async {
        guard let lease = vault.gate.lease else { return }
        trashRevision += 1
        let rev = trashRevision
        isLoadingTrash = true
        defer { if rev == trashRevision { isLoadingTrash = false } }
        do {
            let count = try await lease.call { try await client.trashCount() }
            let rows = try await lease.call { try await client.listTrash(offset: 0, limit: pageSize) }
            guard lease.isValid, rev == trashRevision else { return }
            trashItems = rows
            nextTrashOffset = UInt32(clamping: rows.count)
            trashTotal = rows.isEmpty ? 0 : count
        } catch {
            if rev == trashRevision { fail(error, lease) }
        }
    }

    public func loadMoreTrash() async {
        guard let lease = vault.gate.lease, hasMoreTrash, !isLoadingTrash else { return }
        let rev = trashRevision
        let offset = nextTrashOffset
        isLoadingTrash = true
        defer { if rev == trashRevision { isLoadingTrash = false } }
        do {
            let count = try await lease.call { try await client.trashCount() }
            let rows = try await lease.call { try await client.listTrash(offset: offset, limit: pageSize) }
            guard lease.isValid, rev == trashRevision, nextTrashOffset == offset else { return }
            var seen = Set(trashItems.map(\.id))
            trashItems.append(contentsOf: rows.filter { seen.insert($0.id).inserted })
            nextTrashOffset = UInt32(clamping: UInt64(offset) + UInt64(rows.count))
            if rows.isEmpty || nextTrashOffset == UInt32.max {
                trashTotal = UInt64(nextTrashOffset)
            } else {
                trashTotal = count
            }
        } catch {
            if rev == trashRevision { fail(error, lease) }
        }
    }

    public func setDeletedQuery(_ query: String) {
        deletedSearchDebounce?.cancel(); deletedSearchDebounce = nil
        deletedQuery = query
    }

    public func searchDeletedNodes(_ query: String, parentID: String? = nil) {
        guard vault.gate.lease != nil else { return }
        deletedSearchDebounce?.cancel(); deletedSearchDebounce = nil
        deletedRevision += 1
        deletedQuery = query
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        let nanos = trimmed.isEmpty ? 0 : searchDebounceNanos
        deletedSearchDebounce = Task {
            if nanos > 0 {
                try? await Task.sleep(nanoseconds: nanos)
            }
            guard !Task.isCancelled else { return }
            await refreshDeletedNodes(parentID: parentID)
        }
    }

    public func refreshDeletedNodes(parentID: String? = nil) async {
        guard let lease = vault.gate.lease else { return }
        deletedSearchDebounce?.cancel(); deletedSearchDebounce = nil
        deletedRevision += 1
        let rev = deletedRevision
        let trimmed = deletedQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        isLoadingDeleted = true
        defer { if rev == deletedRevision { isLoadingDeleted = false } }
        do {
            if trimmed.isEmpty {
                let count = try await lease.call { try await client.deletedNodeCount(parentId: parentID) }
                let rows = try await lease.call {
                    try await client.listDeletedNodes(parentId: parentID, query: nil, offset: 0, limit: pageSize)
                }
                guard lease.isValid, rev == deletedRevision else { return }
                deletedItems = rows
                nextDeletedOffset = UInt32(clamping: rows.count)
                deletedTotal = rows.isEmpty ? 0 : count
                deletedHasMoreFlag = UInt64(nextDeletedOffset) < deletedTotal
            } else {
                let rows = try await lease.call {
                    try await client.listDeletedNodes(parentId: parentID, query: trimmed, offset: 0, limit: pageSize + 1)
                }
                guard lease.isValid, rev == deletedRevision else { return }
                let clipped = Array(rows.prefix(Int(pageSize)))
                deletedItems = clipped
                nextDeletedOffset = UInt32(clamping: clipped.count)
                deletedHasMoreFlag = rows.count > Int(pageSize) && !clipped.isEmpty
                deletedTotal = UInt64(clipped.count) + (deletedHasMoreFlag ? 1 : 0)
            }
        } catch {
            if rev == deletedRevision { fail(error, lease) }
        }
    }

    public func loadMoreDeletedNodes(parentID: String? = nil) async {
        guard let lease = vault.gate.lease, hasMoreDeleted, !isLoadingDeleted else { return }
        let rev = deletedRevision
        let trimmed = deletedQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        let offset = nextDeletedOffset
        isLoadingDeleted = true
        defer { if rev == deletedRevision { isLoadingDeleted = false } }
        do {
            let rows = try await lease.call {
                try await client.listDeletedNodes(
                    parentId: parentID, query: trimmed.isEmpty ? nil : trimmed, offset: offset, limit: pageSize + 1)
            }
            guard lease.isValid, rev == deletedRevision, nextDeletedOffset == offset else { return }
            let clipped = Array(rows.prefix(Int(pageSize)))
            if trimmed.isEmpty {
                let count = try await lease.call { try await client.deletedNodeCount(parentId: parentID) }
                guard lease.isValid, rev == deletedRevision, nextDeletedOffset == offset else { return }
                var seen = Set(deletedItems.map(\.id))
                deletedItems.append(contentsOf: clipped.filter { seen.insert($0.id).inserted })
                nextDeletedOffset = UInt32(clamping: UInt64(offset) + UInt64(clipped.count))
                if clipped.isEmpty || nextDeletedOffset == UInt32.max {
                    deletedTotal = UInt64(nextDeletedOffset)
                    deletedHasMoreFlag = false
                } else {
                    deletedTotal = count
                    deletedHasMoreFlag = rows.count > Int(pageSize) && UInt64(nextDeletedOffset) < count
                }
            } else {
                var seen = Set(deletedItems.map(\.id))
                deletedItems.append(contentsOf: clipped.filter { seen.insert($0.id).inserted })
                nextDeletedOffset = UInt32(clamping: UInt64(offset) + UInt64(clipped.count))
                deletedHasMoreFlag = rows.count > Int(pageSize) && !clipped.isEmpty && nextDeletedOffset < UInt32.max
                deletedTotal = UInt64(deletedItems.count) + (deletedHasMoreFlag ? 1 : 0)
            }
        } catch {
            if rev == deletedRevision { fail(error, lease) }
        }
    }

    public func trashNodes(_ ids: [String]) async -> Bool {
        guard let lease = vault.gate.lease, !ids.isEmpty else { return false }
        do {
            _ = try await mutateIndex(lease) { try await client.trashNodes(ids: ids) }
            try lease.check()
            selectedIDs.subtract(ids)
            let gone = Set(ids)
            if let cutIdx = ancestors.firstIndex(where: { gone.contains($0.id) }) {
                let fallback = cutIdx == 0 ? VaultNode.rootID : ancestors[cutIdx - 1].id
                _ = await listFolder(fallback, revision: request(fallback), lease: lease)
                await refreshActiveSearchIfNeeded(lease)
                await refreshInventory(lease)
            } else {
                await refreshAfterMutation(lease)
            }
            await refreshTrash()
            return lease.isValid
        } catch {
            fail(error, lease)
            return false
        }
    }

    public func restoreTrashNodes(_ ids: [String]) async -> Bool {
        guard let lease = vault.gate.lease, !ids.isEmpty else { return false }
        do {
            _ = try await mutateIndex(lease) { try await client.restoreTrashNodes(ids: ids) }
            try lease.check()
            await refreshTrash()
            await refreshAfterMutation(lease)
            return lease.isValid
        } catch {
            fail(error, lease)
            return false
        }
    }

    public func purgeTrashNodes(_ ids: [String]) async -> Bool {
        guard let lease = vault.gate.lease, !ids.isEmpty else { return false }
        do {
            _ = try await mutateIndex(lease) { try await client.purgeTrashNodes(ids: ids) }
            try lease.check()
            await refreshTrash()
            await refreshDeletedNodes()
            await refreshStorageStats(lease)
            return lease.isValid
        } catch {
            fail(error, lease)
            return false
        }
    }

    public func emptyTrash() async -> Bool {
        guard let lease = vault.gate.lease else { return false }
        do {
            _ = try await mutateIndex(lease) { try await client.emptyTrash() }
            try lease.check()
            await refreshTrash()
            await refreshDeletedNodes()
            await refreshStorageStats(lease)
            return lease.isValid
        } catch {
            fail(error, lease)
            return false
        }
    }

    public func refreshVersionHistoryLimit() async {
        guard let lease = vault.gate.lease else { return }
        if let limit = try? await lease.call({ try await client.versionHistoryLimit() }), lease.isValid {
            versionHistoryLimit = limit
        }
    }

    @discardableResult
    public func setVersionHistoryLimit(_ limit: UInt32) async -> Bool {
        guard let lease = vault.gate.lease else { return false }
        let clamped = min(max(limit, VersionHistoryLimits.minVersions), VersionHistoryLimits.maxVersions)
        do {
            try await lease.call { try await client.setVersionHistoryLimit(clamped) }
            guard lease.isValid else { return false }
            versionHistoryLimit = clamped
            return true
        } catch {
            fail(error, lease)
            return false
        }
    }

    public func listNodeVersions(id: String) async throws -> [VaultNodeVersion] {
        guard let lease = vault.gate.lease else { throw SsyncClientError.locked }
        async let limitTask = lease.call { try await client.versionHistoryLimit() }
        let list = try await lease.call { try await client.listNodeVersions(id: id) }
        if let limit = try? await limitTask, lease.isValid {
            versionHistoryLimit = limit
        }
        return list
    }

    public func restoreNodeVersion(id: String, versionSeq: UInt64) async -> VaultNode? {
        guard let lease = vault.gate.lease else { return nil }
        do {
            let node = try await mutateIndex(lease) {
                try await client.restoreNodeVersion(id: id, versionSeq: versionSeq)
            }
            try lease.check()
            await refreshTrash()
            await refreshDeletedNodes()
            await refreshAfterMutation(lease)
            return lease.isValid ? node : nil
        } catch {
            fail(error, lease)
            return nil
        }
    }

    public func readVersionTextPreview(id: String, versionSeq: UInt64, maxBytes: UInt32 = 256 * 1024) async -> String? {
        guard let lease = vault.gate.lease, maxBytes > 0 else { return nil }
        do {
            let data = try await DownloadGuard.run(vault: vault, lease: lease) {
                try await client.readNodeVersionRange(id: id, versionSeq: versionSeq, offset: 0, len: maxBytes)
            }
            guard lease.isValid else { return nil }
            return Self.decodeSafeUTF8Preview(data, mayBeTruncated: data.count == Int(maxBytes))
        } catch {
            return nil
        }
    }

    /// Decodes a bounded UTF-8 byte slice, trimming 1–3 trailing incomplete UTF-8 continuation/lead bytes
    /// when `mayBeTruncated` indicates the slice stopped at `maxBytes` mid-scalar (e.g. >256 KiB Thai/CJK/Emoji).
    static func decodeSafeUTF8Preview(_ data: Data, mayBeTruncated: Bool) -> String? {
        guard !data.contains(0) else { return nil }
        if let exact = String(data: data, encoding: .utf8) {
            return exact
        }
        guard mayBeTruncated, !data.isEmpty else { return nil }
        let maxTrim = min(3, data.count)
        for trim in 1...maxTrim {
            let idx = data.count - trim
            let byte = data[idx]
            if (byte & 0xC0) == 0x80 {
                continue
            }
            let expectedLength: Int
            switch byte {
            case 0xC2...0xDF: expectedLength = 2
            case 0xE0...0xEF: expectedLength = 3
            case 0xF0...0xF4: expectedLength = 4
            default: return nil
            }
            guard trim < expectedLength else { return nil }
            return String(data: data.prefix(idx), encoding: .utf8)
        }
        return nil
    }

    /// Reads and downsamples an image version in memory (never writing temporary files to disk),
    /// respecting `ViewerBudget.galleryEncodedCap` and pixel-dimension admission limits.
    public func readVersionImagePreview(
        id: String,
        versionSeq: UInt64,
        size: UInt64,
        maxPixelSize: Int = 1024
    ) async -> CGImage? {
        guard let lease = vault.gate.lease else { return nil }
        do {
            if size > 0, size <= UInt64(ViewerBudget.galleryEncodedCap) {
                let bytes = try await DownloadGuard.run(vault: vault, lease: lease) { [client] in
                    let reader = try await client.openNodeVersion(id: id, versionSeq: versionSeq)
                    return try await BlockingIO.shared.run {
                        try lease.check()
                        let actualSize = try reader.size()
                        guard actualSize > 0, actualSize <= UInt64(ViewerBudget.galleryEncodedCap) else {
                            throw SsyncClientError.budgetExceeded
                        }
                        var buffer = Data()
                        buffer.reserveCapacity(Int(actualSize))
                        while true {
                            try lease.check()
                            try Task.checkCancellation()
                            let chunk = try reader.readNext(len: FileHandleByteSource.chunkSize)
                            if chunk.isEmpty { break }
                            guard UInt64(buffer.count + chunk.count) <= UInt64(ViewerBudget.galleryEncodedCap) else {
                                throw SsyncClientError.budgetExceeded
                            }
                            buffer.append(chunk)
                        }
                        guard UInt64(buffer.count) == actualSize else { throw SsyncClientError.contentHashMismatch }
                        return buffer
                    }
                }
                guard lease.isValid, !Task.isCancelled else { return nil }
                let token = VaultCancellationToken()
                let preview = try await withTaskCancellationHandler {
                    try await SessionLease.$performing.withValue(lease) {
                        try await BlockingIO.images.run {
                            try ViewerBudget.decodeGallery(bytes, maxPixelSize: maxPixelSize) {
                                try lease.check()
                                if token.isCancelled() { throw CancellationError() }
                            }
                        }
                    }
                } onCancel: { token.cancel() }
                return lease.isValid ? preview.cgImage : nil
            }
            // Fallback for oversized images that still carry a bounded pre-sealed version thumbnail.
            guard let thumbBytes = try await DownloadGuard.run(vault: vault, lease: lease, operation: {
                try await client.nodeVersionThumbnail(id: id, versionSeq: versionSeq)
            }), lease.isValid else {
                return nil
            }
            let token = VaultCancellationToken()
            let thumb = try await withTaskCancellationHandler {
                try await SessionLease.$performing.withValue(lease) {
                    try await BlockingIO.images.run {
                        try ViewerBudget.decode(thumbBytes, browsing: true) {
                            try lease.check()
                            if token.isCancelled() { throw CancellationError() }
                        }
                    }
                }
            } onCancel: { token.cancel() }
            return lease.isValid ? thumb.cgImage : nil
        } catch {
            return nil
        }
    }
}
