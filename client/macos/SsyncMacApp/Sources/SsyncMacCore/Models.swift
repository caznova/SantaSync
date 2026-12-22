import Foundation

// MARK: - Errors

/// Error codes sent by `ssync-mac-daemon` in `{"ok": false, "error": {"code": ...}}`.
public enum DaemonErrorCode: Sendable, Hashable, Codable, CustomStringConvertible {
    case notConfigured
    case locked
    case wrongPassword
    case network
    case unauthorized
    case `protocol`
    case notFound
    case invalidArgument
    case corrupt
    case noSpace
    case io
    case cancelled
    case mountFailed
    case alreadyMounted
    case `internal`
    /// The server accepted the token but its role does not permit this operation (read-only token).
    case forbidden
    case conflict
    /// Core refused to start a transfer because the transfer policy (pause, network, schedule) blocks it.
    case policyBlocked
    /// The server answered `429 upload_busy`: its concurrent-upload cap refused this write before anything
    /// was stored. Not a network failure and not this Mac's policy; the job stays queued and is retried.
    case uploadBusy
    /// The server answered `429 rate_limited`: generic rate limit distinct from `upload_busy`.
    case rateLimited
    /// A code this build does not know; kept verbatim.
    case unknown(String)

    public static let allKnown: [DaemonErrorCode] = [
        .notConfigured, .locked, .wrongPassword, .network, .unauthorized, .protocol, .notFound,
        .invalidArgument, .corrupt, .noSpace, .io, .cancelled, .mountFailed, .alreadyMounted, .internal,
        .forbidden, .conflict, .policyBlocked, .uploadBusy, .rateLimited,
    ]

    public init(rawValue: String) {
        switch rawValue {
        case "not_configured": self = .notConfigured
        case "locked": self = .locked
        case "wrong_password": self = .wrongPassword
        case "network": self = .network
        case "unauthorized": self = .unauthorized
        case "protocol": self = .protocol
        case "not_found": self = .notFound
        case "invalid_argument": self = .invalidArgument
        case "corrupt": self = .corrupt
        case "no_space": self = .noSpace
        case "io": self = .io
        case "cancelled": self = .cancelled
        case "mount_failed": self = .mountFailed
        case "already_mounted": self = .alreadyMounted
        case "internal": self = .internal
        case "forbidden": self = .forbidden
        case "conflict": self = .conflict
        case "policy_blocked": self = .policyBlocked
        case "upload_busy": self = .uploadBusy
        case "rate_limited": self = .rateLimited
        default: self = .unknown(rawValue)
        }
    }

    public var rawValue: String {
        switch self {
        case .notConfigured: "not_configured"
        case .locked: "locked"
        case .wrongPassword: "wrong_password"
        case .network: "network"
        case .unauthorized: "unauthorized"
        case .protocol: "protocol"
        case .notFound: "not_found"
        case .invalidArgument: "invalid_argument"
        case .corrupt: "corrupt"
        case .noSpace: "no_space"
        case .io: "io"
        case .cancelled: "cancelled"
        case .mountFailed: "mount_failed"
        case .alreadyMounted: "already_mounted"
        case .internal: "internal"
        case .forbidden: "forbidden"
        case .conflict: "conflict"
        case .policyBlocked: "policy_blocked"
        case .uploadBusy: "upload_busy"
        case .rateLimited: "rate_limited"
        case .unknown(let raw): raw
        }
    }

    public var description: String { rawValue }

    public init(from decoder: any Decoder) throws {
        self.init(rawValue: try decoder.singleValueContainer().decode(String.self))
    }

    public func encode(to encoder: any Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }
}

/// An error reply from the daemon, or a failure of the connection to it.
public struct DaemonError: Error, Sendable, Hashable, Codable, LocalizedError {
    public var code: DaemonErrorCode
    public var message: String
    /// For `uploadBusy` or `rateLimited`: the `Retry-After` the server stated, in milliseconds.
    /// `nil` when the server sent none or the code is neither; the helper omits the field in both cases.
    /// A generic `rateLimited` refusal is not an upload-slot cooldown.
    public static let maxRetryAfterMs: UInt64 = 3_600_000
    public var retryAfterMs: UInt64?

    public init(code: DaemonErrorCode, message: String, retryAfterMs: UInt64? = nil) {
        self.code = code
        self.message = message
        self.retryAfterMs = (code == .uploadBusy || code == .rateLimited) ? retryAfterMs.map { min($0, Self.maxRetryAfterMs) } : nil
    }

    private enum CodingKeys: String, CodingKey {
        case code, message
        case retryAfterMs = "retry_after_ms"
    }

    /// The `error` event payload. `code` and `message` are required as before; a retry delay is read
    /// for `upload_busy` and `rate_limited` only, and a value that is not a whole non-negative number reads as absent.
    public init(from decoder: any Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        code = try c.decode(DaemonErrorCode.self, forKey: .code)
        message = try c.decode(String.self, forKey: .message)
        let ms = try? c.decode(UInt64.self, forKey: .retryAfterMs)
        retryAfterMs = (code == .uploadBusy || code == .rateLimited) ? ms.map { min($0, Self.maxRetryAfterMs) } : nil
    }

    public func encode(to encoder: any Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(code, forKey: .code)
        try c.encode(message, forKey: .message)
        if code == .uploadBusy || code == .rateLimited { try c.encodeIfPresent(retryAfterMs, forKey: .retryAfterMs) }
    }

    public var errorDescription: String? { UserMessages.describe(self) }

    static func disconnected(_ detail: String = "The sSync helper stopped.") -> DaemonError {
        DaemonError(code: .internal, message: detail)
    }
}

// MARK: - Server maintenance

/// What the server offers (`/v1/storage/features`). `supported == false` is a
/// plain v1 server: the whole maintenance section stays hidden.
public struct StorageFeaturesInfo: Sendable, Codable, Hashable {
    public var supported: Bool
    public var checkpoint: Bool?
    /// Largest checkpoint the server accepts; omitted by older helpers.
    public var maxCheckpointBytes: UInt64?
    /// GC mode the server offers: `"plan"` (declarations only) or `"sweep"` (managed §11 sweep).
    public var gc: String?
    public var gcSweep: Bool?

    public init(
        supported: Bool, checkpoint: Bool? = nil, maxCheckpointBytes: UInt64? = nil, gc: String? = nil,
        gcSweep: Bool? = nil
    ) {
        self.supported = supported
        self.checkpoint = checkpoint
        self.maxCheckpointBytes = maxCheckpointBytes
        self.gc = gc
        self.gcSweep = gcSweep
    }

    /// The checkpoint card is offered.
    public var offersCheckpoint: Bool { supported && checkpoint == true }
    /// The plan-only GC declaration card is offered.
    public var offersGcPlan: Bool { supported && (gc != nil || gcSweep == true) }
    /// The server runs the managed §11 sweep.
    public var offersManagedSweep: Bool { supported && gc == "sweep" }

    enum CodingKeys: String, CodingKey {
        case supported
        case checkpoint
        case maxCheckpointBytes = "max_checkpoint_bytes"
        case gc
        case gcSweep = "gc_sweep"
    }
}

/// Outcome of publishing the encrypted checkpoint. `seq` is present for
/// `published` and `superseded`.
public struct PublishCheckpointResult: Sendable, Codable, Hashable {
    public var outcome: String
    public var seq: UInt64?

    public var isPublished: Bool { outcome == "published" }
    public var isSuperseded: Bool { outcome == "superseded" }
}

public struct GcLivePreviewResult: Sendable, Codable, Hashable {
    public var liveIds: UInt64
    public var cursor: UInt64

    enum CodingKeys: String, CodingKey {
        case liveIds = "live_ids"
        case cursor
    }
}

/// One unreferenced upload the server reported for a declaration.
public struct GcCandidate: Sendable, Codable, Hashable, Identifiable {
    public var id: String
    public var bytes: UInt64

    public init(id: String, bytes: UInt64) {
        self.id = id
        self.bytes = bytes
    }
}

/// The confirmed declaration report (`gc_declare`). `sweepable` is display-only: a plan declaration never
/// deletes anything. Every field is optional so `{"outcome":"not_current"|"unsupported"}` and older helpers decode.
public struct GcDeclareResult: Sendable, Codable, Hashable {
    public var outcome: String?
    public var plan: String?
    public var state: String?
    public var head: UInt64?
    public var declaredIds: UInt64?
    public var pages: UInt64?
    public var digest: String?
    public var candidateCount: UInt64?
    public var candidateBytes: UInt64?
    public var candidatesTruncated: Bool?
    public var candidates: [GcCandidate]?
    public var sweepable: Bool?
    public var reason: String?
    public var markedIds: UInt64?
    public var epoch: UInt64?
    /// Unix seconds after which the declared plan expires.
    public var expiresAt: UInt64?
    /// Unix seconds before which no sweep may run (grace period).
    public var notBefore: UInt64?
    public var manifestDigest: String?

    public init(
        outcome: String? = nil, plan: String? = nil, state: String? = nil, head: UInt64? = nil,
        declaredIds: UInt64? = nil, pages: UInt64? = nil, digest: String? = nil, candidateCount: UInt64? = nil,
        candidateBytes: UInt64? = nil, candidatesTruncated: Bool? = nil, candidates: [GcCandidate]? = nil,
        sweepable: Bool? = nil, reason: String? = nil, markedIds: UInt64? = nil, epoch: UInt64? = nil,
        expiresAt: UInt64? = nil, notBefore: UInt64? = nil, manifestDigest: String? = nil
    ) {
        self.outcome = outcome
        self.plan = plan
        self.state = state
        self.head = head
        self.declaredIds = declaredIds
        self.pages = pages
        self.digest = digest
        self.candidateCount = candidateCount
        self.candidateBytes = candidateBytes
        self.candidatesTruncated = candidatesTruncated
        self.candidates = candidates
        self.sweepable = sweepable
        self.reason = reason
        self.markedIds = markedIds
        self.epoch = epoch
        self.expiresAt = expiresAt
        self.notBefore = notBefore
        self.manifestDigest = manifestDigest
    }

    enum CodingKeys: String, CodingKey {
        case outcome
        case plan
        case state
        case head
        case declaredIds = "declared_ids"
        case pages
        case digest
        case candidateCount = "candidate_count"
        case candidateBytes = "candidate_bytes"
        case candidatesTruncated = "candidates_truncated"
        case candidates
        case sweepable
        case reason
        case markedIds = "marked_ids"
        case epoch
        case expiresAt = "expires_at"
        case notBefore = "not_before"
        case manifestDigest = "manifest_digest"
    }

    public var isNotCurrent: Bool { outcome == "not_current" }
    public var isUnsupported: Bool { outcome == "unsupported" }
    public var expiresDate: Date? { expiresAt.map { Date(timeIntervalSince1970: Double($0)) } }
    public var notBeforeDate: Date? { notBefore.map { Date(timeIntervalSince1970: Double($0)) } }
}

/// Result of `gc_declare_discard`: the named frozen declaration was cleared locally. Nothing was sent.
public struct GcDeclareDiscardResult: Sendable, Codable, Hashable {
    public var discarded: Bool
    public init(discarded: Bool) { self.discarded = discarded }
}

/// Core's durable identity of a frozen GC declaration that has not settled (`gc_declare_pending`). Opaque:
/// the app shows it and hands it back verbatim to `gc_declare_retry` / `gc_declare_forget`, never rebuilds it.
/// `scope` is a keyed fingerprint of the endpoint and credential; `generation` rotates on every reconfigure.
public struct GcPendingSnapshot: Sendable, Codable, Hashable {
    public var scope: String
    public var generation: String
    public var manifest: String
    public var requestID: String
    public var head: UInt64

    public init(scope: String, generation: String, manifest: String, requestID: String, head: UInt64) {
        self.scope = scope
        self.generation = generation
        self.manifest = manifest
        self.requestID = requestID
        self.head = head
    }

    enum CodingKeys: String, CodingKey {
        case scope
        case generation
        case manifest
        case requestID = "request_id"
        case head
    }
}

/// Only an explicit `pending: null` means there is no frozen declaration.
public struct GcDeclarePendingResult: Sendable, Codable, Hashable {
    public var pending: GcPendingSnapshot?
    public init(pending: GcPendingSnapshot?) { self.pending = pending }

    public init(from decoder: Decoder) throws {
        let fields = try decoder.container(keyedBy: CodingKeys.self)
        pending = try fields.decode(GcPendingSnapshot?.self, forKey: .pending)
    }

    public func encode(to encoder: Encoder) throws {
        var fields = encoder.container(keyedBy: CodingKeys.self)
        try fields.encode(pending, forKey: .pending)
    }

    private enum CodingKeys: String, CodingKey { case pending }
}

/// Opaque, in-memory inspection result. Only the exact record can authorize local recovery.
public struct GcMismatchedRecord: Sendable, Decodable, Hashable {
    public let scope: String
    public let generation: String
    public let manifest: String
    public let requestID: String
    public let head: UInt64
    public let recordedVaultEtag: String
    public let currentVaultEtag: String
    public let fingerprint: String
    let confirmation: String

    enum CodingKeys: String, CodingKey {
        case scope, generation, manifest, head, fingerprint, confirmation
        case requestID = "request_id"
        case recordedVaultEtag = "recorded_vault_etag"
        case currentVaultEtag = "current_vault_etag"
    }

    var snapshot: GcPendingSnapshot {
        .init(scope: scope, generation: generation, manifest: manifest, requestID: requestID, head: head)
    }

    var isReviewable: Bool {
        recordedVaultEtag != currentVaultEtag &&
            ![scope, generation, manifest, requestID, recordedVaultEtag, currentVaultEtag, fingerprint, confirmation]
                .contains(where: \.isEmpty)
    }
}

struct GcMismatchInspection: Decodable, Sendable {
    let record: GcMismatchedRecord?

    init(from decoder: Decoder) throws {
        let fields = try decoder.container(keyedBy: CodingKeys.self)
        record = try fields.decode(GcMismatchedRecord?.self, forKey: .record)
    }

    private enum CodingKeys: String, CodingKey { case record }
}

struct GcMismatchRecovery: Decodable, Sendable {
    let recovered: Bool
}

/// The helper's GC action contract (`gc_capabilities`). The app implements exactly `supportedVersion`: any
/// other version, a missing field, a malformed reply or a helper without the method enables neither action.
public struct GcCapabilities: Sendable, Codable, Hashable {
    public static let supportedVersion: UInt64 = 1
    public var version: UInt64
    /// `gc_declare_fresh`: cancellable, refuses (never resumes) a pending declaration.
    public var freshDeclare: Bool
    /// `gc_declare_discard_exact`: Core's atomic compare-and-discard of exactly the named snapshot.
    public var exactDiscard: Bool
    public var mismatchRecoveryVersion: UInt64?

    public init(version: UInt64, freshDeclare: Bool, exactDiscard: Bool, mismatchRecoveryVersion: UInt64? = nil) {
        self.version = version
        self.freshDeclare = freshDeclare
        self.exactDiscard = exactDiscard
        self.mismatchRecoveryVersion = mismatchRecoveryVersion
    }

    enum CodingKeys: String, CodingKey {
        case version
        case freshDeclare = "fresh_declare"
        case exactDiscard = "exact_discard"
        case mismatchRecoveryVersion = "mismatch_recovery_version"
    }

    public var allowsFreshDeclare: Bool { version == Self.supportedVersion && freshDeclare }
    public var allowsExactDiscard: Bool { version == Self.supportedVersion && exactDiscard }
    public var allowsMismatchRecovery: Bool { version == Self.supportedVersion && mismatchRecoveryVersion == 1 }
}

/// Result of `gc_declare_forget`: the frozen declaration was cleared locally. Nothing was sent.
public struct GcDeclareForgetResult: Sendable, Codable, Hashable {
    public var forgotten: Bool
    public init(forgotten: Bool) { self.forgotten = forgotten }
}

// MARK: - Managed §11 sweep

/// A journaled sweep identity (`managed_sweep_pending`); a reclaim for it will resume.
public struct ManagedSweepPendingItem: Sendable, Codable, Hashable, Identifiable {
    public var manifest: String
    public var requestID: String
    public var createdS: Int64

    public init(manifest: String, requestID: String, createdS: Int64) {
        self.manifest = manifest
        self.requestID = requestID
        self.createdS = createdS
    }

    public var id: String { manifest }
    public var created: Date { Date(timeIntervalSince1970: Double(createdS)) }

    enum CodingKeys: String, CodingKey {
        case manifest
        case requestID = "request_id"
        case createdS = "created_s"
    }
}

public struct ManagedSweepPendingResult: Sendable, Codable, Hashable {
    public var items: [ManagedSweepPendingItem]
    public init(items: [ManagedSweepPendingItem]) { self.items = items }

    public init(from decoder: any Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        items = try c.decodeIfPresent([ManagedSweepPendingItem].self, forKey: .items) ?? []
    }
    enum CodingKeys: String, CodingKey { case items }
}

/// One entry of a sealed manifest. `length` is the logical (declared) size, not reclaimed disk space.
public struct ManagedSweepEntry: Sendable, Codable, Hashable, Identifiable {
    public var id: String
    public var generation: UInt64
    public var state: String
    public var length: UInt64

    public init(id: String, generation: UInt64, state: String, length: UInt64) {
        self.id = id
        self.generation = generation
        self.state = state
        self.length = length
    }
}

/// A sealed look at what a reclaim would cover (`managed_sweep_preview`). Sealing reclaims nothing.
public struct ManagedSweepPreview: Sendable, Codable, Hashable {
    public var supported: Bool
    public var manifest: String?
    public var sealedAt: UInt64?
    public var totalBytes: UInt64?
    public var entries: [ManagedSweepEntry]?

    public init(
        supported: Bool, manifest: String? = nil, sealedAt: UInt64? = nil, totalBytes: UInt64? = nil,
        entries: [ManagedSweepEntry]? = nil
    ) {
        self.supported = supported
        self.manifest = manifest
        self.sealedAt = sealedAt
        self.totalBytes = totalBytes
        self.entries = entries
    }

    enum CodingKeys: String, CodingKey {
        case supported
        case manifest
        case sealedAt = "sealed_at"
        case totalBytes = "total_bytes"
        case entries
    }

    public var entryList: [ManagedSweepEntry] { entries ?? [] }
    /// Total declared (logical) bytes: the server's figure, or the sum of the entries.
    public var declaredBytes: UInt64 { totalBytes ?? entryList.reduce(0) { $0 &+ $1.length } }
    public var sealedDate: Date? { sealedAt.map { Date(timeIntervalSince1970: Double($0)) } }
    /// A sealed manifest exists and can be confirmed.
    public var isSealed: Bool { supported && manifest?.isEmpty == false }
}

public struct ManagedSweepReceiptEntry: Sendable, Codable, Hashable, Identifiable {
    public var id: String
    public var target: String
    public var length: UInt64
    public var generation: UInt64

    public init(id: String, target: String, length: UInt64, generation: UInt64) {
        self.id = id
        self.target = target
        self.length = length
        self.generation = generation
    }
}

/// The completion proof of a managed sweep. `reclaimedBytes` (frozen IPC key `reclaimed_bytes`) is
/// the sum of the receipt entries' declared (logical) lengths: Core's receipt carries no physical
/// byte count, so the space actually freed on the server is not reported.
public struct ManagedSweepReceipt: Sendable, Codable, Hashable {
    public var manifest: String
    public var request: String
    public var reclaimedAt: UInt64
    public var reclaimedBytes: UInt64
    public var entries: [ManagedSweepReceiptEntry]

    public init(
        manifest: String, request: String, reclaimedAt: UInt64, reclaimedBytes: UInt64,
        entries: [ManagedSweepReceiptEntry]
    ) {
        self.manifest = manifest
        self.request = request
        self.reclaimedAt = reclaimedAt
        self.reclaimedBytes = reclaimedBytes
        self.entries = entries
    }

    public var reclaimedDate: Date { Date(timeIntervalSince1970: Double(reclaimedAt)) }

    enum CodingKeys: String, CodingKey {
        case manifest
        case request
        case reclaimedAt = "reclaimed_at"
        case reclaimedBytes = "reclaimed_bytes"
        case entries
    }

    public init(from decoder: any Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        manifest = try c.decode(String.self, forKey: .manifest)
        request = try c.decode(String.self, forKey: .request)
        reclaimedAt = try c.decodeIfPresent(UInt64.self, forKey: .reclaimedAt) ?? 0
        reclaimedBytes = try c.decodeIfPresent(UInt64.self, forKey: .reclaimedBytes) ?? 0
        entries = try c.decodeIfPresent([ManagedSweepReceiptEntry].self, forKey: .entries) ?? []
    }
}

/// Outcome of `managed_sweep_confirm`: `done` (with receipt), `unsupported`, `absent`, `retired`,
/// `grace_pending` or `executed`.
public struct ManagedSweepConfirmResult: Sendable, Codable, Hashable {
    public var outcome: String
    public var receipt: ManagedSweepReceipt?

    public init(outcome: String, receipt: ManagedSweepReceipt? = nil) {
        self.outcome = outcome
        self.receipt = receipt
    }

    public var isDone: Bool { outcome == "done" }
    public var isGracePending: Bool { outcome == "grace_pending" }
}

public struct ManagedSweepCancelResult: Sendable, Codable, Hashable {
    public var cancelled: Bool
    public var manifest: String
    public var requestID: String

    public init(cancelled: Bool, manifest: String, requestID: String) {
        self.cancelled = cancelled
        self.manifest = manifest
        self.requestID = requestID
    }

    enum CodingKeys: String, CodingKey {
        case cancelled
        case manifest
        case requestID = "request_id"
    }

    public init(from decoder: any Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        cancelled = try c.decode(Bool.self, forKey: .cancelled)
        manifest = try c.decodeIfPresent(String.self, forKey: .manifest) ?? ""
        requestID = try c.decodeIfPresent(String.self, forKey: .requestID) ?? ""
    }
}

public struct CheckpointTrustResult: Sendable, Codable, Hashable {
    public var trusted: Bool
}

// MARK: - State

public enum VaultStateKind: String, Sendable, Codable, Hashable {
    case notConfigured = "not_configured"
    case locked
    case unlocked
}

public struct StorageStats: Sendable, Codable, Hashable {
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

    public var totalBytes: UInt64 { pinnedBytes &+ cacheBytes &+ thumbBytes &+ indexBytes }

    enum CodingKeys: String, CodingKey {
        case pinnedBytes = "pinned_bytes"
        case cacheBytes = "cache_bytes"
        case thumbBytes = "thumb_bytes"
        case indexBytes = "index_bytes"
    }
}

/// Result of `status` and payload of the `state_changed` event.
public struct DaemonStatus: Sendable, Codable, Hashable {
    public var vaultState: VaultStateKind
    public var mounted: Bool
    public var mountPath: String?
    public var serverURL: String?
    public var deviceName: String?
    public var headSeq: UInt64
    public var pendingUploads: UInt64
    public var syncing: Bool
    public var storage: StorageStats?
    /// Free bytes on the volume of the helper's cache; omitted by older helpers.
    public var freeBytes: UInt64?
    /// The reserve the helper currently enforces (`set_space_reserve`); omitted by older helpers.
    public var spaceReserveBytes: UInt64?
    /// Number of pins; omitted while locked or by older helpers.
    public var pinCount: UInt64?
    /// Number of top-level items in Trash; omitted while locked or by older helpers.
    public var trashCount: UInt64?
    /// How the current mount is presented; omitted by older helpers.
    public var mountMode: MountMode?
    /// Upload limit in bytes per second the helper enforces (0 = unlimited); omitted by older helpers.
    public var maxUploadBps: UInt64?
    /// Download limit in bytes per second the helper enforces (0 = unlimited); omitted by older helpers.
    public var maxDownloadBps: UInt64?
    /// True when the configured token is read-only (writes answer `forbidden`); false when omitted.
    public var readOnly: Bool
    /// Last successful sync as Unix milliseconds; omitted while locked or by older helpers.
    public var lastSyncAtMs: Int64?

    public init(
        vaultState: VaultStateKind, mounted: Bool = false, mountPath: String? = nil, serverURL: String? = nil,
        deviceName: String? = nil, headSeq: UInt64 = 0, pendingUploads: UInt64 = 0, syncing: Bool = false,
        storage: StorageStats? = nil, freeBytes: UInt64? = nil, spaceReserveBytes: UInt64? = nil,
        pinCount: UInt64? = nil, trashCount: UInt64? = nil, mountMode: MountMode? = nil, maxUploadBps: UInt64? = nil,
        maxDownloadBps: UInt64? = nil, readOnly: Bool = false, lastSyncAtMs: Int64? = nil
    ) {
        self.readOnly = readOnly
        self.lastSyncAtMs = lastSyncAtMs
        self.vaultState = vaultState
        self.mounted = mounted
        self.mountPath = mountPath
        self.serverURL = serverURL
        self.deviceName = deviceName
        self.headSeq = headSeq
        self.pendingUploads = pendingUploads
        self.syncing = syncing
        self.storage = storage
        self.freeBytes = freeBytes
        self.spaceReserveBytes = spaceReserveBytes
        self.pinCount = pinCount
        self.trashCount = trashCount
        self.mountMode = mountMode
        self.maxUploadBps = maxUploadBps
        self.maxDownloadBps = maxDownloadBps
    }

    enum CodingKeys: String, CodingKey {
        case vaultState = "vault_state"
        case mounted
        case mountPath = "mount_path"
        case serverURL = "server_url"
        case deviceName = "device_name"
        case headSeq = "head_seq"
        case pendingUploads = "pending_uploads"
        case syncing
        case storage
        case freeBytes = "free_bytes"
        case spaceReserveBytes = "space_reserve_bytes"
        case pinCount = "pin_count"
        case trashCount = "trash_count"
        case mountMode = "mount_mode"
        case maxUploadBps = "max_upload_bps"
        case maxDownloadBps = "max_download_bps"
        case readOnly = "read_only"
        case lastSyncAtMs = "last_sync_at_ms"
    }

    public init(from decoder: any Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        vaultState = try c.decode(VaultStateKind.self, forKey: .vaultState)
        mounted = try c.decode(Bool.self, forKey: .mounted)
        mountPath = try c.decodeIfPresent(String.self, forKey: .mountPath)
        serverURL = try c.decodeIfPresent(String.self, forKey: .serverURL)
        deviceName = try c.decodeIfPresent(String.self, forKey: .deviceName)
        headSeq = try c.decode(UInt64.self, forKey: .headSeq)
        pendingUploads = try c.decode(UInt64.self, forKey: .pendingUploads)
        syncing = try c.decode(Bool.self, forKey: .syncing)
        storage = try c.decodeIfPresent(StorageStats.self, forKey: .storage)
        freeBytes = try c.decodeIfPresent(UInt64.self, forKey: .freeBytes)
        spaceReserveBytes = try c.decodeIfPresent(UInt64.self, forKey: .spaceReserveBytes)
        pinCount = try c.decodeIfPresent(UInt64.self, forKey: .pinCount)
        trashCount = try c.decodeIfPresent(UInt64.self, forKey: .trashCount)
        mountMode = try c.decodeIfPresent(MountMode.self, forKey: .mountMode)
        maxUploadBps = try c.decodeIfPresent(UInt64.self, forKey: .maxUploadBps)
        maxDownloadBps = try c.decodeIfPresent(UInt64.self, forKey: .maxDownloadBps)
        readOnly = (try? c.decodeIfPresent(Bool.self, forKey: .readOnly)) ?? false
        lastSyncAtMs = (try? c.decodeIfPresent(Int64.self, forKey: .lastSyncAtMs)) ?? nil
    }

    /// Time of the last successful sync, when the helper reported one.
    public var lastSync: Date? {
        guard let ms = lastSyncAtMs, ms > 0 else { return nil }
        return Date(timeIntervalSince1970: Double(ms) / 1000)
    }
}

// MARK: - Results

public struct ProbeResult: Sendable, Codable, Hashable {
    /// Protocol identifier reported by the server. Accepts a JSON string or number.
    public var `protocol`: String
    public var serverVersion: String
    public var vaultInitialized: Bool

    public init(protocol: String, serverVersion: String, vaultInitialized: Bool) {
        self.protocol = `protocol`
        self.serverVersion = serverVersion
        self.vaultInitialized = vaultInitialized
    }

    enum CodingKeys: String, CodingKey {
        case `protocol`
        case serverVersion = "server_version"
        case vaultInitialized = "vault_initialized"
    }

    public init(from decoder: any Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.protocol = try c.decodeLooseString(forKey: .protocol)
        self.serverVersion = try c.decodeLooseString(forKey: .serverVersion)
        self.vaultInitialized = try c.decode(Bool.self, forKey: .vaultInitialized)
    }
}

public struct InitVaultResult: Sendable, Codable, Hashable {
    public var recoveryKey: String
    public var vaultID: String
    /// True when the server did not confirm that it stored the new vault header (for example the reply was
    /// lost). The recovery key is still valid for `vaultID`; the user must keep it and check the server.
    public var unconfirmed: Bool?
    /// The vault the server reported afterwards, when it differs from `vaultID`.
    public var servedVaultID: String?
    public var warning: String?

    public init(
        recoveryKey: String, vaultID: String, unconfirmed: Bool? = nil, servedVaultID: String? = nil,
        warning: String? = nil
    ) {
        self.recoveryKey = recoveryKey
        self.vaultID = vaultID
        self.unconfirmed = unconfirmed
        self.servedVaultID = servedVaultID
        self.warning = warning
    }

    public var isUnconfirmed: Bool { unconfirmed == true }

    enum CodingKeys: String, CodingKey {
        case recoveryKey = "recovery_key"
        case vaultID = "vault_id"
        case unconfirmed
        case servedVaultID = "served_vault_id"
        case warning
    }

    public init(from decoder: any Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        recoveryKey = try c.decode(String.self, forKey: .recoveryKey)
        vaultID = try c.decodeLooseString(forKey: .vaultID)
        unconfirmed = try c.decodeIfPresent(Bool.self, forKey: .unconfirmed)
        servedVaultID = try c.decodeIfPresent(String.self, forKey: .servedVaultID)
        warning = try c.decodeIfPresent(String.self, forKey: .warning)
    }
}

public struct JoinResult: Sendable, Codable, Hashable {
    public var headSeq: UInt64
    public init(headSeq: UInt64) { self.headSeq = headSeq }
    enum CodingKeys: String, CodingKey { case headSeq = "head_seq" }
}

public struct UnlockResult: Sendable, Codable, Hashable {
    public var mounted: Bool
    public var mountPath: String?
    public var headSeq: UInt64
    /// Omitted by older helpers.
    public var mountMode: MountMode?

    public init(mounted: Bool, mountPath: String?, headSeq: UInt64, mountMode: MountMode? = nil) {
        self.mounted = mounted
        self.mountPath = mountPath
        self.headSeq = headSeq
        self.mountMode = mountMode
    }

    enum CodingKeys: String, CodingKey {
        case mounted
        case mountPath = "mount_path"
        case headSeq = "head_seq"
        case mountMode = "mount_mode"
    }
}

public struct SessionKeyResult: Sendable, Codable, Hashable {
    public var sessionKeyB64: String
    public init(sessionKeyB64: String) { self.sessionKeyB64 = sessionKeyB64 }
    enum CodingKeys: String, CodingKey { case sessionKeyB64 = "session_key_b64" }
}

public struct MountResult: Sendable, Codable, Hashable {
    public var mounted: Bool
    public var mountPath: String?
    /// Omitted by older helpers.
    public var mountMode: MountMode?
    public init(mounted: Bool, mountPath: String?, mountMode: MountMode? = nil) {
        self.mounted = mounted
        self.mountPath = mountPath
        self.mountMode = mountMode
    }
    enum CodingKeys: String, CodingKey {
        case mounted
        case mountPath = "mount_path"
        case mountMode = "mount_mode"
    }
}

public struct UnmountResult: Sendable, Codable, Hashable {
    public var mounted: Bool
    public init(mounted: Bool) { self.mounted = mounted }
}

public struct SyncResult: Sendable, Codable, Hashable {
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

    enum CodingKeys: String, CodingKey {
        case headSeq = "head_seq"
        case appliedRecords = "applied_records"
        case rejectedRecords = "rejected_records"
        case changed
    }
}

/// Payload of the `sync_update` event; same shape as the `sync_now` result.
public typealias SyncUpdate = SyncResult

public struct ImportResult: Sendable, Codable, Hashable {
    public var jobID: String
    public var importedFiles: UInt64
    public var unchangedFiles: UInt64
    public var createdDirectories: UInt64
    public var failedCount: UInt64
    public var skippedCount: UInt64

    public init(
        jobID: String, importedFiles: UInt64, unchangedFiles: UInt64, createdDirectories: UInt64,
        failedCount: UInt64, skippedCount: UInt64
    ) {
        self.jobID = jobID
        self.importedFiles = importedFiles
        self.unchangedFiles = unchangedFiles
        self.createdDirectories = createdDirectories
        self.failedCount = failedCount
        self.skippedCount = skippedCount
    }

    enum CodingKeys: String, CodingKey {
        case jobID = "job_id"
        case importedFiles = "imported_files"
        case unchangedFiles = "unchanged_files"
        case createdDirectories = "created_directories"
        case failedCount = "failed_count"
        case skippedCount = "skipped_count"
    }
}

public struct FlushResult: Sendable, Codable, Hashable {
    public var flushedFiles: UInt64
    public var headSeq: UInt64
    public init(flushedFiles: UInt64, headSeq: UInt64) {
        self.flushedFiles = flushedFiles
        self.headSeq = headSeq
    }
    enum CodingKeys: String, CodingKey {
        case flushedFiles = "flushed_files"
        case headSeq = "head_seq"
    }
}

public struct ClearCacheResult: Sendable, Codable, Hashable {
    public var freedBytes: UInt64
    public init(freedBytes: UInt64) { self.freedBytes = freedBytes }
    enum CodingKeys: String, CodingKey { case freedBytes = "freed_bytes" }
}

public struct LockResult: Sendable, Codable, Hashable {
    public var locked: Bool
    public init(locked: Bool) { self.locked = locked }
}

public struct ResetResult: Sendable, Codable, Hashable {
    public var reset: Bool
    public init(reset: Bool) { self.reset = reset }
}

public struct ShutdownResult: Sendable, Codable, Hashable {
    public var ok: Bool
    public init(ok: Bool) { self.ok = ok }
}

// MARK: - Events

public enum UploadPhase: String, Sendable, Codable, Hashable {
    case preparing, uploading, committing, done, failed, cancelled

    /// False once the job ended (done, failed or cancelled).
    public var isActive: Bool { self != .done && self != .failed && self != .cancelled }
}

public struct UploadProgress: Sendable, Codable, Hashable {
    public var jobID: String
    public var phase: UploadPhase
    public var filesDone: UInt64
    public var filesTotal: UInt64
    public var bytesDone: UInt64
    public var bytesTotal: UInt64
    public var bytesPerSecond: Double
    public var message: String?
    /// Display name of the file in flight; omitted by older helpers.
    public var fileName: String?

    public init(
        jobID: String, phase: UploadPhase, filesDone: UInt64 = 0, filesTotal: UInt64 = 0, bytesDone: UInt64 = 0,
        bytesTotal: UInt64 = 0, bytesPerSecond: Double = 0, message: String? = nil, fileName: String? = nil
    ) {
        self.fileName = fileName
        self.jobID = jobID
        self.phase = phase
        self.filesDone = filesDone
        self.filesTotal = filesTotal
        self.bytesDone = bytesDone
        self.bytesTotal = bytesTotal
        self.bytesPerSecond = bytesPerSecond
        self.message = message
    }

    /// 0...1, by bytes when known, otherwise by files.
    public var fraction: Double {
        if bytesTotal > 0 { return min(1, Double(bytesDone) / Double(bytesTotal)) }
        if filesTotal > 0 { return min(1, Double(filesDone) / Double(filesTotal)) }
        return phase == .done ? 1 : 0
    }

    public var isActive: Bool { phase.isActive }

    enum CodingKeys: String, CodingKey {
        case jobID = "job_id"
        case phase
        case filesDone = "files_done"
        case filesTotal = "files_total"
        case bytesDone = "bytes_done"
        case bytesTotal = "bytes_total"
        case bytesPerSecond = "bytes_per_second"
        case message
        case fileName = "file_name"
    }
}

public struct MountChanged: Sendable, Codable, Hashable {
    public var mounted: Bool
    public var mountPath: String?
    /// Omitted by older helpers.
    public var mountMode: MountMode?
    public init(mounted: Bool, mountPath: String?, mountMode: MountMode? = nil) {
        self.mounted = mounted
        self.mountPath = mountPath
        self.mountMode = mountMode
    }
    enum CodingKeys: String, CodingKey {
        case mounted
        case mountPath = "mount_path"
        case mountMode = "mount_mode"
    }
}

/// An asynchronous `{"event": ..., "data": ...}` line from the daemon.
public enum DaemonEvent: Sendable, Hashable {
    case stateChanged(DaemonStatus)
    case syncUpdate(SyncUpdate)
    case uploadProgress(UploadProgress)
    case mountChanged(MountChanged)
    case exportProgress(ExportProgress)
    case durableTransferProgress(DurableTransferProgress)
    case durableTransfersChanged(DurableTransferList)
    case error(DaemonError)
    case unknown(String)

    public var name: String {
        switch self {
        case .stateChanged: "state_changed"
        case .syncUpdate: "sync_update"
        case .uploadProgress: "upload_progress"
        case .mountChanged: "mount_changed"
        case .exportProgress: "export_progress"
        case .durableTransferProgress: "durable_transfer_progress"
        case .durableTransfersChanged: "durable_transfers_changed"
        case .error: "error"
        case .unknown(let name): name
        }
    }
}

// MARK: - Helpers

extension KeyedDecodingContainer {
    /// Picked by the synthesized `Decodable` conformances for their optional `mount_mode` fields: a missing,
    /// null or unknown value (from an older or newer helper) decodes as nil instead of failing the reply.
    func decodeIfPresent(_ type: MountMode.Type, forKey key: Key) throws -> MountMode? {
        guard let raw = try? decodeIfPresent(String.self, forKey: key) else { return nil }
        return MountMode(rawValue: raw)
    }

    /// Decodes a string that the daemon may send as a JSON string or number.
    func decodeLooseString(forKey key: Key) throws -> String {
        if let s = try? decode(String.self, forKey: key) { return s }
        if let i = try? decode(UInt64.self, forKey: key) { return String(i) }
        if let i = try? decode(Int64.self, forKey: key) { return String(i) }
        if let d = try? decode(Double.self, forKey: key) { return String(d) }
        throw DecodingError.typeMismatch(
            String.self,
            .init(codingPath: codingPath + [key], debugDescription: "expected string or number"))
    }
}

// MARK: - Server health & transfer limits

/// Result of `server_stats`: what the server holds for this vault plus optional disk / scrub health.
public struct ServerStats: Sendable, Codable, Hashable {
    public var `protocol`: UInt32
    public var serverVersion: String
    public var vaultInitialized: Bool
    public var blobCount: UInt64
    public var blobBytes: UInt64
    public var logHead: UInt64
    public var logBytes: UInt64
    public var diskFreeBytes: UInt64?
    public var diskTotalBytes: UInt64?
    public var diskWarning: Bool?
    public var lastScrubMs: Int64?
    public var scrubCorruptCount: UInt64?
    /// Long-polls currently parked on the server; omitted by older servers.
    public var waitingPolls: UInt64?
    /// Server liveness: true = live, false = degraded; omitted by older servers.
    public var healthLive: Bool?
    /// Operator counters (`ops`); omitted by older servers.
    public var ops: ServerOpsStats?
    /// Server-side vault quota in bytes; omitted when the server sets no quota.
    public var quotaBytes: UInt64?
    /// Bytes used against `quotaBytes`; omitted when the server sets no quota.
    public var usedBytes: UInt64?
    /// Last successful sync as Unix milliseconds; omitted by older helpers.
    public var lastSyncAtMs: Int64?

    public init(
        protocol: UInt32 = 1, serverVersion: String = "", vaultInitialized: Bool = true, blobCount: UInt64 = 0,
        blobBytes: UInt64 = 0, logHead: UInt64 = 0, logBytes: UInt64 = 0, diskFreeBytes: UInt64? = nil,
        diskTotalBytes: UInt64? = nil, diskWarning: Bool? = nil, lastScrubMs: Int64? = nil,
        scrubCorruptCount: UInt64? = nil, waitingPolls: UInt64? = nil, healthLive: Bool? = nil,
        ops: ServerOpsStats? = nil, quotaBytes: UInt64? = nil, usedBytes: UInt64? = nil, lastSyncAtMs: Int64? = nil
    ) {
        self.quotaBytes = quotaBytes
        self.usedBytes = usedBytes
        self.lastSyncAtMs = lastSyncAtMs
        self.waitingPolls = waitingPolls
        self.healthLive = healthLive
        self.ops = ops
        self.protocol = `protocol`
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
    }

    /// Time of the last integrity scrub, when the server reported one.
    public var lastScrub: Date? {
        guard let ms = lastScrubMs, ms > 0 else { return nil }
        return Date(timeIntervalSince1970: Double(ms) / 1000)
    }

    /// 0...1 used fraction of the server disk, when both numbers are known.
    public var diskUsedFraction: Double? {
        guard let total = diskTotalBytes, total > 0, let free = diskFreeBytes else { return nil }
        return min(1, max(0, Double(total &- min(free, total)) / Double(total)))
    }

    /// 0...1 used fraction of the server quota, when the server reports one.
    public var quotaUsedFraction: Double? {
        guard let quota = quotaBytes, quota > 0 else { return nil }
        return min(1, max(0, Double(usedBytes ?? 0) / Double(quota)))
    }

    enum CodingKeys: String, CodingKey {
        case `protocol`
        case serverVersion = "server_version"
        case vaultInitialized = "vault_initialized"
        case blobCount = "blob_count"
        case blobBytes = "blob_bytes"
        case logHead = "log_head"
        case logBytes = "log_bytes"
        case diskFreeBytes = "disk_free_bytes"
        case diskTotalBytes = "disk_total_bytes"
        case diskWarning = "disk_warning"
        case lastScrubMs = "last_scrub_ms"
        case scrubCorruptCount = "scrub_corrupt_count"
        case waitingPolls = "waiting_polls"
        case healthLive = "health_live"
        case ops
        case quotaBytes = "quota_bytes"
        case usedBytes = "used_bytes"
        case lastSyncAtMs = "last_sync_at_ms"
    }

    public init(from decoder: any Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        if let n = try? c.decode(UInt32.self, forKey: .protocol) {
            self.protocol = n
        } else if c.contains(.protocol) {
            let raw = try c.decodeLooseString(forKey: .protocol)
            self.protocol = UInt32(raw.trimmingCharacters(in: .whitespaces)) ?? 0
        } else {
            self.protocol = 0
        }
        serverVersion = (try? c.decodeLooseString(forKey: .serverVersion)) ?? ""
        vaultInitialized = try c.decodeIfPresent(Bool.self, forKey: .vaultInitialized) ?? false
        blobCount = try c.decodeIfPresent(UInt64.self, forKey: .blobCount) ?? 0
        blobBytes = try c.decodeIfPresent(UInt64.self, forKey: .blobBytes) ?? 0
        logHead = try c.decodeIfPresent(UInt64.self, forKey: .logHead) ?? 0
        logBytes = try c.decodeIfPresent(UInt64.self, forKey: .logBytes) ?? 0
        diskFreeBytes = try c.decodeIfPresent(UInt64.self, forKey: .diskFreeBytes)
        diskTotalBytes = try c.decodeIfPresent(UInt64.self, forKey: .diskTotalBytes)
        diskWarning = try c.decodeIfPresent(Bool.self, forKey: .diskWarning)
        lastScrubMs = try c.decodeIfPresent(Int64.self, forKey: .lastScrubMs)
        scrubCorruptCount = try c.decodeIfPresent(UInt64.self, forKey: .scrubCorruptCount)
        // Newer, optional health fields: a malformed value never fails the whole reply.
        waitingPolls = (try? c.decodeIfPresent(UInt64.self, forKey: .waitingPolls)) ?? nil
        healthLive = (try? c.decodeIfPresent(Bool.self, forKey: .healthLive)) ?? nil
        ops = (try? c.decodeIfPresent(ServerOpsStats.self, forKey: .ops)) ?? nil
        quotaBytes = (try? c.decodeIfPresent(UInt64.self, forKey: .quotaBytes)) ?? nil
        usedBytes = (try? c.decodeIfPresent(UInt64.self, forKey: .usedBytes)) ?? nil
        lastSyncAtMs = (try? c.decodeIfPresent(Int64.self, forKey: .lastSyncAtMs)) ?? nil
    }
}

/// Operator counters of `server_stats.ops`. Missing fields default so a partial object still decodes.
public struct ServerOpsStats: Sendable, Codable, Hashable {
    public var schema: UInt32
    public var activeUploads: UInt64
    public var uploadLimit: UInt64?
    public var rateRejectionsTotal: UInt64
    public var uploadRejectionsTotal: UInt64
    public var auditDroppedTotal: UInt64
    /// e.g. `ok`, `warning`, `critical`, `unknown`.
    public var diskState: String
    public var diskAvailableBytes: UInt64?
    public var diskWarningBytes: UInt64
    public var diskSampleAgeS: UInt64?
    public var scrubEnabled: Bool

    public init(
        schema: UInt32 = 1, activeUploads: UInt64 = 0, uploadLimit: UInt64? = nil, rateRejectionsTotal: UInt64 = 0,
        uploadRejectionsTotal: UInt64 = 0, auditDroppedTotal: UInt64 = 0, diskState: String = "unknown",
        diskAvailableBytes: UInt64? = nil, diskWarningBytes: UInt64 = 0, diskSampleAgeS: UInt64? = nil,
        scrubEnabled: Bool = false
    ) {
        self.schema = schema
        self.activeUploads = activeUploads
        self.uploadLimit = uploadLimit
        self.rateRejectionsTotal = rateRejectionsTotal
        self.uploadRejectionsTotal = uploadRejectionsTotal
        self.auditDroppedTotal = auditDroppedTotal
        self.diskState = diskState
        self.diskAvailableBytes = diskAvailableBytes
        self.diskWarningBytes = diskWarningBytes
        self.diskSampleAgeS = diskSampleAgeS
        self.scrubEnabled = scrubEnabled
    }

    /// The disk state is anything but healthy.
    public var diskNeedsAttention: Bool { diskState != "ok" && diskState != "unknown" }

    enum CodingKeys: String, CodingKey {
        case schema
        case activeUploads = "active_uploads"
        case uploadLimit = "upload_limit"
        case rateRejectionsTotal = "rate_rejections_total"
        case uploadRejectionsTotal = "upload_rejections_total"
        case auditDroppedTotal = "audit_dropped_total"
        case diskState = "disk_state"
        case diskAvailableBytes = "disk_available_bytes"
        case diskWarningBytes = "disk_warning_bytes"
        case diskSampleAgeS = "disk_sample_age_s"
        case scrubEnabled = "scrub_enabled"
    }

    public init(from decoder: any Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        schema = try c.decodeIfPresent(UInt32.self, forKey: .schema) ?? 0
        activeUploads = try c.decodeIfPresent(UInt64.self, forKey: .activeUploads) ?? 0
        uploadLimit = try c.decodeIfPresent(UInt64.self, forKey: .uploadLimit)
        rateRejectionsTotal = try c.decodeIfPresent(UInt64.self, forKey: .rateRejectionsTotal) ?? 0
        uploadRejectionsTotal = try c.decodeIfPresent(UInt64.self, forKey: .uploadRejectionsTotal) ?? 0
        auditDroppedTotal = try c.decodeIfPresent(UInt64.self, forKey: .auditDroppedTotal) ?? 0
        diskState = try c.decodeIfPresent(String.self, forKey: .diskState) ?? "unknown"
        diskAvailableBytes = try c.decodeIfPresent(UInt64.self, forKey: .diskAvailableBytes)
        diskWarningBytes = try c.decodeIfPresent(UInt64.self, forKey: .diskWarningBytes) ?? 0
        diskSampleAgeS = try c.decodeIfPresent(UInt64.self, forKey: .diskSampleAgeS)
        scrubEnabled = try c.decodeIfPresent(Bool.self, forKey: .scrubEnabled) ?? false
    }
}

/// Result of `set_transfer_limits`: the limits now enforced by the helper (0 = unlimited).
public struct TransferLimits: Sendable, Codable, Hashable {
    public var maxUploadBps: UInt64
    public var maxDownloadBps: UInt64

    public init(maxUploadBps: UInt64, maxDownloadBps: UInt64) {
        self.maxUploadBps = maxUploadBps
        self.maxDownloadBps = maxDownloadBps
    }

    enum CodingKeys: String, CodingKey {
        case maxUploadBps = "max_upload_bps"
        case maxDownloadBps = "max_download_bps"
    }
}

// MARK: - Device pairing & registry

/// QR payload of `create_device_pairing`: a scannable `modules` grid (`width x width`, row-major).
public struct DevicePairingQr: Sendable, Codable, Hashable {
    /// `ssync://pair?u=…&c=…` link encoded by the QR.
    public var uri: String
    public var pairingID: String
    public var pairingCode: String
    public var expiresAtMs: Int64
    /// `rw` or `ro`.
    public var role: String
    /// Side length of the `modules` grid in modules.
    public var width: UInt32
    /// `width * width` booleans, row-major; `true` = dark module.
    public var modules: [Bool]

    enum CodingKeys: String, CodingKey {
        case uri
        case pairingID = "pairing_id"
        case pairingCode = "pairing_code"
        case expiresAtMs = "expires_at_ms"
        case role, width, modules
    }

    public init(
        uri: String, pairingID: String, pairingCode: String, expiresAtMs: Int64, role: String,
        width: UInt32, modules: [Bool]
    ) {
        self.uri = uri
        self.pairingID = pairingID
        self.pairingCode = pairingCode
        self.expiresAtMs = expiresAtMs
        self.role = role
        self.width = width
        self.modules = modules
    }

    public var expiresAt: Date? {
        expiresAtMs > 0 ? Date(timeIntervalSince1970: Double(expiresAtMs) / 1000) : nil
    }
}

/// One entry of `list_devices` (device registry wire contract).
public struct PairedDevice: Sendable, Codable, Hashable, Identifiable {
    public var deviceID: String
    public var name: String
    /// `rw` or `ro`.
    public var role: String
    public var createdAtMs: UInt64?
    public var lastSyncAtMs: UInt64?
    public var isCurrent: Bool
    public var revocable: Bool

    enum CodingKeys: String, CodingKey {
        case deviceID = "device_id"
        case name, role
        case createdAtMs = "created_at_ms"
        case lastSyncAtMs = "last_sync_at_ms"
        case isCurrent = "is_current"
        case revocable
    }

    public init(
        deviceID: String, name: String, role: String, createdAtMs: UInt64? = nil,
        lastSyncAtMs: UInt64? = nil, isCurrent: Bool = false, revocable: Bool = false
    ) {
        self.deviceID = deviceID
        self.name = name
        self.role = role
        self.createdAtMs = createdAtMs
        self.lastSyncAtMs = lastSyncAtMs
        self.isCurrent = isCurrent
        self.revocable = revocable
    }

    public var id: String { deviceID }

    public var lastSync: Date? {
        guard let ms = lastSyncAtMs, ms > 0 else { return nil }
        return Date(timeIntervalSince1970: Double(ms) / 1000)
    }
}

/// Result of `list_devices`.
public struct DeviceListResult: Sendable, Codable, Hashable {
    public var devices: [PairedDevice]

    public init(devices: [PairedDevice]) {
        self.devices = devices
    }
}

/// Result of `join_with_pairing_uri` (the claim reply; the token never leaves the helper).
public struct JoinPairingResult: Sendable, Codable, Hashable {
    public var serverUrl: String
    public var deviceID: String
    public var deviceName: String
    public var role: String
    public var createdAtMs: UInt64

    enum CodingKeys: String, CodingKey {
        case serverUrl = "server_url"
        case deviceID = "device_id"
        case deviceName = "device_name"
        case role
        case createdAtMs = "created_at_ms"
    }

    public init(serverUrl: String, deviceID: String, deviceName: String, role: String, createdAtMs: UInt64) {
        self.serverUrl = serverUrl
        self.deviceID = deviceID
        self.deviceName = deviceName
        self.role = role
        self.createdAtMs = createdAtMs
    }
}

// MARK: - Configured sync folders

/// One configured sync folder pair (`store.db` `sync_folders` row).
public struct SyncFolderInfo: Sendable, Codable, Hashable, Identifiable {
    public var id: String
    public var localPath: String
    public var remotePath: String
    public var twoWay: Bool
    public var intervalSecs: UInt64
    public var enabled: Bool
    public var lastSyncAtMs: Int64?
    public var lastStatus: String?
    public var lastError: String?

    enum CodingKeys: String, CodingKey {
        case id
        case localPath = "local_path"
        case remotePath = "remote_path"
        case twoWay = "two_way"
        case intervalSecs = "interval_secs"
        case enabled
        case lastSyncAtMs = "last_sync_at_ms"
        case lastStatus = "last_status"
        case lastError = "last_error"
    }

    public init(
        id: String, localPath: String, remotePath: String, twoWay: Bool, intervalSecs: UInt64,
        enabled: Bool, lastSyncAtMs: Int64? = nil, lastStatus: String? = nil, lastError: String? = nil
    ) {
        self.id = id
        self.localPath = localPath
        self.remotePath = remotePath
        self.twoWay = twoWay
        self.intervalSecs = intervalSecs
        self.enabled = enabled
        self.lastSyncAtMs = lastSyncAtMs
        self.lastStatus = lastStatus
        self.lastError = lastError
    }

    public var lastSync: Date? {
        guard let ms = lastSyncAtMs, ms > 0 else { return nil }
        return Date(timeIntervalSince1970: Double(ms) / 1000)
    }
}

/// Result of `list_sync_folders`.
public struct SyncFolderListResult: Sendable, Codable, Hashable {
    public var folders: [SyncFolderInfo]

    public init(folders: [SyncFolderInfo]) {
        self.folders = folders
    }
}

/// Result of `run_sync_folder`.
public struct SyncFolderRunResult: Sendable, Codable, Hashable {
    public var uploadedAdded: UInt64
    public var uploadedEdited: UInt64
    public var downloadedAdded: UInt64
    public var downloadedEdited: UInt64
    public var localDeleted: UInt64
    public var remoteTrashed: UInt64
    public var conflictsPreserved: UInt64
    public var unchanged: UInt64

    enum CodingKeys: String, CodingKey {
        case uploadedAdded = "uploaded_added"
        case uploadedEdited = "uploaded_edited"
        case downloadedAdded = "downloaded_added"
        case downloadedEdited = "downloaded_edited"
        case localDeleted = "local_deleted"
        case remoteTrashed = "remote_trashed"
        case conflictsPreserved = "conflicts_preserved"
        case unchanged
    }

    public init(
        uploadedAdded: UInt64 = 0, uploadedEdited: UInt64 = 0, downloadedAdded: UInt64 = 0,
        downloadedEdited: UInt64 = 0, localDeleted: UInt64 = 0, remoteTrashed: UInt64 = 0,
        conflictsPreserved: UInt64 = 0, unchanged: UInt64 = 0
    ) {
        self.uploadedAdded = uploadedAdded
        self.uploadedEdited = uploadedEdited
        self.downloadedAdded = downloadedAdded
        self.downloadedEdited = downloadedEdited
        self.localDeleted = localDeleted
        self.remoteTrashed = remoteTrashed
        self.conflictsPreserved = conflictsPreserved
        self.unchanged = unchanged
    }
}
