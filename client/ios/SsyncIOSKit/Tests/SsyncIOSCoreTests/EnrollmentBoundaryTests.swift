import Foundation
import LocalAuthentication
import Security
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

private final class LateExport: FakeVaultClient, @unchecked Sendable {
    let exported = TestGate()
    override func exportSessionKey() async throws -> SecretBytes {
        let secret = try await super.exportSessionKey(); await exported.enter(); return secret
    }
}

private struct FallibleMark: MarkStore {
    var domainIdentity: String? { persistent.domainIdentity }
    let persistent: PreferencesMarkStore, refuse: TestValue<Bool>
    func bool(forKey key: String) -> Bool { persistent.bool(forKey: key) }
    func set(_ value: Bool, forKey key: String) -> Bool { !refuse.value && persistent.set(value, forKey: key) }
}

@Suite @MainActor struct EnrollmentBoundaryTests {
    @Test func denyOvertakesStalledStageAcrossIndependentStores() async throws {
        let settings = TestSettings(), marks = PreferencesMarkStore(preferences: settings.prefs)
        let entered = TestSignal(), release = DispatchSemaphore(value: 0)
        let backend = TestKeychain(beforeStore: {
            entered.signal(); #expect(release.wait(timeout: .now() + 10) == .success)
        })
        func store() -> KeychainSessionStore {
            KeychainSessionStore(backend: backend, marks: marks, probe: TestBiometry(status: .faceID), service: settings.suite, account: "shared-item")
        }
        let a = store(), b = store(), key = SecretBytes.copying(Data(repeating: 42, count: 32))
        let write = Task { try await BlockingIO.keychain.run { try a.stage(sessionKey: key) } }
        await entered.wait()
        let ticket = try await BlockingIO.marks.run { b.markForRevocation() }
        #expect(ticket.marked); #expect(try await b.load(reason: "Test") == nil)
        release.signal()
        await #expect(throws: SessionKeyStoreError.authenticationFailed) { try await write.value }
        #expect(try await BlockingIO.keychain.run { b.finishRevocation(ticket).keyErased })
        #expect(!backend.exists()); #expect(b.isLockedMarkSet)
    }

    @Test func markDomainsCannotBeSubstitutedOrCrossItemBoundaries() async throws {
        let prefs = TestSettings(), other = TestSettings(), a = TestKeychain(), b = TestKeychain()
        func store(_ backend: TestKeychain, _ account: String, _ settings: TestSettings) -> KeychainSessionStore {
            KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs), probe: TestBiometry(status: .faceID), service: prefs.suite, account: account)
        }
        let first = store(a, "a", prefs), second = store(b, "b", prefs), conflicting = store(a, "a", other)
        let key = SecretBytes.copying(Data(repeating: 7, count: 32))
        let one = try first.stage(sessionKey: key), two = try second.stage(sessionKey: key)
        try first.commit(one); try second.commit(two)
        #expect(try await conflicting.load(reason: "test") == nil)
        a.setDeleteFailure(true); #expect(conflicting.eraseAndMarkLocked().denyMarked)
        #expect(throws: SessionKeyStoreError.authenticationFailed) { try conflicting.stage(sessionKey: key) }
        #expect(try await first.load(reason: "test") == nil); #expect(!first.hasUsableSession())
        #expect(try await second.load(reason: "test")?.count == 32)
        let valid = AppPreferences.denyMarkKey(service: prefs.suite, account: "a")
        prefs.defaults.set("bad", forKey: valid); prefs.defaults.set(true, forKey: valid + "X")
        #expect(AppPreferences(suiteName: prefs.suite).purgeUnexpectedKeys() == 2)
        #expect(first.isLockedMarkSet); #expect(prefs.defaults.object(forKey: valid + "X") == nil)
        prefs.defaults.register(defaults: ["pendingErase": true]); #expect(!prefs.prefs.pendingErase)
    }

    @Test func nondefaultItemHonorsLegacyDenyUntilExplicitReenrollment() async throws {
        let settings = TestSettings(), deletes = TestValue(0), account = "other-account"
        let backend = TestKeychain(beforeDelete: { deletes.update { $0 += 1 } })
        let key = SecretBytes.copying(Data(repeating: 42, count: 32))
        // Simulate the old version: an item and a suite-wide mark, no qualified state.
        try backend.store(key, requireBiometry: true)
        settings.prefs.lockedMark = true
        let domain = try #require(settings.defaults.persistentDomain(forName: settings.suite))
        #expect(!domain.keys.contains { $0.hasPrefix("sessionDeny.") })
        let prefs = AppPreferences(suiteName: settings.suite)
        let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: prefs),
                                         probe: TestBiometry(status: .faceID), service: settings.suite, account: account)
        backend.setDeleteFailure(true)
        #expect(store.isLockedMarkSet); #expect(!store.hasUsableSession()); #expect(deletes.value == 1)
        #expect(backend.exists()); #expect(try await store.load(reason: "Test") == nil)
        backend.setDeleteFailure(false)
        #expect(!store.hasUsableSession()); #expect(!backend.exists()); #expect(store.isLockedMarkSet)

        try store.commit(store.stage(sessionKey: key))
        #expect(!store.isLockedMarkSet); #expect(store.hasUsableSession()); #expect(prefs.lockedMark)
    }

    @Test(arguments: [true, false]) func oldNulQualifiedDenySurvivesRestart(malformed: Bool) async throws {
        let settings = TestSettings(), deletes = TestValue(0)
        let key = SecretBytes.copying(Data(repeating: 6, count: 32)), account = "neighbor"
        let legacy = AppPreferences.legacyNulDenyKey(service: settings.suite, account: account)
        let backend = TestKeychain(beforeDelete: { deletes.update { $0 += 1 } })
        try backend.store(key, requireBiometry: true, markDomain: TestKeychain.digest(settings.suite))
        backend.setDeleteFailure(true)
        settings.defaults.set(malformed ? "bad" as Any : true, forKey: legacy)
        settings.prefs.lockedMark = false
        let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: AppPreferences(suiteName: settings.suite)),
                                         probe: TestBiometry(status: .touchID), service: settings.suite, account: account)
        #expect(!store.hasUsableSession()); #expect(deletes.value == 1); #expect(backend.exists())
        #expect(try await store.load(reason: "Test") == nil)
        backend.setDeleteFailure(false); #expect(!store.hasUsableSession()); #expect(!backend.exists())
        try store.commit(store.stage(sessionKey: key)); #expect(store.hasUsableSession())
        #expect(settings.defaults.object(forKey: legacy) != nil)
    }

    @Test func reenrollmentNeverClearsAnotherSchemasDeny() async throws {
        let settings = TestSettings(), framed = TestKeychain(), nul = TestKeychain()
        let shared = AppPreferences.legacyFramedDenyKey(service: "a", account: "b\0c")
        try #require(shared == AppPreferences.legacyNulDenyKey(service: "1:a:3:b", account: "c"))
        let key = Data(repeating: 7, count: 32)
        try framed.store(.copying(key), requireBiometry: true, markDomain: TestKeychain.digest(settings.suite))
        framed.setDeleteFailure(true); settings.defaults.set(true, forKey: shared)
        func cold(_ backend: TestKeychain, _ service: String, _ account: String) -> KeychainSessionStore {
            KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs),
                                 probe: TestBiometry(status: .touchID), service: service, account: account, registry: .init())
        }
        let reenrolled = cold(nul, "1:a:3:b", "c")
        #expect(reenrolled.isLockedMarkSet); try reenrolled.save(sessionKey: key)
        #expect(reenrolled.hasUsableSession()); #expect(settings.defaults.bool(forKey: shared))
        let survivor = cold(framed, "a", "b\0c")
        #expect(survivor.isLockedMarkSet); #expect(!survivor.hasUsableSession()); #expect(framed.exists())
        #expect(try await survivor.load(reason: "Test") == nil)
    }

    @Test(arguments: ["session-key", "neighbor"]) func stageAndCommitUseOnlyV2Generation(account: String) throws {
        let settings = TestSettings(), backend = TestKeychain(), service = SecKeychainBackend.defaultService
        let legacy = AppPreferences.legacyFramedDenyKey(service: service, account: account)
        let suffix = legacy.dropFirst("sessionDeny.".count)
        let oldGeneration = account == "session-key" ? "sessionEnrollmentGeneration" : "sessionEnrollmentGeneration." + suffix
        let oldTicket = UUID().uuidString
        settings.defaults.set(oldTicket, forKey: oldGeneration); settings.defaults.set(true, forKey: legacy)
        let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs),
                                         probe: TestBiometry(status: .faceID), service: service, account: account, registry: .init())
        let ticket = try store.stage(sessionKey: .copying(Data(repeating: 42, count: 32)))
        try store.commit(ticket)
        let domain = try #require(settings.defaults.persistentDomain(forName: settings.suite))
        #expect(domain[oldGeneration] as? String == oldTicket); #expect(domain[legacy] as? Bool == true)
        #expect(domain["sessionEnrollmentGeneration.v2." + suffix] as? String == ticket.uuidString)
        #expect(domain["sessionDeny.v2." + suffix] as? Bool == false)
    }

    @Test func defaultReenrollmentDoesNotReleaseLegacyNeighbor() async throws {
        let settings = TestSettings(), neighbor = TestKeychain(), main = TestKeychain()
        let key = SecretBytes.copying(Data(repeating: 6, count: 32))
        settings.defaults.set(true, forKey: "lockedMark")
        try neighbor.store(key, requireBiometry: true, markDomain: TestKeychain.digest(settings.suite))
        func launch(_ backend: TestKeychain, _ account: String) -> KeychainSessionStore {
            KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: AppPreferences(suiteName: settings.suite)),
                                 probe: TestBiometry(status: .touchID), service: SecKeychainBackend.defaultService, account: account, registry: .init())
        }
        let first = launch(main, "session-key")
        try first.commit(first.stage(sessionKey: key)); #expect(first.hasUsableSession()); #expect(!settings.prefs.lockedMark)
        let second = launch(neighbor, "neighbor")
        #expect(second.isLockedMarkSet); #expect(try await second.load(reason: "Test") == nil)
        #expect(!second.hasUsableSession()); #expect(!neighbor.exists())
        try second.commit(second.stage(sessionKey: key)); #expect(second.hasUsableSession())
        settings.prefs.lockedMark = true
        #expect(first.isLockedMarkSet); #expect(!first.hasUsableSession())
        #expect(second.hasUsableSession())
    }

    @Test(arguments: [nil, ""] as [String?]) func rejectsMissingNamespace(domain: String?) async throws {
        struct Marks: MarkStore {
            let domainIdentity: String?
            func bool(forKey key: String) -> Bool { false }
            func set(_ value: Bool, forKey key: String) -> Bool { true }
        }
        let store = KeychainSessionStore(backend: TestKeychain(), marks: Marks(domainIdentity: domain),
                                         probe: TestBiometry(status: .touchID), service: UUID().uuidString)
        #expect(!store.hasUsableSession()); #expect(try await store.load(reason: "Test") == nil)
        #expect(throws: SessionKeyStoreError.authenticationFailed) { try store.save(sessionKey: Data(repeating: 1, count: 32)) }
        #expect(!store.eraseAndMarkLocked().deniesUnlock)
    }

    @Test func itemBindsNamespaceAcrossColdRegistry() async throws {
        let a = TestSettings(), b = TestSettings(), backend = TestKeychain()
        func cold(_ settings: TestSettings) -> KeychainSessionStore {
            KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs),
                                 probe: TestBiometry(status: .touchID), service: a.suite, account: "cold", registry: .init())
        }
        try cold(a).save(sessionKey: Data(repeating: 9, count: 32))
        let wrong = cold(b); #expect(!wrong.hasUsableSession()); #expect(try await wrong.load(reason: "Test") == nil)
        backend.setDeleteFailure(true)
        #expect(wrong.eraseAndMarkLocked() == SessionEraseOutcome(keyErased: false, lockedMarkStored: false))
        #expect(wrong.isLockedMarkSet)
        let vm = VaultViewModel(client: FakeVaultClient(), preferences: b.prefs, sessionStore: cold(b))
        vm.lockAndRequirePassword(); await vm.waitForClose()
        #expect(vm.sessionRevocationStatus == .failed)
        let right = cold(a); #expect(right.hasUsableSession()); #expect(try await right.load(reason: "Test")?.count == 32)
    }

    @Test func securityAttributesRequireBindingEvenForShippingItem() {
        let backend = SecKeychainBackend(), other = SecKeychainBackend(account: "other")
        let a = TestKeychain.digest("A"), b = TestKeychain.digest("B")
        let attrs: NSDictionary = [kSecAttrGeneric: a]
        #expect(backend.matchesDomain(attrs, a)); #expect(!backend.matchesDomain(attrs, b))
        #expect(!backend.matchesDomain([kSecAttrGeneric: "malformed"], a)); #expect(!backend.matchesDomain([:], a))
        let expected = TestKeychain.digest(Bundle.main.bundleIdentifier ?? ProcessInfo.processInfo.processName)
        for identity in [backend, other] {
            #expect(!identity.matchesDomain([:], expected))
            #expect(!identity.matchesDomain([kSecAttrGeneric: Data()], expected))
        }
    }

    @Test func unnamedCustomBackendCannotReadOrEnroll() async throws {
        let settings = TestSettings(), backend = TestKeychain(), key = SecretBytes.copying(Data(repeating: 1, count: 32))
        try backend.store(key, requireBiometry: true)
        let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs),
                                         probe: TestBiometry(status: .faceID))
        #expect(!store.hasUsableSession()); #expect(try await store.load(reason: "Test") == nil)
        #expect(throws: SessionKeyStoreError.authenticationFailed) { try store.stage(sessionKey: key) }
    }

    @Test func revokingNamedBackendDoesNotDenyItsNeighborOnRelaunch() async throws {
        let settings = TestSettings(), a = TestKeychain(), b = TestKeychain()
        func store(_ backend: TestKeychain, _ account: String) -> KeychainSessionStore {
            KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: AppPreferences(suiteName: settings.suite)),
                                 probe: TestBiometry(status: .faceID), service: settings.suite, account: account)
        }
        let first = store(a, "a"), second = store(b, "b"), kept = Data(repeating: 2, count: 32)
        try first.save(sessionKey: Data(repeating: 1, count: 32)); try second.save(sessionKey: kept)
        a.setDeleteFailure(true); #expect(first.eraseAndMarkLocked().denyMarked)
        let retired = store(a, "a"), survivor = store(b, "b")
        #expect(retired.isLockedMarkSet); #expect(!retired.hasUsableSession()); #expect(a.exists())
        #expect(!survivor.isLockedMarkSet); #expect(survivor.hasUsableSession())
        #expect(try await survivor.load(reason: "Test")?.withData { $0 == kept } == true)
    }

    @Test func denyKeysDistinguishEmbeddedSeparators() {
        let key = AppPreferences.denyMarkKey(service:account:)
        #expect(key("a\0b", "c") != key("a", "b\0c"))
        #expect(key("a:b", "c") != key("a", "b:c"))
    }

    @Test func managedCFResultIsBorrowedOnlyForTheCopy() throws {
        weak var result: AnyObject?
        let secret = try autoreleasepool {
            let data = try #require(CFDataCreateMutable(nil, 32)); CFDataSetLength(data, 32)
            result = data
            return SecKeychainBackend.copySecret(data)
        }
        // The secret outlives the CF result, regardless of ARC's temporary retains.
        #expect(result == nil); #expect(secret.count == 32)
        weak var borrowed: NSData?
        let status = try SecKeychainBackend.withItemData(secret) { item in
            borrowed = item; #expect(item.length == 32); return errSecSuccess
        }
        #expect(status == errSecSuccess); #expect(borrowed == nil)
        secret.wipe(); #expect(secret.count == 0)
    }

    @Test func sharedIdentityFencesStaleCommitAndDenySurvivesProcessBoundary() throws {
        let settings = TestSettings(), backend = TestKeychain(), marks = PreferencesMarkStore(preferences: settings.prefs)
        func store() -> KeychainSessionStore { KeychainSessionStore(backend: backend, marks: marks, probe: TestBiometry(status: .faceID), service: settings.suite) }
        let a = store(), b = store(), key = SecretBytes.copying(Data(repeating: 1, count: 32))
        let ticket = try a.stage(sessionKey: key); backend.setDeleteFailure(true)
        #expect(b.eraseAndMarkLocked().lockedMarkStored)
        #expect(throws: SessionKeyStoreError.authenticationFailed) { try a.commit(ticket) }
        #if os(macOS)
        let child = Process(), out = Pipe(); child.executableURL = URL(fileURLWithPath: "/usr/bin/defaults")
        child.arguments = ["read", settings.suite, AppPreferences.denyMarkKey(service: settings.suite, account: "session-key")]; child.standardOutput = out
        try child.run(); child.waitUntilExit(); #expect(child.terminationStatus == 0)
        #expect(String(decoding: out.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines) == "1")
        #endif
    }

    @Test func optOutWhileExportSuspendedCannotResurrectItemOrClearMark() async throws {
        let fake = LateExport(), settings = TestSettings(), backend = TestKeychain()
        func launch(_ prefs: AppPreferences) -> KeychainSessionStore {
            KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: prefs), probe: TestBiometry(status: .faceID), service: settings.suite)
        }
        let store = launch(settings.prefs); try store.save(sessionKey: Data(repeating: 42, count: 32))
        let vault = VaultViewModel(client: fake, preferences: settings.prefs, sessionStore: store)
        let auth = Task { await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p") }
        await fake.exported.waitForEntry(); #expect(vault.screen == .unlocked); #expect(backend.exists())
        vault.rememberSession(false); await vault.waitForClose(); #expect(!backend.exists()); #expect(store.isLockedMarkSet)
        // Re-enable the switch on the locked screen: the *old* consent is still retired.
        vault.rememberSession(true); await fake.exported.release(); #expect(await !auth.value)
        let fresh = launch(AppPreferences(suiteName: settings.suite))
        #expect(fresh.isLockedMarkSet); #expect(!backend.exists()); #expect(!fresh.hasUsableSession())
        #expect(try await fresh.load(reason: "Test") == nil)
    }

    // A stopped SecItemDelete must not hold the main actor hostage. The deadline
    // is a deadlock tripwire only; ordering is by entry/release, never by sleep.
    @Test(arguments: [false, true], [false, true])
    func revokeWipesBeforeBlockingIOAndReportsIndependentOutcomes(deleteFails: Bool, markFails: Bool) async throws {
        let settings = TestSettings(), entered = TestSignal(), release = DispatchSemaphore(value: 0)
        let block = TestValue(false), timedOut = TestValue(false), mainThread = TestValue(false), refuseMark = TestValue(false)
        let backend = TestKeychain(beforeDelete: {
            guard block.value else { return }; mainThread.update { $0 = Thread.isMainThread }; entered.signal()
            if release.wait(timeout: .now() + 5) == .timedOut { timedOut.update { $0 = true } }
        })
        let store = KeychainSessionStore(backend: backend, marks: FallibleMark(persistent: PreferencesMarkStore(preferences: settings.prefs), refuse: refuseMark), probe: TestBiometry(status: .touchID), service: settings.suite)
        let fake = FakeVaultClient(), vault = VaultViewModel(client: fake, preferences: settings.prefs, sessionStore: store)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let browser = VaultBrowserViewModel(vault: vault); await browser.openRoot(); try #require(!browser.items.isEmpty && backend.exists())
        refuseMark.update { $0 = markFails }; backend.setDeleteFailure(deleteFails); block.update { $0 = true }
        vault.lockAndRequirePassword(); #expect(browser.items.isEmpty); #expect(vault.gate.lease == nil); #expect(!vault.hasRecoveryKey)
        await entered.wait(); #expect(!mainThread.value); #expect(vault.screen == .unlock); #expect(!vault.canUnlockWithBiometrics)
        #expect(vault.sessionRevocationStatus == .pending)
        block.update { $0 = false }; release.signal(); await vault.waitForClose(); #expect(!timedOut.value)
        #expect(backend.exists() == deleteFails); #expect(store.isLockedMarkSet == !markFails)
        let failed = deleteFails && markFails
        #expect(vault.sessionRevocationStatus == (failed ? .failed : .confirmed))
        #expect(vault.errorMessages.contains { $0.contains("revocation failed") } == failed)
        let fresh = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: AppPreferences(suiteName: settings.suite)), probe: TestBiometry(status: .touchID), service: settings.suite)
        #expect(!fresh.hasUsableSession())
        if failed {
            vault.lock(); await vault.waitForClose(); #expect(vault.currentError?.contains("revocation failed") == true)
            // Native reset alone is not a confirmed erase if a usable saved key survived.
            await vault.resetVault(); #expect(await fake.state() == .notConfigured); #expect(vault.eraseIncomplete)
            #expect(vault.screen == .unlock); #expect(vault.gate.lease == nil)
            refuseMark.update { $0 = false }; backend.setDeleteFailure(false)
            let relaunchedPrefs = AppPreferences(defaults: try #require(UserDefaults(suiteName: settings.suite)), suiteName: settings.suite)
            let retry = VaultViewModel(client: fake, preferences: relaunchedPrefs, sessionStore: fresh)
            await retry.setup(); #expect(!retry.eraseIncomplete); #expect(retry.screen == .setup)
            await retry.resetVault(); #expect(!retry.eraseIncomplete); #expect(retry.screen == .setup)
            #expect(fresh.isLockedMarkSet); #expect(!backend.exists())
        }
    }

    @Test(arguments: [LAError.Code.biometryLockout, .systemCancel, .appCancel, .userCancel, .biometryNotAvailable, .biometryNotEnrolled], [false, true])
    func classifiedLAErrorControlsActualStorePolicy(_ code: LAError.Code, passcode: Bool) throws {
        let settings = TestSettings(), backend = TestKeychain()
        let status = LocalAuthenticationProbe.classifyFailure(code, passcodeAvailable: passcode)
        let store = KeychainSessionStore(backend: backend, marks: PreferencesMarkStore(preferences: settings.prefs), probe: TestBiometry(status: status), service: settings.suite)
        let key = Data(repeating: 0x42, count: 32)
        if passcode && [.biometryNotAvailable, .biometryNotEnrolled].contains(code) {
            try store.save(sessionKey: key)
            guard let flag = backend.biometryRequired else { Issue.record("No ACL installed"); return }
            #expect(!flag); #expect(SecKeychainBackend.accessFlags(requireBiometry: flag) == .userPresence); #expect(store.hasUsableSession())
        } else {
            #expect(throws: SessionKeyStoreError.authenticationFailed) { try store.save(sessionKey: key) }
            #expect(backend.biometryRequired == nil); #expect(!backend.exists())
        }
    }
}
