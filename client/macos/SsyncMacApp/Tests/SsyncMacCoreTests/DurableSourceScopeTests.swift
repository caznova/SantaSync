import Foundation
import Synchronization
import Testing

@testable import SsyncMacCore

private final class ScopeProbe: @unchecked Sendable {
    let starts = Mutex<[String]>([])
    let stops = Mutex<[String]>([])
    let granted: Set<String>

    init(granted: Set<String> = []) { self.granted = granted }

    @MainActor var registry: SecurityScopeRegistry {
        let granted = granted
        return SecurityScopeRegistry(start: { [self] url in
            starts.withLock { $0.append(url.path) }
            return granted.contains(url.path)
        }, stop: { [self] url in stops.withLock { $0.append(url.path) } })
    }
}

private final class EnqueueDaemon: @unchecked Sendable {
    let fails = Mutex<Set<String>>([])
    func fail(_ path: String) { _ = fails.withLock { $0.insert(path) } }
    func handle(_ r: DaemonRequest) throws -> String {
        if case .transferEnqueue(let path, _, _, _, _) = r, fails.withLock({ $0.contains(path) }) {
            throw DaemonError(code: .invalidArgument, message: "cannot open source")
        }
        if r.method == "status" { return MockTransport.status("unlocked") }
        if r.method == "lock" { return MockTransport.defaultResult(.lock) }
        return MockTransport.defaultResult(r)
    }
}

@MainActor
private func makeQueueVM(_ daemon: EnqueueDaemon, scopes: SecurityScopeRegistry) -> (VaultViewModel, MockTransport) {
    let t = MockTransport { try daemon.handle($0) }
    let vm = VaultViewModel(transport: t, sessionStore: MockSessionStore(),
                            preferences: AppPreferences(defaults: freshDefaults()), sourceScopes: scopes)
    return (vm, t)
}

@MainActor
@Suite("Durable source scopes")
struct DurableSourceScopeTests {
    private func tempFile(_ name: String = "source.bin") throws -> URL {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ssync-scope-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let url = dir.appendingPathComponent(name)
        try Data([1, 2, 3]).write(to: url)
        return url
    }

    @Test func plainFileURLsAreBalancedOutsideASandbox() throws {
        let url = try tempFile()
        defer { try? FileManager.default.removeItem(at: url.deletingLastPathComponent()) }
        let scopes = SecurityScopeRegistry()
        let retained = scopes.retain(url)
        #expect(retained?.path == url.path)
        #expect(scopes.retain(URL(string: "https://s.example/file")!) == nil)
        // Foundation reports every file URL as accessible outside a sandbox; each grant still gets one stop.
        #expect(scopes.retainedPaths == [url.path])
        scopes.release(retained?.lease)
        #expect(scopes.retainedPaths.isEmpty)
        _ = scopes.retain(url)
        scopes.releaseAll()
        #expect(scopes.retainedPaths.isEmpty)
    }

    @Test func grantedScopesAreBalancedAndReleasedOnce() throws {
        let a = try tempFile("a.bin"), b = try tempFile("b.bin")
        defer {
            try? FileManager.default.removeItem(at: a.deletingLastPathComponent())
            try? FileManager.default.removeItem(at: b.deletingLastPathComponent())
        }
        let probe = ScopeProbe(granted: [a.path, b.path])
        let scopes = probe.registry
        let retainedA = scopes.retain(a)
        let retainedB = scopes.retain(b)
        #expect(retainedA?.path == a.path)
        #expect(retainedB?.path == b.path)
        #expect(scopes.retain(URL(string: "https://s.example/file")!) == nil)
        #expect(Set(scopes.retainedPaths) == Set([a.path, b.path]))
        #expect(probe.starts.withLock { $0 } == [a.path, b.path], "a non-file URL never asks for access")
        scopes.release(retainedA?.lease)
        #expect(scopes.retainedPaths == [b.path])
        #expect(probe.stops.withLock { $0 } == [a.path])
        scopes.release(retainedA?.lease)
        #expect(probe.stops.withLock { $0 } == [a.path], "an already-released lease is ignored")
        scopes.releaseAll()
        scopes.releaseAll()
        #expect(probe.stops.withLock { $0 } == [a.path, b.path], "every stop matches one start")
    }

    @Test func twoPicksOfOneFileHoldTwoScopes() throws {
        let url = try tempFile()
        defer { try? FileManager.default.removeItem(at: url.deletingLastPathComponent()) }
        let probe = ScopeProbe(granted: [url.path])
        let scopes = probe.registry
        let first = scopes.retain(url)
        _ = scopes.retain(url)
        #expect(scopes.retainedPaths == [url.path, url.path])
        scopes.release(first?.lease)
        #expect(scopes.retainedPaths == [url.path])
        scopes.releaseAll()
        #expect(probe.stops.withLock { $0 }.count == 2)
    }

    @Test func failedEnqueueReleasesOnlyItsOwnScope() async throws {
        let ok = try tempFile("ok.bin"), bad = try tempFile("bad.bin")
        defer {
            try? FileManager.default.removeItem(at: ok.deletingLastPathComponent())
            try? FileManager.default.removeItem(at: bad.deletingLastPathComponent())
        }
        let daemon = EnqueueDaemon()
        daemon.fail(bad.path)
        let probe = ScopeProbe(granted: [ok.path, bad.path])
        let (vm, t) = makeQueueVM(daemon, scopes: probe.registry)
        await vm.start()
        await vm.queueDurableFiles([ok, bad], parentID: VaultNode.rootID)
        #expect(Array(t.methods.suffix(2)) == ["transfer_enqueue", "transfer_enqueue"])
        #expect(t.requests.suffix(2).contains(.transferEnqueue(localPath: ok.path, parentID: VaultNode.rootID, name: "ok.bin", mime: nil, conflictPolicy: .keepBoth)))
        #expect(t.requests.suffix(2).contains(.transferEnqueue(localPath: bad.path, parentID: VaultNode.rootID, name: "bad.bin", mime: nil, conflictPolicy: .keepBoth)))
        #expect(vm.sourceScopes.retainedPaths == [ok.path], "the rejected pick keeps no scope")
        #expect(probe.stops.withLock { $0 } == [bad.path])
        #expect(vm.errorMessages.count == 1)

        await vm.lockNow()
        #expect(vm.sourceScopes.retainedPaths.isEmpty)
        #expect(probe.stops.withLock { $0 } == [bad.path, ok.path], "lock releases what is left")
    }

    @Test func nonFileSourcesAreSkippedAndLockedQueueingHoldsNothing() async throws {
        let url = try tempFile()
        defer { try? FileManager.default.removeItem(at: url.deletingLastPathComponent()) }
        let probe = ScopeProbe(granted: [url.path])
        let daemon = EnqueueDaemon()
        let (locked, lockedTransport) = makeQueueVM(daemon, scopes: probe.registry)
        await locked.queueDurableFiles([url], parentID: VaultNode.rootID)
        #expect(lockedTransport.requests.isEmpty)
        #expect(probe.starts.withLock { $0 }.isEmpty, "a locked vault never asks for access")
        await locked.start()
        await locked.queueDurableFiles([URL(string: "https://s.example/file")!], parentID: VaultNode.rootID)
        #expect(lockedTransport.methods == ["status"])
        #expect(probe.starts.withLock { $0 }.isEmpty)
    }

    @Test func replacementHoldsTheNewSourceUntilLock() async throws {
        let replacement = try tempFile("again.bin")
        defer { try? FileManager.default.removeItem(at: replacement.deletingLastPathComponent()) }
        let probe = ScopeProbe(granted: [replacement.path])
        let daemon = EnqueueDaemon()
        let (vm, t) = makeQueueVM(daemon, scopes: probe.registry)
        await vm.start()
        let job = DurableTransferJob(id: 9, state: .failed, parentID: "p", name: "old.bin", size: 1, bytesDone: 0,
                                     nodeID: nil, error: nil)
        await vm.replaceDurableSource(replacement, for: job)
        #expect(t.requests == [
            .status, .transferEnqueue(localPath: replacement.path, parentID: "p", name: "old.bin", mime: nil, conflictPolicy: .keepBoth),
            .transferRemove(jobID: 9),
        ])
        #expect(vm.sourceScopes.retainedPaths == [replacement.path])
        await vm.lockNow()
        #expect(probe.stops.withLock { $0 } == [replacement.path])
    }
}

@Suite("Schedule draft and policy block")
struct DurableScheduleDraftTests {
    @Test func draftRoundTripsConfirmedWindowsAndTextEdits() {
        var draft = ScheduleDraft(windows: [TransferWindow(startMinute: 1380, endMinute: 60)])
        #expect(draft.rows.map(\.start) == ["23:00"])
        #expect(draft.rows.map(\.end) == ["01:00"])
        #expect(draft.canApply)
        #expect(draft.windows == [TransferWindow(startMinute: 1380, endMinute: 60)])
        draft.rows[0].end = "23:00"
        #expect(draft.windows == nil, "equal endpoints are not a window")
        #expect(!draft.canApply)
        draft.rows[0].end = "24:00"
        #expect(draft.windows?.first == TransferWindow(startMinute: 1380, endMinute: 1440), "24:00 is a valid end")
        draft.rows[0].start = "24:00"
        #expect(draft.windows == nil, "24:00 is never a start")
        draft.rows[0].start = "9:00"
        #expect(draft.windows == nil, "the contract wants two-digit hours")
    }

    @Test func emptyDraftMeansAllDayAndRowsAreCapped() {
        var draft = ScheduleDraft()
        #expect(draft.rows.isEmpty && draft.canApply && draft.windows?.isEmpty == true)
        #expect(ScheduleDraft.summary(draft.windows ?? []) == "All day")
        for _ in 0..<(TransferWindow.maximumCount + 2) { draft.addRow() }
        #expect(draft.rows.count == TransferWindow.maximumCount)
        #expect(!draft.canAddRow)
        #expect(draft.windows?.count == TransferWindow.maximumCount)
        let removed = draft.rows[3].id
        draft.removeRow(id: removed)
        draft.removeRow(id: removed)
        #expect(draft.rows.count == TransferWindow.maximumCount - 1)
        #expect(draft.canAddRow)
    }

    @Test func summaryCountsWindows() {
        #expect(ScheduleDraft.summary([TransferWindow(startMinute: 0, endMinute: 1440)]) == "1 UTC window")
        #expect(ScheduleDraft.summary([
            TransferWindow(startMinute: 0, endMinute: 60), TransferWindow(startMinute: 120, endMinute: 180),
        ]) == "2 UTC windows")
    }

    @Test(arguments: [
        (helper: nil, paused: true, wifi: false, NetworkClass.wifi, "Queue paused"),
        (helper: "schedule", paused: false, wifi: false, NetworkClass.offline, "No network connection"),
        (helper: "schedule", paused: false, wifi: true, NetworkClass.cellular, "Waiting for Wi-Fi or Ethernet"),
        (helper: "schedule", paused: false, wifi: true, NetworkClass.unknown, "Waiting for Wi-Fi or Ethernet"),
        (helper: "schedule", paused: false, wifi: true, NetworkClass.lan, "Outside the allowed UTC schedule"),
        (helper: "schedule", paused: false, wifi: false, NetworkClass.wifi, "Outside the allowed UTC schedule"),
        (helper: "paused", paused: false, wifi: false, NetworkClass.wifi, "Queue paused"),
        (helper: "network", paused: false, wifi: false, NetworkClass.wifi, "Waiting for an allowed network"),
        (helper: nil, paused: false, wifi: false, NetworkClass.wifi, nil),
        (helper: "other", paused: false, wifi: false, NetworkClass.wifi, nil),
    ])
    func blockMessageNamesLocalReasonsFirst(helper: String?, paused: Bool, wifi: Bool, network: NetworkClass, expected: String?) {
        #expect(DurablePolicyBlock.message(helperBlock: helper, paused: paused, wifiLANOnly: wifi, network: network) == expected)
    }
}
