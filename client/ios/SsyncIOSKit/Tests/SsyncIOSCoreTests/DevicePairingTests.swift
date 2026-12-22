import Foundation
import Testing
import SsyncBindings
@testable import SsyncIOSCore
@testable import SsyncIOSFake

@Suite @MainActor struct DevicePairingTests {
    private let link = "ssync://pair?u=https%3A%2F%2Fpair.example%3A8787%2Fvaults%2Fwork&c=FAKE-CODE"

    private func setup() async -> (FakeVaultClient, VaultViewModel, TestSettings) {
        let fake = FakeVaultClient(), settings = TestSettings()
        fake.joinablePasswordValue = "p"
        let vm = VaultViewModel(client: fake, preferences: settings.prefs)
        await vm.setup()
        return (fake, vm, settings)
    }
    private func unlocked() async throws -> (FakeVaultClient, VaultViewModel, TestSettings) {
        let all = await setup()
        try #require(await all.1.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        return all
    }

    @Test func parsesOnlyWellFormedLinks() {
        #expect(PairingLink.serverURL(" \(link)\n") == "https://pair.example:8787/vaults/work")
        for bad in ["", "https://pair?u=https%3A%2F%2Fa&c=1", "ssync://other?u=https%3A%2F%2Fa&c=1", "ssync://pair?u=https%3A%2F%2Fa",
                    "ssync://pair?u=https%3A%2F%2Fa&c=", "ssync://pair?u=ftp%3A%2F%2Fa&c=1", "ssync://pair?u=https%3A%2F%2Fa&c=1&x=2"] {
            #expect(PairingLink.serverURL(bad) == nil, "\(bad)")
        }
    }

    @Test func wrongPasswordAndLockKeepTheClaimedToken() async throws {
        let (fake, vm, _) = await setup()
        vm.pairingLink = link
        #expect(await vm.joinWithPairingURI(link, deviceName: "Phone"))
        #expect(vm.pendingPairing?.deviceName == "Phone" && vm.pairingLink == nil && vm.screen == .setup)
        #expect(!(await vm.unlockPairedVault(secret: "wrong", useRecoveryKey: false)))
        await vm.waitForClose()
        #expect(vm.screen == .setup && vm.pendingPairing != nil)
        #expect(await vm.unlockPairedVault(secret: "p", useRecoveryKey: false))
        #expect(vm.screen == .unlocked && vm.pendingPairing == nil)
        #expect(fake.authenticationRequests.filter { $0 == "pair" }.count == 1)
    }

    @Test func recoveryKeyUnlocksAPairedVault() async {
        let (_, vm, _) = await setup()
        #expect(await vm.joinWithPairingURI(link, deviceName: "Phone"))
        #expect(await vm.unlockPairedVault(secret: "FAKE-RECOVERY-KEY-0000-1111-2222-3333", useRecoveryKey: true))
        #expect(vm.screen == .unlocked)
    }

    @Test func spentCodeIsRefusedAndConfiguredVaultCannotPair() async throws {
        let (fake, vm, _) = await setup()
        fake.pairingCode = nil
        #expect(!(await vm.joinWithPairingURI(link, deviceName: "Phone")))
        #expect(vm.currentError == VaultViewModel.pairingRefusedMessage && vm.pendingPairing == nil && !vm.isBusy)
        let (other, open, _) = try await unlocked()
        #expect(!(await open.joinWithPairingURI(link, deviceName: "Phone")))
        #expect(!other.authenticationRequests.contains("pair"))
    }

    @Test func listsAndRevokesDevices() async throws {
        let (fake, vm, _) = try await unlocked()
        await vm.refreshDevices()
        let devices = try #require(vm.devices)
        #expect(devices.map(\.lastSyncAtMs) == [nil, 1_700_000_000_000])
        #expect(devices.map(\.canRevoke) == [false, true])
        await vm.revokeDevice(devices[0])
        #expect(fake.registeredDevices.count == 2)
        await vm.revokeDevice(devices[1])
        #expect(vm.devices?.map(\.id) == ["device-current"] && fake.registeredDevices.count == 1)
        fake.nextError = .notFound
        await vm.refreshDevices()
        #expect(vm.devicesError == SsyncClientError.notFound.message && vm.currentError == nil)
        vm.lock()
        #expect(vm.devices == nil && vm.devicesError == nil)
        await vm.waitForClose()
    }

    @Test func createsPairingCodeAndReadOnlyIsRefused() async throws {
        let (fake, vm, _) = try await unlocked()
        let code = try #require(await vm.createDevicePairing(nameHint: nil, role: "ro"))
        #expect(code.modules.count == code.width * code.width && PairingLink.serverURL(code.uri) != nil)
        fake.isReadOnlyToken = true
        #expect(await vm.createDevicePairing(nameHint: nil, role: "rw") == nil)
        #expect(vm.isReadOnlySession)
    }

    @Test func lastSyncRefreshesAfterSyncAndUnlock() async throws {
        let (_, vm, _) = try await unlocked()
        #expect(vm.lastSyncAtMs == nil)
        await vm.syncNow()
        let synced = try #require(vm.lastSyncAtMs)
        vm.lock()
        #expect(vm.lastSyncAtMs == nil)
        await vm.waitForClose()
        #expect(await vm.unlockWithPassword("p"))
        try await eventually { vm.lastSyncAtMs == synced }
    }

    @Test func quotaDisplayState() async throws {
        let (fake, vm, _) = try await unlocked()
        await vm.refreshServerStats()
        #expect(vm.serverStats?.quota == nil)
        fake.quotaBytes = 200; fake.usedBytes = 50
        await vm.refreshServerStats()
        let quota = try #require(vm.serverStats?.quota)
        #expect(quota.used == 50 && quota.limit == 200 && quota.fraction == 0.25)
        fake.usedBytes = 500
        await vm.refreshServerStats()
        #expect(vm.serverStats?.quota?.fraction == 1)
        fake.quotaBytes = 0; fake.usedBytes = 0
        await vm.refreshServerStats()
        #expect(vm.serverStats?.quota?.fraction == 1)
    }

    @Test func bindingsMapAndSecretsAreRedacted() {
        let device = VaultDevice(SsyncBindings.RegisteredDevice(deviceId: "canary", name: "canary", role: "ro", createdAtMs: 1, lastSyncAtMs: .max, isCurrent: false, revocable: true))
        #expect(device.lastSyncAtMs == .max && device.isReadOnly && device.canRevoke)
        let code = VaultPairingCode(SsyncBindings.QrCodeData(uri: "canary", pairingId: "canary", pairingCode: "canary", expiresAtMs: 1, role: "rw", width: 1, modules: [true], svg: "", terminal: ""))
        let paired = VaultPairedConnection(SsyncBindings.ClaimedDeviceCredentials(serverUrl: "canary", deviceId: "canary", deviceName: "canary", role: "rw", token: "canary", createdAtMs: 1))
        for value in [device, code, paired] as [Any] {
            var dumped = ""; dump(value, to: &dumped)
            #expect(!dumped.contains("canary") && !"\(value)".contains("canary"))
        }
    }
}
