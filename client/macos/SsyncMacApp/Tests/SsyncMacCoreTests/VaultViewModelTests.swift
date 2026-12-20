import Foundation
import Synchronization
import Testing

@testable import SsyncMacCore

/// Status handler whose vault state follows the calls made, like the real daemon.
private final class StatefulDaemon: @unchecked Sendable {
    let state: Mutex<(vault: String, mounted: Bool)>
    let failures = Mutex<[String: DaemonError]>([:])

    init(_ vault: String) { state = Mutex((vault, false)) }

    func fail(_ method: String, _ code: DaemonErrorCode) {
        failures.withLock { $0[method] = DaemonError(code: code, message: "") }
    }

    func handle(_ r: DaemonRequest) throws -> String {
        if let e = failures.withLock({ $0[r.method] }) { throw e }
        switch r {
        case .status:
            let s = state.withLock { $0 }
            return MockTransport.status(s.vault, mounted: s.mounted)
        case .unlockPassword(_, _, let m, _), .unlockRecoveryKey(_, _, let m, _), .unlockSessionKey(_, _, let m, _):
            state.withLock { $0 = ("unlocked", m) }
        case .lock:
            state.withLock { $0 = ("locked", false) }
        case .reset:
            state.withLock { $0 = ("not_configured", false) }
        case .initVault, .configureAndJoin:
            state.withLock { $0 = ("locked", false) }
        case .mount:
            state.withLock { $0.mounted = true }
        case .unmount:
            state.withLock { $0.mounted = false }
        default: break
        }
        return MockTransport.defaultResult(r)
    }
}

/// The mock transport encodes `DaemonError` thrown by a handler as a reply with that error.
extension MockTransport {
    fileprivate func useDaemon(_ d: StatefulDaemon) {
        setHandler { try d.handle($0) }
    }
}

@MainActor
private func makeVM(_ vault: String = "locked", biometry: BiometryStatus = .touchID) -> (
    VaultViewModel, MockTransport, MockSessionStore, StatefulDaemon, AppPreferences, MockWorkspace, AutoLockController
) {
    let d = StatefulDaemon(vault)
    let t = MockTransport()
    t.useDaemon(d)
    let s = MockSessionStore()
    s.state.withLock { $0.biometry = biometry }
    let p = AppPreferences(defaults: freshDefaults())
    p.mountPath = "/Users/me/sSync"
    let w = MockWorkspace()
    let a = AutoLockController(
        workspaceCenter: NotificationCenter(), distributedCenter: NotificationCenter(), appCenter: NotificationCenter(),
        idleSeconds: { 0 })
    let vm = VaultViewModel(transport: t, sessionStore: s, preferences: p, autoLock: a, workspace: w)
    return (vm, t, s, d, p, w, a)
}

@MainActor
@Suite("VaultViewModel")
struct VaultViewModelTests {
    @Test func startShowsScreenForEachState() async {
        for (state, screen) in [("not_configured", VaultScreen.setup), ("locked", .locked), ("unlocked", .unlocked)] {
            let (vm, t, _, _, _, _, a) = makeVM(state)
            await vm.start()
            #expect(vm.screen == screen)
            #expect(t.methods.first == "status")
            #expect(a.isArmed == (state == "unlocked"))
            a.stop()
        }
    }

    @Test func durablePolicyAndNetworkAreAppliedBeforeManualRun() async {
        let (vm, t, _, _, prefs, _, autoLock) = makeVM()
        defer { autoLock.stop() }
        prefs.durableQueuePaused = true
        prefs.durableQueueWiFiLANOnly = true
        await vm.start()
        await vm.updateDurableNetwork(.wifi)
        #expect(!t.requests.contains(.setNetworkClass(.wifi)))

        await vm.unlock(secret: "pw", method: .password)
        #expect(t.requests.contains(.setTransferPolicy(paused: true, wifiLanOnly: true, windows: [])))
        #expect(t.requests.contains(.setNetworkClass(.wifi)))
        #expect(!t.methods.contains("transfer_run_queue"))

        await vm.updateDurablePolicy(paused: false, wifiLANOnly: true)
        #expect(!prefs.durableQueuePaused)
        await vm.runDurableQueue(focus: VaultNode.rootID)
        #expect(Array(t.requests.suffix(4)) == [
            .setTransferPolicy(paused: false, wifiLanOnly: true, windows: []),
            .transferPolicyBlock, .setActiveFolder(folderID: VaultNode.rootID), .transferRunQueue(maxJobs: 4),
        ])
        #expect(!vm.isRunningDurableQueue)
    }

    @Test func durableStoredPolicyIsAppliedAfterCreateAndJoin() async {
        let (vm, t, _, _, prefs, _, a) = makeVM("not_configured")
        prefs.durableQueuePaused = true
        prefs.durableQueueWiFiLANOnly = true
        await vm.start()
        await vm.createVault(url: "https://s.example", token: "tok", deviceName: "Mac", password: "pw")
        #expect(t.requests.contains(.setTransferPolicy(paused: true, wifiLanOnly: true, windows: [])))
        #expect(t.requests.contains(.setNetworkClass(.unknown)))
        a.stop()

        let (vm2, t2, _, _, prefs2, _, a2) = makeVM("not_configured")
        prefs2.durableQueuePaused = true
        prefs2.durableQueueWiFiLANOnly = true
        await vm2.start()
        await vm2.joinVault(url: "https://s.example", token: "tok", deviceName: "Mac", password: "pw")
        #expect(t2.requests.contains(.setTransferPolicy(paused: true, wifiLanOnly: true, windows: [])))
        #expect(t2.requests.contains(.setNetworkClass(.unknown)))
        a2.stop()
    }

    @Test(arguments: [false, true])
    func durableLocalRowActionsSendRPCsInWritableAndReadOnlySessions(readOnly: Bool) async {
        let (vm, t, _, _, _, _, autoLock) = makeVM("unlocked")
        defer { autoLock.stop() }
        await vm.start()
        if readOnly { vm.handle(.error(DaemonError(code: .forbidden, message: "read-only"))) }
        #expect(vm.isReadOnly == readOnly)
        await vm.performDurableRowAction(allowsReadOnly: true) {
            _ = try await t.transferCancel(jobID: 7)
        }
        await vm.performDurableRowAction(allowsReadOnly: true) {
            _ = try await t.transferRemove(jobID: 8)
        }
        #expect(Array(t.requests.suffix(2)) == [.transferCancel(jobID: 7), .transferRemove(jobID: 8)])
    }

    @Test func durableReadOnlyRetryAndReplacementStayBlocked() async {
        let (vm, t, _, _, _, _, autoLock) = makeVM("unlocked")
        defer { autoLock.stop() }
        await vm.start()
        vm.handle(.error(DaemonError(code: .forbidden, message: "read-only")))
        let before = t.requests
        await vm.performDurableRowAction { _ = try await t.transferResume(jobID: 7) }
        await vm.performDurableRowAction {
            _ = try await t.transferEnqueue(localPath: "/tmp/replacement", parentID: VaultNode.rootID, name: "replacement")
        }
        #expect(t.requests == before)
    }

    @Test func durableLocalRowActionsAreBlockedWhileLocked() async {
        let (vm, t, _, _, _, _, autoLock) = makeVM("locked")
        defer { autoLock.stop() }
        await vm.start()
        let before = t.requests
        await vm.performDurableRowAction(allowsReadOnly: true) { _ = try await t.transferCancel(jobID: 7) }
        await vm.performDurableRowAction(allowsReadOnly: true) { _ = try await t.transferRemove(jobID: 8) }
        #expect(t.requests == before)
    }

    @Test func durableReadOnlyRowActionReportsCurrentSessionError() async {
        let (vm, t, _, d, _, _, autoLock) = makeVM("unlocked")
        defer { autoLock.stop() }
        await vm.start()
        vm.handle(.error(DaemonError(code: .forbidden, message: "read-only")))
        vm.dismissError()
        d.fail("transfer_remove", .internal)
        await vm.performDurableRowAction(allowsReadOnly: true) { _ = try await t.transferRemove(jobID: 8) }
        #expect(t.requests.last == .transferRemove(jobID: 8))
        #expect(vm.errorMessages.count == 1)
    }

    @Test(arguments: [false, true])
    func durableRowActionErrorAfterLockIsIgnored(allowsReadOnly: Bool) async throws {
        let (vm, _, _, _, _, _, autoLock) = makeVM("locked")
        defer { autoLock.stop() }
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)

        if allowsReadOnly {
            vm.handle(.error(DaemonError(code: .forbidden, message: "read-only")))
            vm.dismissError()
        }
        let (entered, enter) = AsyncStream<Void>.makeStream()
        let (released, release) = AsyncStream<Void>.makeStream()
        let action = Task { @MainActor in
            await vm.performDurableRowAction(allowsReadOnly: allowsReadOnly) {
                enter.yield(())
                enter.finish()
                for await _ in released { break }
                throw DaemonError(code: .locked, message: "stale")
            }
        }
        for await _ in entered { break }
        await vm.lockNow()
        release.yield(())
        release.finish()
        await action.value
        #expect(vm.vaultState == .locked)
        #expect(vm.errorMessages.isEmpty)
    }

    @Test func helperFailureShowsUnavailable() async {
        let (vm, _, _, d, _, _, a) = makeVM()
        d.fail("status", .internal)
        await vm.start()
        guard case .helperUnavailable = vm.screen else { Issue.record("expected unavailable"); return }
        #expect(vm.menuBarSymbol == "exclamationmark.triangle")
        a.stop()
    }

    @Test func menuBarSymbols() async {
        let (vm, _, _, _, _, _, a) = makeVM("locked")
        await vm.start()
        #expect(vm.menuBarSymbol == "lock.shield")
        await vm.unlock(secret: "pw", method: .password)
        #expect(vm.menuBarSymbol == "externaldrive.fill.badge.checkmark")
        vm.handle(.uploadProgress(UploadProgress(jobID: "j", phase: .uploading)))
        #expect(vm.menuBarSymbol == "arrow.triangle.2.circlepath")
        vm.handle(.uploadProgress(UploadProgress(jobID: "j", phase: .done)))
        #expect(vm.menuBarSymbol == "externaldrive.fill.badge.checkmark")
        var s = vm.status!
        s.syncing = true
        vm.handle(.stateChanged(s))
        #expect(vm.menuBarSymbol == "arrow.triangle.2.circlepath")
        a.stop()
    }

    @Test func setupProbeCreateAndJoin() async {
        let (vm, t, _, _, _, _, a) = makeVM("not_configured")
        await vm.start()
        await vm.testConnection(url: " https://s.example ", token: " tok\n")
        #expect(vm.probeResult?.vaultInitialized == true)
        #expect(t.requests.contains(.probeServer(url: "https://s.example", token: "tok")))

        await vm.createVault(url: "https://s.example", token: "tok", deviceName: "Mac", password: "pw")
        #expect(vm.pendingRecoveryKey == InitVaultResult(recoveryKey: "ABCD-EFGH", vaultID: "v1"))
        #expect(vm.screen == .locked)
        vm.confirmRecoveryKeySaved()
        #expect(vm.pendingRecoveryKey == nil)

        let (vm2, t2, _, _, _, _, a2) = makeVM("not_configured")
        await vm2.start()
        await vm2.joinVault(url: "https://s.example", token: "tok", deviceName: "Mac", password: "pw")
        #expect(t2.requests.contains(.configureAndJoin(url: "https://s.example", token: "tok", deviceName: "Mac", password: "pw")))
        #expect(vm2.screen == .locked)
        a.stop()
        a2.stop()
    }

    @Test func setupValidatesInputWithoutCallingDaemon() async {
        let (vm, t, _, _, _, _, a) = makeVM("not_configured")
        await vm.start()
        await vm.testConnection(url: "ftp://x", token: "t")
        await vm.testConnection(url: "https://x", token: "  ")
        await vm.joinVault(url: "https://x", token: "t", deviceName: "", password: "pw")
        await vm.createVault(url: "https://x", token: "t", deviceName: "Mac", password: "")
        #expect(t.methods == ["status"])
        #expect(vm.errorMessages.count == 4)
        #expect(VaultViewModel.isInsecure(url: "http://100.64.0.1:8080"))
        #expect(!VaultViewModel.isInsecure(url: "https://x"))
        a.stop()
    }

    @Test func errorsQueueAndAreNotReplaced() async {
        let (vm, _, _, d, _, _, a) = makeVM("not_configured")
        await vm.start()
        d.fail("probe_server", .unauthorized)
        await vm.testConnection(url: "https://s", token: "bad")
        let first = vm.currentError
        #expect(first?.contains("token") == true)
        vm.handle(.error(DaemonError(code: .network, message: "x")))
        #expect(vm.currentError == first)
        vm.dismissError()
        #expect(vm.currentError?.contains("reached") == true)
        a.stop()
    }

    @Test func passwordUnlockMountsSavesSessionAndOpensFinder() async {
        let (vm, t, store, _, prefs, ws, a) = makeVM("locked")
        prefs.openFinderOnUnlock = true
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        #expect(vm.screen == .unlocked)
        #expect(vm.isMounted)
        #expect(t.requests.contains(.unlockPassword(password: "pw", mountPath: "/Users/me/sSync", autoMount: true)))
        #expect(t.methods.contains("export_session_key"))
        #expect(store.savedKey == MockTransport.sessionKey)
        #expect(!store.lockedMark)
        #expect(vm.hasSavedSession)
        #expect(ws.opened == ["/Users/me/sSync"])
        #expect(a.isArmed)
        #expect(vm.storage?.totalBytes == 10)
        a.stop()
    }

    @Test func unlockWithoutRememberDoesNotExport() async {
        let (vm, t, store, _, prefs, _, a) = makeVM("locked")
        prefs.rememberWithTouchID = false
        prefs.autoMount = false
        await vm.start()
        await vm.unlock(secret: "RK-1 ", method: .recoveryKey)
        #expect(t.requests.contains(.unlockRecoveryKey(recoveryKey: "RK-1", mountPath: "/Users/me/sSync", autoMount: false)))
        #expect(!t.methods.contains("export_session_key"))
        #expect(store.savedKey == nil)
        #expect(!vm.isMounted)
        a.stop()
    }

    @Test func unlockWithoutBiometryDoesNotExport() async {
        let (vm, t, store, _, _, _, a) = makeVM("locked", biometry: .unavailable)
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        #expect(!t.methods.contains("export_session_key"))
        #expect(store.savedKey == nil)
        #expect(!vm.canUnlockWithTouchID)
        a.stop()
    }

    @Test func wrongPasswordStaysLocked() async {
        let (vm, _, store, d, _, _, a) = makeVM("locked")
        d.fail("unlock_password", .wrongPassword)
        await vm.start()
        await vm.unlock(secret: "nope", method: .password)
        #expect(vm.screen == .locked)
        #expect(vm.currentError?.contains("not correct") == true)
        #expect(store.savedKey == nil)
        a.stop()
    }

    @Test func emptySecretIsRejectedLocally() async {
        let (vm, t, _, _, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "", method: .password)
        #expect(t.methods == ["status"])
        #expect(vm.currentError != nil)
        a.stop()
    }

    @Test func touchIDUnlockUsesSavedSession() async {
        let (vm, t, store, _, _, _, a) = makeVM("locked")
        try? store.save(sessionKeyB64: MockTransport.sessionKey)
        await vm.start()
        #expect(vm.canUnlockWithTouchID)
        await vm.unlockWithTouchID()
        #expect(vm.screen == .unlocked)
        #expect(t.requests.contains(.unlockSessionKey(sessionKeyB64: MockTransport.sessionKey, mountPath: "/Users/me/sSync", autoMount: true)))
        #expect(!t.methods.contains("export_session_key"))
        a.stop()
    }

    @Test func touchIDRefusedWhenLockedMarkSet() async {
        let (vm, t, store, _, _, _, a) = makeVM("locked")
        try? store.save(sessionKeyB64: MockTransport.sessionKey)
        store.state.withLock {
            $0.deleteFails = true
            $0.lockedMark = true
        }
        await vm.start()
        #expect(!vm.canUnlockWithTouchID)
        await vm.unlockWithTouchID()
        #expect(vm.screen == .locked)
        #expect(!t.methods.contains("unlock_session_key"))
        #expect(vm.currentError?.contains("password") == true)
        a.stop()
    }

    @Test func touchIDCancelIsSilent() async {
        let (vm, t, store, _, _, _, a) = makeVM("locked")
        try? store.save(sessionKeyB64: MockTransport.sessionKey)
        store.state.withLock { $0.loadError = .userCancelled }
        await vm.start()
        await vm.unlockWithTouchID()
        #expect(vm.errorMessages.isEmpty)
        #expect(store.savedKey != nil, "a cancel keeps the saved session")
        #expect(!t.methods.contains("unlock_session_key"))
        a.stop()
    }

    @Test func touchIDKeychainFailureForgetsSession() async {
        let (vm, _, store, _, _, _, a) = makeVM("locked")
        try? store.save(sessionKeyB64: MockTransport.sessionKey)
        store.state.withLock { $0.loadError = .authenticationFailed }
        await vm.start()
        await vm.unlockWithTouchID()
        #expect(store.lockedMark)
        #expect(!vm.hasSavedSession)
        #expect(vm.screen == .locked)
        a.stop()
    }

    @Test func staleSessionKeyIsForgotten() async {
        let (vm, _, store, d, _, _, a) = makeVM("locked")
        try? store.save(sessionKeyB64: MockTransport.sessionKey)
        d.fail("unlock_session_key", .wrongPassword)
        await vm.start()
        await vm.unlockWithTouchID()
        #expect(store.savedKey == nil && store.lockedMark)
        #expect(!vm.canUnlockWithTouchID)
        #expect(vm.currentError?.contains("password") == true)
        a.stop()
    }

    @Test func lockNowKeepsTouchIDSession() async {
        let (vm, t, store, _, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        await vm.lockNow()
        #expect(t.methods.last(where: { $0 == "lock" }) != nil)
        #expect(vm.screen == .locked)
        #expect(!vm.isMounted)
        #expect(store.savedKey != nil && !store.lockedMark)
        #expect(vm.canUnlockWithTouchID)
        #expect(!a.isArmed)
        a.stop()
    }

    @Test func lockAndRequirePasswordErasesSession() async {
        let (vm, t, store, _, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        await vm.lockAndRequirePassword()
        #expect(t.methods.contains("lock"))
        #expect(store.savedKey == nil)
        #expect(store.lockedMark)
        #expect(!vm.canUnlockWithTouchID)
        #expect(!vm.sessionRevokeFailed)
        #expect(vm.screen == .locked)
        a.stop()
    }

    @Test func lockedMarkRefusesSessionWhenKeychainDeleteFails() async {
        let (vm, _, store, _, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        store.state.withLock { $0.deleteFails = true }
        await vm.lockAndRequirePassword()
        #expect(store.savedKey != nil, "deletion failed")
        #expect(store.lockedMark)
        #expect(!vm.hasSavedSession)
        #expect(!vm.sessionRevokeFailed)
        a.stop()
    }

    @Test func revokeFailureIsReportedWhenBothStepsFail() async {
        let (vm, _, store, _, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        store.state.withLock {
            $0.deleteFails = true
            $0.markFails = true
        }
        await vm.lockAndRequirePassword()
        #expect(vm.sessionRevokeFailed)
        #expect(vm.screen == .locked)
        a.stop()
    }

    @Test func busyLockRetriesAfterFloorWithoutReplacingHelperOrLyingAboutLock() async {
        let (vm, t, _, d, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        let firstBusyAt = Mutex<ContinuousClock.Instant?>(nil)
        let lockCalls = Mutex(0)
        t.setHandler { request in
            if case .lock = request {
                let call = lockCalls.withLock { value -> Int in value += 1; return value }
                if call == 1 {
                    firstBusyAt.withLock { $0 = .now }
                    throw DaemonError(code: .uploadBusy, message: "busy", retryAfterMs: 30)
                }
            }
            return try d.handle(request)
        }
        await vm.lockNow()
        let elapsed = firstBusyAt.withLock { $0?.duration(to: .now) }
        #expect(elapsed ?? .zero >= .milliseconds(30))
        #expect(lockCalls.withLock { $0 } == 2)
        #expect(t.stopCount == 0, "the helper owns the only copy of the RAM stage")
        #expect(vm.screen == .locked)
        a.stop()
    }

    @Test(arguments: [DaemonErrorCode.rateLimited, .uploadBusy])
    func refusedLockPreservesHelperUntilCompletion(code: DaemonErrorCode) async {
        let (vm, t, _, d, _, _, a) = makeVM("locked")
        defer { a.stop() }
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        let refusing = Mutex(true)
        t.setHandler { request in
            if case .lock = request, refusing.withLock({ $0 }) {
                throw DaemonError(code: code, message: "refused", retryAfterMs: 30)
            }
            return try d.handle(request)
        }
        let before = t.methods.filter { $0 == "lock" }.count
        await vm.lockNow()
        #expect(t.methods.filter { $0 == "lock" }.count - before == (code == .uploadBusy ? 2 : 1))
        #expect(vm.screen == .recoveryRequired && vm.vaultState == .unlocked)
        #expect(t.stopCount == 0)
        refusing.withLock { $0 = false }
        await vm.unlock(secret: "pw", method: .password)
        #expect(vm.screen == .unlocked && !vm.recoveryAuthenticationRequired)
        await vm.lockNow()
        #expect(vm.screen == .locked)
    }

    @Test(arguments: [DaemonErrorCode.rateLimited, .uploadBusy])
    func persistentRefusedLockIsBoundedAndLaterLockResumes(code: DaemonErrorCode) async throws {
        let (vm, t, _, d, _, _, a) = makeVM("locked")
        defer { a.stop() }
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        let busy = code == .uploadBusy
        let retryAfterMs: UInt64 = busy ? 200 : 5_000
        let refusing = Mutex(true)
        let sentAt = Mutex<[ContinuousClock.Instant]>([])
        t.setHandler { request in
            if case .lock = request {
                sentAt.withLock { $0.append(.now) }
                if refusing.withLock({ $0 }) {
                    throw DaemonError(code: code, message: "refused", retryAfterMs: retryAfterMs)
                }
            }
            return try d.handle(request)
        }
        let perAttempt = busy ? 2 : 1

        let started = ContinuousClock.now
        await vm.lockNow()
        let elapsed = started.duration(to: .now)
        var sends = sentAt.withLock { $0 }
        #expect(sends.count == perAttempt)
        if busy {
            #expect(sends[0].duration(to: sends[1]) >= .milliseconds(Int64(retryAfterMs)))
        } else {
            #expect(elapsed < .milliseconds(Int64(retryAfterMs)), "rate_limited lock is reported, not waited out")
        }
        #expect(vm.screen == .recoveryRequired && vm.vaultState == .unlocked && vm.recoveryAuthenticationRequired)
        #expect(vm.errorMessages.count == 1)
        #expect(vm.errorMessages.last?.contains(busy ? "busy with other uploads" : "rate limiting requests") == true)
        #expect(t.stopCount == 0)

        // Still refused well past the stated delay: nothing retries in the background.
        try await Task.sleep(for: .milliseconds(350))
        #expect(sentAt.withLock { $0.count } == perAttempt)

        await vm.lockNow()
        sends = sentAt.withLock { $0 }
        #expect(sends.count == perAttempt * 2, "each explicit lock is separately bounded")
        if busy { #expect(sends[2].duration(to: sends[3]) >= .milliseconds(Int64(retryAfterMs))) }
        #expect(vm.screen == .recoveryRequired && vm.vaultState == .unlocked)
        #expect(t.stopCount == 0)

        refusing.withLock { $0 = false }
        await vm.lockNow()
        #expect(sentAt.withLock { $0.count } == perAttempt * 2 + 1)
        #expect(vm.screen == .locked && vm.vaultState == .locked && !vm.recoveryAuthenticationRequired)
        #expect(t.stopCount == 0)
    }

    @Test func busyLockWithoutStatedDelayIsNotRetried() async {
        let (vm, t, _, d, _, _, a) = makeVM("locked")
        defer { a.stop() }
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        d.fail("lock", .uploadBusy)
        await vm.lockNow()
        #expect(t.methods.filter { $0 == "lock" }.count == 1)
        #expect(vm.screen == .recoveryRequired && vm.vaultState == .unlocked)
        #expect(t.stopCount == 0)
    }

    @Test func failedLockKeepsHelperAndDoesNotClaimVaultLocked() async {
        let (vm, t, _, d, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        d.fail("lock", .internal)
        await vm.lockNow()
        #expect(t.stopCount == 0)
        #expect(vm.vaultState == .unlocked)
        #expect(vm.errorMessages.count == 1)
        a.stop()
    }

    @Test func refusedLockFencesMountAndReconfigurationUntilAuthenticatedRecovery() async {
        let (vm, t, _, d, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        d.fail("lock", .uploadBusy)
        await vm.lockNow(reason: .screenLocked)
        #expect(vm.screen == .recoveryRequired)
        #expect(vm.vaultState == .unlocked, "the app must not claim the helper erased its key")
        let before = t.requests.count
        await vm.mount()
        #expect(t.requests.count == before, "ordinary mount is fenced")
        await #expect(throws: DaemonError(code: .unauthorized,
            message: "Authenticate to recover the pending vault lock before continuing.")) {
            try await vm.transport.send(.mount(mountPath: "/Users/me/sSync"))
        }
        vm.transport.stop()
        #expect(t.stopCount == 0, "the fenced transport must not terminate the stage-owning helper")
        #expect(!(await vm.updateConnection(url: "https://new.example", token: "t", deviceName: "Mac")))
        #expect(!t.requests.contains { if case .updateConnection = $0 { true } else { false } })

        await vm.unlock(secret: "pw", method: .password)
        #expect(vm.screen == .unlocked)
        #expect(vm.recoveryAuthenticationRequired == false)
        #expect(t.requests.contains(.unlockPassword(
            password: "pw", mountPath: "/Users/me/sSync", autoMount: false, mountMode: .folder)))
        a.stop()
    }

    @Test(arguments: [false, true])
    func busyUnmountPreservesStatusMetadata(mounted: Bool) async throws {
        let (vm, t, _, _, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        let previousPath = vm.status?.mountPath
        let previousMode = vm.status?.mountMode
        let reported = DaemonStatus(vaultState: .unlocked, mounted: mounted,
            serverURL: "https://s", deviceName: "Mac", headSeq: 73, pendingUploads: 2,
            syncing: true, storage: StorageStats(pinnedBytes: 11, cacheBytes: 22, thumbBytes: 33, indexBytes: 44),
            freeBytes: 12345, spaceReserveBytes: 678, pinCount: 9,
            maxUploadBps: 234, maxDownloadBps: 567, readOnly: true)
        let json = String(decoding: try JSONEncoder().encode(reported), as: UTF8.self)
        t.setHandler { request in
            if case .unmount = request {
                throw DaemonError(code: .uploadBusy, message: "busy", retryAfterMs: 1000)
            }
            if case .status = request {
                return json
            }
            return MockTransport.defaultResult(request)
        }
        await vm.unmount()
        var expected = reported
        expected.mountPath = mounted ? previousPath : nil
        expected.mountMode = mounted ? previousMode : nil
        #expect(vm.status == expected, "all metadata survives; only missing live mount fields are merged")
        #expect(vm.isMounted == mounted)
        #expect(vm.unmountLeftPendingStage)
        if !mounted {
            #expect(vm.infoMessage?.contains("staged changes are still pending upload") == true)
        }
        a.stop()
    }

    @Test func autoLockTriggersLock() async throws {
        let (vm, t, store, _, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        a.handle(.sleep)
        for _ in 0..<100 where vm.screen != .locked { try await Task.sleep(for: .milliseconds(10)) }
        #expect(vm.screen == .locked)
        #expect(t.methods.contains("lock"))
        #expect(store.savedKey != nil, "auto-lock keeps the Touch ID session")
        a.stop()
    }

    @Test func preferencesFlowIntoAutoLock() async {
        let (vm, _, store, _, prefs, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        prefs.lockOnSleep = false
        prefs.lockOnScreenLock = false
        prefs.idleTimeout = .oneHour
        prefs.rememberWithTouchID = false
        vm.preferencesChanged()
        #expect(!a.lockOnSleep && !a.lockOnScreenLock && a.idleTimeout == .oneHour)
        #expect(store.savedKey == nil && store.lockedMark, "turning Touch ID off forgets the session")
        a.stop()
    }

    @Test func syncNowUpdatesHead() async {
        let (vm, t, _, _, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        await vm.syncNow()
        #expect(t.methods.contains("sync_now"))
        #expect(vm.lastSync?.appliedRecords == 3)
        #expect(vm.status?.headSeq == 20)
        vm.handle(.syncUpdate(SyncResult(headSeq: 25, appliedRecords: 1, rejectedRecords: 0, changed: true)))
        #expect(vm.status?.headSeq == 25)
        a.stop()
    }

    @Test func mountToggleAndFinder() async {
        let (vm, t, _, _, prefs, ws, a) = makeVM("locked")
        prefs.autoMount = false
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        #expect(!vm.isMounted)
        await vm.openInFinder()
        #expect(t.requests.contains(.mount(mountPath: "/Users/me/sSync")))
        #expect(vm.isMounted)
        #expect(ws.opened == ["/Users/me/sSync"])
        await vm.toggleMount()
        #expect(t.methods.contains("unmount"))
        #expect(!vm.isMounted)
        vm.handle(.mountChanged(MountChanged(mounted: true, mountPath: "/Volumes/x")))
        #expect(vm.isMounted && vm.mountPath == "/Volumes/x")
        a.stop()
    }

    @Test func unlockAndMountSendPreferredMountMode() async {
        let (vm, t, _, _, prefs, _, a) = makeVM("locked")
        prefs.mountMode = .drive
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        #expect(t.requests.contains(
            .unlockPassword(password: "pw", mountPath: "/Users/me/sSync", autoMount: true, mountMode: .drive)))
        #expect(vm.status?.mountMode == .drive)
        #expect(!vm.mountSettingsChanged)
        await vm.unmount()
        prefs.mountMode = .folder
        await vm.mount()
        #expect(t.requests.last == .mount(mountPath: "/Users/me/sSync", mountMode: .folder))
        #expect(vm.status?.mountMode == .folder)
        a.stop()
    }

    @Test func remountAppliesNewModeAndPath() async {
        let (vm, t, _, _, prefs, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        #expect(vm.isMounted && vm.status?.mountMode == .folder)
        #expect(!vm.mountSettingsChanged)

        prefs.mountMode = .drive
        #expect(vm.mountSettingsChanged)
        let before = t.requests.count
        await vm.remount()
        #expect(Array(t.requests.dropFirst(before)) == [.unmount, .mount(mountPath: "/Users/me/sSync", mountMode: .drive)])
        #expect(vm.isMounted && vm.status?.mountMode == .drive)
        #expect(!vm.mountSettingsChanged)

        prefs.mountPath = "/Users/me/Other"
        #expect(vm.mountSettingsChanged)
        await vm.remount()
        #expect(t.requests.suffix(2) == [.unmount, .mount(mountPath: "/Users/me/Other", mountMode: .drive)])
        #expect(vm.mountPath == "/Users/me/Other")
        #expect(!vm.mountSettingsChanged)
        a.stop()
    }

    @Test func remountWhenUnmountedOnlyMounts() async {
        let (vm, t, _, _, prefs, _, a) = makeVM("locked")
        prefs.autoMount = false
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        #expect(!vm.isMounted)
        prefs.mountMode = .drive
        #expect(!vm.mountSettingsChanged, "nothing to apply while unmounted")
        let before = t.requests.count
        await vm.remount()
        #expect(Array(t.requests.dropFirst(before)) == [.mount(mountPath: "/Users/me/sSync", mountMode: .drive)])
        #expect(vm.isMounted)
        a.stop()
    }

    @Test func remountDoesNothingWhileLocked() async {
        let (vm, t, _, _, _, _, a) = makeVM("locked")
        await vm.start()
        let before = t.requests.count
        await vm.remount()
        #expect(t.requests.count == before)
        a.stop()
    }

    @Test func remountStopsWhenUnmountFails() async {
        let (vm, t, _, d, prefs, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        prefs.mountMode = .drive
        d.fail("unmount", .io)
        await vm.remount()
        #expect(!t.methods.contains("mount"))
        #expect(vm.isMounted && vm.mountSettingsChanged)
        #expect(vm.currentError != nil)
        a.stop()
    }

    @Test func mountSettingsChangedIgnoresFieldsOlderHelpersOmit() async {
        let (vm, t, _, d, prefs, _, a) = makeVM("locked")
        t.setHandler { r in
            switch r {
            case .unlockPassword:
                d.state.withLock { $0 = ("unlocked", true) }
                return #"{"mounted":true,"head_seq":12}"#
            case .status:
                let s = d.state.withLock { $0 }
                return #"{"vault_state":"\#(s.vault)","mounted":\#(s.mounted),"head_seq":12,"pending_uploads":0,"syncing":false}"#
            default:
                return try d.handle(r)
            }
        }
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        vm.handle(.stateChanged(DaemonStatus(vaultState: .unlocked, mounted: true, mountPath: nil, mountMode: nil)))
        prefs.mountMode = .drive
        prefs.mountPath = "/elsewhere"
        #expect(!vm.mountSettingsChanged)
        vm.handle(.mountChanged(MountChanged(mounted: true, mountPath: "/Users/me/sSync", mountMode: .drive)))
        #expect(vm.mountSettingsChanged, "path differs")
        prefs.mountPath = "/Users/me/sSync"
        #expect(!vm.mountSettingsChanged)
        vm.handle(.mountChanged(MountChanged(mounted: false, mountPath: nil)))
        #expect(!vm.mountSettingsChanged)
        a.stop()
    }

    @Test func touchIDUnlockSendsMountMode() async throws {
        let (vm, t, s, _, prefs, _, a) = makeVM("locked")
        try s.save(sessionKeyB64: MockTransport.sessionKey)
        prefs.mountMode = .drive
        await vm.start()
        await vm.unlockWithTouchID()
        #expect(t.requests.contains(
            .unlockSessionKey(sessionKeyB64: MockTransport.sessionKey, mountPath: "/Users/me/sSync", autoMount: true,
                mountMode: .drive)))
        a.stop()
    }

    @Test func uploadChecksConflictsThenUploadsEachFile() async throws {
        let (vm, t, _, _, prefs, _, a) = makeVM("locked")
        prefs.remoteUploadDir = "/Inbox"
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)

        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ssync-up-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let file = dir.appendingPathComponent("a.txt")
        try Data("x".utf8).write(to: file)
        defer { try? FileManager.default.removeItem(at: dir) }

        await vm.upload([file, URL(string: "https://not-a-file")!])
        #expect(t.requests.contains(
            .checkUploadConflicts(localPaths: [file.path], parentID: nil, remoteDir: "/Inbox", sync: false)))
        let uploads = t.requests.filter { $0.method == "upload_file" }
        #expect(uploads.count == 1)
        guard case .uploadFile(let path, let parent, let remote, let rel, let policy, let thumbs, let job) = uploads.first
        else { Issue.record("no upload"); a.stop(); return }
        #expect(path == file.path && parent == nil && remote == "/Inbox" && rel == "a.txt")
        #expect(policy == .keepBoth && thumbs)
        #expect(vm.transfers.map(\.id) == [job])
        #expect(vm.transfers.first?.status == .completed(overwritten: false))
        #expect(!t.methods.contains("import_folder"))
        #expect(vm.status?.headSeq == 22)
        #expect(!vm.isUploading && !vm.hasActiveTransfers)
        #expect(vm.uploadProgress?.phase == .done)
        #expect(vm.infoMessage?.contains("Uploaded 1 file") == true)
        a.stop()
    }

    @Test func prepareUploadWithoutConflictsUploadsImmediately() async {
        let (vm, t, _, _, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        let urls = [URL(fileURLWithPath: "/tmp/x/one.jpg"), URL(fileURLWithPath: "/tmp/x/two.jpg")]
        await vm.prepareUpload(urls, parentID: "P1", folderName: "Fotos")
        #expect(t.requests.contains(
            .checkUploadConflicts(localPaths: ["/tmp/x/one.jpg", "/tmp/x/two.jpg"], parentID: "P1", remoteDir: nil)))
        #expect(vm.pendingConflictBatch == nil)
        let uploads = t.requests.compactMap { r -> (String, String?, ConflictPolicy)? in
            if case .uploadFile(let p, let parent, _, _, let policy, _, _) = r { return (p, parent, policy) }
            return nil
        }
        #expect(uploads.map(\.0) == ["/tmp/x/one.jpg", "/tmp/x/two.jpg"])
        #expect(uploads.allSatisfy { $0.1 == "P1" && $0.2 == .keepBoth })
        #expect(vm.transfers.count == 2)
        #expect(vm.transfers.allSatisfy { $0.destinationName == "Fotos" && $0.parentID == "P1" })
        #expect(vm.completedTransfersCount == 2)
        #expect(vm.overallTransferProgress.filesDone == 2 && vm.overallTransferProgress.fraction == 1)
        a.stop()
    }

    @Test func prepareUploadWithNoItemsSaysSo() async {
        let (vm, t, _, _, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        t.setHandler { r in
            if case .checkUploadConflicts = r {
                return #"{"parent_id":null,"total_files":0,"total_bytes":0,"items":[],"conflicts":[]}"#
            }
            return MockTransport.defaultResult(r)
        }
        await vm.prepareUpload([URL(fileURLWithPath: "/tmp/empty")], parentID: "P")
        #expect(vm.infoMessage == "No uploadable files found.")
        #expect(!t.methods.contains("upload_file"))
        #expect(vm.transfers.isEmpty)
        a.stop()
    }

    /// A VM whose conflict check reports `b.txt` (same name) and `c` (kind mismatch) as duplicates.
    private func conflictVM() async -> (VaultViewModel, MockTransport, AutoLockController) {
        let (vm, t, _, d, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        t.setHandler { r in
            if case .checkUploadConflicts(let paths, let parent, _, _) = r {
                return MockTransport.conflictCheck(
                    paths: paths, parent: parent,
                    conflicts: [
                        MockTransport.conflict("/l/b.txt"), MockTransport.conflict("/l/c", kind: "kind_mismatch"),
                        MockTransport.conflict("/l/d.txt", identical: true),
                    ])
            }
            return try d.handle(r)
        }
        let urls = ["/l/a.txt", "/l/b.txt", "/l/c", "/l/d.txt"].map { URL(fileURLWithPath: $0) }
        await vm.prepareUpload(urls, parentID: "P", folderName: "Docs")
        return (vm, t, a)
    }

    @Test func conflictsHoldTheBatchUntilConfirmed() async {
        let (vm, t, a) = await conflictVM()
        let batch = try! #require(vm.pendingConflictBatch)
        #expect(batch.parentID == "P" && batch.targetFolderName == "Docs")
        #expect(batch.items.count == 4 && batch.conflicts.count == 3)
        #expect(batch.newFilesCount == 1)
        #expect(batch.conflicts[1].conflictKind == .kindMismatch && batch.conflicts[1].allowedPolicies == [.skip])
        #expect(batch.defaultDecisions == ["b.txt": .keepBoth, "c": .skip, "d.txt": .skip])
        #expect(!t.methods.contains("upload_file"), "nothing is uploaded before the user decides")
        #expect(vm.transfers.isEmpty)
        let o = batch.outcome(["b.txt": .overwrite, "c": .overwrite, "d.txt": .keepBoth])
        #expect(o.upload == 3 && o.overwrite == 1 && o.keepBoth == 1 && o.skip == 1)
        a.stop()
    }

    @Test func confirmConflictResolutionAppliesEachDecision() async {
        let (vm, t, a) = await conflictVM()
        // "c" asks for overwrite but a kind mismatch can only be skipped.
        await vm.confirmConflictResolution(["b.txt": .overwrite, "c": .overwrite, "d.txt": .skip])
        #expect(vm.pendingConflictBatch == nil)
        let uploads = t.requests.compactMap { r -> (String, ConflictPolicy)? in
            if case .uploadFile(let p, _, _, _, let policy, _, _) = r { return (p, policy) }
            return nil
        }
        #expect(uploads.map(\.0) == ["/l/a.txt", "/l/b.txt"])
        #expect(uploads.map(\.1) == [.keepBoth, .overwrite])
        let byName = Dictionary(uniqueKeysWithValues: vm.transfers.map { ($0.fileName, $0.status) })
        #expect(byName["a.txt"] == .completed(overwritten: false))
        #expect(byName["b.txt"] == .completed(overwritten: true))
        #expect(byName["c"] == .skipped)
        #expect(byName["d.txt"] == .skipped)
        #expect(vm.infoMessage?.contains("1 overwritten") == true)
        #expect(vm.infoMessage?.contains("2 skipped") == true)
        a.stop()
    }

    @Test func confirmConflictResolutionUploadsRemainingFilesAfterSheetDismissClearsPendingBatch() async throws {
        let (vm, t, a) = await conflictVM()
        let capturedBatch = try #require(vm.pendingConflictBatch)
        // Simulate SwiftUI `.sheet(item: $vm.pendingConflictBatch)` setting the binding to nil on dismiss
        // right before the async Task executes `confirmConflictResolution`.
        vm.pendingConflictBatch = nil
        let skipAll: [String: ConflictPolicy] = ["b.txt": .skip, "c": .skip, "d.txt": .skip]
        await vm.confirmConflictResolution(skipAll, batch: capturedBatch)
        // Duplicate resolution must also be idempotent if triggered twice for the same batch ID.
        await vm.confirmConflictResolution(skipAll, batch: capturedBatch)
        let uploads = t.requests.compactMap { r -> String? in
            if case .uploadFile(let p, _, _, _, _, _, _) = r { return p }
            return nil
        }
        #expect(uploads == ["/l/a.txt"], "non-conflicting file in the existing folder must still upload")
        let byName = Dictionary(uniqueKeysWithValues: vm.transfers.map { ($0.fileName, $0.status) })
        #expect(byName["a.txt"] == .completed(overwritten: false))
        #expect(byName["b.txt"] == .skipped)
        #expect(byName["c"] == .skipped)
        #expect(byName["d.txt"] == .skipped)
        a.stop()
    }

    @Test func conflictConfirmationRefusesWhenTokenBecameReadOnly() async {
        let (vm, t, a) = await conflictVM()
        vm.handle(.error(DaemonError(code: .forbidden, message: "read-only")))
        let before = t.methods.filter { $0 == "upload_file" }.count
        await vm.confirmConflictResolution([:])
        #expect(vm.isReadOnly)
        #expect(vm.pendingConflictBatch != nil, "keep the unresolved batch available")
        #expect(t.methods.filter { $0 == "upload_file" }.count == before)
        a.stop()
    }

    @Test func confirmKeepBothWhenNoDecision() async {
        let (vm, t, a) = await conflictVM()
        await vm.confirmConflictResolution([:])
        let policies = t.requests.compactMap { r -> ConflictPolicy? in
            if case .uploadFile(_, _, _, _, let policy, _, _) = r { return policy }
            return nil
        }
        #expect(policies == [.keepBoth, .keepBoth, .keepBoth])
        a.stop()
    }

    @Test func cancelPendingConflictBatchUploadsNothing() async {
        let (vm, t, a) = await conflictVM()
        vm.cancelPendingConflictBatch()
        #expect(vm.pendingConflictBatch == nil)
        await vm.confirmConflictResolution([:])
        #expect(!t.methods.contains("upload_file"))
        #expect(vm.transfers.isEmpty)
        a.stop()
    }

    @Test func secondUploadWhileConflictsPendingIsRefused() async {
        let (vm, t, a) = await conflictVM()
        let checks = t.methods.filter { $0 == "check_upload_conflicts" }.count
        await vm.prepareUpload([URL(fileURLWithPath: "/l/z.txt")], parentID: "P")
        #expect(t.methods.filter { $0 == "check_upload_conflicts" }.count == checks)
        #expect(vm.currentError != nil)
        a.stop()
    }

    /// Holds `upload_file` replies until released, so tests can inspect a running transfer.
    private final class Gate: @unchecked Sendable {
        let open = Mutex(false)
        let entered = Mutex(0)
        func wait() {
            entered.withLock { $0 += 1 }
            while !open.withLock({ $0 }) { usleep(1000) }
        }
    }

    private func gatedVM(failFirst: Bool = false) async -> (VaultViewModel, MockTransport, Gate, AutoLockController) {
        let (vm, t, _, d, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        let gate = Gate()
        let calls = Mutex(0)
        t.setHandler { r in
            if case .uploadFile = r {
                let n = calls.withLock { c -> Int in
                    c += 1
                    return c
                }
                if failFirst && n == 1 { throw DaemonError(code: .io, message: "") }
                if !failFirst { gate.wait() }
            }
            return try d.handle(r)
        }
        return (vm, t, gate, a)
    }

    @Test func liveProgressEventsUpdateTheMatchingTransfer() async throws {
        let (vm, _, gate, a) = await gatedVM()
        let task = Task { await vm.prepareUpload([URL(fileURLWithPath: "/l/big.mov")], parentID: "P") }
        for _ in 0..<400 where gate.entered.withLock({ $0 }) == 0 { try await Task.sleep(for: .milliseconds(5)) }
        let id = try #require(vm.transfers.first?.id)
        #expect(vm.transfers.first?.status == .preparing)
        #expect(vm.hasActiveTransfers && vm.activeTransfers.count == 1)
        vm.handle(.uploadProgress(UploadProgress(
            jobID: id, phase: .uploading, filesDone: 0, filesTotal: 1, bytesDone: 40, bytesTotal: 100,
            bytesPerSecond: 20, fileName: "big.mov")))
        #expect(vm.transfers[0].status == .uploading)
        #expect(vm.transfers[0].bytesDone == 40 && vm.transfers[0].fraction == 0.4)
        #expect(vm.transfers[0].etaSeconds == 3)
        let o = vm.overallTransferProgress
        #expect(o.fraction == 0.4 && o.bytesPerSecond == 20 && o.etaSeconds == 3 && o.currentFileName == "big.mov")
        // Events for other jobs leave it alone.
        vm.handle(.uploadProgress(UploadProgress(jobID: "other", phase: .committing, bytesDone: 99, bytesTotal: 100)))
        #expect(vm.transfers[0].bytesDone == 40)
        gate.open.withLock { $0 = true }
        await task.value
        #expect(vm.transfers[0].status == .completed(overwritten: false))
        #expect(vm.transfers[0].fraction == 1)
        a.stop()
    }

    @Test func cancelTransferQueuedAndActive() async throws {
        let (vm, t, gate, a) = await gatedVM()
        let urls = ["/l/1.txt", "/l/2.txt", "/l/3.txt"].map { URL(fileURLWithPath: $0) }
        let task = Task { await vm.prepareUpload(urls, parentID: "P") }
        for _ in 0..<400 where gate.entered.withLock({ $0 }) == 0 { try await Task.sleep(for: .milliseconds(5)) }
        let ids = vm.transfers.map(\.id)
        #expect(ids.count == 3)
        await vm.cancelTransfer(id: ids[2])
        #expect(vm.transfers[2].status == .cancelled)
        #expect(!t.requests.contains(.cancelUpload(jobID: ids[2])), "a queued file is dropped locally")
        await vm.cancelTransfer(id: ids[0])
        #expect(t.requests.contains(.cancelUpload(jobID: ids[0])))
        #expect(vm.transfers[0].status == .cancelled)
        gate.open.withLock { $0 = true }
        await task.value
        let sent = t.requests.compactMap { r -> String? in
            if case .uploadFile(let p, _, _, _, _, _, _) = r { return p }
            return nil
        }
        #expect(sent == ["/l/1.txt", "/l/2.txt"], "the cancelled queued file never starts")
        #expect(vm.transfers[1].status == .completed(overwritten: false))
        #expect(vm.transfers[2].status == .cancelled)
        a.stop()
    }

    @Test func cancelAllTransfers() async throws {
        let (vm, t, gate, a) = await gatedVM()
        let urls = ["/l/1.txt", "/l/2.txt"].map { URL(fileURLWithPath: $0) }
        let task = Task { await vm.prepareUpload(urls, parentID: "P") }
        for _ in 0..<400 where gate.entered.withLock({ $0 }) == 0 { try await Task.sleep(for: .milliseconds(5)) }
        await vm.cancelAllTransfers()
        #expect(t.requests.contains(.cancelUpload(jobID: nil)))
        #expect(vm.transfers.allSatisfy { $0.status == .cancelled })
        #expect(!vm.hasActiveTransfers)
        gate.open.withLock { $0 = true }
        await task.value
        #expect(t.methods.filter { $0 == "upload_file" }.count == 1)
        a.stop()
    }

    @Test func forbiddenUploadStopsRemainingQueuedFiles() async {
        let (vm, t, _, d, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        t.setHandler { r in
            if case .uploadFile = r { throw DaemonError(code: .forbidden, message: "read-only") }
            return try d.handle(r)
        }
        await vm.prepareUpload(["/l/one.txt", "/l/two.txt"].map { URL(fileURLWithPath: $0) }, parentID: "P")
        #expect(vm.isReadOnly)
        #expect(t.methods.filter { $0 == "upload_file" }.count == 1)
        #expect(vm.transfers.filter { $0.status == .queued }.count == 1)
        a.stop()
    }

    @Test func failedUploadRetryIsRefusedWhenReadOnly() async {
        let (vm, t, _, a) = await gatedVM(failFirst: true)
        await vm.prepareUpload([URL(fileURLWithPath: "/l/f.txt")], parentID: "P")
        let failed = try! #require(vm.transfers.first)
        guard case .failed = failed.status else { Issue.record("expected failure"); a.stop(); return }
        vm.handle(.error(DaemonError(code: .forbidden, message: "read-only")))
        await vm.retryTransfer(id: failed.id)
        #expect(vm.isReadOnly)
        #expect(vm.transfers.count == 1 && vm.transfers[0].id == failed.id)
        #expect(t.methods.filter { $0 == "upload_file" }.count == 1)
        a.stop()
    }

    @Test func failedTransferCanBeRetriedAndCleared() async {
        let (vm, t, _, a) = await gatedVM(failFirst: true)
        await vm.prepareUpload([URL(fileURLWithPath: "/l/f.txt")], parentID: "P")
        let first = vm.transfers[0]
        guard case .failed = first.status else { Issue.record("expected failure"); a.stop(); return }
        #expect(vm.failedTransfersCount == 1)
        #expect(vm.currentError?.contains("Retry") == true)
        await vm.retryTransfer(id: first.id)
        #expect(vm.transfers.count == 1)
        #expect(vm.transfers[0].id != first.id, "a retry uses a new job id")
        #expect(vm.transfers[0].status == .completed(overwritten: false))
        #expect(t.methods.filter { $0 == "upload_file" }.count == 2)
        await vm.retryTransfer(id: vm.transfers[0].id)
        #expect(t.methods.filter { $0 == "upload_file" }.count == 2, "completed transfers are not retried")
        vm.clearFinishedTransfers()
        #expect(vm.transfers.isEmpty)
        a.stop()
    }

    @Test func lockWipesTransfersAndPendingConflicts() async throws {
        let (vm, _, a) = await conflictVM()
        #expect(vm.pendingConflictBatch != nil)
        await vm.lockNow()
        #expect(vm.pendingConflictBatch == nil)
        #expect(vm.transfers.isEmpty)

        let (vm2, _, a2) = await conflictVM()
        await vm2.confirmConflictResolution([:])
        #expect(!vm2.transfers.isEmpty)
        vm2.handle(.stateChanged(DaemonStatus(vaultState: .locked)))
        #expect(vm2.transfers.isEmpty && vm2.pendingConflictBatch == nil)
        a.stop()
        a2.stop()
    }

    @Test func resetWipesTransfers() async {
        let (vm, _, a) = await conflictVM()
        await vm.resetLocalVault()
        #expect(vm.pendingConflictBatch == nil && vm.transfers.isEmpty)
        a.stop()
    }

    @Test func uploadWhileLockedIsRefused() async {
        let (vm, t, _, _, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.upload([URL(fileURLWithPath: "/tmp")])
        await vm.prepareUpload([URL(fileURLWithPath: "/tmp")], parentID: "P")
        #expect(!t.methods.contains("check_upload_conflicts"))
        #expect(!t.methods.contains("upload_file"))
        #expect(vm.currentError != nil)
        a.stop()
    }

    @Test func forbiddenServerStatsMarksReadOnly() async {
        let (vm, t, _, d, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        t.setHandler { r in
            if case .serverStats = r { throw DaemonError(code: .forbidden, message: "read-only") }
            return try d.handle(r)
        }
        await vm.refreshServerStats()
        #expect(vm.isReadOnly)
        #expect(vm.serverStatsError?.contains("read-only") == true)
        a.stop()
    }

    @Test func uploadFailureReported() async throws {
        let (vm, _, _, d, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        d.fail("upload_file", .noSpace)
        await vm.upload([URL(fileURLWithPath: NSTemporaryDirectory())])
        #expect(vm.uploadProgress?.phase == .failed)
        guard case .failed(let message) = vm.transfers.first?.status else {
            Issue.record("expected a failed transfer"); a.stop(); return
        }
        #expect(message.contains("full"))
        #expect(vm.currentError?.contains("could not be uploaded") == true)

        d.fail("check_upload_conflicts", .network)
        await vm.upload([URL(fileURLWithPath: NSTemporaryDirectory())])
        #expect(vm.errorMessages.contains { $0.contains("reached") })
        a.stop()
    }

    @Test func uploadProgressEventsIgnoredWhileLocked() async {
        let (vm, _, _, _, _, _, a) = makeVM("locked")
        await vm.start()
        vm.handle(.uploadProgress(UploadProgress(jobID: "j", phase: .uploading)))
        #expect(vm.uploadProgress == nil)
        a.stop()
    }

    @Test func lockedErrorMovesToLockedPage() async {
        let (vm, _, _, d, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        d.fail("sync_now", .locked)
        await vm.syncNow()
        #expect(vm.screen == .locked)
        a.stop()
    }

    @Test func lockAndUnlockClearsCautionAndDeduplicatesDismiss() async {
        let (vm, _, _, _, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        await vm.lockNow()
        // Duplicate `.locked` completions arriving after the vault is already locked must be ignored,
        // and any repeated warning that did get queued must dismiss cleanly in one click and clear on unlock.
        for _ in 0..<25 {
            vm.report(DaemonError(code: .locked, message: "locked"))
            vm.handle(.error(DaemonError(code: .locked, message: "locked")))
        }
        #expect(vm.errorMessages.isEmpty, "late locked errors after lock do not flood caution banners")
        for _ in 0..<10 {
            vm.showError("Duplicate caution")
        }
        #expect(vm.currentError == "Duplicate caution")
        vm.dismissError()
        #expect(vm.currentError == nil, "one dismiss clears all identical stacked cautions")
        vm.showError("Stale pre-unlock warning")
        await vm.unlock(secret: "pw", method: .password)
        #expect(vm.errorMessages.isEmpty, "unlocking clears stale caution banners")
        a.stop()
    }

    @Test func clearCacheAndReset() async {
        let (vm, t, store, _, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        await vm.clearCache()
        #expect(t.methods.contains("clear_cache"))
        #expect(vm.infoMessage?.contains("Freed") == true)
        await vm.resetLocalVault()
        #expect(t.methods.contains("reset"))
        #expect(vm.screen == .setup)
        #expect(store.savedKey == nil && store.lockedMark)
        #expect(vm.storage == nil)
        a.stop()
    }

    @Test func failedResetStaysOnPageWithMessage() async {
        let (vm, _, _, d, _, _, a) = makeVM("locked")
        await vm.start()
        d.fail("reset", .io)
        await vm.resetLocalVault()
        #expect(vm.screen == .locked)
        #expect(vm.currentError != nil)
        a.stop()
    }

    @Test func stateChangedEventDrivesScreen() async throws {
        let (vm, t, _, _, _, _, a) = makeVM("locked")
        await vm.start()
        t.emit(.stateChanged(DaemonStatus(vaultState: .unlocked, mounted: true, mountPath: "/m", headSeq: 3)))
        for _ in 0..<100 where vm.screen != .unlocked { try await Task.sleep(for: .milliseconds(5)) }
        #expect(vm.screen == .unlocked)
        #expect(vm.mountPath == "/m")
        t.emit(.stateChanged(DaemonStatus(vaultState: .locked)))
        for _ in 0..<100 where vm.screen != .locked { try await Task.sleep(for: .milliseconds(5)) }
        #expect(vm.screen == .locked)
        a.stop()
    }

    @Test func helperExitLocksAndShowsUnavailable() async throws {
        let (vm, t, _, _, _, _, a) = makeVM("locked")
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        t.terminate("gone")
        for _ in 0..<100 where vm.screen == .unlocked { try await Task.sleep(for: .milliseconds(5)) }
        #expect(vm.screen == .helperUnavailable("gone"))
        #expect(!a.isArmed)
        a.stop()
    }

    @Test func remoteDirectoryNaming() {
        let (vm, _, _, _, prefs, _, a) = makeVM()
        prefs.remoteUploadDir = "/"
        #expect(vm.remoteDirectory(for: URL(fileURLWithPath: "/x/Cafe\u{301}"), isDirectory: true) == "/Caf\u{e9}")
        #expect(vm.remoteDirectory(for: URL(fileURLWithPath: "/x/f.jpg"), isDirectory: false) == "/")
        prefs.remoteUploadDir = "/A/"
        #expect(vm.remoteDirectory(for: URL(fileURLWithPath: "/x/B"), isDirectory: true) == "/A/B")
        a.stop()
    }

    // MARK: Change password

    private func changePasswordRequests(_ t: MockTransport) -> [DaemonRequest] {
        t.requests.filter { $0.method == "change_password" }
    }

    @Test func changePasswordRequiresUnlock() async {
        let (vm, t, _, _, _, _, a) = makeVM("locked")
        await vm.start()
        let ok = await vm.changePassword(auth: .currentPassword("old"), newPassword: "new", confirmPassword: "new")
        #expect(!ok)
        #expect(vm.currentError == "Unlock the vault before changing the password.")
        #expect(changePasswordRequests(t).isEmpty)
        a.stop()
    }

    @Test func changePasswordValidatesLocally() async {
        let (vm, t, _, _, _, _, a) = makeVM("unlocked")
        await vm.start()
        let cases: [(PasswordChangeAuth, String, String, String)] = [
            (.currentPassword(""), "new", "new", "Enter your current vault password."),
            (.recoveryKey("  \n "), "new", "new", "Enter your recovery key."),
            (.currentPassword("old"), "", "", "Enter a new vault password."),
            (.recoveryKey("RK"), "", "", "Enter a new vault password."),
            (.currentPassword("old"), "new", "neW", "New passwords do not match."),
            (.currentPassword("same"), "same", "same", "Choose a new password that differs from the current one."),
        ]
        for (auth, new, confirm, message) in cases {
            let ok = await vm.changePassword(auth: auth, newPassword: new, confirmPassword: confirm)
            #expect(!ok)
            #expect(vm.errorMessages.last == message)
        }
        #expect(changePasswordRequests(t).isEmpty)
        #expect(vm.screen == .unlocked)
        // A recovery key equal to the new password is not "the same as the current password".
        #expect(VaultViewModel.passwordChangeProblem(auth: .recoveryKey("x"), newPassword: "x", confirmPassword: "x") == nil)
        a.stop()
    }

    @Test func changePasswordWithCurrentPassword() async {
        let (vm, t, _, _, _, _, a) = makeVM("unlocked")
        await vm.start()
        let ok = await vm.changePassword(auth: .currentPassword(" old "), newPassword: "new", confirmPassword: "new")
        #expect(ok)
        #expect(changePasswordRequests(t) == [.changePassword(auth: .currentPassword(" old "), newPassword: "new")])
        #expect(vm.infoMessage == "Vault password changed. Other devices will switch to the new password on their next sync.")
        #expect(vm.errorMessages.isEmpty)
        #expect(vm.screen == .unlocked)
        #expect(!vm.isBusy)
        a.stop()
    }

    @Test func changePasswordWithRecoveryKeyTrimsWhitespace() async {
        let (vm, t, _, _, _, _, a) = makeVM("unlocked")
        await vm.start()
        let ok = await vm.changePassword(
            auth: .recoveryKey("  ABCD-EFGH\n"), newPassword: "new", confirmPassword: "new")
        #expect(ok)
        #expect(changePasswordRequests(t) == [.changePassword(auth: .recoveryKey("ABCD-EFGH"), newPassword: "new")])
        #expect(vm.infoMessage?.hasPrefix("Vault password changed.") == true)
        a.stop()
    }

    @Test func changePasswordWrongPassword() async {
        let (vm, t, _, d, _, _, a) = makeVM("unlocked")
        await vm.start()
        d.fail("change_password", .wrongPassword)
        #expect(!(await vm.changePassword(auth: .currentPassword("bad"), newPassword: "n", confirmPassword: "n")))
        #expect(vm.currentError == "The current vault password is not correct.")
        #expect(!(await vm.changePassword(auth: .recoveryKey("bad"), newPassword: "n", confirmPassword: "n")))
        #expect(vm.errorMessages.last == "The recovery key is not correct.")
        #expect(changePasswordRequests(t).count == 2)
        #expect(vm.infoMessage == nil)
        #expect(vm.screen == .unlocked, "a wrong password does not lock the vault")
        #expect(!vm.errorMessages.contains { $0.contains("bad") })
        a.stop()
    }

    @Test func changePasswordReportsPreconditionRace() async {
        let (vm, _, _, d, _, _, a) = makeVM("unlocked")
        await vm.start()
        d.fail("change_password", .cancelled)
        let ok = await vm.changePassword(auth: .currentPassword("old"), newPassword: "new", confirmPassword: "new")
        #expect(!ok)
        #expect(vm.currentError == "The vault password changed on another device while saving. Sync and try again.")
        #expect(vm.infoMessage == nil)
        a.stop()
    }

    @Test func changePasswordLockedByHelperMovesToUnlock() async {
        let (vm, _, _, d, _, _, a) = makeVM("unlocked")
        await vm.start()
        d.fail("change_password", .locked)
        #expect(!(await vm.changePassword(auth: .currentPassword("old"), newPassword: "new", confirmPassword: "new")))
        #expect(vm.screen == .locked)
        a.stop()
    }

    @Test func rotateRecoveryKeyValidatesTrimsAndHandlesErrors() async {
        let (vm, t, _, d, _, _, a) = makeVM("unlocked")
        await vm.start()

        #expect(await vm.rotateRecoveryKey(auth: .currentPassword("")) == nil)
        #expect(vm.errorMessages.last == "Enter your current vault password.")
        #expect(await vm.rotateRecoveryKey(auth: .recoveryKey("  \n ")) == nil)
        #expect(vm.errorMessages.last == "Enter your recovery key.")

        let r1 = await vm.rotateRecoveryKey(auth: .currentPassword(" pw "))
        #expect(r1?.recoveryKey == "ROTATED-RK-0001")
        let r2 = await vm.rotateRecoveryKey(auth: .recoveryKey("  ABCD-EFGH\n"))
        #expect(r2?.recoveryKey == "ROTATED-RK-0001")
        let sent = t.requests.filter { $0.method == "rotate_recovery_key" }
        #expect(sent == [
            .rotateRecoveryKey(auth: .currentPassword(" pw ")),
            .rotateRecoveryKey(auth: .recoveryKey("ABCD-EFGH")),
        ])

        d.fail("rotate_recovery_key", .wrongPassword)
        #expect(await vm.rotateRecoveryKey(auth: .currentPassword("bad")) == nil)
        #expect(vm.errorMessages.last == "The current vault password is not correct.")
        a.stop()
    }

    @Test func pendingRecoveryKeyRemainsVisibleAfterCreateUnlocksAndClearsOnLock() async throws {
        let (vm, t, _, d, _, _, a) = makeVM("not_configured")
        defer { a.stop() }
        t.setHandler { r in
            if case .initVault = r {
                d.state.withLock { $0 = ("unlocked", false) }
                return #"{"recovery_key":"ONE-TIME-KEY","vault_id":"v1","unconfirmed":false}"#
            }
            return try d.handle(r)
        }
        await vm.start()
        await vm.createVault(url: "https://s.example", token: "tok", deviceName: "Mac", password: "pw")
        #expect(vm.screen == .unlocked)
        #expect(vm.pendingRecoveryKey?.recoveryKey == "ONE-TIME-KEY")

        // Locking before confirming immediately wipes the plaintext recovery key from memory.
        await vm.lockNow()
        #expect(vm.screen == .locked)
        #expect(vm.pendingRecoveryKey == nil)

        // Helper termination also wipes pendingRecoveryKey.
        let (vm2, t2, _, d2, _, _, a2) = makeVM("not_configured")
        defer { a2.stop() }
        t2.setHandler { r in
            if case .initVault = r {
                d2.state.withLock { $0 = ("unlocked", false) }
                return #"{"recovery_key":"KEY-2","vault_id":"v2","unconfirmed":false}"#
            }
            return try d2.handle(r)
        }
        await vm2.start()
        await vm2.createVault(url: "https://s.example", token: "tok", deviceName: "Mac", password: "pw")
        #expect(vm2.pendingRecoveryKey?.recoveryKey == "KEY-2")
        t2.terminate("crashed")
        for _ in 0..<50 where vm2.pendingRecoveryKey != nil {
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(vm2.pendingRecoveryKey == nil)
    }

    @Test func stateChangedBroadcastPreservesSolicitedStatusFieldsUntilUnmountedOrLocked() async {
        let (vm, t, _, d, _, _, a) = makeVM("locked")
        defer { a.stop() }
        t.setHandler { r in
            if case .status = r {
                let s = d.state.withLock { $0 }
                if s.vault == "unlocked" {
                    return """
                    {"vault_state":"unlocked","mounted":true,"mount_path":"/Users/me/sSync","mount_mode":"folder",\
                    "server_url":"https://s.example","device_name":"Mac","head_seq":12,"pending_uploads":0,"syncing":false,\
                    "free_bytes":99999,"space_reserve_bytes":1024,"pin_count":4,"trash_count":3,\
                    "max_upload_bps":5000,"max_download_bps":8000}
                    """
                }
            }
            return try d.handle(r)
        }
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        #expect(vm.status?.serverURL == "https://s.example")
        #expect(vm.status?.mountPath == "/Users/me/sSync")
        #expect(vm.status?.trashCount == 3)
        #expect(vm.status?.pinCount == 4)

        // Broadcast state_changed scrubs server_url and mount_path and omits solicited-only fields.
        vm.handle(.stateChanged(DaemonStatus(
            vaultState: .unlocked, mounted: true, mountPath: nil, serverURL: nil, deviceName: "Mac",
            headSeq: 15, pendingUploads: 1, syncing: true)))
        #expect(vm.status?.headSeq == 15)
        #expect(vm.status?.serverURL == "https://s.example")
        #expect(vm.status?.mountPath == "/Users/me/sSync")
        #expect(vm.status?.mountMode == .folder)
        #expect(vm.status?.trashCount == 3)
        #expect(vm.status?.pinCount == 4)
        #expect(vm.status?.freeBytes == 99999)
        #expect(vm.status?.spaceReserveBytes != nil)
        #expect(vm.status?.maxUploadBps != nil)
        #expect(vm.status?.maxDownloadBps != nil)

        // Unmounting clears mountPath and mountMode while keeping unlocked vault fields.
        vm.handle(.stateChanged(DaemonStatus(vaultState: .unlocked, mounted: false, headSeq: 16)))
        #expect(vm.status?.mountPath == nil)
        #expect(vm.status?.mountMode == nil)
        #expect(vm.status?.serverURL == "https://s.example")

        // Locking clears all unlocked fields.
        vm.handle(.stateChanged(DaemonStatus(vaultState: .locked)))
        #expect(vm.status?.serverURL == nil)
        #expect(vm.status?.trashCount == nil)
        #expect(vm.status?.pinCount == nil)
        #expect(vm.storage == nil)
    }

    @Test func reunlockCancelsSleepingUploadBusyLockRetry() async throws {
        let (vm, t, store, d, _, _, a) = makeVM("locked")
        defer { a.stop() }
        try store.save(sessionKeyB64: MockTransport.sessionKey)
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)

        let lockCalls = Mutex(0)
        t.setHandler { r in
            if case .lock = r {
                let n = lockCalls.withLock {
                    $0 += 1
                    return $0
                }
                if n == 1 {
                    throw DaemonError(code: .uploadBusy, message: "busy", retryAfterMs: 300)
                }
            }
            return try d.handle(r)
        }

        let lockTask = Task { await vm.lockNow(reason: .screenLocked) }
        for _ in 0..<100 where lockCalls.withLock({ $0 }) == 0 {
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(vm.screen == .recoveryRequired)

        // User authenticates with Touch ID while lockNow is sleeping in its upload_busy backoff.
        await vm.unlockWithTouchID()
        #expect(vm.screen == .unlocked)
        #expect(!vm.recoveryAuthenticationRequired)

        // Wait well past the 300ms backoff: the stale lock retry must never fire a second lock RPC!
        await lockTask.value
        try await Task.sleep(for: .milliseconds(380))
        #expect(lockCalls.withLock { $0 } == 1)
        #expect(vm.screen == .unlocked)
        #expect(vm.vaultState == .unlocked)
        #expect(!vm.recoveryAuthenticationRequired)
    }
}
