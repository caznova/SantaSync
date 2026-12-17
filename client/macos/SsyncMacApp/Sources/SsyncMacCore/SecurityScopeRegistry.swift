import Foundation

/// Keeps the sandbox's access to picked upload sources open while the helper may still read them.
///
/// The helper receives plain paths and reopens each one when a queued job runs, possibly much later
/// than the pick. A URL from `NSOpenPanel` or a drop carries a security scope only in a sandboxed
/// app; the scope lives in the URL object, not in its path, so the registry keeps the objects and
/// balances every `start` that returned `true` with exactly one `stop`. Outside a sandbox Foundation
/// reports every file URL as accessible, so the registry holds and releases each one the same way
/// (nothing more). Lock releases every scope; a job that becomes runnable in a later session must
/// have its source chosen again if the helper can no longer open it.
@MainActor
public final class SecurityScopeRegistry {
    public struct Lease: Hashable, Sendable {
        fileprivate let id: UUID
    }

    public struct RetainedSource: Sendable {
        public let path: String
        public let lease: Lease?
    }

    private struct Grant {
        let url: URL
        let path: String
        var jobID: UInt64?
    }

    private var grants: [Lease: Grant] = [:]
    private let start: (URL) -> Bool
    private let stop: (URL) -> Void

    public init(
        start: @escaping (URL) -> Bool = { $0.startAccessingSecurityScopedResource() },
        stop: @escaping (URL) -> Void = { $0.stopAccessingSecurityScopedResource() }
    ) {
        self.start = start
        self.stop = stop
    }

    /// Paths whose scope is held right now.
    public var retainedPaths: [String] { grants.values.map(\.path) }

    /// The path to hand the helper for `url`, with an opaque lease when `start` succeeds.
    /// Nil for anything but a file URL.
    public func retain(_ url: URL) -> RetainedSource? {
        guard url.isFileURL else { return nil }
        guard start(url) else { return RetainedSource(path: url.path, lease: nil) }
        let lease = Lease(id: UUID())
        grants[lease] = Grant(url: url, path: url.path, jobID: nil)
        return RetainedSource(path: url.path, lease: lease)
    }

    /// Binds a held lease to a confirmed helper job ID, releasing it if that job already holds a lease.
    public func bind(_ lease: Lease?, toJobID jobID: UInt64) {
        guard let lease, var grant = grants[lease] else { return }
        if grants.contains(where: { $0.key != lease && $0.value.jobID == jobID }) {
            grants.removeValue(forKey: lease)
            stop(grant.url)
            return
        }
        grant.jobID = jobID
        grants[lease] = grant
    }

    /// Releases only the specific opaque lease; an invalidated or nil lease is ignored.
    public func release(_ lease: Lease?) {
        guard let lease, let grant = grants.removeValue(forKey: lease) else { return }
        stop(grant.url)
    }

    /// Releases any lease bound to `jobID`.
    public func releaseJob(_ jobID: UInt64) {
        let matching = grants.filter { $0.value.jobID == jobID }.map(\.key)
        for lease in matching {
            if let grant = grants.removeValue(forKey: lease) {
                stop(grant.url)
            }
        }
    }

    /// Releases bound leases whose job IDs are no longer active (e.g. completed or removed).
    public func releaseJobsNotIn(_ activeJobIDs: Set<UInt64>) {
        let stale = grants.filter {
            guard let jobID = $0.value.jobID else { return false }
            return !activeJobIDs.contains(jobID)
        }.map(\.key)
        for lease in stale {
            if let grant = grants.removeValue(forKey: lease) {
                stop(grant.url)
            }
        }
    }

    /// Releases every held scope (lock, reset, the helper exiting) and invalidates all outstanding leases.
    public func releaseAll() {
        let held = Array(grants.values)
        grants.removeAll()
        for grant in held { stop(grant.url) }
    }
}
