import AppKit
import XCTest

/// Fixture-only alternate of `QueueUITests` that enters through reopen and the Vault Browser toolbar.
/// A pass here is not a pass of the menu-bar path.
final class VisibleWindowQueueUITests: XCTestCase {
    @MainActor
    func testVisibleWindowScheduleEditorAndAutomaticAdmissionWithTransfersWindowClosed() throws {
        try exerciseQueue { app, fixture in
            try recordStatusItemDiagnosis(app, fixture: fixture)
            return try showQueue(app, fixture: fixture)
        }
    }

    /// Reopen -> Vault Browser -> its toolbar Transfers button, then close the Vault Browser so the
    /// Transfers window is the only standard window, as after the popover entry in `QueueUITests`.
    /// The app's main menu is not used: on the affected host its items report zero frames.
    @MainActor
    private func showQueue(_ app: XCUIApplication, fixture: OwnedFixture) throws -> XCUIElement {
        let browser = try reopenFixtureBrowser(app, fixture: fixture)
        let toolbarTransfers = browser.toolbars.buttons.matching(NSPredicate(format: "label == %@", "Transfers"))
        XCTAssertTrue(toolbarTransfers.firstMatch.waitForExistence(timeout: 5), browser.debugDescription)
        XCTAssertEqual(toolbarTransfers.count, 1, browser.debugDescription)
        try clickVisible(toolbarTransfers.firstMatch, in: app, fixture: fixture)
        let window = app.windows["transfers"].firstMatch
        XCTAssertTrue(window.waitForExistence(timeout: 5), app.debugDescription)
        try clickVisible(browser.buttons[XCUIIdentifierCloseWindow].firstMatch, in: app, fixture: fixture)
        XCTAssertTrue(browser.waitForNonExistence(timeout: 5), app.debugDescription)
        XCTAssertTrue(window.wait(for: \.isHittable, toEqual: true, timeout: 5), window.debugDescription)
        if !window.buttons["durable-schedule"].exists {
            try clickVisible(window.descendants(matching: .any)["Persistent Queue"].firstMatch, in: app, fixture: fixture)
        }
        XCTAssertTrue(window.buttons["durable-schedule"].waitForExistence(timeout: 5))
        return window
    }
}
