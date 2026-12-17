import Foundation
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

private final class DelayedCreate: FakeVaultClient, @unchecked Sendable {
    let gate = TestGate()
    override func createVault(url: String, token: String, deviceName: String, password: String) async throws -> SecretBytes {
        let key = try await super.createVault(url: url, token: token, deviceName: deviceName, password: password)
        await gate.enter(); return key
    }
}

// Hold a completed reply outside the client's native critical section.
private final class DelayedReplies: FakeVaultClient, @unchecked Sendable {
    let statsHold = TestValue<TestGate?>(nil), syncHold = TestValue<TestGate?>(nil)
    override func serverStats() async throws -> ServerInfo {
        let result = try await super.serverStats()
        if let hold = statsHold.value { await hold.enter() }
        return result
    }
    override func syncNow() async throws -> SyncResult {
        let result = try await super.syncNow()
        if let hold = syncHold.value { await hold.enter() }
        return result
    }
}

private final class HeldLimits: FakeVaultClient, @unchecked Sendable {
    let hold = TestGate(), armed = TestValue(false)
    override func setTransferLimits(maxUploadBps: UInt64, maxDownloadBps: UInt64) async throws {
        if armed.value && maxUploadBps == 0 { await hold.enter() }
        try await super.setTransferLimits(maxUploadBps: maxUploadBps, maxDownloadBps: maxDownloadBps)
    }
}

@Suite @MainActor struct VaultViewModelTests {
    @Test func newerTransferCapWinsOverDelayedUncappedWriter() async throws {
        let fake = HeldLimits(), settings = TestSettings(), vm = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vm.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        fake.armed.update { $0 = true }
        let older = Task { await vm.applyTransferLimits() }; await fake.hold.waitForEntry()
        settings.prefs.maxUploadBps = 12; settings.prefs.maxDownloadBps = 34
        let started = TestSignal(), newer = Task { started.signal(); await vm.applyTransferLimits() }
        await started.wait(); await fake.hold.release(); await older.value; await newer.value
        #expect(fake.recordedTransferLimits.upload == 12); #expect(fake.recordedTransferLimits.download == 34)
    }
    @Test func delayedSyncPublishesIndependentlyOfStatsButNotAcrossEndpoint() async throws {
        let fake = DelayedReplies(), settings = TestSettings(), vm = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vm.createVault(url: "https://first", token: "t", deviceName: "d", password: "p"))
        let hold = TestGate(); fake.syncHold.update { $0 = hold }
        let sync = Task { await vm.syncNow() }; await hold.waitForEntry()
        try await eventually { vm.serverStats != nil }
        fake.nextError = .network; await vm.refreshServerStats(); #expect(vm.isOffline)
        await hold.release(); await sync.value
        #expect(vm.isOffline); #expect(vm.lastSync != nil); #expect(vm.serverStats == nil)
        try #require(await vm.updateConnection(url: "https://second", token: "t", deviceName: "d"))
        #expect(vm.lastSync == nil); #expect(!vm.isOffline)
    }

    @Test(arguments: [false, true]) func lateStatsAndSyncCannotPublishAfterClose(reset: Bool) async throws {
        let fake = DelayedReplies(), settings = TestSettings(), vm = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vm.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        try await eventually { vm.serverStats != nil }
        let stats = TestGate(), sync = TestGate()
        fake.statsHold.update { $0 = stats }; fake.syncHold.update { $0 = sync }
        let s = Task { await vm.refreshServerStats() }, c = Task { await vm.syncNow() }
        await stats.waitForEntry(); await sync.waitForEntry()
        if reset { await vm.resetVault() } else { vm.lock(); await vm.waitForClose() }
        await stats.release(); await sync.release(); await s.value; await c.value
        #expect(vm.screen == (reset ? .setup : .unlock)); #expect(vm.serverStats == nil)
        #expect(vm.lastSync == nil); #expect(!vm.isOffline); #expect(vm.currentError == nil)
    }

    @Test func proposalFailuresDoNotChangeActiveReachability() async throws {
        let fake = FakeVaultClient(), settings = TestSettings(), vm = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vm.createVault(url: "https://active", token: "t", deviceName: "d", password: "p"))
        try await eventually { vm.serverStats != nil }
        let active = try #require(vm.serverStats)
        fake.nextError = .network
        #expect(await vm.probeServer(url: "https://candidate", token: "t") == nil)
        #expect(!vm.isOffline); #expect(vm.serverStats == active)
        fake.nextError = .network
        #expect(await !vm.updateConnection(url: "https://candidate", token: "t", deviceName: "d"))
        #expect(!vm.isOffline); #expect(vm.serverStats == active)
        await vm.refreshServerStats(); #expect(vm.serverStats == active)
    }

    @Test(arguments: [false, true]) func staleStatsCannotMaskNewEndpointOrNewerFailure(switchEndpoint: Bool) async throws {
        let fake = DelayedReplies(), settings = TestSettings(), vm = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vm.createVault(url: "https://first", token: "t", deviceName: "d", password: "p"))
        try await eventually { vm.serverStats != nil }
        let hold = TestGate(); fake.statsHold.update { $0 = hold }
        let older = Task { await vm.refreshServerStats() }; await hold.waitForEntry()
        if switchEndpoint {
            try #require(await vm.updateConnection(url: "https://second", token: "t", deviceName: "d"))
        } else {
            fake.nextError = .network; await vm.refreshServerStats()
        }
        await hold.release(); await older.value
        #expect(vm.isOffline == !switchEndpoint); #expect(vm.serverStats == nil)
    }

    @Test func createRecoveryAckAndReset() async throws {
        let settings = TestSettings(), fake = FakeVaultClient(), vm = VaultViewModel(client: fake, preferences: settings.prefs)
        await vm.setup(); #expect(vm.screen == .setup)
        #expect(await vm.probeServer(url: " HTTP://LOCALHOST ", token: "token")?.vaultInitialized == false)
        #expect(VaultViewModel.isPlainHTTP("HTTP://LOCALHOST"))
        #expect(await vm.probeServer(url: "invalid", token: "token") == nil); #expect(vm.currentError != nil)
        vm.dismissError(); #expect(vm.currentError == nil)
        settings.prefs.maxUploadBps = 33; settings.prefs.maxDownloadBps = 44
        #expect(await vm.createVault(url: "https://x.test", token: "token", deviceName: "d", password: "pw"))
        #expect(vm.screen == .unlocked); #expect(vm.pendingRecoveryKey != nil); try await eventually { vm.serverStats != nil }
        #expect(fake.recordedTransferLimits.upload == 33); #expect(fake.recordedTransferLimits.download == 44)
        vm.acknowledgeRecoveryKey(); #expect(vm.pendingRecoveryKey == nil)
        #expect(await vm.updateConnection(url: "https://other.test", token: "new", deviceName: "d2"))
        await vm.syncNow(); #expect(vm.lastSync != nil)
        vm.showError("a private name"); vm.showInfo("other private info")
        await vm.resetVault(); #expect(vm.screen == .setup); #expect(await fake.state() == .notConfigured)
        #expect(vm.infoMessage == nil); #expect(vm.currentError == nil); #expect(vm.lastSync == nil); #expect(vm.serverStats == nil)
    }
    @Test func joinUnlockChangePasswordAndRevokeSession() async throws {
        let settings = TestSettings(), backend = TestKeychain(), fake = FakeVaultClient()
        let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs), probe: TestBiometry(status: .faceID), service: settings.suite)
        let vm = VaultViewModel(client: fake, preferences: settings.prefs, sessionStore: store)
        #expect(await vm.createVault(url: "https://x.test", token: "t", deviceName: "dev", password: "old"))
        let recovery = try #require(vm.pendingRecoveryKey)
        #expect(vm.hasSavedSession); #expect(backend.storedKey?.count == 32)
        vm.lock(); #expect(vm.screen == .unlock); #expect(vm.pendingRecoveryKey == nil); #expect(vm.serverStats == nil)
        #expect(await vm.unlockWithBiometrics()); #expect(vm.screen == .unlocked)
        vm.lockAndRequirePassword(); await vm.waitForClose(); #expect(vm.requiresPassword); #expect(!vm.hasSavedSession); #expect(store.isLockedMarkSet)
        #expect(await !vm.unlockWithBiometrics()); #expect(await !vm.unlockWithPassword("wrong"))
        #expect(await vm.unlockWithPassword("old")); #expect(!vm.requiresPassword); #expect(vm.canUnlockWithBiometrics)
        #expect(await !vm.changePassword(auth: .currentPassword("wrong"), newPassword: "bad")); #expect(vm.passwordChangeSecretCount == 0)
        #expect(await vm.changePassword(auth: .currentPassword("old"), newPassword: "second")); #expect(vm.lastSync != nil)
        vm.cancelPasswordChange(); #expect(vm.passwordChangeSecretCount == 0)
        vm.lock(); #expect(await !vm.unlockWithPassword("old")); #expect(await vm.unlockWithRecoveryKey(recovery))
        #expect(await vm.changePassword(auth: .recoveryKey(recovery), newPassword: "third")); #expect(vm.passwordChangeSecretCount == 0)
        #expect(await !vm.rotateRecoveryKey(auth: .currentPassword("wrong"))); #expect(vm.passwordChangeSecretCount == 0); #expect(vm.pendingRecoveryKey == nil)
        #expect(await vm.rotateRecoveryKey(auth: .currentPassword("third"))); #expect(vm.passwordChangeSecretCount == 0)
        let rotated1 = try #require(vm.pendingRecoveryKey); #expect(rotated1 != recovery)
        vm.acknowledgeRecoveryKey(); #expect(vm.pendingRecoveryKey == nil)
        #expect(await vm.rotateRecoveryKey(auth: .recoveryKey("  \(rotated1)\n"))); #expect(vm.passwordChangeSecretCount == 0)
        let rotated2 = try #require(vm.pendingRecoveryKey); #expect(rotated2 != rotated1)
        vm.lock(); #expect(vm.pendingRecoveryKey == nil)
        #expect(await !vm.unlockWithRecoveryKey(recovery))
        #expect(await !vm.unlockWithRecoveryKey(rotated1))
        #expect(await vm.unlockWithRecoveryKey(rotated2))
        vm.lock(); fake.serverVaultInitialized = true
        #expect(await vm.probeServer(url: "https://x.test", token: "t")?.vaultInitialized == true)
        #expect(await vm.joinVault(url: "https://x.test", token: "t", deviceName: "joined", password: "third"))
        #expect(vm.screen == .unlocked)
        // Enrollment/item is present but Rust rejects this key. It must never be offered again.
        vm.lock(); try backend.store(SecretBytes.copying(Data(repeating: 0x66, count: 32)), requireBiometry: true, markDomain: TestKeychain.digest(settings.suite))
        #expect(await !vm.unlockWithBiometrics()); await vm.waitForClose(); #expect(!vm.canUnlockWithBiometrics); #expect(!backend.exists()); #expect(store.isLockedMarkSet)
        await vm.resetVault(); #expect(vm.screen == .setup)
    }
    @Test func offlineAndBoundedFIFOBanners() async throws {
        let settings = TestSettings(), fake = try await unlockedFake(), vm = VaultViewModel(client: fake, preferences: settings.prefs)
        await vm.setup(); #expect(await vm.unlockWithPassword("test-password")); #expect(vm.screen == .unlocked)
        try await eventually { vm.serverStats != nil }
        fake.nextError = .network; await vm.refreshServerStats(); #expect(vm.isOffline); #expect(vm.currentError != nil)
        await vm.refreshServerStats(); #expect(!vm.isOffline); #expect(vm.serverStats?.protocolVersion == 1)
        fake.nextError = .network; await vm.syncNow(); #expect(vm.isOffline)
        await vm.syncNow(); #expect(!vm.isOffline); #expect(vm.lastSync != nil)
        for i in 0..<8 { vm.showError("error \(i)") }; #expect(vm.errorMessages == (3..<8).map { "error \($0)" })
        vm.dismissError(); #expect(vm.currentError == "error 4")
        vm.showInfo("ok"); vm.dismissInfo(); #expect(vm.infoMessage == nil)
    }
    @Test func lockWhileCreateIsReturningCannotResurrectSecrets() async throws {
        let fake = DelayedCreate(), settings = TestSettings(), vm = VaultViewModel(client: fake, preferences: settings.prefs)
        let creation = Task { await vm.createVault(url: "https://x.test", token: "t", deviceName: "d", password: "pw") }
        await fake.gate.waitForEntry(); #expect(vm.isBusy)
        vm.lock(); #expect(vm.screen == .unlock); #expect(!vm.isBusy)
        await fake.gate.release(); #expect(await !creation.value)
        await vm.setup(); #expect(await fake.state() == .locked); #expect(vm.pendingRecoveryKey == nil); #expect(vm.serverStats == nil)
    }
}
