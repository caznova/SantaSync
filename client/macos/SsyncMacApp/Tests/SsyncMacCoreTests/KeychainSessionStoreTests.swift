import Foundation
import Testing

@testable import SsyncMacCore

@Suite("KeychainSessionStore (mock backend)")
struct KeychainSessionStoreTests {
    let key = Data(repeating: 1, count: 32).base64EncodedString()

    private func make(_ status: BiometryStatus = .touchID) -> (KeychainSessionStore, MockKeychain, MockMarks) {
        let kc = MockKeychain()
        let marks = MockMarks()
        return (KeychainSessionStore(backend: kc, marks: marks, probe: MockProbe(status: status)), kc, marks)
    }

    @Test func saveAndLoad() async throws {
        let (s, kc, _) = make()
        #expect(!s.hasUsableSession())
        try s.save(sessionKeyB64: key)
        #expect(kc.state.withLock { $0.requireBiometry } == true)
        #expect(s.hasUsableSession())
        #expect(try await s.load(reason: "r") == key)
    }

    @Test func fallsBackToUserPresenceWithoutTouchID() throws {
        let (s, kc, _) = make(.devicePasscodeOnly)
        try s.save(sessionKeyB64: key)
        #expect(kc.state.withLock { $0.requireBiometry } == false)
    }

    @Test func refusesToSaveWhenUnavailable() {
        let (s, kc, _) = make(.unavailable)
        #expect(throws: SessionKeyStoreError.self) { try s.save(sessionKeyB64: key) }
        #expect(!kc.exists())
    }

    @Test(arguments: ["", "not base64!", Data(count: 16).base64EncodedString(), Data(count: 33).base64EncodedString()])
    func rejectsInvalidKeys(bad: String) {
        let (s, _, _) = make()
        #expect(throws: SessionKeyStoreError.invalidKey) { try s.save(sessionKeyB64: bad) }
    }

    @Test func eraseDeletesAndMarks() async throws {
        let (s, kc, marks) = make()
        try s.save(sessionKeyB64: key)
        let o = s.eraseAndMarkLocked()
        #expect(o == SessionEraseOutcome(keyErased: true, lockedMarkStored: true))
        #expect(!kc.exists())
        #expect(marks.bool(forKey: KeychainSessionStore.lockedMarkKey))
        #expect(try await s.load(reason: "r") == nil)
    }

    @Test func lockedMarkRefusesItemThatCouldNotBeDeleted() async throws {
        let (s, kc, _) = make()
        try s.save(sessionKeyB64: key)
        kc.state.withLock { $0.deleteFails = true }
        let o = s.eraseAndMarkLocked()
        #expect(!o.keyErased && o.lockedMarkStored && o.sessionRevoked)
        #expect(kc.exists())
        #expect(!s.hasUsableSession())
        #expect(try await s.load(reason: "r") == nil)
        // Later start retries the deletion.
        kc.state.withLock { $0.deleteFails = false }
        #expect(!s.hasUsableSession())
        #expect(!kc.exists())
    }

    @Test func deletionStillHappensWhenMarkFails() {
        let (s, kc, marks) = make()
        try? s.save(sessionKeyB64: key)
        marks.state.withLock { $0.fails = true }
        let o = s.eraseAndMarkLocked()
        #expect(o.keyErased && !o.lockedMarkStored && o.sessionRevoked)
        #expect(!kc.exists())
    }

    @Test func bothFailingIsReported() {
        let (s, kc, marks) = make()
        try? s.save(sessionKeyB64: key)
        marks.state.withLock { $0.fails = true }
        kc.state.withLock { $0.deleteFails = true }
        #expect(!s.eraseAndMarkLocked().sessionRevoked)
    }

    @Test func saveClearsMark() throws {
        let (s, _, marks) = make()
        try s.save(sessionKeyB64: key)
        s.eraseAndMarkLocked()
        try s.save(sessionKeyB64: key)
        #expect(!marks.bool(forKey: KeychainSessionStore.lockedMarkKey))
        #expect(s.hasUsableSession())
    }

    @Test func saveFailsCleanlyIfMarkCannotBeCleared() throws {
        let (s, kc, marks) = make()
        try s.save(sessionKeyB64: key)
        s.eraseAndMarkLocked()
        marks.state.withLock { $0.fails = true }
        #expect(throws: SessionKeyStoreError.self) { try s.save(sessionKeyB64: key) }
        #expect(!kc.exists())
    }

    @Test func corruptItemIsDeleted() async {
        let (s, kc, _) = make()
        kc.state.withLock { $0.data = Data("garbage".utf8) }
        await #expect(throws: SessionKeyStoreError.invalidKey) { try await s.load(reason: "r") }
        #expect(!kc.exists())
    }

    @Test func readErrorsPropagate() async throws {
        let (s, kc, _) = make()
        try s.save(sessionKeyB64: key)
        kc.state.withLock { $0.readError = .userCancelled }
        await #expect(throws: SessionKeyStoreError.userCancelled) { try await s.load(reason: "r") }
    }

    @Test func legacyItemAlwaysConfirmsBeforeReturningKey() async throws {
        // A cold restart leaves no RAM flag behind: the confirmation must come from the
        // tier the read actually hits, not from anything `store()` remembered.
        let kc = MockKeychain()
        kc.state.withLock { $0.data = Data(key.utf8); $0.legacyItem = true }
        let probe = MockProbe(status: .touchID)
        let s = KeychainSessionStore(backend: kc, marks: MockMarks(), probe: probe)
        #expect(try await s.load(reason: "r") == key)
        #expect(probe.state.withLock { $0.confirms } == 1)
    }

    @Test func legacyItemWithoutUserConfirmationFailsClosed() async throws {
        let kc = MockKeychain()
        kc.state.withLock { $0.data = Data(key.utf8); $0.legacyItem = true }
        let probe = MockProbe(status: .touchID)
        probe.state.withLock { $0.failConfirmWith = .userCancelled }
        let s = KeychainSessionStore(backend: kc, marks: MockMarks(), probe: probe)
        await #expect(throws: SessionKeyStoreError.userCancelled) { try await s.load(reason: "r") }
    }

    @Test func protectedItemReadDoesNotPrompt() async throws {
        let (s, kc, _) = make()
        try s.save(sessionKeyB64: key)
        let probe = MockProbe(status: .touchID)
        let fresh = KeychainSessionStore(backend: kc, marks: MockMarks(), probe: probe)
        #expect(try await fresh.load(reason: "r") == key)
        #expect(probe.state.withLock { $0.confirms } == 0)
    }

    @Test func userDefaultsMarkStore() {
        let store = UserDefaultsMarkStore(defaults: freshDefaults())
        #expect(!store.bool(forKey: "m"))
        #expect(store.set(true, forKey: "m"))
        #expect(store.bool(forKey: "m"))
    }

    @Test func secBackendUsesServiceName() {
        #expect(SecKeychainBackend.defaultService == "io.acaz.ssync.mac.session")
    }
}

@Suite("Preferences and locator")
@MainActor
struct PreferencesTests {
    @Test func defaults() {
        let p = AppPreferences(defaults: freshDefaults())
        #expect(p.mountPath.hasSuffix("/sSync"))
        #expect(p.displayMountPath == "~/sSync")
        #expect(p.lockOnSleep && p.lockOnScreenLock)
        #expect(p.idleTimeout == .fifteenMinutes)
        #expect(p.autoMount && p.rememberWithTouchID)
        #expect(p.remoteUploadDir == "/")
        #expect(p.mountMode == .folder)
    }

    @Test func mountModePersists() {
        let d = freshDefaults()
        #expect(AppPreferences(defaults: d).mountMode == .folder)
        let p = AppPreferences(defaults: d)
        p.mountMode = .drive
        #expect(d.string(forKey: "mountMode") == "drive")
        #expect(AppPreferences(defaults: d).mountMode == .drive)
        p.mountMode = .folder
        #expect(AppPreferences(defaults: d).mountMode == .folder)
        d.set("bogus", forKey: "mountMode")
        #expect(AppPreferences(defaults: d).mountMode == .folder)
    }

    @Test func persists() {
        let d = freshDefaults()
        let p = AppPreferences(defaults: d)
        p.idleTimeout = .off
        p.lockOnSleep = false
        p.mountPath = "~/Vault"
        let q = AppPreferences(defaults: d)
        #expect(q.idleTimeout == .off && !q.lockOnSleep)
        #expect(q.expandedMountPath == FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Vault").path)
    }

    @Test func locatorOrder() {
        let bundle = URL(fileURLWithPath: "/Applications/SsyncMac.app")
        let cwd = URL(fileURLWithPath: "/src/macos/SsyncMacApp")
        #if DEBUG
        // Development builds: env override, bundled helper, then build outputs.
        let none = DaemonLocator(environment: [:], bundleURL: bundle, currentDirectory: cwd, isExecutable: { _ in false })
        #expect(none.candidates.first?.path == "/Applications/SsyncMac.app/Contents/MacOS/ssync-mac-daemon")
        #expect(none.candidates.dropFirst().first?.path == "/src/macos/target/release/ssync-mac-daemon")
        #expect(none.candidates.dropFirst(2).first?.path == "/src/macos/target/debug/ssync-mac-daemon")
        #expect(none.locate() == nil)

        let dev = DaemonLocator(
            environment: [:], bundleURL: bundle, currentDirectory: cwd,
            isExecutable: { $0.path == "/src/macos/target/debug/ssync-mac-daemon" })
        #expect(dev.locate()?.path == "/src/macos/target/debug/ssync-mac-daemon")

        let env = DaemonLocator(
            environment: ["SSYNC_MAC_DAEMON": "/opt/d"], bundleURL: bundle, currentDirectory: cwd, isExecutable: { _ in true })
        #expect(env.locate()?.path == "/opt/d")
        #else
        // Shipping builds: the bundled helper is the only candidate — no env override and no
        // relative build-output path can ever name the credential-bearing helper.
        let none = DaemonLocator(environment: [:], bundleURL: bundle, currentDirectory: cwd, isExecutable: { _ in false })
        #expect(none.candidates.map(\.path) == ["/Applications/SsyncMac.app/Contents/MacOS/ssync-mac-daemon"])
        #expect(none.locate() == nil)

        let dev = DaemonLocator(
            environment: [:], bundleURL: bundle, currentDirectory: cwd,
            isExecutable: { $0.path == "/src/macos/target/debug/ssync-mac-daemon" })
        #expect(dev.locate() == nil)

        let env = DaemonLocator(
            environment: ["SSYNC_MAC_DAEMON": "/opt/d"], bundleURL: bundle, currentDirectory: cwd, isExecutable: { _ in true })
        #expect(env.locate()?.path == "/Applications/SsyncMac.app/Contents/MacOS/ssync-mac-daemon")
        #endif
    }

    @Test func bundledHelperMustNotEscapeTheBundleViaSymlink() throws {
        let base = FileManager.default.temporaryDirectory
            .appendingPathComponent("ssync-bundle-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: base) }
        let bundle = base.appendingPathComponent("SsyncMac.app")
        let macosDir = bundle.appendingPathComponent("Contents/MacOS")
        try FileManager.default.createDirectory(at: macosDir, withIntermediateDirectories: true)
        let helper = macosDir.appendingPathComponent("ssync-mac-daemon")
        try Data("#!/bin/sh\n".utf8).write(to: helper)
        #expect(DaemonLocator.resolvesInsideBundle(helper, bundleURL: bundle))

        let outside = base.appendingPathComponent("evil-daemon")
        try Data("#!/bin/sh\n".utf8).write(to: outside)
        try FileManager.default.removeItem(at: helper)
        try FileManager.default.createSymbolicLink(at: helper, withDestinationURL: outside)
        #expect(!DaemonLocator.resolvesInsideBundle(helper, bundleURL: bundle))
    }

    @Test func messagesNeverEmpty() {
        for code in DaemonErrorCode.allKnown + [.unknown("x")] {
            #expect(!UserMessages.describe(DaemonError(code: code, message: "")).isEmpty)
        }
        #expect(UserMessages.rate(0) == "")
        #expect(!UserMessages.rate(2048).isEmpty)
    }
}
