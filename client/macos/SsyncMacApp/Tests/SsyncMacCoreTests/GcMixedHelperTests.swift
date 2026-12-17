import Foundation
import Synchronization
import Testing

@testable import SsyncMacCore

// Mixed app/helper versions must fail closed. `SSYNC_MAC_DAEMON` can point the app at any helper, so the app
// may never assume a matched pair: it sends the GC actions only on versioned wire names an older helper does
// not know, and enables them only when `gc_capabilities` answers exactly the version it implements.

private let snapshotAJSON =
    #"{"scope":"s0c0pe","generation":"g3n","manifest":"m4n1f35t","request_id":"r3qu35tA","head":42}"#
private let snapshotA = GcPendingSnapshot(
    scope: "s0c0pe", generation: "g3n", manifest: "m4n1f35t", requestID: "r3qu35tA", head: 42)
private let snapshotBJSON =
    #"{"scope":"s0c0pe","generation":"g3n","manifest":"m4n1f35t","request_id":"r3qu35tB","head":42}"#

private let recoveryCaps = #"{"version":1,"fresh_declare":true,"exact_discard":true,"mismatch_recovery_version":1}"#
private let mismatchJSON = #"{"scope":"s0c0pe","generation":"g3n","manifest":"m4n1f35t","request_id":"r3qu35tA","head":42,"recorded_vault_etag":"h1","current_vault_etag":"h2","fingerprint":"fp","confirmation":"nonce-A"}"#
private let inspectMismatch = "gc_declare_inspect_mismatch_v1"
private let recoverMismatch = "gc_declare_recover_mismatch_v1"

private let report =
    #"{"plan":"p","state":"report","head":42,"declared_ids":1,"pages":1,"digest":"d","candidate_count":0,"candidate_bytes":0,"candidates_truncated":false,"candidates":[],"sweepable":false}"#

@MainActor
private final class NoLogin: LaunchAtLoginService {
    var isEnabled = false
    func setEnabled(_ enabled: Bool) throws {}
}

/// A helper whose GC wire behaviour is selected per test. Dispatch is by *method name* (what reaches the
/// helper), so an old helper sees exactly the line the app put on the wire.
private final class SwitchableHelper: @unchecked Sendable {
    enum Kind {
        /// 9f0dfb3 / 44c442d: no `gc_capabilities`, no versioned names; legacy `gc_declare` resumes a frozen
        /// journal (uncancellable) and `gc_declare_discard` clears whichever journal is current.
        case legacy
        /// This build: `gc_capabilities` v1, `gc_declare_fresh`, `gc_declare_discard_exact`.
        case current
        /// Answers `gc_capabilities` with this raw JSON but otherwise behaves like `current`.
        case spoofed(String)
        /// `gc_capabilities` fails with this code.
        case failing(DaemonErrorCode)
    }

    let vault = Mutex("locked")
    let kind = Mutex(Kind.current)
    let pending = Mutex<String?>(nil)
    /// Head moved past the frozen head: retry and forget conflict (exact discard does not).
    let staleHead = Mutex(true)
    let inspectionReply = Mutex("{\"record\":\(mismatchJSON)}")
    let recoveryReply = Mutex(#"{"recovered":true}"#)
    /// Runs once right after a `gc_capabilities` reply is produced: models a helper swap or a replacement freeze.
    let afterCapabilities = Mutex<(@Sendable () -> Void)?>(nil)
    /// Runs once right after a `gc_declare_pending` reply is produced.
    let afterPending = Mutex<(@Sendable () -> Void)?>(nil)
    /// Every side effect an unsafe legacy call would have had.
    let legacyDeclares = Mutex(0)
    let legacyCleared = Mutex<[String]>([])

    private static let legacyMethods: Set<String> = Set(DaemonRequest.allMethods)
        .subtracting(["gc_capabilities", "gc_declare_fresh", "gc_declare_discard_exact", inspectMismatch, recoverMismatch])
        .union(["gc_declare", "gc_declare_discard"])

    private func current(_ json: String?) throws -> GcPendingSnapshot? {
        try json.map { try JSONDecoder().decode(GcPendingSnapshot.self, from: Data($0.utf8)) }
    }

    func handle(_ r: DaemonRequest) throws -> String {
        let k = kind.withLock { $0 }
        let method = r.method
        if case .legacy = k, !Self.legacyMethods.contains(method) {
            // An older helper's dispatch: unknown method, nothing done.
            throw DaemonError(code: .invalidArgument, message: "")
        }
        switch method {
        case "status":
            return MockTransport.status(vault.withLock { $0 })
        case "unlock_password":
            vault.withLock { $0 = "unlocked" }
        case "lock":
            vault.withLock { $0 = "locked" }
        case "gc_capabilities":
            defer { afterCapabilities.withLock { f in let g = f; f = nil; return g }?() }
            switch k {
            case .spoofed(let raw): return raw
            case .failing(let code): throw DaemonError(code: code, message: "")
            default: return MockTransport.defaultResult(.gcCapabilities)
            }
        case "gc_declare_pending":
            defer { afterPending.withLock { f in let g = f; f = nil; return g }?() }
            return "{\"pending\":\(pending.withLock { $0 } ?? "null")}"
        case "gc_declare":
            // The legacy helper's resume-capable declare. The app must never send it.
            legacyDeclares.withLock { $0 += 1 }
            pending.withLock { $0 = nil }
            return report
        case "gc_declare_discard":
            // The legacy helper ignores the snapshot and clears whatever is current.
            if let p = pending.withLock({ $0 }) { legacyCleared.withLock { $0.append(p) } }
            pending.withLock { $0 = nil }
            return #"{"discarded":true}"#
        case "gc_declare_fresh":
            if pending.withLock({ $0 }) != nil { throw DaemonError(code: .conflict, message: "") }
            return report
        case "gc_declare_discard_exact":
            guard case .gcDeclareDiscard(let s) = r, try current(pending.withLock { $0 }) == s else {
                throw DaemonError(code: .conflict, message: "")
            }
            pending.withLock { $0 = nil }
            return #"{"discarded":true}"#
        case inspectMismatch:
            return inspectionReply.withLock { $0 }
        case recoverMismatch:
            guard case .gcRecoverMismatch(let record) = r, record.snapshot == (try current(pending.withLock { $0 })) else {
                throw DaemonError(code: .conflict, message: "")
            }
            let reply = recoveryReply.withLock { $0 }
            if reply == #"{"recovered":true}"# { pending.withLock { $0 = nil } }
            return reply
        case "gc_declare_forget", "gc_declare_retry":
            if staleHead.withLock({ $0 }) { throw DaemonError(code: .conflict, message: "") }
        default: break
        }
        return MockTransport.defaultResult(r)
    }
}

private func sent(_ t: MockTransport, _ method: String) -> Int { t.methods.filter { $0 == method }.count }

/// The app never puts a legacy unsafe GC action on the wire, whatever the helper.
private func expectNoLegacyActions(_ t: MockTransport, _ h: SwitchableHelper, sourceLocation: SourceLocation = #_sourceLocation) {
    #expect(sent(t, "gc_declare") == 0, "legacy resume-capable declare", sourceLocation: sourceLocation)
    #expect(sent(t, "gc_declare_discard") == 0, "legacy unbound discard", sourceLocation: sourceLocation)
    #expect(h.legacyDeclares.withLock { $0 } == 0, sourceLocation: sourceLocation)
    #expect(h.legacyCleared.withLock { $0 }.isEmpty, sourceLocation: sourceLocation)
}

@MainActor
private func unlocked(_ kind: SwitchableHelper.Kind) async -> (VaultViewModel, MockTransport, SwitchableHelper) {
    let h = SwitchableHelper()
    h.kind.withLock { $0 = kind }
    let t = MockTransport { try h.handle($0) }
    let p = AppPreferences(defaults: freshDefaults())
    p.mountPath = "/Users/me/sSync"
    p.rememberWithTouchID = false
    let vm = VaultViewModel(
        transport: t, sessionStore: MockSessionStore(), preferences: p, workspace: MockWorkspace(),
        launchAtLogin: NoLogin())
    await vm.start()
    await vm.unlock(secret: "pw", method: .password)
    await vm.refreshStorage()
    await vm.gcPreview()
    return (vm, t, h)
}

@Suite("GC capability codec")
struct GcCapabilityCodecTests {
    @Test func versionedWireNamesAreNotTheLegacyOnes() throws {
        let s = GcPendingSnapshot(scope: "s", generation: "g", manifest: "m", requestID: "r", head: 4)
        #expect(DaemonRequest.gcDeclare.method == "gc_declare_fresh")
        #expect(DaemonRequest.gcDeclareDiscard(s).method == "gc_declare_discard_exact")
        #expect(DaemonRequest.gcCapabilities.method == "gc_capabilities")
        #expect(!DaemonRequest.allMethods.contains("gc_declare"))
        #expect(!DaemonRequest.allMethods.contains("gc_declare_discard"))
        let line = String(decoding: try NDJSONCodec.encodeRequest(id: 3, .gcCapabilities), as: UTF8.self)
        #expect(line == #"{"id":3,"method":"gc_capabilities","params":{}}"# + "\n")
    }

    @Test(arguments: [
        (#"{"version":1,"fresh_declare":true,"exact_discard":true}"#, true, true),
        (#"{"version":1,"fresh_declare":true,"exact_discard":true,"future":"ignored"}"#, true, true),
        (#"{"version":1,"fresh_declare":false,"exact_discard":true}"#, false, true),
        (#"{"version":1,"fresh_declare":true,"exact_discard":false}"#, true, false),
        (#"{"version":0,"fresh_declare":true,"exact_discard":true}"#, false, false),
        (#"{"version":2,"fresh_declare":true,"exact_discard":true}"#, false, false),
    ])
    func onlyTheExactVersionEnablesAnAction(json: String, fresh: Bool, discard: Bool) throws {
        let c = try JSONDecoder().decode(GcCapabilities.self, from: Data(json.utf8))
        #expect(c.allowsFreshDeclare == fresh)
        #expect(c.allowsExactDiscard == discard)
    }

    @Test(arguments: [
        #"{}"#, #"{"version":1}"#, #"{"version":"1","fresh_declare":true,"exact_discard":true}"#,
        #"{"version":1,"fresh_declare":"yes","exact_discard":true}"#, #"{"version":-1,"fresh_declare":true,"exact_discard":true}"#,
        #"[]"#, #"null"#,
    ])
    func malformedRepliesDoNotDecode(json: String) {
        #expect(throws: (any Error).self) { try JSONDecoder().decode(GcCapabilities.self, from: Data(json.utf8)) }
    }
}

@MainActor
@Suite("GC actions across helper versions")
struct GcMixedHelperTests {
    @Test func confirmedMismatchUsesExactInspectedRecordAndDoesNotDeclare() async throws {
        let (vm, t, h) = await unlocked(.spoofed(recoveryCaps))
        h.pending.withLock { $0 = snapshotAJSON }
        await vm.refreshGcPending()
        await vm.inspectGcMismatch()
        let reviewed = try #require(vm.gcMismatch)
        #expect(sent(t, recoverMismatch) == 0)
        #expect(h.pending.withLock { $0 } == snapshotAJSON)
        let request = DaemonRequest.gcRecoverMismatch(reviewed)
        let line = try NDJSONCodec.encodeRequest(id: 9, request)
        let wire = try #require(JSONSerialization.jsonObject(with: line) as? [String: Any])
        let params = try #require(wire["params"] as? NSDictionary)
        let exact = try #require(JSONSerialization.jsonObject(with: Data(mismatchJSON.utf8)) as? NSDictionary)
        #expect(params == exact)
        #expect(!request.description.contains("nonce-A"))
        await vm.recoverGcMismatch(reviewed)
        await vm.recoverGcMismatch(reviewed)
        #expect(t.requests.contains(request) && sent(t, recoverMismatch) == 1)
        #expect(sent(t, inspectMismatch) == 1 && vm.gcMismatch == nil)
        #expect(vm.gcPending == nil && vm.canDeclareGc)
        #expect(sent(t, "gc_declare_fresh") == 0 && sent(t, "gc_declare_discard_exact") == 0)
        expectNoLegacyActions(t, h)
    }

    @Test func preRecoveryHelperAndSwapFailClosed() async throws {
        let (vm, t, h) = await unlocked(.current)
        h.pending.withLock { $0 = snapshotAJSON }
        await vm.refreshGcPending()
        #expect(!vm.canInspectGcMismatch)
        await vm.inspectGcMismatch()
        #expect(sent(t, inspectMismatch) == 0)

        h.kind.withLock { $0 = .spoofed(recoveryCaps) }
        await vm.refreshGcPending()
        await vm.inspectGcMismatch()
        let reviewed = try #require(vm.gcMismatch)
        h.kind.withLock { $0 = .current }
        await vm.recoverGcMismatch(reviewed)
        #expect(sent(t, recoverMismatch) == 0 && vm.gcMismatch == nil)
        #expect(h.pending.withLock { $0 } == snapshotAJSON)

        h.kind.withLock { $0 = .spoofed(recoveryCaps) }
        await vm.refreshGcPending()
        await vm.inspectGcMismatch()
        let next = try #require(vm.gcMismatch)
        h.afterCapabilities.withLock { $0 = { h.kind.withLock { $0 = .legacy } } }
        await vm.recoverGcMismatch(next)
        #expect(sent(t, recoverMismatch) == 1 && vm.gcPendingUnavailable && !vm.canDeclareGc)
        #expect(h.pending.withLock { $0 } == snapshotAJSON)
        expectNoLegacyActions(t, h)
    }

    @Test func cancelledAndLockedReviewsCannotBeReused() async throws {
        let (vm, t, h) = await unlocked(.spoofed(recoveryCaps))
        h.pending.withLock { $0 = snapshotAJSON }
        await vm.refreshGcPending()
        await vm.inspectGcMismatch()
        let reviewed = try #require(vm.gcMismatch)
        vm.cancelGcMismatchReview()
        await vm.recoverGcMismatch(reviewed)
        #expect(sent(t, recoverMismatch) == 0)
        await vm.inspectGcMismatch()
        let beforeLock = try #require(vm.gcMismatch)
        await vm.lockNow()
        #expect(vm.gcMismatch == nil)
        await vm.unlock(secret: "pw", method: .password)
        await vm.recoverGcMismatch(beforeLock)
        #expect(sent(t, recoverMismatch) == 0)
    }

    @Test func unknownRecoveryVersionDoesNotEnableInspection() async throws {
        let caps = recoveryCaps.replacingOccurrences(of: #""mismatch_recovery_version":1"#, with: #""mismatch_recovery_version":2"#)
        let (vm, t, h) = await unlocked(.spoofed(caps))
        h.pending.withLock { $0 = snapshotAJSON }
        await vm.refreshGcPending()
        #expect(!vm.canInspectGcMismatch)
        await vm.inspectGcMismatch()
        #expect(sent(t, inspectMismatch) == 0)
    }

    @Test func malformedOrReplacementInspectionCannotOpenConfirmation() async throws {
        let (vm, t, h) = await unlocked(.spoofed(recoveryCaps))
        h.pending.withLock { $0 = snapshotAJSON }
        await vm.refreshGcPending()
        let missingNonce = mismatchJSON.replacingOccurrences(of: "nonce-A", with: "")
        let replacement = mismatchJSON.replacingOccurrences(of: "r3qu35tA", with: "r3qu35tB")
        for raw in ["{}", #"{"record":null}"#, "{\"record\":\(missingNonce)}", "{\"record\":\(replacement)}"] {
            h.inspectionReply.withLock { $0 = raw }
            await vm.inspectGcMismatch()
            #expect(vm.gcMismatch == nil)
        }
        #expect(sent(t, recoverMismatch) == 0)
    }

    @Test func ambiguousRecoveryReplyBlocksActionsAndConsumesReview() async throws {
        let (vm, t, h) = await unlocked(.spoofed(recoveryCaps))
        h.pending.withLock { $0 = snapshotAJSON }
        h.recoveryReply.withLock { $0 = "{}" }
        await vm.refreshGcPending()
        await vm.inspectGcMismatch()
        let reviewed = try #require(vm.gcMismatch)
        await vm.recoverGcMismatch(reviewed)
        #expect(vm.gcMismatch == nil && vm.gcPendingUnavailable && !vm.canDeclareGc && !vm.canInspectGcMismatch)
        #expect(vm.infoMessage?.contains("was cleared") != true)
        await vm.recoverGcMismatch(reviewed)
        #expect(sent(t, recoverMismatch) == 1 && sent(t, inspectMismatch) == 1)
        await vm.refreshGcPending()
        #expect(vm.gcPending == snapshotA && vm.gcMismatch == nil)
    }

    @Test func matchedHelperEnablesBothActions() async throws {
        let (vm, t, h) = await unlocked(.current)
        #expect(vm.gcCapabilities?.version == GcCapabilities.supportedVersion)
        #expect(vm.canDeclareGc && !vm.gcActionsUnavailable)
        await vm.gcDeclare()
        #expect(sent(t, "gc_declare_fresh") == 1 && vm.gcReport?.plan == "p")
        // Stale-head forget falls back to the exact discard on the versioned name.
        h.pending.withLock { $0 = snapshotAJSON }
        await vm.refreshGcPending()
        await vm.forgetGcDeclaration(snapshotA)
        #expect(t.requests.contains(.gcDeclareDiscard(snapshotA)))
        #expect(sent(t, "gc_declare_discard_exact") == 1 && h.pending.withLock { $0 } == nil)
        expectNoLegacyActions(t, h)
    }

    @Test func legacyHelperDisablesDeclareAndSendsNothingUnsafe() async throws {
        let (vm, t, h) = await unlocked(.legacy)
        #expect(vm.gcCapabilities == nil)
        #expect(!vm.canDeclareGc && vm.gcActionsUnavailable)
        await vm.gcDeclare()
        #expect(vm.gcReport == nil)
        #expect(vm.gcNote == VaultViewModel.gcActionsUnavailable, "unavailability is reported clearly")
        #expect(sent(t, "gc_declare_fresh") == 0, "not even the versioned name, once the contract is missing")
        expectNoLegacyActions(t, h)
    }

    @Test func legacyHelperStaleHeadForgetNeverDiscards() async throws {
        let (vm, t, h) = await unlocked(.legacy)
        h.pending.withLock { $0 = snapshotAJSON }
        await vm.refreshGcPending()
        #expect(vm.gcPending == snapshotA)
        let errors = vm.errorMessages.count
        await vm.forgetGcDeclaration(snapshotA)
        #expect(vm.errorMessages.count == errors + 1, "the refused forget surfaces")
        #expect(vm.gcNote == VaultViewModel.gcActionsUnavailable)
        #expect(sent(t, "gc_declare_discard_exact") == 0)
        #expect(h.pending.withLock { $0 } == snapshotAJSON, "nothing was cleared")
        #expect(vm.gcPending == snapshotA)
        expectNoLegacyActions(t, h)
    }

    @Test(arguments: [
        #"{"version":0,"fresh_declare":true,"exact_discard":true}"#,
        #"{"version":2,"fresh_declare":true,"exact_discard":true}"#,
        #"{"version":1,"fresh_declare":false,"exact_discard":false}"#,
        #"{"version":"1","fresh_declare":true,"exact_discard":true}"#,
        #"{"version":1}"#,
        #"{}"#,
        #"null"#,
    ])
    func spoofedOrMalformedCapabilityDisablesBoth(raw: String) async throws {
        let (vm, t, h) = await unlocked(.spoofed(raw))
        #expect(!vm.canDeclareGc && vm.gcActionsUnavailable)
        await vm.gcDeclare()
        #expect(sent(t, "gc_declare_fresh") == 0)
        h.pending.withLock { $0 = snapshotAJSON }
        await vm.refreshGcPending()
        await vm.forgetGcDeclaration(snapshotA)
        #expect(sent(t, "gc_declare_discard_exact") == 0)
        #expect(h.pending.withLock { $0 } == snapshotAJSON)
        expectNoLegacyActions(t, h)
    }

    @Test(arguments: [DaemonErrorCode.invalidArgument, .internal, .protocol, .locked, .unknown("future")])
    func failingCapabilityReadDisablesBoth(code: DaemonErrorCode) async throws {
        let (vm, t, h) = await unlocked(.failing(code))
        #expect(vm.gcCapabilities == nil && !vm.canDeclareGc && vm.gcActionsUnavailable)
        await vm.gcDeclare()
        #expect(sent(t, "gc_declare_fresh") == 0)
        expectNoLegacyActions(t, h)
    }

    @Test func partialCapabilityEnablesOnlyItsAction() async throws {
        let (vm, t, h) = await unlocked(.spoofed(#"{"version":1,"fresh_declare":false,"exact_discard":true}"#))
        #expect(!vm.canDeclareGc && vm.gcActionsUnavailable)
        h.pending.withLock { $0 = snapshotAJSON }
        await vm.refreshGcPending()
        await vm.forgetGcDeclaration(snapshotA)
        #expect(sent(t, "gc_declare_discard_exact") == 1 && h.pending.withLock { $0 } == nil)
        expectNoLegacyActions(t, h)
    }

    /// The confirmation was opened against a matched helper; the helper was replaced by an older one before the
    /// tap. The re-read after consent sees the missing contract and sends no declare at all.
    @Test func helperDowngradedBeforeConfirmSendsNoDeclare() async throws {
        let (vm, t, h) = await unlocked(.current)
        #expect(vm.canDeclareGc)
        h.kind.withLock { $0 = .legacy }
        await vm.gcDeclare()
        #expect(sent(t, "gc_declare_fresh") == 0)
        #expect(!vm.canDeclareGc && vm.gcNote == VaultViewModel.gcActionsUnavailable)
        expectNoLegacyActions(t, h)
    }

    /// The helper is swapped after it answered the contract but before the action arrives. The action's wire
    /// name is unknown to the old helper, which refuses it with no effect: no fresh declaration resumes a
    /// frozen journal and no discard clears it.
    @Test func helperDowngradedAfterCapabilityReadRefusesTheVersionedActions() async throws {
        let (vm, t, h) = await unlocked(.current)
        h.pending.withLock { $0 = nil }
        h.afterPending.withLock {
            $0 = { [h] in
                h.kind.withLock { $0 = .legacy }
                h.pending.withLock { $0 = snapshotBJSON }
            }
        }
        await vm.gcDeclare()
        #expect(sent(t, "gc_declare_fresh") == 1, "sent on the versioned name only")
        #expect(h.pending.withLock { $0 } == snapshotBJSON, "the frozen journal was not resumed")
        #expect(vm.gcReport == nil)

        h.kind.withLock { $0 = .current }
        h.pending.withLock { $0 = snapshotAJSON }
        await vm.refreshGcPending()
        #expect(vm.gcPending == snapshotA)
        h.afterPending.withLock { $0 = { [h] in h.kind.withLock { $0 = .legacy } } }
        await vm.forgetGcDeclaration(snapshotA)
        #expect(sent(t, "gc_declare_discard_exact") == 1)
        #expect(h.pending.withLock { $0 } == snapshotAJSON, "the old helper did not clear it")
        expectNoLegacyActions(t, h)
    }

    /// A replacement B freezes between the app's pending read and its exact discard of A: the helper's atomic
    /// compare refuses, and B survives.
    @Test func replacementBetweenReadAndDiscardIsNeverCleared() async throws {
        let (vm, t, h) = await unlocked(.current)
        h.pending.withLock { $0 = snapshotAJSON }
        await vm.refreshGcPending()
        h.afterPending.withLock { $0 = { [h] in h.pending.withLock { $0 = snapshotBJSON } } }
        let errors = vm.errorMessages.count
        await vm.forgetGcDeclaration(snapshotA)
        #expect(t.requests.contains(.gcDeclareDiscard(snapshotA)), "only A is ever named")
        #expect(h.pending.withLock { $0 } == snapshotBJSON)
        #expect(vm.errorMessages.count == errors + 1)
        #expect(vm.gcPending?.requestID == "r3qu35tB", "the refresh shows what is really frozen")
        expectNoLegacyActions(t, h)
    }

    @Test func lockForgetsTheCapability() async throws {
        let (vm, _, _) = await unlocked(.current)
        #expect(vm.gcCapabilities != nil)
        await vm.lockNow()
        #expect(vm.gcCapabilities == nil && !vm.canDeclareGc)
    }
}
