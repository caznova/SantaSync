import Foundation
import Testing
import SsyncBindings
@testable import SsyncIOSCore
@testable import SsyncIOSFake

private func unlockedVault(_ fake: FakeVaultClient = FakeVaultClient()) async throws -> (FakeVaultClient, VaultViewModel, TestSettings) {
    let settings = TestSettings(), vm = await VaultViewModel(client: fake, preferences: settings.prefs)
    try #require(await vm.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
    return (fake, vm, settings)
}

private func forbiddenDetail(_ detail: String) -> SsyncBindings.SsyncError {
    let error: SsyncBindings.SsyncError = .Protocol(detail); return error
}

@Suite @MainActor struct Phase2MaintenanceTests {
    @Test func readOnlyErrorKeyMessageAndForbiddenMapping() {
        #expect(SsyncClientError.readOnly.localizationKey == "error.readOnly")
        #expect(SsyncClientError.readOnly.message == "This token is read-only. Write operations are disabled.")
        for detail in ["forbidden", " Forbidden\n", "403 forbidden"] {
            #expect(SsyncClientError(forbiddenDetail(detail)) == .readOnly)
        }
        let leaked = SsyncClientError(forbiddenDetail("forbidden token-canary https://host"))
        #expect(leaked == .protocolError)
        for line in [String(describing: leaked), leaked.localizedDescription, String(reflecting: leaked)] { #expect(!line.contains("canary")) }
    }

    @Test func serverInfoCarriesDiskAndScrubFields() {
        let ffi = SsyncBindings.ServerInfo(protocol: 1, serverVersion: "v", vaultInitialized: true, blobCount: 1, blobBytes: 2, logHead: 3, logBytes: 4,
                                           diskFreeBytes: 5, diskTotalBytes: 6, diskWarning: true, lastScrubMs: 7, scrubCorruptCount: 8, quotaBytes: nil, usedBytes: nil)
        let info = ServerInfo(ffi)
        #expect(info.diskFreeBytes == 5); #expect(info.diskTotalBytes == 6); #expect(info.diskWarning == true)
        #expect(info.lastScrubMs == 7); #expect(info.scrubCorruptCount == 8)
        let legacy = ServerInfo(protocolVersion: 1, serverVersion: "v", vaultInitialized: true, blobCount: 0, blobBytes: 0, logHead: 0, logBytes: 0)
        #expect(legacy.diskFreeBytes == nil && legacy.lastScrubMs == nil && legacy.scrubCorruptCount == nil)
    }

    @Test func fakeServerStatsExposeDiskAndScrubKnobs() async throws {
        let (fake, vm, _) = try await unlockedVault()
        fake.diskWarning = true; fake.scrubCorruptCount = 2
        await vm.refreshServerStats()
        #expect(vm.serverStats?.diskWarning == true); #expect(vm.serverStats?.scrubCorruptCount == 2); #expect(vm.serverStats?.diskFreeBytes != nil)
    }

    @Test func modelsAreRedactedAndSumsSaturate() {
        let canary = "manifest-canary"
        let manifest = VaultManagedSweepManifest(manifest: canary, sealedAt: 1, entries: [
            .init(id: canary, generation: 1, state: "s", length: .max), .init(id: "b", generation: 1, state: "s", length: 5)])
        #expect(manifest.totalDeclaredBytes == .max)
        let receipt = VaultManagedSweepReceipt(manifest: canary, request: canary, reclaimedAt: 1, entries: [
            .init(id: "a", target: canary, length: 3, generation: 1), .init(id: "b", target: canary, length: 4, generation: 1)])
        #expect(receipt.reclaimedDeclaredBytes == 7)
        let values: [Any] = [manifest, receipt, VaultManagedSweepPending(manifest: canary, requestId: canary, createdS: 0),
                             VaultManagedPreview.done(manifest), VaultManagedSweepOutcome.done(receipt),
                             VaultPublishOutcome.published(seq: 1, etag: canary),
                             VaultGcInspection.done(VaultGcReport(plan: canary, state: "s", head: 1, declaredIds: 1, pages: 1, digest: canary,
                                                                  status: VaultGcStatus(plan: canary, state: "s", head: 1, epoch: 1, markedIds: 1)))]
        for value in values {
            var dumped = ""; dump(value, to: &dumped)
            #expect(Mirror(reflecting: value).children.isEmpty)
            for line in [String(describing: value), String(reflecting: value), "\([value])", dumped] { #expect(!line.contains(canary)) }
        }
    }

    @Test func readOnlyMutationMarksSessionWithoutGoingOffline() async throws {
        let (fake, vm, _) = try await unlockedVault()
        fake.isReadOnlyToken = true
        let browser = VaultBrowserViewModel(vault: vm)
        #expect(await browser.createFolder(named: "new") == nil)
        #expect(vm.isReadOnlySession); #expect(!vm.isOffline)
        #expect(browser.lastError == SsyncClientError.readOnly.message)
        // Reads keep working for a read-only bearer.
        #expect(try await fake.listChildren(parentId: VaultNode.rootID, sort: .name, descending: false, offset: 0, limit: 10).isEmpty == false)
        #expect(try await fake.storageFeatures() != nil)
        for call in [{ _ = try await fake.publishCheckpoint() }, { _ = try await fake.gcDeclare() },
                     { _ = try await fake.managedSweepConfirm(manifest: "m", cancel: VaultCancellationToken()) },
                     { _ = try await fake.deleteNodes(ids: ["sample-notes"]) }] as [@Sendable () async throws -> Void] {
            await #expect(throws: SsyncClientError.readOnly) { try await call() }
        }
        vm.lock(); await vm.waitForClose(); #expect(!vm.isReadOnlySession)
        vm.markReadOnlySession(); #expect(!vm.isReadOnlySession) // No effect without a session.
    }

    @Test func readOnlyDispatchedUploadFailsInsteadOfUnconfirmed() async throws {
        let (fake, vm, _) = try await unlockedVault()
        let tmp = try TempDirectory(), file = tmp.url.appendingPathComponent("a.txt"); try Data("abc".utf8).write(to: file)
        fake.isReadOnlyToken = true
        let transfers = TransferManager(vault: vm)
        try await transfers.beginUpload(parentID: VaultNode.rootID, specs: [.init(sourceURL: file, name: "a.txt", size: 3)])
        await transfers.drainWorker()
        let row = try #require(transfers.items.first)
        #expect(row.status == .failed); #expect(row.errorMessage == SsyncClientError.readOnly.message)
        #expect(transfers.lastError == SsyncClientError.readOnly.message)
        #expect(vm.isReadOnlySession); #expect(!vm.isOffline)
    }

    @Test func checkpointTrustIsSessionOnlyAndNeverPersisted() async throws {
        let fake = FakeVaultClient(), settings = TestSettings(), vm = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vm.createVault(url: "https://test", token: "t", deviceName: "d", password: "p", trustCheckpoint: true))
        #expect(vm.checkpointTrust); #expect(fake.checkpointTrustValue)
        #expect(fake.maintenanceCalls.first == "setCheckpointTrust(true)")
        let domain = settings.defaults.persistentDomain(forName: settings.suite) ?? [:]
        #expect(!domain.keys.contains { $0.lowercased().contains("checkpoint") || $0.lowercased().contains("trust") })
        vm.lock(); await vm.waitForClose()
        #expect(!vm.checkpointTrust); #expect(!fake.checkpointTrustValue)
        try #require(await vm.unlockWithPassword("p")); #expect(!vm.checkpointTrust); #expect(!fake.checkpointTrustValue)
        await vm.setSessionCheckpointTrust(true); #expect(vm.checkpointTrust); #expect(fake.checkpointTrustValue)
        await vm.resetVault(); #expect(!vm.checkpointTrust); #expect(!fake.checkpointTrustValue)
        // Backwards-compatible default: no consent.
        let other = FakeVaultClient(), vm2 = VaultViewModel(client: other, preferences: TestSettings().prefs)
        try #require(await vm2.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        #expect(!vm2.checkpointTrust); #expect(!other.checkpointTrustValue)
    }

    @Test func unlockRefreshesMaintenanceNonFatallyOnV1Server() async throws {
        let fake = FakeVaultClient(); fake.storageFeaturesResult = nil
        fake.managedSweepPendingList = [.init(manifest: "m1", requestId: "r1", createdS: 1)]
        let (_, vm, _) = try await unlockedVault(fake)
        try await eventually { vm.managedPending.count == 1 }
        #expect(vm.maintenanceFeatures == nil); #expect(!vm.isOffline); #expect(vm.state == .unlocked)
        let v2 = FakeVaultClient(), (_, vm2, _) = try await unlockedVault(v2)
        try await eventually { vm2.maintenanceFeatures != nil }
        #expect(vm2.maintenanceFeatures?.gc == .plan)
    }

    @Test func publishGcAndSweepFlowsPopulateState() async throws {
        let (fake, vm, _) = try await unlockedVault()
        await vm.publishCheckpoint()
        guard case .published = vm.checkpointOutcome else { Issue.record("publish"); return }
        #expect(vm.checkpointNoticeKey == "maintenance.checkpoint.published"); #expect(!vm.checkpointBusy)
        await vm.loadGcLivePreview(); #expect(vm.gcPreview != nil)
        await vm.declareGcPlan(); guard case .done(let report) = vm.gcInspection else { Issue.record("gc"); return }
        #expect(!report.status.sweepable)
        fake.managedSweepPendingList = [.init(manifest: "keep", requestId: "r", createdS: 1)]
        await vm.refreshManagedSweepPending(); #expect(vm.managedPending.map(\.manifest) == ["keep"])
        await vm.cancelManagedSweep(manifest: "keep"); #expect(vm.managedPending.isEmpty)
        await vm.previewManagedSweep(); let sealed = try #require(vm.managedPreview)
        await vm.confirmManagedSweep(manifest: sealed.manifest)
        guard case .done(let receipt) = vm.sweepOutcome else { Issue.record("sweep"); return }
        #expect(receipt.manifest == sealed.manifest); #expect(vm.managedPreview == nil)
        fake.managedSweepPreviewResult = .unsupported
        await vm.previewManagedSweep(); #expect(vm.managedUnsupported); #expect(vm.managedPreview == nil)
        fake.nextError = .network
        await vm.loadGcLivePreview(); #expect(vm.maintenanceError == SsyncClientError.network.message)
        vm.clearMaintenanceError(); #expect(vm.maintenanceError == nil)
    }

    @Test func confirmSweepIsSingleFlight() async throws {
        let (fake, vm, _) = try await unlockedVault()
        fake.managedSweepConfirmDelayNanos = 200_000_000
        let first = Task { await vm.confirmManagedSweep(manifest: "m") }
        try await eventually { vm.isSweeping }
        await vm.confirmManagedSweep(manifest: "m") // Returns immediately while the first is in flight.
        await first.value
        #expect(fake.maintenanceCalls.filter { $0 == "managedSweepConfirm" }.count == 1)
        #expect(!vm.isSweeping)
    }

    @Test func singleFlightFlagIsSetBeforeFirstSuspension() async throws {
        let (fake, vm, _) = try await unlockedVault()
        fake.managedSweepConfirmDelayNanos = 100_000_000
        async let a: Void = vm.confirmManagedSweep(manifest: "m")
        async let b: Void = vm.confirmManagedSweep(manifest: "m")
        _ = await (a, b)
        #expect(fake.maintenanceCalls.filter { $0 == "managedSweepConfirm" }.count == 1)
    }

    @Test(arguments: [true, false])
    func connectionUpdateRestoresMaintenanceAndRevokesTrust(succeeds: Bool) async throws {
        let (fake, vm, _) = try await unlockedVault()
        // Startup publishes stats only after its maintenance refresh has finished.
        // Features alone leave pending/stats calls able to consume the one-shot error.
        try await eventually { vm.serverStats != nil }
        try #require(vm.maintenanceFeatures != nil)
        fake.managedSweepPendingList = [.init(manifest: "keep", requestId: "r", createdS: 1)]
        await vm.setSessionCheckpointTrust(true); #expect(vm.checkpointTrust && fake.checkpointTrustValue)
        if !succeeds { fake.nextError = .network }
        #expect(await vm.updateConnection(url: "https://other.test", token: "t2", deviceName: "d") == succeeds)
        // Controls come back without a lock/unlock cycle; consent is revoked natively too.
        #expect(vm.maintenanceFeatures == fake.storageFeaturesResult)
        #expect(vm.managedPending.map(\.manifest) == ["keep"])
        #expect(!vm.checkpointTrust); #expect(!fake.checkpointTrustValue)
    }

    @Test(arguments: ["lock", "reset", "updateConnection"])
    func lifecycleWipesMaintenanceAndFencesLateReplies(_ action: String) async throws {
        let (fake, vm, _) = try await unlockedVault()
        try await eventually { vm.maintenanceFeatures != nil }
        await vm.setSessionCheckpointTrust(true); await vm.loadGcLivePreview(); await vm.declareGcPlan(); await vm.publishCheckpoint()
        await vm.previewManagedSweep()
        #expect(vm.checkpointTrust && vm.gcPreview != nil && vm.managedPreview != nil && vm.checkpointOutcome != nil)
        fake.managedSweepConfirmDelayNanos = 300_000_000
        let sweep = Task { await vm.confirmManagedSweep(manifest: "late") }
        try await eventually { vm.isSweeping }
        vm.markReadOnlySession(); #expect(vm.isReadOnlySession)
        fake.callDelayNanos = 100_000_000
        let late = Task { await vm.refreshMaintenance() }
        switch action {
        case "lock": vm.lock()
        case "reset": await vm.resetVault()
        default:
            fake.callDelayNanos = 0
            #expect(await vm.updateConnection(url: "https://other.test", token: "t2", deviceName: "d"))
        }
        func wiped() -> Bool {
            !vm.isReadOnlySession && !vm.checkpointTrust && vm.maintenanceFeatures == nil && vm.checkpointOutcome == nil
                && vm.checkpointNoticeKey == nil && vm.gcPreview == nil && vm.gcInspection == nil && vm.managedPending.isEmpty
                && vm.managedPreview == nil && !vm.managedUnsupported && vm.sweepOutcome == nil && !vm.isSweeping
                && !vm.checkpointBusy && !vm.gcBusy && vm.maintenanceError == nil
        }
        if action != "updateConnection" { #expect(wiped()) }
        await sweep.value; await late.value; await vm.waitForClose()
        if action == "updateConnection" {
            // Only the pre-change session state is wiped; the late sweep reply never applies.
            #expect(vm.sweepOutcome == nil); #expect(!vm.isReadOnlySession); #expect(vm.gcInspection == nil); #expect(!vm.isSweeping)
        } else {
            #expect(wiped()); #expect(!fake.checkpointTrustValue)
        }
    }
}
