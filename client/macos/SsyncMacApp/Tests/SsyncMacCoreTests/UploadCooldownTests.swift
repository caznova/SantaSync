import Foundation
import Synchronization
import Testing
@testable import SsyncMacCore

@MainActor
struct UploadCooldownTests {
    private nonisolated static let queued = #"{"done":0,"jobs":[{"id":1,"state":"queued","parent_id":"p","name":"a","size":1,"bytes_done":0}]}"#

    private func make() async -> (VaultViewModel, MockTransport) {
        let t = MockTransport { r in
            if r.method == "status" { return MockTransport.status("unlocked") }
            if r.method == "transfer_list" || r.method == "transfer_run_queue" { return Self.queued }
            return MockTransport.defaultResult(r)
        }
        let vm = VaultViewModel(transport: t, sessionStore: MockSessionStore(), preferences: AppPreferences(defaults: freshDefaults()))
        await vm.start()
        return (vm, t)
    }

    @Test func manualAutomaticEventsAndLifecycleRespectExactMonotonicDeadline() async {
        let (vm, t) = await make()
        var now = ContinuousClock.now
        vm.uploadNow = { now }
        vm.handle(.error(.init(code: .uploadBusy, message: "busy", retryAfterMs: 60_000)))
        for ms: UInt64? in [nil, 1, 0] {
            vm.handle(.error(.init(code: .uploadBusy, message: "busy", retryAfterMs: ms)))
        }
        #expect(vm.uploadRetryAfterMs == 60_000)
        await vm.setAutomaticDurableQueue(true)
        for _ in 0..<4 { await vm.runDurableQueue(focus: VaultNode.rootID); await vm.tickDurableQueue() }
        #expect(!t.methods.contains("transfer_run_queue"))
        await vm.lockNow()
        #expect(vm.transfers.isEmpty && vm.durableJobs.isEmpty)
        await vm.unlock(secret: "password", method: .password)
        await vm.setAutomaticDurableQueue(true)
        now = now.advanced(by: .milliseconds(59_999))
        await vm.runDurableQueue(focus: VaultNode.rootID)
        await vm.tickDurableQueue()
        #expect(vm.uploadRetryAfterMs == 1)
        #expect(!t.methods.contains("transfer_run_queue"))
        now = now.advanced(by: .milliseconds(1))
        await vm.runDurableQueue(focus: VaultNode.rootID)
        #expect(vm.uploadRetryAfterMs == 0)
        await vm.tickDurableQueue()
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 2)
    }

    @Test func successCannotEraseNewerConcurrentBusyEventAndAdmissionRechecks() async {
        let (vm, t) = await make()
        let now = ContinuousClock.now
        vm.uploadNow = { now }
        t.state.withLock { $0.beforeReply = { request in
            if request.method == "transfer_run_queue" {
                await vm.handle(.error(.init(code: .uploadBusy, message: "busy", retryAfterMs: 60_000)))
            }
        } }
        await vm.runDurableQueue(focus: VaultNode.rootID)
        #expect(vm.uploadRetryAfterMs == 60_000)
        await vm.runDurableQueue(focus: VaultNode.rootID)
        #expect(t.methods.filter { $0 == "transfer_run_queue" }.count == 1)

        let (other, transport) = await make()
        transport.state.withLock { $0.beforeReply = { request in
            if request.method == "transfer_policy_block" {
                await other.handle(.error(.init(code: .uploadBusy, message: "busy", retryAfterMs: 1000)))
            }
        } }
        await other.runDurableQueue(focus: VaultNode.rootID)
        #expect(!transport.methods.contains("transfer_run_queue"))
    }

    @Test func malformedReplyMessagesRetainValidCappedUploadBusyDelay() throws {
        let cases: [(messageField: String, delay: String, expected: UInt64?)] = [
            ("", "1000", 1000),
            (#""message":null,"#, "10000000000000000000", 3_600_000),
            (#""message":7,"#, "18446744073709551615", 3_600_000),
            ("", "18446744073709551616", nil),
        ]
        for (messageField, delay, expected) in cases {
            let line = "{\"id\":1,\"ok\":false,\"error\":{\"code\":\"upload_busy\",\(messageField)\"retry_after_ms\":\(delay)}}"
            guard case .response(_, .failure(let error)) = try NDJSONCodec.decodeLine(Data(line.utf8)) else {
                Issue.record("expected tolerated upload_busy reply with message field: \(messageField)")
                continue
            }
            #expect(error.code == .uploadBusy)
            #expect(error.message == "")
            #expect(error.retryAfterMs == expected, "delay mismatch for message field: \(messageField)")
        }
    }

    @Test func malformedRateLimitedReplyMessageRetainsValidCooldown() throws {
        let line = #"{"id":1,"ok":false,"error":{"code":"rate_limited","retry_after_ms":1000}}"#
        guard case .response(_, .failure(let error)) = try NDJSONCodec.decodeLine(Data(line.utf8)) else {
            Issue.record("expected tolerant rate_limited reply")
            return
        }
        #expect(error.code == .rateLimited)
        #expect(error.message.isEmpty)
        #expect(error.retryAfterMs == 1000)
    }

    @Test func ipcAndEventDelaysShareUnsignedBoundaryPolicy() throws {
        let cases: [(raw: String, expected: UInt64?)] = [
            ("0", 0),
            ("1000", 1000),
            ("3600000", 3_600_000),
            ("9223372036854775807", 3_600_000),
            ("9223372036854775808", 3_600_000),
            ("10000000000000000000", 3_600_000),
            ("18446744073709551615", 3_600_000),
            ("18446744073709551616", nil),
            ("-1", nil),
            ("1.5", nil),
            ("\"1000\"", nil),
            ("true", nil),
            ("null", nil),
        ]
        for (raw, expected) in cases {
            let payload = "{\"code\":\"upload_busy\",\"message\":\"busy\",\"retry_after_ms\":\(raw)}"
            let event = try NDJSONCodec.decodeEvent(name: "error", data: Data(payload.utf8))
            guard case .error(let eventErr) = event else {
                Issue.record("expected error event for \(raw)"); continue
            }
            #expect(eventErr.retryAfterMs == expected, "event mismatch for \(raw)")
            let line = "{\"id\":1,\"ok\":false,\"error\":\(payload)}"
            guard case .response(_, .failure(let replyErr)) = try NDJSONCodec.decodeLine(Data(line.utf8)) else {
                Issue.record("expected failure reply for \(raw)"); continue
            }
            #expect(replyErr.retryAfterMs == expected, "reply mismatch for \(raw)")
        }
    }

    @Test(arguments: [true, false])
    func legacyBatchStopsAndManualResumeCannotBypass(withDelay: Bool) async throws {
        let (vm, t) = await make()
        var now = ContinuousClock.now
        vm.uploadNow = { now }
        let busy = Mutex(true)
        t.setHandler { r in
            if r.method == "status" { return MockTransport.status("unlocked") }
            if r.method == "upload_file", busy.withLock({ $0 }) {
                throw DaemonError(code: .uploadBusy, message: "busy", retryAfterMs: withDelay ? 60_000 : nil)
            }
            return MockTransport.defaultResult(r)
        }
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let files = ["a", "b", "c"].map { dir.appendingPathComponent($0) }
        for file in files { try Data([1, 2, 3]).write(to: file) }
        await vm.upload(files)
        #expect(t.methods.filter { $0 == "upload_file" }.count == 1)
        #expect(vm.isTransfersPaused)
        guard let failed = vm.transfers.first, case .failed(let message) = failed.status else {
            Issue.record("expected one-shot failure"); return
        }
        #expect(!message.contains("stays queued"))
        #expect(message.contains("Retry this file"))
        await vm.retryTransfer(id: failed.id)
        busy.withLock { $0 = false }
        if withDelay {
            await vm.resumeTransfers()
            #expect(t.methods.filter { $0 == "upload_file" }.count == 1)
            now = now.advanced(by: .seconds(60))
        }
        await vm.resumeTransfers()
        #expect(t.methods.filter { $0 == "upload_file" }.count == 4)
    }
}
