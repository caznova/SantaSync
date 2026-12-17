import Foundation
import SsyncBindings

/// Admission belongs inside the blocking worker: an actor-side check cannot revoke a
/// job that's already queued. Keep the normal session drain and binding error mapping.
protocol NativeDownloadClient: VaultClient {
    var downloadWorker: BlockingIO { get }
    func nativeReserve(_ bytes: UInt64) throws
    func nativeEvict(_ bytes: UInt64) throws -> UInt64
    func nativePinStep(_ bytes: UInt64) throws -> PinProgress
}

extension RealVaultClient: NativeDownloadClient {
    var downloadWorker: BlockingIO { .transfer }
    func nativeReserve(_ bytes: UInt64) throws { try vault.setSpaceReserve(bytes: bytes) }
    func nativeEvict(_ bytes: UInt64) throws -> UInt64 { try vault.evictCache(bytesToFree: bytes) }
    func nativePinStep(_ bytes: UInt64) throws -> PinProgress { PinProgress(try vault.pinDownloadStep(maxBytes: bytes)) }
}

private extension NativeDownloadClient {
    func admitted<T: Sendable>(lease: SessionLease, on lane: BlockingIO? = nil, check: @escaping @Sendable () throws -> Void = {},
                               body: @escaping @Sendable () throws -> T) async throws -> T {
        try await (lane ?? downloadWorker).run {
            try lease.beginNative(); defer { lease.endNative() }
            try check()
            do { return try body() } catch let error as SsyncBindings.SsyncError { throw SsyncClientError(error) }
        }
    }
}

final class PinPolicyPermit: @unchecked Sendable {
    enum Denied: Error { case wifiRequired }
    private let lock = NSLock()
    private var stopped = false
    private var wifiBlocked = false
    private let preferences: AppPreferences
    private let monitor: any NetworkPathMonitor

    init(_ preferences: AppPreferences, _ monitor: any NetworkPathMonitor) {
        self.preferences = preferences; self.monitor = monitor
    }
    func stop() { lock.withLock { stopped = true } }
    func policyDidChange() {
        lock.withLock { if preferences.wifiOnlyPins && !monitor.isWiFi { wifiBlocked = true } }
    }
    func check() throws {
        try lock.withLock {
            guard !stopped else { throw CancellationError() }
            // Latch a blocked run, and sample the live path/settings again at dispatch.
            if preferences.wifiOnlyPins && !monitor.isWiFi { wifiBlocked = true }
            if wifiBlocked { throw Denied.wifiRequired }
        }
    }
}

private struct SupersededReserve: Error {}
private final class ReserveRevision: @unchecked Sendable {
    private let lock = NSLock()
    private let setterLock = NSLock() // worker-only; changing Settings never waits on FFI
    private var revision: UInt64 = 0
    func apply(_ expected: UInt64, _ body: () throws -> Void) throws {
        try setterLock.withLock { try check(expected); try body() }
    }
    func advance() -> UInt64 { lock.withLock { revision += 1; return revision } }
    func check(_ expected: UInt64) throws {
        try lock.withLock { if expected != revision { throw SupersededReserve() } }
    }
}

/// One writer per live lease. A setter that hasn't started is supersedable;
/// a setter already inside FFI completes before a newer setter enters.
@MainActor private final class ReserveCoordinator {
    static let sessions = NSMapTable<SessionLease, ReserveCoordinator>.weakToStrongObjects()
    static func shared(_ lease: SessionLease) -> ReserveCoordinator {
        if let existing = sessions.object(forKey: lease) { return existing }
        let coordinator = ReserveCoordinator(); sessions.setObject(coordinator, forKey: lease); return coordinator
    }
    let clock = ReserveRevision()
    private var revision: UInt64 = 0
    private var bytes: UInt64?
    private var pending: Task<Void, Error>?

    func apply(_ vault: VaultViewModel, _ lease: SessionLease, force: Bool) async throws -> (UInt64, UInt64) {
        try lease.check()
        let requested = vault.preferences.spaceReserveBytes
        if bytes != requested || (force && pending == nil) {
            let previous = pending, version = clock.advance(), client = vault.client
            revision = version; bytes = requested
            pending = Task { [clock] in
                if let native = client as? any NativeDownloadClient {
                    try await native.admitted(lease: lease, on: native is RealVaultClient ? .control : nil) {
                        try clock.apply(version) { try lease.check(); try native.nativeReserve(requested) }
                    }
                } else {
                    // Ordinary async clients have no worker hook: serialize through completion.
                    _ = await previous?.result
                    try await lease.call { try clock.check(version); try await client.setSpaceReserve(bytes: requested) }
                }
            }
        }
        while let task = pending {
            let version = revision, result = await task.result
            guard version == revision else { continue }
            pending = nil
            do { try result.get() } catch { bytes = nil; throw error }
        }
        try lease.check()
        guard let bytes else { throw SsyncClientError.io }
        return (revision, bytes)
    }
}

public enum DownloadGuard {
    public static let pinDownloadStepBytes: UInt64 = 32 << 20
    public static let evictSlackBytes: UInt64 = 16 << 20
    public typealias VolumeSpace = @Sendable (URL) throws -> UInt64

    public static func availableSpace(at directory: URL) throws -> UInt64 {
        guard let free = try directory.resourceValues(forKeys: [.volumeAvailableCapacityKey]).volumeAvailableCapacity,
              free >= 0 else { throw SsyncClientError.io }
        return UInt64(free)
    }
    public static func evictTarget(deficit: UInt64) -> UInt64 {
        min(deficit, UInt64.max - evictSlackBytes) + evictSlackBytes
    }
    public static func isAllowed(wifiOnlyPins: Bool, monitor: any NetworkPathMonitor) -> Bool { !wifiOnlyPins || monitor.isWiFi }

    @MainActor static func applyReserve(_ vault: VaultViewModel, _ lease: SessionLease) async throws {
        _ = try await ReserveCoordinator.shared(lease).apply(vault, lease, force: true)
    }
    @MainActor public static func run<T: Sendable>(vault: VaultViewModel, lease: SessionLease,
        checkPolicy: @MainActor () throws -> Void = {},
        operation: @MainActor () async throws -> T) async throws -> T {
        try await run(vault, lease, permit: nil, checkPolicy: checkPolicy) { check in try check(); return try await operation() }
    }
    @MainActor static func pinStep(_ vault: VaultViewModel, _ lease: SessionLease, permit: PinPolicyPermit) async throws -> PinProgress {
        try await run(vault, lease, permit: permit, checkPolicy: permit.check) { check in
            if let real = vault.client as? RealVaultClient { return try await real.checkedPinStep(maxBytes: pinDownloadStepBytes, check: check) }
            if let native = vault.client as? any NativeDownloadClient {
                return try await native.admitted(lease: lease, check: check) { try native.nativePinStep(pinDownloadStepBytes) }
            }
            try check(); return try await vault.client.pinDownloadStep(maxBytes: pinDownloadStepBytes)
        }
    }
    @MainActor private static func run<T: Sendable>(_ vault: VaultViewModel, _ lease: SessionLease,
        permit: PinPolicyPermit?, checkPolicy: @MainActor () throws -> Void,
        operation: @MainActor (@escaping @Sendable () throws -> Void) async throws -> T) async throws -> T {
        try lease.check(ownerID: vault.gate.ownerID)
        let coordinator = ReserveCoordinator.shared(lease)
        var evicted = false
        while true {
            try checkPolicy()
            let (version, _) = try await coordinator.apply(vault, lease, force: false)
            try checkPolicy()
            do {
                return try await lease.call {
                    try await operation { [clock = coordinator.clock] in try clock.check(version); try permit?.check() }
                }
            } catch is SupersededReserve { continue }
            catch SsyncClientError.noSpace where !evicted {
                try await evict(vault, lease, coordinator, permit, checkPolicy)
                evicted = true
            }
        }
    }

    @MainActor private static func evict(_ vault: VaultViewModel, _ lease: SessionLease,
        _ coordinator: ReserveCoordinator, _ permit: PinPolicyPermit?, _ checkPolicy: @MainActor () throws -> Void) async throws {
        while true {
            try checkPolicy()
            let (revision, reserve) = try await coordinator.apply(vault, lease, force: false)
            let free = try await vault.cacheFreeBytes()
            try lease.check(); try checkPolicy()
            let target = evictTarget(deficit: reserve > free ? reserve - free : 0)
            let check: @Sendable () throws -> Void = { [clock = coordinator.clock] in
                try clock.check(revision); try permit?.check()
            }
            do {
                _ = try await lease.call {
                    if let native = vault.client as? any NativeDownloadClient {
                        return try await native.admitted(lease: lease, check: check) { try native.nativeEvict(target) }
                    }
                    try check(); return try await vault.client.evictCache(bytesToFree: target)
                }
                return
            } catch is SupersededReserve { continue } // re-measure, never evict on a stale probe
        }
    }
}
