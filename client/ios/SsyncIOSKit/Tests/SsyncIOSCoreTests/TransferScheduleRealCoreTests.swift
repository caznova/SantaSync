#if os(macOS)
import Foundation
import Testing
@testable import SsyncIOSCore

/// Live Core (macOS FFI): the saved UTC windows are validated on the host before Core sees
/// them, re-applied after lock/unlock from the persisted preference, and Core's own wall-clock
/// schedule decision agrees with the host's pure mirror for the same minute.
@Suite("Transfer schedule: live Core re-application")
struct TransferScheduleRealCoreTests {

    @Test func scheduleWindowsAreValidatedReappliedAndMatchCore() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), settings = TestSettings()
            let client = try await RealVaultClient.open(paths: tmp.paths()), vm = VaultViewModel(client: client, preferences: settings.prefs)
            // An all-day window is a valid schedule that never blocks.
            let allDay = VaultTimeWindow(startMinute: 0, endMinute: 1440)
            settings.prefs.transferPolicyWindows = [allDay]
            try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            #expect(vm.policyBlock == nil); #expect(try await client.transferPolicyBlock() == nil)

            // A ten-hour window starting half a day away never contains the current UTC minute.
            let now = try #require(VaultTimeWindow.utcMinute(of: Date()))
            let start = (Int(now) + 720) % 1440, end = (start + 600) % 1440
            let away = VaultTimeWindow(startMinute: UInt16(start), endMinute: UInt16(end))
            try #require(away.isValid && !away.contains(now))
            settings.prefs.transferPolicyWindows = [away]
            await vm.transferPolicyDidChange()
            #expect(vm.policyBlock == .schedule); #expect(try await client.transferPolicyBlock() == .schedule)
            // Host mirror parity with Core's decision for the same wall-clock minute.
            #expect(VaultTransferPolicy(windows: [away]).block(network: .unknown, utcMinute: now) == .schedule)

            // Invalid windows never reach Core: refused on the host, the previous policy stays in force.
            let invalid = VaultTimeWindow(startMinute: 1440, endMinute: 1)
            await #expect(throws: SsyncClientError.invalidArgument) { try await client.setTransferPolicy(VaultTransferPolicy(windows: [invalid])) }
            #expect(try await client.transferPolicyBlock() == .schedule)
            settings.prefs.transferPolicyWindows = [invalid] // Bounded preference write: ignored.
            #expect(settings.prefs.transferPolicyWindows == [away])

            // Lock resets Core's policy; the host re-applies the saved windows before the session opens.
            vm.lock(); await vm.waitForClose(); #expect(vm.policyBlock == nil)
            let relaunched = AppPreferences(defaults: settings.defaults, suiteName: settings.suite)
            #expect(relaunched.transferPolicy.windows == [away])
            try #require(await vm.unlockWithPassword("p"))
            #expect(vm.policyBlock == .schedule); #expect(try await client.transferPolicyBlock() == .schedule)

            // A window that contains now lifts the block; no windows means all day.
            let around = VaultTimeWindow(startMinute: now, endMinute: UInt16((Int(now) + 120) % 1440))
            try #require(around.isValid && around.contains(now))
            // The boundary re-read reports Core's current decision and notifies only on a change.
            var admissions = 0; vm.onAdmissionChanged = { admissions += 1 }
            let lease = try #require(vm.gate.lease), revision = vm.currentPolicyRevision
            await vm.scheduleBoundaryReached(revision: revision, lease: lease) // Still the `away` window: nothing changed.
            #expect(vm.policyBlock == .schedule); #expect(admissions == 0)
            try await client.setTransferPolicy(VaultTransferPolicy(windows: [around])) // The window "opened".
            #expect(vm.policyBlock == .schedule) // Not yet re-read.
            await vm.scheduleBoundaryReached(revision: revision, lease: lease)
            #expect(vm.policyBlock == nil); #expect(admissions == 1); #expect(vm.scheduleRefreshArmed)
            settings.prefs.transferPolicyWindows = [around]; await vm.transferPolicyDidChange()
            #expect(vm.policyBlock == nil); #expect(try await client.transferPolicyBlock() == nil)
            settings.prefs.transferPolicyWindows = []; await vm.transferPolicyDidChange()
            #expect(vm.policyBlock == nil); #expect(try await client.transferPolicyBlock() == nil); #expect(!vm.scheduleRefreshArmed)
            await vm.resetVault(); #expect(!vm.eraseIncomplete)
        }
    }

    /// MF1 against the real Core: a damaged stored schedule must not be re-applied as "no
    /// windows" after relaunch + unlock. Core itself refuses the work until the user decides.
    @Test func corruptPersistedScheduleCannotAdmitWorkThroughCoreAfterRelaunchAndUnlock() async throws {
        try await withFixture(empty: true) { @MainActor fields in
            let tmp = try TempDirectory(), paths = try tmp.paths(), settings = TestSettings()
            let client = try await RealVaultClient.open(paths: paths), vm = VaultViewModel(client: client, preferences: settings.prefs)
            let key = AppPreferences.transferPolicyWindowsKey
            // A restrictive schedule that excludes the current minute.
            let now = try #require(VaultTimeWindow.utcMinute(of: Date()))
            let start = (Int(now) + 720) % 1440
            let away = VaultTimeWindow(startMinute: UInt16(start), endMinute: UInt16((start + 600) % 1440))
            settings.prefs.transferPolicyWindows = [away]
            try #require(await vm.createVault(url: fields[0], token: fields[1], deviceName: "d", password: "p"))
            #expect(try await client.transferPolicyBlock() == .schedule)
            vm.lock(); await vm.waitForClose()

            for corrupted in ["\(start)-\((start + 600) % 1440),bad", 7, true] as [Any] {
                // The stored value is damaged while the app is not running; the next launch audits it.
                settings.defaults.set(corrupted, forKey: key)
                let relaunched = AppPreferences(defaults: settings.defaults, suiteName: settings.suite)
                #expect(relaunched.purgeUnexpectedKeys() == 1)
                #expect(relaunched.transferScheduleNeedsRepair)
                #expect(settings.defaults.persistentDomain(forName: settings.suite)?[key] != nil, "not deleted: deletion would mean all day")
                try #require(await vm.unlockWithPassword("p"))
                #expect(vm.transferScheduleNeedsRepair)
                // Core, not just the host mirror, refuses.
                #expect(vm.policyBlock == .paused); #expect(try await client.transferPolicyBlock() == .paused)
                vm.lock(); await vm.waitForClose()
            }

            try #require(await vm.unlockWithPassword("p"))
            let transfers = TransferManager(vault: vm, storagePaths: paths), root = VaultNode.rootID
            vm.onAdmissionChanged = { [weak transfers] in transfers?.resumePolicyBlocked() }
            let picked = tmp.url.appendingPathComponent("picked"); try FileManager.default.createDirectory(at: picked, withIntermediateDirectories: false)
            let file = picked.appendingPathComponent("corrupt-schedule.bin"), bytes = Data("corrupt-schedule-canary".utf8)
            try bytes.write(to: file)
            try await transfers.beginUpload(parentID: root, specs: [.init(sourceURL: file, name: "corrupt-schedule.bin", size: UInt64(bytes.count))])
            await transfers.drainWorker()
            let paused = try #require(transfers.rows.first)
            #expect(paused.status == .paused); #expect(paused.errorMessage == VaultPolicyBlock.paused.message)
            let job = try #require(transfers.durableJobID(for: paused.id))
            #expect(try await client.transferList(offset: 0, limit: 10).first?.state == .queued)
            await #expect(throws: SsyncClientError.policyBlocked) {
                try await client.transferRun(job: job, source: DataByteSource(data: bytes), progress: nil, cancel: VaultCancellationToken())
            }
            #expect(try await client.lookupExactChildren(parentId: root, name: "corrupt-schedule.bin").isEmpty)
            // Neither a clock/foreground reconciliation nor a connectivity change admits it.
            await vm.reconcileTransferSchedule(); await vm.reportNetworkClass(.wifi); await transfers.drainWorker()
            #expect(try await client.transferPolicyBlock() == .paused)
            #expect(try await client.lookupExactChildren(parentId: root, name: "corrupt-schedule.bin").isEmpty)
            // An invalid replacement is refused and changes nothing.
            settings.prefs.transferPolicyWindows = [VaultTimeWindow(startMinute: 1440, endMinute: 1)]
            await vm.transferPolicyDidChange()
            #expect(vm.transferScheduleNeedsRepair); #expect(try await client.transferPolicyBlock() == .paused)
            // A valid replacement restores a real schedule: still blocked, now by the schedule.
            settings.prefs.transferPolicyWindows = [away]
            await vm.transferPolicyDidChange()
            #expect(!vm.transferScheduleNeedsRepair); #expect(try await client.transferPolicyBlock() == .schedule)
            #expect(try await client.lookupExactChildren(parentId: root, name: "corrupt-schedule.bin").isEmpty)
            // The explicit clear is the user's decision to allow all day: the kept row uploads.
            settings.prefs.transferPolicyWindows = []
            await vm.transferPolicyDidChange()
            #expect(vm.policyBlock == nil); #expect(try await client.transferPolicyBlock() == nil)
            try await eventually { transfers.rows.first?.status == .finished }
            #expect(try await client.lookupExactChildren(parentId: root, name: "corrupt-schedule.bin").count == 1)
            await vm.resetVault(); #expect(!vm.eraseIncomplete)
        }
    }
}
#endif
