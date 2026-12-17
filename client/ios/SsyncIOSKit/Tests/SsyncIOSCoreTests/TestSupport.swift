import Foundation
import Testing
@testable import SsyncIOSCore
import SsyncIOSFake

final class TempDirectory: Sendable {
    let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
    init() throws { try FileManager.default.createDirectory(at: url, withIntermediateDirectories: false) }
    deinit { try? FileManager.default.removeItem(at: url) }
    func privateExportPartial() throws -> URL {
        let fm = FileManager.default
        let stages = try fm.contentsOfDirectory(at: url, includingPropertiesForKeys: nil).filter { $0.lastPathComponent.hasPrefix(".ssync-export-") }
        try #require(stages.count == 1)
        let mode = try #require(try fm.attributesOfItem(atPath: stages[0].path)[.posixPermissions] as? NSNumber)
        #expect(mode.intValue == 0o700)
        let partials = try fm.contentsOfDirectory(at: stages[0], includingPropertiesForKeys: nil)
        try #require(partials.count == 1); return partials[0]
    }
    func paths() throws -> VaultStoragePaths {
        try VaultStoragePaths(applicationSupport: url.appendingPathComponent("Application Support"), temporary: url.appendingPathComponent("tmp"))
    }
}

final class TestSettings {
    let suite = "ssync.tests." + UUID().uuidString
    let defaults: UserDefaults
    let prefs: AppPreferences
    init() {
        defaults = UserDefaults(suiteName: suite)!
        prefs = AppPreferences(defaults: defaults, suiteName: suite)
    }
    deinit { defaults.removePersistentDomain(forName: suite) }
}

func unlockedFake(_ client: FakeVaultClient = FakeVaultClient()) async throws -> FakeVaultClient {
    _ = try await client.createVault(url: "https://example.test", token: "test-token", deviceName: "test-device", password: "test-password")
    return client
}

/// Suspend at a precise client boundary, without relying on a scheduler delay.
actor TestGate {
    private let arrived = TestSignal(), released = TestSignal()
    func enter(sourceLocation: SourceLocation = #_sourceLocation) async {
        arrived.signal(); await released.wait(sourceLocation: sourceLocation)
    }
    func waitForEntry(sourceLocation: SourceLocation = #_sourceLocation) async { await arrived.wait(sourceLocation: sourceLocation) }
    func release() { released.signal() }
}

/// A one-shot signal for a synchronous observer or blocking backend to notify an async test.
final class TestSignal: @unchecked Sendable {
    private let lock = NSLock()
    private var fired = false
    private var waiters: [CheckedContinuation<Void, Never>] = []
    func signal() { finish() }
    private func finish(timeoutAt sourceLocation: SourceLocation? = nil) {
        lock.withLock {
            guard !fired else { return }; fired = true
            if let sourceLocation { Issue.record("Test barrier was never signalled", sourceLocation: sourceLocation) }
            waiters.forEach { $0.resume() }; waiters.removeAll()
        }
    }
    func wait(sourceLocation: SourceLocation = #_sourceLocation) async {
        // A regression that skips a boundary should fail the test, not hang the suite.
        // This deadline is never used to establish the ordering of successful operations.
        let watchdog = Task {
            try await Task.sleep(for: .seconds(30)); finish(timeoutAt: sourceLocation)
        }
        defer { watchdog.cancel() }
        await withCheckedContinuation { c in lock.withLock { if fired { c.resume() } else { waiters.append(c) } } }
    }
}

/// Synchronized observations shared between a client worker and the test driver.
final class TestValue<Value: Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var stored: Value
    init(_ value: Value) { stored = value }
    var value: Value { lock.withLock { stored } }
    func update(_ body: (inout Value) -> Void) { lock.withLock { body(&stored) } }
}

@MainActor func eventually(_ condition: @MainActor () -> Bool) async throws {
    let clock = ContinuousClock(), deadline = clock.now + .seconds(5)
    while !condition(), clock.now < deadline { try await Task.sleep(for: .milliseconds(5)) }
    try #require(condition())
}

/// `eventually` for conditions that are themselves asynchronous (e.g. a client query).
@MainActor func eventually(_ condition: @MainActor () async -> Bool) async throws {
    let clock = ContinuousClock(), deadline = clock.now + .seconds(5)
    while !(await condition()), clock.now < deadline { try await Task.sleep(for: .milliseconds(5)) }
    try #require(await condition())
}
