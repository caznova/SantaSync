import AppKit
import Testing
@testable import SsyncMacApp

/// Drives `RecoveryKeyPasteboard`, the cleanup policy behind `RecoveryKeyView` in SetupView.swift,
/// through a recording pasteboard, a private notification center and a test-controlled delay.
/// No real clipboard, no process-wide termination notification, no wall clock. The view's own SwiftUI
/// hooks (`onAppear`, `onDisappear`, the Copy and Continue buttons) only call these same methods;
/// they are not driven here.
@Suite @MainActor
struct RecoveryKeyPasteboardTests {
    private static let key = "SSYNC-RECOVERY-KEY-0123456789"
    private static let unrelated = "unrelated newer clipboard contents"

    @Test func copyReplacesThePasteboardWithTheKeyAndBothMarkers() async {
        let h = Harness()
        h.pasteboard.otherAppCopies("older clipboard content")
        h.policy.copy(Self.key)
        #expect(h.pasteboard.operations == [
            "clear",
            "setString public.utf8-plain-text",
            "setData org.nspasteboard.ConcealedType",
            "setData org.nspasteboard.TransientType",
        ])
        #expect(h.pasteboard.currentStrings == [Self.key])
        #expect(h.pasteboard.current.filter { $0.string == nil }.map(\.data) == [Data(), Data()])
        #expect(h.pasteboard.clearCount == 1)
        await h.armed(1)
        #expect(h.delay.requested == [.seconds(60)])
        #expect(h.pasteboard.clearCount == 1)
        await h.elapse(timer: 0)
    }

    /// The recording pasteboard advances `changeCount` on every write, so the policy only clears
    /// its own copy if it watches the count reached after its last write.
    @Test func copyWatchesThePasteboardAsLeftByItsOwnWrites() async {
        let h = Harness()
        h.policy.copy(Self.key)
        h.continuePressed()
        #expect(h.pasteboard.clearCount == 2)
        #expect(h.pasteboard.current.isEmpty)
        await h.elapse(timer: 0)
    }

    @Test func autoClearWaitsSixtySecondsThenClearsTheCopy() async {
        let h = Harness()
        h.policy.copy(Self.key)
        await h.armed(1)
        #expect(h.pasteboard.clearCount == 1)
        await h.elapse(timer: 0)
        #expect(h.delay.finishedCancelled.isEmpty)
        #expect(h.pasteboard.clearCount == 2)
        #expect(h.pasteboard.current.isEmpty)

        // Nothing is watched any more, so what the user copies next is not the app's to clear.
        h.pasteboard.otherAppCopies("note")
        h.policy.clearIfUnchanged()
        #expect(h.pasteboard.clearCount == 2)
        #expect(h.pasteboard.currentStrings == ["note"])
    }

    @Test func autoClearLeavesUnrelatedNewerClipboardContentsAlone() async {
        let h = Harness()
        h.policy.copy(Self.key)
        await h.armed(1)
        h.pasteboard.otherAppCopies(Self.unrelated)
        await h.elapse(timer: 0)
        #expect(h.delay.finishedCancelled.isEmpty)
        #expect(h.pasteboard.clearCount == 1)
        #expect(h.pasteboard.currentStrings == [Self.unrelated])
    }

    @Test func continueClearsTheCopyOnceAndDisarmsTheTimer() async {
        let h = Harness()
        h.policy.copy(Self.key)
        await h.armed(1)
        h.continuePressed()
        #expect(h.pasteboard.clearCount == 2)
        #expect(h.pasteboard.current.isEmpty)

        // The user copies something after continuing; the disarmed timer must leave it alone.
        h.pasteboard.otherAppCopies("note")
        h.policy.clearIfUnchanged()
        await h.elapse(timer: 0)
        #expect(h.delay.finishedCancelled == [0])
        #expect(h.pasteboard.clearCount == 2)
        #expect(h.pasteboard.currentStrings == ["note"])
    }

    @Test func continueLeavesUnrelatedNewerClipboardContentsAlone() async {
        let h = Harness()
        h.policy.copy(Self.key)
        await h.armed(1)
        h.pasteboard.otherAppCopies(Self.unrelated)
        h.continuePressed()
        await h.elapse(timer: 0)
        #expect(h.delay.finishedCancelled == [0])
        #expect(h.pasteboard.clearCount == 1)
        #expect(h.pasteboard.currentStrings == [Self.unrelated])
    }

    @Test func disappearingViewClearsTheCopyAndStopsWatchingTermination() async {
        let h = Harness()
        h.policy.observeTermination()
        h.policy.copy(Self.key)
        await h.armed(1)
        h.viewDisappeared()
        #expect(h.pasteboard.clearCount == 2)
        h.pasteboard.otherAppCopies("note")
        await h.elapse(timer: 0)
        h.appWillTerminate()
        #expect(h.pasteboard.clearCount == 2)
        #expect(h.pasteboard.currentStrings == ["note"])
    }

    @Test func terminationClearsTheCopyWhileItIsStillTheLastWrite() async {
        let h = Harness()
        h.policy.observeTermination()
        h.policy.copy(Self.key)
        await h.armed(1)
        h.appWillTerminate()
        #expect(h.pasteboard.clearCount == 2)
        #expect(h.pasteboard.current.isEmpty)

        h.pasteboard.otherAppCopies("note")
        h.appWillTerminate()
        await h.elapse(timer: 0)
        #expect(h.delay.finishedCancelled == [0])
        #expect(h.pasteboard.clearCount == 2)
        #expect(h.pasteboard.currentStrings == ["note"])
    }

    @Test func terminationLeavesUnrelatedNewerClipboardContentsAlone() async {
        let h = Harness()
        h.policy.observeTermination()
        h.policy.copy(Self.key)
        await h.armed(1)
        h.pasteboard.otherAppCopies(Self.unrelated)
        h.appWillTerminate()
        await h.elapse(timer: 0)
        #expect(h.delay.finishedCancelled == [0])
        #expect(h.pasteboard.clearCount == 1)
        #expect(h.pasteboard.currentStrings == [Self.unrelated])
    }

    @Test func stopObservingEndsTerminationClearingUntilObservedAgain() async {
        let h = Harness()
        h.policy.observeTermination()
        h.policy.copy(Self.key)
        await h.armed(1)
        h.policy.stopObserving()
        h.appWillTerminate()
        #expect(h.pasteboard.clearCount == 1)

        h.policy.observeTermination()
        h.appWillTerminate()
        #expect(h.pasteboard.clearCount == 2)
        await h.elapse(timer: 0)
        #expect(h.delay.finishedCancelled == [0])
        #expect(h.pasteboard.current.isEmpty)
    }

    /// `onAppear` can fire more than once; every watcher it registered must be gone after one
    /// `onDisappear`.
    @Test func repeatedAppearLeavesOneWatcherThatDisappearRemoves() async {
        let h = Harness()
        h.policy.observeTermination()
        h.policy.observeTermination()
        h.policy.copy(Self.key)
        await h.armed(1)
        h.viewDisappeared()
        h.policy.copy(Self.key)
        await h.armed(2)
        h.appWillTerminate()
        #expect(h.pasteboard.clearCount == 3)
        #expect(h.pasteboard.currentStrings == [Self.key])
        await h.elapse(timers: 2)
        #expect(h.delay.finishedCancelled == [0])
        #expect(h.pasteboard.clearCount == 4)
        #expect(h.pasteboard.current.isEmpty)
    }

    @Test func terminationClearsEveryCopyInTurn() async {
        let h = Harness()
        h.policy.observeTermination()
        h.policy.copy(Self.key)
        await h.armed(1)
        h.appWillTerminate()
        #expect(h.pasteboard.clearCount == 2)
        h.policy.copy(Self.key)
        await h.armed(2)
        h.appWillTerminate()
        await h.elapse(timers: 2)
        #expect(h.delay.finishedCancelled == [0, 1])
        #expect(h.pasteboard.clearCount == 4)
        #expect(h.pasteboard.current.isEmpty)
    }

    @Test func nothingIsClearedWhenNothingWasCopied() async {
        let h = Harness()
        h.pasteboard.otherAppCopies("whatever the user had")
        h.policy.observeTermination()
        h.viewDisappeared()
        h.appWillTerminate()
        h.policy.clearIfUnchanged()
        #expect(h.pasteboard.operations.isEmpty)
        #expect(h.pasteboard.currentStrings == ["whatever the user had"])
        #expect(h.delay.requested.isEmpty)
    }

    @Test func supersededTimerCannotClearTheCopyMadeAfterIt() async {
        let h = Harness()
        h.policy.copy("first key")
        await h.armed(1)
        h.policy.copy(Self.key)
        await h.armed(2)
        #expect(h.delay.requested == [.seconds(60), .seconds(60)])
        #expect(h.pasteboard.clearCount == 2)
        #expect(h.pasteboard.currentStrings == [Self.key])

        await h.elapse(timer: 0)
        #expect(h.delay.finishedCancelled == [0])
        #expect(h.pasteboard.clearCount == 2)
        #expect(h.pasteboard.currentStrings == [Self.key])
        await h.elapse(timer: 1)
        #expect(h.pasteboard.clearCount == 3)
        #expect(h.pasteboard.current.isEmpty)
    }

    @Test func contentsCopiedAfterABackToBackRecopySurviveBothTimers() async {
        let h = Harness()
        // No main-actor turn between the two copies: the first timer is cancelled before it starts.
        h.policy.copy("first key")
        h.policy.copy(Self.key)
        await h.armed(2)
        h.pasteboard.otherAppCopies(Self.unrelated)
        await h.elapse(timers: 2)
        #expect(h.delay.finishedCancelled == [0])
        #expect(h.pasteboard.clearCount == 2)
        #expect(h.pasteboard.currentStrings == [Self.unrelated])
    }
}

/// Yields the main actor until `condition` holds, so a timer task gets to run. Bounded by iterations, never by time.
@MainActor
private func settle(_ condition: @MainActor () -> Bool) async {
    for _ in 0..<10_000 {
        if condition() { return }
        await Task.yield()
    }
}

/// One policy under test and its three doubles.
@MainActor
private final class Harness {
    let pasteboard = RecordingPasteboard()
    let center = NotificationCenter()
    let delay = DelayGate()
    let policy: RecoveryKeyPasteboard

    init() {
        let gate = delay
        policy = RecoveryKeyPasteboard(pasteboard: pasteboard, notificationCenter: center) {
            try await gate.hold($0)
        }
    }

    /// The Continue button.
    func continuePressed() { policy.clearIfUnchanged() }

    /// `RecoveryKeyView.onDisappear`.
    func viewDisappeared() {
        policy.stopObserving()
        policy.clearIfUnchanged()
    }

    /// Waits until the `timers` auto-clear timers created so far are armed and waiting.
    func armed(_ timers: Int) async {
        await settle { delay.requested.count == timers && delay.pending.count == timers }
        #expect(delay.requested.count == timers && delay.pending.count == timers)
    }

    /// Lets the 60 seconds of timer `index` (in copy order) pass and its task run to completion.
    func elapse(timer index: Int) async {
        await settle { delay.pending.contains(index) }
        delay.elapse(index)
        await settle { delay.finished.contains(index) }
        #expect(delay.finished.contains(index))
    }

    /// Lets the 60 seconds of the first `count` timers pass, one at a time in copy order.
    func elapse(timers count: Int) async {
        for index in 0..<count { await elapse(timer: index) }
    }

    func appWillTerminate() {
        center.post(name: NSApplication.willTerminateNotification, object: nil)
    }
}

/// Writes are grouped into generations the way the pasteboard works: `clearContents` starts a new
/// one; later writes land in the current one. Every write advances `changeCount`, which is stricter
/// than a pasteboard that only counts `clearContents`.
@MainActor
private final class RecordingPasteboard: RecoveryKeyPasteboardClient {
    struct Write {
        let type: NSPasteboard.PasteboardType
        let string: String?
        let data: Data?
    }

    private(set) var changeCount = 0
    private(set) var operations: [String] = []
    private(set) var generations: [[Write]] = [[]]

    var current: [Write] { generations[generations.count - 1] }
    var currentStrings: [String] { current.compactMap(\.string) }
    var clearCount: Int { operations.filter { $0 == "clear" }.count }

    func clearContents() -> Int {
        changeCount += 1
        operations.append("clear")
        generations.append([])
        return changeCount
    }

    func setString(_ string: String, forType dataType: NSPasteboard.PasteboardType) -> Bool {
        operations.append("setString \(dataType.rawValue)")
        write(Write(type: dataType, string: string, data: nil))
        return true
    }

    func setData(_ data: Data?, forType dataType: NSPasteboard.PasteboardType) -> Bool {
        operations.append("setData \(dataType.rawValue)")
        write(Write(type: dataType, string: nil, data: data))
        return true
    }

    /// The user, or another app, copies something after the app's own write.
    func otherAppCopies(_ text: String) {
        generations.append([])
        write(Write(type: .string, string: text, data: nil))
    }

    private func write(_ entry: Write) {
        changeCount += 1
        generations[generations.count - 1].append(entry)
    }
}

/// Stand-in for `Task.sleep`: records the requested delay and holds the caller until the test lets
/// it elapse. A cancelled timer's delay is allowed to finish too, which is the hardest case for
/// the policy's own cancellation check.
@MainActor
private final class DelayGate {
    private(set) var requested: [Duration] = []
    private(set) var finished: [Int] = []
    /// Delays whose caller resumed in a timer task the policy had already cancelled.
    private(set) var finishedCancelled: [Int] = []
    private var waiters: [Int: CheckedContinuation<Void, Never>] = [:]

    var pending: [Int] { waiters.keys.sorted() }

    func hold(_ duration: Duration) async throws {
        let index = requested.count
        requested.append(duration)
        await withCheckedContinuation { continuation in
            waiters[index] = continuation
        }
        finished.append(index)
        if Task.isCancelled { finishedCancelled.append(index) }
    }

    /// Lets the delay of timer `index` finish.
    func elapse(_ index: Int) {
        waiters.removeValue(forKey: index)?.resume()
    }
}
