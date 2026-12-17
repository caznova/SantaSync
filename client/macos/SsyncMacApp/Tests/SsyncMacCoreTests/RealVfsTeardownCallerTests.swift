import Foundation
import Testing

@testable import SsyncMacCore

/// Exercises the shipping `VaultViewModel.lockNow` and `DaemonClient.lockAndShutdown`
/// against a real daemon, fresh owned NFS mount, and real server upload-slot contention.
/// Run with macos/scripts/test-vfs-teardown-callers-real.py (three isolated scenarios).
/// The runner records real 429s, verifies retry floors and reads both files with a fresh helper.
@Suite(.enabled(if: ProcessInfo.processInfo.environment["SSYNC_VFS_CALLER_E2E"] == "1"
    && ProcessInfo.processInfo.environment["SSYNC_MAC_DAEMON"] != nil))
struct RealVfsTeardownCallerTests {
    @Test @MainActor func shippingLockAndTerminationRetryAfterCooldown() async throws {
        let env = ProcessInfo.processInfo.environment
        let serverURL = try #require(env["SSYNC_VFS_SERVER_URL"])
        let mountPath = try #require(env["SSYNC_VFS_MOUNT_PATH"])
        let statePath = try #require(env["SSYNC_VFS_STATE_DIR"])
        let stateDir = URL(fileURLWithPath: statePath)
        let mountURL = URL(fileURLWithPath: mountPath)
        let scenario = try #require(env["SSYNC_VFS_SCENARIO"])
        let control = URL(fileURLWithPath: try #require(env["SSYNC_VFS_CONTROL"]))
        func signal(_ name: String) throws {
            try Data().write(to: control.appendingPathComponent(name))
        }
        func waitFor(_ name: String) async throws {
            let deadline = ContinuousClock.now.advanced(by: .seconds(20))
            while !FileManager.default.fileExists(atPath: control.appendingPathComponent(name).path) {
                guard ContinuousClock.now < deadline else {
                    throw DaemonError(code: .internal, message: "Runner did not signal \(name)")
                }
                try await Task.sleep(for: .milliseconds(20))
            }
        }

        let client = DaemonClient(stateDirectory: stateDir)
        let suite = "vfs-caller-e2e-\(UUID().uuidString)"
        let prefs = AppPreferences(defaults: UserDefaults(suiteName: suite)!)
        prefs.mountPath = mountPath
        let vm = VaultViewModel(transport: client, sessionStore: MockSessionStore(), preferences: prefs)
        // Never stop a stage-owning helper on assertion/error; the runner retains failure evidence.

        try await client.start()
        _ = try await client.initVault(
            url: serverURL,
            token: env["SSYNC_VFS_SERVER_TOKEN"] ?? "",
            deviceName: "caller-e2e",
            password: "caller-test-password"
        )

        await vm.start()
        #expect(vm.vaultState == .unlocked, "init_vault created the synthetic test vault")
        await vm.mount()
        try #require(vm.isMounted)
        try signal("mounted")
        try await waitFor("contended") // server slot held before any synthetic write
        let payload = Data(repeating: 0x77, count: 2048)
        try payload.write(to: mountURL.appendingPathComponent("staged_nobusy.bin"))
        try payload.write(to: mountURL.appendingPathComponent("staged_busy.bin"))
        try await Task.sleep(for: .milliseconds(200))

        let dirty = try await client.status()
        try #require(dirty.vaultState == .unlocked && dirty.mounted && dirty.pendingUploads == 2)

        if scenario == "termination" {
            // No preceding lock or unmount: this caller itself must handle dirty mounted 429.
            try await client.lockAndShutdown(timeout: 15)
            #expect(!client.isRunning)
            return
        }

        // Explicit unmount may remove the mount while flush remains Busy. This is partial completion,
        // not a completed lock; the same helper must retain both staged files.
        await vm.unmount()
        let partial = try await client.status()
        #expect(!partial.mounted && partial.vaultState == .unlocked && partial.pendingUploads == 2)
        #expect(vm.unmountLeftPendingStage)
        #expect(client.isRunning)
        #expect(vm.status?.serverURL == partial.serverURL)
        #expect(vm.status?.deviceName == partial.deviceName)

        if scenario == "recovery" {
            await vm.lockNow(reason: .screenLocked)
            try #require(vm.screen == .recoveryRequired)
            #expect(vm.recoveryAuthenticationRequired)
            #expect(vm.vaultState == .unlocked && client.isRunning)
            await vm.mount()
            #expect(!vm.isMounted)
            for request in [DaemonRequest.mount(mountPath: mountPath),
                            .readFileRange(id: "synthetic", offset: 0, length: 1)] {
                do {
                    _ = try await vm.transport.send(request)
                    Issue.record("Recovery fence allowed \(request)")
                } catch let error as DaemonError {
                    #expect(error.code == .unauthorized)
                }
            }
            #expect(!(await vm.updateConnection(url: "http://127.0.0.1:1", token: "wrong", deviceName: "wrong")))
            vm.transport.stop()
            #expect(client.isRunning)
            await vm.unlock(secret: "wrong-password", method: .password)
            #expect(vm.screen == .recoveryRequired && vm.recoveryAuthenticationRequired)
            let refused = try await client.status()
            #expect(!refused.mounted && refused.pendingUploads == 2)
            #expect(refused.serverURL == partial.serverURL && refused.deviceName == partial.deviceName)
            await vm.unlock(secret: "caller-test-password", method: .password)
            #expect(vm.screen == .unlocked && !vm.recoveryAuthenticationRequired)
            let recovered = try await client.status()
            #expect(!recovered.mounted && recovered.pendingUploads == 2)
            #expect(client.isRunning)
            try signal("release")
            try await waitFor("released")
        } else {
            try #require(scenario == "lock")
        }

        // Exercise the shipping automatic-lock caller while dirty: it must keep the helper alive,
        // wait past Retry-After, and only publish locked after acknowledgement.
        await vm.lockNow(reason: .screenLocked)
        #expect(client.isRunning)
        #expect(vm.vaultState == .locked)
        #expect(!vm.recoveryAuthenticationRequired)

        // Cleanup only after confirmed lock; dirty termination is tested separately above.
        try await client.lockAndShutdown(timeout: 15)
        #expect(!client.isRunning)
    }
}
