import Foundation
import Darwin

// MARK: - Browsing

public enum NodeKind: String, Sendable, Codable, Hashable {
    case dir
    case file
}

public enum PinState: String, Sendable, Codable, Hashable {
    case none
    case pinned
    case inherited

    /// Unknown values from a newer helper are shown as not pinned.
    public init(from decoder: any Decoder) throws {
        self = PinState(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .none
    }
}

public enum LocalState: String, Sendable, Codable, Hashable {
    case none
    case partial
    case full

    public init(from decoder: any Decoder) throws {
        self = LocalState(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .none
    }
}

/// Order of `list_children`. Folders always come first; ties are broken by display name.
public enum SortKey: String, Sendable, Codable, Hashable, CaseIterable, Identifiable {
    case name
    case mtime
    case size
    case takenAt = "taken_at"

    public var id: String { rawValue }

    public var label: String {
        switch self {
        case .name: "Name"
        case .mtime: "Date Modified"
        case .size: "Size"
        case .takenAt: "Date Taken"
        }
    }
}

/// A file or folder of the vault, decrypted by the helper. Lives in memory only.
public struct VaultNode: Sendable, Codable, Hashable, Identifiable {
    public static let rootID = "00000000000000000000000000000000"

    public var id: String
    public var parentID: String
    public var name: String
    public var displayName: String
    public var kind: NodeKind
    public var size: UInt64
    public var mtimeMs: Int64
    public var mime: String
    public var width: UInt32
    public var height: UInt32
    public var durationMs: UInt64
    public var takenAtMs: Int64
    public var hasThumb: Bool
    public var pin: PinState
    public var local: LocalState

    public init(
        id: String, parentID: String = VaultNode.rootID, name: String, displayName: String? = nil,
        kind: NodeKind = .file, size: UInt64 = 0, mtimeMs: Int64 = 0, mime: String = "", width: UInt32 = 0,
        height: UInt32 = 0, durationMs: UInt64 = 0, takenAtMs: Int64 = 0, hasThumb: Bool = false,
        pin: PinState = .none, local: LocalState = .none
    ) {
        self.id = id
        self.parentID = parentID
        self.name = name
        self.displayName = displayName ?? name
        self.kind = kind
        self.size = size
        self.mtimeMs = mtimeMs
        self.mime = mime
        self.width = width
        self.height = height
        self.durationMs = durationMs
        self.takenAtMs = takenAtMs
        self.hasThumb = hasThumb
        self.pin = pin
        self.local = local
    }

    enum CodingKeys: String, CodingKey {
        case id
        case parentID = "parent_id"
        case name
        case displayName = "display_name"
        case kind
        case size
        case mtimeMs = "mtime_ms"
        case mime
        case width
        case height
        case durationMs = "duration_ms"
        case takenAtMs = "taken_at_ms"
        case hasThumb = "has_thumb"
        case pin
        case local
    }

    public init(from decoder: any Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        parentID = try c.decodeIfPresent(String.self, forKey: .parentID) ?? VaultNode.rootID
        name = try c.decode(String.self, forKey: .name)
        displayName = try c.decodeIfPresent(String.self, forKey: .displayName) ?? name
        kind = try c.decode(NodeKind.self, forKey: .kind)
        size = try c.decodeIfPresent(UInt64.self, forKey: .size) ?? 0
        mtimeMs = try c.decodeIfPresent(Int64.self, forKey: .mtimeMs) ?? 0
        mime = try c.decodeIfPresent(String.self, forKey: .mime) ?? ""
        width = try c.decodeIfPresent(UInt32.self, forKey: .width) ?? 0
        height = try c.decodeIfPresent(UInt32.self, forKey: .height) ?? 0
        durationMs = try c.decodeIfPresent(UInt64.self, forKey: .durationMs) ?? 0
        takenAtMs = try c.decodeIfPresent(Int64.self, forKey: .takenAtMs) ?? 0
        hasThumb = try c.decodeIfPresent(Bool.self, forKey: .hasThumb) ?? false
        pin = try c.decodeIfPresent(PinState.self, forKey: .pin) ?? .none
        local = try c.decodeIfPresent(LocalState.self, forKey: .local) ?? .none
    }

    public var isDirectory: Bool { kind == .dir }
    public var isRoot: Bool { id == Self.rootID }
    public var isPinned: Bool { pin != .none }
    /// Lower-cased extension of the display name (empty when none).
    public var fileExtension: String { (displayName as NSString).pathExtension.lowercased() }
    private var hasGenericMime: Bool {
        mime.isEmpty || mime.caseInsensitiveCompare("application/octet-stream") == .orderedSame
    }
    public var isImage: Bool {
        mime.hasPrefix("image/")
            || (hasGenericMime
                && ["jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "avif", "bmp", "tif", "tiff", "dng", "ico"]
                    .contains(fileExtension))
    }
    public var isVideo: Bool {
        mime.hasPrefix("video/")
            || (hasGenericMime && ["mp4", "mov", "m4v", "mkv", "webm", "avi", "3gp", "mpeg", "mpg"].contains(fileExtension))
    }
    public var isAudio: Bool {
        mime.hasPrefix("audio/")
            || (hasGenericMime && ["mp3", "m4a", "aac", "wav", "flac", "ogg", "oga", "opus", "aiff"].contains(fileExtension))
    }
    public var isPDF: Bool { mime == "application/pdf" || fileExtension == "pdf" }
    /// Files the full-screen lightbox can render in memory (image, video, audio, PDF or text).
    public var isPreviewable: Bool { !isDirectory && (isImage || isVideo || isAudio || isPDF || isText) }

    /// Text that can be shown as UTF-8 in the preview pane.
    public var isText: Bool {
        if mime.hasPrefix("text/") { return true }
        let textual = [
            "application/json", "application/xml", "application/x-yaml", "application/yaml", "application/toml",
            "application/javascript", "application/x-sh", "application/x-shellscript", "application/sql",
        ]
        if textual.contains(mime) { return true }
        let ext = (displayName as NSString).pathExtension.lowercased()
        return ["txt", "md", "markdown", "json", "csv", "tsv", "log", "xml", "yaml", "yml", "toml", "ini", "conf",
            "swift", "rs", "kt", "py", "js", "ts", "sh", "c", "h", "html", "css", "sql"].contains(ext)
    }

    public var modified: Date? { mtimeMs > 0 ? Date(timeIntervalSince1970: Double(mtimeMs) / 1000) : nil }
    public var taken: Date? { takenAtMs > 0 ? Date(timeIntervalSince1970: Double(takenAtMs) / 1000) : nil }

    /// SF Symbol for the node's type.
    public var symbolName: String {
        if isDirectory { return "folder.fill" }
        if isImage { return "photo" }
        if isVideo { return "film" }
        if isAudio { return "waveform" }
        if isPDF { return "doc.richtext" }
        if isText { return "doc.text" }
        return "doc"
    }
}

public struct NodePage: Sendable, Codable, Hashable {
    public var items: [VaultNode]
    public var total: UInt64
    public init(items: [VaultNode], total: UInt64) {
        self.items = items
        self.total = total
    }
}

public struct NodeList: Sendable, Codable, Hashable {
    public var items: [VaultNode]
    public init(items: [VaultNode]) { self.items = items }
}

public struct ThumbnailResult: Sendable, Codable, Hashable {
    public var dataB64: String?
    public init(dataB64: String?) { self.dataB64 = dataB64 }
    enum CodingKeys: String, CodingKey { case dataB64 = "data_b64" }

    public var data: Data? { dataB64.flatMap { Data(base64Encoded: $0) } }
}

public struct FilePreviewResult: Sendable, Codable, Hashable {
    public var dataB64: String
    public var size: UInt64
    public var mime: String
    public var truncated: Bool

    public init(dataB64: String, size: UInt64, mime: String, truncated: Bool) {
        self.dataB64 = dataB64
        self.size = size
        self.mime = mime
        self.truncated = truncated
    }

    enum CodingKeys: String, CodingKey {
        case dataB64 = "data_b64"
        case size
        case mime
        case truncated
    }
}

public struct OkResult: Sendable, Codable, Hashable {
    public var ok: Bool
    public init(ok: Bool) { self.ok = ok }
}

// MARK: - Pins & storage

public struct PinInfo: Sendable, Codable, Hashable, Identifiable {
    public var node: VaultNode
    public var fileCount: UInt64
    public var totalBytes: UInt64
    public var localFileCount: UInt64
    public var localBytes: UInt64

    public init(node: VaultNode, fileCount: UInt64, totalBytes: UInt64, localFileCount: UInt64, localBytes: UInt64) {
        self.node = node
        self.fileCount = fileCount
        self.totalBytes = totalBytes
        self.localFileCount = localFileCount
        self.localBytes = localBytes
    }

    public var id: String { node.id }
    public var isComplete: Bool { localFileCount >= fileCount && localBytes >= totalBytes }

    public var fraction: Double {
        if totalBytes > 0 { return min(1, Double(localBytes) / Double(totalBytes)) }
        if fileCount > 0 { return min(1, Double(localFileCount) / Double(fileCount)) }
        return 1
    }

    enum CodingKeys: String, CodingKey {
        case node
        case fileCount = "file_count"
        case totalBytes = "total_bytes"
        case localFileCount = "local_file_count"
        case localBytes = "local_bytes"
    }
}

public struct PinPage: Sendable, Codable, Hashable {
    public var items: [PinInfo]
    public var total: UInt64
    public init(items: [PinInfo], total: UInt64) {
        self.items = items
        self.total = total
    }
}

public struct PinProgress: Sendable, Codable, Hashable {
    public var downloadedBytes: UInt64
    public var storedBytes: UInt64?
    public var remainingBytes: UInt64
    public var remainingFiles: UInt64
    public var failedFiles: UInt64
    public var done: Bool

    public init(downloadedBytes: UInt64, storedBytes: UInt64? = nil, remainingBytes: UInt64, remainingFiles: UInt64, failedFiles: UInt64, done: Bool) {
        self.downloadedBytes = downloadedBytes
        self.storedBytes = storedBytes
        self.remainingBytes = remainingBytes
        self.remainingFiles = remainingFiles
        self.failedFiles = failedFiles
        self.done = done
    }

    enum CodingKeys: String, CodingKey {
        case downloadedBytes = "downloaded_bytes"
        case storedBytes = "stored_bytes"
        case remainingBytes = "remaining_bytes"
        case remainingFiles = "remaining_files"
        case failedFiles = "failed_files"
        case done
    }
}

public struct SpaceReserveResult: Sendable, Codable, Hashable {
    public var reserveBytes: UInt64
    public init(reserveBytes: UInt64) { self.reserveBytes = reserveBytes }
    enum CodingKeys: String, CodingKey { case reserveBytes = "reserve_bytes" }
}

public struct EvictCacheResult: Sendable, Codable, Hashable {
    public var freedBytes: UInt64
    public init(freedBytes: UInt64) { self.freedBytes = freedBytes }
    enum CodingKeys: String, CodingKey { case freedBytes = "freed_bytes" }
}

public struct ConnectionResult: Sendable, Codable, Hashable {
    public var serverURL: String
    public var deviceName: String
    public init(serverURL: String, deviceName: String) {
        self.serverURL = serverURL
        self.deviceName = deviceName
    }
    enum CodingKeys: String, CodingKey {
        case serverURL = "server_url"
        case deviceName = "device_name"
    }
}

// MARK: - Server address input

public enum ServerAddress {
    /// Trims whitespace and lowercases the scheme, so an auto-capitalized `Http://` is accepted by the
    /// helper's address parser. The rest of the address is kept as typed.
    public static func normalize(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let range = trimmed.range(of: "://") else { return trimmed }
        let scheme = trimmed[trimmed.startIndex..<range.lowerBound]
        guard !scheme.isEmpty, scheme.allSatisfy({ $0.isLetter }) else { return trimmed }
        return scheme.lowercased() + trimmed[range.lowerBound...]
    }

    /// Canonical request namespace used for setup rate-limit admission. Mirrors Core's
    /// `/v1` routing and admission identity: scheme, case-folded host, effective port,
    /// and deployment prefix. Unsupported URL spellings deliberately remain distinct.
    public static func admissionScope(_ raw: String) -> String? {
        let normalized = normalize(raw)
        guard let components = URLComponents(string: normalized),
            let scheme = components.scheme?.lowercased(), scheme == "http" || scheme == "https",
            let host = components.host, !host.isEmpty,
            let canonicalHost = canonicalAdmissionHost(host.hasPrefix("[") && host.hasSuffix("]")
                ? String(host.dropFirst().dropLast()) : host),
            components.user == nil, components.password == nil,
            components.query == nil, components.fragment == nil,
            components.percentEncodedPath.range(of: "%") == nil,
            components.percentEncodedPath.unicodeScalars.allSatisfy({ scalar in
                let b = scalar.value
                return (b >= 65 && b <= 90) || (b >= 97 && b <= 122) || (b >= 48 && b <= 57)
                    || "-._~!$&'()*+,;=:@/".unicodeScalars.contains(scalar)
            })
        else { return nil }
        let path = components.percentEncodedPath
        var trimmedPath = path.hasPrefix("/") ? String(path.dropFirst()) : path
        if trimmedPath.hasSuffix("/") { trimmedPath.removeLast() }
        let segments = trimmedPath.components(separatedBy: "/")
        if !trimmedPath.isEmpty && segments.contains(where: { $0.isEmpty || $0 == "." || $0 == ".." }) {
            return nil
        }
        var prefix = trimmedPath.isEmpty ? "" : "/" + trimmedPath
        if !prefix.hasSuffix("/v1") { prefix += "/v1" }
        let port = components.port ?? (scheme == "https" ? 443 : 80)
        guard (1...65535).contains(port) else { return nil }
        let authorityHost = canonicalHost.contains(":") ? "[\(canonicalHost)]" : canonicalHost
        return "\(scheme)://\(authorityHost):\(port)\(prefix)"
    }

    private static func canonicalAdmissionHost(_ host: String) -> String? {
        let lower = host.lowercased()
        guard !lower.contains("%") else { return nil }
        if lower.contains(":") {
            var address = in6_addr()
            guard lower.withCString({ inet_pton(AF_INET6, $0, &address) }) == 1 else { return nil }
            var buffer = [CChar](repeating: 0, count: Int(INET6_ADDRSTRLEN))
            guard inet_ntop(AF_INET6, &address, &buffer, socklen_t(buffer.count)) != nil else { return nil }
            return String(decoding: buffer.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }, as: UTF8.self)
        }
        guard lower.unicodeScalars.allSatisfy({
            CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyz0123456789._-").contains($0)
        }), !lower.isEmpty, !lower.hasSuffix(".."),
            !lower.trimmingCharacters(in: CharacterSet(charactersIn: ".")).split(separator: ".").contains(where: \.isEmpty)
        else { return nil }
        let parts = lower.split(separator: ".", omittingEmptySubsequences: false)
        let numeric = parts.allSatisfy { part in
            part.utf8.allSatisfy { (48...57).contains($0) } ||
                part.lowercased().hasPrefix("0x") && part.dropFirst(2).utf8.allSatisfy { b in
                    (48...57).contains(b) || (97...102).contains(b) || (65...70).contains(b)
                }
        }
        guard numeric else { return lower }
        guard parts.count == 4,
            let octets = Optional(parts.compactMap { UInt8($0) }), octets.count == 4
        else { return nil }
        return octets.map(String.init).joined(separator: ".")
    }

    /// True when the address uses plain HTTP (in any letter case); the UI must get a confirmation first.
    public static func isInsecure(_ raw: String) -> Bool {
        normalize(raw).hasPrefix("http://")
    }

    /// True when the address is a usable `http(s)://host…` string.
    public static func isValid(_ raw: String) -> Bool {
        let u = normalize(raw)
        guard u.hasPrefix("http://") || u.hasPrefix("https://"), let parsed = URL(string: u),
            parsed.host?.isEmpty == false
        else { return false }
        return true
    }
}

// MARK: - Ranged reads (lightbox / streaming)

/// One decrypted slice of a file from `read_file_range`. Held in memory only, never written to disk.
public struct FileRangeResult: Sendable, Codable, Hashable {
    public var dataB64: String
    public var offset: UInt64
    /// Total size of the file in bytes.
    public var size: UInt64
    public var mime: String
    /// True when this slice reaches the end of the file.
    public var eof: Bool

    public init(dataB64: String, offset: UInt64, size: UInt64, mime: String, eof: Bool) {
        self.dataB64 = dataB64
        self.offset = offset
        self.size = size
        self.mime = mime
        self.eof = eof
    }

    /// The decoded bytes (empty when the payload is not valid base64).
    public var data: Data { Data(base64Encoded: dataB64) ?? Data() }

    enum CodingKeys: String, CodingKey {
        case dataB64 = "data_b64"
        case offset
        case size
        case mime
        case eof
    }

    public init(from decoder: any Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        dataB64 = try c.decodeIfPresent(String.self, forKey: .dataB64) ?? ""
        offset = try c.decodeIfPresent(UInt64.self, forKey: .offset) ?? 0
        size = try c.decodeIfPresent(UInt64.self, forKey: .size) ?? 0
        mime = try c.decodeIfPresent(String.self, forKey: .mime) ?? ""
        eof = try c.decodeIfPresent(Bool.self, forKey: .eof) ?? false
    }
}

// MARK: - Trash & Version History

public enum VersionHistoryLimits {
    public static let defaultMaxVersions: UInt32 = 5
    public static let minVersions: UInt32 = 1
    public static let maxVersions: UInt32 = 50
}

public enum VaultNodeLifecycle: String, Sendable, Codable, Hashable {
    case live
    case trashed
    case purged

    public init(from decoder: any Decoder) throws {
        self = VaultNodeLifecycle(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .live
    }

    public var label: String {
        switch self {
        case .live: "Live"
        case .trashed: "In Trash"
        case .purged: "Emptied from Trash"
        }
    }
}

public struct VersionHistoryLimitResult: Sendable, Codable, Hashable {
    public var maxVersions: UInt32
    public init(maxVersions: UInt32) { self.maxVersions = maxVersions }
    enum CodingKeys: String, CodingKey { case maxVersions = "max_versions" }
}

/// One top-level item currently in Trash. Held in memory only.
public struct TrashItem: Sendable, Codable, Hashable, Identifiable {
    public var node: VaultNode
    public var originalParentID: String
    public var originalParentPath: String
    public var trashedSeq: UInt64
    public var trashedAtMs: Int64

    public init(
        node: VaultNode, originalParentID: String = VaultNode.rootID, originalParentPath: String = "/",
        trashedSeq: UInt64 = 0, trashedAtMs: Int64 = 0
    ) {
        self.node = node
        self.originalParentID = originalParentID
        self.originalParentPath = originalParentPath
        self.trashedSeq = trashedSeq
        self.trashedAtMs = trashedAtMs
    }

    public var id: String { node.id }
    public var trashedDate: Date? {
        trashedAtMs > 0 ? Date(timeIntervalSince1970: Double(trashedAtMs) / 1000) : node.modified
    }

    enum CodingKeys: String, CodingKey {
        case node
        case originalParentID = "original_parent_id"
        case originalParentPath = "original_parent_path"
        case trashedSeq = "trashed_seq"
        case trashedAtMs = "trashed_at_ms"
    }
}

public struct TrashPage: Sendable, Codable, Hashable {
    public var items: [TrashItem]
    public var total: UInt64
    public init(items: [TrashItem], total: UInt64) {
        self.items = items
        self.total = total
    }
}

public struct TrashNodesResult: Sendable, Codable, Hashable {
    public var trashedCount: UInt64
    public var headSeq: UInt64
    public init(trashedCount: UInt64, headSeq: UInt64) {
        self.trashedCount = trashedCount
        self.headSeq = headSeq
    }
    enum CodingKeys: String, CodingKey {
        case trashedCount = "trashed_count"
        case headSeq = "head_seq"
    }
}

public struct RestoreTrashNodesResult: Sendable, Codable, Hashable {
    public var items: [VaultNode]
    public var headSeq: UInt64
    public init(items: [VaultNode], headSeq: UInt64) {
        self.items = items
        self.headSeq = headSeq
    }
    enum CodingKeys: String, CodingKey {
        case items
        case headSeq = "head_seq"
    }
}

public struct PurgeTrashNodesResult: Sendable, Codable, Hashable {
    public var purgedCount: UInt64
    public var headSeq: UInt64
    public init(purgedCount: UInt64, headSeq: UInt64) {
        self.purgedCount = purgedCount
        self.headSeq = headSeq
    }
    enum CodingKeys: String, CodingKey {
        case purgedCount = "purged_count"
        case headSeq = "head_seq"
    }
}

public struct EmptyTrashResult: Sendable, Codable, Hashable {
    public var emptiedCount: UInt64
    public var headSeq: UInt64
    public init(emptiedCount: UInt64, headSeq: UInt64) {
        self.emptiedCount = emptiedCount
        self.headSeq = headSeq
    }
    enum CodingKeys: String, CodingKey {
        case emptiedCount = "emptied_count"
        case headSeq = "head_seq"
    }
}

/// One historical revision of a live, trashed, or permanently deleted node. Held in memory only.
public struct VaultNodeVersion: Sendable, Codable, Hashable, Identifiable {
    public var nodeID: String
    public var versionSeq: UInt64
    public var sourceSeq: UInt64
    public var sourceOp: UInt32
    public var name: String
    public var parentID: String
    public var parentPath: String
    public var kind: NodeKind
    public var size: UInt64
    public var mtimeMs: Int64
    public var createdAtMs: Int64
    public var deviceName: String
    public var contentHashHex: String
    public var hasThumb: Bool
    public var isCurrentHead: Bool
    public var lifecycle: VaultNodeLifecycle

    public init(
        nodeID: String, versionSeq: UInt64, sourceSeq: UInt64? = nil, sourceOp: UInt32 = 0, name: String,
        parentID: String = VaultNode.rootID, parentPath: String = "/", kind: NodeKind = .file, size: UInt64 = 0,
        mtimeMs: Int64 = 0, createdAtMs: Int64 = 0, deviceName: String = "", contentHashHex: String = "",
        hasThumb: Bool = false, isCurrentHead: Bool = false, lifecycle: VaultNodeLifecycle = .live
    ) {
        self.nodeID = nodeID
        self.versionSeq = versionSeq
        self.sourceSeq = sourceSeq ?? versionSeq
        self.sourceOp = sourceOp
        self.name = name
        self.parentID = parentID
        self.parentPath = parentPath
        self.kind = kind
        self.size = size
        self.mtimeMs = mtimeMs
        self.createdAtMs = createdAtMs
        self.deviceName = deviceName
        self.contentHashHex = contentHashHex
        self.hasThumb = hasThumb
        self.isCurrentHead = isCurrentHead
        self.lifecycle = lifecycle
    }

    public var id: String { "\(nodeID)#\(versionSeq)" }
    public var isDirectory: Bool { kind == .dir }
    public var modified: Date? { mtimeMs > 0 ? Date(timeIntervalSince1970: Double(mtimeMs) / 1000) : nil }
    public var created: Date? { createdAtMs > 0 ? Date(timeIntervalSince1970: Double(createdAtMs) / 1000) : nil }
    public var shortHash: String {
        contentHashHex.count >= 12 ? String(contentHashHex.prefix(12)) : contentHashHex
    }
    public var fileExtension: String { (name as NSString).pathExtension.lowercased() }
    public var isText: Bool {
        ["txt", "md", "markdown", "json", "csv", "tsv", "log", "xml", "yaml", "yml", "toml", "ini", "conf",
            "swift", "rs", "kt", "py", "js", "ts", "sh", "c", "h", "html", "css", "sql"].contains(fileExtension)
    }
    public var isImage: Bool {
        ["jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "avif", "bmp", "tif", "tiff", "ico"]
            .contains(fileExtension)
    }

    enum CodingKeys: String, CodingKey {
        case nodeID = "node_id"
        case versionSeq = "version_seq"
        case sourceSeq = "source_seq"
        case sourceOp = "source_op"
        case name
        case parentID = "parent_id"
        case parentPath = "parent_path"
        case kind
        case size
        case mtimeMs = "mtime_ms"
        case createdAtMs = "created_at_ms"
        case deviceName = "device_name"
        case contentHashHex = "content_hash_hex"
        case hasThumb = "has_thumb"
        case isCurrentHead = "is_current_head"
        case lifecycle
    }
}

public struct NodeVersionList: Sendable, Codable, Hashable {
    public var items: [VaultNodeVersion]
    public var maxVersions: UInt32

    public init(items: [VaultNodeVersion], maxVersions: UInt32 = VersionHistoryLimits.defaultMaxVersions) {
        self.items = items
        self.maxVersions = maxVersions
    }

    enum CodingKeys: String, CodingKey {
        case items
        case maxVersions = "max_versions"
    }
}

/// A node that was permanently removed / emptied from Trash (`removed = 1`) whose history can still be restored.
public struct DeletedVaultNode: Sendable, Codable, Hashable, Identifiable {
    public var id: String
    public var name: String
    public var kind: NodeKind
    public var size: UInt64
    public var mtimeMs: Int64
    public var deletedSeq: UInt64
    public var deletedAtMs: Int64
    public var deviceName: String
    public var originalParentID: String
    public var originalParentPath: String
    public var versionCount: UInt32

    public init(
        id: String, name: String, kind: NodeKind = .file, size: UInt64 = 0, mtimeMs: Int64 = 0,
        deletedSeq: UInt64 = 0, deletedAtMs: Int64 = 0, deviceName: String = "",
        originalParentID: String = VaultNode.rootID, originalParentPath: String = "/", versionCount: UInt32 = 1
    ) {
        self.id = id
        self.name = name
        self.kind = kind
        self.size = size
        self.mtimeMs = mtimeMs
        self.deletedSeq = deletedSeq
        self.deletedAtMs = deletedAtMs
        self.deviceName = deviceName
        self.originalParentID = originalParentID
        self.originalParentPath = originalParentPath
        self.versionCount = versionCount
    }

    public var isDirectory: Bool { kind == .dir }
    public var deletedDate: Date? { deletedAtMs > 0 ? Date(timeIntervalSince1970: Double(deletedAtMs) / 1000) : nil }
    public var modified: Date? { mtimeMs > 0 ? Date(timeIntervalSince1970: Double(mtimeMs) / 1000) : nil }
    public var symbolName: String { isDirectory ? "folder.fill" : "doc" }

    enum CodingKeys: String, CodingKey {
        case id
        case name
        case kind
        case size
        case mtimeMs = "mtime_ms"
        case deletedSeq = "deleted_seq"
        case deletedAtMs = "deleted_at_ms"
        case deviceName = "device_name"
        case originalParentID = "original_parent_id"
        case originalParentPath = "original_parent_path"
        case versionCount = "version_count"
    }
}

public struct DeletedNodePage: Sendable, Codable, Hashable {
    public var items: [DeletedVaultNode]
    public var total: UInt64
    public init(items: [DeletedVaultNode], total: UInt64) {
        self.items = items
        self.total = total
    }
}

/// Target opened inside `VersionHistorySheet` (from Files, Search, Trash, or Deleted History).
public struct VersionHistorySubject: Sendable, Hashable, Identifiable {
    public var id: String
    public var displayName: String
    public var kind: NodeKind
    public var lifecycle: VaultNodeLifecycle
    public var originPath: String?

    public init(
        id: String, displayName: String, kind: NodeKind, lifecycle: VaultNodeLifecycle, originPath: String? = nil
    ) {
        self.id = id
        self.displayName = displayName
        self.kind = kind
        self.lifecycle = lifecycle
        self.originPath = originPath
    }

    public static func live(_ node: VaultNode) -> Self {
        Self(id: node.id, displayName: node.displayName, kind: node.kind, lifecycle: .live)
    }

    public static func trashed(_ item: TrashItem) -> Self {
        Self(
            id: item.node.id, displayName: item.node.displayName, kind: item.node.kind, lifecycle: .trashed,
            originPath: item.originalParentPath)
    }

    public static func purged(_ item: DeletedVaultNode) -> Self {
        Self(
            id: item.id, displayName: item.name, kind: item.kind, lifecycle: .purged,
            originPath: item.originalParentPath)
    }

    public var isDirectory: Bool { kind == .dir }
}
