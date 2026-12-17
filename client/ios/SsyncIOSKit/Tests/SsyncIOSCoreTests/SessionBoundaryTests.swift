import Foundation
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

/// Deliberately returns from an open *after* the interrupting native lock.
private final class HeldOpen: FakeVaultClient, @unchecked Sendable {
    let open = TestGate(), interrupt = TestGate(), recovery = TestValue<SecretBytes?>(nil)
    override func createVault(url: String, token: String, deviceName: String, password: String) async throws -> SecretBytes {
        await open.enter()
        let secret = try await super.createVault(url: url, token: token, deviceName: deviceName, password: password)
        recovery.update { $0 = secret }; return secret
    }
    override func lock() async throws {
        try await super.lock(); await interrupt.enter()
    }
}

private final class UnconfirmedClose: FakeVaultClient, @unchecked Sendable {
    let close = TestGate(), refuse = TestValue(true), searches = TestValue(0)
    override func lock() async throws {
        await close.enter()
        if refuse.value { throw SsyncClientError.io }
        try await super.lock()
    }
    override func search(query: String, offset: UInt32, limit: UInt32) async throws -> [VaultNode] {
        searches.update { $0 += 1 }
        return try await super.search(query: query, offset: offset, limit: limit)
    }
}

private final class HeldErase: FakeVaultClient, @unchecked Sendable {
    let close = TestGate(), erase = TestGate(), eraseCalls = TestValue(0)
    override func lock() async throws { await close.enter(); try await super.lock() }
    override func reset() async throws { eraseCalls.update { $0 += 1 }; await erase.enter(); try await super.reset() }
}

@Suite @MainActor struct SessionBoundaryTests {
    // M01/M05: both lifecycle entry points must invalidate an in-flight open, even
    // when the lifecycle veto itself clears before the native response arrives.
    @Test(arguments: [AutoLockReason.background, .protectedDataUnavailable])
    func lateOpenCannotOutliveLifecycleEvent(_ reason: AutoLockReason) async throws {
        let fake = HeldOpen(), settings = TestSettings(), center = NotificationCenter()
        let vault = VaultViewModel(client: fake, preferences: settings.prefs)
        let controller = AutoLockController(notificationCenter: center, protectedDataAvailable: { true })
        controller.start(withTimer: false); defer { controller.stop() }
        controller.onLock = { _ in vault.lock() }; vault.lifecycleAllowsOpen = { controller.allowsOpen }
        var publications = 0
        vault.onOpen = { publications += 1 }
        let auth = Task { await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p") }
        await fake.open.waitForEntry()
        #expect(!controller.isArmed)
        if reason == .background { controller.scenePhaseChanged(.background) }
        else { center.post(name: AutoLockNotifications.protectedDataUnavailable, object: nil) }
        #expect(!controller.allowsOpen)
        await fake.interrupt.waitForEntry()
        center.post(name: AutoLockNotifications.protectedDataAvailable, object: nil)
        controller.scenePhaseChanged(.active); #expect(controller.allowsOpen)
        await fake.open.release(); await fake.interrupt.release()
        #expect(await !auth.value); await vault.waitForClose()
        #expect(await fake.state() == .locked); #expect(vault.gate.lease == nil)
        #expect(publications == 0); #expect(!vault.hasRecoveryKey); #expect(vault.screen == .unlock)
    }

    @Test func refusedForgetFencesLateNativeOpen() async throws {
        let fake = HeldOpen(), writer = TestSettings(), reader = TestSettings()
        let prefs = AppPreferences(defaults: writer.defaults, suiteName: reader.suite)
        let vault = VaultViewModel(client: fake, preferences: prefs)
        let auth = Task { await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p") }
        await fake.open.waitForEntry(); let forget = Task { await vault.resetVault() }
        await fake.interrupt.waitForEntry(); await fake.open.release(); await fake.interrupt.release()
        await forget.value; #expect(await !auth.value); #expect(vault.gate.lease == nil)
        #expect(try await fake.confirmedState() == .locked); #expect(!vault.eraseIncomplete); #expect(!vault.closeUnconfirmed)
        #expect(vault.currentError == "Could not record Forget Local Vault; vault is locked.")
    }

    @Test func newlyObservedDurableIntentVetoesProbeAndAuth() async throws {
        let fake = FakeVaultClient(), settings = TestSettings(), vm = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(settings.prefs.persistPendingErase(true)); #expect(!vm.eraseIncomplete)
        #expect(await vm.probeServer(url: "https://test", token: "t") == nil)
        #expect(await !vm.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        #expect(vm.gate.lease == nil); #expect(await fake.state() == .notConfigured)
    }

    @Test func eraseIntentDuringOpenVetoesFinalAdoption() async throws {
        let fake = HeldOpen(), settings = TestSettings(), vm = VaultViewModel(client: fake, preferences: settings.prefs)
        var publications = 0; vm.onOpen = { publications += 1 }
        await fake.interrupt.release()
        let auth = Task { await vm.createVault(url: "https://test", token: "t", deviceName: "d", password: "p") }
        await fake.open.waitForEntry()
        try #require(AppPreferences(suiteName: settings.suite).persistPendingErase(true))
        await fake.open.release(); #expect(await !auth.value); await vm.waitForClose()
        #expect(vm.gate.lease == nil); #expect(publications == 0); #expect(vm.eraseIncomplete)
        #expect(fake.recovery.value?.count == 0); #expect(try await fake.confirmedState() == .locked)
    }

    @Test func refusedForgetReportsUnconfirmedLock() async throws {
        let fake = UnconfirmedClose(), writer = TestSettings(), reader = TestSettings()
        let vault = VaultViewModel(client: fake, preferences: AppPreferences(defaults: writer.defaults, suiteName: reader.suite))
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        await fake.close.release(); await vault.resetVault()
        #expect(vault.closeUnconfirmed); #expect(!vault.eraseIncomplete); #expect(vault.screen == .unlock)
        #expect(vault.currentError == "Could not record Forget Local Vault and could not confirm vault lock.")
    }

    @Test func protectedDataReturnRetriesOrdinaryLockCleanup() async throws {
        let settings = TestSettings(), vault = VaultViewModel(client: FakeVaultClient(), preferences: settings.prefs)
        let center = NotificationCenter(), controller = AutoLockController(notificationCenter: center, protectedDataAvailable: { true })
        controller.start(withTimer: false); defer { controller.stop() }
        let barrier = TestGate(), clean = TestValue(false)
        vault.registerCleanupParticipant(id: "test") { await barrier.enter(); return clean.value }
        controller.onProtectedDataAvailable = { Task { _ = await vault.retryPendingCleanup() } }
        vault.lock(); await barrier.waitForEntry(); await vault.waitForClose(); #expect(vault.cleanupStatus == .pending)
        await barrier.release(); #expect(await !vault.awaitPendingCleanup()); #expect(vault.cleanupStatus == .failed)
        #expect(vault.currentError?.contains("cleanup") == true)
        clean.update { $0 = true }; center.post(name: AutoLockNotifications.protectedDataAvailable, object: nil)
        try await eventually { vault.cleanupStatus == .confirmed }; #expect(vault.currentError == nil)
    }

    @Test func callbacksCannotEnterDuringCloseOrQuarantine() async throws {
        let fake = UnconfirmedClose(), settings = TestSettings(), directory = try TempDirectory()
        let vault = VaultViewModel(client: fake, preferences: settings.prefs)
        let browser = VaultBrowserViewModel(vault: vault), transfers = TransferManager(vault: vault)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        await browser.openRoot()
        let firstFolder = browser.items.first(where: \.isDirectory)
        let folder = try #require(firstFolder), lease = try vault.gate.acquire()
        vault.lock(); await fake.close.waitForEntry()
        #expect(!lease.isValid); #expect(await fake.state() == .unlocked)
        await browser.performSearchNow("notes"); await transfers.exportNodes([folder], to: directory.url)
        #expect(fake.searches.value == 0); #expect(browser.searchResults.isEmpty); #expect(transfers.items.isEmpty)
        #expect(try FileManager.default.contentsOfDirectory(atPath: directory.url.path).isEmpty)
        await fake.close.release(); await vault.waitForClose(); #expect(vault.closeUnconfirmed)
        await vault.setup(); #expect(vault.closeUnconfirmed); #expect(await fake.state() == .unlocked)
        #expect(vault.gate.lease == nil); #expect(vault.screen == .unlock)
        #expect(await !vault.unlockWithPassword("p")); #expect(vault.gate.lease == nil)
        fake.refuse.update { $0 = false }; await vault.setup()
        #expect(!vault.closeUnconfirmed); #expect(await fake.state() == .locked); #expect(vault.gate.lease == nil)
        #expect(await vault.unlockWithPassword("p"))
    }

    // M04: reset is queued behind a held close. Interleave a lock before *and*
    // during native erase, independently of the lifetime of the confirmation task.
    @Test(arguments: [true, false]) func acceptedEraseCannotBeSkipped(fail: Bool) async throws {
        let fake = HeldErase(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        vault.lock(); await fake.close.waitForEntry()
        let accepted = TestSignal(); vault.onLockWipe = { accepted.signal() }
        let erase = Task { await vault.resetVault() }
        await accepted.wait(); vault.onLockWipe = nil
        try await eventually { AppPreferences(suiteName: settings.suite).pendingErase }
        #expect(VaultViewModel(client: fake, preferences: AppPreferences(suiteName: settings.suite)).eraseIncomplete)
        #expect(vault.isResetting); vault.lock(); erase.cancel()
        await fake.close.release(); await fake.erase.waitForEntry(); vault.lock()
        #expect(await !vault.unlockWithPassword("p"))
        if fail { fake.nextError = .io }; await fake.erase.release(); await erase.value; await vault.waitForClose()
        #expect(fake.eraseCalls.value == 1); #expect(!vault.isResetting)
        if fail {
            #expect(vault.eraseIncomplete); #expect(vault.closeUnconfirmed); #expect(vault.currentError?.contains("incomplete") == true)
            #expect(await fake.state() == .locked); #expect(fake.content(for: "sample-notes") != nil)
            await vault.setup(); #expect(await !vault.unlockWithPassword("p")); await vault.resetVault()
        }
        #expect(!vault.eraseIncomplete); #expect(vault.screen == .setup); #expect(await fake.state() == .notConfigured)
        #expect(fake.content(for: "sample-notes") == nil)
    }

    @Test func forgetRequiresEveryParticipantAndConfirmedKeyAbsence() async throws {
        let settings = TestSettings(), backend = TestKeychain(), fake = FakeVaultClient()
        let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs), probe: TestBiometry(status: .touchID), service: settings.suite)
        let vault = VaultViewModel(client: fake, preferences: settings.prefs, sessionStore: store)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let share = TestValue(true), export = TestValue(true), visits = TestValue(0)
        vault.setStagingCleanupReceipt { visits.update { $0 += 1 }; return share.value }
        vault.registerCleanupParticipant(id: "export") { visits.update { $0 += 1 }; return export.value }
        backend.setDeleteFailure(true); await vault.resetVault()
        #expect(backend.exists()); #expect(store.isLockedMarkSet); #expect(vault.screen == .unlock); #expect(vault.eraseIncomplete)
        #expect(settings.prefs.pendingErase); #expect(visits.value == 2)
        backend.setDeleteFailure(false); share.update { $0 = false }; await vault.resetVault()
        #expect(!backend.exists()); #expect(settings.prefs.pendingErase); #expect(visits.value == 4)
        share.update { $0 = true }; export.update { $0 = false }; await vault.resetVault()
        #expect(settings.prefs.pendingErase); #expect(visits.value == 6)
        export.update { $0 = true }; await vault.setup(); #expect(!settings.prefs.pendingErase); #expect(visits.value == 8)
    }

    @Test func leaseRejectsForeignOwnerAndOwnerDeallocation() throws {
        var first: VaultSessionGate? = VaultSessionGate(); first?.open()
        let second = VaultSessionGate(); second.open()
        let lease = try first!.acquire(); try lease.check(ownerID: first!.ownerID)
        #expect(throws: SsyncClientError.locked) { try lease.check(ownerID: second.ownerID) }
        first = nil; #expect(throws: SsyncClientError.locked) { try lease.check() }
    }

    @Test func synchronousVetoFromOpenObserverCannotRepublishUnlocked() async {
        let settings = TestSettings(), fake = HeldErase(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        var screenAfterCallback: VaultScreen?
        vault.onOpen = { vault.lock(); screenAfterCallback = vault.screen }
        #expect(await !vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        await fake.close.waitForEntry()
        #expect(screenAfterCallback == .unlock); #expect(vault.screen == .unlock); #expect(vault.gate.lease == nil)
        await fake.close.release(); await vault.waitForClose(); #expect(await fake.state() == .locked)
        vault.onOpen = nil
    }

    @Test func expiredDeadlineIsCheckedBeforeRevealAndTouch() {
        let clock = TestValue<TimeInterval>(10)
        let controller = AutoLockController(lockOnBackground: false, idleTimeout: .oneMinute, now: { clock.value }, protectedDataAvailable: { true })
        controller.isArmed = true; controller.isVaultLocked = false
        var events: [String] = []
        controller.onLock = { events.append($0.rawValue) }
        controller.onSceneStateChange = { phase in
            if phase == .active {
                events.append(controller.isPrivacyShieldVisible ? "shielded" : "revealed")
                controller.recordActivity()
            }
        }
        controller.scenePhaseChanged(.background); clock.update { $0 += 60 }; controller.recordActivity()
        controller.scenePhaseChanged(.active)
        #expect(events == ["idle", "shielded"])
        // Also exercise a first active touch with the timer suspended (no phase change).
        controller.isArmed = false; controller.isArmed = true; controller.isVaultLocked = false
        clock.update { $0 += 60 }; controller.recordActivity()
        #expect(events.last == "idle"); #expect(controller.isPrivacyShieldVisible)
    }
}
