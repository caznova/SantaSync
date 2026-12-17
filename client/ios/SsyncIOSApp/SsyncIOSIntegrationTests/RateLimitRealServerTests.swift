import XCTest
import SsyncBindings
@testable import SsyncIOSCore
@testable import SsyncIOS

final class RateLimitRealServerTests: XCTestCase {
    @MainActor func testRealVaultDenialStaysTypedAndClosed() async throws {
        guard let url = FixtureEnv.string("SSYNC_RATE_URL"),
              let token = FixtureEnv.string("SSYNC_RATE_TOKEN") else {
            throw XCTSkip("Dedicated SSYNC_RATE_URL/TOKEN real-server fixture is not configured")
        }
        try await TestSupport.withRealContainer("rate-limit") { container in
            let client = try XCTUnwrap(container.client as? RealVaultClient)
            do {
                try await client.configure(url: url, token: token, deviceName: "rate-native")
                XCTFail("Expected real GET /v1/vault denial")
            } catch let error as SsyncClientError {
                XCTAssertEqual(error, .rateLimited(retryAfter: 1))
                XCTAssertNotEqual(error, .uploadBusy(retryAfter: 1))
                XCTAssertNotEqual(error, .protocolError)
            }
            let vault = container.vault
            await vault.setup()
            let opened = await vault.joinVault(url: url, token: token, deviceName: "rate-app", password: "synthetic-password")
            XCTAssertFalse(opened)
            await vault.waitForClose()
            XCTAssertEqual(vault.screen, .setup)
            XCTAssertNil(vault.gate.lease)
            XCTAssertFalse(vault.isBusy)
            XCTAssertFalse(vault.isReadOnlySession)
            let message = SsyncClientError.rateLimited(retryAfter: 1).message
            XCTAssertEqual(vault.currentError, message)
            let localized = VaultMessage.localized(message)
            XCTAssertTrue(localized.contains("1.0"))
            XCTAssertNotEqual(localized, VaultMessage.localized(SsyncClientError.internalError.message))
            let tappedAgain = await vault.joinVault(url: url, token: token, deviceName: "rate-app", password: "synthetic-password")
            XCTAssertFalse(tappedAgain)
            try await Task.sleep(for: .milliseconds(1200))
            let state = await client.state()
            XCTAssertEqual(state, .notConfigured)
            XCTAssertNil(vault.gate.lease)
            print("RATE_LIMIT_NATIVE_AND_CALLER_PASS hint=1 sessionClosed=true manualTapSuppressed=true")
        }
    }

    @MainActor func testMappingAndLocalizedHintDistinguishBusyAndProtocol() {
        for hint: TimeInterval? in [nil, 0, 1, 1.25, 86400] {
            let rate = SsyncClientError(SsyncBindings.SsyncError.RateLimited(retryAfter: hint))
            XCTAssertEqual(rate, .rateLimited(retryAfter: hint))
            XCTAssertNotEqual(rate, .uploadBusy(retryAfter: hint))
            XCTAssertNotEqual(rate, .protocolError)
            let localized = VaultMessage.localized(rate.message)
            XCTAssertFalse(localized.contains("automatically"))
            if let hint { XCTAssertTrue(localized.contains(String(hint))) }
            XCTAssertNotEqual(localized, VaultMessage.localized(SsyncClientError.internalError.message))
        }
        XCTAssertEqual(SsyncClientError(.UploadBusy(retryAfter: 2)), .uploadBusy(retryAfter: 2))
        XCTAssertEqual(SsyncClientError(.Protocol("rate_limited secret")), .protocolError)
    }
}
