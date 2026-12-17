import Foundation
import Testing
import SsyncBindings
@testable import SsyncIOSCore
@testable import SsyncIOSFake

/// Core's typed `429 upload_busy` deferral, mapped through the generated bindings and owned by
/// `TransferManager`: Core's `RetryInline` is the sole automatic retry owner for scoped busy;
/// Swift pauses all eligible unfinished members uniformly (never "unconfirmed", never a hard
/// failure, no Swift automatic delayed retry/timer) until an explicit Resume.
private final class BusyFake: FakeVaultClient, @unchecked Sendable {
    /// `transferRun` calls deflected with `uploadBusy` before reaching the fake driver.
    let busyRuns = TestValue(0), runs = TestValue(0), busyStreamRuns = TestValue(0)
    var busyRunLimit = 0
    var busyStreamLimit = 0
    var retryAfter: TimeInterval? = 1
    var busyRunGate: TestGate?
    var busyStreamGate: TestGate?
    var heldProgress: (TestSignal, DispatchSemaphore, TestValue<Bool>)?

    override func transferRunQueueEligible(eligible: [UInt64], maxJobs: UInt32, sources: any VaultTransferSources, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UInt32 {
        runs.update { $0 += 1 }
        if busyRuns.value < busyRunLimit {
            busyRuns.update { $0 += 1 }
            if let busyRunGate { await busyRunGate.enter() }
            if let next = eligible.min(), !cancel.isCancelled(), busyRunGate == nil {
                _ = try sources.open(job: next)
            }
            throw SsyncClientError.uploadBusy(retryAfter: retryAfter)
        }
        let observed: any VaultTransferSources
        if let (reached, release, held) = heldProgress {
            observed = HeldProgressSource(base: sources, reached: reached, release: release, held: held)
        } else { observed = sources }
        return try await super.transferRunQueueEligible(eligible: eligible, maxJobs: maxJobs, sources: observed, progress: progress, cancel: cancel)
    }

    override func uploadStream(request: SsyncIOSCore.UploadRequest, source: any VaultByteSource, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UploadOutcome {
        if busyStreamRuns.value < busyStreamLimit {
            busyStreamRuns.update { $0 += 1 }
            if let busyStreamGate { await busyStreamGate.enter() }
            throw SsyncClientError.uploadBusy(retryAfter: retryAfter)
        }
        return try await super.uploadStream(request: request, source: source, progress: progress, cancel: cancel)
    }
}

private struct HeldProgressSource: VaultTransferSources {
    let base: any VaultTransferSources
    let reached: TestSignal
    let release: DispatchSemaphore
    let held: TestValue<Bool>

    func open(job: UInt64) throws -> any VaultByteSource {
        Reader(base: try base.open(job: job), reached: reached, release: release, held: held)
    }

    private struct Reader: VaultByteSource {
        let base: any VaultByteSource
        let reached: TestSignal
        let release: DispatchSemaphore
        let held: TestValue<Bool>

        func len() throws -> UInt64 { try base.len() }
        func read(offset: UInt64, len: UInt32) throws -> Data {
            if offset == 256 * 1024 {
                var stop = false
                held.update { stop = !$0; $0 = true }
                if stop {
                    reached.signal()
                    guard release.wait(timeout: .now() + 10) == .success else { throw SsyncClientError.io }
                }
            }
            return try base.read(offset: offset, len: len)
        }
    }
}

// Each concurrent test models a separate app. Do not consume the process-wide
// picker cache shared by unrelated suites (64 descriptors, including parent chains).
private extension TransferManager {
    func beginIsolatedUpload(parentID: String, specs: [UploadUploadSpec]) async throws {
        let cache = ParentAnchorCache()
        let sources = try specs.map { spec in
            let pin = try PinnedUploadSource.open(url: spec.sourceURL, displayName: spec.name, mime: spec.mime, cache: cache)
            try #require(pin.size == spec.size)
            return pin
        }
        try await beginUpload(parentID: parentID, sources: sources)
    }
}

private let busyMessage = SsyncClientError.uploadBusy(retryAfter: nil).message
private let exhaustedMessage = TransferManager.uploadBusyExhaustedMessage

@Suite struct UploadBusyMappingTests {
    @Test func generatedBindingsErrorMapsToTypedUploadBusy() {
        #expect(SsyncClientError(.UploadBusy(retryAfter: 1.5)) == .uploadBusy(retryAfter: 1.5))
        #expect(SsyncClientError(.UploadBusy(retryAfter: nil)) == .uploadBusy(retryAfter: nil))
        #expect(SsyncClientError(.UploadBusy(retryAfter: 0)) == .uploadBusy(retryAfter: 0))
        // Distinct from the deferrals it must not be confused with.
        #expect(SsyncClientError.uploadBusy(retryAfter: nil) != .network)
        #expect(SsyncClientError.uploadBusy(retryAfter: nil) != .policyBlocked)
        #expect(SsyncClientError.uploadBusy(retryAfter: 1) != .uploadBusy(retryAfter: 2))
    }

    @Test func messageAndKeyDoNotDependOnTheHint() {
        let a = SsyncClientError.uploadBusy(retryAfter: 1.5), b = SsyncClientError.uploadBusy(retryAfter: nil)
        #expect(a.message == b.message)
        #expect(a.localizationKey == "error.uploadBusy"); #expect(b.localizationKey == "error.uploadBusy")
        #expect(a.localizedDescription == a.message)
        #expect(SsyncClientError.safeMessage(a) == b.message)
        #expect(a.message != SsyncClientError.network.message)
        #expect(a.message != SsyncClientError.policyBlocked.message)
        #expect(exhaustedMessage != a.message)
        // Every case keeps a unique message so the app's message -> key map stays injective.
        let messages = Set(SsyncClientError.allCases.map(\.message))
        #expect(messages.count == SsyncClientError.allCases.count)
        #expect(messages.contains(busyMessage))
    }

    @Test func fakeKeepsADeferredJobQueuedLikeCore() async throws {
        // The fake's own driver must mirror Core: a policy block and an upload_busy deferral
        // both leave the durable row queued; other failures mark it failed.
        let fake = FakeVaultClient(); _ = try await unlockedFake(fake)
        let job = try await fake.transferEnqueue(request: UploadRequest(parentID: VaultNode.rootID, name: "queued.txt", size: 1))
        fake.nextError = .uploadBusy(retryAfter: 1)
        await #expect(throws: SsyncClientError.uploadBusy(retryAfter: 1)) {
            _ = try await fake.transferRun(job: job, source: DataByteSource(data: Data([1])), progress: nil, cancel: VaultCancellationToken())
        }
        #expect(try await fake.transferList(offset: 0, limit: 10).first?.state == .queued)
    }
}

@Suite @MainActor struct UploadBusyTransferTests {
    private typealias Spec = TransferManager.UploadUploadSpec
    private let root = VaultNode.rootID

    private func makeManager(_ fake: BusyFake, durable: Bool = true) async throws -> (VaultViewModel, TransferManager, TempDirectory, URL) {
        // The caller must keep the TempDirectory alive: its deinit removes the source file.
        let settings = TestSettings(), vm = VaultViewModel(client: fake, preferences: settings.prefs)
        #expect(await vm.createVault(url: "https://example.test", token: "t", deviceName: "d", password: "p"))
        try await fake.setTransferPolicy(VaultTransferPolicy(paused: false, wifiLanOnly: false))
        await vm.reportNetworkClass(.wifi)
        let tmp = try TempDirectory(), file = tmp.url.appendingPathComponent("busy.txt")
        try Data("payload".utf8).write(to: file)
        let manager = TransferManager(vault: vm, protectedPaths: [tmp.url], storagePaths: try tmp.paths(), durableUploads: durable)
        return (vm, manager, tmp, file)
    }

    @Test func scopedProgressBelongsOnlyToTheOpenJob() async throws {
        let fake = BusyFake(), reached = TestSignal(), release = DispatchSemaphore(value: 0)
        fake.heldProgress = (reached, release, TestValue(false))
        let (vm, manager, sandbox, file) = try await makeManager(fake)
        let size = 256 * 1024 + 1
        try Data(repeating: 1, count: size).write(to: file)
        try await manager.beginIsolatedUpload(parentID: root, specs: [
            Spec(sourceURL: file, name: "first.bin", size: UInt64(size)),
            Spec(sourceURL: file, name: "second.bin", size: UInt64(size)),
        ])
        await reached.wait()
        defer { release.signal() }
        try await eventually { manager.rows.contains { $0.status == .active && $0.bytesDone == 256 * 1024 } }
        let sibling = try #require(manager.rows.first { $0.status == .queued })
        #expect(sibling.bytesDone == 0)
        manager.pause(sibling.id)
        release.signal()
        await manager.drainWorker()
        #expect(manager.rows.first { $0.id == sibling.id }?.status == .paused)
        #expect(try await fake.transferList(offset: 0, limit: 10).first { $0.name == sibling.name }?.state == .queued)
        vm.lock(); await vm.waitForClose(); withExtendedLifetime(sandbox) {}
    }

    @Test func callLevelUploadBusyPausesAllEligibleWithoutPerRowBlameOrImmediateRestartAndPreservesResume() async throws {
        let fake = BusyFake(); fake.busyRunLimit = 1; fake.retryAfter = 0
        let (vm, manager, sandbox, file) = try await makeManager(fake)
        try await manager.beginIsolatedUpload(parentID: root, specs: [
            Spec(sourceURL: file, name: "busy-a.txt", size: 7),
            Spec(sourceURL: file, name: "busy-b.txt", size: 7),
        ])
        await manager.drainWorker()
        let rowA = try #require(manager.rows.first { $0.name == "busy-a.txt" })
        let rowB = try #require(manager.rows.first { $0.name == "busy-b.txt" })
        // Core RetryInline is the sole automatic retry owner: Swift pauses all eligible
        // unfinished members uniformly with no per-row blame, no Swift timer, and no
        // immediate auto-restart loop; explicit resume completes each row.
        #expect(fake.runs.value == 1); #expect(!manager.isProcessing)
        #expect(rowA.status == .paused); #expect(rowA.errorMessage == exhaustedMessage); #expect(rowA.canRetry == false)
        #expect(rowB.status == .paused); #expect(rowB.errorMessage == exhaustedMessage); #expect(rowB.canRetry == false)
        #expect(manager.lastError == exhaustedMessage)
        #expect(!fake.allNodes.contains { $0.name == "busy-a.txt" || $0.name == "busy-b.txt" })
        #expect(try await fake.transferList(offset: 0, limit: 10).allSatisfy { $0.state == .queued && $0.bytesDone == 0 })

        await manager.resume(rowA.id); await manager.drainWorker()
        #expect(manager.rows.first { $0.id == rowA.id }?.status == .finished)
        #expect(manager.rows.first { $0.id == rowA.id }?.errorMessage == nil)
        #expect(manager.rows.first { $0.id == rowB.id }?.status == .paused)
        #expect(manager.lastError == exhaustedMessage)

        await manager.resume(rowB.id); await manager.drainWorker()
        #expect(manager.rows.allSatisfy { $0.status == .finished && $0.errorMessage == nil })
        #expect(manager.lastError == nil)
        #expect(fake.allNodes.contains { $0.name == "busy-a.txt" })
        #expect(fake.allNodes.contains { $0.name == "busy-b.txt" })
        #expect(fake.runs.value == 3)
        vm.lock(); await vm.waitForClose(); withExtendedLifetime(sandbox) {}
    }

    @Test func explicitResumeAfterUploadBusyClearsLastErrorBanner() async throws {
        let fake = BusyFake(); fake.busyRunLimit = 1
        let (vm, manager, sandbox, file) = try await makeManager(fake)
        try await manager.beginIsolatedUpload(parentID: root, specs: [Spec(sourceURL: file, name: "busy.txt", size: 7)])
        await manager.drainWorker()
        #expect(manager.rows.first?.status == .paused)
        #expect(manager.lastError == exhaustedMessage)
        let id = try #require(manager.rows.first?.id)
        await manager.resume(id); await manager.drainWorker()
        #expect(manager.rows.first?.status == .finished)
        #expect(manager.rows.first?.errorMessage == nil)
        #expect(manager.lastError == nil)
        vm.lock(); await vm.waitForClose(); withExtendedLifetime(sandbox) {}
    }

    @Test func cancellingSiblingBusyRowDoesNotPinLastErrorAfterExplicitResumeSucceeds() async throws {
        let fake = BusyFake(); fake.busyRunLimit = 1
        let (vm, manager, sandbox, file) = try await makeManager(fake)
        try await manager.beginIsolatedUpload(parentID: root, specs: [
            Spec(sourceURL: file, name: "busy-a.txt", size: 7),
            Spec(sourceURL: file, name: "busy-b.txt", size: 7),
        ])
        await manager.drainWorker()
        #expect(fake.runs.value == 1)
        #expect(manager.rows.count == 2)
        #expect(manager.rows.allSatisfy { $0.status == .paused && $0.errorMessage == exhaustedMessage })
        #expect(manager.lastError == exhaustedMessage)
        let cancelledID = try #require(manager.rows.first?.id)
        let survivingID = try #require(manager.rows.last?.id)
        manager.cancelItem(cancelledID)
        await manager.drainDurableQueue()
        #expect(manager.rows.first(where: { $0.id == cancelledID })?.status == .cancelled)
        #expect(manager.rows.last?.status == .paused)
        #expect(fake.runs.value == 1)
        await manager.resume(survivingID); await manager.drainWorker()
        #expect(fake.runs.value == 2)
        #expect(manager.rows.first(where: { $0.id == cancelledID })?.status == .cancelled)
        #expect(manager.rows.last?.status == .finished)
        #expect(manager.rows.last?.errorMessage == nil)
        #expect(manager.lastError == nil)
        vm.lock(); await vm.waitForClose(); withExtendedLifetime(sandbox) {}
    }

    @Test func inFlightOneShotCancelWinsAgainstUploadBusyAndCannotResurrect() async throws {
        let fake = BusyFake(); fake.busyStreamLimit = 1; fake.busyStreamGate = TestGate()
        let (vm, manager, sandbox, file) = try await makeManager(fake, durable: false)
        try await manager.beginIsolatedUpload(parentID: root, specs: [Spec(sourceURL: file, name: "busy.txt", size: 7)])
        await fake.busyStreamGate!.waitForEntry()
        let id = try #require(manager.rows.first?.id)
        manager.cancelItem(id)
        await fake.busyStreamGate!.release()
        await manager.drainWorker()
        #expect(manager.rows.first?.status == .cancelled)
        #expect(manager.lastError != exhaustedMessage && manager.lastError != busyMessage)
        #expect(fake.busyStreamRuns.value == 1)
        #expect(!fake.allNodes.contains { $0.name == "busy.txt" })
        vm.lock(); await vm.waitForClose(); withExtendedLifetime(sandbox) {}
    }

    @Test func inFlightDurableCancelWinsWithoutAutomaticRetry() async throws {
        let fake = BusyFake(); fake.busyRunLimit = 1; fake.busyRunGate = TestGate()
        let (vm, manager, sandbox, file) = try await makeManager(fake)
        try await manager.beginIsolatedUpload(parentID: root, specs: [Spec(sourceURL: file, name: "busy.txt", size: 7)])
        await fake.busyRunGate!.waitForEntry()
        let id = try #require(manager.rows.first?.id)
        manager.cancelItem(id)
        await fake.busyRunGate!.release()
        await manager.drainWorker(); await manager.drainDurableQueue()
        #expect(manager.rows.first?.status == .cancelled)
        #expect(manager.lastError != exhaustedMessage && manager.lastError != busyMessage)
        #expect(fake.runs.value == 1)
        #expect(try await fake.transferList(offset: 0, limit: 10).first?.state == .cancelled)
        vm.lock(); await vm.waitForClose(); withExtendedLifetime(sandbox) {}
    }

    @Test func inFlightPauseDoesNotAutoRestart() async throws {
        let fake = BusyFake(); fake.busyRunLimit = 1; fake.busyRunGate = TestGate()
        let (vm, manager, sandbox, file) = try await makeManager(fake)
        try await manager.beginIsolatedUpload(parentID: root, specs: [Spec(sourceURL: file, name: "busy.txt", size: 7)])
        await fake.busyRunGate!.waitForEntry()
        let id = try #require(manager.rows.first?.id)
        manager.pause(id)
        await fake.busyRunGate!.release()
        await manager.drainWorker()
        #expect(manager.rows.first?.status == .paused)
        #expect(manager.rows.first?.errorMessage == nil)
        #expect(fake.runs.value == 1)
        #expect(try await fake.transferList(offset: 0, limit: 10).first?.state == .queued)
        vm.lock(); await vm.waitForClose(); withExtendedLifetime(sandbox) {}
    }

    @Test func lockDuringBusyPauseKeepsRestorePaused() async throws {
        let fake = BusyFake(); fake.busyRunLimit = .max
        let (vm, manager, sandbox, file) = try await makeManager(fake)
        try await manager.beginIsolatedUpload(parentID: root, specs: [Spec(sourceURL: file, name: "busy.txt", size: 7)])
        await manager.drainWorker()
        #expect(manager.rows.first?.status == .paused)
        vm.lock(); await vm.waitForClose()
        #expect(manager.items.isEmpty)
        let runsAtLock = fake.runs.value
        #expect(await vm.unlockWithPassword("p"))
        #expect(await manager.restoreDurableUploads() == 1)
        #expect(manager.rows.first?.status == .paused); #expect(manager.rows.first?.errorMessage == TransferManager.restoredSourceMessage)
        #expect(fake.runs.value == runsAtLock)
        vm.lock(); await vm.waitForClose(); withExtendedLifetime(sandbox) {}
    }

    @Test func oneShotRowPausesWithoutAutoRetryAndIsNeverUnconfirmed() async throws {
        let fake = BusyFake(); fake.busyStreamLimit = 1
        let (vm, manager, sandbox, file) = try await makeManager(fake, durable: false)
        try await manager.beginIsolatedUpload(parentID: root, specs: [Spec(sourceURL: file, name: "busy.txt", size: 7)])
        await manager.drainWorker()
        #expect(manager.rows.first?.status == .paused); #expect(manager.rows.first?.errorMessage == exhaustedMessage)
        #expect(manager.rows.first?.observation == UnconfirmedObservation.none); #expect(fake.busyStreamRuns.value == 1)
        #expect(!fake.allNodes.contains { $0.name == "busy.txt" })
        let id = try #require(manager.rows.first?.id)
        await manager.resume(id); await manager.drainWorker()
        #expect(manager.rows.first?.status == .finished); #expect(manager.rows.first?.errorMessage == nil)
        #expect(fake.allNodes.contains { $0.name == "busy.txt" })
        vm.lock(); await vm.waitForClose(); withExtendedLifetime(sandbox) {}
    }

    @Test func admissionChangeLeavesBusyPausedRowPausedUntilExplicitResume() async throws {
        let fake = BusyFake(); fake.busyRunLimit = 1
        let (vm, manager, sandbox, file) = try await makeManager(fake)
        try await manager.beginIsolatedUpload(parentID: root, specs: [Spec(sourceURL: file, name: "busy-admission.txt", size: 7)])
        await manager.drainWorker()
        let id = try #require(manager.rows.first?.id)
        #expect(fake.runs.value == 1)
        #expect(manager.rows.first?.status == .paused)
        #expect(manager.rows.first?.errorMessage == exhaustedMessage)

        await vm.reportNetworkClass(.cellular)
        await vm.reportNetworkClass(.wifi)
        manager.resumePolicyBlocked()
        await manager.drainWorker()
        #expect(fake.runs.value == 1)
        #expect(!manager.isProcessing)
        #expect(manager.rows.first?.status == .paused)
        #expect(manager.rows.first?.errorMessage == exhaustedMessage)
        #expect(!fake.allNodes.contains { $0.name == "busy-admission.txt" })

        await manager.resume(id); await manager.drainWorker()
        #expect(fake.runs.value == 2)
        #expect(manager.rows.first?.status == .finished)
        #expect(manager.rows.first?.errorMessage == nil)
        #expect(fake.allNodes.contains { $0.name == "busy-admission.txt" })
        vm.lock(); await vm.waitForClose(); withExtendedLifetime(sandbox) {}
    }

    @Test func admissionChangeResumesPolicyBlockedWhileKeepingBusyPausedUntilSingleExplicitResume() async throws {
        let fake = BusyFake(); fake.busyRunLimit = 1
        let (vm, manager, sandbox, file) = try await makeManager(fake)
        try await manager.beginIsolatedUpload(parentID: root, specs: [Spec(sourceURL: file, name: "busy-row.txt", size: 7)])
        await manager.drainWorker()
        let busyID = try #require(manager.rows.first { $0.name == "busy-row.txt" }?.id)
        #expect(fake.runs.value == 1)
        #expect(manager.rows.first { $0.id == busyID }?.status == .paused)
        #expect(manager.rows.first { $0.id == busyID }?.errorMessage == exhaustedMessage)

        await vm.reportNetworkClass(.offline)
        try await manager.beginIsolatedUpload(parentID: root, specs: [Spec(sourceURL: file, name: "policy-row.txt", size: 7)])
        await manager.drainWorker()
        let policyID = try #require(manager.rows.first { $0.name == "policy-row.txt" }?.id)
        #expect(manager.rows.first { $0.id == policyID }?.status == .paused)
        #expect(manager.rows.first { $0.id == policyID }?.errorMessage == VaultPolicyBlock.network.message)
        let runsBeforeAdmission = fake.runs.value

        await vm.reportNetworkClass(.wifi)
        manager.resumePolicyBlocked()
        try await eventually { manager.rows.first { $0.id == policyID }?.status == .finished }
        await manager.drainWorker()
        #expect(fake.runs.value == runsBeforeAdmission + 1)
        #expect(manager.rows.first { $0.id == policyID }?.status == .finished)
        #expect(manager.rows.first { $0.id == busyID }?.status == .paused)
        #expect(manager.rows.first { $0.id == busyID }?.errorMessage == exhaustedMessage)
        #expect(!fake.allNodes.contains { $0.name == "busy-row.txt" })

        let runsBeforeExplicitResume = fake.runs.value
        async let firstResume: Void = manager.resume(busyID)
        async let secondResume: Void = manager.resume(busyID)
        _ = await (firstResume, secondResume)
        await manager.drainWorker()
        #expect(fake.runs.value == runsBeforeExplicitResume + 1)
        #expect(manager.rows.first { $0.id == busyID }?.status == .finished)
        #expect(manager.rows.first { $0.id == busyID }?.errorMessage == nil)
        #expect(manager.lastError != exhaustedMessage)
        #expect(fake.allNodes.contains { $0.name == "busy-row.txt" })
        vm.lock(); await vm.waitForClose(); withExtendedLifetime(sandbox) {}
    }
}
