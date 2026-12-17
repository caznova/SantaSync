import Darwin
import Foundation

/// Blocking workers are bounded independently of the cooperative executor. Cleanup has a
/// separate lane so a suspended provider read cannot hold an unlinked partial hostage.
final class BlockingIO: Sendable {
    static let shared = BlockingIO("file", width: 4)
    static let images = BlockingIO("image", width: 1)
    static let session = BlockingIO("session", width: 1)
    static let query = BlockingIO("query", width: 2)
    static let transfer = BlockingIO("transfer", width: 4)
    static let lifecycle = BlockingIO("lifecycle", width: 2)
    static let probe = BlockingIO("probe", width: 2)
    static let stats = BlockingIO("stats", width: 2)
    static let poll = BlockingIO("poll", width: 4)
    static let cleanup = BlockingIO("cleanup", width: 4)
    static let prompt = BlockingIO("biometry", width: 2)
    static let keychain = BlockingIO("keychain", width: 4)
    // Durable deny must never queue behind a blocked SecItemAdd/Delete or provider.
    static let marks = BlockingIO("revocation-mark", width: 1)
    static let control = BlockingIO("control", width: 2)
    private static let disposal = BlockingIO("close", width: 1)
    private let queue: OperationQueue

    /// Dropping a retry descriptor or source on the UI actor must not wait for a
    /// provider's last close. Never queue these closes ahead of urgent partial unlinks.
    static func dispose(fd: Int32) {
        if let current = OperationQueue.current,
           current === shared.queue || current === images.queue || current === cleanup.queue {
            Darwin.close(fd)
        } else { disposal.queue.addOperation { Darwin.close(fd) } }
    }

    init(_ name: String, width: Int, queue: OperationQueue = OperationQueue()) {
        self.queue = queue; queue.name = "io.acaz.ssync.ios." + name
        queue.maxConcurrentOperationCount = width; queue.qualityOfService = .userInitiated
    }
    private final class Cancellation: @unchecked Sendable {
        private let lock = NSLock()
        private var cancelled = false
        private var pending: (@Sendable (Bool) -> Void)?
        func install(_ job: @escaping @Sendable (Bool) -> Void) {
            let reject = lock.withLock { if cancelled { return true }; pending = job; return false }
            if reject { job(false) }
        }
        func take(run: Bool) {
            let job = lock.withLock {
                if !run { cancelled = true }
                defer { pending = nil }; return pending
            }
            job?(run)
        }
    }

    /// A cancelled join may stop waiting for configure, but the worker (and its native
    /// mutation fence) must survive until configureSecret actually returns.
    private final class Reply<T: Sendable>: @unchecked Sendable {
        private let lock = NSLock()
        private var waiter: CheckedContinuation<T, Error>?
        private var cancelled = false
        func install(_ continuation: CheckedContinuation<T, Error>) -> Bool {
            lock.withLock {
                if cancelled { continuation.resume(throwing: CancellationError()); return false }
                waiter = continuation; return true
            }
        }
        func cancel() {
            lock.withLock { cancelled = true; waiter?.resume(throwing: CancellationError()); waiter = nil }
        }
        var isPending: Bool { lock.withLock { waiter != nil } }
        func finish(_ result: Result<T, Error>, onAbandoned: (@Sendable (Result<T, Error>) -> Void)? = nil,
                    releaseFence: () -> Void = {}) {
            // Transfer ownership once, then do any blocking cleanup outside the reply lock.
            let recipient = lock.withLock { defer { waiter = nil }; return waiter }
            if recipient == nil { onAbandoned?(result) }
            releaseFence()
            recipient?.resume(with: result)
        }
    }
    /// Cancel only the caller's interest, not the owner of an admitted mutation.
    static func waitForResult(of task: Task<Bool, Never>) async -> Bool {
        let reply = Reply<Bool>()
        return (try? await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                guard reply.install(continuation) else { return }
                Task { reply.finish(.success(await task.value)) }
            }
        } onCancel: { reply.cancel() }) ?? false
    }

    /// Once admitted, the worker owns the fence through abandonment cleanup, even if the
    /// awaiting task has already returned. Release before publishing a non-abandoned reply
    /// so its recipient can immediately start the next lifecycle operation.
    func runFenced<T: Sendable>(admit: @escaping @Sendable () throws -> Void = {},
                                release: @escaping @Sendable () -> Void = {},
                                onAbandoned: (@Sendable (Result<T, Error>) -> Void)? = nil,
                                _ body: @escaping @Sendable () throws -> T) async throws -> T {
        let reply = Reply<T>(), lease = SessionLease.performing
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                guard reply.install(continuation) else { return }
                queue.addOperation {
                    guard reply.isPending else { return }
                    do { try admit() } catch { reply.finish(.failure(error)); return }
                    let result = Result { try SessionLease.$performing.withValue(lease, operation: body) }
                    reply.finish(result, onAbandoned: onAbandoned, releaseFence: release)
                }
            }
        } onCancel: { reply.cancel() }
    }

    func run<T: Sendable>(evenIfCancelled: Bool = false, _ body: @escaping @Sendable () throws -> T) async throws -> T {
        let lease = SessionLease.performing, flag = Cancellation()
        let operation = BlockOperation { flag.take(run: true) }
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                flag.install { run in
                    guard run else { continuation.resume(throwing: CancellationError()); return }
                    continuation.resume(with: Result { try SessionLease.$performing.withValue(lease, operation: body) })
                }
                queue.addOperation(operation)
            }
        } onCancel: {
            if !evenIfCancelled { flag.take(run: false); operation.cancel() }
        }
    }
}
