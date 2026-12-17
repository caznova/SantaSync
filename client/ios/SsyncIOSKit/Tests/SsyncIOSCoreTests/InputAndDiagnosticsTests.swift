import Foundation
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

/// Count credential-bearing calls at the transport boundary (not scheme/parser invocations).
private final class EndpointRequests: FakeVaultClient, @unchecked Sendable {
    let requests = TestValue<[String]>([])
    override func probeServer(url: String, token: String) async throws -> ServerInfo {
        requests.update { $0.append("probe") }; return try await super.probeServer(url: url, token: token)
    }
    override func createVault(url: String, token: String, deviceName: String, password: String) async throws -> SecretBytes {
        requests.update { $0.append("create") }; return try await super.createVault(url: url, token: token, deviceName: deviceName, password: password)
    }
    override func joinVault(url: String, token: String, deviceName: String, password: String) async throws {
        requests.update { $0.append("join") }; try await super.joinVault(url: url, token: token, deviceName: deviceName, password: password)
    }
    override func updateConnection(url: String, token: String, deviceName: String) async throws {
        requests.update { $0.append("update") }; try await super.updateConnection(url: url, token: token, deviceName: deviceName)
    }
}

private final class ReserveObservation: FakeVaultClient, @unchecked Sendable {
    let reserves = TestValue<[UInt64]>([])
    override func setSpaceReserve(bytes: UInt64) async throws {
        reserves.update { $0.append(bytes) }; try await super.setSpaceReserve(bytes: bytes)
    }
}

@Suite @MainActor struct InputAndDiagnosticsTests {
    @Test(arguments: ["secret@host", "user:secret@host", "host#secret", "host?secret", "host/a%2Fb", "host/%2e",
                      "host/a//b", "host//", "host/a/", "host/./b", "host/a/../b", "host:", "host:0", "host:-1", "host:65536", "[::1]:x"])
    func invalidDestinationNeverSendsCredentials(_ suffix: String) async throws {
        let raw = "https://" + suffix, token = "credential-canary"
        let fake = EndpointRequests(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        #expect(throws: SsyncClientError.invalidServer) { try ServerAddress.normalize(raw) }
        #expect(await vault.probeServer(url: raw, token: token) == nil)
        #expect(vault.currentError == SsyncClientError.invalidServer.message); #expect(!vault.isOffline)
        #expect(await !vault.createVault(url: raw, token: token, deviceName: "d", password: "p")); await vault.waitForClose()
        #expect(vault.currentError == SsyncClientError.invalidServer.message)
        #expect(await !vault.joinVault(url: raw, token: token, deviceName: "d", password: "p")); await vault.waitForClose()
        #expect(vault.currentError == SsyncClientError.invalidServer.message); #expect(fake.requests.value.isEmpty)
        try #require(await vault.createVault(url: "https://valid.test", token: token, deviceName: "d", password: "p"))
        #expect(await !vault.updateConnection(url: raw, token: token, deviceName: "d")); #expect(fake.requests.value == ["create"])
        #expect(vault.errorMessages.last == SsyncClientError.invalidServer.message)
        #expect(vault.errorMessages.allSatisfy { !$0.contains(raw) && !$0.contains(token) })
    }

    @Test func everyClientErrorHasAStableLocalizationKey() {
        let expected: [SsyncClientError: String] = [
            .notConfigured: "notConfigured", .locked: "locked", .wrongPassword: "wrongPassword", .network: "network",
            .unauthorized: "unauthorized", .protocolError: "protocol", .notFound: "notFound", .invalidArgument: "invalidInput",
            .corrupt: "corrupt", .noSpace: "noSpace", .io: "io", .cancelled: "cancelled", .alreadyInitialized: "alreadyInitialized",
            .conflict: "conflict", .readOnly: "readOnly", .policyBlocked: "policyBlocked", .uploadBusy(retryAfter: nil): "uploadBusy",
            .rateLimited(retryAfter: nil): "rateLimited",
            .invalidName: "invalidName", .nameExists: "nameExists", .invalidServer: "invalidServer",
            .plainHTTP: "plainHTTP", .unsupportedMedia: "unsupported", .budgetExceeded: "budgetExceeded",
            .contentHashMismatch: "contentHashMismatch", .destinationInsideVault: "destinationInsideVault", .cycleDetected: "cycleDetected",
            .exportDestinationChanged: "exportDestinationChanged", .crossVolumeExportUnsupported: "crossVolumeExportUnsupported",
            .ambiguousExportPublication: "ambiguousExportPublication", .exportFolderOnly: "exportFolderOnly",
            .missingFile: "missingFile", .hashUnavailable: "hashUnavailable", .internalError: "internal",
        ]
        #expect(Set(expected.keys) == Set(SsyncClientError.allCases))
        for (error, suffix) in expected { #expect(error.localizationKey == "error." + suffix) }
    }

    @Test func confidentialModelsAndConvertedErrorsHaveNoDiagnosticChildren() async throws {
        let file = "filename-canary", path = "path-canary", token = "token-canary", key = "key-canary"
        let url = URL(fileURLWithPath: "/\(path)/\(file)"), bytes = Data(key.utf8)
        let node = VaultNode(id: token, parentID: key, name: file, displayName: path, kind: .file)
        let values: [Any] = [node, UploadCandidate(relativePath: url.path, kind: .file, size: 3, mtimeMs: 0, contentHash: bytes),
            UploadConflict(index: 2, relativePath: path, conflictKind: .sameName, existingNode: node, likelyIdentical: false),
            UploadRequest(parentID: token, name: file, mime: path, size: 3, thumb: bytes),
            NodeSourceInfo(id: token, parentID: key, name: file, kind: .file, mtimeMs: 0, seq: 0, contentHash: bytes, mime: path),
            TransferItem(name: file, direction: .upload, errorMessage: path, nodeID: token),
            TransferManager.UploadUploadSpec(sourceURL: url, name: file, mime: key, size: 3)]
        func checkDiagnosticSurfaces(_ value: Any) {
            var dumped = ""; dump(value, to: &dumped)
            let diagnostics = [String(describing: value), String(reflecting: value), "nested: \([value])", dumped]
            #expect(Mirror(reflecting: value).children.isEmpty)
            for line in diagnostics { for marker in [file, path, token, key] { #expect(!line.contains(marker)) } }
        }
        values.forEach(checkDiagnosticSurfaces)
        let fake = FakeVaultClient(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: token, deviceName: "d", password: key))
        let browser = VaultBrowserViewModel(vault: vault), transfers = TransferManager(vault: vault)
        _ = try await fake.createFolder(parentId: VaultNode.rootID, name: file)
        let other = try await fake.getNode(id: "sample-docs")
        #expect(await !browser.renameNode(other, to: file)); #expect(browser.lastError == SsyncClientError.nameExists.message)
        do { _ = try await fake.renameNode(id: other.id, newName: file); Issue.record("Rename should collide") }
        catch { checkDiagnosticSurfaces(error); #expect(error.localizedDescription == SsyncClientError.nameExists.message) }
        let temp = try TempDirectory(), missing = temp.url.appendingPathComponent(path).appendingPathComponent(file)
        do { _ = try FileHandleByteSource(url: missing); Issue.record("Expected provider I/O failure") }
        catch { checkDiagnosticSurfaces(error); #expect(error.localizedDescription == SsyncClientError.io.message) }
        try await transfers.beginUpload(parentID: VaultNode.rootID, specs: [.init(sourceURL: missing, name: token, size: 4)])
        await transfers.drainWorker(); #expect(transfers.items.first?.status == .failed)
        #expect(transfers.lastError == SsyncClientError.io.message); #expect(transfers.items.first?.errorMessage == SsyncClientError.io.message)
        let providerError = NSError(domain: key, code: 1, userInfo: [NSLocalizedDescriptionKey: missing.path, NSFilePathErrorKey: path])
        #expect(SsyncClientError.safeMessage(providerError) == SsyncClientError.io.message)
    }

    @Test func malformedDefaultsAreRepairedBeforeConversionAndArbitraryKeysPurged() async throws {
        for invalid: Any in [-1, "22", true, 4.0, 4.5, Int.max, ["invalid"]] as [Any] {
            let settings = TestSettings(), fake = ReserveObservation(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
            settings.defaults.set(invalid, forKey: "spaceReserveBytes"); settings.defaults.set(invalid, forKey: "autoLockSeconds")
            let stray = [UUID().uuidString, "feature.experimental.opaque", "unexpected-path-canary"]
            for key in stray { settings.defaults.set("sensitive", forKey: key) }
            settings.prefs.sortDescending = true
            await vault.setup(); try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
            #expect(fake.reserves.value == [512 << 20]); #expect(settings.prefs.autoLockSeconds == 900)
            let domain = try #require(settings.defaults.persistentDomain(forName: settings.suite))
            #expect(domain["spaceReserveBytes"] as? Int == 512 << 20); #expect(domain["autoLockSeconds"] as? Int == 900)
            #expect(Set(domain.keys).isSubset(of: AppPreferences.allowedKeys)); #expect(settings.prefs.sortDescending)
        }
    }

    @Test func purgeRepairsEveryAllowedKeyOnlyInTheOwnedPersistentDomain() throws {
        let owned = TestSettings(), foreign = TestSettings(), marker = "private-value-canary"
        foreign.defaults.set(marker, forKey: "other-app-option")
        owned.defaults.addSuite(named: foreign.suite)
        defer { owned.defaults.removeSuite(named: foreign.suite) }
        for key in AppPreferences.allowedKeys { owned.defaults.set(marker, forKey: key) }
        #expect(owned.prefs.purgeUnexpectedKeys() == AppPreferences.allowedKeys.count)
        #expect(owned.defaults.synchronize())
        let disk = try #require(UserDefaults(suiteName: owned.suite)?.persistentDomain(forName: owned.suite))
        #expect(!disk.values.contains { ($0 as? String) == marker })
        #expect(owned.prefs.viewMode == "list"); #expect(owned.prefs.sortKeyValue == .name)
        #expect(owned.prefs.pendingErase); #expect(owned.prefs.lockedMark); #expect(!owned.prefs.biometricEnabled)
        #expect(owned.prefs.purgeUnexpectedKeys() == 0)
        #expect(foreign.defaults.string(forKey: "other-app-option") == marker)
        #expect(disk["other-app-option"] == nil)
    }

    @Test func purgePreservesQualifiedSecurityKeysFromBothSchemas() throws {
        let settings = TestSettings(), suffix = String(repeating: "a", count: 64)
        for schema in ["", "v2."] {
            let deny = "sessionDeny." + schema + suffix, generation = "sessionEnrollmentGeneration." + schema + suffix
            let ticket = UUID().uuidString
            settings.defaults.set(ticket, forKey: generation); settings.defaults.set("malformed", forKey: deny)
            settings.defaults.set(true, forKey: deny + "X")
            #expect(settings.prefs.purgeUnexpectedKeys() == 2)
            let domain = try #require(settings.defaults.persistentDomain(forName: settings.suite))
            #expect(domain[deny] as? Bool == true); #expect(domain[generation] as? String == ticket)
            #expect(domain[deny + "X"] == nil)
        }
    }

    @Test func malformedSecuritySwitchesCannotDisableLockOrGrantConsent() {
        let settings = TestSettings(), p = settings.prefs
        settings.defaults.set(0, forKey: "lockOnBackground"); settings.defaults.set(1, forKey: "biometricEnabled")
        settings.defaults.set("false", forKey: "lockedMark"); settings.defaults.set([0], forKey: "wifiOnlyPins")
        #expect(p.lockOnBackground); #expect(!p.biometricEnabled); #expect(p.lockedMark); #expect(p.wifiOnlyPins)
    }

    @Test(arguments: [SsyncClientError.network, .unauthorized, .corrupt, .noSpace], [false, true])
    func onlyNetworkIsOfflineAndIntegrityNeverErases(_ error: SsyncClientError, stats: Bool) async throws {
        let fake = FakeVaultClient(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let lease = try vault.gate.acquire(); try await eventually { vault.serverStats != nil }
        fake.nextError = error
        if stats { await vault.refreshServerStats() } else { await vault.syncNow() }
        #expect(vault.isOffline == (error == .network)); #expect(vault.currentError == error.message); #expect((vault.serverStats == nil) == stats)
        #expect(vault.gate.lease === lease); #expect(await fake.state() == .unlocked); #expect(fake.content(for: "sample-notes") != nil)
    }
}
