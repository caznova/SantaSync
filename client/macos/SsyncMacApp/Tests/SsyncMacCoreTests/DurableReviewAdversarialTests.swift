import Foundation
import Synchronization
import Testing
@testable import SsyncMacCore

private actor ReviewGate {
    private var waiting: CheckedContinuation<Void, Never>?
    private var paused: CheckedContinuation<Void, Never>?
    func hold() async { await withCheckedContinuation { paused = $0; waiting?.resume(); waiting = nil } }
    func wait() async { if paused == nil { await withCheckedContinuation { waiting = $0 } } }
    func open() { paused?.resume(); paused = nil }
}

@MainActor
struct DurableReviewAdversarialTests {
    private func vm(_ t: MockTransport, _ scopes: SecurityScopeRegistry = SecurityScopeRegistry()) async -> VaultViewModel {
        let vm = VaultViewModel(transport: t, sessionStore: MockSessionStore(),
                                preferences: AppPreferences(defaults: freshDefaults()), sourceScopes: scopes)
        await vm.start()
        return vm
    }

    @Test func transientAdmissionFailureKeepsAutomaticArmed() async {
        let t = MockTransport { r in
            switch r.method {
            case "status": return MockTransport.status("unlocked")
            case "transfer_list": return #"{"jobs":[{"id":1,"state":"queued","parent_id":"p","name":"a","size":1,"bytes_done":0}]}"#
            case "transfer_policy_block": throw DaemonError(code: .network, message: "offline")
            default: return MockTransport.defaultResult(r)
            }
        }
        let model = await vm(t)
        await model.setAutomaticDurableQueue(true)
        #expect(model.automaticallyRunDurableQueue)
        #expect(model.currentError == nil)
        #expect(!t.methods.contains("transfer_run_queue"))
    }

    @Test func pickerAndRowTokensCannotCrossUnlockOrReset() async {
        let t = MockTransport { r in
            if r.method == "status" { return MockTransport.status("unlocked") }
            return MockTransport.defaultResult(r)
        }
        let model = await vm(t)
        let old = model.durableSession
        await model.lockNow()
        await model.refreshStatus()
        await model.queueDurableFiles([URL(fileURLWithPath: "/tmp/stale")], parentID: "p", session: old)
        await model.setDurableFocus("old-folder", session: old)
        var called = false
        await model.performDurableRowAction(session: old) { called = true }
        #expect(!called)
        #expect(!t.methods.contains("transfer_enqueue"))
        #expect(!t.methods.contains("set_active_folder"))
        let gate = ReviewGate()
        t.state.withLock { $0.beforeReply = { r in if r.method == "reset" { await gate.hold() } } }
        let reset = Task { await model.resetLocalVault() }
        await gate.wait()
        await model.queueDurableFiles([URL(fileURLWithPath: "/tmp/reset")], parentID: "p")
        await model.performDurableRowAction { called = true }
        #expect(!called)
        #expect(!t.methods.contains("transfer_enqueue"))
        await gate.open()
        await reset.value
    }

    @Test func newestNetworkObservationInvalidatesHeldAdmission() async {
        let wifi = ReviewGate(), probe = ReviewGate()
        let t = MockTransport { r in
            if r.method == "status" { return MockTransport.status("unlocked") }
            if r.method == "transfer_list" {
                return #"{"jobs":[{"id":1,"state":"queued","parent_id":"p","name":"a","size":1,"bytes_done":0}]}"#
            }
            return MockTransport.defaultResult(r)
        }
        t.state.withLock { $0.beforeReply = { r in
            if case .setNetworkClass(.wifi) = r { await wifi.hold() }
            if r.method == "transfer_policy_block" { await probe.hold() }
        } }
        let model = await vm(t)
        let old = Task { await model.updateDurableNetwork(.wifi) }
        await wifi.wait()
        await model.updateDurableNetwork(.lan)
        let arm = Task { await model.setAutomaticDurableQueue(true) }
        await probe.wait()
        // Synchronous observation invalidates the held admission before acknowledgement.
        model.observeDurableNetwork(.offline)
        #expect(model.durableNetwork == .offline)
        await wifi.open()
        await old.value
        await probe.open()
        await arm.value
        #expect(!t.methods.contains("transfer_run_queue"))
        #expect(model.durableNetwork == .offline)
    }

    @Test func leasesDeduplicateAndReleaseOnEvents() async {
        var stops = 0
        let scopes = SecurityScopeRegistry(start: { _ in true }, stop: { _ in stops += 1 })
        let t = MockTransport { r in
            if r.method == "status" { return MockTransport.status("unlocked") }
            return MockTransport.defaultResult(r)
        }
        let model = await vm(t, scopes)
        let url = URL(fileURLWithPath: "/tmp/duplicate")
        await model.queueDurableFiles([url, url], parentID: "p")
        #expect(scopes.retainedPaths == [url.path])
        #expect(stops == 1)
        // Empty authoritative event confirms removal; failed/cancelled jobs otherwise retain Retry access.
        model.handle(.durableTransfersChanged(DurableTransferList(jobs: [])))
        #expect(scopes.retainedPaths.isEmpty)
        #expect(stops == 2)
    }

    @Test func failedUngrantableDuplicateMustNotReleaseEarlierScope() async {
        var starts = 0
        var stops = 0
        let path = URL(fileURLWithPath: "/tmp/audit-dummy")
        let scopes = SecurityScopeRegistry(start: { _ in starts += 1; return starts == 1 }, stop: { _ in stops += 1 })
        let attempts = Mutex(0)
        let t = MockTransport { r in
            if r.method == "status" { return MockTransport.status("unlocked") }
            if r.method == "transfer_enqueue", attempts.withLock({ $0 += 1; return $0 }) == 2 {
                throw DaemonError(code: .invalidArgument, message: "test rejection")
            }
            return MockTransport.defaultResult(r)
        }
        let model = await vm(t, scopes)
        await model.queueDurableFiles([path], parentID: "p")
        await model.queueDurableFiles([path], parentID: "p")
        #expect(scopes.retainedPaths == [path.path])
        #expect(stops == 0)
    }

    @Test func lateFailedEnqueueMustNotReleaseNewSessionScope() async {
        var stops = 0
        let gate = ReviewGate()
        let locked = Mutex(false)
        let attempts = Mutex(0)
        let t = MockTransport { r in
            if r.method == "status" { return MockTransport.status(locked.withLock { $0 } ? "locked" : "unlocked") }
            if r.method == "lock" { locked.withLock { $0 = true } }
            if r.method == "transfer_enqueue", attempts.withLock({ $0 += 1; return $0 }) == 1 { return "{}" }
            return MockTransport.defaultResult(r)
        }
        t.state.withLock { $0.beforeReply = { r in
            if r.method == "transfer_enqueue", attempts.withLock({ $0 }) == 1 { await gate.hold() }
        } }
        let scopes = SecurityScopeRegistry(start: { _ in true }, stop: { _ in stops += 1 })
        let model = await vm(t, scopes)
        let path = URL(fileURLWithPath: "/tmp/audit-dummy")
        let old = Task { await model.queueDurableFiles([path], parentID: "p") }
        await gate.wait()
        await model.lockNow()
        locked.withLock { $0 = false }
        await model.refreshStatus()
        await model.queueDurableFiles([path], parentID: "p")
        await gate.open()
        await old.value
        #expect(scopes.retainedPaths == [path.path])
        #expect(stops == 1)
    }

    @Test func lockingMustPreventNextEnqueueInAnExistingMultiPick() async {
        let lockGate = ReviewGate(), enqueueGate = ReviewGate()
        let first = URL(fileURLWithPath: "/tmp/audit-first"), second = URL(fileURLWithPath: "/tmp/audit-second")
        let locked = Mutex(false)
        let t = MockTransport { r in
            if r.method == "status" { return MockTransport.status(locked.withLock { $0 } ? "locked" : "unlocked") }
            return MockTransport.defaultResult(r)
        }
        t.state.withLock { $0.beforeReply = { r in
            switch r {
            case .lock: await lockGate.hold(); locked.withLock { $0 = true }
            case .transferEnqueue(let path, _, _, _, _) where path == first.path: await enqueueGate.hold()
            default: break
            }
        } }
        let model = await vm(t, SecurityScopeRegistry(start: { _ in true }, stop: { _ in }))
        let enqueue = Task { await model.queueDurableFiles([first, second], parentID: "p") }
        await enqueueGate.wait()
        let lock = Task { await model.lockNow() }
        await lockGate.wait()
        var called = false
        await model.performDurableRowAction { called = true }
        await model.setDurableFocus("late")
        #expect(!called)
        #expect(!t.methods.contains("set_active_folder"))
        await enqueueGate.open()
        await enqueue.value
        #expect(t.methods.filter { $0 == "transfer_enqueue" }.count == 1)
        await lockGate.open()
        await lock.value
    }

    @Test func lateAdmissionErrorMustNotDisarmNewOptIn() async {
        let gate = ReviewGate()
        let first = Mutex(true)
        let t = MockTransport { r in
            switch r.method {
            case "status": return MockTransport.status("unlocked")
            case "transfer_list": return #"{"jobs":[{"id":1,"state":"queued","parent_id":"p","name":"test.txt","size":1,"bytes_done":0}]}"#
            case "transfer_policy_block": return first.withLock { $0 } ? "{}" : #"{"block":"schedule"}"#
            default: return MockTransport.defaultResult(r)
            }
        }
        t.state.withLock { $0.beforeReply = { r in
            if r.method == "transfer_policy_block", first.withLock({ let v = $0; $0 = false; return v }) { await gate.hold() }
        } }
        let model = await vm(t)
        let old = Task { await model.setAutomaticDurableQueue(true) }
        await gate.wait()
        await model.setAutomaticDurableQueue(false)
        await model.setAutomaticDurableQueue(true)
        await gate.open()
        await old.value
        await model.tickDurableQueue()
        #expect(model.automaticallyRunDurableQueue)
        #expect(model.durablePolicyBlock == "schedule")
        #expect(model.currentError == nil)
    }

}
