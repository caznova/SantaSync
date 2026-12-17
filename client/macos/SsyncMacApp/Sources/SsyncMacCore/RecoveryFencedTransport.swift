import Foundation
import Synchronization

/// Keeps the helper and its in-memory stage alive after an unconfirmed automatic lock, while
/// denying every ordinary operation until authentication or an acknowledged lock.
public final class RecoveryFencedTransport: DaemonTransport, @unchecked Sendable {
    private let base: any DaemonTransport
    private let fenced = Mutex(false)

    public init(base: any DaemonTransport) { self.base = base }

    public func setRecoveryFence(_ enabled: Bool) { fenced.withLock { $0 = enabled } }

    public func start() async throws { try await base.start() }
    public func setEventHandler(_ handler: @escaping @Sendable (DaemonEvent) -> Void) {
        base.setEventHandler(handler)
    }
    public func setTerminationHandler(_ handler: @escaping @Sendable (String) -> Void) {
        base.setTerminationHandler(handler)
    }

    public func send(_ request: DaemonRequest) async throws -> Data {
        let isRecoveryRequest: Bool
        switch request {
        case .status, .lock, .unlockPassword, .unlockRecoveryKey, .unlockSessionKey:
            isRecoveryRequest = true
        default:
            isRecoveryRequest = false
        }
        if fenced.withLock({ $0 }) && !isRecoveryRequest {
            throw DaemonError(
                code: .unauthorized,
                message: "Authenticate to recover the pending vault lock before continuing.")
        }
        return try await base.send(request)
    }

    /// Terminating the helper would destroy its only copy of a dirty stage, so stop is refused while fenced.
    public func stop() {
        guard !fenced.withLock({ $0 }) else { return }
        base.stop()
    }

    public func switchInstanceSlot(_ slotID: String) async throws {
        if fenced.withLock({ $0 }) {
            throw DaemonError(
                code: .unauthorized,
                message: "Authenticate to recover the pending vault lock before switching vault instances."
            )
        }
        try await base.switchInstanceSlot(slotID)
    }
}
