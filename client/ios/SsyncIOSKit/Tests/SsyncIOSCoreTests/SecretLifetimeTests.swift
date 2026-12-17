import Foundation
import Testing
import class SsyncBindings.NativeSecret
@testable import SsyncIOSCore
@testable import SsyncIOSFake

/// Observe the actual allocation, not Data copies or `count` (which can just hide
/// a live buffer). Tests inspect live bytes only at a joined or suspended boundary.
private final class AllocationWitness: @unchecked Sendable {
    static let original = Array(repeating: UInt8(0xa5), count: 32)
    static let zeroes = Array(repeating: UInt8(0), count: 32)
    private let lock = NSLock()
    private var live: UnsafeMutableRawBufferPointer?
    private var freed: [[UInt8]] = []
    var bytes: [UInt8]? { lock.withLock { live.map { Array($0) } } }
    var releases: [[UInt8]] { lock.withLock { freed } }
    func makeSecret() -> SecretBytes {
        Self.original.withUnsafeBytes { input in
            SecretBytes(copying: input, allocate: { length in
                let p = UnsafeMutableRawPointer.allocate(byteCount: length, alignment: MemoryLayout<UInt>.alignment)
                self.lock.withLock { self.live = UnsafeMutableRawBufferPointer(start: p, count: length) }
                return p
            }, release: { p, count in
                self.lock.withLock {
                    self.freed.append(Array(UnsafeRawBufferPointer(start: p, count: count)))
                    self.live = nil; p.deallocate()
                }
            })
        }
    }
}

private enum SecretExit: CaseIterable, Sendable { case acknowledge, reserveError, cancelPendingOpen, wipePublishedKey }
private final class ObservedRecovery: FakeVaultClient, @unchecked Sendable {
    let witness = AllocationWitness(), reserve = TestGate(), retained = TestValue<SecretBytes?>(nil)
    override func createVault(url: String, token: String, deviceName: String, password: String) async throws -> SecretBytes {
        _ = try await super.createVault(url: url, token: token, deviceName: deviceName, password: password)
        let key = witness.makeSecret(); retained.update { $0 = key }; return key
    }
    override func setSpaceReserve(bytes: UInt64) async throws { await reserve.enter(); try await super.setSpaceReserve(bytes: bytes) }
}

private final class ObservedExport: FakeVaultClient, @unchecked Sendable {
    let witness = AllocationWitness()
    override func exportSessionKey() async throws -> SecretBytes { witness.makeSecret() }
}

private final class HeldPassword: FakeVaultClient, @unchecked Sendable {
    let submitted = TestGate()
    override func changePassword(credential: SecretBytes, recovery: Bool, newPassword: SecretBytes) async throws {
        await submitted.enter()
        try await super.changePassword(credential: credential, recovery: recovery, newPassword: newPassword)
    }
}

@Suite @MainActor struct SecretLifetimeTests {
    @Test func queuedCancellationReleasesSecretWithoutStartingBridge() async throws {
        let queue = OperationQueue(), witness = AllocationWitness(), entered = TestValue(false)
        queue.isSuspended = true
        defer { queue.isSuspended = false }
        let lane = BlockingIO("queued-secret-test", width: 1, queue: queue)
        let job = Task { [owner = witness.makeSecret()] in
            try await lane.run { try owner.withNative { _ in entered.update { $0 = true } } }
        }
        try await eventually { queue.operationCount == 1 }
        job.cancel()
        await #expect(throws: CancellationError.self) { try await job.value }
        #expect(witness.releases == [AllocationWitness.zeroes]); #expect(!entered.value)
    }

    @Test func nativeWordHandoffWipesHandlesOnSuccessAndError() throws {
        for size in [1, 7, 8, 9, 32] {
            let bytes = Data((0..<size).map(UInt8.init)), owner = SecretBytes.copying(bytes)
            var retained: NativeSecret?
            try owner.withNative { native in
                retained = native
                let copy = try SecretBytes.taking(native)
                #expect(try copy.withData { $0 == bytes }); copy.wipe()
                #expect(throws: (any Error).self) { try native.byteLen() }
            }
            #expect(throws: SsyncClientError.io) { try owner.withNative { native in retained = native; throw SsyncClientError.io } }
            #expect(throws: (any Error).self) { try retained!.byteLen() }
        }
    }

    @Test(arguments: [true, false]) func cancelOrLockWipesSubmittedPasswordBeforeWorkerReturns(lock: Bool) async throws {
        let client = HeldPassword(), settings = TestSettings(), vm = VaultViewModel(client: client, preferences: settings.prefs)
        try #require(await vm.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let a = AllocationWitness(), b = AllocationWitness(), old = a.makeSecret(), new = b.makeSecret()
        let change = Task { await vm.changePassword(credential: old, recovery: false, newPassword: new) }
        await client.submitted.waitForEntry(); if lock { vm.lock() } else { vm.cancelPasswordChange() }
        #expect(a.bytes == AllocationWitness.zeroes); #expect(b.bytes == AllocationWitness.zeroes)
        await client.submitted.release(); #expect(await !change.value); await vm.waitForClose()
    }

    @Test(arguments: [true, false]) func submittedOwnersWipedOnReturn(correct: Bool) async throws {
        let settings = TestSettings(), vm = VaultViewModel(client: FakeVaultClient(), preferences: settings.prefs)
        try #require(await vm.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let old = SecretBytes.utf8(correct ? "p" : "wrong"), new = SecretBytes.utf8("new")
        #expect(await vm.changePassword(credential: old, recovery: false, newPassword: new) == correct)
        #expect(old.count == 0); #expect(new.count == 0)
    }

    @Test func wipeDuringStagedKeychainWriteRetiresExportAndCannotCommit() async throws {
        let fake = ObservedExport(), settings = TestSettings(), entered = TestSignal(), release = DispatchSemaphore(value: 0)
        let expired = TestValue(false)
        let backend = TestKeychain(beforeStore: {
            entered.signal()
            if release.wait(timeout: .now() + 5) == .timedOut { expired.update { $0 = true } }
        })
        let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs), probe: TestBiometry(status: .faceID), service: settings.suite)
        let vault = VaultViewModel(client: fake, preferences: settings.prefs, sessionStore: store)
        let create = Task { await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p") }
        await entered.wait(); #expect(store.isLockedMarkSet); #expect(fake.witness.bytes == AllocationWitness.original)
        vault.rememberSession(false); #expect(vault.gate.lease == nil); #expect(fake.witness.bytes == AllocationWitness.zeroes)
        release.signal(); #expect(await !create.value); await vault.waitForClose()
        #expect(!expired.value); #expect(!backend.exists()); #expect(store.isLockedMarkSet)
        #expect(fake.witness.releases == [AllocationWitness.zeroes])
    }

    @Test func lastOwnerZeroesBeforeDeallocatingEvenWithoutExplicitWipe() throws {
        let witness = AllocationWitness()
        do {
            let secret = witness.makeSecret()
            #expect(try secret.withData { Array($0) } == AllocationWitness.original)
            #expect(witness.bytes == AllocationWitness.original)
        }
        #expect(witness.releases == [AllocationWitness.zeroes]); #expect(witness.bytes == nil)
    }

    @Test(arguments: SecretExit.allCases) fileprivate func recoveryOwnerZeroesAcrossEveryExit(_ exit: SecretExit) async throws {
        let fake = ObservedRecovery(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        var observedAtWipe: [UInt8]?
        vault.observeWipe(fake) { observedAtWipe = fake.witness.bytes }
        let create = Task { await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p") }
        await fake.reserve.waitForEntry(); #expect(fake.witness.bytes == AllocationWitness.original)
        switch exit {
        case .cancelPendingOpen:
            vault.lock(); #expect(observedAtWipe == AllocationWitness.zeroes)
            await fake.reserve.release(); #expect(await !create.value)
        case .reserveError:
            fake.nextError = .io; await fake.reserve.release(); #expect(await !create.value)
        case .acknowledge, .wipePublishedKey:
            await fake.reserve.release(); try #require(await create.value)
            #expect(fake.witness.bytes == AllocationWitness.original)
            if exit == .acknowledge { vault.acknowledgeRecoveryKey() }
            else { vault.lock(); #expect(observedAtWipe == AllocationWitness.zeroes) }
        }
        await vault.waitForClose(); #expect(!vault.hasRecoveryKey)
        // A deliberately retained alias prevents deinit from masking a missing wipe.
        #expect(fake.witness.releases.isEmpty); #expect(fake.witness.bytes == AllocationWitness.zeroes)
        fake.retained.update { $0 = nil }; #expect(fake.witness.releases == [AllocationWitness.zeroes])
    }
}
