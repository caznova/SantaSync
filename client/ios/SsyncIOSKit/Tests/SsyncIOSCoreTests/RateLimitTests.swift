import Foundation
import Testing
import SsyncBindings
import SsyncIOSFake
@testable import SsyncIOSCore

@Suite("Typed request rate limits", .serialized)
@MainActor struct RateLimitTests {
    @Test func admissionScopeMatchesCoreDestinationCanonicalization() throws {
        let same = try ServerAddress.admissionScope("HTTPS://EXAMPLE.test:00443/root")
        let withVersion = try ServerAddress.admissionScope("https://example.test/root/v1")
        #expect(same == withVersion)
        #expect(try ServerAddress.admissionScope("https://example.test") == ServerAddress.admissionScope("https://example.test:443/"))
        #expect(try ServerAddress.admissionScope("http://example.test") != ServerAddress.admissionScope("https://example.test"))
        #expect(try ServerAddress.admissionScope("https://example.test:444") != ServerAddress.admissionScope("https://example.test"))
        #expect(try ServerAddress.admissionScope("https://example.test/deploy") != ServerAddress.admissionScope("https://example.test"))
    }
    @Test func mappingPreservesOptionalHintAndDistinctCategory() {
        for hint: TimeInterval? in [nil, 0, 1, 1.25, 86400] {
            let rate = SsyncClientError(SsyncBindings.SsyncError.RateLimited(retryAfter: hint))
            #expect(rate == .rateLimited(retryAfter: hint))
            #expect(rate != .uploadBusy(retryAfter: hint))
            #expect(rate != .protocolError)
            #expect(rate.localizationKey == "error.rateLimited")
            #expect(!rate.message.contains("automatically"))
            if let hint { #expect(rate.message.contains(String(hint))) }
        }
        #expect(SsyncClientError(.UploadBusy(retryAfter: 2)) == .uploadBusy(retryAfter: 2))
        #expect(SsyncClientError(.Protocol("rate_limited secret")) == .protocolError)
        #expect(SsyncClientError.allCases.contains(.rateLimited(retryAfter: nil)))
    }

    @Test(arguments: [Optional<TimeInterval>.none, 0, 60, Double(UInt64.max)])
    func refusedAuthenticationStaysClosedAndRepeatedTapDoesNotRetry(hint: TimeInterval?) async throws {
        let client = FakeVaultClient(), settings = TestSettings()
        _ = try await client.createVault(url: "https://example.test", token: "test", deviceName: "test", password: "password")
        try await client.lock()
        let vm = VaultViewModel(client: client, preferences: settings.prefs)
        await vm.setup()
        client.nextError = .rateLimited(retryAfter: hint)
        #expect(await !vm.unlockWithPassword("password"))
        await vm.waitForClose()
        #expect(vm.screen == .unlock)
        #expect(vm.gate.lease == nil)
        #expect(!vm.isBusy)
        #expect(!vm.isReadOnlySession)
        #expect(vm.currentError == SsyncClientError.rateLimited(retryAfter: hint).message)
        // Without the caller floor this second attempt succeeds (one-shot fake error).
        #expect(await !vm.unlockWithPassword("password"))
        #expect(await client.state() == .locked)
        if hint == nil || hint == 0 {
            try await Task.sleep(for: .milliseconds(1100))
            #expect(await vm.unlockWithPassword("password"))
            vm.lock(); await vm.waitForClose()
        }
    }

    @Test func setupAuthenticationSharesCanonicalCooldownAcrossOperationsAndLock() async throws {
        let client = FakeVaultClient(seedSamples: false), settings = TestSettings()
        let vm = VaultViewModel(client: client, preferences: settings.prefs)
        await vm.setup()
        client.nextError = .rateLimited(retryAfter: 60)
        #expect(await !vm.joinVault(url: "https://EXAMPLE.test:443", token: "tok-a", deviceName: "dev", password: "password"))
        await vm.waitForClose()
        #expect(client.authenticationRequests.count == 1)

        // Core-equivalent root slash/default port and Join/Create operation changes share the same fence.
        #expect(await !vm.joinVault(url: "https://example.test/", token: "tok-a", deviceName: "dev", password: "password"))
        #expect(await !vm.createVault(url: "https://example.test:00443/v1", token: "tok-a", deviceName: "dev", password: "password"))
        #expect(client.authenticationRequests.count == 1)

        vm.lock(); await vm.waitForClose()
        #expect(await !vm.createVault(url: "https://example.test", token: "tok-a", deviceName: "dev", password: "password"))
        #expect(client.authenticationRequests.count == 1)

        // Repeat the fenced Create operation at the exact same endpoint; only the bearer changes.
        // Advancing the request count proves this credential gets a distinct admission scope.
        #expect(await vm.createVault(url: "https://example.test", token: "tok-b", deviceName: "dev", password: "password"))
        #expect(client.authenticationRequests.count == 2)
        vm.lock(); await vm.waitForClose()

        // Same operation on a different destination proves endpoint independence.
        client.nextError = .rateLimited(retryAfter: 1)
        #expect(await !vm.createVault(url: "https://other.example", token: "tok-a", deviceName: "dev", password: "password"))
        #expect(client.authenticationRequests.count == 3)
        vm.lock(); await vm.waitForClose()
    }

    /// Opt-in real-server test. The harness primes the actual server's request bucket;
    /// it records and forwards the server's response, never manufactures a denial.
    @Test func realServerVaultDenialThroughNativeAndShippingCaller() async throws {
        let env = ProcessInfo.processInfo.environment
        guard let url = env["SSYNC_RATE_URL"], let token = env["SSYNC_RATE_TOKEN"] else { return }
        let temp = try TempDirectory(), settings = TestSettings()
        let client = try await RealVaultClient.open(paths: temp.paths())
        do {
            try await client.configure(url: url, token: token, deviceName: "rate-native")
            Issue.record("Expected real GET /v1/vault rate denial")
        } catch let error as SsyncClientError {
            #expect(error == .rateLimited(retryAfter: 1))
        }
        #expect(await client.state() == .notConfigured)
        let vm = VaultViewModel(client: client, preferences: settings.prefs)
        await vm.setup()
        #expect(await !vm.joinVault(url: url, token: token, deviceName: "rate-app", password: "synthetic-password"))
        await vm.waitForClose()
        // Alias spelling and operation switch must not escape the real server's one-second floor.
        #expect(await !vm.joinVault(url: url + "/", token: token, deviceName: "rate-app", password: "synthetic-password"))
        #expect(await !vm.createVault(url: url, token: token, deviceName: "rate-app", password: "synthetic-password"))
        await vm.waitForClose()
        #expect(vm.screen == .setup)
        #expect(vm.gate.lease == nil)
        #expect(!vm.isBusy)
        #expect(!vm.isReadOnlySession)
        #expect(vm.currentError == SsyncClientError.rateLimited(retryAfter: 1).message)
        #expect(await !vm.joinVault(url: url, token: token, deviceName: "rate-app", password: "synthetic-password"))
        try await Task.sleep(for: .milliseconds(1200))
        #expect(await client.state() == .notConfigured)
        #expect(vm.gate.lease == nil)
        print("RATE_LIMIT_NATIVE_AND_CALLER_PASS hint=1 sessionClosed=true manualTapSuppressed=true")
    }
}
