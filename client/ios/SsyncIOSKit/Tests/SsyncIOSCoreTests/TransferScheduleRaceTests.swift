import Darwin
import Foundation
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

// Phase 3 transfer schedule: ordering of policy reads against edits, connectivity changes and
// lock (revision + lease fence), and the queue wake-up path at a UTC boundary. Every ordering
// is established by an explicit gate or a held sleeper; `eventually` is only used to wait for
// a positive outcome that an unstructured task delivers.

/// A fake whose policy reads and policy refusals can be held at a precise point.
private final class PolicyFake: FakeVaultClient, @unchecked Sendable {
    /// Consumed by the next `transferPolicyBlock`: the decision is computed first and then
    /// held, so the caller receives a value that may be obsolete by the time it returns.
    let heldBlockRead = TestValue<TestGate?>(nil)
    /// Consumed by the next `transferRun` that Core refuses with `policyBlocked`.
    let heldRefusal = TestValue<TestGate?>(nil)
    let runs = TestValue(0), blockReadsReturned = TestValue(0)
    /// Refuse every run even though `transferPolicyBlock` reports no block.
    let alwaysRefuse = TestValue(false)
    let heldRun = TestValue<TestGate?>(nil), opened = TestValue<[UInt64]>([])
    let suppressFocus = TestValue(false)

    override func setActiveFolder(_ folderID: String?) async throws {
        try await super.setActiveFolder(suppressFocus.value ? nil : folderID)
    }

    override func transferPolicyBlock() async throws -> VaultPolicyBlock? {
        let value = try await super.transferPolicyBlock()
        var gate: TestGate?
        heldBlockRead.update { gate = $0; $0 = nil }
        if let gate { await gate.enter() }
        blockReadsReturned.update { $0 += 1 }
        return value
    }

    override func transferRunQueueEligible(eligible: [UInt64], maxJobs: UInt32, sources: any VaultTransferSources, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UInt32 {
        runs.update { $0 += 1 }
        var held: TestGate?
        heldRun.update { held = $0; $0 = nil }
        if let held { await held.enter() }
        if alwaysRefuse.value { throw SsyncClientError.policyBlocked }
        do { return try await super.transferRunQueueEligible(eligible: eligible, maxJobs: maxJobs, sources: ScopedSourceRecorder(base: sources, opened: opened), progress: progress, cancel: cancel) }
        catch let error as SsyncClientError where error == .policyBlocked {
            var gate: TestGate?
            heldRefusal.update { gate = $0; $0 = nil }
            if let gate { await gate.enter() }
            throw error
        }
    }
}

/// Every boundary wait stays asleep until released or cancelled. `active` counts only live
/// waits: a wait cancelled before or while sleeping is never visible as one, so a test that
/// has awaited the arming call can address "the pending wait" without a scheduler delay.
private final class HeldSleeper: @unchecked Sendable {
    private let waits = TestValue<[Int: TestSignal]>([:])
    private let started = TestValue(0)
    let durations = TestValue<[TimeInterval]>([]), cancellations = TestValue(0)
    /// Waits ever entered (not cancelled beforehand).
    var count: Int { started.value }
    var active: Int { waits.value.count }

    func sleep(_ duration: TimeInterval) async throws {
        try Task.checkCancellation()
        let release = TestSignal()
        var id = 0
        started.update { $0 += 1; id = $0 }
        durations.update { $0.append(duration) }
        waits.update { $0[id] = release }
        await withTaskCancellationHandler {
            await release.wait()
        } onCancel: {
            self.waits.update { $0[id] = nil }
            release.signal(); self.cancellations.update { $0 += 1 }
        }
        waits.update { $0[id] = nil }
        try Task.checkCancellation()
    }

    func releaseLatest() {
        let all = waits.value
        if let latest = all.keys.max() { all[latest]?.signal() }
    }
}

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

private struct ScopedSourceRecorder: VaultTransferSources {
    let base: any VaultTransferSources
    let opened: TestValue<[UInt64]>

    func open(job: UInt64) throws -> any VaultByteSource {
        opened.update { $0.append(job) }
        return try base.open(job: job)
    }
}

@Suite("Transfer schedule: fenced policy reads and queue wake-up") @MainActor
struct TransferScheduleRaceTests {
    private typealias Spec = TransferManager.UploadUploadSpec
    private static let day0 = TimeInterval(20_000 * 86_400)
    /// The only window: 01:00–02:00 UTC.
    private static let window = VaultTimeWindow(startMinute: 60, endMinute: 120)
    private let scheduleMessage = VaultPolicyBlock.schedule.message

    private static func at(_ hour: Int, _ minute: Int, _ second: Int = 0) -> Date {
        Date(timeIntervalSince1970: day0 + TimeInterval(hour * 3600 + minute * 60 + second))
    }

    @MainActor final class Env {
        fileprivate let fake = PolicyFake(), sleeper = HeldSleeper()
        let settings = TestSettings(), now: TestValue<Date>
        let vm: VaultViewModel
        var admissions = 0
        var manager: TransferManager?, sandbox: TempDirectory?, file: URL?

        fileprivate init(start: Date, windows: [VaultTimeWindow]) async throws {
            let now = TestValue(start); self.now = now
            fake.scheduleMinute = { VaultTimeWindow.utcMinute(of: now.value) }
            settings.prefs.transferPolicyWindows = windows
            vm = VaultViewModel(client: fake, preferences: settings.prefs)
            vm.scheduleClock = { now.value }
            vm.scheduleSleeper = { [sleeper] in try await sleeper.sleep($0) }
            vm.onAdmissionChanged = { [weak self] in self?.admissions += 1; self?.manager?.resumePolicyBlocked() }
            try #require(await vm.createVault(url: "https://example.test", token: "t", deviceName: "d", password: "p"))
            await vm.reportNetworkClass(.wifi)
            admissions = 0
        }

        fileprivate func makeManager() throws -> TransferManager {
            let tmp = try TempDirectory(), file = tmp.url.appendingPathComponent("scheduled.txt")
            try Data("payload".utf8).write(to: file)
            let manager = TransferManager(vault: vm, protectedPaths: [tmp.url], storagePaths: try tmp.paths(), durableUploads: true)
            self.manager = manager; sandbox = tmp; self.file = file
            return manager
        }

        fileprivate func upload() async throws {
            try await manager!.beginIsolatedUpload(parentID: VaultNode.rootID, specs: [Spec(sourceURL: file!, name: "scheduled.txt", size: 7)])
        }

        func finish() async { vm.lock(); await vm.waitForClose() }
    }

    private func settle() async { for _ in 0..<50 { await Task.yield() } }

    // MARK: - MF3: revision + lease fence

    @Test("A boundary read held across a schedule edit is dropped: it cannot publish, notify or re-arm")
    func heldBoundaryReadIsDroppedAfterEdit() async throws {
        let env = try await Env(start: Self.at(0, 59, 17), windows: [Self.window])
        #expect(env.vm.policyBlock == .schedule)
        let lease = try #require(env.vm.gate.lease), revision = env.vm.currentPolicyRevision, gate = TestGate()
        env.fake.heldBlockRead.update { $0 = gate }
        let read = Task { await env.vm.scheduleBoundaryReached(revision: revision, lease: lease) }
        await gate.waitForEntry() // The read already holds the old decision: `.schedule`.
        env.settings.prefs.transferPolicyWindows = []
        await env.vm.transferPolicyDidChange()
        #expect(env.vm.policyBlock == nil); #expect(env.admissions == 1); #expect(!env.vm.scheduleRefreshArmed)
        #expect(env.vm.currentPolicyRevision != revision)
        await gate.release(); await read.value
        #expect(env.vm.policyBlock == nil, "the obsolete read must not overwrite the newer block")
        #expect(env.admissions == 1); #expect(!env.vm.scheduleRefreshArmed, "and must not re-arm a timer for removed windows")
        await env.finish()
    }

    @Test("The timer-owned read stays cancellable while it awaits Core")
    func timerOwnedReadIsRetiredByAnEdit() async throws {
        let env = try await Env(start: Self.at(0, 59, 17), windows: [Self.window])
        try await eventually { env.sleeper.active == 1 }
        let gate = TestGate(), sleeps = env.sleeper.count, returned = env.fake.blockReadsReturned.value
        env.fake.heldBlockRead.update { $0 = gate }
        env.sleeper.releaseLatest() // The clock did not move: the read still sees `.schedule`.
        await gate.waitForEntry()
        #expect(env.vm.scheduleRefreshArmed, "the in-flight read is still the stored handle")
        env.settings.prefs.transferPolicyWindows = []
        await env.vm.transferPolicyDidChange()
        #expect(env.vm.policyBlock == nil); #expect(env.admissions == 1); #expect(!env.vm.scheduleRefreshArmed)
        await gate.release()
        try await eventually { env.fake.blockReadsReturned.value >= returned + 2 }
        await settle()
        #expect(env.vm.policyBlock == nil); #expect(env.admissions == 1); #expect(!env.vm.scheduleRefreshArmed)
        #expect(env.sleeper.count == sleeps, "no boundary wait was armed for a schedule without windows")
        await env.finish()
    }

    @Test("A policy-edit read held across a newer edit is dropped")
    func heldEditReadIsDroppedAfterNewerEdit() async throws {
        let env = try await Env(start: Self.at(0, 59, 17), windows: [])
        #expect(env.vm.policyBlock == nil)
        let gate = TestGate()
        env.settings.prefs.transferPolicyWindows = [Self.window]
        env.fake.heldBlockRead.update { $0 = gate }
        let older = Task { await env.vm.transferPolicyDidChange() }
        await gate.waitForEntry() // Holds `.schedule` for the window.
        #expect(env.vm.policyBlock == nil, "nothing is published before the post-await check")
        env.settings.prefs.transferPolicyWindows = []
        await env.vm.transferPolicyDidChange()
        #expect(env.vm.policyBlock == nil); #expect(env.admissions == 1)
        await gate.release(); await older.value
        #expect(env.vm.policyBlock == nil); #expect(env.admissions == 1); #expect(!env.vm.scheduleRefreshArmed)
        #expect(try await env.fake.transferPolicyBlock() == nil)
        await env.finish()
    }

    @Test("A read whose saved policy changed without a new request is re-done, not published")
    func editWithoutRequestIsNotPublishedStale() async throws {
        let env = try await Env(start: Self.at(0, 59, 17), windows: [])
        let gate = TestGate()
        env.fake.heldBlockRead.update { $0 = gate }
        let request = Task { await env.vm.transferPolicyDidChange() }
        await gate.waitForEntry() // Holds nil (no windows).
        env.settings.prefs.transferPolicyWindows = [Self.window] // Stored; its request has not started.
        await gate.release(); await request.value
        #expect(env.vm.policyBlock == .schedule); #expect(try await env.fake.transferPolicyBlock() == .schedule)
        #expect(env.admissions == 1); #expect(env.vm.scheduleRefreshArmed)
        await env.finish()
    }

    @Test("A read held across a connectivity change is dropped")
    func heldReadIsDroppedAfterNetworkChange() async throws {
        let env = try await Env(start: Self.at(1, 30), windows: [Self.window])
        #expect(env.vm.policyBlock == nil)
        let gate = TestGate()
        env.fake.heldBlockRead.update { $0 = gate }
        let offline = Task { await env.vm.reportNetworkClass(.offline) }
        await gate.waitForEntry() // Holds `.network`.
        await env.vm.reportNetworkClass(.wifi)
        #expect(env.vm.policyBlock == nil); #expect(env.admissions == 1)
        await gate.release(); await offline.value
        #expect(env.vm.policyBlock == nil, "the offline decision is obsolete"); #expect(env.admissions == 1)
        #expect(try await env.fake.transferPolicyBlock() == nil)
        await env.finish()
    }

    @Test("A read held across lock and re-unlock cannot publish into the new session")
    func heldReadIsDroppedAfterLockAndReunlock() async throws {
        let env = try await Env(start: Self.at(0, 59, 17), windows: [Self.window])
        let lease = try #require(env.vm.gate.lease), revision = env.vm.currentPolicyRevision, gate = TestGate()
        env.fake.heldBlockRead.update { $0 = gate }
        let read = Task { await env.vm.scheduleBoundaryReached(revision: revision, lease: lease) }
        await gate.waitForEntry() // Holds `.schedule` from the old session.
        env.vm.lock(); await env.vm.waitForClose()
        #expect(env.vm.policyBlock == nil); #expect(!env.vm.scheduleRefreshArmed)
        env.now.update { $0 = Self.at(1, 0, 1) } // The window is open for the next session.
        #expect(await env.vm.unlockWithPassword("p"))
        #expect(env.vm.policyBlock == nil)
        await gate.release(); await read.value
        #expect(env.vm.policyBlock == nil, "the old session's decision must not reach the new one")
        #expect(env.admissions == 0); #expect(env.vm.scheduleRefreshArmed)
        // And a lock alone: the held read is dropped while locked.
        let lease2 = try #require(env.vm.gate.lease), revision2 = env.vm.currentPolicyRevision, gate2 = TestGate()
        env.fake.heldBlockRead.update { $0 = gate2 }
        let read2 = Task { await env.vm.scheduleBoundaryReached(revision: revision2, lease: lease2) }
        await gate2.waitForEntry()
        env.vm.lock(); await env.vm.waitForClose()
        await gate2.release(); await read2.value
        #expect(env.vm.policyBlock == nil); #expect(!env.vm.scheduleRefreshArmed); #expect(env.admissions == 0)
    }

    @Test("Unlock re-checks the saved policy after its block query, before the gate opens")
    func unlockRechecksPolicyAfterTheBlockQuery() async throws {
        let env = try await Env(start: Self.at(0, 59, 17), windows: [])
        env.vm.lock(); await env.vm.waitForClose()
        let gate = TestGate()
        env.fake.heldBlockRead.update { $0 = gate }
        let unlock = Task { await env.vm.unlockWithPassword("p") }
        await gate.waitForEntry() // Holds nil: nothing was restricted when it was read.
        #expect(env.vm.gate.lease == nil)
        env.settings.prefs.transferPolicyPaused = true
        await gate.release()
        #expect(await unlock.value)
        #expect(env.vm.policyBlock == .paused, "the gate opened on the decision for the current policy")
        #expect(try await env.fake.transferPolicyBlock() == .paused)
        await env.finish()
    }

    // MARK: - MF2: the wake-up path

    @Test("Timer expiry at the opening boundary re-reads Core and resumes the schedule-paused row")
    func boundaryTimerWakesThePausedRow() async throws {
        let env = try await Env(start: Self.at(0, 59, 17), windows: [Self.window])
        let manager = try env.makeManager()
        try await env.upload(); await manager.drainWorker()
        let row = try #require(manager.rows.first)
        #expect(row.status == .paused); #expect(row.errorMessage == scheduleMessage); #expect(env.fake.runs.value == 1)
        #expect(env.vm.scheduleRefreshArmed)
        try await eventually { env.sleeper.active == 1 }
        #expect(env.sleeper.durations.value.last == 44, "00:59:17 to 01:00:01")
        let sleeps = env.sleeper.count
        env.now.update { $0 = Self.at(1, 0, 1) }
        env.sleeper.releaseLatest()
        try await eventually { manager.rows.first?.status == .finished }
        #expect(env.vm.policyBlock == nil); #expect(env.admissions == 1); #expect(env.fake.runs.value == 2)
        #expect(env.fake.allNodes.contains { $0.name == "scheduled.txt" })
        // Re-armed for the closing boundary (02:00:01), stepped.
        try await eventually { env.sleeper.count == sleeps + 1 && env.sleeper.active == 1 }
        #expect(env.sleeper.durations.value.last == VaultViewModel.scheduleSleepStep)
        let cancelled = env.sleeper.cancellations.value
        await env.finish()
        #expect(!env.vm.scheduleRefreshArmed); #expect(env.sleeper.cancellations.value == cancelled + 1, "lock cancels the pending wait")
    }

    @Test("A stepped wait that tracks the clock keeps waiting; a clock jump is reconciled at once")
    func clockJumpDuringTheWaitIsNoticed() async throws {
        let env = try await Env(start: Self.at(0, 10, 17), windows: [Self.window])
        let manager = try env.makeManager()
        try await env.upload(); await manager.drainWorker()
        #expect(manager.rows.first?.status == .paused)
        try await eventually { env.sleeper.active == 1 }
        let first = env.sleeper.count, reads = env.fake.blockReadsReturned.value
        #expect(env.sleeper.durations.value.last == VaultViewModel.scheduleSleepStep)
        // One step of real progress: no read, just the next step.
        env.now.update { $0 = Self.at(0, 11, 17) }
        env.sleeper.releaseLatest()
        try await eventually { env.sleeper.count == first + 1 && env.sleeper.active == 1 }
        #expect(env.fake.blockReadsReturned.value == reads); #expect(env.admissions == 0); #expect(env.vm.policyBlock == .schedule)
        // The wall clock is set forward into the window while the task sleeps.
        env.now.update { $0 = Self.at(1, 15) }
        env.sleeper.releaseLatest()
        try await eventually { manager.rows.first?.status == .finished }
        #expect(env.vm.policyBlock == nil); #expect(env.admissions == 1)
        await env.finish()
    }

    @Test("Foreground / clock-change reconciliation re-reads the schedule and wakes the queue")
    func reconcileWakesAfterTheClockMoved() async throws {
        let env = try await Env(start: Self.at(0, 10, 17), windows: [Self.window])
        let manager = try env.makeManager()
        try await env.upload(); await manager.drainWorker()
        #expect(manager.rows.first?.status == .paused)
        env.now.update { $0 = Self.at(1, 15) } // The app was suspended; nothing fired.
        #expect(env.vm.policyBlock == .schedule)
        await env.vm.reconcileTransferSchedule()
        #expect(env.vm.policyBlock == nil); #expect(env.admissions == 1)
        try await eventually { manager.rows.first?.status == .finished }
        // Closing: the clock leaves the window; the status follows, the armed wait is replaced.
        env.now.update { $0 = Self.at(2, 0, 30) }
        await env.vm.reconcileTransferSchedule()
        #expect(env.vm.policyBlock == .schedule); #expect(env.vm.scheduleRefreshArmed)
        // Without windows nothing depends on the clock: no request at all.
        env.settings.prefs.transferPolicyWindows = []; await env.vm.transferPolicyDidChange()
        let revision = env.vm.currentPolicyRevision
        await env.vm.reconcileTransferSchedule()
        #expect(env.vm.currentPolicyRevision == revision)
        await env.finish()
    }

    @Test("The window opens while Core's refusal is still in flight: the row runs again instead of parking")
    func openingObservedBeforeTheRowPauses() async throws {
        let env = try await Env(start: Self.at(0, 59, 17), windows: [Self.window])
        let manager = try env.makeManager(), refusal = TestGate()
        env.fake.heldRefusal.update { $0 = refusal }
        try await env.upload()
        await refusal.waitForEntry() // Core refused; the row has not recorded its pause.
        #expect(manager.rows.first?.status == .active)
        env.now.update { $0 = Self.at(1, 0, 1) }
        await env.vm.reconcileTransferSchedule() // The opening wake-up scans now and finds no paused row.
        #expect(env.vm.policyBlock == nil); #expect(env.admissions == 1)
        #expect(manager.rows.first?.status == .active)
        await refusal.release(); await manager.drainWorker()
        #expect(manager.rows.first?.status == .finished, "no later wake-up is due; the row must not stay paused")
        #expect(manager.rows.first?.errorMessage == nil); #expect(env.fake.runs.value == 2)
        await env.finish()
    }

    @Test("The window opens while the row's reason query is in flight: the stale reason does not park the row")
    func openingObservedDuringTheReasonQuery() async throws {
        let env = try await Env(start: Self.at(0, 59, 17), windows: [Self.window])
        let manager = try env.makeManager(), refusal = TestGate(), reason = TestGate()
        env.fake.heldRefusal.update { $0 = refusal }
        try await env.upload()
        await refusal.waitForEntry()
        env.fake.heldBlockRead.update { $0 = reason }
        await refusal.release()
        await reason.waitForEntry() // The row's query holds `.schedule`.
        env.now.update { $0 = Self.at(1, 0, 1) }
        await env.vm.reconcileTransferSchedule()
        #expect(env.vm.policyBlock == nil); #expect(env.admissions == 1); #expect(manager.rows.first?.status == .active)
        await reason.release(); await manager.drainWorker()
        #expect(manager.rows.first?.status == .finished); #expect(env.fake.runs.value == 2)
        await env.finish()
    }

    @Test("An explicit Pause during the reason query wins and is not undone by a later opening")
    func explicitPauseDuringTheReasonQueryWins() async throws {
        let env = try await Env(start: Self.at(0, 59, 17), windows: [Self.window])
        let manager = try env.makeManager(), refusal = TestGate(), reason = TestGate()
        env.fake.heldRefusal.update { $0 = refusal }
        try await env.upload()
        await refusal.waitForEntry()
        env.fake.heldBlockRead.update { $0 = reason }
        await refusal.release(); await reason.waitForEntry()
        let id = try #require(manager.rows.first?.id)
        manager.pause(id)
        #expect(manager.rows.first?.status == .pausing)
        await reason.release(); await manager.drainWorker()
        #expect(manager.rows.first?.status == .paused); #expect(manager.rows.first?.errorMessage == nil)
        env.now.update { $0 = Self.at(1, 0, 1) }
        await env.vm.reconcileTransferSchedule(); await settle(); await manager.drainWorker()
        #expect(env.admissions == 1)
        #expect(manager.rows.first?.status == .paused, "a user pause carries no policy message and is not auto-resumed")
        #expect(env.fake.runs.value == 1)
        await manager.resume(id)
        #expect(manager.rows.first?.status == .finished)
        await env.finish()
    }

    @Test("Lock during the reason query: the retired attempt touches no row of the next session")
    func lockDuringTheReasonQuery() async throws {
        let env = try await Env(start: Self.at(0, 59, 17), windows: [Self.window])
        let manager = try env.makeManager(), refusal = TestGate(), reason = TestGate()
        env.fake.heldRefusal.update { $0 = refusal }
        try await env.upload()
        await refusal.waitForEntry()
        env.fake.heldBlockRead.update { $0 = reason }
        await refusal.release(); await reason.waitForEntry()
        env.vm.lock()
        #expect(manager.rows.isEmpty)
        await reason.release(); await manager.drainWorker(); await env.vm.waitForClose()
        #expect(manager.rows.isEmpty); #expect(manager.lastError == nil); #expect(!manager.isProcessing)
        #expect(env.fake.runs.value == 1)
    }

    @Test("Immediate re-runs after a refusal are bounded: a refusing Core cannot spin the worker")
    func readmissionIsBounded() async throws {
        let env = try await Env(start: Self.at(1, 30), windows: [Self.window])
        let manager = try env.makeManager()
        env.fake.alwaysRefuse.update { $0 = true } // Refuses, yet reports no block.
        try await env.upload(); await manager.drainWorker()
        #expect(env.fake.runs.value == 1 + TransferManager.policyReadmitLimit)
        #expect(manager.rows.first?.status == .paused)
        #expect(manager.rows.first?.errorMessage == SsyncClientError.policyBlocked.message)
        // A later admission change starts a fresh, equally bounded cycle and can succeed.
        env.fake.alwaysRefuse.update { $0 = false }
        manager.resumePolicyBlocked()
        try await eventually { manager.rows.first?.status == .finished }
        await env.finish()
    }

    // MARK: - MF1 through the queue (fake Core)

    @Test("An unreadable stored schedule keeps the queue paused after unlock until it is replaced or cleared")
    func corruptScheduleBlocksTheQueue() async throws {
        let env = try await Env(start: Self.at(1, 30), windows: [Self.window])
        let manager = try env.makeManager()
        env.vm.lock(); await env.vm.waitForClose()
        env.settings.defaults.set("60-120,bad", forKey: AppPreferences.transferPolicyWindowsKey)
        let relaunched = AppPreferences(defaults: env.settings.defaults, suiteName: env.settings.suite)
        #expect(relaunched.purgeUnexpectedKeys() == 1)
        #expect(await env.vm.unlockWithPassword("p"))
        #expect(env.vm.transferScheduleNeedsRepair); #expect(env.vm.policyBlock == .paused)
        #expect(!env.vm.scheduleRefreshArmed)
        try await env.upload(); await manager.drainWorker()
        #expect(manager.rows.first?.status == .paused); #expect(manager.rows.first?.errorMessage == VaultPolicyBlock.paused.message)
        #expect(!env.fake.allNodes.contains { $0.name == "scheduled.txt" })
        // Reconciliation and connectivity changes do not lift it.
        await env.vm.reconcileTransferSchedule(); await env.vm.reportNetworkClass(.lan); await settle(); await manager.drainWorker()
        #expect(env.vm.policyBlock == .paused); #expect(manager.rows.first?.status == .paused)
        // The explicit clear does.
        env.settings.prefs.transferPolicyWindows = []
        #expect(!env.vm.transferScheduleNeedsRepair)
        await env.vm.transferPolicyDidChange()
        #expect(env.vm.policyBlock == nil)
        try await eventually { manager.rows.first?.status == .finished }
        await env.finish()
    }

    @Test func adoptedJobCannotBeReboundByMatchingMetadata() async throws {
        let env = try await Env(start: Self.at(0, 59, 17), windows: [])
        let manager = try env.makeManager(), tmp = try #require(env.sandbox), hold = TestGate()
        env.fake.heldRun.update { $0 = hold }
        let stamp = Self.at(0, 0)
        try FileManager.default.setAttributes([.modificationDate: stamp], ofItemAtPath: try #require(env.file).path)
        try await env.upload()
        await hold.waitForEntry()
        do {
            let original = try #require(manager.rows.first), job = try #require(manager.durableJobID(for: original.id))
            manager.pause(original.id)
            let replacement = tmp.url.appendingPathComponent("replacement")
            try Data("swapped".utf8).write(to: replacement)
            try FileManager.default.setAttributes([.modificationDate: stamp], ofItemAtPath: replacement.path)
            try await manager.beginIsolatedUpload(parentID: VaultNode.rootID, specs: [Spec(sourceURL: replacement, name: "scheduled.txt", size: 7)])
            await manager.durableEnqueueBarrier().value
            await hold.release()
            await manager.drainWorker()
            #expect(env.fake.opened.value.isEmpty)
            #expect(manager.rows.first?.status == .paused)
            #expect(manager.rows.last?.status == .failed)
            #expect(try await env.fake.transferList(offset: 0, limit: 10).first?.state == .queued)
            await manager.resume(original.id)
            let node = try #require(manager.rows.first?.nodeID)
            #expect(env.fake.opened.value == [job])
            #expect(env.fake.content(for: node) == Data("payload".utf8))
            await env.finish()
        } catch {
            await hold.release(); await env.finish()
            throw error
        }
    }

    @Test func pairedSourceOpenOrderFollowsAcceptedBrowserFocus() async throws {
        if ProcessInfo.processInfo.environment["SSYNC_VERIFY_NETWORK_DENIAL"] == "1" {
            let fd = socket(AF_INET, SOCK_STREAM, 0)
            try #require(fd >= 0)
            defer { close(fd) }
            var address = sockaddr_in()
            let length = MemoryLayout<sockaddr_in>.size
            address.sin_len = UInt8(length)
            address.sin_family = sa_family_t(AF_INET)
            address.sin_addr.s_addr = in_addr_t(INADDR_LOOPBACK).bigEndian
            address.sin_port = UInt16(9).bigEndian
            let result = withUnsafePointer(to: &address) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    let status = connect(fd, $0, socklen_t(length))
                    return (status, errno)
                }
            }
            try #require(result.0 == -1 && result.1 == EPERM)
            print("PROBE test pid=\(getpid()) loopback connect denied: EPERM (\(result.1))")
        }
        #expect(try await sourceOpenOrder(acceptFocus: false) == ["B1", "A1", "A2"])
        #expect(try await sourceOpenOrder(acceptFocus: true) == ["A1", "A2", "B1"])
    }

    private func sourceOpenOrder(acceptFocus: Bool) async throws -> [String] {
        let env = try await Env(start: Self.at(0, 59, 17), windows: [])
        let manager = try env.makeManager(), tmp = try #require(env.sandbox)
        let a = try await env.fake.createFolder(parentId: VaultNode.rootID, name: "A")
        let nested = try await env.fake.createFolder(parentId: a.id, name: "nested")
        let b = try await env.fake.createFolder(parentId: VaultNode.rootID, name: "B")
        let excluded = try await env.fake.transferEnqueue(request: UploadRequest(parentID: a.id, name: "restored", size: 1))
        try #require(await manager.restoreDurableUploads() == 1)
        let browser = VaultBrowserViewModel(vault: env.vm, monitor: AlwaysWiFiMonitor())
        let hold = TestGate()
        env.fake.heldRun.update { $0 = hold }
        func add(_ name: String, parent: String) async throws {
            let file = tmp.url.appendingPathComponent(name)
            let bytes = Data(name.utf8)
            try bytes.write(to: file)
            try FileManager.default.setAttributes([.modificationDate: Self.at(0, 0)], ofItemAtPath: file.path)
            try await manager.beginIsolatedUpload(parentID: parent, specs: [Spec(sourceURL: file, name: name, size: UInt64(bytes.count))])
        }
        do {
            try await add("B1", parent: b.id)
            await hold.waitForEntry()
            try await add("A1", parent: nested.id)
            try await add("A2", parent: a.id)
            try await add("paused", parent: a.id)
            manager.pause(try #require(manager.rows.first { $0.name == "paused" }).id)
            await manager.durableEnqueueBarrier().value
            env.fake.suppressFocus.update { $0 = !acceptFocus }
            try #require(await browser.openFolder(id: a.id))
            try #require(browser.currentFolder?.id == a.id)
            try #require(try await env.fake.activeFolder() == (acceptFocus ? a.id : nil))
            #expect(env.fake.opened.value.isEmpty)
            await hold.release()
            await manager.drainWorker()
            let jobs = try await env.fake.transferList(offset: 0, limit: 100)
            let names = Dictionary(uniqueKeysWithValues: jobs.map { ($0.id, $0.name) })
            let ids = env.fake.opened.value, order = ids.map { names[$0] ?? "?" }
            print("PROBE \(acceptFocus ? "focused" : "control") acceptedFocus=\(acceptFocus ? "A" : "nil") sourceOpen=\(order) ids=\(ids)")
            #expect(manager.rows.filter { $0.status == .finished }.count == 3)
            #expect(manager.rows.filter { $0.status == .paused }.map(\.name).sorted() == ["paused", "restored"])
            #expect(jobs.first { $0.id == excluded }?.state == .queued)
            #expect(jobs.first { $0.name == "paused" }?.state == .queued)
            await env.finish()
            return order
        } catch {
            await hold.release(); await env.finish()
            throw error
        }
    }
}
