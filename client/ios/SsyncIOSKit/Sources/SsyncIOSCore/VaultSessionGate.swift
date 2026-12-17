import Foundation

/// Capability for precisely one authenticated session. Can also be checked on a blocking
/// reader/FFI worker; closing never waits for that worker to finish a read.
public final class SessionLease: @unchecked Sendable {
    private let mutex = NSLock()
    private var valid = true
    private var workers = 0
    private var waiters: [CheckedContinuation<Void, Never>] = []
    @TaskLocal static var performing: SessionLease?
    public let ownerID: UUID
    public let epoch: UInt64
    fileprivate init(ownerID: UUID, epoch: UInt64) { self.ownerID = ownerID; self.epoch = epoch }

    /// Keep the original capability across suspensions, including the hop to the FFI queue.
    @MainActor public func call<T: Sendable>(_ operation: @MainActor () async throws -> T) async throws -> T {
        try check()
        let result = try await Self.$performing.withValue(self) { try await operation() }
        try check(); return result
    }

    func beginNative() throws {
        try mutex.withLock { guard valid else { throw SsyncClientError.locked }; workers += 1 }
    }
    func endNative() {
        mutex.withLock {
            workers -= 1
            if workers == 0 { waiters.forEach { $0.resume() }; waiters.removeAll() }
        }
    }
    /// Registered (admitted, not yet finished) `.joinLocal` workers of this lease.
    internal var nativeWorkers: Int { mutex.withLock { workers } }
    func drainNative() async {
        await withCheckedContinuation { continuation in
            mutex.withLock { if workers == 0 { continuation.resume() } else { waiters.append(continuation) } }
        }
    }
    public var isValid: Bool { mutex.withLock { valid } }
    public func check() throws { guard isValid else { throw SsyncClientError.locked } }
    public func check(ownerID: UUID) throws {
        guard ownerID == self.ownerID else { throw SsyncClientError.locked }
        try check()
    }
    fileprivate func revoke() { mutex.withLock { valid = false } }
}

@MainActor @Observable
public final class VaultSessionGate {
    public let ownerID = UUID()
    // The last reference may be released off the main actor. Revoke synchronously,
    // without scheduling a main-actor task that could run after the next open.
    private final class Lifetime: @unchecked Sendable {
        let lock = NSLock()
        var revision: UInt64 = 0
        var lease: SessionLease?
        func retire() { lock.withLock { lease?.revoke(); lease = nil } }
    }
    private let lifetime = Lifetime()
    deinit { lifetime.retire() }
    public private(set) var lease: SessionLease?
    public private(set) var generation: UInt64 = 0
    public nonisolated var currentContentRevision: UInt64 { lifetime.lock.withLock { lifetime.revision } }
    public var contentRevision: UInt64 {
        access(keyPath: \.contentRevision)
        return currentContentRevision
    }

    func open() {
        precondition(lease == nil)
        let fresh = SessionLease(ownerID: ownerID, epoch: generation)
        lifetime.lock.withLock { lifetime.lease = fresh }; lease = fresh
    }
    func close() {
        lifetime.retire(); lease = nil; generation += 1
        invalidateContent()
    }
    func invalidateContent() {
        withMutation(keyPath: \.contentRevision) { lifetime.lock.withLock { lifetime.revision += 1 } }
    }
    public func acquire() throws -> SessionLease {
        guard let lease else { throw SsyncClientError.locked }; return lease
    }
}
