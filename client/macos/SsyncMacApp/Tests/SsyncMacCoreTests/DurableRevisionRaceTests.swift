import Foundation
import Synchronization
import Testing
@testable import SsyncMacCore

private actor RevisionRaceGate {
    private var waiter: CheckedContinuation<Void, Never>?
    private var held: CheckedContinuation<Void, Never>?
    func hold() async { await withCheckedContinuation { held = $0; waiter?.resume(); waiter = nil } }
    func wait() async { if held == nil { await withCheckedContinuation { waiter = $0 } } }
    func open() { held?.resume(); held = nil }
}

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct DurableRevisionRaceTests {
    private func makeVM(_ t: MockTransport, scopes: SecurityScopeRegistry = SecurityScopeRegistry()) async -> VaultViewModel {
        let vm = VaultViewModel(transport: t, sessionStore: MockSessionStore(),
                                preferences: AppPreferences(defaults: freshDefaults()), sourceScopes: scopes)
        await vm.start()
        return vm
    }

    private func job(_ id: UInt64, _ state: DurableTransferState) -> DurableTransferJob {
        DurableTransferJob(id: id, state: state, parentID: "p", name: "source", size: 1,
                           bytesDone: 0, nodeID: nil, error: nil)
    }

    // A missing fire-and-forget RPC must fail, not leave a continuation waiting forever.
    private func waitForRequest(_ request: DaemonRequest, in t: MockTransport) async -> Bool {
        let deadline = ContinuousClock.now + .seconds(2)
        while !t.requests.contains(request), ContinuousClock.now < deadline {
            try? await Task.sleep(for: .milliseconds(1))
        }
        return t.requests.contains(request)
    }

    @Test(arguments: [false, true])
    func offlineObservationSurvivesUnrelatedRevisionDuringDrain(editPolicy: Bool) async {
        let drain = RevisionRaceGate()
        let t = MockTransport { r in
            if r.method == "status" { return MockTransport.status("unlocked") }
            if r.method == "transfer_list" {
                return #"{"jobs":[{"id":1,"state":"queued","parent_id":"p","name":"source","size":1,"bytes_done":0}]}"#
            }
            return MockTransport.defaultResult(r)
        }
        t.state.withLock { $0.beforeReply = { r in
            if r.method == "transfer_run_queue" { await drain.hold() }
        } }
        let vm = await makeVM(t)
        let run = Task { await vm.setAutomaticDurableQueue(true) }
        await drain.wait()
        // No actor suspension between observation and the unrelated revision bump.
        vm.observeDurableNetwork(.offline)
        if editPolicy {
            #expect(await vm.updateDurablePolicy(paused: false, wifiLANOnly: true))
        } else {
            await vm.setAutomaticDurableQueue(false)
        }
        #expect(await waitForRequest(.setNetworkClass(.offline), in: t),
                "An active drain must receive offline even when automatic is disabled or policy changes")
        #expect(vm.isRunningDurableQueue, "Turning off automatic does not cancel the existing drain")
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 1)
        await drain.open()
        await run.value
    }

    @Test func currentNetworkAcknowledgementSurvivesPolicyRevision() async {
        let wifi = RevisionRaceGate()
        let t = MockTransport { r in
            if r.method == "status" { return MockTransport.status("unlocked") }
            if r.method == "transfer_policy_block" { return #"{"block":"schedule"}"# }
            return MockTransport.defaultResult(r)
        }
        let vm = await makeVM(t)
        // Apply stored policy first, so the later admission tests only network acknowledgement.
        await vm.runDurableQueue(focus: "p")
        t.state.withLock { $0.beforeReply = { r in
            if r == .setNetworkClass(.wifi) { await wifi.hold() }
        } }
        let update = Task { await vm.updateDurableNetwork(.wifi) }
        await wifi.wait()
        #expect(await vm.updateDurablePolicy(paused: false, wifiLANOnly: true))
        await wifi.open()
        await update.value
        t.state.withLock { $0.beforeReply = nil }
        await vm.runDurableQueue(focus: "p")
        #expect(t.requests.filter { $0 == .setNetworkClass(.wifi) }.count == 1,
                "An unrelated policy revision must not invalidate the current network acknowledgement")
    }

    @Test func olderAcknowledgementCannotConfirmNewerRejectedObservation() async {
        let wifi = RevisionRaceGate()
        let t = MockTransport { r in
            if r.method == "status" { return MockTransport.status("unlocked") }
            if r == .setNetworkClass(.offline) { throw DaemonError(code: .network, message: "test failure") }
            if r.method == "transfer_policy_block" { return #"{"block":"schedule"}"# }
            return MockTransport.defaultResult(r)
        }
        let vm = await makeVM(t)
        await vm.runDurableQueue(focus: "p")
        t.state.withLock { $0.beforeReply = { r in
            if r == .setNetworkClass(.wifi) { await wifi.hold() }
        } }
        let update = Task { await vm.updateDurableNetwork(.wifi) }
        await wifi.wait()
        await vm.updateDurableNetwork(.offline)
        await wifi.open()
        await update.value
        let probes = t.methods.filter { $0 == "transfer_policy_block" }.count
        await vm.runDurableQueue(focus: "p")
        #expect(t.requests.filter { $0 == .setNetworkClass(.offline) }.count == 2)
        #expect(t.methods.filter { $0 == "transfer_policy_block" }.count == probes)
        #expect(!t.methods.contains("transfer_run_queue"))
    }

    @Test func offlineObservationDoesNotWaitForOlderWifiAcknowledgement() async {
        let wifi = RevisionRaceGate()
        let t = MockTransport { r in
            if r.method == "status" { return MockTransport.status("unlocked") }
            return MockTransport.defaultResult(r)
        }
        let vm = await makeVM(t)
        t.state.withLock { $0.beforeReply = { r in
            if r == .setNetworkClass(.wifi) { await wifi.hold() }
        } }
        let update = Task { await vm.updateDurableNetwork(.wifi) }
        await wifi.wait()
        vm.observeDurableNetwork(.offline)
        #expect(await waitForRequest(.setNetworkClass(.offline), in: t))
        await wifi.open()
        await update.value
        #expect(vm.durableNetwork == .offline)
    }

    @Test func pendingObservationsCoalesceToNewestNetwork() async {
        let t = MockTransport { r in
            if r.method == "status" { return MockTransport.status("unlocked") }
            return MockTransport.defaultResult(r)
        }
        let vm = await makeVM(t)
        // Neither task can execute until this main-actor turn yields.
        vm.observeDurableNetwork(.wifi)
        vm.observeDurableNetwork(.offline)
        #expect(await waitForRequest(.setNetworkClass(.offline), in: t))
        #expect(!t.requests.contains(.setNetworkClass(.wifi)))
        #expect(vm.durableNetwork == .offline)
    }

    @Test func lockFencesPendingObservationAndOldAcknowledgement() async {
        let wifi = RevisionRaceGate(), lock = RevisionRaceGate()
        let locked = Mutex(false)
        let t = MockTransport { r in
            if r.method == "status" { return MockTransport.status(locked.withLock { $0 } ? "locked" : "unlocked") }
            if r.method == "lock" { locked.withLock { $0 = true } }
            if r.method == "transfer_policy_block" { return #"{"block":"schedule"}"# }
            return MockTransport.defaultResult(r)
        }
        let vm = await makeVM(t)
        await vm.runDurableQueue(focus: "p")
        t.state.withLock { $0.beforeReply = { r in
            if r == .setNetworkClass(.wifi) { await wifi.hold() }
            if r.method == "lock" { await lock.hold() }
        } }
        let update = Task { await vm.updateDurableNetwork(.wifi) }
        await wifi.wait()
        let locking = Task {
            vm.observeDurableNetwork(.offline)
            await vm.lockNow() // rotates the session before the observation task can execute
        }
        await lock.wait()
        await wifi.open()
        await update.value
        #expect(!t.requests.contains(.setNetworkClass(.offline)))
        await lock.open()
        await locking.value
        locked.withLock { $0 = false }
        await vm.refreshStatus()
        t.state.withLock { $0.beforeReply = nil }
        await vm.runDurableQueue(focus: "p")
        #expect(t.requests.filter { $0 == .setNetworkClass(.offline) }.count == 1,
                "The new session must apply its network, not trust the retired acknowledgement")
        #expect(!t.methods.contains("transfer_run_queue"))
    }

    @Test(arguments: [false, true], [DurableTransferState.done, .failed, .cancelled, .queued, .running])
    func snapshotBeforeEnqueueReplyReconcilesLease(replace: Bool, state: DurableTransferState) async {
        let enqueue = RevisionRaceGate()
        var stops: [String] = []
        let scopes = SecurityScopeRegistry(start: { _ in true }, stop: { stops.append($0.path) })
        let t = MockTransport { r in
            if r.method == "status" { return MockTransport.status("unlocked") }
            return MockTransport.defaultResult(r) // Enqueue always returns the old queued payload for job 1.
        }
        let vm = await makeVM(t, scopes: scopes)
        let unrelated = URL(fileURLWithPath: "/tmp/r3-unrelated")
        let other = scopes.retain(unrelated)!
        scopes.bind(other.lease, toJobID: 99)
        t.state.withLock { $0.beforeReply = { r in
            if r.method == "transfer_enqueue" { await enqueue.hold() }
        } }
        let source = URL(fileURLWithPath: "/tmp/r3-fast-source")
        let pick = Task {
            if replace { await vm.replaceDurableSource(source, for: job(7, .failed)) }
            else { await vm.queueDurableFiles([source], parentID: "p") }
        }
        await enqueue.wait()
        vm.handle(.durableTransfersChanged(DurableTransferList(jobs: [job(1, state), job(99, .failed)])))
        #expect(Set(scopes.retainedPaths) == [source.path, unrelated.path], "Pending lease has no job ID yet")
        await enqueue.open()
        await pick.value
        #expect(vm.durableJobs.first?.state == state, "The older enqueue reply must not replace the event snapshot")
        #expect(Set(scopes.retainedPaths) == (state == .done ? [unrelated.path] : [source.path, unrelated.path]))
        #expect(stops == (state == .done ? [source.path] : []), "Release done immediately; retain other states for work/Retry")
        #expect(t.methods.contains("transfer_remove") == replace)
        #expect(!t.methods.contains("transfer_list"), "No refresh is needed to release a completed pick")
        scopes.releaseAll()
        #expect(stops.count == 2 && Set(stops) == [source.path, unrelated.path], "Each grant stops exactly once")
    }
}
