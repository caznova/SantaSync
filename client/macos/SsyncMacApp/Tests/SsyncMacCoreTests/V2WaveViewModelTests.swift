import Foundation
import Synchronization
import Testing

@testable import SsyncMacCore

@MainActor
private final class FakeLaunchAtLogin: LaunchAtLoginService {
    var isEnabled = false
    var fail = false
    func setEnabled(_ enabled: Bool) throws {
        if fail { throw DaemonError(code: .internal, message: "nope") }
        isEnabled = enabled
    }
}

/// Unlocked/locked status that follows unlock and lock, with optional failures per method.
private final class Daemon: @unchecked Sendable {
    let vault = Mutex("locked")
    let failures = Mutex<[String: DaemonErrorCode]>([:])
    let exportGate = Mutex(true)
    let exportEntered = Mutex(0)

    func handle(_ r: DaemonRequest) throws -> String {
        if let code = failures.withLock({ $0[r.method] }) { throw DaemonError(code: code, message: "") }
        switch r {
        case .status: return MockTransport.status(vault.withLock { $0 })
        case .unlockPassword: vault.withLock { $0 = "unlocked" }
        case .lock: vault.withLock { $0 = "locked" }
        case .exportNodes:
            exportEntered.withLock { $0 += 1 }
            while !exportGate.withLock({ $0 }) { usleep(1000) }
        default: break
        }
        return MockTransport.defaultResult(r)
    }
}

@MainActor
private func unlockedVM(
    login: FakeLaunchAtLogin = FakeLaunchAtLogin(), defaults: UserDefaults = freshDefaults(),
    configure: (AppPreferences) -> Void = { _ in }
) async -> (VaultViewModel, MockTransport, Daemon, AppPreferences) {
    let d = Daemon()
    let t = MockTransport { try d.handle($0) }
    let p = AppPreferences(defaults: defaults)
    p.mountPath = "/Users/me/sSync"
    p.rememberWithTouchID = false
    configure(p)
    let vm = VaultViewModel(
        transport: t, sessionStore: MockSessionStore(), preferences: p, workspace: MockWorkspace(), launchAtLogin: login)
    await vm.start()
    await vm.unlock(secret: "pw", method: .password)
    return (vm, t, d, p)
}

private func node(_ id: String, parent: String = VaultNode.rootID, dir: Bool = false) -> VaultNode {
    VaultNode.fixture(id: id, parent: parent, kind: dir ? .dir : .file)
}

@MainActor
@Suite("V2 wave view model")
struct V2WaveViewModelTests {
    // MARK: Exports

    @Test func exportQueuesAJobAndCompletes() async throws {
        let (vm, t, _, _) = await unlockedVM()
        await vm.exportNodes([node("a"), node("F", dir: true)], to: URL(fileURLWithPath: "/Users/me/Out"))
        let sent = t.requests.compactMap { r -> ([String], String, String?)? in
            if case .exportNodes(let ids, let dest, let job) = r { return (ids, dest, job) }
            return nil
        }
        #expect(sent.count == 1)
        #expect(sent.first?.0 == ["a", "F"] && sent.first?.1 == "/Users/me/Out")
        let item = try #require(vm.transfers.first)
        #expect(sent.first?.2 == item.id, "the transfer id is the job id")
        #expect(item.isExport && !item.isUpload)
        #expect(item.status == .completed(overwritten: false))
        #expect(item.filesDone == 2 && item.bytesDone == 20)
        #expect(vm.infoMessage?.contains("Exported") == true)
    }

    @Test func exportRequiresUnlock() async {
        let d = Daemon()
        let t = MockTransport { try d.handle($0) }
        let vm = VaultViewModel(
            transport: t, sessionStore: MockSessionStore(), preferences: AppPreferences(defaults: freshDefaults()),
            workspace: MockWorkspace(), launchAtLogin: FakeLaunchAtLogin())
        await vm.start()
        await vm.exportNodes([node("a")], to: URL(fileURLWithPath: "/tmp"))
        #expect(vm.transfers.isEmpty)
        #expect(!t.methods.contains("export_nodes"))
    }

    @Test func exportProgressAndCancelUseCancelExport() async throws {
        let (vm, t, d, _) = await unlockedVM()
        d.exportGate.withLock { $0 = false }
        let task = Task { await vm.exportNodes([node("a")], to: URL(fileURLWithPath: "/o")) }
        for _ in 0..<400 where d.exportEntered.withLock({ $0 }) == 0 { try await Task.sleep(for: .milliseconds(5)) }
        let id = try #require(vm.transfers.first?.id)
        vm.handle(.exportProgress(ExportProgress(
            jobID: id, phase: .exporting, filesDone: 1, filesTotal: 3, bytesDone: 30, bytesTotal: 90,
            bytesPerSecond: 15)))
        #expect(vm.transfers[0].status == .exporting)
        #expect(vm.transfers[0].filesDone == 1 && vm.transfers[0].filesTotal == 3)
        #expect(vm.transfers[0].bytesDone == 30 && vm.transfers[0].bytesTotal == 90)
        vm.handle(.exportProgress(ExportProgress(jobID: "other", phase: .exporting, bytesDone: 89, bytesTotal: 90)))
        #expect(vm.transfers[0].bytesDone == 30)
        await vm.cancelTransfer(id: id)
        #expect(t.requests.contains(.cancelExport(jobID: id)))
        #expect(!t.methods.contains("cancel_upload"))
        #expect(vm.transfers[0].status == .cancelled)
        d.exportGate.withLock { $0 = true }
        await task.value
    }

    // MARK: Pause / resume

    @Test func pauseHoldsQueuedTransfersUntilResume() async {
        let (vm, t, _, _) = await unlockedVM()
        vm.pauseTransfers()
        #expect(vm.isTransfersPaused)
        await vm.exportNodes([node("a")], to: URL(fileURLWithPath: "/o"))
        #expect(!t.methods.contains("export_nodes"))
        #expect(vm.transfers.first?.status == .queued)
        #expect(vm.pausedQueuedCount == 1)
        await vm.resumeTransfers()
        #expect(!vm.isTransfersPaused)
        #expect(t.methods.filter { $0 == "export_nodes" }.count == 1)
        #expect(vm.transfers.first?.status == .completed(overwritten: false))
        #expect(vm.pausedQueuedCount == 0)
    }

    @Test func lockClearsTransfersPauseAndServerState() async {
        let (vm, _, _, _) = await unlockedVM()
        vm.pauseTransfers()
        await vm.exportNodes([node("a")], to: URL(fileURLWithPath: "/o"))
        await vm.refreshServerStats()
        #expect(vm.serverStats != nil)
        await vm.lockNow()
        #expect(vm.transfers.isEmpty)
        #expect(!vm.isTransfersPaused)
        #expect(vm.serverStats == nil && vm.serverStatsError == nil && !vm.isServerOffline)
    }

    // MARK: Server health

    @Test func serverStatsLoadAndOfflineFlag() async {
        let (vm, _, d, _) = await unlockedVM()
        await vm.refreshServerStats()
        #expect(vm.serverStats?.blobCount == 12)
        #expect(vm.serverStats?.diskUsedFraction == 0.25)
        #expect(!vm.isServerOffline)

        d.failures.withLock { $0["server_stats"] = .network }
        await vm.refreshServerStats()
        #expect(vm.isServerOffline)
        #expect(vm.serverStatsError != nil)
        #expect(vm.serverStats?.blobCount == 12, "the last good numbers stay visible")

        d.failures.withLock { $0 = [:] }
        await vm.retryServerConnection()
        #expect(!vm.isServerOffline)
        #expect(vm.serverStatsError == nil)
    }

    @Test func syncFailureMarksOfflineAndSyncEventClearsIt() async {
        let (vm, _, d, _) = await unlockedVM()
        d.failures.withLock { $0["sync_now"] = .network }
        await vm.syncNow()
        #expect(vm.isServerOffline)
        vm.handle(.syncUpdate(SyncResult(headSeq: 40, appliedRecords: 1, rejectedRecords: 0, changed: true)))
        #expect(!vm.isServerOffline)
    }

    // MARK: Settings

    @Test func storedLimitsArePushedOnUnlock() async {
        let (vm, t, _, _) = await unlockedVM {
            $0.maxUploadBps = TransferBandwidthLimit.mb5.bytesPerSecond
        }
        #expect(t.requests.contains(.setTransferLimits(maxUploadBps: 5_242_880, maxDownloadBps: 0)))
        #expect(vm.status?.maxUploadBps == 5_242_880)
    }

    @Test func applyTransferLimitsPersistsAndSends() async {
        let defaults = freshDefaults()
        let (vm, t, _, p) = await unlockedVM(defaults: defaults)
        await vm.applyTransferLimits(uploadBps: 0, downloadBps: TransferBandwidthLimit.mb25.bytesPerSecond)
        #expect(p.maxDownloadBps == 26_214_400 && p.maxUploadBps == 0)
        #expect(t.requests.last == .setTransferLimits(maxUploadBps: 0, maxDownloadBps: 26_214_400))
        #expect(vm.status?.maxDownloadBps == 26_214_400)
        let again = AppPreferences(defaults: defaults)
        #expect(again.maxDownloadBps == 26_214_400, "persisted in UserDefaults")
    }

    @Test func olderHelperWithoutLimitsStillUnlocks() async {
        let d = Daemon()
        d.failures.withLock { $0["set_transfer_limits"] = .unknown("unknown_method") }
        let t = MockTransport { try d.handle($0) }
        let vm = VaultViewModel(
            transport: t, sessionStore: MockSessionStore(), preferences: AppPreferences(defaults: freshDefaults()),
            workspace: MockWorkspace(), launchAtLogin: FakeLaunchAtLogin())
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        #expect(vm.screen == .unlocked)
        #expect(vm.errorMessages.isEmpty)
    }

    @Test func launchAtLoginToggleReflectsService() async {
        let login = FakeLaunchAtLogin()
        let (vm, _, _, _) = await unlockedVM(login: login)
        #expect(!vm.launchAtLoginEnabled)
        vm.setLaunchAtLogin(true)
        #expect(vm.launchAtLoginEnabled && login.isEnabled)
        login.fail = true
        vm.setLaunchAtLogin(false)
        #expect(vm.launchAtLoginEnabled, "a refused change keeps the real state")
        #expect(vm.errorMessages.last?.contains("Open at Login") == true)
        login.isEnabled = false
        vm.refreshLaunchAtLogin()
        #expect(!vm.launchAtLoginEnabled)
    }
}

@MainActor
@Suite("Server maintenance view model")
struct MaintenanceViewModelTests {
    @Test func publishPreviewDeclareAndTrustFlow() async throws {
        let (vm, t, _, _) = await unlockedVM()
        await vm.refreshStorage()
        #expect(vm.maintenanceFeatures?.supported == true)
        #expect(vm.maintenanceFeatures?.checkpoint == true)
        #expect(vm.maintenanceFeatures?.gcSweep == false)

        // Publishing reports the published sequence.
        await vm.publishCheckpoint()
        #expect(vm.checkpointSeq == 21)
        #expect(vm.checkpointNote == nil)

        // Trust is session-scoped and follows the toggle.
        await vm.setCheckpointTrust(true)
        #expect(vm.checkpointTrust == true)
        #expect(t.methods.contains("set_checkpoint_trust"))

        // Preview then declare: the declaration only runs after the consent
        // dialog flips `confirmDeclare` in the UI; the view model just acts.
        await vm.gcPreview()
        #expect(vm.gcPreview?.liveIds == 7)
        await vm.gcDeclare()
        #expect(vm.gcReport?.declaredIds == 7)
        #expect(vm.gcReport?.sweepable == false)
        #expect(vm.gcNote == nil)
    }

    @Test func declareReportsFailureAndNeverAPartialReport() async throws {
        let (vm, _, d, _) = await unlockedVM()
        d.failures.withLock { $0["gc_declare_fresh"] = .invalidArgument }
        // A failed call surfaces as an error, never as a partial report.
        await vm.gcDeclare()
        #expect(vm.gcReport == nil)
    }
}
