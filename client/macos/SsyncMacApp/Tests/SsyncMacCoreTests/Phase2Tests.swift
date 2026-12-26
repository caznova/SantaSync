import Foundation
import Synchronization
import Testing

@testable import SsyncMacCore

// MARK: - Helpers

private func decode<T: Decodable>(_ json: String, as: T.Type) throws -> T {
    let reply = "{\"id\":1,\"ok\":true,\"result\":\(json)}\n"
    guard case .response(_, let r) = try NDJSONCodec.decodeLine(Data(reply.utf8)) else {
        throw DaemonError(code: .protocol, message: "")
    }
    return try NDJSONCodec.decodeResult(T.self, from: try r.get())
}

private func line(_ r: DaemonRequest) throws -> String {
    String(decoding: try NDJSONCodec.encodeRequest(id: 7, r), as: UTF8.self)
}

@MainActor
private final class NoLogin: LaunchAtLoginService {
    var isEnabled = false
    func setEnabled(_ enabled: Bool) throws {}
}

/// Status follows unlock / lock / reset; per-method failures, overrides and a confirm gate.
private final class Phase2Daemon: @unchecked Sendable {
    let vault = Mutex("locked")
    let readOnly = Mutex(false)
    let failures = Mutex<[String: DaemonErrorCode]>([:])
    let overrides = Mutex<[String: String]>([:])
    let confirmGate = Mutex(true)
    let confirmEntered = Mutex(0)

    func status() -> String {
        let base = MockTransport.status(vault.withLock { $0 })
        return String(base.dropLast()) + ",\"read_only\":\(readOnly.withLock { $0 })}"
    }

    func handle(_ r: DaemonRequest) throws -> String {
        if let code = failures.withLock({ $0[r.method] }) { throw DaemonError(code: code, message: "") }
        switch r {
        case .status: return status()
        case .unlockPassword: vault.withLock { $0 = "unlocked" }
        case .lock: vault.withLock { $0 = "locked" }
        case .reset: vault.withLock { $0 = "not_configured" }
        case .managedSweepConfirm:
            confirmEntered.withLock { $0 += 1 }
            while !confirmGate.withLock({ $0 }) { usleep(1000) }
        default: break
        }
        if let o = overrides.withLock({ $0[r.method] }) { return o }
        return MockTransport.defaultResult(r)
    }
}

@MainActor
private func unlockedVM(readOnly: Bool = false) async -> (VaultViewModel, MockTransport, Phase2Daemon) {
    let d = Phase2Daemon()
    d.readOnly.withLock { $0 = readOnly }
    let t = MockTransport { try d.handle($0) }
    let p = AppPreferences(defaults: freshDefaults())
    p.mountPath = "/Users/me/sSync"
    p.rememberWithTouchID = false
    let vm = VaultViewModel(
        transport: t, sessionStore: MockSessionStore(), preferences: p, workspace: MockWorkspace(),
        launchAtLogin: NoLogin())
    await vm.start()
    await vm.unlock(secret: "pw", method: .password)
    return (vm, t, d)
}

@MainActor
private func waitFor(_ condition: @MainActor () -> Bool) async throws {
    for _ in 0..<2000 {
        if condition() { return }
        try await Task.sleep(nanoseconds: 1_000_000)
    }
    Issue.record("condition not met in time")
}

private let fullDeclare = #"""
    {"plan":"p-1234567890abcdef1234","state":"marked","head":42,"declared_ids":7,"pages":2,"digest":"d1g3st",
    "candidate_count":3,"candidate_bytes":4096,"candidates_truncated":true,
    "candidates":[{"id":"c1","bytes":1024},{"id":"c2","bytes":3072}],
    "sweepable":true,"reason":"grace","marked_ids":5,"epoch":9,"expires_at":1700003600,"not_before":1700000600,
    "manifest_digest":"mdg"}
    """#

// MARK: - Codec

@Suite("Phase 2 codec")
struct Phase2CodecTests {
    @Test(arguments: [
        (
            DaemonRequest.gcDeclareDiscard(
                GcPendingSnapshot(scope: "s", generation: "g", manifest: "m", requestID: "r", head: 4)),
            #"{"id":7,"method":"gc_declare_discard_exact","params":{"generation":"g","head":4,"manifest":"m","request_id":"r","scope":"s"}}"#
        ),
        (.managedSweepPending, #"{"id":7,"method":"managed_sweep_pending","params":{}}"#),
        (.managedSweepPreview, #"{"id":7,"method":"managed_sweep_preview","params":{}}"#),
        (.managedSweepConfirm(manifest: "m1"), #"{"id":7,"method":"managed_sweep_confirm","params":{"manifest":"m1"}}"#),
        (.managedSweepCancel(manifest: "m1"), #"{"id":7,"method":"managed_sweep_cancel","params":{"manifest":"m1"}}"#),
    ])
    func encodesExactLine(request: DaemonRequest, expected: String) throws {
        #expect(try line(request) == expected + "\n")
        #expect(DaemonRequest.allMethods.contains(request.method))
    }

    @Test func joinDescriptionHidesSecrets() {
        let r = DaemonRequest.configureAndJoin(
            url: "https://s", token: "TOKEN-SECRET", deviceName: "Mac", password: "PW-SECRET", trustCheckpoint: true)
        #expect(!r.description.contains("SECRET"))
        #expect(r.description == "DaemonRequest(configure_and_join)")
    }

    @Test func statusReadOnly() throws {
        let base = MockTransport.status("unlocked")
        #expect(try decode(base, as: DaemonStatus.self).readOnly == false, "omitted means false")
        let ro = String(base.dropLast()) + #","read_only":true}"#
        #expect(try decode(ro, as: DaemonStatus.self).readOnly == true)
        let nul = String(base.dropLast()) + #","read_only":null}"#
        #expect(try decode(nul, as: DaemonStatus.self).readOnly == false)
        guard case .event(.stateChanged(let s)) = try NDJSONCodec.decodeLine(Data(#"{"event":"state_changed","data":\#(ro)}"#.utf8))
        else {
            Issue.record("expected state_changed")
            return
        }
        #expect(s.readOnly)
    }

    @Test func forbiddenErrorCode() throws {
        let l = #"{"id":3,"ok":false,"error":{"code":"forbidden","message":""}}"#
        guard case .response(3, .failure(let e)) = try NDJSONCodec.decodeLine(Data(l.utf8)) else {
            Issue.record("expected failure")
            return
        }
        #expect(e.code == .forbidden)
        #expect(e.code.rawValue == "forbidden")
        #expect(DaemonErrorCode.allKnown.contains(.forbidden))
        #expect(UserMessages.describe(e).contains("read-only"))
    }

    @Test func serverStatsWithOpsHealthAndPolls() throws {
        let s = try decode(
            #"{"protocol":1,"server_version":"1.2","vault_initialized":true,"blob_count":2,"blob_bytes":20,"log_head":5,"log_bytes":50,"waiting_polls":3,"health_live":false,"ops":{"schema":1,"active_uploads":2,"upload_limit":8,"rate_rejections_total":11,"upload_rejections_total":4,"audit_dropped_total":1,"disk_state":"warning","disk_available_bytes":5000,"disk_warning_bytes":10000,"disk_sample_age_s":12,"scrub_enabled":true}}"#,
            as: ServerStats.self)
        #expect(s.waitingPolls == 3)
        #expect(s.healthLive == false)
        let ops = try #require(s.ops)
        #expect(
            ops
                == ServerOpsStats(
                    schema: 1, activeUploads: 2, uploadLimit: 8, rateRejectionsTotal: 11, uploadRejectionsTotal: 4,
                    auditDroppedTotal: 1, diskState: "warning", diskAvailableBytes: 5000, diskWarningBytes: 10000,
                    diskSampleAgeS: 12, scrubEnabled: true))
        #expect(ops.diskNeedsAttention)
        // Existing fields are preserved.
        #expect(s.blobCount == 2 && s.logHead == 5 && s.serverVersion == "1.2")
    }

    @Test func serverStatsFromOlderServer() throws {
        let s = try decode(
            #"{"protocol":1,"server_version":"0.9","vault_initialized":true,"blob_count":1,"blob_bytes":1,"log_head":1,"log_bytes":1}"#,
            as: ServerStats.self)
        #expect(s.waitingPolls == nil && s.healthLive == nil && s.ops == nil)
        let partial = try decode(
            #"{"protocol":1,"server_version":"1","vault_initialized":true,"ops":{"schema":1,"disk_state":"ok","upload_limit":null}}"#,
            as: ServerStats.self)
        #expect(partial.ops?.uploadLimit == nil && partial.ops?.activeUploads == 0)
        #expect(partial.ops?.diskNeedsAttention == false)
    }

    @Test func storageFeaturesGcModes() throws {
        let f = try decode(
            #"{"supported":true,"checkpoint":false,"max_checkpoint_bytes":1048576,"gc":"sweep","gc_sweep":true}"#,
            as: StorageFeaturesInfo.self)
        #expect(f.gc == "sweep" && f.maxCheckpointBytes == 1_048_576)
        #expect(!f.offersCheckpoint && f.offersGcPlan && f.offersManagedSweep)
        let plan = try decode(#"{"supported":true,"gc":"plan"}"#, as: StorageFeaturesInfo.self)
        #expect(plan.offersGcPlan && !plan.offersManagedSweep && !plan.offersCheckpoint)
        let legacy = try decode(#"{"supported":true,"checkpoint":true,"gc_sweep":false}"#, as: StorageFeaturesInfo.self)
        #expect(legacy.gc == nil && legacy.offersCheckpoint && !legacy.offersGcPlan)
        let v1 = try decode(#"{"supported":false}"#, as: StorageFeaturesInfo.self)
        #expect(!v1.offersCheckpoint && !v1.offersGcPlan && !v1.offersManagedSweep)
    }

    @Test func fullGcDeclareResult() throws {
        let r = try decode(fullDeclare, as: GcDeclareResult.self)
        #expect(r.plan == "p-1234567890abcdef1234" && r.state == "marked" && r.head == 42)
        #expect(r.declaredIds == 7 && r.pages == 2 && r.digest == "d1g3st")
        #expect(r.candidateCount == 3 && r.candidateBytes == 4096 && r.candidatesTruncated == true)
        #expect(r.candidates == [GcCandidate(id: "c1", bytes: 1024), GcCandidate(id: "c2", bytes: 3072)])
        #expect(r.sweepable == true && r.reason == "grace" && r.markedIds == 5 && r.epoch == 9)
        #expect(r.expiresDate == Date(timeIntervalSince1970: 1_700_003_600))
        #expect(r.notBeforeDate == Date(timeIntervalSince1970: 1_700_000_600))
        #expect(r.manifestDigest == "mdg")
        #expect(!r.isNotCurrent && !r.isUnsupported)

        #expect(try decode(#"{"outcome":"not_current"}"#, as: GcDeclareResult.self).isNotCurrent)
        #expect(try decode(#"{"outcome":"unsupported"}"#, as: GcDeclareResult.self).isUnsupported)
        #expect(try decode(#"{"discarded":true}"#, as: GcDeclareDiscardResult.self).discarded)
    }

    @Test func managedSweepPayloads() throws {
        let pending = try decode(
            #"{"items":[{"manifest":"m1","request_id":"r1","created_s":1700000000}]}"#, as: ManagedSweepPendingResult.self)
        #expect(pending.items == [ManagedSweepPendingItem(manifest: "m1", requestID: "r1", createdS: 1_700_000_000)])
        #expect(try decode("{}", as: ManagedSweepPendingResult.self).items.isEmpty)

        let preview = try decode(
            #"{"supported":true,"manifest":"m1","sealed_at":1700000000,"total_bytes":300,"entries":[{"id":"b1","generation":1,"state":"eligible","length":100}]}"#,
            as: ManagedSweepPreview.self)
        #expect(preview.isSealed && preview.declaredBytes == 300 && preview.entryList.count == 1)
        #expect(preview.entryList.first == ManagedSweepEntry(id: "b1", generation: 1, state: "eligible", length: 100))
        let noTotal = ManagedSweepPreview(
            supported: true, manifest: "m", entries: [.init(id: "a", generation: 1, state: "s", length: 7)])
        #expect(noTotal.declaredBytes == 7, "falls back to the sum of entries")
        let unsupported = try decode(#"{"supported":false}"#, as: ManagedSweepPreview.self)
        #expect(!unsupported.isSealed && unsupported.entryList.isEmpty)

        let done = try decode(
            #"{"outcome":"done","receipt":{"manifest":"m1","request":"r1","reclaimed_at":1700000100,"reclaimed_bytes":250,"entries":[{"id":"b1","target":"t1","length":100,"generation":1}]}}"#,
            as: ManagedSweepConfirmResult.self)
        #expect(done.isDone && done.receipt?.reclaimedBytes == 250 && done.receipt?.entries.count == 1)
        #expect(done.receipt?.reclaimedDate == Date(timeIntervalSince1970: 1_700_000_100))
        for o in ["unsupported", "absent", "retired", "grace_pending", "executed"] {
            let r = try decode(#"{"outcome":"\#(o)"}"#, as: ManagedSweepConfirmResult.self)
            #expect(r.outcome == o && r.receipt == nil)
        }
        let cancel = try decode(#"{"cancelled":true,"manifest":"m1","request_id":"r1"}"#, as: ManagedSweepCancelResult.self)
        #expect(cancel == ManagedSweepCancelResult(cancelled: true, manifest: "m1", requestID: "r1"))
    }
}

// MARK: - View model

@MainActor
@Suite("Phase 2 view model")
struct Phase2ViewModelTests {
    @Test func joinSendsTrustCheckpoint() async throws {
        for trust in [false, true] {
            let t = MockTransport { r in
                if case .status = r { return MockTransport.status("not_configured") }
                return MockTransport.defaultResult(r)
            }
            let vm = VaultViewModel(
                transport: t, sessionStore: MockSessionStore(), preferences: AppPreferences(defaults: freshDefaults()),
                workspace: MockWorkspace(), launchAtLogin: NoLogin())
            await vm.start()
            await vm.joinVault(url: "https://s.example", token: "tok", deviceName: "Mac", password: "pw", trustCheckpoint: trust)
            #expect(
                t.requests.contains(
                    .configureAndJoin(
                        url: "https://s.example", token: "tok", deviceName: "Mac", password: "pw", trustCheckpoint: trust)))
        }
    }

    @Test func joinDefaultsTrustOff() async {
        let t = MockTransport { r in
            if case .status = r { return MockTransport.status("not_configured") }
            return MockTransport.defaultResult(r)
        }
        let vm = VaultViewModel(
            transport: t, sessionStore: MockSessionStore(), preferences: AppPreferences(defaults: freshDefaults()),
            workspace: MockWorkspace(), launchAtLogin: NoLogin())
        await vm.start()
        await vm.joinVault(url: "https://s.example", token: "tok", deviceName: "Mac", password: "pw")
        let sent = t.requests.compactMap { r -> Bool? in
            if case .configureAndJoin(_, _, _, _, let trust) = r { return trust }
            return nil
        }
        #expect(sent == [false])
    }

    @Test func readOnlyFollowsStatusAndEvents() async {
        let (vm, _, _) = await unlockedVM(readOnly: true)
        #expect(vm.isReadOnly)
        var s = vm.status!
        s.readOnly = false
        vm.handle(.stateChanged(s))
        #expect(!vm.isReadOnly)
        s.readOnly = true
        vm.handle(.stateChanged(s))
        #expect(vm.isReadOnly)
        s.vaultState = .locked
        vm.handle(.stateChanged(s))
        #expect(!vm.isReadOnly, "locked never reports read-only")
    }

    @Test func forbiddenReplyMarksReadOnlyUntilLock() async {
        let (vm, _, d) = await unlockedVM()
        #expect(!vm.isReadOnly)
        d.failures.withLock { $0["publish_checkpoint"] = .forbidden }
        await vm.publishCheckpoint()
        #expect(vm.isReadOnly)
        #expect(vm.currentError?.contains("read-only") == true)
        // A status from an older helper (no read_only) keeps the forbidden-learned state.
        vm.handle(.stateChanged(vm.status!))
        #expect(vm.isReadOnly)
        await vm.lockNow()
        #expect(!vm.isReadOnly)
    }

    @Test func tokenChangeReReadsReadOnly() async {
        let (vm, _, d) = await unlockedVM()
        vm.handle(.error(DaemonError(code: .forbidden, message: "")))
        #expect(vm.isReadOnly)
        // A new token with write access clears the forbidden-learned state.
        #expect(await vm.updateConnection(url: "https://n.example", token: "rw", deviceName: "Mac"))
        #expect(!vm.isReadOnly)
        // A new read-only token is picked up from the fresh status.
        d.readOnly.withLock { $0 = true }
        #expect(await vm.updateConnection(url: "https://n.example", token: "ro", deviceName: "Mac"))
        #expect(vm.isReadOnly)
        #expect(vm.status?.serverURL == "https://n.example")
    }

    @Test func forbiddenErrorEventMarksReadOnly() async {
        let (vm, _, _) = await unlockedVM()
        vm.handle(.error(DaemonError(code: .forbidden, message: "")))
        #expect(vm.isReadOnly)
    }

    @Test func readOnlyRefusesWritesWithoutSending() async {
        let (vm, t, _) = await unlockedVM(readOnly: true)
        let before = t.requests.count
        await vm.publishCheckpoint()
        await vm.gcDeclare()
        await vm.previewManagedSweep()
        await vm.upload([URL(fileURLWithPath: "/tmp/a.txt")])
        let changed = await vm.changePassword(auth: .currentPassword("a"), newPassword: "b", confirmPassword: "b")
        #expect(!changed)
        #expect(t.requests.count == before, "no write reached the helper")
        #expect(vm.errorMessages.count == 5)
        // Read paths still work.
        await vm.syncNow()
        await vm.refreshServerStats()
        #expect(t.methods.contains("sync_now") && t.methods.contains("server_stats"))
    }

    @Test func readOnlyBrowserRefusesMutations() async {
        let (vm, t, _) = await unlockedVM(readOnly: true)
        let browser = VaultBrowserViewModel(vault: vm, localFreeBytes: { 1 })
        let n = VaultNode.fixture(id: "a", parent: VaultNode.rootID, kind: .file)
        #expect(await browser.createFolder(named: "x") == nil)
        #expect(!(await browser.renameNode(n, to: "b")))
        #expect(!(await browser.deleteNodes([n])))
        #expect(!(await browser.moveNodes([n], to: "f")))
        for m in ["create_folder", "rename_node", "delete_nodes", "move_nodes"] { #expect(!t.methods.contains(m)) }
    }

    @Test func aCompletedReportCarriesNoDiscard() async throws {
        let (vm, t, d) = await unlockedVM()
        d.overrides.withLock { $0["gc_declare_fresh"] = fullDeclare }
        await vm.gcDeclare()
        #expect(vm.gcReport?.state == "marked" && vm.gcReport?.candidateBytes == 4096)
        // The report is settled: showing it never sends a discard, and a new preview replaces it.
        await vm.refreshStorage()
        await vm.gcPreview()
        #expect(vm.gcReport == nil)
        #expect(!t.methods.contains("gc_declare_discard_exact"))
    }

    @Test func managedSweepPreviewConfirmReceipt() async throws {
        let (vm, t, d) = await unlockedVM()
        d.overrides.withLock {
            $0["storage_features"] = #"{"supported":true,"gc":"sweep","gc_sweep":true}"#
            $0["managed_sweep_pending"] = #"{"items":[{"manifest":"old","request_id":"r0","created_s":1700000000}]}"#
        }
        await vm.refreshStorage()
        #expect(vm.maintenanceFeatures?.offersManagedSweep == true)
        #expect(vm.managedPending.map(\.manifest) == ["old"])

        await vm.previewManagedSweep()
        let p = try #require(vm.managedPreview)
        #expect(p.manifest == "m1" && p.declaredBytes == 300 && p.entryList.count == 2)
        #expect(!t.methods.contains("managed_sweep_confirm"), "sealing never reclaims")

        await vm.confirmManagedSweep()
        #expect(t.requests.contains(.managedSweepConfirm(manifest: "m1")))
        #expect(vm.managedOutcome == "done")
        #expect(vm.managedReceipt?.reclaimedBytes == 250)
        #expect(vm.managedPreview == nil)
        #expect(!vm.isManagedBusy)
    }

    @Test func gracePendingKeepsTheSeal() async {
        let (vm, _, d) = await unlockedVM()
        d.overrides.withLock { $0["managed_sweep_confirm"] = #"{"outcome":"grace_pending"}"# }
        await vm.previewManagedSweep()
        await vm.confirmManagedSweep()
        #expect(vm.managedPreview?.manifest == "m1")
        #expect(vm.managedNote != nil && vm.managedReceipt == nil)
    }

    @Test func refusalOutcomesDropTheSeal() async {
        for o in ["absent", "retired", "executed", "unsupported"] {
            let (vm, _, d) = await unlockedVM()
            d.overrides.withLock { $0["managed_sweep_confirm"] = #"{"outcome":"\#(o)"}"# }
            await vm.previewManagedSweep()
            await vm.confirmManagedSweep()
            #expect(vm.managedPreview == nil && vm.managedOutcome == o && vm.managedNote != nil)
        }
    }

    @Test func confirmWithoutSealSendsNothing() async {
        let (vm, t, _) = await unlockedVM()
        await vm.confirmManagedSweep()
        #expect(!t.methods.contains("managed_sweep_confirm"))
    }

    @Test func confirmCannotBeDoubleSubmitted() async throws {
        let (vm, t, d) = await unlockedVM()
        await vm.previewManagedSweep()
        d.confirmGate.withLock { $0 = false }
        let first = Task { await vm.confirmManagedSweep() }
        try await waitFor { d.confirmEntered.withLock { $0 } == 1 }
        #expect(vm.isManagedBusy)
        await vm.confirmManagedSweep()
        await vm.previewManagedSweep()
        await vm.cancelManagedSweep()
        d.confirmGate.withLock { $0 = true }
        await first.value
        #expect(t.methods.filter { $0 == "managed_sweep_confirm" }.count == 1)
        #expect(!t.methods.contains("managed_sweep_cancel"))
        #expect(!vm.isManagedBusy)
    }

    @Test func cancelForgetsTheSealOrPendingEntry() async {
        let (vm, t, d) = await unlockedVM()
        await vm.cancelManagedSweep()
        #expect(!t.methods.contains("managed_sweep_cancel"), "nothing to cancel")
        #expect(vm.managedNote != nil)
        await vm.previewManagedSweep()
        await vm.cancelManagedSweep()
        #expect(t.requests.contains(.managedSweepCancel(manifest: "m1")))
        #expect(vm.managedPreview == nil)

        d.overrides.withLock {
            $0["managed_sweep_pending"] = #"{"items":[{"manifest":"old","request_id":"r0","created_s":1}]}"#
        }
        await vm.refreshManagedSweep()
        await vm.cancelManagedSweep()
        #expect(t.requests.contains(.managedSweepCancel(manifest: "old")))
    }

    @Test func olderHelperWithoutSweepRoutes() async {
        let (vm, _, d) = await unlockedVM()
        d.failures.withLock { $0["managed_sweep_pending"] = .invalidArgument }
        await vm.refreshStorage()
        #expect(vm.managedPending.isEmpty)
        #expect(vm.errorMessages.isEmpty, "the journal read is best effort")
    }

    private func populate(_ vm: VaultViewModel, _ d: Phase2Daemon) async {
        d.overrides.withLock {
            $0["managed_sweep_pending"] = #"{"items":[{"manifest":"old","request_id":"r0","created_s":1}]}"#
            $0["gc_declare_fresh"] = fullDeclare
        }
        await vm.refreshStorage()
        await vm.refreshServerStats()
        await vm.publishCheckpoint()
        await vm.setCheckpointTrust(true)
        await vm.gcPreview()
        await vm.gcDeclare()
        await vm.previewManagedSweep()
        await vm.confirmManagedSweep()
        await vm.previewManagedSweep()
        vm.handle(.error(DaemonError(code: .forbidden, message: "")))
        #expect(vm.maintenanceFeatures != nil && vm.serverStats != nil && vm.checkpointSeq != nil)
        #expect(vm.checkpointTrust && vm.gcPreview != nil && vm.gcReport != nil)
        #expect(vm.managedPreview != nil && !vm.managedPending.isEmpty && vm.isReadOnly)
    }

    private func expectWiped(_ vm: VaultViewModel) {
        #expect(vm.serverStats == nil && vm.serverStatsError == nil && !vm.isServerOffline)
        #expect(vm.maintenanceFeatures == nil && !vm.checkpointTrust)
        #expect(vm.checkpointSeq == nil && vm.checkpointNote == nil)
        #expect(vm.gcPreview == nil && vm.gcReport == nil && vm.gcNote == nil)
        #expect(vm.managedPending.isEmpty && vm.managedPreview == nil && vm.managedReceipt == nil)
        #expect(vm.managedOutcome == nil && vm.managedNote == nil && !vm.isManagedBusy)
        #expect(!vm.isReadOnly)
    }

    @Test func lockWipesEveryMaintenanceState() async {
        let (vm, _, d) = await unlockedVM()
        await populate(vm, d)
        await vm.lockNow()
        expectWiped(vm)
    }

    @Test func resetWipesEveryMaintenanceState() async {
        let (vm, _, d) = await unlockedVM()
        await populate(vm, d)
        await vm.resetLocalVault()
        #expect(vm.screen == .setup)
        expectWiped(vm)
    }

    @Test func lockedEventWipesEveryMaintenanceState() async {
        let (vm, _, d) = await unlockedVM()
        await populate(vm, d)
        var s = vm.status!
        s.vaultState = .locked
        vm.handle(.stateChanged(s))
        expectWiped(vm)
    }

    @Test func lateRefreshAfterLockIsDropped() async {
        let (vm, _, _) = await unlockedVM()
        await vm.lockNow()
        await vm.refreshStorage()
        await vm.refreshManagedSweep()
        #expect(vm.storage == nil && !vm.checkpointTrust)
        #expect(vm.maintenanceFeatures == nil && vm.managedPending.isEmpty)
    }

    @Test func inFlightBackgroundRefreshAfterUnlockDoesNotLeakAcrossLock() async throws {
        let d = Phase2Daemon()
        d.overrides.withLock {
            $0["storage_stats"] = #"{"pinned_bytes":999,"cache_bytes":2,"thumb_bytes":3,"index_bytes":4}"#
            $0["checkpoint_trust"] = #"{"trusted":true}"#
            $0["storage_features"] = #"{"supported":true,"gc":"sweep","gc_sweep":true}"#
            $0["managed_sweep_pending"] = #"{"items":[{"manifest":"old","request_id":"r0","created_s":1}]}"#
        }
        let enteredStorageStats = Mutex(false)
        let releaseStorageStats = Mutex(false)
        let t = MockTransport { r in
            if case .status = r, d.vault.withLock({ $0 }) == "unlocked" {
                let base = d.status()
                return String(base.dropLast())
                    + #","storage":{"pinned_bytes":10,"cache_bytes":20,"thumb_bytes":0,"index_bytes":4}}"#
            }
            return try d.handle(r)
        }
        t.state.withLock {
            $0.beforeReply = { r in
                if case .storageStats = r {
                    enteredStorageStats.withLock { $0 = true }
                    while !releaseStorageStats.withLock({ $0 }) {
                        try? await Task.sleep(nanoseconds: 1_000_000)
                    }
                }
            }
        }
        let p = AppPreferences(defaults: freshDefaults())
        p.mountPath = "/Users/me/sSync"
        p.rememberWithTouchID = false
        let vm = VaultViewModel(
            transport: t, sessionStore: MockSessionStore(), preferences: p, workspace: MockWorkspace(),
            launchAtLogin: NoLogin())
        await vm.start()
        await vm.unlock(secret: "pw", method: .password)
        #expect(vm.storage?.pinnedBytes == 10)
        try await waitFor { enteredStorageStats.withLock { $0 } }

        await vm.lockNow()
        #expect(vm.vaultState == .locked && vm.storage == nil)

        releaseStorageStats.withLock { $0 = true }
        try await Task.sleep(nanoseconds: 20_000_000)
        #expect(vm.storage == nil && !vm.checkpointTrust)
        #expect(vm.maintenanceFeatures == nil && vm.managedPending.isEmpty)
    }
}
