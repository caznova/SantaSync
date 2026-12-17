import Foundation
import Synchronization
import Testing

@testable import SsyncMacCore

/// Unshimmed: the real `ssync-mac-daemon` binary against Core's in-process test server.
/// Runs only when `SSYNC_E2E_SERVER` ("url token") and `SSYNC_MAC_DAEMON` are set (see scripts/e2e-swift.sh).
@Suite(.enabled(if: ProcessInfo.processInfo.environment["SSYNC_E2E_SERVER"] != nil
    && ProcessInfo.processInfo.environment["SSYNC_MAC_DAEMON"] != nil))
struct RealDaemonDurableTests {
    @Test func durableQueueFocusPolicyAndTypedPolicyBlocked() async throws {
        let env = ProcessInfo.processInfo.environment
        let server = try #require(env["SSYNC_E2E_SERVER"])
        let parts = server.split(separator: " ").map(String.init)
        try #require(parts.count == 2)
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ssync-e2e-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let client = DaemonClient(stateDirectory: dir.appendingPathComponent("state"))
        let events = Mutex<[DaemonEvent]>([])
        client.setEventHandler { event in events.withLock { $0.append(event) } }
        defer {
            client.stop()
            try? FileManager.default.removeItem(at: dir)
        }
        try await client.start()
        _ = try await client.initVault(url: parts[0], token: parts[1], deviceName: "e2e", password: "secure-test-password")
        let folder = try await client.createFolder(parentID: "", name: "Q")
        let file = dir.appendingPathComponent("a.bin")
        try Data(repeating: 7, count: 5000).write(to: file)

        _ = try await client.setActiveFolder(folder.id)
        #expect(try await client.activeFolder().folderID == folder.id)
        _ = try await client.setActiveFolder(nil)
        #expect(try await client.activeFolder().folderID == nil)
        let job = try await client.transferEnqueue(localPath: file.path, parentID: folder.id, name: "a.bin")
        #expect(job.state == .queued)
        _ = try await client.transferCancel(jobID: job.id)
        #expect(try await client.transferList().jobs.first?.state == .cancelled)
        _ = try await client.transferResume(jobID: job.id)
        #expect(try await client.transferList().jobs.first?.state == .queued)

        _ = try await client.setTransferPolicy(paused: true, wifiLanOnly: false, windows: [])
        #expect(try await client.transferPolicyBlock().block == "paused")
        do { _ = try await client.transferRunQueue(); Issue.record("expected policy_blocked") } catch let e as DaemonError {
            #expect(e.code == .policyBlocked)
            #expect(UserMessages.describe(e).contains("transfer settings"))
        }
        _ = try await client.setTransferPolicy(paused: false, wifiLanOnly: true, windows: [TransferWindow(startMinute: 0, endMinute: 1440)])
        _ = try await client.setNetworkClass(.cellular)
        #expect(try await client.transferPolicyBlock().block == "network")
        _ = try await client.setNetworkClass(.wifi)
        #expect(try await client.transferPolicyBlock().block == nil)

        let run = try await client.transferRunQueue()
        #expect(run.jobs.first { $0.id == job.id }?.state == .done)
        let updates = events.withLock { $0 }
        #expect(updates.contains {
            guard case .durableTransfersChanged(let list) = $0 else { return false }
            return list.jobs.contains { $0.id == job.id && $0.state == .done }
        })
        #expect(updates.contains {
            guard case .durableTransferProgress(let progress) = $0 else { return false }
            return progress.bytesDone == 5000 && progress.bytesTotal == 5000
        })
        let items = try await client.listChildren(parentID: folder.id, sort: .name, descending: false, offset: 0, limit: 100)
        #expect(items.items.map(\.name) == ["a.bin"])
        // Rename through the version-aware Core lane via the same daemon.
        let renamed = try await client.renameNode(id: items.items[0].id, newName: "b.bin")
        #expect(renamed.name == "b.bin")
        try await exerciseAutomaticScheduler(client, source: file, parentID: folder.id)
    }

    @MainActor
    private func exerciseAutomaticScheduler(_ client: DaemonClient, source: URL, parentID: String) async throws {
        let preferences = AppPreferences(defaults: freshDefaults())
        preferences.autoMount = false
        preferences.rememberWithTouchID = false
        let vm = VaultViewModel(transport: client, sessionStore: MockSessionStore(), preferences: preferences)
        await vm.start()
        await vm.queueDurableFiles([source], parentID: parentID)
        let queued = try #require(try await client.transferList().jobs.first { $0.state == .queued })
        // Exclude the current UTC minute with a 30-minute margin on both sides.
        let minute = Int(Date().timeIntervalSince1970 / 60) % 1440
        let closed = TransferWindow(startMinute: UInt16((minute + 30) % 1440),
                                    endMinute: UInt16((minute + 1410) % 1440))
        #expect(await vm.updateDurablePolicy(paused: false, wifiLANOnly: false, windows: [closed]))
        await vm.setAutomaticDurableQueue(true)
        #expect(vm.durablePolicyBlock == "schedule")
        #expect(try await client.transferList().jobs.first { $0.id == queued.id }?.state == .queued)

        await vm.lockNow()
        #expect(vm.durableJobs.isEmpty && !vm.automaticallyRunDurableQueue)
        await vm.unlock(secret: "secure-test-password", method: .password)
        #expect(!vm.automaticallyRunDurableQueue)
        #expect(try await client.transferPolicyBlock().block == "schedule")
        await vm.setAutomaticDurableQueue(true)
        #expect(await vm.updateDurablePolicy(paused: false, wifiLANOnly: false, windows: []))
        await vm.tickDurableQueue()
        #expect(try await client.transferList().jobs.first { $0.id == queued.id }?.state == .done)
        #expect(vm.currentError == nil)
    }
}
