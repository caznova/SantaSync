import AppKit
import XCTest

/// Fixture-only alternate of `RecoveryUITests` that opens the Vault Browser through Launch Services
/// reopen instead of the menu-bar status item, then drives the same real Storage & Server recovery UI
/// and audit against `recovery-fixture.py`. A pass here is not a pass of the menu-bar path.
final class VisibleWindowRecoveryUITests: XCTestCase {
    private struct Event: Decodable, Equatable {
        let method: String
        let outcome: String

        init(_ method: String, _ outcome: String) {
            self.method = method
            self.outcome = outcome
        }
    }

    private let capabilities = Event("gc_capabilities", "ok")
    private let pending = Event("gc_declare_pending", "pending")
    private let inspection = Event("gc_declare_inspect_mismatch_v1", "review")
    private let recovery = "gc_declare_recover_mismatch_v1"

    @MainActor
    func testVisibleWindowMismatchReviewCancelStaleAndExplicitLocalRecovery() throws {
        continueAfterFailure = false
        let path = try XCTUnwrap(ProcessInfo.processInfo.environment["SSYNC_RECOVERY_UI_ROOT"])
        let header = FileManager.default.temporaryDirectory
            .appendingPathComponent("ssync-recovery-advance-header-\(UUID().uuidString)")
        let contract = try FixtureOwnership.launchContract(kind: .recovery, rootPath: path, gate: header)
        let root = contract.appURL.deletingLastPathComponent()
        let audit = root.appendingPathComponent("recovery-audit.ndjson")
        XCTAssertTrue(FileManager.default.fileExists(atPath: root.appendingPathComponent("recovery-fixture-root").path))
        XCTAssertFalse(FileManager.default.fileExists(atPath: audit.path), "Use a fresh prepared root per run")
        XCTAssertFalse(FileManager.default.fileExists(atPath: header.path))
        addTeardownBlock { try? FileManager.default.removeItem(at: header) }
        let fixture = try launchOwnedFixture(contract)
        let app = fixture.application
        try recordStatusItemDiagnosis(app, fixture: fixture)

        let window = try reopenFixtureBrowser(app, fixture: fixture)
        let storage = window.staticTexts["browser-section-storage"].firstMatch
        XCTAssertTrue(storage.waitForExistence(timeout: 8), window.debugDescription)
        try clickVisible(storage, in: app, fixture: fixture, timeout: 10)
        let inspect = window.buttons["gc-mismatch-inspect"]
        try reveal(inspect, in: window, app: app, fixture: fixture)
        let cancel = app.buttons["gc-mismatch-cancel"]
        let clear = app.buttons["gc-mismatch-clear"]
        let banner = window.staticTexts["The mismatched declaration was cleared on this Mac. Nothing was sent to the server."]

        func events() throws -> [Event] {
            try String(contentsOf: audit, encoding: .utf8).split(separator: "\n").map {
                try JSONDecoder().decode(Event.self, from: Data($0.utf8))
            }
        }
        let startup = XCTNSPredicateExpectation(predicate: NSPredicate { _, _ in
            guard let trace = try? events() else { return false }
            return trace.contains(Event("server_stats", "ok")) && trace.contains(self.pending)
        }, object: nil)
        XCTAssertEqual(XCTWaiter.wait(for: [startup], timeout: 5), .completed)
        let baseline = try events()
        XCTAssertTrue(baseline.contains(capabilities))
        XCTAssertFalse(baseline.contains { $0.outcome == "unexpected" || $0.method == recovery })
        func actions() throws -> [Event] { Array(try events().dropFirst(baseline.count)) }
        var expected: [Event] = []

        func review(currentHeader: String) throws -> String {
            try reveal(inspect, in: window, app: app, fixture: fixture)
            XCTAssertTrue(inspect.isEnabled)
            try clickVisible(inspect, in: app, fixture: fixture)
            XCTAssertTrue(clear.waitForExistence(timeout: 5))
            XCTAssertTrue(clear.isEnabled)
            XCTAssertTrue(app.staticTexts["Clear this mismatched declaration?"].exists)
            for value in ["fixture-scope", "fixture-generation", "fixture-request", "fixture-manifest",
                          "73", "fixture-header-A", currentHeader, "Record fingerprint"] {
                XCTAssertTrue(app.staticTexts[value].firstMatch.exists, "Missing reviewed identity: \(value)")
            }
            let localOnly = app.staticTexts.matching(NSPredicate(
                format: "value CONTAINS %@ OR label CONTAINS %@",
                "does not contact the server", "does not contact the server"))
            XCTAssertTrue(localOnly.firstMatch.exists)
            let fingerprint = app.staticTexts.matching(NSPredicate(
                format: "value MATCHES %@ OR label MATCHES %@", "[0-9a-f]{64}", "[0-9a-f]{64}"))
            XCTAssertEqual(fingerprint.count, 1, "Show the reviewed record fingerprint")
            XCTAssertFalse(app.staticTexts.matching(NSPredicate(
                format: "value MATCHES %@ OR label MATCHES %@", "[0-9a-f]{32}", "[0-9a-f]{32}")).firstMatch.exists,
                           "Never show the fixture's confirmation nonce")
            let fpText = (fingerprint.firstMatch.value as? String).flatMap { $0.isEmpty ? nil : $0 } ?? fingerprint.firstMatch.label
            XCTAssertEqual(fpText.count, 64, "Fingerprint value must be a 64-hex digest")
            return fpText
        }

        let firstFingerprint = try review(currentHeader: "fixture-header-B")
        expected += [capabilities, inspection]
        XCTAssertEqual(try actions(), expected)
        try clickVisible(cancel, in: app, fixture: fixture)
        XCTAssertTrue(clear.waitForNonExistence(timeout: 5))
        XCTAssertTrue(inspect.exists)
        XCTAssertFalse(banner.exists)
        XCTAssertEqual(try actions(), expected, "Cancel must not issue any helper request")

        XCTAssertEqual(try review(currentHeader: "fixture-header-B"), firstFingerprint)
        expected += [capabilities, inspection]
        XCTAssertEqual(try actions(), expected)
        // Change the helper's current header after review, without changing the UI's captured record.
        try Data().write(to: header, options: .atomic)
        try clickVisible(clear, in: app, fixture: fixture)
        XCTAssertTrue(clear.waitForNonExistence(timeout: 5))
        let refresh = window.buttons["gc-pending-refresh"]
        try reveal(refresh, in: window, app: app, fixture: fixture)
        let conflict = window.staticTexts["Local recovery was not confirmed. Refresh Pending State and inspect again before taking any action."]
        XCTAssertTrue(conflict.waitForExistence(timeout: 5))
        XCTAssertFalse(inspect.exists)
        XCTAssertFalse(banner.exists)
        expected += [capabilities, Event(recovery, "stale")]
        XCTAssertEqual(try actions(), expected, "No retry, discard or fallback after a conflict")

        try clickVisible(refresh, in: app, fixture: fixture)
        XCTAssertNotEqual(try review(currentHeader: "fixture-header-C"), firstFingerprint)
        XCTAssertFalse(app.staticTexts["fixture-header-B"].exists)
        expected += [capabilities, pending, capabilities, inspection]
        XCTAssertEqual(try actions(), expected, "Refresh still found the pending snapshot")
        try clickVisible(clear, in: app, fixture: fixture)
        XCTAssertTrue(clear.waitForNonExistence(timeout: 5))
        XCTAssertTrue(banner.waitForExistence(timeout: 5))
        XCTAssertTrue(refresh.waitForNonExistence(timeout: 5))
        XCTAssertFalse(inspect.exists)
        expected += [capabilities, Event(recovery, "cleared"), capabilities, Event("gc_declare_pending", "empty")]
        XCTAssertEqual(try actions(), expected, "Only explicit versioned recovery cleared the local record")
    }

    @MainActor
    private func reveal(_ button: XCUIElement, in window: XCUIElement, app: XCUIApplication, fixture: OwnedFixture) throws {
        XCTAssertTrue(window.waitForExistence(timeout: 5))
        let scroller = window.scrollViews.allElementsBoundByIndex.max { $0.frame.width < $1.frame.width } ?? window
        for _ in 0..<12 {
            if button.waitForExistence(timeout: 1), button.isHittable { return }
            try scrollVisible(scroller, deltaY: -240, in: app, fixture: fixture)
        }
        XCTAssertTrue(button.isHittable, "Could not reveal \(button.identifier)")
    }
}
