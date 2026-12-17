import AppKit
import XCTest

final class QueueUITests: XCTestCase {
    @MainActor
    func testScheduleEditorAndAutomaticAdmissionWithTransfersWindowClosed() throws {
        try exerciseQueue { app, fixture in
            try showQueue(app, fixture: fixture)
        }
    }

    /// The status item and its popover are reached under the menu-bar binding (`clickMenuBarItem`):
    /// the fixture owns no standard window there, so the runner neither activates it nor demands it
    /// be frontmost. Each click point is still proven to land in the owned PID's window, and the
    /// Transfers window itself is held to the frontmost rule like every standard window.
    @MainActor
    private func showQueue(_ app: XCUIApplication, fixture: OwnedFixture) throws -> XCUIElement {
        try fixture.requireMenuBar(app)
        let status = app.statusItems["sSync"].firstMatch
        guard status.waitForExistence(timeout: 8), app.statusItems.count == 1 else {
            throw FixtureOwnership.Violation.elementNotVisible
        }
        try clickMenuBarItem(status, in: app, fixture: fixture)
        try clickMenuBarItem(app.buttons["open-transfers"], in: app, fixture: fixture)
        let window = app.windows["transfers"].firstMatch
        try requireVisible(window, in: app, fixture: fixture, timeout: 5)
        if !window.buttons["durable-schedule"].exists {
            try clickVisible(window.descendants(matching: .any)["Persistent Queue"].firstMatch, in: app, fixture: fixture)
        }
        XCTAssertTrue(window.buttons["durable-schedule"].waitForExistence(timeout: 5))
        return window
    }
}

extension XCTestCase {
    @MainActor
    func exerciseQueue(showQueue: (XCUIApplication, OwnedFixture) throws -> XCUIElement) throws {
        continueAfterFailure = false
        let rootPath = try XCTUnwrap(ProcessInfo.processInfo.environment["SSYNC_UI_TEST_ROOT"])
        let allowRun = FileManager.default.temporaryDirectory
            .appendingPathComponent("ssync-queue-allow-run-\(UUID().uuidString)")
        let contract = try FixtureOwnership.launchContract(kind: .queue, rootPath: rootPath, gate: allowRun)
        let root = contract.appURL.deletingLastPathComponent()
        let issued = root.appendingPathComponent("requests.ndjson")
        XCTAssertFalse(FileManager.default.fileExists(atPath: issued.path), "Use a fresh root per run")
        XCTAssertFalse(FileManager.default.fileExists(atPath: allowRun.path))
        addTeardownBlock { try? FileManager.default.removeItem(at: allowRun) }
        let fixture = try launchOwnedFixture(contract)
        let app = fixture.application

        let window = try showQueue(app, fixture)
        try clickVisible(window.buttons["durable-schedule"], in: app, fixture: fixture)
        let add = window.buttons["schedule-add"]
        try clickVisible(add, in: app, fixture: fixture)
        let start = window.textFields["schedule-start-0"]
        let end = window.textFields["schedule-end-0"]
        try replaceScheduleTime(end, with: "09:00", in: app, fixture: fixture)
        let apply = window.buttons["schedule-apply"]
        XCTAssertTrue(apply.waitForExistence(timeout: 5))
        XCTAssertFalse(apply.isEnabled, "equal endpoints must be rejected")
        try replaceScheduleTime(start, with: "23:00", in: app, fixture: fixture)
        try replaceScheduleTime(end, with: "01:00", in: app, fixture: fixture)
        XCTAssertTrue(apply.isEnabled, "midnight wrap must be accepted")
        try clickVisible(apply, in: app, fixture: fixture)
        XCTAssertTrue(window.staticTexts["1 UTC window"].waitForExistence(timeout: 5))

        try clickVisible(window.descendants(matching: .any)["durable-auto"].firstMatch, in: app, fixture: fixture)
        XCTAssertTrue(window.staticTexts["Outside the allowed UTC schedule"].waitForExistence(timeout: 6))
        func requests() -> [String] {
            (try? String(contentsOf: issued, encoding: .utf8))?.components(separatedBy: "\n") ?? []
        }
        XCTAssertTrue(requests().contains { $0.contains("\"start_minute\":1380") && $0.contains("\"end_minute\":60") })
        XCTAssertFalse(requests().contains { $0.contains("transfer_run_queue") })

        try clickVisible(window.buttons["durable-schedule"], in: app, fixture: fixture)
        let remove = window.buttons["schedule-remove-0"]
        try clickVisible(remove, in: app, fixture: fixture)
        try clickVisible(window.buttons["schedule-apply"], in: app, fixture: fixture)
        XCTAssertTrue(window.staticTexts["All day"].waitForExistence(timeout: 5))
        try clickVisible(window.buttons[XCUIIdentifierCloseWindow].firstMatch, in: app, fixture: fixture)
        XCTAssertTrue(window.waitForNonExistence(timeout: 5))
        XCTAssertEqual(app.windows.count, 0, "Every standard window must be closed: \(app.debugDescription)")
        XCTAssertFalse(requests().contains { $0.contains("transfer_run_queue") })
        // The fixture cannot admit a run until the test has confirmed the window is closed.
        try fixture.requireLiveUnique()
        try Data().write(to: allowRun, options: .withoutOverwriting)
        let ran = XCTNSPredicateExpectation(predicate: NSPredicate { _, _ in
            (try? String(contentsOf: issued, encoding: .utf8))?.contains("transfer_run_queue") == true
        }, object: nil)
        XCTAssertEqual(XCTWaiter.wait(for: [ran], timeout: 10), .completed)
        let reopened = try showQueue(app, fixture)
        XCTAssertTrue(reopened.staticTexts["Done"].waitForExistence(timeout: 5))
        XCTAssertFalse(requests().contains { $0.contains("<unexpected>") })
    }
}
