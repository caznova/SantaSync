import Foundation
import Synchronization
import Testing

@testable import SsyncMacCore

/// Runs `DaemonClient` against a small shell script that speaks the NDJSON protocol.
@Suite("DaemonClient process", .serialized)
struct DaemonClientTests {
    final class Box: Sendable {
        let events = Mutex<[DaemonEvent]>([])
        let exits = Mutex<[String]>([])
    }

    /// A fake daemon: records its arguments, answers `status`, `lock` and `shutdown`, emits an event
    /// before every reply, fails `sync_now`, ignores `mount` (never answers) and exits on `shutdown`.
    static let script = #"""
        #!/bin/sh
        dir=""
        lock_attempts=0
        while [ $# -gt 0 ]; do
          if [ "$1" = "--state-dir" ]; then dir="$2"; shift; fi
          shift
        done
        printf '%s\n' "$dir" > "$dir/args.txt"
        while IFS= read -r line; do
          printf '%s\n' "$line" >> "$dir/requests.txt"
          id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
          method=$(printf '%s' "$line" | sed -E 's/.*"method":"([a-z_]+)".*/\1/')
          printf '{"event":"mount_changed","data":{"mounted":false,"mount_path":null}}\n'
          case "$method" in
            status) printf '{"id":%s,"ok":true,"result":{"vault_state":"locked","mounted":false,"mount_path":null,"server_url":"https://s","device_name":"Mac","head_seq":7,"pending_uploads":0,"syncing":false}}\n' "$id"
              if [ -f "$dir/exit-after-status" ]; then exit 0; fi ;;
            lock)
              lock_attempts=$((lock_attempts + 1))
              if [ -f "$dir/busy-lock-always" ] || { [ -f "$dir/busy-lock-once" ] && [ "$lock_attempts" -eq 1 ]; }; then
                printf '{"id":%s,"ok":false,"error":{"code":"upload_busy","message":"busy","retry_after_ms":50}}\n' "$id"
              else
                printf '{"id":%s,"ok":true,"result":{"locked":true}}\n' "$id"
              fi ;;
            sync_now) printf '{"id":%s,"ok":false,"error":{"code":"network","message":"offline"}}\n' "$id" ;;
            mount) : ;;
            shutdown) printf '{"id":%s,"ok":true,"result":{"ok":true}}\n' "$id"; exit 0 ;;
            *) printf '{"id":%s,"ok":false,"error":{"code":"invalid_argument","message":"x"}}\n' "$id" ;;
          esac
        done
        """#

    private func setUp() throws -> (DaemonClient, URL, Box) {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ssync-dc-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let exe = dir.appendingPathComponent("fake-daemon.sh")
        try Data(Self.script.utf8).write(to: exe)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: exe.path)
        let state = dir.appendingPathComponent("state")
        try FileManager.default.createDirectory(at: state, withIntermediateDirectories: true)
        let locator = DaemonLocator(environment: ["SSYNC_MAC_DAEMON": exe.path])
        let client = DaemonClient(locator: locator, stateDirectory: state)
        let box = Box()
        client.setEventHandler { e in box.events.withLock { $0.append(e) } }
        client.setTerminationHandler { m in box.exits.withLock { $0.append(m) } }
        return (client, state, box)
    }

    @Test func requestsResponsesAndEvents() async throws {
        let (client, state, box) = try setUp()
        defer { client.stop() }
        try await client.start()
        #expect(client.isRunning)

        let s = try await client.status()
        #expect(s.vaultState == .locked && s.headSeq == 7)
        #expect(try await client.lock().locked)

        await #expect(throws: DaemonError(code: .network, message: "offline")) { try await client.syncNow() }

        // Concurrent requests are matched by id.
        async let a = client.status()
        async let b = client.lock()
        async let c = client.status()
        let (ra, rb, rc) = try await (a, b, c)
        #expect(ra.headSeq == 7 && rb.locked && rc.headSeq == 7)

        #expect(box.events.withLock { $0.count } >= 6)
        #expect(box.events.withLock { $0.first } == .mountChanged(MountChanged(mounted: false, mountPath: nil)))

        let args = try String(contentsOf: state.appendingPathComponent("args.txt"), encoding: .utf8)
        #expect(args.trimmingCharacters(in: .newlines) == state.path)
        let reqs = try String(contentsOf: state.appendingPathComponent("requests.txt"), encoding: .utf8)
        #expect(reqs.hasPrefix(#"{"id":1,"method":"status","params":{}}"#))
    }

    @Test func lockAndShutdownOnTermination() async throws {
        let (client, state, box) = try setUp()
        try await client.start()
        _ = try await client.status()
        try await client.lockAndShutdown(timeout: 5)
        #expect(!client.isRunning)
        let reqs = try String(contentsOf: state.appendingPathComponent("requests.txt"), encoding: .utf8)
            .split(separator: "\n").map(String.init)
        #expect(reqs.suffix(2).map { $0.contains(#""method":"lock""#) } == [true, false])
        #expect(reqs.last?.contains(#""method":"shutdown""#) == true)
        try await Task.sleep(for: .milliseconds(100))
        #expect(box.exits.withLock { $0.isEmpty }, "a requested shutdown is not reported as a crash")
    }

    @Test func bufferedReplyWinsHelperExitRace() async throws {
        let (client, state, box) = try setUp()
        try Data().write(to: state.appendingPathComponent("exit-after-status"))
        try await client.start()
        let status = try await client.status()
        #expect(status.vaultState == .locked, "stdout's complete reply must be consumed before EOF fails pending requests")
        for _ in 0..<100 where box.exits.withLock({ $0.isEmpty }) { try await Task.sleep(for: .milliseconds(10)) }
        #expect(box.exits.withLock { $0.count } == 1)
        #expect(!client.isRunning)
    }

    @Test func terminationRetriesBusyAfterFloorThenShutsDown() async throws {
        let (client, state, _) = try setUp()
        try Data().write(to: state.appendingPathComponent("busy-lock-once"))
        try await client.start()
        let started = ContinuousClock.now
        try await client.lockAndShutdown(timeout: 2)
        #expect(started.duration(to: .now) >= .milliseconds(50))
        #expect(!client.isRunning)
        let methods = try String(contentsOf: state.appendingPathComponent("requests.txt"), encoding: .utf8)
            .split(separator: "\n").compactMap { line -> String? in
                (try? JSONSerialization.jsonObject(with: Data(line.utf8)) as? [String: Any])?["method"] as? String
            }
        #expect(methods == ["lock", "lock", "shutdown"])
    }

    @Test func terminationBusyWithoutRecoveryLeavesHelperRunning() async throws {
        let (client, state, _) = try setUp()
        try Data().write(to: state.appendingPathComponent("busy-lock-always"))
        try await client.start()
        await #expect(throws: DaemonError(code: .uploadBusy, message: "busy", retryAfterMs: 50)) {
            try await client.lockAndShutdown(timeout: 2)
        }
        #expect(client.isRunning, "unconfirmed staged data requires retaining the helper")
        let requests = try String(contentsOf: state.appendingPathComponent("requests.txt"), encoding: .utf8)
        #expect(requests.contains(#""method":"lock""#))
        #expect(!requests.contains(#""method":"shutdown""#))
        client.stop()
    }

    @Test func pendingRequestFailsWhenHelperDies() async throws {
        let (client, _, box) = try setUp()
        try await client.start()
        let task = Task { try await client.mount(at: "/m") }
        try await Task.sleep(for: .milliseconds(200))
        // Kill the helper from outside (not via stop()) so it counts as unexpected.
        let pid = try #require(client.processIdentifierForTesting)
        kill(pid, SIGKILL)
        await #expect(throws: DaemonError.self) { try await task.value }
        for _ in 0..<100 where box.exits.withLock({ $0.isEmpty }) { try await Task.sleep(for: .milliseconds(10)) }
        #expect(box.exits.withLock { $0.count } == 1)
        #expect(!client.isRunning)
    }

    @Test func missingExecutableReportsConfigurationSpecificRecovery() async throws {
        let temp = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let client = DaemonClient(
            locator: DaemonLocator(
                environment: [:],
                bundleURL: temp.appendingPathComponent("sSync.app"),
                currentDirectory: temp,
                isExecutable: { _ in false }),
            stateDirectory: temp.appendingPathComponent("state"))
        do {
            try await client.start()
            Issue.record("Expected the missing helper to prevent startup")
        } catch let error as DaemonError {
            #expect(error.code == .notFound)
            #expect(error.message.contains("ssync-mac-daemon"))
            #if DEBUG
            #expect(error.message.contains("Set SSYNC_MAC_DAEMON"))
            #else
            #expect(error.message.contains("app bundle"))
            #expect(error.message.contains("Reinstall the app"))
            #expect(!error.message.contains("SSYNC_MAC_DAEMON"))
            #endif
        }
        #expect(!FileManager.default.fileExists(atPath: temp.path))
    }
}
