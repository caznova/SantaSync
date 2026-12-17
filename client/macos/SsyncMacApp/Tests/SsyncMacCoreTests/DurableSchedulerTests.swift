import Synchronization
import Testing

@testable import SsyncMacCore

private actor AdmissionGate {
    private var started: CheckedContinuation<Void, Never>?
    private var held: CheckedContinuation<Void, Never>?

    func hold() async {
        await withCheckedContinuation { held = $0; started?.resume(); started = nil }
    }

    func waitForHold() async {
        if held == nil { await withCheckedContinuation { started = $0 } }
    }

    func release() { held?.resume(); held = nil }
}

@MainActor
struct DurableSchedulerTests {
    private nonisolated static let job = #"{"id":1,"state":"queued","parent_id":"p","name":"test.txt","size":1,"bytes_done":0}"#

    private func makeVM(_ handler: @escaping @Sendable (DaemonRequest) throws -> String?) async ->
        (VaultViewModel, MockTransport, AppPreferences) {
        let t = MockTransport { r in
            if let result = try handler(r) { return result }
            if r.method == "status" { return MockTransport.status("unlocked") }
            if r.method == "transfer_list" { return "{\"jobs\":[\(Self.job)]}" }
            return MockTransport.defaultResult(r)
        }
        let prefs = AppPreferences(defaults: freshDefaults())
        let vm = VaultViewModel(transport: t, sessionStore: MockSessionStore(), preferences: prefs)
        await vm.start()
        return (vm, t, prefs)
    }

    @Test func parsesContractEndpointsWithoutLocalTimezoneOrNormalization() {
        #expect(TransferWindow(startUTC: "00:00", endUTC: "24:00") == .init(startMinute: 0, endMinute: 1440))
        #expect(TransferWindow(startUTC: "23:59", endUTC: "00:00") == .init(startMinute: 1439, endMinute: 0))
        #expect(TransferWindow.utcText(1440) == "24:00")
        for (start, end) in [("24:00", "00:00"), ("00:00", "24:01"), ("12:00", "12:00"),
                             ("9:00", "17:00"), ("09:60", "17:00"), ("-1:00", "17:00")] {
            #expect(TransferWindow(startUTC: start, endUTC: end) == nil)
        }
    }

    @Test func scheduleEditsPreserveOtherPolicyAndRejectionsAreAtomic() async {
        let rejected = Mutex(false)
        let (vm, t, prefs) = await makeVM { r in
            if r.method == "set_transfer_policy", rejected.withLock({ $0 }) {
                throw DaemonError(code: .invalidArgument, message: "rejected")
            }
            return nil
        }
        let windows = [TransferWindow(startMinute: 1380, endMinute: 60)]
        #expect(await vm.updateDurablePolicy(paused: false, wifiLANOnly: true, windows: windows))
        #expect(await vm.updateDurablePolicy(paused: true, wifiLANOnly: true))
        #expect(t.requests.last == .setTransferPolicy(paused: true, wifiLanOnly: true, windows: windows))
        let before = t.requests
        #expect(!(await vm.updateDurablePolicy(paused: false, wifiLANOnly: false,
                                              windows: Array(repeating: windows[0], count: 33))))
        #expect(t.requests == before)
        rejected.withLock { $0 = true }
        #expect(!(await vm.updateDurablePolicy(paused: false, wifiLANOnly: false, windows: [])))
        #expect(vm.durableWindows == windows)
        #expect(prefs.durableQueuePaused && prefs.durableQueueWiFiLANOnly)
    }

    @Test func schedulerUsesHelperAdmissionAndOnlyRunsWhenArmedAndRunnable() async {
        let blocked = Mutex(true)
        let (vm, t, _) = await makeVM { r in
            if r.method == "transfer_policy_block", blocked.withLock({ $0 }) { return #"{"block":"schedule"}"# }
            return nil
        }
        await vm.refreshDurableQueue()
        await vm.tickDurableQueue()
        #expect(!t.methods.contains("transfer_run_queue"))
        await vm.setAutomaticDurableQueue(true)
        #expect(vm.durablePolicyBlock == "schedule")
        #expect(t.methods.suffix(3) == ["set_transfer_policy", "set_network_class", "transfer_policy_block"])
        #expect(!t.methods.contains("transfer_run_queue"))
        blocked.withLock { $0 = false }
        await vm.tickDurableQueue()
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 1)
        #expect(!t.methods.contains("set_active_folder"))
        #expect(vm.durablePolicyBlock == nil)
        await vm.tickDurableQueue()
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 1)
    }

    @Test func schedulerDoesNotAdmitReadOnlyOrUnconfirmedNetwork() async {
        let (vm, t, _) = await makeVM { r in
            if r.method == "set_network_class" { throw DaemonError(code: .invalidArgument, message: "rejected") }
            return nil
        }
        vm.handle(.error(DaemonError(code: .forbidden, message: "read-only")))
        let before = t.requests
        await vm.setAutomaticDurableQueue(true)
        #expect(!vm.automaticallyRunDurableQueue)
        #expect(t.requests == before)

        let (writer, writerTransport, _) = await makeVM { r in
            if r.method == "set_network_class" { throw DaemonError(code: .invalidArgument, message: "rejected") }
            return nil
        }
        await writer.setAutomaticDurableQueue(true)
        #expect(!writer.automaticallyRunDurableQueue)
        #expect(!writerTransport.methods.contains("transfer_run_queue"))
    }

    @Test func schedulerWaitsForQueueSnapshotBeforeArming() async {
        let (vm, t, _) = await makeVM { _ in nil }
        await vm.refreshDurableQueue()
        let gate = AdmissionGate()
        t.state.withLock { $0.beforeReply = { request in
            if request.method == "transfer_list" { await gate.hold() }
        } }
        let enable = Task { await vm.setAutomaticDurableQueue(true) }
        await gate.waitForHold()
        await vm.tickDurableQueue()
        #expect(!t.methods.contains("transfer_run_queue"))
        await gate.release()
        await enable.value
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 1)
    }

    @Test func malformedAdmissionReplyCannotStartAGroup() async {
        let (vm, t, _) = await makeVM { $0.method == "transfer_policy_block" ? "{}" : nil }
        await vm.setAutomaticDurableQueue(true)
        #expect(!vm.automaticallyRunDurableQueue)
        #expect(!t.methods.contains("transfer_run_queue"))
    }

    @Test func policyBlockAfterAdmissionDoesNotDisarmScheduler() async {
        let blocked = Mutex(true)
        let (vm, t, _) = await makeVM { request in
            if request.method == "transfer_run_queue", blocked.withLock({ $0 }) {
                throw DaemonError(code: .policyBlocked, message: "Schedule changed at dispatch")
            }
            return nil
        }
        await vm.setAutomaticDurableQueue(true)
        #expect(vm.automaticallyRunDurableQueue)
        #expect(vm.errorMessages.isEmpty)
        blocked.withLock { $0 = false }
        await vm.tickDurableQueue()
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 2)
    }

    // MARK: upload_busy (typed `429 upload_busy`)

    @Test func uploadBusyDoesNotDisarmSchedulerAndHoldsTicksForTheStatedDelay() async {
        let busy = Mutex(true)
        let (vm, t, _) = await makeVM { request in
            if request.method == "transfer_run_queue", busy.withLock({ $0 }) {
                throw DaemonError(code: .uploadBusy, message: "upload busy", retryAfterMs: 60_000)
            }
            return nil
        }
        await vm.setAutomaticDurableQueue(true)
        #expect(vm.automaticallyRunDurableQueue)
        #expect(vm.errorMessages.isEmpty, "a transient busy denial is not an error banner in automatic mode")
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 1)
        // The server said 60 s: automatic ticks hold until then instead of spinning on a busy peer.
        await vm.tickDurableQueue()
        await vm.tickDurableQueue()
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 1)
        busy.withLock { $0 = false }
        await vm.tickDurableQueue()
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 1, "still held by the stated delay")
    }

    @Test(arguments: [DaemonErrorCode.rateLimited, .uploadBusy])
    func refusedQueueResumesSameJob(code: DaemonErrorCode) async throws {
        let runs = Mutex(0)
        let sentAt = Mutex<[ContinuousClock.Instant]>([])
        let (vm, t, _) = await makeVM { request in
            guard request.method == "transfer_run_queue" else { return nil }
            sentAt.withLock { $0.append(.now) }
            if runs.withLock({ $0 += 1; return $0 }) == 1 {
                throw DaemonError(code: code, message: "refused", retryAfterMs: 300)
            }
            return #"{"done":1,"jobs":[{"id":1,"state":"done","parent_id":"p","name":"test.txt","size":1,"bytes_done":1}]}"#
        }
        await vm.setAutomaticDurableQueue(true)
        #expect(vm.automaticallyRunDurableQueue == (code == .uploadBusy))
        #expect(vm.durableJobs.map(\.id) == [1] && vm.durableJobs.first?.state == .queued)
        await vm.tickDurableQueue()
        #expect(runs.withLock { $0 } == 1)
        let refusedAt = ContinuousClock.now
        if code == .rateLimited {
            try await Task.sleep(for: .milliseconds(310))
            await vm.setAutomaticDurableQueue(true)
        } else {
            // Real monotonic clock: keep ticking early; only the stated floor may release the run.
            while runs.withLock({ $0 }) == 1, refusedAt.duration(to: .now) < .seconds(10) {
                await vm.tickDurableQueue()
                try await Task.sleep(for: .milliseconds(10))
            }
        }
        let sends = sentAt.withLock { $0 }
        #expect(sends.count == 2)
        // The refusal is sent before the app records its floor, so the gap can never be shorter.
        if sends.count == 2 {
            #expect(sends[0].duration(to: sends[1]) >= .milliseconds(300), "a send inside Retry-After reached the helper")
        }
        // The mock only reports the same row as done; it uploads nothing and proves no byte integrity.
        #expect(vm.durableJobs.map(\.id) == [1] && vm.durableJobs.first?.state == .done)
        await vm.tickDurableQueue()
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 2)
    }

    @Test(arguments: [DaemonErrorCode.rateLimited, .uploadBusy])
    func immediateRearmInsideRetryAfterCountsExtraHelperSends(code: DaemonErrorCode) async {
        let refusing = Mutex(true)
        let (vm, t, _) = await makeVM { request in
            guard request.method == "transfer_run_queue" else { return nil }
            if refusing.withLock({ $0 }) {
                throw DaemonError(code: code, message: "refused", retryAfterMs: 60_000)
            }
            return #"{"done":1,"jobs":[{"id":1,"state":"done","parent_id":"p","name":"test.txt","size":1,"bytes_done":1}]}"#
        }
        var now = ContinuousClock.now
        vm.uploadNow = { now }
        func runs() -> Int { t.methods.filter { $0 == "transfer_run_queue" }.count }
        let busy = code == .uploadBusy

        await vm.setAutomaticDurableQueue(true)
        #expect(runs() == 1)
        #expect(vm.automaticallyRunDurableQueue == busy)
        #expect(vm.uploadRetryAfterMs == (busy ? 60_000 : 0))
        if busy {
            #expect(vm.errorMessages.isEmpty)
        } else {
            #expect(vm.errorMessages.count == 1)
            #expect(vm.errorMessages.last?.contains("rate limiting requests") == true)
            #expect(vm.errorMessages.last?.contains("retry after 1 min") == true)
        }

        // Same operator action for both codes, with no time elapsed since the refusal.
        let mark = t.methods.count
        await vm.setAutomaticDurableQueue(false)
        await vm.setAutomaticDurableQueue(true)
        await vm.tickDurableQueue()
        let extra = Array(t.methods[mark...])
        #expect(extra == (busy ? ["transfer_list"] : ["transfer_list", "transfer_policy_block", "transfer_run_queue"]))
        #expect(runs() == (busy ? 1 : 2))
        #expect(vm.automaticallyRunDurableQueue == busy)
        #expect(vm.errorMessages.count == (busy ? 0 : 2))
        #expect(vm.durableJobs.map(\.id) == [1] && vm.durableJobs.first?.state == .queued)

        now = now.advanced(by: .milliseconds(59_999))
        refusing.withLock { $0 = false }
        if busy {
            await vm.tickDurableQueue()
            await vm.runDurableQueue(focus: VaultNode.rootID)
            #expect(vm.uploadRetryAfterMs == 1)
            #expect(runs() == 1, "one millisecond short of Retry-After is still held")
            now = now.advanced(by: .milliseconds(1))
            await vm.tickDurableQueue()
            #expect(runs() == 2)
        } else {
            // No app-side floor for rate_limited on this path: only the operator re-arm sends again.
            await vm.tickDurableQueue()
            #expect(runs() == 2)
            await vm.setAutomaticDurableQueue(true)
            #expect(runs() == 3)
        }
        // Mocked completion of the same row; not evidence about uploaded bytes.
        #expect(vm.durableJobs.map(\.id) == [1] && vm.durableJobs.first?.state == .done)
        #expect(vm.automaticallyRunDurableQueue)
    }

    @Test func uploadBusyWithoutAStatedDelayRetriesOnTheNextTick() async {
        let busy = Mutex(true)
        let (vm, t, _) = await makeVM { request in
            if request.method == "transfer_run_queue", busy.withLock({ $0 }) {
                throw DaemonError(code: .uploadBusy, message: "upload busy")
            }
            return nil
        }
        await vm.setAutomaticDurableQueue(true)
        #expect(vm.automaticallyRunDurableQueue && vm.errorMessages.isEmpty)
        await vm.tickDurableQueue()
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 2, "no Retry-After: only the usual tick interval")
        busy.withLock { $0 = false }
        await vm.tickDurableQueue()
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 3)
    }

    @Test func firstManualRunReportsBusyAndSubsequentRunsAreHeld() async {
        let busy = Mutex(true)
        let (vm, t, _) = await makeVM { request in
            if request.method == "transfer_run_queue", busy.withLock({ $0 }) {
                throw DaemonError(code: .uploadBusy, message: "upload busy", retryAfterMs: 2000)
            }
            return nil
        }
        await vm.runDurableQueue(focus: VaultNode.rootID)
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 1)
        #expect(!vm.automaticallyRunDurableQueue, "a manual run never arms the scheduler")
        let shown = vm.errorMessages.last ?? ""
        #expect(shown.contains("busy with other uploads") && shown.contains("retry after 2 s"))
        #expect(!shown.contains("cannot be reached"))
        await vm.runDurableQueue(focus: VaultNode.rootID)
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 1)
        // The stated delay also holds the automatic ticks armed right after.
        await vm.setAutomaticDurableQueue(true)
        await vm.tickDurableQueue()
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 1)
    }

    @Test func networkChangeDuringAdmissionInvalidatesOldDecision() async {
        let (vm, t, _) = await makeVM { _ in nil }
        let gate = AdmissionGate()
        t.state.withLock { $0.beforeReply = { request in
            if request.method == "transfer_policy_block" { await gate.hold() }
        } }
        let enable = Task { await vm.setAutomaticDurableQueue(true) }
        await gate.waitForHold()
        await vm.updateDurableNetwork(.offline)
        await gate.release()
        await enable.value
        #expect(t.requests.last == .setNetworkClass(.offline))
        #expect(!t.methods.contains("transfer_run_queue"))
    }

    @Test(arguments: [true, false])
    func lockOrDisableDuringAdmissionCannotStartAGroup(lock: Bool) async {
        let locked = Mutex(false)
        let (vm, t, _) = await makeVM { r in
            if r.method == "lock" { locked.withLock { $0 = true } }
            if r.method == "status", locked.withLock({ $0 }) { return MockTransport.status("locked") }
            return nil
        }
        let gate = AdmissionGate()
        t.state.withLock { $0.beforeReply = { request in
            if request.method == "transfer_policy_block" { await gate.hold() }
        } }
        let enable = Task { await vm.setAutomaticDurableQueue(true) }
        await gate.waitForHold()
        await vm.runDurableQueue(focus: VaultNode.rootID)
        #expect(t.methods.filter { $0 == "transfer_policy_block" }.count == 1)
        if lock { await vm.lockNow() } else { await vm.setAutomaticDurableQueue(false) }
        await gate.release()
        await enable.value
        #expect(!t.methods.contains("transfer_run_queue"))
        #expect(!vm.automaticallyRunDurableQueue)
        if lock { #expect(vm.durableJobs.isEmpty) }
    }
}
