import AppKit
import Foundation
import Synchronization
import Testing

@testable import SsyncMacCore

@MainActor
@Suite("AutoLockController")
struct AutoLockControllerTests {
    final class Centers {
        let workspace = NotificationCenter()
        let distributed = NotificationCenter()
        let app = NotificationCenter()
    }

    final class IdleClock: Sendable {
        let value = Mutex<TimeInterval>(0)
        init(_ v: TimeInterval = 0) { value.withLock { $0 = v } }
        func set(_ v: TimeInterval) { value.withLock { $0 = v } }
    }

    private func make(idle: IdleClock? = nil, timeout: IdleTimeout = .fifteenMinutes) -> (
        AutoLockController, Centers, Recorder
    ) {
        let c = Centers()
        let idleBox = idle
        let a = AutoLockController(
            idleTimeout: timeout,
            workspaceCenter: c.workspace, distributedCenter: c.distributed, appCenter: c.app,
            idleSeconds: { idleBox?.value.withLock { $0 } ?? 0 })
        let r = Recorder()
        a.onLock = { r.reasons.append($0) }
        a.start(withTimer: false)
        return (a, c, r)
    }

    @MainActor final class Recorder {
        var reasons: [AutoLockReason] = []
    }

    @Test func sleepLocksWhenArmed() {
        let (a, c, r) = make()
        c.workspace.post(name: NSWorkspace.willSleepNotification, object: nil)
        #expect(r.reasons.isEmpty, "not armed while locked")
        a.isArmed = true
        c.workspace.post(name: NSWorkspace.willSleepNotification, object: nil)
        #expect(r.reasons == [.sleep])
        a.lockOnSleep = false
        c.workspace.post(name: NSWorkspace.willSleepNotification, object: nil)
        #expect(r.reasons == [.sleep])
        a.stop()
    }

    @Test func screenLockLocks() {
        let (a, c, r) = make()
        a.isArmed = true
        c.distributed.post(name: Notification.Name("com.apple.screenIsLocked"), object: nil)
        #expect(r.reasons == [.screenLocked])
        a.lockOnScreenLock = false
        c.distributed.post(name: AutoLockController.screenLockedNotification, object: nil)
        #expect(r.reasons == [.screenLocked])
        a.stop()
    }

    @Test func terminateAlwaysFires() {
        let (a, c, r) = make()
        c.app.post(name: NSApplication.willTerminateNotification, object: nil)
        #expect(r.reasons == [.terminate])
        a.stop()
    }

    @Test func idleTimeoutFiresOnceUntilActivity() {
        let idle = IdleClock()
        let (a, _, r) = make(idle: idle, timeout: .fiveMinutes)
        a.isArmed = true
        idle.set(299)
        a.checkIdle()
        #expect(r.reasons.isEmpty)
        idle.set(300)
        a.checkIdle()
        a.checkIdle()
        #expect(r.reasons == [.idle], "fires once per idle period")
        idle.set(2)
        a.checkIdle()
        idle.set(600)
        a.checkIdle()
        #expect(r.reasons == [.idle, .idle])
        a.stop()
    }

    @Test func idleOffAndUnarmedNeverFire() {
        let idle = IdleClock(100_000)
        let (a, _, r) = make(idle: idle, timeout: .off)
        a.isArmed = true
        a.checkIdle()
        #expect(r.reasons.isEmpty)
        a.idleTimeout = .oneHour
        a.isArmed = false
        a.checkIdle()
        #expect(r.reasons.isEmpty)
        a.isArmed = true
        a.checkIdle()
        #expect(r.reasons == [.idle])
        a.stop()
    }

    @Test func stopRemovesObservers() {
        let (a, c, r) = make()
        a.isArmed = true
        a.stop()
        #expect(!a.isRunning)
        c.workspace.post(name: NSWorkspace.willSleepNotification, object: nil)
        c.distributed.post(name: AutoLockController.screenLockedNotification, object: nil)
        #expect(r.reasons.isEmpty)
    }

    @Test func backgroundPostIsDeliveredOnMain() async throws {
        let (a, c, r) = make()
        a.isArmed = true
        let center = c.workspace
        await Task.detached { center.post(name: NSWorkspace.willSleepNotification, object: nil) }.value
        for _ in 0..<100 where r.reasons.isEmpty { try await Task.sleep(for: .milliseconds(5)) }
        #expect(r.reasons == [.sleep])
        a.stop()
    }

    @Test func idleTimeoutOptions() {
        #expect(IdleTimeout.allCases.map(\.label) == ["5 minutes", "15 minutes", "30 minutes", "1 hour", "Off"])
        #expect(IdleTimeout.fifteenMinutes.seconds == 900)
        #expect(IdleTimeout.off.seconds == nil)
    }
}
