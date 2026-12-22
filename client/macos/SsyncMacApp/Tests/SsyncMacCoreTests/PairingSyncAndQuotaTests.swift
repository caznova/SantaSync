import Foundation
import Synchronization
import Testing

@testable import SsyncMacCore

/// Device pairing/registry, sync folders and quota: NDJSON codec shapes and ViewModel flows.
@MainActor
@Suite("PairingSyncAndQuota")
struct PairingSyncAndQuotaTests {
    private func makeVM(vault: String = "unlocked") -> (VaultViewModel, MockTransport) {
        let t = MockTransport()
        t.setHandler { r in
            if case .status = r { return MockTransport.status(vault) }
            return MockTransport.defaultResult(r)
        }
        let s = MockSessionStore()
        let p = AppPreferences(defaults: freshDefaults())
        let w = MockWorkspace()
        let a = AutoLockController(
            workspaceCenter: NotificationCenter(), distributedCenter: NotificationCenter(),
            appCenter: NotificationCenter(), idleSeconds: { 0 })
        let vm = VaultViewModel(transport: t, sessionStore: s, preferences: p, autoLock: a, workspace: w)
        return (vm, t)
    }

    // MARK: Codec

    @Test func requestEncoding() throws {
        let cases: [(DaemonRequest, String, [(String, Any)])] = [
            (.createDevicePairing(nameHint: "iPhone", role: "ro", ttlSeconds: 900), "create_device_pairing",
                [("name_hint", "iPhone"), ("role", "ro"), ("ttl_seconds", UInt64(900))]),
            (.createDevicePairing(nameHint: nil, role: "rw", ttlSeconds: 300), "create_device_pairing",
                [("role", "rw"), ("ttl_seconds", UInt64(300))]),
            (.joinWithPairingUri(pairingUri: "ssync://pair?u=x&c=y", deviceName: "Mac"), "join_with_pairing_uri",
                [("pairing_uri", "ssync://pair?u=x&c=y"), ("device_name", "Mac")]),
            (.revokeDevice(deviceID: "d9"), "revoke_device", [("device_id", "d9")]),
            (.upsertSyncFolder(
                id: "f1", localPath: "/Users/me/Docs", remotePath: "/Docs", twoWay: true,
                intervalSecs: 900, enabled: true),
                "upsert_sync_folder",
                [
                    ("id", "f1"), ("local_path", "/Users/me/Docs"), ("remote_path", "/Docs"),
                    ("two_way", true), ("interval_secs", UInt64(900)), ("enabled", true),
                ]),
            (.setSyncFolderEnabled(id: "f1", enabled: false), "set_sync_folder_enabled",
                [("id", "f1"), ("enabled", false)]),
            (.runSyncFolder(id: "f1"), "run_sync_folder", [("id", "f1")]),
            (.removeSyncFolder(id: "f1"), "remove_sync_folder", [("id", "f1")]),
        ]
        for (request, method, expected) in cases {
            let line = try NDJSONCodec.encodeRequest(id: 7, request)
            let obj = try JSONSerialization.jsonObject(with: line) as? [String: Any]
            #expect(obj?["method"] as? String == method)
            let params = obj?["params"] as? [String: Any]
            for (key, value) in expected {
                switch value {
                case let v as String: #expect(params?[key] as? String == v)
                case let v as Bool: #expect(params?[key] as? Bool == v)
                case let v as UInt64: #expect((params?[key] as? NSNumber)?.uint64Value == v)
                default: Issue.record("unhandled expectation \(value)")
                }
            }
            if method == "create_device_pairing" && request == .createDevicePairing(nameHint: nil, role: "rw", ttlSeconds: 300) {
                #expect(params?["name_hint"] == nil)
            }
        }
        for request: DaemonRequest in [.listDevices, .listSyncFolders] {
            let line = try NDJSONCodec.encodeRequest(id: 8, request)
            let obj = try JSONSerialization.jsonObject(with: line) as? [String: Any]
            #expect((obj?["params"] as? [String: Any])?.isEmpty == true)
        }
    }

    @Test func modelDecoding() throws {
        let status = try NDJSONCodec.decodeResult(
            DaemonStatus.self,
            from: Data(#"{"vault_state":"unlocked","mounted":true,"head_seq":9,"pending_uploads":0,"syncing":false,"last_sync_at_ms":1700000005000}"#.utf8))
        #expect(status.lastSyncAtMs == 1_700_000_005_000)
        #expect(status.lastSync != nil)

        let stats = try NDJSONCodec.decodeResult(
            ServerStats.self,
            from: Data(#"{"protocol":1,"server_version":"0.9.1","vault_initialized":true,"blob_count":1,"blob_bytes":2,"log_head":3,"log_bytes":4,"quota_bytes":1000,"used_bytes":250,"last_sync_at_ms":1700000005000}"#.utf8))
        #expect(stats.quotaBytes == 1000)
        #expect(stats.usedBytes == 250)
        #expect(stats.quotaUsedFraction == 0.25)

        let qr = try NDJSONCodec.decodeResult(
            DevicePairingQr.self,
            from: Data(#"{"uri":"ssync://pair?u=x&c=y","pairing_id":"p1","pairing_code":"AB12","expires_at_ms":1700000060000,"role":"rw","width":2,"modules":[true,false,false,true]}"#.utf8))
        #expect(qr.width == 2)
        #expect(qr.modules == [true, false, false, true])
        #expect(qr.pairingCode == "AB12")
        #expect(qr.expiresAt != nil)

        let device = try NDJSONCodec.decodeResult(
            PairedDevice.self,
            from: Data(#"{"device_id":"d2","name":"Phone","role":"ro","created_at_ms":null,"last_sync_at_ms":1700000001000,"is_current":false,"revocable":true}"#.utf8))
        #expect(device.lastSyncAtMs == 1_700_000_001_000)
        #expect(device.revocable && !device.isCurrent)
        #expect(device.id == "d2")

        let folder = try NDJSONCodec.decodeResult(
            SyncFolderInfo.self,
            from: Data(#"{"id":"f1","local_path":"/l","remote_path":"/r","two_way":true,"interval_secs":900,"enabled":true,"last_sync_at_ms":1700000002000,"last_status":"ok","last_error":null}"#.utf8))
        #expect(folder.lastSyncAtMs == 1_700_000_002_000)
        #expect(folder.twoWay && folder.enabled)
    }

    // MARK: ViewModel flows

    @Test func devicesFlowCarriesLastSyncAndSendsRevokes() async {
        let (vm, t) = makeVM()
        await vm.refreshStatus()
        await vm.refreshDevices()
        #expect(vm.devices.count == 2)
        #expect(vm.devices[0].lastSyncAtMs == 1_700_000_001_000)
        #expect(vm.devices[0].isCurrent)
        #expect(vm.devices[1].revocable)
        #expect(vm.devices[1].lastSyncAtMs == nil)

        await vm.createDevicePairing(nameHint: "iPhone", role: "ro", ttlSeconds: 900)
        guard case .createDevicePairing(let hint, let role, let ttl) = t.requests.last else {
            Issue.record("expected create_device_pairing, got \(String(describing: t.requests.last))")
            return
        }
        #expect(hint == "iPhone" && role == "ro" && ttl == 900)
        #expect(vm.pairingQR?.modules.count == 4)

        await vm.revokeDevice(vm.devices[1])
        #expect(t.methods.suffix(2) == ["revoke_device", "list_devices"])
        vm.dismissDevicePairing()
        #expect(vm.pairingQR == nil)
    }

    @Test func syncFoldersFlowRoundTripsRegistry() async {
        let (vm, t) = makeVM()
        await vm.refreshStatus()
        await vm.refreshSyncFolders()
        #expect(vm.syncFolders.count == 1)
        #expect(vm.syncFolders[0].lastSyncAtMs == 1_700_000_002_000)
        #expect(vm.syncFolders[0].localPath == "/Users/me/Docs")

        await vm.addSyncFolder(localPath: "/tmp/a", remotePath: "/a", twoWay: false, intervalSecs: 600)
        guard case .upsertSyncFolder(let id, let local, let remote, let twoWay, let interval, let enabled) = t.requests.dropLast().last else {
            Issue.record("expected upsert_sync_folder, got \(String(describing: t.requests.last))")
            return
        }
        #expect(!id.isEmpty && local == "/tmp/a" && remote == "/a" && !twoWay && interval == 600 && enabled)
        #expect(t.methods.suffix(2) == ["upsert_sync_folder", "list_sync_folders"])

        await vm.setSyncFolderEnabled(vm.syncFolders[0], enabled: false)
        guard case .setSyncFolderEnabled(let toggled, let on) = t.requests.dropLast().last else {
            Issue.record("expected set_sync_folder_enabled")
            return
        }
        #expect(toggled == "f1" && !on)

        await vm.runSyncFolder(vm.syncFolders[0])
        #expect(t.methods.suffix(2) == ["run_sync_folder", "list_sync_folders"])

        await vm.removeSyncFolder(vm.syncFolders[0])
        #expect(t.methods.suffix(2) == ["remove_sync_folder", "list_sync_folders"])
    }

    @Test func pairingJoinClaimsThenUnlocks() async {
        let (vm, t) = makeVM(vault: "locked")
        await vm.refreshStatus()
        let ok = await vm.joinVaultViaPairing(
            pairingUri: "ssync://pair?u=https%3A%2F%2Fs.example&c=AB12", deviceName: "Mac", password: "pw")
        #expect(ok)
        #expect(vm.vaultState == .unlocked)
        #expect(t.methods.contains("unlock_password"))
        let joinIndex = try! #require(t.methods.firstIndex(of: "join_with_pairing_uri"))
        let unlockIndex = try! #require(t.methods.firstIndex(of: "unlock_password"))
        #expect(joinIndex < unlockIndex)
    }

    @Test func pairingJoinRejectsGarbageLink() async {
        let (vm, t) = makeVM(vault: "locked")
        await vm.refreshStatus()
        let ok = await vm.joinVaultViaPairing(pairingUri: "https://nope", deviceName: "Mac", password: "pw")
        #expect(!ok)
        #expect(!t.methods.contains("join_with_pairing_uri"))
        #expect(vm.errorMessages.contains { $0.contains("ssync://pair?") })
    }
}
