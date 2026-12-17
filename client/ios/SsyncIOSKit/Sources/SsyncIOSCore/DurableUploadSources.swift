// Host-owned source association for the durable upload queue (CLIENT_API §7.1).
//
// "The host must keep its own source association for each job ID; the queue never stores
// a source path or platform handle." Core keeps the encrypted rows; this registry maps a
// job id back to the pinned descriptor the user selected, and revalidates the file's
// identity on *every* open so a swapped or edited file never continues another file's journal.
//
// Scope: the association lives for the unlocked session that created it. The descriptors
// are released on lock (the queue is wiped on lock, as before); durable rows that outlive
// the process are restored by `TransferManager` as paused and need the source selected again.
import Foundation
import Darwin

/// One job's association: the pinned descriptor plus the request it was enqueued with.
struct DurableSourceAssociation: @unchecked Sendable {
    let pin: PinnedUploadSource
    let request: UploadRequest
}

/// Thread-safe registry invoked from inside the blocking driver call (never on the main actor).
public final class DurableUploadSources: VaultTransferSources, @unchecked Sendable {
    // @unchecked: `lock` guards `associations`.
    private let lock = NSLock()
    private var associations: [UInt64: DurableSourceAssociation] = [:]

    public init() {}

    public var count: Int { lock.withLock { associations.count } }
    public var jobIDs: [UInt64] { lock.withLock { Array(associations.keys) } }
    public func contains(job: UInt64) -> Bool { lock.withLock { associations[job] != nil } }

    /// Associates a job with the exact descriptor the preflight reviewed for that request.
    public func register(job: UInt64, pin: PinnedUploadSource, request: UploadRequest) {
        lock.withLock { associations[job] = DurableSourceAssociation(pin: pin, request: request) }
    }

    public func remove(job: UInt64) { lock.withLock { associations[job] = nil } }
    public func removeAll() { lock.withLock { associations.removeAll() } }

    /// Rebinds a job to its source. Fails closed (only this job fails in Core) when the file's
    /// identity or size differ from the enqueued request, or the descriptor was revoked. An
    /// mtime of 0 omits the request timestamp comparison and weakens Core's dedup key:
    /// same parent/name/size/policy requests can reuse a job even for different file versions.
    /// It is NOT permission to resume different bytes. FileHandleByteSource still verifies
    /// the full pinned FileVersion (including timestamps) on every read in this session;
    /// RealVaultClient requires the authenticated persistent identity receipt on re-selection.
    /// Missing/mismatched receipts fail closed, including after process restart.
    public func open(job: UInt64) throws -> any VaultByteSource {
        guard let association = lock.withLock({ associations[job] }) else { throw SsyncClientError.missingFile }
        return try Self.verify(pin: association.pin, request: association.request)
    }

    static func verify(pin: PinnedUploadSource, request: UploadRequest) throws -> FileHandleByteSource {
        let source = try FileHandleByteSource(pinned: pin)
        guard pin.size == request.size, request.mtimeMs == 0 || pin.version.mtimeMs == request.mtimeMs else {
            throw SsyncClientError.io
        }
        return source
    }
}
