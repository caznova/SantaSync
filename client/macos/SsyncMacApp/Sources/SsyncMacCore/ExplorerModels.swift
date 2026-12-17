import Foundation

// MARK: - Wire types (File Explorer RPCs)

/// What `upload_file` does when the target folder already holds an item with the same name.
public enum ConflictPolicy: String, Sendable, Codable, Hashable, CaseIterable, Identifiable {
    case skip = "skip"
    case overwrite = "overwrite"
    case keepBoth = "keep_both"

    public var id: String { rawValue }

    public var label: String {
        switch self {
        case .skip: "Skip"
        case .overwrite: "Overwrite"
        case .keepBoth: "Keep Both"
        }
    }
}

/// Why a local item collides with a vault item.
public enum UploadConflictKind: String, Sendable, Codable, Hashable {
    /// Same name and same kind (file vs file).
    case sameName = "same_name"
    /// Same name but one is a folder and the other a file; only Skip is possible.
    case kindMismatch = "kind_mismatch"
}

/// One local file found by `check_upload_conflicts` after expanding folders.
public struct ExpandedUploadItem: Sendable, Codable, Hashable, Identifiable {
    public var localPath: String
    /// Path below the target folder, `/`-separated (e.g. `Trip/IMG_1.jpg`).
    public var relativePath: String
    public var size: UInt64
    public var mtimeMs: Int64
    public var kind: NodeKind

    public init(localPath: String, relativePath: String, size: UInt64, mtimeMs: Int64 = 0, kind: NodeKind = .file) {
        self.localPath = localPath
        self.relativePath = relativePath
        self.size = size
        self.mtimeMs = mtimeMs
        self.kind = kind
    }

    public var id: String { localPath }
    public var fileName: String { (relativePath as NSString).lastPathComponent }

    enum CodingKeys: String, CodingKey {
        case localPath = "local_path"
        case relativePath = "relative_path"
        case size
        case mtimeMs = "mtime_ms"
        case kind
    }
}

/// A local item whose name is already taken in the target folder.
public struct UploadConflictItem: Sendable, Codable, Hashable, Identifiable {
    public var localPath: String
    public var relativePath: String
    public var localSize: UInt64
    public var localMtimeMs: Int64
    public var localKind: NodeKind
    public var conflictKind: UploadConflictKind
    /// Same size and modification time as the vault copy.
    public var likelyIdentical: Bool
    public var existing: VaultNode

    public init(
        localPath: String, relativePath: String, localSize: UInt64, localMtimeMs: Int64 = 0,
        localKind: NodeKind = .file, conflictKind: UploadConflictKind = .sameName, likelyIdentical: Bool = false,
        existing: VaultNode
    ) {
        self.localPath = localPath
        self.relativePath = relativePath
        self.localSize = localSize
        self.localMtimeMs = localMtimeMs
        self.localKind = localKind
        self.conflictKind = conflictKind
        self.likelyIdentical = likelyIdentical
        self.existing = existing
    }

    public var id: String { localPath }
    public var fileName: String { (relativePath as NSString).lastPathComponent }
    public var localModified: Date? {
        localMtimeMs > 0 ? Date(timeIntervalSince1970: Double(localMtimeMs) / 1000) : nil
    }
    /// The policies the user may pick for this conflict.
    public var allowedPolicies: [ConflictPolicy] {
        conflictKind == .kindMismatch ? [.skip] : ConflictPolicy.allCases
    }

    enum CodingKeys: String, CodingKey {
        case localPath = "local_path"
        case relativePath = "relative_path"
        case localSize = "local_size"
        case localMtimeMs = "local_mtime_ms"
        case localKind = "local_kind"
        case conflictKind = "conflict_kind"
        case likelyIdentical = "likely_identical"
        case existing
    }
}

public struct UploadConflictCheckResult: Sendable, Codable, Hashable {
    public var parentID: String?
    public var totalFiles: UInt64
    public var totalBytes: UInt64
    public var items: [ExpandedUploadItem]
    public var conflicts: [UploadConflictItem]

    public init(
        parentID: String?, totalFiles: UInt64, totalBytes: UInt64, items: [ExpandedUploadItem],
        conflicts: [UploadConflictItem]
    ) {
        self.parentID = parentID
        self.totalFiles = totalFiles
        self.totalBytes = totalBytes
        self.items = items
        self.conflicts = conflicts
    }

    enum CodingKeys: String, CodingKey {
        case parentID = "parent_id"
        case totalFiles = "total_files"
        case totalBytes = "total_bytes"
        case items
        case conflicts
    }
}

public struct UploadFileResult: Sendable, Codable, Hashable {
    public enum Status: String, Sendable, Codable, Hashable {
        case uploaded, overwritten, skipped
    }

    public var jobID: String
    public var status: Status
    public var node: VaultNode
    public var headSeq: UInt64

    public init(jobID: String, status: Status, node: VaultNode, headSeq: UInt64) {
        self.jobID = jobID
        self.status = status
        self.node = node
        self.headSeq = headSeq
    }

    enum CodingKeys: String, CodingKey {
        case jobID = "job_id"
        case status
        case node
        case headSeq = "head_seq"
    }
}

public struct CancelUploadResult: Sendable, Codable, Hashable {
    public var cancelled: Bool
    public init(cancelled: Bool) { self.cancelled = cancelled }
}

public struct DeleteNodesResult: Sendable, Codable, Hashable {
    public var deletedCount: UInt64
    public var headSeq: UInt64
    public init(deletedCount: UInt64, headSeq: UInt64) {
        self.deletedCount = deletedCount
        self.headSeq = headSeq
    }
    enum CodingKeys: String, CodingKey {
        case deletedCount = "deleted_count"
        case headSeq = "head_seq"
    }
}

public struct MoveNodesResult: Sendable, Codable, Hashable {
    public var movedCount: UInt64
    public var headSeq: UInt64
    public init(movedCount: UInt64, headSeq: UInt64) {
        self.movedCount = movedCount
        self.headSeq = headSeq
    }
    enum CodingKeys: String, CodingKey {
        case movedCount = "moved_count"
        case headSeq = "head_seq"
    }
}

// MARK: - Export (download to a local folder)

public struct ExportNodesResult: Sendable, Codable, Hashable {
    public var jobID: String
    public var exportedFiles: UInt64
    public var createdDirs: UInt64
    public var bytesWritten: UInt64

    public init(jobID: String, exportedFiles: UInt64, createdDirs: UInt64, bytesWritten: UInt64) {
        self.jobID = jobID
        self.exportedFiles = exportedFiles
        self.createdDirs = createdDirs
        self.bytesWritten = bytesWritten
    }

    enum CodingKeys: String, CodingKey {
        case jobID = "job_id"
        case exportedFiles = "exported_files"
        case createdDirs = "created_dirs"
        case bytesWritten = "bytes_written"
    }
}

public struct CancelExportResult: Sendable, Codable, Hashable {
    public var cancelled: Bool
    public init(cancelled: Bool) { self.cancelled = cancelled }
}

public enum ExportPhase: String, Sendable, Codable, Hashable {
    case preparing, exporting, done, cancelled, failed

    public var isActive: Bool { self == .preparing || self == .exporting }
}

/// Payload of the `export_progress` event.
public struct ExportProgress: Sendable, Codable, Hashable {
    public var jobID: String
    public var phase: ExportPhase
    public var filesDone: UInt64
    public var filesTotal: UInt64
    public var bytesDone: UInt64
    public var bytesTotal: UInt64
    public var bytesPerSecond: Double
    public var fileName: String?
    public var message: String?

    public init(
        jobID: String, phase: ExportPhase, filesDone: UInt64 = 0, filesTotal: UInt64 = 0, bytesDone: UInt64 = 0,
        bytesTotal: UInt64 = 0, bytesPerSecond: Double = 0, fileName: String? = nil, message: String? = nil
    ) {
        self.jobID = jobID
        self.phase = phase
        self.filesDone = filesDone
        self.filesTotal = filesTotal
        self.bytesDone = bytesDone
        self.bytesTotal = bytesTotal
        self.bytesPerSecond = bytesPerSecond
        self.fileName = fileName
        self.message = message
    }

    enum CodingKeys: String, CodingKey {
        case jobID = "job_id"
        case phase
        case filesDone = "files_done"
        case filesTotal = "files_total"
        case bytesDone = "bytes_done"
        case bytesTotal = "bytes_total"
        case bytesPerSecond = "bytes_per_second"
        case fileName = "file_name"
        case message
    }

    public init(from decoder: any Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        jobID = try c.decode(String.self, forKey: .jobID)
        phase = try c.decode(ExportPhase.self, forKey: .phase)
        filesDone = try c.decodeIfPresent(UInt64.self, forKey: .filesDone) ?? 0
        filesTotal = try c.decodeIfPresent(UInt64.self, forKey: .filesTotal) ?? 0
        bytesDone = try c.decodeIfPresent(UInt64.self, forKey: .bytesDone) ?? 0
        bytesTotal = try c.decodeIfPresent(UInt64.self, forKey: .bytesTotal) ?? 0
        bytesPerSecond = try c.decodeIfPresent(Double.self, forKey: .bytesPerSecond) ?? 0
        fileName = try c.decodeIfPresent(String.self, forKey: .fileName)
        message = try c.decodeIfPresent(String.self, forKey: .message)
    }
}

// MARK: - Transfer queue (memory only)

/// Whether a transfer sends local files into the vault or writes decrypted copies out of it.
public enum TransferDirection: String, Sendable, Hashable, CaseIterable {
    case upload
    case export
}

/// Life cycle of one file in the Transfers window.
public enum TransferStatus: Sendable, Hashable {
    case queued
    case preparing
    case uploading
    case exporting
    case committing
    case completed(overwritten: Bool)
    case skipped
    case cancelled
    case failed(String)

    public var isActive: Bool {
        switch self {
        case .preparing, .uploading, .exporting, .committing: true
        default: false
        }
    }

    public var isPending: Bool { self == .queued || isActive }
    public var isFinished: Bool { !isPending }

    public var isIssue: Bool {
        switch self {
        case .failed, .cancelled: true
        default: false
        }
    }

    public var canRetry: Bool { isIssue }
}

/// One file of an upload batch, tracked from queued to finished. `id` is the `job_id` sent to the helper.
public struct UploadTransferItem: Sendable, Hashable, Identifiable {
    public var id: String
    public var localPath: String
    public var relativePath: String
    public var fileName: String
    public var parentID: String?
    public var remoteDir: String?
    /// Display name of the target folder (for the row caption).
    public var destinationName: String
    public var conflictPolicy: ConflictPolicy
    public var status: TransferStatus
    public var bytesDone: UInt64
    public var bytesTotal: UInt64
    public var bytesPerSecond: Double
    public var startedAt: Date?
    public var finishedAt: Date?
    public var direction: TransferDirection
    /// Vault nodes written out by an export (empty for uploads).
    public var exportNodeIDs: [String]
    /// Local folder an export writes into (nil for uploads).
    public var exportDestDir: String?
    public var filesDone: UInt64
    public var filesTotal: UInt64

    public init(
        id: String = UUID().uuidString.lowercased(), localPath: String, relativePath: String, fileName: String? = nil,
        parentID: String?, remoteDir: String?, destinationName: String = "Vault", conflictPolicy: ConflictPolicy,
        status: TransferStatus = .queued, bytesDone: UInt64 = 0, bytesTotal: UInt64 = 0, bytesPerSecond: Double = 0,
        startedAt: Date? = nil, finishedAt: Date? = nil, direction: TransferDirection = .upload,
        exportNodeIDs: [String] = [], exportDestDir: String? = nil, filesDone: UInt64 = 0, filesTotal: UInt64 = 1
    ) {
        self.direction = direction
        self.exportNodeIDs = exportNodeIDs
        self.exportDestDir = exportDestDir
        self.filesDone = filesDone
        self.filesTotal = filesTotal
        self.id = id
        self.localPath = localPath
        self.relativePath = relativePath
        self.fileName = fileName ?? (relativePath as NSString).lastPathComponent
        self.parentID = parentID
        self.remoteDir = remoteDir
        self.destinationName = destinationName
        self.conflictPolicy = conflictPolicy
        self.status = status
        self.bytesDone = bytesDone
        self.bytesTotal = bytesTotal
        self.bytesPerSecond = bytesPerSecond
        self.startedAt = startedAt
        self.finishedAt = finishedAt
    }

    /// 0...1 for this file.
    public var fraction: Double {
        if case .completed = status { return 1 }
        if bytesTotal > 0 { return min(1, Double(bytesDone) / Double(bytesTotal)) }
        if direction == .export, filesTotal > 0 { return min(1, Double(filesDone) / Double(filesTotal)) }
        return 0
    }

    public var isUpload: Bool { direction == .upload }
    public var isExport: Bool { direction == .export }

    /// Seconds left at the current speed, or nil when unknown.
    public var etaSeconds: Double? {
        guard status.isActive, bytesPerSecond > 0, bytesTotal >= bytesDone else { return nil }
        return Double(bytesTotal - bytesDone) / bytesPerSecond
    }

    /// Folder shown under the file name: the target plus any subfolders of the relative path.
    public var destinationCaption: String {
        if direction == .export { return exportDestDir.map { ($0 as NSString).abbreviatingWithTildeInPath } ?? destinationName }
        let sub = (relativePath as NSString).deletingLastPathComponent
        return sub.isEmpty ? destinationName : destinationName + "/" + sub
    }
}

/// Aggregate of all transfers for the summary bar.
public struct TransferOverview: Sendable, Hashable {
    public var fraction: Double
    public var filesDone: Int
    public var filesTotal: Int
    public var bytesDone: UInt64
    public var bytesTotal: UInt64
    public var bytesPerSecond: Double
    public var etaSeconds: Double?
    public var currentFileName: String?

    public init(
        fraction: Double = 0, filesDone: Int = 0, filesTotal: Int = 0, bytesDone: UInt64 = 0, bytesTotal: UInt64 = 0,
        bytesPerSecond: Double = 0, etaSeconds: Double? = nil, currentFileName: String? = nil
    ) {
        self.fraction = fraction
        self.filesDone = filesDone
        self.filesTotal = filesTotal
        self.bytesDone = bytesDone
        self.bytesTotal = bytesTotal
        self.bytesPerSecond = bytesPerSecond
        self.etaSeconds = etaSeconds
        self.currentFileName = currentFileName
    }
}

/// Files waiting for the user's duplicate decisions; nothing has been uploaded yet.
public struct PendingUploadBatch: Sendable, Hashable, Identifiable {
    public let id: String
    public var parentID: String?
    public var remoteDir: String?
    public var targetFolderName: String
    public var items: [ExpandedUploadItem]
    public var conflicts: [UploadConflictItem]

    public init(
        id: String = UUID().uuidString, parentID: String?, remoteDir: String?, targetFolderName: String,
        items: [ExpandedUploadItem], conflicts: [UploadConflictItem]
    ) {
        self.id = id
        self.parentID = parentID
        self.remoteDir = remoteDir
        self.targetFolderName = targetFolderName
        self.items = items
        self.conflicts = conflicts
    }

    public var totalFiles: Int { items.count }
    public var newFilesCount: Int { max(0, items.count - conflicts.count) }

    /// The default decision per conflict: Skip when Skip is the only choice or the files look identical,
    /// otherwise Keep Both (never destroys anything).
    public var defaultDecisions: [String: ConflictPolicy] {
        var d: [String: ConflictPolicy] = [:]
        for c in conflicts {
            d[c.relativePath] = (c.conflictKind == .kindMismatch || c.likelyIdentical) ? .skip : .keepBoth
        }
        return d
    }

    /// Counts of what will happen with `decisions`.
    public func outcome(_ decisions: [String: ConflictPolicy]) -> (upload: Int, overwrite: Int, keepBoth: Int, skip: Int) {
        var overwrite = 0
        var keepBoth = 0
        var skip = 0
        for c in conflicts {
            switch Self.effectivePolicy(c, decisions[c.relativePath]) {
            case .overwrite: overwrite += 1
            case .keepBoth: keepBoth += 1
            case .skip: skip += 1
            }
        }
        return (max(0, items.count - skip), overwrite, keepBoth, skip)
    }

    /// The decision applied to `conflict`: kind mismatches can only be skipped, a missing choice keeps both.
    public static func effectivePolicy(_ conflict: UploadConflictItem, _ chosen: ConflictPolicy?) -> ConflictPolicy {
        if conflict.conflictKind == .kindMismatch { return .skip }
        return chosen ?? .keepBoth
    }
}

// MARK: - Name validation

public enum NodeNameValidation {
    /// Returns a short reason when `raw` cannot be used as a file or folder name, or nil when it is fine.
    /// A name taken by a sibling (other than `excludingID`) is reported too.
    public static func problem(
        _ raw: String, siblings: [VaultNode] = [], excludingID: String? = nil
    ) -> String? {
        let name = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if name.isEmpty { return "Enter a name." }
        if name.contains("/") { return "Names can’t contain “/”." }
        if name == "." || name == ".." { return "“\(name)” is reserved. Choose another name." }
        if name.utf8.count > 255 { return "The name is too long." }
        let key = name.precomposedStringWithCanonicalMapping.lowercased()
        if siblings.contains(where: {
            $0.id != excludingID && $0.displayName.precomposedStringWithCanonicalMapping.lowercased() == key
        }) {
            return "An item named “\(name)” already exists here."
        }
        return nil
    }
}
