import Foundation
import Synchronization
import Testing

@testable import SsyncMacCore

// Core's scoped GC pending snapshot (docs/GC_PENDING_SNAPSHOT.md) through the app: the identity comes only from
// `gc_declare_pending` and is handed back verbatim; it is never rebuilt from a report or retained past lock.

private let snapshotJSON =
    #"{"scope":"s0c0pe","generation":"g3n","manifest":"m4n1f35t","request_id":"r3qu35t","head":42}"#
private let snapshot = GcPendingSnapshot(
    scope: "s0c0pe", generation: "g3n", manifest: "m4n1f35t", requestID: "r3qu35t", head: 42)

private func line(_ r: DaemonRequest) throws -> String {
    String(decoding: try NDJSONCodec.encodeRequest(id: 7, r), as: UTF8.self)
}

private func decode<T: Decodable>(_ json: String, as: T.Type) throws -> T {
    let reply = "{\"id\":1,\"ok\":true,\"result\":\(json)}\n"
    guard case .response(_, let r) = try NDJSONCodec.decodeLine(Data(reply.utf8)) else {
        throw DaemonError(code: .protocol, message: "")
    }
    return try NDJSONCodec.decodeResult(T.self, from: try r.get())
}

@MainActor
private final class NoLogin: LaunchAtLoginService {
    var isEnabled = false
    func setEnabled(_ enabled: Bool) throws {}
}

/// A helper with a durable pending slot: `gc_declare` freezes and fails busy, retry/forget compare the whole
/// snapshot like Core and settle or clear it.
private final class PendingDaemon: @unchecked Sendable {
    let vault = Mutex("locked")
    let readOnly = Mutex(false)
    let pending = Mutex<String?>(nil)
    let retryBusy = Mutex(false)
    let catalogMovesAfterCreate = Mutex(false)
    let acceptedRetryCreates = Mutex<[GcPendingSnapshot]>([])
    let pendingError = Mutex<DaemonError?>(nil)
    /// The next `gc_declare` completes (and settles) instead of freezing behind a busy server.
    let declareCompletes = Mutex(false)
    /// The catalog moved past the frozen head: Core refuses retry and conditional forget.
    let staleHead = Mutex(false)
    /// What the next freeze mints.
    let nextFreeze = Mutex(snapshotJSON)
    /// A pre-fix journal frozen under another vault header: still displayed, but Core refuses retry, forget
    /// and the exact discard of exactly this snapshot, and nothing clears it.
    let stranded = Mutex(false)

    func handle(_ r: DaemonRequest) throws -> String {
        switch r {
        case .status:
            let base = MockTransport.status(vault.withLock { $0 })
            return String(base.dropLast()) + ",\"read_only\":\(readOnly.withLock { $0 })}"
        case .unlockPassword: vault.withLock { $0 = "unlocked" }
        case .lock: vault.withLock { $0 = "locked" }
        case .gcDeclare:
            // Like the helper: a fresh declaration is refused while one is frozen.
            if pending.withLock({ $0 }) != nil { throw DaemonError(code: .conflict, message: "") }
            if declareCompletes.withLock({ $0 }) { return reportA }
            pending.withLock { $0 = nextFreeze.withLock { $0 } }
            throw DaemonError(code: .protocol, message: "busy")
        case .gcDeclareDiscard(let s):
            // Exact, but not head-fenced: the remediation for a declaration whose head went stale.
            guard let current = pending.withLock({ $0 }),
                  try JSONDecoder().decode(GcPendingSnapshot.self, from: Data(current.utf8)) == s,
                  !stranded.withLock({ $0 }) else {
                throw DaemonError(code: .conflict, message: "")
            }
            pending.withLock { $0 = nil }
            return #"{"discarded":true}"#
        case .gcDeclarePending:
            if let error = pendingError.withLock({ $0 }) { throw error }
            return "{\"pending\":\(pending.withLock { $0 } ?? "null")}"
        case .gcDeclareRetry(let s), .gcDeclareForget(let s):
            guard let current = pending.withLock({ $0 }),
                  try JSONDecoder().decode(GcPendingSnapshot.self, from: Data(current.utf8)) == s else {
                throw DaemonError(code: .conflict, message: "")
            }
            if staleHead.withLock({ $0 }) || stranded.withLock({ $0 }) {
                throw DaemonError(code: .conflict, message: "")
            }
            if case .gcDeclareForget = r {
                pending.withLock { $0 = nil }
                return #"{"forgotten":true}"#
            }
            if retryBusy.withLock({ $0 }) { throw DaemonError(code: .protocol, message: "busy") }
            acceptedRetryCreates.withLock { $0.append(s) }
            if catalogMovesAfterCreate.withLock({ $0 }) {
                // The server accepted the create, but the post-send catalog check prevents local settlement.
                throw DaemonError(code: .conflict, message: "")
            }
            pending.withLock { $0 = nil }
            return #"{"plan":"p1","state":"report","head":42,"declared_ids":3,"pages":1,"digest":"m4n1f35t","candidate_count":0,"candidate_bytes":0,"candidates_truncated":false,"candidates":[],"sweepable":false}"#
        default: break
        }
        return MockTransport.defaultResult(r)
    }
}

private let reportA =
    #"{"plan":"planA","state":"report","head":41,"declared_ids":2,"pages":1,"digest":"d1g35tA","candidate_count":0,"candidate_bytes":0,"candidates_truncated":false,"candidates":[],"sweepable":false}"#
private let snapshotB = GcPendingSnapshot(
    scope: "s0c0pe", generation: "g3n", manifest: "m4n1f35tB", requestID: "r3qu35tB", head: 42)
private let snapshotBJSON =
    #"{"scope":"s0c0pe","generation":"g3n","manifest":"m4n1f35tB","request_id":"r3qu35tB","head":42}"#

/// Holds one reply until the test has changed the state the request was sent under.
private actor ReplyGate {
    private var arrived = false
    private var opened = false
    private var waiters: [CheckedContinuation<Void, Never>] = []
    func hold() async {
        arrived = true
        wake()
        while !opened { await withCheckedContinuation { waiters.append($0) } }
    }
    func wait() async { while !arrived { await withCheckedContinuation { waiters.append($0) } } }
    func open() {
        opened = true
        wake()
    }
    private func wake() {
        let w = waiters
        waiters = []
        w.forEach { $0.resume() }
    }
}

private func count(_ t: MockTransport, _ method: String) -> Int { t.methods.filter { $0 == method }.count }

@MainActor
private func unlockedVM(readOnly: Bool = false) async -> (VaultViewModel, MockTransport, PendingDaemon) {
    let d = PendingDaemon()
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

@Suite("GC pending snapshot codec")
struct GcPendingSnapshotCodecTests {
    @Test func encodesTheWholeSnapshotVerbatim() throws {
        #expect(try line(.gcDeclarePending) == #"{"id":7,"method":"gc_declare_pending","params":{}}"# + "\n")
        let params = #"{"generation":"g3n","head":42,"manifest":"m4n1f35t","request_id":"r3qu35t","scope":"s0c0pe"}"#
        #expect(try line(.gcDeclareRetry(snapshot)) == #"{"id":7,"method":"gc_declare_retry","params":"# + params + "}\n")
        #expect(try line(.gcDeclareForget(snapshot)) == #"{"id":7,"method":"gc_declare_forget","params":"# + params + "}\n")
        for r in [DaemonRequest.gcDeclarePending, .gcDeclareRetry(snapshot), .gcDeclareForget(snapshot)] {
            #expect(DaemonRequest.allMethods.contains(r.method))
            #expect(r.description == "DaemonRequest(\(r.method))", "identity never in logs")
        }
        #expect(DaemonRequest.allMethods.suffix(6) == [
            "gc_declare_pending", "gc_declare_retry", "gc_declare_forget", "gc_capabilities",
            "gc_declare_inspect_mismatch_v1", "gc_declare_recover_mismatch_v1",
        ])
    }

    @Test func decodesPendingAndItsAbsence() throws {
        #expect(try decode("{\"pending\":\(snapshotJSON)}", as: GcDeclarePendingResult.self).pending == snapshot)
        #expect(try decode(#"{"pending":null}"#, as: GcDeclarePendingResult.self).pending == nil)
        #expect(try decode(#"{"forgotten":true}"#, as: GcDeclareForgetResult.self).forgotten)
    }
}

@MainActor
@Suite("GC pending snapshot view model")
struct GcPendingSnapshotViewModelTests {
    @Test func busyDeclarationShowsPendingAndRetrySendsExactlyIt() async throws {
        let (vm, t, _) = await unlockedVM()
        await vm.refreshStorage()
        #expect(vm.gcPending == nil)
        await vm.gcDeclare()
        #expect(vm.gcReport == nil)
        #expect(vm.gcPending == snapshot, "identity read from the helper, not built from the failure")
        await vm.retryGcDeclaration(snapshot)
        #expect(t.requests.contains(.gcDeclareRetry(snapshot)))
        #expect(!t.requests.contains { if case .gcDeclareForget = $0 { true } else { false } })
        #expect(vm.gcReport?.digest == "m4n1f35t" && vm.gcReport?.head == 42)
        #expect(vm.gcPending == nil && vm.gcNote == nil)
        // Nothing left: further retry/forget calls send nothing.
        let sent = t.requests.count
        await vm.retryGcDeclaration(snapshot)
        await vm.forgetGcDeclaration(snapshot)
        #expect(t.requests.count == sent)
    }

    @Test func failedRetryKeepsTheSameIdentityAndExplains() async throws {
        let (vm, t, d) = await unlockedVM()
        await vm.gcDeclare()
        d.retryBusy.withLock { $0 = true }
        let errors = vm.errorMessages.count
        await vm.retryGcDeclaration(snapshot)
        #expect(vm.errorMessages.count == errors + 1)
        #expect(vm.gcPending == snapshot)
        #expect(t.requests.filter { if case .gcDeclare = $0 { true } else { false } }.count == 1, "never redeclares")
        d.retryBusy.withLock { $0 = false }
        await vm.retryGcDeclaration(snapshot)
        #expect(vm.gcPending == nil && vm.gcReport != nil)
    }

    @Test func forgetIsLocalAndAllowedReadOnlyButRetryIsNot() async throws {
        let (vm, t, d) = await unlockedVM(readOnly: true)
        d.pending.withLock { $0 = snapshotJSON }
        await vm.refreshGcPending()
        #expect(vm.gcPending == snapshot)
        let errors = vm.errorMessages.count
        await vm.retryGcDeclaration(snapshot)
        #expect(vm.errorMessages.count == errors + 1)
        #expect(!t.methods.contains("gc_declare_retry"), "a read-only token never sends the retry")
        await vm.forgetGcDeclaration(snapshot)
        #expect(t.requests.contains(.gcDeclareForget(snapshot)))
        #expect(vm.gcPending == nil)
        #expect(vm.infoMessage?.contains("Nothing was sent") == true)
    }

    @Test func actionsCapturedOnABeforeRefreshCannotActOnB() async throws {
        let (vm, t, d) = await unlockedVM()
        d.pending.withLock { $0 = snapshotJSON }
        await vm.refreshGcPending()
        let confirmed = try #require(vm.gcPending)
        let replacement = snapshotJSON.replacingOccurrences(of: "r3qu35t", with: "replacement")
        d.pending.withLock { $0 = replacement }
        await vm.refreshGcPending()
        #expect(vm.gcPending?.requestID == "replacement")
        await vm.forgetGcDeclaration(confirmed)
        await vm.retryGcDeclaration(confirmed)
        #expect(!t.methods.contains("gc_declare_forget") && !t.methods.contains("gc_declare_retry"))
        #expect(d.pending.withLock { $0 } == replacement)
    }

    @Test func pendingReadFailureDisablesActionsUntilRecovery() async {
        let (vm, t, d) = await unlockedVM()
        await vm.gcDeclare()
        d.pendingError.withLock { $0 = DaemonError(code: .corrupt, message: "") }
        await vm.refreshGcPending()
        #expect(vm.gcPendingUnavailable && vm.gcPending == nil)
        await vm.forgetGcDeclaration(snapshot)
        await vm.retryGcDeclaration(snapshot)
        #expect(!t.methods.contains("gc_declare_forget") && !t.methods.contains("gc_declare_retry"))
        d.pendingError.withLock { $0 = nil }
        await vm.refreshGcPending()
        #expect(!vm.gcPendingUnavailable && vm.gcPending == snapshot)
    }

    // MARK: Completed report A, pending declaration B

    @Test func reportAHasNoActionThatCanReachPendingB() async throws {
        let (vm, t, d) = await unlockedVM()
        d.declareCompletes.withLock { $0 = true }
        await vm.gcPreview()
        await vm.gcDeclare()
        #expect(vm.gcReport?.plan == "planA" && vm.gcPending == nil)
        #expect(vm.canDeclareGc)

        // The next declaration freezes B behind a busy server.
        d.declareCompletes.withLock { $0 = false }
        d.nextFreeze.withLock { $0 = snapshotBJSON }
        let errors = vm.errorMessages.count
        await vm.gcDeclare()
        #expect(vm.errorMessages.count == errors + 1)
        #expect(vm.gcPending == snapshotB)
        #expect(vm.gcReport == nil, "report A is not left beside pending B")
        #expect(!vm.canDeclareGc)

        // Nothing sent names anything but B, and nothing unnamed can clear it.
        #expect(count(t, "gc_declare_discard_exact") == 0)
        #expect(d.pending.withLock { $0 } == snapshotBJSON)
        await vm.forgetGcDeclaration(snapshotB)
        #expect(t.requests.last { $0.method.hasPrefix("gc_declare_f") } == .gcDeclareForget(snapshotB))
        #expect(count(t, "gc_declare_discard_exact") == 0, "an exact forget needs no discard")
        #expect(vm.gcPending == nil && vm.canDeclareGc)
    }

    @Test func retriedReportADoesNotAuthorizeAnythingOnLaterPendingB() async throws {
        let (vm, t, d) = await unlockedVM()
        await vm.gcDeclare()
        await vm.retryGcDeclaration(snapshot)
        #expect(vm.gcReport?.digest == "m4n1f35t" && vm.gcPending == nil)
        d.nextFreeze.withLock { $0 = snapshotBJSON }
        await vm.gcDeclare()
        #expect(vm.gcPending == snapshotB && vm.gcReport == nil)
        // A's identity, still held by a stale confirmation or row, reaches nothing.
        let sent = t.requests.count
        await vm.forgetGcDeclaration(snapshot)
        await vm.retryGcDeclaration(snapshot)
        #expect(t.requests.count == sent)
        #expect(d.pending.withLock { $0 } == snapshotBJSON)
    }

    // MARK: Fresh Declare never resumes a pending declaration

    @Test func declareIsRefusedWhileADeclarationIsPending() async throws {
        let (vm, t, _) = await unlockedVM()
        await vm.gcPreview()
        await vm.gcDeclare()
        #expect(vm.gcPending == snapshot && vm.gcPreview != nil, "preview and frozen snapshot both visible")
        #expect(!vm.canDeclareGc)
        let sent = t.requests.count
        await vm.gcDeclare()
        #expect(t.requests.count == sent, "nothing is sent, not even a pending read")
        #expect(vm.gcNote == VaultViewModel.gcPendingBlocksDeclare)
        #expect(vm.gcPending == snapshot)
    }

    @Test func confirmationOpenedBeforePendingAppearedSendsNoDeclare() async throws {
        let (vm, t, d) = await unlockedVM()
        await vm.gcPreview()
        #expect(vm.canDeclareGc, "the confirmation was opened on this state")
        // The journal froze underneath (an earlier reply was lost); the view model has not seen it yet.
        d.pending.withLock { $0 = snapshotJSON }
        #expect(vm.gcPending == nil)
        await vm.gcDeclare()
        #expect(count(t, "gc_declare_fresh") == 0, "the stale consent never reaches the uncancellable path")
        #expect(vm.gcPending == snapshot && vm.gcReport == nil)
        #expect(vm.gcNote == VaultViewModel.gcPendingBlocksDeclare)
        #expect(!vm.canDeclareGc)
    }

    @Test func confirmationOpenedBeforeARefreshShowedPendingSendsNothing() async throws {
        let (vm, t, d) = await unlockedVM()
        await vm.gcPreview()
        d.pending.withLock { $0 = snapshotJSON }
        await vm.refreshGcPending()
        let sent = t.requests.count
        await vm.gcDeclare()
        #expect(t.requests.count == sent)
        #expect(count(t, "gc_declare_fresh") == 0)
    }

    @Test func declareWithUnknownPendingStateSendsNothing() async throws {
        let (vm, t, d) = await unlockedVM()
        await vm.gcPreview()
        // The read fails only once the confirmed declare asks again.
        d.pendingError.withLock { $0 = DaemonError(code: .corrupt, message: "") }
        await vm.gcDeclare()
        #expect(count(t, "gc_declare_fresh") == 0)
        #expect(vm.gcPendingUnavailable && !vm.canDeclareGc)
        let sent = t.requests.count
        await vm.gcDeclare()
        #expect(t.requests.count == sent)
    }

    @Test func lockDuringTheConfirmedDeclareSendsNoDeclare() async throws {
        let (vm, t, _) = await unlockedVM()
        await vm.gcPreview()
        let gate = ReplyGate()
        t.state.withLock { $0.beforeReply = { r in if r == .gcDeclarePending { await gate.hold() } } }
        let declare = Task { await vm.gcDeclare() }
        await gate.wait()
        t.state.withLock { $0.beforeReply = nil }
        await vm.lockNow()
        #expect(vm.vaultState == .locked)
        await gate.open()
        await declare.value
        #expect(count(t, "gc_declare_fresh") == 0, "a declare confirmed before lock is not sent after it")
        #expect(vm.gcPending == nil && vm.gcReport == nil && vm.gcNote == nil)
    }

    @Test func doubleConfirmSendsOneDeclare() async throws {
        let (vm, t, d) = await unlockedVM()
        d.declareCompletes.withLock { $0 = true }
        let gate = ReplyGate()
        t.state.withLock { $0.beforeReply = { r in if r == .gcDeclare { await gate.hold() } } }
        let first = Task { await vm.gcDeclare() }
        await gate.wait()
        await vm.gcDeclare()
        await gate.open()
        await first.value
        #expect(count(t, "gc_declare_fresh") == 1)
    }

    @Test func helperConflictOnDeclareSurfacesThePendingSnapshot() async throws {
        // An older app build's race, or a second window: the helper's own refusal is the backstop.
        let (vm, t, d) = await unlockedVM()
        let gate = ReplyGate()
        t.state.withLock { $0.beforeReply = { r in if r == .gcDeclarePending { await gate.hold() } } }
        let declare = Task { await vm.gcDeclare() }
        await gate.wait()
        t.state.withLock { $0.beforeReply = nil }
        // Freezes after the helper answered "nothing pending" but before the declare arrives.
        d.pending.withLock { $0 = snapshotJSON }
        await gate.open()
        await declare.value
        #expect(count(t, "gc_declare_fresh") == 1)
        #expect(vm.gcReport == nil && vm.gcPending == snapshot)
        #expect(d.pending.withLock { $0 } == snapshotJSON, "the frozen identity was not replaced")
    }

    // MARK: Stale head: forget falls back to the snapshot-bound discard

    @Test func forgetOfAStaleHeadDeclarationDiscardsExactlyThatSnapshot() async throws {
        let (vm, t, d) = await unlockedVM()
        await vm.gcDeclare()
        d.staleHead.withLock { $0 = true }
        let errors = vm.errorMessages.count
        await vm.retryGcDeclaration(snapshot)
        #expect(vm.errorMessages.count == errors + 1 && vm.gcPending == snapshot, "retry stays refused")
        await vm.forgetGcDeclaration(snapshot)
        #expect(t.requests.contains(.gcDeclareDiscard(snapshot)))
        #expect(vm.gcPending == nil && d.pending.withLock { $0 } == nil)
        #expect(vm.errorMessages.count == errors + 1)
        #expect(vm.infoMessage?.contains("Nothing was sent") == true)
    }

    @Test func forgetConflictNeverDiscardsAReplacement() async throws {
        let (vm, t, d) = await unlockedVM()
        await vm.gcDeclare()
        // The journal now holds B; the view model still shows A.
        d.pending.withLock { $0 = snapshotBJSON }
        let errors = vm.errorMessages.count
        await vm.forgetGcDeclaration(snapshot)
        #expect(count(t, "gc_declare_discard_exact") == 0)
        #expect(vm.errorMessages.count == errors + 1)
        #expect(d.pending.withLock { $0 } == snapshotBJSON)
        #expect(vm.gcPending == snapshotB, "the refresh shows what is really frozen")
    }

    @Test func retryConflictAfterServerAcceptsCreateLeavesRemoteOutcomeUnknown() async throws {
        let (vm, t, d) = await unlockedVM()
        await vm.gcDeclare()
        d.catalogMovesAfterCreate.withLock { $0 = true }
        await vm.retryGcDeclaration(snapshot)

        #expect(d.acceptedRetryCreates.withLock { $0 } == [snapshot])
        #expect(vm.gcPending == snapshot && vm.gcReport == nil && !vm.canDeclareGc)
        let note = try #require(vm.gcNote)
        #expect(vm.errorMessages.last == note)
        #expect(note.contains("request may have reached the server"))
        #expect(note.contains("plan may remain there until it expires"))
        #expect(!note.contains("Nothing was sent") && !note.contains("retrying it will not help"))
        #expect(count(t, "gc_declare_retry") == 1)
    }

    // MARK: Stranded pre-fix journal (header-mismatched): fail closed, say so truthfully

    @Test func retryRefusalOfAnUnchangedSnapshotDoesNotPromiseALaterRetry() async throws {
        let (vm, t, d) = await unlockedVM()
        await vm.gcDeclare()
        d.stranded.withLock { $0 = true }
        let errors = vm.errorMessages.count
        await vm.retryGcDeclaration(snapshot)
        #expect(vm.gcPending == snapshot)
        #expect(vm.errorMessages.count == errors + 1)
        #expect(vm.errorMessages.last == VaultViewModel.gcRetryConflict)
        #expect(vm.gcNote == VaultViewModel.gcRetryConflict)
        #expect(d.acceptedRetryCreates.withLock { $0.isEmpty })
        #expect(count(t, "gc_declare_retry") == 1, "no automatic second attempt")
        #expect(count(t, "gc_declare_discard_exact") == 0 && count(t, "gc_declare_forget") == 0)
    }

    @Test func strandedDeclarationIsNeverClearedAndTheFailureIsExplained() async throws {
        let (vm, t, d) = await unlockedVM()
        await vm.gcDeclare()
        d.stranded.withLock { $0 = true }
        let errors = vm.errorMessages.count
        await vm.forgetGcDeclaration(snapshot)
        // Exactly one conditional forget and one exact discard, both of exactly the displayed snapshot.
        #expect(t.requests.filter { $0.method == "gc_declare_forget" } == [.gcDeclareForget(snapshot)])
        #expect(t.requests.filter { $0.method == "gc_declare_discard_exact" } == [.gcDeclareDiscard(snapshot)])
        #expect(d.pending.withLock { $0 } == snapshotJSON, "nothing cleared it")
        #expect(vm.gcPending == snapshot && !vm.canDeclareGc)
        #expect(vm.infoMessage?.contains("forgotten") != true)
        #expect(vm.errorMessages.count == errors + 1)
        #expect(vm.errorMessages.last == VaultViewModel.gcPendingStranded)
        #expect(vm.gcNote == VaultViewModel.gcPendingStranded)
        // Truthful: local refusal, nothing sent or deleted; no destructive or downgrade advice.
        let text = VaultViewModel.gcPendingStranded
        #expect(text.contains("Nothing was sent") && text.contains("left unchanged"))
        for banned in ["server reported", "reset", "Reset", "Forget Local Vault", "older", "downgrade", "retry later"] {
            #expect(!text.contains(banned), "\(banned)")
        }
        #expect(!t.methods.contains("reset") && !t.methods.contains("gc_declare_discard"))
        // Repeating the action sends the same exact pair again and still clears nothing.
        await vm.forgetGcDeclaration(snapshot)
        #expect(count(t, "gc_declare_discard_exact") == 2 && d.pending.withLock { $0 } == snapshotJSON)
    }

    @Test func discardConflictAfterAReplacementIsNotCalledStranded() async throws {
        let (vm, t, d) = await unlockedVM()
        await vm.gcDeclare()
        d.staleHead.withLock { $0 = true }
        // The exact discard loses a race with a replacement B: a plain conflict, B untouched.
        t.state.withLock {
            $0.beforeReply = { r in if case .gcDeclareDiscard = r { d.pending.withLock { $0 = snapshotBJSON } } }
        }
        await vm.forgetGcDeclaration(snapshot)
        #expect(d.pending.withLock { $0 } == snapshotBJSON)
        #expect(vm.gcPending == snapshotB)
        #expect(vm.gcNote != VaultViewModel.gcPendingStranded)
        #expect(vm.errorMessages.last != VaultViewModel.gcPendingStranded)
    }

    @Test func lockWipesThePendingIdentity() async throws {
        let (vm, _, d) = await unlockedVM()
        d.pending.withLock { $0 = snapshotJSON }
        await vm.refreshStorage()
        #expect(vm.gcPending == snapshot)
        await vm.lockNow()
        #expect(vm.gcPending == nil)
    }

    @Test func olderHelperWithoutThePendingMethodShowsNothing() async throws {
        let (vm, t, d) = await unlockedVM()
        d.pendingError.withLock { $0 = DaemonError(code: .invalidArgument, message: "") }
        d.pending.withLock { $0 = snapshotJSON }
        let errors = vm.errorMessages.count
        await vm.refreshStorage()
        #expect(vm.gcPending == nil)
        #expect(vm.gcPendingUnavailable && !vm.canDeclareGc)
        #expect(vm.errorMessages.count == errors, "a missing method is not an error banner")
        await vm.retryGcDeclaration(snapshot)
        #expect(!t.methods.contains("gc_declare_retry"))
    }
}
