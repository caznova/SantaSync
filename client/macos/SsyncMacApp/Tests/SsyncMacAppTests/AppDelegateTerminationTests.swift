import AppKit
import Testing
@testable import SsyncMacApp

@Suite @MainActor
struct AppDelegateTerminationTests {
    /// Deliberately ignores cancellation like an outstanding daemon RPC. No sleeps or real timer.
    @MainActor private final class LockGate {
        var pending: CheckedContinuation<Bool, Never>?
        var entered: CheckedContinuation<Void, Never>?
        func lock() async -> Bool {
            await withCheckedContinuation { continuation in
                pending = continuation
                entered?.resume()
                entered = nil
            }
        }
        func waitUntilEntered() async {
            if pending != nil { return }
            await withCheckedContinuation { entered = $0 }
        }
        func finish(_ locked: Bool) {
            let continuation = pending
            pending = nil
            continuation?.resume(returning: locked)
        }
    }

    @Test func timeoutRetiresLateReplyAndDoesNotPoisonSecondQuit() async throws {
        let gate = LockGate()
        var timers: [@MainActor @Sendable () -> Void] = []
        var replies: [Bool] = []
        var shutdowns = 0
        let delegate = AppDelegate(lockForTermination: { await gate.lock() },
            shutdown: { shutdowns += 1 }, scheduleTimeout: { timers.append($0) },
            reply: { _, result in replies.append(result) })
        let app = NSApplication.shared
        #expect(delegate.applicationShouldTerminate(app) == .terminateLater)
        let firstTask = try #require(delegate.teardownTask)
        await gate.waitUntilEntered()
        #expect(replies.isEmpty && shutdowns == 0)
        timers[0]()
        #expect(firstTask.isCancelled)
        #expect(delegate.teardownTask == nil)
        #expect(replies == [false] && shutdowns == 0)

        // Start the new quit before the old RPC completes: its late result must not
        // clear the new attempt/task, reply again, or authorize any shutdown.
        // The same lock boundary routes the second invocation through a new pending continuation.
        let oldContinuation = try #require(gate.pending)
        gate.pending = nil
        #expect(delegate.applicationShouldTerminate(app) == .terminateLater)
        let secondTask = try #require(delegate.teardownTask)
        await gate.waitUntilEntered()
        oldContinuation.resume(returning: true)
        await firstTask.value
        #expect(delegate.teardownTask != nil)
        #expect(!secondTask.isCancelled)
        #expect(replies == [false] && shutdowns == 0)
        timers[0]() // even a repeated stale timer cannot cancel the new attempt
        #expect(!secondTask.isCancelled)
        gate.finish(true)
        await secondTask.value
        #expect(replies == [false, true] && shutdowns == 1)
        #expect(delegate.teardownTask == nil)
        timers[1]()
        #expect(replies == [false, true])
    }

    @Test func refusedLockCancelsQuitThenSecondQuitSucceeds() async throws {
        var locked = false
        var replies: [Bool] = []
        var shutdowns = 0
        var timers: [@MainActor @Sendable () -> Void] = []
        let delegate = AppDelegate(lockForTermination: { locked },
            shutdown: { shutdowns += 1 }, scheduleTimeout: { timers.append($0) },
            reply: { _, result in replies.append(result) })
        #expect(delegate.applicationShouldTerminate(.shared) == .terminateLater)
        await delegate.teardownTask?.value
        #expect(replies == [false] && shutdowns == 0)
        #expect(delegate.teardownTask == nil)
        locked = true
        #expect(delegate.applicationShouldTerminate(.shared) == .terminateLater)
        await delegate.teardownTask?.value
        #expect(replies == [false, true] && shutdowns == 1)
        timers.forEach { $0() }
        #expect(replies == [false, true])
    }
}
