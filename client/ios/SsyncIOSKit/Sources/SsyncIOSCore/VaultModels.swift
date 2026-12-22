// Phase 1 data models for the sSync iOS core library.
//
// These are app-level Swift models (not the generated UniFFI ABI types). They are `Sendable`,
// `Hashable` value types and never carry secrets in their `description` output.
import Foundation
import SsyncBindings

// MARK: - Enums

/// Lifecycle state of the local vault.
public enum VaultState: String, Sendable, Hashable, CaseIterable {
    case notConfigured
    case locked
    case unlocked
}

/// Basic node kind. Viewable classification lives on `VaultNode`.
public enum NodeKind: String, Sendable, Hashable, CaseIterable {
    case dir
    case file
}

/// Sort keys for folder listings.
public enum SortKey: String, Sendable, Hashable, CaseIterable {
    case name
    case mtime
    case size
    case takenAt
}

/// Offline pin state of a node.
public enum PinState: String, Sendable, Hashable, CaseIterable {
    case none
    case pinned
    case inherited
}

/// How much of a file lives in the local cache.
public enum LocalState: String, Sendable, Hashable, CaseIterable {
    case none
    case partial
    case full
}

/// Coarse media classification used to pick a viewer.
public enum ViewableKind: String, Sendable, Hashable, CaseIterable {
    case image
    case video
    case audio
    case pdf
    case text
    case other

    /// True for kinds the in-app lightbox can render.
    public var isMediaOrDocument: Bool {
        switch self {
        case .image, .video, .audio, .pdf, .text: return true
        case .other: return false
        }
    }
}

// MARK: - VaultNode

/// One file or folder in the vault.
public struct VaultNode: Identifiable, Sendable, Hashable {
    /// The well-known root folder id (32 hex zeros).
    public static let rootID = String(repeating: "0", count: 32)

    public let id: String
    public let parentID: String
    public let name: String
    public let displayName: String
    public let kind: NodeKind
    public let size: UInt64
    public let mtimeMs: Int64
    public let mime: String
    public let width: UInt32
    public let height: UInt32
    public let durationMs: UInt64
    public let takenAtMs: Int64
    public let hasThumb: Bool
    public let pin: PinState
    public let local: LocalState

    public init(
        id: String, parentID: String, name: String, displayName: String, kind: NodeKind,
        size: UInt64 = 0, mtimeMs: Int64 = 0, mime: String = "", width: UInt32 = 0, height: UInt32 = 0,
        durationMs: UInt64 = 0, takenAtMs: Int64 = 0, hasThumb: Bool = false,
        pin: PinState = .none, local: LocalState = .none
    ) {
        self.id = id
        self.parentID = parentID
        self.name = name
        self.displayName = displayName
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

    /// Maps the generated UniFFI node into the app model.
    public init(_ node: SsyncBindings.Node) {
        self.init(
            id: node.id,
            parentID: node.parentId,
            name: node.name,
            displayName: node.displayName,
            kind: NodeKind(node.kind),
            size: node.size,
            mtimeMs: node.mtimeMs,
            mime: node.mime,
            width: node.width,
            height: node.height,
            durationMs: node.durationMs,
            takenAtMs: node.takenAtMs,
            hasThumb: node.hasThumb,
            pin: PinState(node.pin),
            local: LocalState(node.local)
        )
    }

    /// Lowercased file extension without the dot; empty for folders or extension-less names.
    public var fileExtension: String {
        guard kind == .file else { return "" }
        let ext = (name as NSString).pathExtension.lowercased()
        return ext
    }

    /// Which viewer (if any) can render this node.
    public var viewableKind: ViewableKind {
        guard kind == .file else { return .other }
        let m = mime.lowercased()
        let ext = fileExtension
        let generic = m.isEmpty || m == "application/octet-stream"
        if m == "application/pdf" || (generic && ext == "pdf") { return .pdf }
        if m.hasPrefix("image/") || (generic && ["jpg", "jpeg", "png", "gif", "webp", "bmp", "tiff", "tif", "heic", "heif", "avif", "dng", "ico"].contains(ext)) {
            return .image
        }
        if m.hasPrefix("video/") || (generic && ["mp4", "mov", "m4v", "avi", "mkv", "webm", "3gp", "mpeg", "mpg"].contains(ext)) { return .video }
        if m.hasPrefix("audio/") || (generic && ["m4a", "mp3", "aac", "wav", "flac", "ogg", "oga", "opus", "aiff"].contains(ext)) { return .audio }
        if m.hasPrefix("text/")
            || ["txt", "md", "markdown", "json", "csv", "log", "swift", "rs", "kt", "java", "py", "sh", "xml", "yaml", "yml", "toml", "ini", "html", "css", "js", "ts", "c", "h", "cpp", "hpp"].contains(ext) {
            return .text
        }
        return .other
    }

    /// True when the lightbox can open this node.
    public var isViewable: Bool { viewableKind.isMediaOrDocument }

    public var isDirectory: Bool { kind == .dir }
    public var isImage: Bool { viewableKind == .image }
    public var isVideo: Bool { viewableKind == .video }
    public var isAudio: Bool { viewableKind == .audio }
    public var isPDF: Bool { viewableKind == .pdf }
    public var isText: Bool { viewableKind == .text }
}

// MARK: - Result / stat models

/// Server health snapshot (`GET /v1/stats`), including optional Phase-2 disk/scrub fields.
public struct ServerInfo: Sendable, Hashable {
    public var protocolVersion: UInt32
    public var serverVersion: String
    public var vaultInitialized: Bool
    public var blobCount: UInt64
    public var blobBytes: UInt64
    public var logHead: UInt64
    public var logBytes: UInt64
    // Phase-2 optional fields (nil until the server wave ships).
    public var diskFreeBytes: UInt64?
    public var diskTotalBytes: UInt64?
    public var diskWarning: Bool?
    public var lastScrubMs: Int64?
    public var scrubCorruptCount: UInt64?
    /// Per-vault quota (nil when the server sets none or predates quotas).
    public var quotaBytes: UInt64?
    public var usedBytes: UInt64?

    public init(
        protocolVersion: UInt32, serverVersion: String, vaultInitialized: Bool,
        blobCount: UInt64, blobBytes: UInt64, logHead: UInt64, logBytes: UInt64,
        diskFreeBytes: UInt64? = nil, diskTotalBytes: UInt64? = nil, diskWarning: Bool? = nil,
        lastScrubMs: Int64? = nil, scrubCorruptCount: UInt64? = nil,
        quotaBytes: UInt64? = nil, usedBytes: UInt64? = nil
    ) {
        self.protocolVersion = protocolVersion
        self.serverVersion = serverVersion
        self.vaultInitialized = vaultInitialized
        self.blobCount = blobCount
        self.blobBytes = blobBytes
        self.logHead = logHead
        self.logBytes = logBytes
        self.diskFreeBytes = diskFreeBytes
        self.diskTotalBytes = diskTotalBytes
        self.diskWarning = diskWarning
        self.lastScrubMs = lastScrubMs
        self.scrubCorruptCount = scrubCorruptCount
        self.quotaBytes = quotaBytes
        self.usedBytes = usedBytes
    }

    public init(_ info: SsyncBindings.ServerInfo) {
        self.init(
            protocolVersion: info.protocol, serverVersion: info.serverVersion,
            vaultInitialized: info.vaultInitialized, blobCount: info.blobCount,
            blobBytes: info.blobBytes, logHead: info.logHead, logBytes: info.logBytes,
            diskFreeBytes: info.diskFreeBytes, diskTotalBytes: info.diskTotalBytes, diskWarning: info.diskWarning,
            lastScrubMs: info.lastScrubMs, scrubCorruptCount: info.scrubCorruptCount,
            quotaBytes: info.quotaBytes, usedBytes: info.usedBytes
        )
    }

    /// What Settings shows for the quota; nil hides it. `fraction` stays in 0...1 even over quota.
    public var quota: (used: UInt64, limit: UInt64, fraction: Double)? {
        guard let limit = quotaBytes else { return nil }
        let used = usedBytes ?? blobBytes
        return (used, limit, used >= limit ? 1 : Double(used) / Double(limit))
    }
}

/// One device registered on the server vault.
public struct VaultDevice: Identifiable, Sendable, Hashable {
    public var id: String
    public var name: String
    public var role: String
    public var createdAtMs: Int64?
    public var lastSyncAtMs: Int64?
    public var isCurrent: Bool
    public var revocable: Bool

    public var isReadOnly: Bool { role == "ro" }
    public var canRevoke: Bool { revocable && !isCurrent }

    public init(id: String, name: String, role: String = "rw", createdAtMs: Int64? = nil,
                lastSyncAtMs: Int64? = nil, isCurrent: Bool = false, revocable: Bool = true) {
        self.id = id; self.name = name; self.role = role; self.createdAtMs = createdAtMs
        self.lastSyncAtMs = lastSyncAtMs; self.isCurrent = isCurrent; self.revocable = revocable
    }

    public init(_ d: SsyncBindings.RegisteredDevice) {
        self.init(id: d.deviceId, name: d.name, role: d.role, createdAtMs: d.createdAtMs.map(Int64.init(clamping:)),
                  lastSyncAtMs: d.lastSyncAtMs.map(Int64.init(clamping:)), isCurrent: d.isCurrent, revocable: d.revocable)
    }
}

/// A short-lived pairing link plus its QR modules (row-major, `width * width`). `uri` is a secret.
public struct VaultPairingCode: Sendable, Hashable {
    public var uri: String
    public var role: String
    public var expiresAtMs: Int64
    public var width: Int
    public var modules: [Bool]

    public init(uri: String, role: String, expiresAtMs: Int64, width: Int, modules: [Bool]) {
        self.uri = uri; self.role = role; self.expiresAtMs = expiresAtMs; self.width = width; self.modules = modules
    }

    public init(_ qr: SsyncBindings.QrCodeData) {
        self.init(uri: qr.uri, role: qr.role, expiresAtMs: qr.expiresAtMs, width: Int(qr.width), modules: qr.modules)
    }
}

/// The per-device credential returned by a claimed pairing code. Held in memory only.
public struct VaultPairedConnection: Sendable, Hashable {
    public var serverURL: String
    public var deviceName: String
    public var role: String
    public var token: String

    public init(serverURL: String, deviceName: String, role: String, token: String) {
        self.serverURL = serverURL; self.deviceName = deviceName; self.role = role; self.token = token
    }

    public init(_ c: SsyncBindings.ClaimedDeviceCredentials) {
        self.init(serverURL: c.serverUrl, deviceName: c.deviceName, role: c.role, token: c.token)
    }
}

public enum PairingLink {
    /// Server address of a well-formed `ssync://pair?u=...&c=...` link; nil for anything else.
    public static func serverURL(_ link: String) -> String? {
        let link = link.trimmingCharacters(in: .whitespacesAndNewlines)
        guard link.hasPrefix("ssync://pair?"), let items = URLComponents(string: link)?.queryItems, items.count == 2,
              let server = items.first(where: { $0.name == "u" })?.value,
              let code = items.first(where: { $0.name == "c" })?.value, !code.isEmpty,
              (try? ServerAddress.normalize(server)) != nil else { return nil }
        return server
    }
}

/// Outcome of `syncNow`.
public struct SyncResult: Sendable, Hashable {
    public var headSeq: UInt64
    public var appliedRecords: UInt64
    public var rejectedRecords: UInt64
    public var changed: Bool

    public init(headSeq: UInt64, appliedRecords: UInt64, rejectedRecords: UInt64, changed: Bool) {
        self.headSeq = headSeq
        self.appliedRecords = appliedRecords
        self.rejectedRecords = rejectedRecords
        self.changed = changed
    }

    public init(_ result: SsyncBindings.SyncResult) {
        self.init(
            headSeq: result.headSeq, appliedRecords: result.appliedRecords,
            rejectedRecords: result.rejectedRecords, changed: result.changed
        )
    }
}

/// Aggregate counts for one folder subtree.
public struct FolderStats: Sendable, Hashable {
    public var fileCount: UInt64
    public var dirCount: UInt64
    public var totalBytes: UInt64
    public var localBytes: UInt64

    public init(fileCount: UInt64 = 0, dirCount: UInt64 = 0, totalBytes: UInt64 = 0, localBytes: UInt64 = 0) {
        self.fileCount = fileCount
        self.dirCount = dirCount
        self.totalBytes = totalBytes
        self.localBytes = localBytes
    }

    public init(_ stats: SsyncBindings.FolderStats) {
        self.init(
            fileCount: stats.fileCount, dirCount: stats.dirCount,
            totalBytes: stats.totalBytes, localBytes: stats.localBytes
        )
    }
}

/// One pinned subtree in the Offline Pins list.
public struct PinInfo: Sendable, Hashable, Identifiable {
    public var node: VaultNode
    public var fileCount: UInt64
    public var totalBytes: UInt64
    public var localFileCount: UInt64
    public var localBytes: UInt64

    public var id: String { node.id }

    public init(node: VaultNode, fileCount: UInt64 = 0, totalBytes: UInt64 = 0, localFileCount: UInt64 = 0, localBytes: UInt64 = 0) {
        self.node = node
        self.fileCount = fileCount
        self.totalBytes = totalBytes
        self.localFileCount = localFileCount
        self.localBytes = localBytes
    }

    public init(_ pin: SsyncBindings.PinInfo) {
        self.init(
            node: VaultNode(pin.node), fileCount: pin.fileCount, totalBytes: pin.totalBytes,
            localFileCount: pin.localFileCount, localBytes: pin.localBytes
        )
    }
}

/// Progress of one `pinDownloadStep` call.
public struct PinProgress: Sendable, Hashable {
    public var downloadedBytes: UInt64
    public var storedBytes: UInt64
    public var remainingBytes: UInt64
    public var remainingFiles: UInt64
    public var failedFiles: UInt64
    public var done: Bool

    public init(
        downloadedBytes: UInt64 = 0, storedBytes: UInt64 = 0, remainingBytes: UInt64 = 0,
        remainingFiles: UInt64 = 0, failedFiles: UInt64 = 0, done: Bool = false
    ) {
        self.downloadedBytes = downloadedBytes
        self.storedBytes = storedBytes
        self.remainingBytes = remainingBytes
        self.remainingFiles = remainingFiles
        self.failedFiles = failedFiles
        self.done = done
    }

    public init(_ progress: SsyncBindings.PinProgress) {
        self.init(
            downloadedBytes: progress.downloadedBytes, storedBytes: progress.storedBytes, remainingBytes: progress.remainingBytes,
            remainingFiles: progress.remainingFiles, failedFiles: progress.failedFiles, done: progress.done
        )
    }
}

/// Local storage breakdown.
public struct StorageStats: Sendable, Hashable {
    public var pinnedBytes: UInt64
    public var cacheBytes: UInt64
    public var thumbBytes: UInt64
    public var indexBytes: UInt64

    public init(pinnedBytes: UInt64 = 0, cacheBytes: UInt64 = 0, thumbBytes: UInt64 = 0, indexBytes: UInt64 = 0) {
        self.pinnedBytes = pinnedBytes
        self.cacheBytes = cacheBytes
        self.thumbBytes = thumbBytes
        self.indexBytes = indexBytes
    }

    public init(_ stats: SsyncBindings.StorageStats) {
        self.init(
            pinnedBytes: stats.pinnedBytes, cacheBytes: stats.cacheBytes,
            thumbBytes: stats.thumbBytes, indexBytes: stats.indexBytes
        )
    }

    public var totalBytes: UInt64 { pinnedBytes + cacheBytes + thumbBytes + indexBytes }
}

// MARK: - Errors

/// All errors surfaced by the core library.
///
/// `CaseIterable` is written by hand because rate deferrals carry the server's retry hint;
/// `allCases` lists their nil-hint spelling and stable localization key.
public enum SsyncClientError: Error, Sendable, Hashable, CaseIterable {
    // Mirror of the Rust `SsyncError`.
    case notConfigured
    case locked
    case wrongPassword
    case network
    case unauthorized
    case protocolError
    case notFound
    case invalidArgument
    case corrupt
    case noSpace
    case io
    case cancelled
    case alreadyInitialized
    case conflict
    /// `403 forbidden`: the bearer's role does not permit writes.
    case readOnly
    /// Core's transfer policy (pause / network class / UTC schedule) refused admission.
    /// Distinct from cancellation and from file failure: queued work is intact and resumes
    /// when admission changes (`transfer_policy_block` reports the reason).
    case policyBlocked
    /// Core's typed deferral for a server `429 upload_busy`: every upload slot was taken, so
    /// Core committed nothing and left the durable row queued. Neither a network failure nor
    /// an unknown outcome; the owner suspends the upload until explicit resume.
    case uploadBusy(retryAfter: TimeInterval?)
    /// Request-rate admission refusal, not upload-slot saturation or a protocol failure.
    /// Preserve the optional server hint; callers must not retry inline or infer that a
    /// multi-request operation committed nothing. Authentication remains closed on refusal.
    case rateLimited(retryAfter: TimeInterval?)
    // Client-side errors.
    case invalidName
    case nameExists
    case invalidServer
    case plainHTTP
    case unsupportedMedia
    case budgetExceeded
    case contentHashMismatch
    case destinationInsideVault
    case exportDestinationChanged, crossVolumeExportUnsupported, ambiguousExportPublication, exportFolderOnly
    case cycleDetected
    case missingFile
    case hashUnavailable
    case internalError

    public static var allCases: [SsyncClientError] {
        [.notConfigured, .locked, .wrongPassword, .network, .unauthorized, .protocolError, .notFound, .invalidArgument,
         .corrupt, .noSpace, .io, .cancelled, .alreadyInitialized, .conflict, .readOnly, .policyBlocked,
         .uploadBusy(retryAfter: nil), .rateLimited(retryAfter: nil), .invalidName, .nameExists, .invalidServer, .plainHTTP, .unsupportedMedia,
         .budgetExceeded, .contentHashMismatch, .destinationInsideVault, .exportDestinationChanged,
         .crossVolumeExportUnsupported, .ambiguousExportPublication, .exportFolderOnly, .cycleDetected, .missingFile,
         .hashUnavailable, .internalError]
    }

    public var localizationKey: String {
        switch self {
        case .notConfigured: "error.notConfigured"
        case .locked: "error.locked"
        case .wrongPassword: "error.wrongPassword"
        case .network: "error.network"
        case .unauthorized: "error.unauthorized"
        case .protocolError: "error.protocol"
        case .notFound: "error.notFound"
        case .invalidArgument: "error.invalidInput"
        case .corrupt: "error.corrupt"
        case .noSpace: "error.noSpace"
        case .io: "error.io"
        case .cancelled: "error.cancelled"
        case .alreadyInitialized: "error.alreadyInitialized"
        case .conflict: "error.conflict"
        case .readOnly: "error.readOnly"
        case .policyBlocked: "error.policyBlocked"
        case .uploadBusy: "error.uploadBusy"
        case .rateLimited: "error.rateLimited"
        case .invalidName: "error.invalidName"
        case .nameExists: "error.nameExists"
        case .invalidServer: "error.invalidServer"
        case .plainHTTP: "error.plainHTTP"
        case .unsupportedMedia: "error.unsupported"
        case .budgetExceeded: "error.budgetExceeded"
        case .contentHashMismatch: "error.contentHashMismatch"
        case .destinationInsideVault: "error.destinationInsideVault"
        case .exportDestinationChanged: "error.exportDestinationChanged"
        case .crossVolumeExportUnsupported: "error.crossVolumeExportUnsupported"
        case .ambiguousExportPublication: "error.ambiguousExportPublication"
        case .exportFolderOnly: "error.exportFolderOnly"
        case .cycleDetected: "error.cycleDetected"
        case .missingFile: "error.missingFile"
        case .hashUnavailable: "error.hashUnavailable"
        case .internalError: "error.internal"
        }
    }

    public init(_ error: SsyncBindings.SsyncError) {
        switch error {
        case .NotConfigured: self = .notConfigured
        case .Locked: self = .locked
        case .WrongPassword: self = .wrongPassword
        case .Network: self = .network
        case .Unauthorized: self = .unauthorized
        case .Protocol(let detail):
            // The core maps a typed 403 to this fixed text; never surface any other detail.
            let code = detail.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            self = (code == "forbidden" || code == "403 forbidden") ? .readOnly : .protocolError
        case .NotFound: self = .notFound
        case .InvalidArgument: self = .invalidArgument
        case .Corrupt: self = .corrupt
        case .NoSpace: self = .noSpace
        case .Io: self = .io
        case .Cancelled: self = .cancelled
        case .AlreadyInitialized: self = .alreadyInitialized
        case .Conflict: self = .conflict
        case .PolicyBlocked: self = .policyBlocked
        case .UploadBusy(let retryAfter): self = .uploadBusy(retryAfter: retryAfter)
        case .RateLimited(let retryAfter): self = .rateLimited(retryAfter: retryAfter)
        }
    }

    /// Human-readable message. Never contains secrets.
    public var message: String {
        switch self {
        case .notConfigured: return "The vault is not set up yet."
        case .locked: return "The vault is locked."
        case .wrongPassword: return "The password or recovery key is incorrect."
        case .network: return "The server could not be reached."
        case .unauthorized: return "The server rejected the credentials."
        case .protocolError: return "Server protocol error."
        case .notFound: return "The item was not found."
        case .invalidArgument: return "Invalid input."
        case .corrupt: return "Vault data failed integrity checks."
        case .noSpace: return "Not enough local storage."
        case .io: return "Local storage I/O failed."
        case .cancelled: return "The operation was cancelled."
        case .alreadyInitialized: return "A vault already exists on this server or device."
        case .conflict: return "The operation conflicts with an existing item."
        case .readOnly: return "This token is read-only. Write operations are disabled."
        case .policyBlocked: return "Paused by the transfer policy. Queued transfers resume when it allows them."
        case .uploadBusy: return "The server is busy with other uploads. This upload is kept; resume to try again."
        case .rateLimited(let retryAfter):
            if let seconds = retryAfter, seconds.isFinite, seconds >= 0 {
                return "The server is limiting requests. Wait at least \(seconds) seconds before trying again."
            }
            return "The server is limiting requests. Wait before trying again."
        case .invalidName: return "Invalid vault name."
        case .nameExists: return "An item with that name already exists."
        case .invalidServer: return "Invalid server address."
        case .plainHTTP: return "This server address uses plain HTTP."
        case .unsupportedMedia: return "Unsupported media."
        case .budgetExceeded: return "Too large to preview."
        case .contentHashMismatch: return "The exported file failed verification."
        case .exportFolderOnly: return "Export did not finish. A newly created folder may remain in Files."
        case .exportDestinationChanged: return "Selected export folder changed. Choose the folder again."
        case .crossVolumeExportUnsupported: return "Cannot export safely to a different volume. Choose a local Files folder or use Share."
        case .ambiguousExportPublication: return "Export may have completed. Check Files and acknowledge the uncertain publication before retrying cleanup."
        case .destinationInsideVault: return "Cannot export into the vault’s own storage."
        case .cycleDetected: return "Cannot move a folder into itself."
        case .missingFile: return "The file content is missing."
        case .hashUnavailable: return "Hash verification is unavailable."
        case .internalError: return "The operation failed."
        }
    }
}

extension SsyncClientError: LocalizedError {
    public var errorDescription: String? { message }

    public static func safeMessage(_ error: Error) -> String {
        if let typed = error as? Self { return typed.message }
        if error is CancellationError { return Self.cancelled.message }
        if error is SessionKeyStoreError { return "Secure session storage is unavailable." }
        return Self.io.message
    }
}

// MARK: - Phase 2 storage maintenance (PROTOCOL §10/§11)

public enum VaultGcMode: String, Sendable, Hashable, CaseIterable {
    case plan, sweep
    public init(_ mode: SsyncBindings.GcMode) {
        switch mode { case .plan: self = .plan; case .sweep: self = .sweep }
    }
}

/// `GET /v1/storage/features`; `nil` from the client means a plain v1 server.
public struct VaultStorageFeatures: Sendable, Hashable {
    public var checkpoint: Bool
    public var maxCheckpointBytes: UInt64?
    public var gc: VaultGcMode?
    public init(checkpoint: Bool, maxCheckpointBytes: UInt64? = nil, gc: VaultGcMode? = nil) {
        self.checkpoint = checkpoint; self.maxCheckpointBytes = maxCheckpointBytes; self.gc = gc
    }
    public init(_ f: SsyncBindings.StorageFeatures) {
        self.init(checkpoint: f.checkpoint, maxCheckpointBytes: f.maxCheckpointBytes, gc: f.gc.map(VaultGcMode.init))
    }
}

public enum VaultPublishOutcome: Sendable, Hashable {
    case unsupported, empty, notCurrent, unverified, diverged, tooLarge
    case published(seq: UInt64, etag: String)
    case superseded(seq: UInt64)
    case unresolved
    public init(_ o: SsyncBindings.PublishOutcome) {
        switch o {
        case .unsupported: self = .unsupported
        case .empty: self = .empty
        case .notCurrent: self = .notCurrent
        case .unverified: self = .unverified
        case .diverged: self = .diverged
        case .tooLarge: self = .tooLarge
        case let .published(seq, etag): self = .published(seq: seq, etag: etag)
        case let .superseded(seq): self = .superseded(seq: seq)
        case .unresolved: self = .unresolved
        }
    }
}

public struct VaultGcLivePreview: Sendable, Hashable {
    public var liveIds: UInt64
    public var cursor: UInt64
    public init(liveIds: UInt64, cursor: UInt64) { self.liveIds = liveIds; self.cursor = cursor }
    public init(_ p: SsyncBindings.GcLivePreview) { self.init(liveIds: p.liveIds, cursor: p.cursor) }
}

public struct VaultGcCandidate: Sendable, Hashable {
    public var id: String
    public var bytes: UInt64
    public init(id: String, bytes: UInt64) { self.id = id; self.bytes = bytes }
    public init(_ c: SsyncBindings.GcCandidate) { self.init(id: c.id, bytes: c.bytes) }
}

public struct VaultGcStatus: Sendable, Hashable {
    public var plan: String
    public var state: String
    public var head: UInt64
    public var epoch: UInt64
    public var markedIds: UInt64
    public var candidateIds: UInt64?
    public var candidateBytes: UInt64?
    public var sweepable: Bool
    public var reason: String?
    public var notBefore: UInt64?
    public var expiresAt: UInt64?
    public var manifestDigest: String?
    public init(plan: String, state: String, head: UInt64, epoch: UInt64, markedIds: UInt64, candidateIds: UInt64? = nil,
                candidateBytes: UInt64? = nil, sweepable: Bool = false, reason: String? = nil, notBefore: UInt64? = nil,
                expiresAt: UInt64? = nil, manifestDigest: String? = nil) {
        self.plan = plan; self.state = state; self.head = head; self.epoch = epoch; self.markedIds = markedIds
        self.candidateIds = candidateIds; self.candidateBytes = candidateBytes; self.sweepable = sweepable
        self.reason = reason; self.notBefore = notBefore; self.expiresAt = expiresAt; self.manifestDigest = manifestDigest
    }
    public init(_ s: SsyncBindings.GcStatus) {
        self.init(plan: s.plan, state: s.state, head: s.head, epoch: s.epoch, markedIds: s.markedIds, candidateIds: s.candidateIds,
                  candidateBytes: s.candidateBytes, sweepable: s.sweepable, reason: s.reason, notBefore: s.notBefore,
                  expiresAt: s.expiresAt, manifestDigest: s.manifestDigest)
    }
}

public struct VaultGcReport: Sendable, Hashable {
    public var plan: String
    public var state: String
    public var head: UInt64
    public var declaredIds: UInt64
    public var pages: UInt64
    public var digest: String
    public var status: VaultGcStatus
    public var candidates: [VaultGcCandidate]
    public var candidateCount: UInt64
    public var candidateBytes: UInt64
    public var candidatesTruncated: Bool
    public init(plan: String, state: String, head: UInt64, declaredIds: UInt64, pages: UInt64, digest: String, status: VaultGcStatus,
                candidates: [VaultGcCandidate] = [], candidateCount: UInt64 = 0, candidateBytes: UInt64 = 0, candidatesTruncated: Bool = false) {
        self.plan = plan; self.state = state; self.head = head; self.declaredIds = declaredIds; self.pages = pages
        self.digest = digest; self.status = status; self.candidates = candidates; self.candidateCount = candidateCount
        self.candidateBytes = candidateBytes; self.candidatesTruncated = candidatesTruncated
    }
    public init(_ r: SsyncBindings.GcReport) {
        self.init(plan: r.plan, state: r.state, head: r.head, declaredIds: r.declaredIds, pages: r.pages, digest: r.digest,
                  status: VaultGcStatus(r.status), candidates: r.candidates.map(VaultGcCandidate.init),
                  candidateCount: r.candidateCount, candidateBytes: r.candidateBytes, candidatesTruncated: r.candidatesTruncated)
    }
}

public enum VaultGcInspection: Sendable, Hashable {
    case unsupported, notCurrent
    case done(VaultGcReport)
    public init(_ i: SsyncBindings.GcInspection) {
        switch i {
        case .unsupported: self = .unsupported
        case .notCurrent: self = .notCurrent
        case .done(let r): self = .done(VaultGcReport(r))
        }
    }
}

public struct VaultManagedSweepEntry: Sendable, Hashable {
    public var id: String
    public var generation: UInt64
    public var state: String
    public var length: UInt64
    public init(id: String, generation: UInt64, state: String, length: UInt64) {
        self.id = id; self.generation = generation; self.state = state; self.length = length
    }
    public init(_ e: SsyncBindings.ManagedSweepEntry) { self.init(id: e.id, generation: e.generation, state: e.state, length: e.length) }
}

/// Saturating sum: a hostile declared length can never trap the UI.
private func saturatingSum<S: Sequence>(_ values: S) -> UInt64 where S.Element == UInt64 {
    values.reduce(0) { total, next in
        let (sum, overflow) = total.addingReportingOverflow(next); return overflow ? .max : sum
    }
}

public struct VaultManagedSweepManifest: Sendable, Hashable {
    public var manifest: String
    public var sealedAt: UInt64
    public var entries: [VaultManagedSweepEntry]
    public init(manifest: String, sealedAt: UInt64, entries: [VaultManagedSweepEntry] = []) {
        self.manifest = manifest; self.sealedAt = sealedAt; self.entries = entries
    }
    public init(_ m: SsyncBindings.ManagedSweepManifest) {
        self.init(manifest: m.manifest, sealedAt: m.sealedAt, entries: m.entries.map(VaultManagedSweepEntry.init))
    }
    public var totalDeclaredBytes: UInt64 { saturatingSum(entries.lazy.map(\.length)) }
}

public struct VaultManagedReceiptEntry: Sendable, Hashable {
    public var id: String
    public var target: String
    public var length: UInt64
    public var generation: UInt64
    public init(id: String, target: String, length: UInt64, generation: UInt64) {
        self.id = id; self.target = target; self.length = length; self.generation = generation
    }
    public init(_ e: SsyncBindings.ManagedReceiptEntry) { self.init(id: e.id, target: e.target, length: e.length, generation: e.generation) }
}

public struct VaultManagedSweepReceipt: Sendable, Hashable {
    public var manifest: String
    public var request: String
    public var reclaimedAt: UInt64
    public var entries: [VaultManagedReceiptEntry]
    public init(manifest: String, request: String, reclaimedAt: UInt64, entries: [VaultManagedReceiptEntry] = []) {
        self.manifest = manifest; self.request = request; self.reclaimedAt = reclaimedAt; self.entries = entries
    }
    public init(_ r: SsyncBindings.ManagedSweepReceipt) {
        self.init(manifest: r.manifest, request: r.request, reclaimedAt: r.reclaimedAt, entries: r.entries.map(VaultManagedReceiptEntry.init))
    }
    public var reclaimedDeclaredBytes: UInt64 { saturatingSum(entries.lazy.map(\.length)) }
}

public struct VaultManagedSweepPending: Sendable, Hashable, Identifiable {
    public var manifest: String
    public var requestId: String
    public var createdS: Int64
    public var id: String { manifest }
    public init(manifest: String, requestId: String, createdS: Int64) {
        self.manifest = manifest; self.requestId = requestId; self.createdS = createdS
    }
    public init(_ p: SsyncBindings.ManagedSweepPending) { self.init(manifest: p.manifest, requestId: p.requestId, createdS: p.createdS) }
}

public enum VaultManagedPreview: Sendable, Hashable {
    case unsupported
    case done(VaultManagedSweepManifest)
    public init(_ p: SsyncBindings.ManagedPreview) {
        switch p {
        case .unsupported: self = .unsupported
        case .done(let m): self = .done(VaultManagedSweepManifest(m))
        }
    }
}

public enum VaultManagedSweepOutcome: Sendable, Hashable {
    case unsupported, absent, retired, gracePending, executed
    case done(VaultManagedSweepReceipt)
    public init(_ o: SsyncBindings.ManagedSweepOutcome) {
        switch o {
        case .unsupported: self = .unsupported
        case .absent: self = .absent
        case .retired: self = .retired
        case .gracePending: self = .gracePending
        case .executed: self = .executed
        case .done(let r): self = .done(VaultManagedSweepReceipt(r))
        }
    }
}

// MARK: - Password change

/// Authentication material for `changePassword`.
///
/// `description` and `debugDescription` are redacted so the secrets can never leak into logs,
/// crash reports or SwiftUI debug output.
public enum PasswordChangeAuth: Sendable, Hashable {
    case currentPassword(String)
    case recoveryKey(String)
}

extension PasswordChangeAuth: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { "PasswordChangeAuth([REDACTED])" }
    public var debugDescription: String { "PasswordChangeAuth([REDACTED])" }
}

// MARK: - Uploads

public enum ConflictKind: String, Sendable, Hashable {
    case sameName
    case kindMismatch
}

/// Policy for resolving an upload conflict. `cancelAll` aborts the whole batch client-side.
public enum ConflictPolicy: String, Sendable, Hashable, CaseIterable {
    case skip
    case overwrite
    case keepBoth
    case cancelAll

    /// Policies that may be applied to `kindMismatch` conflicts.
    public static let kindMismatchAllowed: Set<ConflictPolicy> = [.skip, .cancelAll]
}

/// One local file proposed for upload (preflight input).
public struct UploadCandidate: Sendable, Hashable {
    public var relativePath: String
    public var kind: NodeKind
    public var size: UInt64
    public var mtimeMs: Int64
    public var contentHash: Data?

    public init(relativePath: String, kind: NodeKind, size: UInt64, mtimeMs: Int64, contentHash: Data? = nil) {
        self.relativePath = relativePath
        self.kind = kind
        self.size = size
        self.mtimeMs = mtimeMs
        self.contentHash = contentHash
    }

    public init(_ candidate: SsyncBindings.UploadCandidate) {
        self.init(
            relativePath: candidate.relativePath,
            kind: NodeKind(candidate.kind),
            size: candidate.size,
            mtimeMs: candidate.mtimeMs,
            contentHash: candidate.contentHash
        )
    }
}

/// A preflight conflict between a local candidate and an existing vault node.
public struct UploadConflict: Sendable, Hashable, Identifiable {
    public var index: UInt64
    public var relativePath: String
    public var conflictKind: ConflictKind
    public var existingNode: VaultNode
    public var likelyIdentical: Bool

    public var id: UInt64 { index }

    public init(index: UInt64, relativePath: String, conflictKind: ConflictKind, existingNode: VaultNode, likelyIdentical: Bool) {
        self.index = index
        self.relativePath = relativePath
        self.conflictKind = conflictKind
        self.existingNode = existingNode
        self.likelyIdentical = likelyIdentical
    }

    public init(_ conflict: SsyncBindings.UploadConflict) {
        self.init(
            index: conflict.index,
            relativePath: conflict.relativePath,
            conflictKind: ConflictKind(conflict.conflictKind),
            existingNode: VaultNode(conflict.existingNode),
            likelyIdentical: conflict.likelyIdentical
        )
    }
}

public enum UploadStatus: String, Sendable, Hashable {
    case uploaded
    case skipped
    case overwritten
    case keptBoth

    public init(_ status: SsyncBindings.UploadStatus) {
        switch status {
        case .uploaded: self = .uploaded
        case .skipped: self = .skipped
        case .overwritten: self = .overwritten
        case .keptBoth: self = .keptBoth
        }
    }
}

public struct VerifiedOverwriteTarget: Sendable, Hashable {
    public let nodeID: String
    public let sequence: UInt64
    public init(nodeID: String, sequence: UInt64) { self.nodeID = nodeID; self.sequence = sequence }
}

public enum UploadThumbnailPolicy: Sendable, Hashable {
    case none, auto, provided(Data)
}

/// One file's upload description.
public struct UploadRequest: Sendable, Hashable {
    public var parentID: String
    public var name: String
    public var mime: String
    public var size: UInt64
    public var mtimeMs: Int64
    public var takenAtMs: Int64
    public var width: UInt32
    public var height: UInt32
    public var durationMs: UInt64
    public var thumbnailPolicy: UploadThumbnailPolicy
    // Bridge spelling: nil asks core to auto-detect, empty bytes suppress decoding.
    public var thumb: Data? {
        switch thumbnailPolicy { case .none: Data(); case .auto: nil; case .provided(let bytes): bytes }
    }
    public var conflictPolicy: ConflictPolicy
    public var expectedOverwriteTarget: VerifiedOverwriteTarget?

    public init(
        parentID: String, name: String, mime: String = "", size: UInt64, mtimeMs: Int64 = 0,
        takenAtMs: Int64 = 0, width: UInt32 = 0, height: UInt32 = 0, durationMs: UInt64 = 0,
        thumb: Data? = nil, thumbnailPolicy: UploadThumbnailPolicy = .auto, conflictPolicy: ConflictPolicy = .skip, expectedOverwriteTarget: VerifiedOverwriteTarget? = nil
    ) {
        self.parentID = parentID
        self.name = name
        self.mime = mime
        self.size = size
        self.mtimeMs = mtimeMs
        self.takenAtMs = takenAtMs
        self.width = width
        self.height = height
        self.durationMs = durationMs
        self.thumbnailPolicy = thumb.map(UploadThumbnailPolicy.provided) ?? thumbnailPolicy
        self.expectedOverwriteTarget = expectedOverwriteTarget
        self.conflictPolicy = conflictPolicy
    }
}

/// Final outcome of one upload.
public struct UploadOutcome: Sendable, Hashable {
    public var status: UploadStatus
    public var node: VaultNode

    public init(status: UploadStatus, node: VaultNode) {
        self.status = status
        self.node = node
    }

    public init(_ result: SsyncBindings.UploadResult) {
        self.init(status: UploadStatus(result.status), node: VaultNode(result.node))
    }
}

// MARK: - Transfers

public enum TransferDirection: String, Sendable, Hashable, CaseIterable {
    case upload
    case download
}

public enum TransferStatus: String, Sendable, Hashable, CaseIterable {
    case queued
    case active
    case pausing
    case cancelling
    case unconfirmed
    case paused
    case finished
    case failed
    case cancelled
    case skipped

    public var isTerminal: Bool {
        switch self {
        case .finished, .failed, .cancelled, .skipped, .unconfirmed: return true
        case .queued, .active, .paused, .pausing, .cancelling: return false
        }
    }
}

/// One row in the unified Transfers screen (RAM-only).
public struct TransferItem: Identifiable, Sendable, Hashable {
    public let id: UUID
    public var name: String
    public var direction: TransferDirection
    public var status: TransferStatus
    public var bytesDone: UInt64
    public var bytesTotal: UInt64
    public var speedBps: Double
    public var errorMessage: String?
    public var nodeID: String?

    public init(
        id: UUID = UUID(), name: String, direction: TransferDirection, status: TransferStatus = .queued,
        bytesDone: UInt64 = 0, bytesTotal: UInt64 = 0, speedBps: Double = 0,
        errorMessage: String? = nil, nodeID: String? = nil
    ) {
        self.id = id
        self.name = name
        self.direction = direction
        self.status = status
        self.bytesDone = bytesDone
        self.bytesTotal = bytesTotal
        self.speedBps = speedBps
        self.errorMessage = errorMessage
        self.nodeID = nodeID
    }

    /// Fraction complete in `0...1`.
    public var fraction: Double {
        guard bytesTotal > 0 else { return 0 }
        return min(1, Double(bytesDone) / Double(bytesTotal))
    }

    /// Estimated seconds remaining at the current speed; nil when unknown.
    public var etaSeconds: Double? {
        guard speedBps > 0, bytesTotal > bytesDone else { return nil }
        return Double(bytesTotal - bytesDone) / speedBps
    }
}

/// Filters for the Transfers screen.
public enum TransferFilter: String, Sendable, Hashable, CaseIterable {
    case all
    case active
    case uploads
    case downloads
    case issues

    public func matches(_ item: TransferItem) -> Bool {
        switch self {
        case .all: return true
        case .active: return !item.status.isTerminal
        case .uploads: return item.direction == .upload
        case .downloads: return item.direction == .download
        case .issues: return [.failed, .cancelled, .unconfirmed].contains(item.status)
        }
    }
}

// MARK: - FFI enum mappings

extension NodeKind {
    public init(_ kind: SsyncBindings.NodeKind) {
        switch kind {
        case .dir: self = .dir
        case .file: self = .file
        }
    }

    public var ffi: SsyncBindings.NodeKind {
        switch self {
        case .dir: return .dir
        case .file: return .file
        }
    }
}

extension SortKey {
    public init(_ key: SsyncBindings.SortKey) {
        switch key {
        case .name: self = .name
        case .mtime: self = .mtime
        case .size: self = .size
        case .takenAt: self = .takenAt
        }
    }

    public var ffi: SsyncBindings.SortKey {
        switch self {
        case .name: return .name
        case .mtime: return .mtime
        case .size: return .size
        case .takenAt: return .takenAt
        }
    }
}

extension PinState {
    public init(_ state: SsyncBindings.PinState) {
        switch state {
        case .none: self = .none
        case .pinned: self = .pinned
        case .inherited: self = .inherited
        }
    }
}

extension LocalState {
    public init(_ state: SsyncBindings.LocalState) {
        switch state {
        case .none: self = .none
        case .partial: self = .partial
        case .full: self = .full
        }
    }
}

extension VaultState {
    public init(_ state: SsyncBindings.VaultState) {
        switch state {
        case .notConfigured: self = .notConfigured
        case .locked: self = .locked
        case .unlocked: self = .unlocked
        }
    }
}

extension ConflictKind {
    public init(_ kind: SsyncBindings.ConflictKind) {
        switch kind {
        case .sameName: self = .sameName
        case .kindMismatch: self = .kindMismatch
        }
    }
}

extension ConflictPolicy {
    func uploadPolicy() throws -> SsyncBindings.ConflictPolicy {
        switch self {
        case .cancelAll: throw SsyncClientError.cancelled
        case .skip: return .skip
        case .overwrite: return .overwrite
        case .keepBoth: return .keepBoth
        }
    }
}

// MARK: - Trash & Version History

public enum VersionHistoryLimits {
    public static let defaultMaxVersions: UInt32 = 5
    public static let minVersions: UInt32 = 1
    public static let maxVersions: UInt32 = 50
}

public enum VaultNodeLifecycle: String, Sendable, Hashable, CaseIterable {
    case live
    case trashed
    case purged

    public init(_ lifecycle: SsyncBindings.NodeLifecycle) {
        switch lifecycle {
        case .live: self = .live
        case .trashed: self = .trashed
        case .purged: self = .purged
        }
    }
}

/// One top-level item currently in Trash. Held in memory only.
public struct VaultTrashItem: Identifiable, Sendable, Hashable {
    public var node: VaultNode
    public var originalParentID: String
    public var originalParentPath: String
    public var trashedSeq: UInt64
    public var trashedAtMs: Int64

    public var id: String { node.id }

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

    public init(_ item: SsyncBindings.TrashItem) {
        self.init(
            node: VaultNode(item.node),
            originalParentID: item.originalParentId,
            originalParentPath: item.originalParentPath,
            trashedSeq: item.trashedSeq,
            trashedAtMs: item.trashedAtMs
        )
    }
}

/// One historical revision of a live, trashed, or permanently deleted node. Held in memory only.
public struct VaultNodeVersion: Identifiable, Sendable, Hashable {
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

    public var id: String { "\(nodeID)#\(versionSeq)" }
    public var isDirectory: Bool { kind == .dir }
    public var shortHash: String {
        contentHashHex.count >= 12 ? String(contentHashHex.prefix(12)) : contentHashHex
    }
    public var fileExtension: String {
        kind == .file ? (name as NSString).pathExtension.lowercased() : ""
    }
    public var isTextPreviewable: Bool {
        kind == .file && ["txt", "md", "markdown", "json", "csv", "log", "swift", "rs", "kt", "java", "py", "sh", "xml",
            "yaml", "yml", "toml", "ini", "html", "css", "js", "ts", "c", "h", "cpp", "hpp", "sql"].contains(fileExtension)
    }
    public var isImagePreviewable: Bool {
        kind == .file && ["jpg", "jpeg", "png", "gif", "webp", "bmp", "tiff", "tif", "heic", "heif", "avif", "dng", "ico"].contains(fileExtension)
    }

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

    public init(_ v: SsyncBindings.NodeVersion) {
        self.init(
            nodeID: v.nodeId,
            versionSeq: v.versionSeq,
            sourceSeq: v.sourceSeq,
            sourceOp: v.sourceOp,
            name: v.name,
            parentID: v.parentId,
            parentPath: v.parentPath,
            kind: NodeKind(v.kind),
            size: v.size,
            mtimeMs: v.mtimeMs,
            createdAtMs: v.createdAtMs,
            deviceName: v.deviceName,
            contentHashHex: v.contentHashHex,
            hasThumb: v.hasThumb,
            isCurrentHead: v.isCurrentHead,
            lifecycle: VaultNodeLifecycle(v.lifecycle)
        )
    }
}

/// A node removed via Empty Trash or permanent deletion (`removed = 1`) whose versions can still be restored.
public struct VaultDeletedNode: Identifiable, Sendable, Hashable {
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

    public var isDirectory: Bool { kind == .dir }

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

    public init(_ d: SsyncBindings.DeletedNode) {
        self.init(
            id: d.id,
            name: d.name,
            kind: NodeKind(d.kind),
            size: d.size,
            mtimeMs: d.mtimeMs,
            deletedSeq: d.deletedSeq,
            deletedAtMs: d.deletedAtMs,
            deviceName: d.deviceName,
            originalParentID: d.originalParentId,
            originalParentPath: d.originalParentPath,
            versionCount: d.versionCount
        )
    }
}

/// Target presented in the Version History sheet (live, trashed, or emptied/deleted node).
public struct VersionHistorySubject: Identifiable, Sendable, Hashable {
    public var id: String
    public var displayName: String
    public var kind: NodeKind
    public var lifecycle: VaultNodeLifecycle
    public var originPath: String?

    public var isDirectory: Bool { kind == .dir }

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

    public static func trashed(_ item: VaultTrashItem) -> Self {
        Self(
            id: item.node.id, displayName: item.node.displayName, kind: item.node.kind, lifecycle: .trashed,
            originPath: item.originalParentPath)
    }

    public static func purged(_ item: VaultDeletedNode) -> Self {
        Self(
            id: item.id, displayName: item.name, kind: item.kind, lifecycle: .purged,
            originPath: item.originalParentPath)
    }
}
