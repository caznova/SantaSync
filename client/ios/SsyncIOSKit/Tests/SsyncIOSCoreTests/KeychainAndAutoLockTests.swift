import Foundation
import LocalAuthentication
import CryptoKit
import Testing
@testable import SsyncIOSCore

struct TestBiometry: BiometryProbe {
    let status: BiometryStatus
    func currentStatus() -> BiometryStatus { status }
    func confirmUser(reason: String) async throws(SessionKeyStoreError) {}
}

final class TestKeychain: KeychainBackend, @unchecked Sendable {
    private let lock = NSLock()
    private var item: Data?
    private var flag: Bool?
    private var domain: Data?
    private var refuseDelete = false
    private let beforeStore: @Sendable () -> Void
    private let beforeDelete: @Sendable () -> Void
    init(beforeStore: @escaping @Sendable () -> Void = {}, beforeDelete: @escaping @Sendable () -> Void = {}) {
        self.beforeStore = beforeStore; self.beforeDelete = beforeDelete
    }
    var storedKey: Data? { lock.withLock { item } }
    var biometryRequired: Bool? { lock.withLock { flag } }
    func setDeleteFailure(_ fail: Bool) { lock.withLock { refuseDelete = fail } }
    func store(_ key: SecretBytes, requireBiometry: Bool, markDomain: Data = Data()) throws(SessionKeyStoreError) {
        guard let copy = try? key.withData({ Data([UInt8]($0)) }) else { throw .invalidKey }
        beforeStore(); lock.withLock { item = copy; domain = markDomain; flag = requireBiometry }
    }
    func read(context: LAContext?, reason: String, expectedMarkDomain: Data) throws(SessionKeyStoreError) -> SecretBytes? {
        lock.withLock { expectedMarkDomain.count == 32 && domain == expectedMarkDomain ? item.map(SecretBytes.copying) : nil }
    }
    func storedMarkDomain() -> KeychainDomainBinding {
        lock.withLock {
            guard item != nil else { return .absent }
            guard let domain, domain.count == 32 else { return .unbound }
            return .bound(domain)
        }
    }
    static func digest(_ namespace: String) -> Data { Data(SHA256.hash(data: Data(namespace.utf8))) }
    func exists() -> Bool { storedKey != nil }
    func delete() -> Bool {
        beforeDelete()
        return lock.withLock { if refuseDelete { return false }; item = nil; return true }
    }
}

extension KeychainSessionStore {
    func save(sessionKey: Data) throws {
        let secret = SecretBytes.copying(sessionKey); defer { secret.wipe() }
        try commit(stage(sessionKey: secret))
    }
}

@Suite struct KeychainAndAutoLockTests {
    @Test(arguments: [BiometryStatus.faceID, .touchID, .devicePasscodeOnly, .biometryLockedOut, .unavailable])
    func sessionPolicy(_ status: BiometryStatus) async throws {
        let settings = TestSettings(), backend = TestKeychain(), key = Data(repeating: 0x42, count: 32)
        let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs), probe: TestBiometry(status: status), service: settings.suite)
        if !status.canRemember {
            #expect(throws: SessionKeyStoreError.authenticationFailed) { try store.save(sessionKey: key) }
            #expect(!store.hasUsableSession()); return
        }
        try store.save(sessionKey: key)
        #expect(store.hasUsableSession()); #expect(!store.isLockedMarkSet)
        #expect(backend.biometryRequired == (status != .devicePasscodeOnly))
        #expect(try await store.load(reason: "Test")?.withData { $0 == key } == true)
    }
    @Test func independentRevocationPersistsAndRetries() async throws {
        let settings = TestSettings(), backend = TestKeychain(), marks = PreferencesMarkStore(preferences: settings.prefs)
        func launch() -> KeychainSessionStore { KeychainSessionStore(backend: backend, marks: marks, probe: TestBiometry(status: .faceID), service: settings.suite) }
        let first = launch(), key = Data(repeating: 0xab, count: 32)
        try first.save(sessionKey: key)
        backend.setDeleteFailure(true)
        #expect(first.eraseAndMarkLocked() == SessionEraseOutcome(keyErased: false, lockedMarkStored: true))
        #expect(backend.exists()); #expect(first.isLockedMarkSet)
        let next = launch()
        #expect(!next.hasUsableSession()); #expect(try await next.load(reason: "Test") == nil)
        backend.setDeleteFailure(false); #expect(!next.hasUsableSession()); #expect(!backend.exists())
        #expect(first.isLockedMarkSet)
        try next.save(sessionKey: key); #expect(!first.isLockedMarkSet); #expect(next.hasUsableSession())
    }
    @Test func rejectsBadLengthOnWriteAndRead() async throws {
        let settings = TestSettings(), backend = TestKeychain()
        let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs), probe: TestBiometry(status: .touchID), service: settings.suite)
        for count in [0, 31, 33] {
            let bad = Data(repeating: 0, count: count)
            #expect(throws: SessionKeyStoreError.invalidKey) { try store.save(sessionKey: bad) }
            try backend.store(SecretBytes.copying(bad), requireBiometry: false, markDomain: TestKeychain.digest(settings.suite))
            await #expect(throws: SessionKeyStoreError.invalidKey) { try await store.load(reason: "Test") }
            #expect(!backend.exists())
        }
    }
    @MainActor @Test func idleTimerFiresOnceAndDisarms() async throws {
        let lock = AutoLockController(idleTimeout: .oneMinute, notificationCenter: NotificationCenter(), idleSeconds: { 60 }, pollInterval: 0.01)
        var reasons: [AutoLockReason] = []; lock.onLock = { reasons.append($0) }; lock.isArmed = true
        lock.start(); defer { lock.stop() }
        try await eventually { reasons == [.idle] }
        lock.checkIdle(); #expect(reasons == [.idle]); lock.recordActivity(); lock.checkIdle(); #expect(reasons == [.idle])
        lock.idleTimeout = .never; lock.checkIdle(); #expect(reasons.count == 1)
    }
    @MainActor @Test func notificationsAndPrivacyShield() {
        let center = NotificationCenter(), lock = AutoLockController(notificationCenter: center)
        var reasons: [AutoLockReason] = []; lock.onLock = { reasons.append($0) }
        lock.start(withTimer: false); #expect(lock.isPrivacyShieldVisible)
        lock.isVaultLocked = false; lock.isArmed = true; #expect(!lock.isPrivacyShieldVisible)
        center.post(name: AutoLockNotifications.willResignActive, object: nil); #expect(lock.isPrivacyShieldVisible)
        center.post(name: AutoLockNotifications.didBecomeActive, object: nil); #expect(!lock.isPrivacyShieldVisible)
        center.post(name: AutoLockNotifications.didEnterBackground, object: nil); #expect(lock.isPrivacyShieldVisible)
        center.post(name: AutoLockNotifications.protectedDataUnavailable, object: nil)
        #expect(reasons == [.background, .protectedDataUnavailable]); lock.lockOnBackground = false
        center.post(name: AutoLockNotifications.didEnterBackground, object: nil); #expect(reasons.count == 2)
        center.post(name: AutoLockNotifications.willTerminate, object: nil); #expect(reasons.count == 3)
        lock.isArmed = false; center.post(name: AutoLockNotifications.protectedDataUnavailable, object: nil); #expect(reasons.count == 4)
        lock.stop(); center.post(name: AutoLockNotifications.didBecomeActive, object: nil); #expect(lock.isPrivacyShieldVisible)
    }
}
