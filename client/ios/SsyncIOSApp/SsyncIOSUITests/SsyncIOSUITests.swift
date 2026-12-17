import XCTest

/// XCUITests driving the SsyncIOS SwiftUI screens in demo mode (`-uiTestDemo`).
///
/// Demo mode wires `FakeVaultClient` with Thai/English sample content and a constant demo
/// password, so no server is required. Each test launches fresh with `-demoState`:
/// `setup`, `locked`, or `unlocked`.
final class SsyncIOSUITests: XCTestCase {

    private var app: XCUIApplication!

    override func setUp() {
        super.setUp()
        continueAfterFailure = false
        app = XCUIApplication()
    }

    private func launch(_ state: String, _ extra: [String] = [], language: String = "en") {
        app.launchArguments = ["-uiTestDemo", "-demoState", state, "-AppleLanguages", "(\(language))"] + extra
        app.launch()
    }

    private func waitFor(_ element: XCUIElement, timeout: TimeInterval = 5) {
        XCTAssertTrue(element.exists || element.waitForExistence(timeout: timeout), "missing: \(element)")
    }

    private func waitGone(_ element: XCUIElement, timeout: TimeInterval = 5) {
        guard element.exists else { return }
        let exp = XCTNSPredicateExpectation(predicate: NSPredicate(format: "exists == false"), object: element)
        XCTAssertEqual(XCTWaiter().wait(for: [exp], timeout: timeout), .completed, "still present: \(element)")
    }

    private func reveal(_ element: XCUIElement, towardEnd: Bool = true) {
        // Async rows materialize late; require existence before dragging so the scroll
        // passes target a real element instead of racing one that does not exist yet.
        _ = element.waitForExistence(timeout: 5)
        let start = app.coordinate(withNormalizedOffset: CGVector(dx: 0.55, dy: towardEnd ? 0.77 : 0.36))
        let end = app.coordinate(withNormalizedOffset: CGVector(dx: 0.55, dy: towardEnd ? 0.36 : 0.77))
        for _ in 0..<10 {
            if element.exists, element.isHittable { break }
            start.press(forDuration: 0.03, thenDragTo: end, withVelocity: .default, thenHoldForDuration: 0.15)
        }
        XCTAssertTrue(element.isHittable, "Not visible: \(element)")
        // Hittability can become true before the Form's scroll deceleration finishes.
        usleep(300_000)
    }

    private func element(_ id: String) -> XCUIElement { app.descendants(matching: .any)[id].firstMatch }

    /// Bounded UI interaction retries for a settling lazy Form. Use only for demo
    /// previews, checkpoint publication, navigation and opening consent alerts, never
    /// the destructive confirmation action. Every expected outcome is still required.
    private func tapRequiring(_ button: XCUIElement, _ effect: XCUIElement, timeout: TimeInterval = 5) {
        for _ in 0..<3 {
            usleep(300_000)
            XCTAssertTrue(button.isHittable, "Not visible: \(button)")
            button.tap()
            if effect.exists || effect.waitForExistence(timeout: timeout) { return }
        }
        XCTAssertTrue(effect.exists, "missing: \(effect)")
    }

    // MARK: - Setup & Unlock

    func testSetupCreateVaultShowsRecoveryKey() {
        launch("setup")
        waitFor(app.textFields["setup.server"])
        app.textFields["setup.server"].tap()
        app.textFields["setup.server"].typeText("https://demo.ssync.test")
        app.secureTextFields["setup.token"].tap()
        app.secureTextFields["setup.token"].typeText("demo-token")
        app.secureTextFields["setup.password"].tap()
        app.secureTextFields["setup.password"].typeText("demo-pass-1234")
        app.secureTextFields["setup.passwordAgain"].tap()
        app.secureTextFields["setup.passwordAgain"].typeText("demo-pass-1234")
        app.buttons["setup.create"].tap()
        waitFor(app.staticTexts["setup.recovery.text"])
        app.buttons["setup.recovery.ack"].tap()
        waitFor(app.buttons["files.newFolder"])
    }

    func testJoinCheckpointConsentDefaultsOffAndDoesNotCarryOver() {
        launch("setup")
        let mode = app.segmentedControls.firstMatch
        let trust = app.switches["setup.checkpoint.trust"].firstMatch
        waitFor(mode)
        XCTAssertFalse(trust.exists)
        mode.buttons["Join Existing Vault"].tap()
        reveal(trust)
        XCTAssertEqual(trust.value as? String, "0")
        toggleSetting("setup.checkpoint.trust")
        XCTAssertEqual(trust.value as? String, "1")
        reveal(mode, towardEnd: false)
        mode.buttons["Create Vault"].tap()
        XCTAssertFalse(trust.exists)
        mode.buttons["Join Existing Vault"].tap()
        reveal(trust)
        XCTAssertEqual(trust.value as? String, "0")
    }

    func testJoinCheckpointConsentPropagatesToFirstSync() {
        launch("setup")
        let mode = app.segmentedControls.firstMatch
        waitFor(mode)
        mode.buttons["Join Existing Vault"].tap()

        let address = app.textFields["setup.server"]
        reveal(address, towardEnd: false)
        address.tap(); address.typeText("https://demo.ssync.test")
        app.secureTextFields["setup.token"].tap(); app.secureTextFields["setup.token"].typeText("demo-token")
        app.secureTextFields["setup.password"].tap(); app.secureTextFields["setup.password"].typeText("ssync-demo-pass-1234\n")
        app.secureTextFields["setup.passwordAgain"].tap(); app.secureTextFields["setup.passwordAgain"].typeText("ssync-demo-pass-1234\n")

        let trust = app.switches["setup.checkpoint.trust"].firstMatch
        reveal(trust)
        toggleSetting("setup.checkpoint.trust")
        XCTAssertEqual(trust.value as? String, "1")

        let submit = app.buttons["setup.join"]
        reveal(submit)
        submit.tap()

        waitFor(app.buttons["files.newFolder"])
        let list = app.collectionViews.firstMatch.exists ? app.collectionViews.firstMatch : app.tables.firstMatch
        let start = list.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.2))
        let end = list.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.85))
        start.press(forDuration: 0.05, thenDragTo: end)
        let observed = app.staticTexts["debug.firstSyncCheckpointTrust"]
        waitFor(observed)
        let pred = NSPredicate(format: "label == 'true'")
        let exp = expectation(for: pred, evaluatedWith: observed)
        wait(for: [exp], timeout: 10)
    }

    func testUnlockWithPasswordOpensFiles() {
        launch("locked")
        waitFor(app.secureTextFields["unlock.password"])
        app.secureTextFields["unlock.password"].tap()
        app.secureTextFields["unlock.password"].typeText("ssync-demo-pass-1234\n")
        app.buttons["unlock.button"].tap()
        waitFor(app.buttons["files.newFolder"])
    }

    func testWrongPasswordAllowsRetryOnSameRoute() {
        launch("locked")
        let field = app.secureTextFields["unlock.password"]
        waitFor(field)
        field.tap()
        field.typeText("wrong\n")
        app.buttons["unlock.button"].tap()
        waitFor(app.staticTexts["The password or recovery key is incorrect."])
        XCTAssertTrue(field.isHittable)
        field.tap()
        // A failed attempt may leave the secure field populated.
        field.typeText(String(repeating: XCUIKeyboardKey.delete.rawValue, count: 5) + "ssync-demo-pass-1234\n")
        app.buttons["unlock.button"].tap()
        waitFor(app.buttons["files.newFolder"])
    }

    func testBackgroundScrubsUnsubmittedPassword() {
        launch("unlocked")
        app.tabBars.buttons["Settings"].tap()
        toggleSetting("Lock on Background")
        app.buttons["nav.lock"].tap()
        let field = app.secureTextFields["unlock.password"], unlock = app.buttons["unlock.button"]
        waitFor(field); field.tap(); field.typeText("ssync-demo-pass-1234")
        XCTAssertTrue(unlock.isEnabled)
        XCUIDevice.shared.press(.home)
        XCTAssertTrue(app.wait(for: .runningBackground, timeout: 5) || app.state == .runningBackgroundSuspended)
        app.activate()
        XCTAssertTrue(app.wait(for: .runningForeground, timeout: 5))
        waitFor(field)
        XCTAssertFalse(unlock.isEnabled)
        field.tap()
        waitFor(app.keyboards.firstMatch)
        usleep(500_000)
        field.tap()
        usleep(500_000)
        field.typeText("ssync-demo-pass-1234\n"); unlock.tap()
        waitFor(app.buttons["files.newFolder"])
    }

    func testThaiLockedErrorsAndRecoveryConfirmation() {
        launch("locked", language: "th")
        let field = app.secureTextFields["unlock.password"]
        waitFor(field); field.tap(); field.typeText("wrong\n")
        app.buttons["unlock.button"].tap()
        waitFor(app.staticTexts["รหัสผ่านหรือคีย์กู้คืนไม่ถูกต้อง"])
        app.buttons["locked.forgetVault"].tap()
        waitFor(app.staticTexts["ลบตู้นิรภัยออกจากอุปกรณ์นี้หรือไม่?"])
        app.buttons["locked.forgetVault.continue"].firstMatch.tap()
        waitFor(app.staticTexts["ยืนยันการลบตู้นิรภัยออกจากอุปกรณ์นี้หรือไม่? ตู้นิรภัยบนเซิร์ฟเวอร์จะไม่ได้รับผลกระทบ"])
    }

    func testThaiPendingEraseRelaunchIsRetryOnly() {
        launch("locked", ["-uiTestPendingErase"], language: "th")
        let retry = app.buttons["locked.retryErase"]
        waitFor(retry)
        XCTAssertEqual(retry.label, "ลองลบอีกครั้ง")
        waitFor(app.staticTexts["ยังลบตู้นิรภัยในเครื่องไม่สำเร็จ โปรดลองอีกครั้งเพื่อลบตู้นิรภัยนี้ออกจากอุปกรณ์ให้เสร็จสิ้น"])
        XCTAssertFalse(app.buttons["unlock.button"].exists || app.secureTextFields["unlock.password"].exists)
        XCTAssertFalse(app.buttons["setup.create"].exists || app.textFields["setup.server"].exists)
        retry.tap(); waitFor(app.textFields["setup.server"]); waitGone(retry)
    }

    func testThaiTransfersAndPins() {
        launch("unlocked", language: "th")
        tapRequiring(app.buttons["nav.transfers"], app.navigationBars["การถ่ายโอน"])
        XCTAssertEqual(app.buttons["transfers.clear"].label, "ล้างรายการที่เสร็จแล้ว")
        app.buttons["transfers.close"].tap()
        tapRequiring(app.tabBars.buttons["ปักหมุด"], app.navigationBars["รายการที่ปักหมุดไว้ใช้แบบออฟไลน์"])
        XCTAssertEqual(app.buttons["pins.download"].label, "ดาวน์โหลดไฟล์ที่ปักหมุดตอนนี้")
    }

    // MARK: - Files list/grid, breadcrumbs

    func testFilesViewToggleAndBreadcrumbs() {
        launch("unlocked")
        waitFor(app.buttons["files.newFolder"])
        waitFor(app.staticTexts["files.row.รูปภาพ"])
        app.buttons["files.viewToggle"].tap()
        let gridFolder = app.buttons["files.grid.รูปภาพ"]
        waitFor(gridFolder)
        gridFolder.tap()
        waitFor(app.buttons["files.breadcrumb.รูปภาพ"])
        waitFor(app.buttons["files.grid.ทะเล.jpg"])
        app.buttons["files.breadcrumb.root"].tap()
        waitFor(gridFolder)
        app.buttons["files.viewToggle"].tap()
        waitFor(app.staticTexts["files.row.รูปภาพ"])
    }

    // MARK: - New Folder

    func testNewFolderCreatesFolder() {
        launch("unlocked")
        waitFor(app.buttons["files.newFolder"])
        app.buttons["files.newFolder"].tap()
        waitFor(app.textFields["sheet.newFolder.name"])
        app.textFields["sheet.newFolder.name"].tap()
        app.textFields["sheet.newFolder.name"].typeText("UI Test Folder")
        app.buttons["sheet.newFolder.submit"].tap()
        waitFor(app.staticTexts["files.row.UI Test Folder"])
    }

    // MARK: - Rename

    func testRenameNode() {
        launch("unlocked")
        waitFor(app.staticTexts["files.row.รูปภาพ"])
        app.buttons["files.menu.รูปภาพ"].tap()
        app.buttons["files.action.rename"].tap()
        waitFor(app.textFields["sheet.rename.name"])
        app.textFields["sheet.rename.name"].tap()
        app.textFields["sheet.rename.name"].typeText("Renamed Folder")
        app.buttons["sheet.rename.submit"].tap()
        waitFor(app.staticTexts["files.row.Renamed Folder"])
    }

    // MARK: - Move picker

    func testMovePickerMovesFileToFolder() {
        launch("unlocked")
        waitFor(app.buttons["files.menu.งบประมาณ.xlsx"])
        app.buttons["files.menu.งบประมาณ.xlsx"].tap()
        app.buttons["files.action.move"].tap()
        waitFor(app.buttons["sheet.move.confirm"])
        XCTAssertFalse(app.buttons["sheet.move.confirm"].isEnabled, "Already at the source parent")
        app.buttons["sheet.move.row.รูปภาพ"].tap()
        app.buttons["sheet.move.confirm"].tap()
        app.staticTexts["files.row.รูปภาพ"].tap()
        waitFor(app.staticTexts["files.row.งบประมาณ.xlsx"])
    }

    // MARK: - Delete confirmation

    func testDeleteConfirmationDialog() {
        launch("unlocked")
        waitFor(app.staticTexts["files.row.งบประมาณ.xlsx"])
        app.buttons["files.menu.งบประมาณ.xlsx"].tap()
        app.buttons["files.action.delete"].tap()
        waitFor(app.buttons["dialog.delete.confirm"])
        waitFor(app.buttons["dialog.delete.cancel"])
        app.buttons["dialog.delete.cancel"].tap()
        waitFor(app.staticTexts["files.row.งบประมาณ.xlsx"])
    }

    // MARK: - Media Lightbox

    func testLightboxOpensAndCloses() {
        launch("unlocked")
        waitFor(app.staticTexts["files.row.รูปภาพ"])
        app.staticTexts["files.row.รูปภาพ"].tap()   // enter folder
        waitFor(app.staticTexts["files.row.ทะเล.jpg"])
        app.staticTexts["files.row.ทะเล.jpg"].tap()
        waitFor(app.buttons["lightbox.close"])
        app.buttons["lightbox.close"].tap()
        waitFor(app.buttons["files.newFolder"])
    }

    // MARK: - Search

    func testSearchFindsThaiFile() {
        // SHOULD-9: pre-seed the query via launch arg instead of slow Thai typeText.
        launch("unlocked", ["-uiTestSearchQuery", "ทะเล"])
        app.tabBars.buttons["Search"].tap()
        waitFor(app.searchFields.firstMatch)
        waitFor(app.staticTexts["search.row.ทะเล.jpg"], timeout: 10)
    }

    // MARK: - Offline Pins tab

    func testPinsTabShowsPinnedFile() {
        launch("unlocked")
        waitFor(app.buttons["files.menu.งบประมาณ.xlsx"])
        app.buttons["files.menu.งบประมาณ.xlsx"].tap()
        app.buttons["files.action.pin"].tap()
        app.tabBars.buttons["Pins"].tap()
        waitFor(app.buttons["pins.download"])
        waitFor(app.descendants(matching: .any)["pins.row.งบประมาณ.xlsx"].firstMatch)
    }

    // MARK: - Transfers sheet

    func testTransfersSheetOpens() {
        launch("unlocked")
        waitFor(app.buttons["nav.transfers"])
        app.buttons["nav.transfers"].tap()
        waitFor(app.buttons["transfers.close"])
        app.buttons["transfers.close"].tap()
    }

    // MARK: - Storage & Settings

    func testStorageAndSettingsTab() {
        launch("unlocked")
        app.tabBars.buttons["Settings"].tap()
        waitFor(app.buttons["settings.changePassword"])
        XCTAssertTrue(app.staticTexts["settings.storageStats.files"].exists)
        let lastScrub = element("settings.lastScrub")
        reveal(lastScrub)
        XCTAssertEqual(lastScrub.label, "Last scrub")
        XCTAssertEqual(lastScrub.value as? String, "Never")
        XCTAssertFalse(app.staticTexts["Maintenance"].exists)
    }

    // MARK: - Phase 3 transfer schedule (CLIENT_API §7.3): UTC windows, bounded input, persistence

    private var scheduleBanner: XCUIElement {
        app.staticTexts["Transfers wait for the allowed time window. The queue keeps its progress."]
    }

    private func openSchedule(language: String = "en") {
        app.tabBars.buttons[language == "th" ? "ตั้งค่า" : "Settings"].tap()
        waitFor(app.buttons["settings.changePassword"])
        scrollUntilHittable(app.buttons["settings.schedule.add"])
    }

    /// Scrolls the lazy Form down, then back up, until the element is hittable (bounded
    /// attempts). The schedule sits below the Transfers section, whose banner is above it again.
    private func scrollUntilHittable(_ element: XCUIElement) {
        _ = element.waitForExistence(timeout: 5)
        for towardEnd in [true, false] {
            for _ in 0..<8 {
                if element.exists, element.isHittable { usleep(300_000); return }
                let start = app.coordinate(withNormalizedOffset: CGVector(dx: 0.55, dy: towardEnd ? 0.77 : 0.36))
                let end = app.coordinate(withNormalizedOffset: CGVector(dx: 0.55, dy: towardEnd ? 0.36 : 0.77))
                start.press(forDuration: 0.03, thenDragTo: end, withVelocity: .default, thenHoldForDuration: 0.15)
            }
        }
        XCTAssertTrue(element.exists && element.isHittable, "Not visible: \(element)")
    }

    /// Types a UTC clock and submits with Return, which dismisses the keyboard so the Form
    /// can scroll again. A previous draft is deleted first (an empty field reports its
    /// placeholder as its value).
    private func typeClock(_ text: String, into field: XCUIElement) {
        scrollUntilHittable(field)
        field.coordinate(withNormalizedOffset: CGVector(dx: 0.92, dy: 0.5)).tap()
        if let draft = field.value as? String, !draft.isEmpty, draft != field.placeholderValue {
            field.typeText(String(repeating: XCUIKeyboardKey.delete.rawValue, count: draft.count))
        }
        field.typeText(text + "\n")
        // Hardware-keyboard hosts show no software keyboard; a software one should go away.
        if app.keyboards.firstMatch.exists {
            _ = XCTWaiter().wait(for: [XCTNSPredicateExpectation(predicate: NSPredicate(format: "exists == false"), object: app.keyboards.firstMatch)], timeout: 3)
        }
    }

    func testScheduleWindowsEditValidateAndPersistAcrossRelaunch() {
        launch("unlocked") // Fresh preference domain: no schedule.
        openSchedule()
        let add = app.buttons["settings.schedule.add"]
        let start = app.textFields["settings.schedule.start"], end = app.textFields["settings.schedule.end"]
        let row0 = app.staticTexts["settings.schedule.window.0"], row1 = app.staticTexts["settings.schedule.window.1"]
        let invalid = app.staticTexts["settings.schedule.invalid"]
        XCTAssertTrue(app.staticTexts["settings.schedule.now"].label.contains("UTC"))
        XCTAssertTrue(app.staticTexts["settings.schedule.status"].label.contains("allowed all day"), "no windows = all day")
        XCTAssertFalse(add.isEnabled, "Add needs both clocks")
        XCTAssertFalse(row0.exists || scheduleBanner.exists)
        XCTAssertFalse(app.staticTexts["settings.schedule.corrupt"].exists)
        // The accessibility label names the field; the placeholder is only the format.
        XCTAssertEqual(start.label, "Start (UTC)"); XCTAssertEqual(end.label, "End (UTC)")
        XCTAssertEqual(start.placeholderValue, "HH:MM")
        XCTAssertEqual(app.staticTexts["settings.schedule.hint"].label, "HH:MM in UTC. Start: 00:00–23:59. End: 00:00–24:00 (24:00 is the end of the day).")

        // Bounded, validated input: each pair is refused, explained, and stores nothing.
        // `24:00` is an End only: as a Start it is refused.
        for (s, e) in [("9:5", "10:00"), ("25:00", "26:00"), ("03:00", "03:00"), ("03:00", "24:01"), ("0300", "0400"), ("24:00", "01:00")] {
            typeClock(s, into: start); typeClock(e, into: end)
            // The field keeps its name after text was entered.
            XCTAssertEqual(start.label, "Start (UTC)"); XCTAssertEqual(start.value as? String, s)
            XCTAssertEqual(end.label, "End (UTC)"); XCTAssertEqual(end.value as? String, e)
            scrollUntilHittable(add)
            XCTAssertTrue(add.isEnabled, "\(s)-\(e)")
            add.tap(); scrollUntilHittable(invalid)
            XCTAssertEqual(invalid.label, "Enter UTC times as HH:MM. Start is 00:00 to 23:59; End is 00:00 to 24:00. Start and End must differ.")
            XCTAssertFalse(row0.exists, "\(s)-\(e) must not be stored")
        }

        // A window crossing midnight and a plain one, each listed in UTC.
        typeClock("23:00", into: start); typeClock("01:00", into: end)
        scrollUntilHittable(add); add.tap()
        scrollUntilHittable(row0)
        XCTAssertEqual(row0.label, "23:00 – 01:00 UTC")
        XCTAssertFalse(invalid.exists)
        XCTAssertEqual(start.value as? String, start.placeholderValue, "draft cleared after adding")
        typeClock("04:00", into: start); typeClock("06:00", into: end)
        scrollUntilHittable(add); add.tap()
        scrollUntilHittable(row1)
        XCTAssertEqual(row1.label, "04:00 – 06:00 UTC")
        // Each Remove action names its own window.
        XCTAssertEqual(app.buttons["settings.schedule.remove.0"].label, "Remove window 23:00 to 01:00 UTC")
        XCTAssertEqual(app.buttons["settings.schedule.remove.1"].label, "Remove window 04:00 to 06:00 UTC")
        let execution = app.staticTexts["settings.schedule.execution"]
        scrollUntilHittable(execution)
        XCTAssertEqual(execution.label, "Windows only make transfers eligible. Queued transfers can resume while the vault is unlocked, the transfer policy allows them and iOS lets sSync run. iOS does not guarantee when that is.")
        // Core evaluates the policy: the demo client reports the schedule block for any window.
        scrollUntilHittable(scheduleBanner)
        XCTAssertTrue(scheduleBanner.exists)
        // Removing keeps the other window.
        scrollUntilHittable(app.buttons["settings.schedule.remove.1"]); app.buttons["settings.schedule.remove.1"].tap()
        waitGone(row1); scrollUntilHittable(row0); XCTAssertTrue(row0.exists)

        // Relaunch keeps the saved preference, and the open session gets the windows again.
        app.terminate()
        launch("unlocked", ["-uiTestKeepPreferences"])
        openSchedule()
        scrollUntilHittable(row0)
        XCTAssertEqual(row0.label, "23:00 – 01:00 UTC")
        XCTAssertFalse(row1.exists)
        scrollUntilHittable(scheduleBanner)
        XCTAssertTrue(scheduleBanner.exists, "persisted windows were re-applied after unlock")
        scrollUntilHittable(app.buttons["settings.schedule.remove.0"]); app.buttons["settings.schedule.remove.0"].tap()
        waitGone(row0); waitGone(scheduleBanner)
        XCTAssertFalse(app.buttons["settings.schedule.remove.0"].exists)
    }

    func testScheduleThaiLabelsAndValidation() {
        launch("unlocked", language: "th")
        openSchedule(language: "th")
        let add = app.buttons["settings.schedule.add"]
        XCTAssertEqual(add.label, "เพิ่มช่วงเวลา")
        XCTAssertEqual(app.textFields["settings.schedule.start"].label, "เริ่ม (UTC)")
        XCTAssertEqual(app.textFields["settings.schedule.end"].label, "สิ้นสุด (UTC)")
        XCTAssertEqual(app.staticTexts["settings.schedule.hint"].label, "HH:MM ตามเวลา UTC เวลาเริ่ม: 00:00–23:59 เวลาสิ้นสุด: 00:00–24:00 (24:00 คือสิ้นวัน)")
        XCTAssertTrue(app.staticTexts["settings.schedule.status"].label.contains("อนุญาตการถ่ายโอนทั้งวัน"))
        typeClock("12:60", into: app.textFields["settings.schedule.start"]); typeClock("13:00", into: app.textFields["settings.schedule.end"])
        scrollUntilHittable(add); add.tap()
        let invalid = app.staticTexts["settings.schedule.invalid"]
        scrollUntilHittable(invalid)
        XCTAssertEqual(invalid.label, "กรอกเวลา UTC เป็น HH:MM เวลาเริ่มคือ 00:00 ถึง 23:59 เวลาสิ้นสุดคือ 00:00 ถึง 24:00 และเวลาเริ่มกับสิ้นสุดต้องไม่เท่ากัน")
        XCTAssertFalse(app.staticTexts["settings.schedule.window.0"].exists)
        typeClock("00:00", into: app.textFields["settings.schedule.start"]); typeClock("06:00", into: app.textFields["settings.schedule.end"])
        scrollUntilHittable(add); add.tap()
        let row = app.staticTexts["settings.schedule.window.0"]
        scrollUntilHittable(row)
        XCTAssertEqual(row.label, "00:00 – 06:00 UTC")
        XCTAssertEqual(app.buttons["settings.schedule.remove.0"].label, "ลบช่วงเวลา 00:00 ถึง 06:00 UTC")
        let banner = app.staticTexts["การถ่ายโอนรอช่วงเวลาที่อนุญาต คิวเก็บความคืบหน้าไว้"]
        scrollUntilHittable(banner)
        XCTAssertTrue(banner.exists)
        // The execution note promises neither a start nor background execution.
        let execution = app.staticTexts["settings.schedule.execution"]
        scrollUntilHittable(execution)
        XCTAssertEqual(execution.label, "ช่วงเวลาเพียงทำให้การถ่ายโอนมีสิทธิ์ทำงานเท่านั้น การถ่ายโอนในคิวทำต่อได้เมื่อปลดล็อกตู้นิรภัยอยู่ นโยบายการถ่ายโอนอนุญาต และ iOS ให้ sSync ทำงาน โดย iOS ไม่รับประกันว่าจะเป็นเมื่อใด")
    }

    /// A damaged stored schedule fails closed: transfers are blocked and Settings says so, across
    /// a relaunch, until the user explicitly clears the schedule (or adds a window).
    func testScheduleCorruptStorageBlocksUntilExplicitClear() {
        launch("unlocked", ["-uiTestCorruptSchedule"])
        openSchedule()
        let corrupt = app.staticTexts["settings.schedule.corrupt"], clear = app.buttons["settings.schedule.clear"]
        let status = app.staticTexts["settings.schedule.status"]
        let paused = app.staticTexts["Transfers are paused. Resume them in Settings."]
        scrollUntilHittable(corrupt)
        XCTAssertEqual(corrupt.label, "The saved transfer schedule could not be read. Transfers are blocked until you add a window or clear the schedule.")
        XCTAssertEqual(status.label, "Schedule unreadable: transfers are blocked.")
        XCTAssertFalse(app.staticTexts["settings.schedule.window.0"].exists, "no partly trusted window is shown")
        scrollUntilHittable(paused); XCTAssertTrue(paused.exists, "the client was given a blocking policy, not 'all day'")

        // The repair state is persisted, not a one-launch notice.
        app.terminate()
        launch("unlocked", ["-uiTestKeepPreferences"])
        openSchedule()
        scrollUntilHittable(corrupt); XCTAssertTrue(corrupt.exists)
        scrollUntilHittable(paused); XCTAssertTrue(paused.exists)
        scrollUntilHittable(clear)
        XCTAssertEqual(clear.label, "Clear Schedule (Allow All Day)")
        clear.tap()
        waitGone(corrupt); waitGone(clear); waitGone(paused)
        scrollUntilHittable(status)
        XCTAssertTrue(status.label.contains("allowed all day"))

        // The explicit clear is what the next launch reads.
        app.terminate()
        launch("unlocked", ["-uiTestKeepPreferences"])
        openSchedule()
        XCTAssertFalse(corrupt.exists); XCTAssertFalse(paused.exists)
        XCTAssertTrue(app.staticTexts["settings.schedule.status"].label.contains("allowed all day"))
    }

    func testMaintenanceEnglish() { exerciseMaintenance(language: "en") }
    func testMaintenanceThai() { exerciseMaintenance(language: "th") }

    private func exerciseMaintenance(language: String) {
        let thai = language == "th"
        launch("unlocked", ["-uiTestMaintenance"], language: language)
        app.tabBars.buttons[thai ? "ตั้งค่า" : "Settings"].tap()
        let warning = element("settings.scrubWarning")
        reveal(warning)
        XCTAssertTrue(warning.label.contains(thai ? "พบบล็อบเสียหาย" : "Corrupt blobs"))
        XCTAssertTrue(warning.label.contains("2"))
        let trust = app.switches["maintenance.checkpoint.trust"].firstMatch
        reveal(trust)
        XCTAssertEqual(trust.value as? String, "0")
        toggleSetting("maintenance.checkpoint.trust")
        XCTAssertEqual(trust.value as? String, "1")
        let publish = app.buttons["maintenance.checkpoint.publish"]
        reveal(publish)
        XCTAssertEqual(publish.label, thai ? "เผยแพร่จุดตรวจที่เข้ารหัส" : "Publish Encrypted Checkpoint")
        let published = app.staticTexts["maintenance.checkpoint.outcome"]
        tapRequiring(publish, published)
        reveal(published)
        XCTAssertTrue(published.label.contains(thai ? "เผยแพร่จุดตรวจแล้วที่ลำดับ 42" : "Checkpoint published at sequence 42"))

        let preview = app.buttons["maintenance.gc.preview"], declare = app.buttons["maintenance.gc.declare"]
        reveal(declare)
        XCTAssertFalse(declare.isEnabled)
        reveal(preview, towardEnd: false)
        // The declare row only enables once the async GC preview lands; require the
        // live report instead of racing it with scroll drags.
        tapRequiring(preview, element("maintenance.gc.live"))
        reveal(declare)
        XCTAssertTrue(declare.isEnabled)
        let gc = app.alerts[thai ? "ประกาศแผนเก็บกวาดหรือไม่?" : "Declare a GC plan?"]
        tapRequiring(declare, gc)
        waitFor(gc.staticTexts.containing(NSPredicate(format: "label CONTAINS %@", thai ? "บล็อบ 12 รายการ" : "12 live blobs")).firstMatch)
        gc.buttons[thai ? "ยกเลิก" : "Cancel"].tap()
        waitGone(gc)
        XCTAssertFalse(element("maintenance.gc.report").exists)
        tapRequiring(declare, gc); gc.buttons[thai ? "ประกาศแผน" : "Declare Plan"].tap()
        waitGone(gc)
        // Do not scroll the alert's owning row out of the lazy List while its
        // dismissal/async declaration is still settling.
        let report = element("maintenance.gc.report")
        waitFor(report)
        reveal(report)

        let seal = app.buttons["maintenance.sweep.preview"], confirm = app.buttons["maintenance.sweep.confirm"]
        reveal(seal)
        // The confirm row is rendered only after the async sealed preview settles,
        // and may sit below the fold in the lazy List.
        seal.tap()
        reveal(confirm)
        let sweep = app.alerts[thai ? "กวาดข้อมูลบนเซิร์ฟเวอร์หรือไม่?" : "Sweep on the server?"]
        tapRequiring(confirm, sweep)
        let consent = sweep.staticTexts.containing(NSPredicate(format: "label CONTAINS %@", thai ? "พื้นที่ดิสก์ที่คืนจริง" : "Actual disk space freed")).firstMatch
        waitFor(consent)
        XCTAssertTrue(consent.label.contains(thai ? "2 รายการ" : "2 sealed entries"))
        XCTAssertTrue(consent.label.contains(thai ? "ประกาศขนาดรวม" : "declared logical bytes"))
        sweep.buttons[thai ? "ยกเลิก" : "Cancel"].tap()
        waitGone(sweep)
        XCTAssertFalse(app.staticTexts["maintenance.sweep.outcome"].exists)
        tapRequiring(confirm, sweep); sweep.buttons[thai ? "กวาด" : "Sweep"].tap(); waitGone(sweep)
        let outcome = app.staticTexts["maintenance.sweep.outcome"]
        waitGone(confirm)
        // Successful sweep removes the sealed-preview rows; its outcome moves above
        // the old confirmation position. Scroll back, not farther down the list.
        reveal(outcome, towardEnd: false)
        XCTAssertTrue(outcome.label.contains(thai ? "ลบข้อมูลที่พักไว้สำหรับ 2 รายการ" : "Removed staging for 2 entries"))
        // A journaled pending sweep offers a separately confirmed Retry of its saved request.
        let retry = app.buttons["maintenance.sweep.retry"], cancel = app.buttons["maintenance.sweep.cancel"]
        reveal(retry)
        let again = app.alerts[thai ? "ลองกวาดบนเซิร์ฟเวอร์อีกครั้งหรือไม่?" : "Retry this sweep on the server?"]
        tapRequiring(retry, again)
        XCTAssertTrue(again.staticTexts.containing(NSPredicate(format: "label CONTAINS %@", thai ? "ไม่มีการกวาดซ้ำ" : "nothing runs twice")).firstMatch.exists)
        again.buttons[thai ? "ยกเลิก" : "Cancel"].tap(); waitGone(again)
        XCTAssertTrue(retry.exists)
        if thai {
            reveal(cancel); cancel.tap(); waitGone(cancel)
        } else {
            reveal(retry); tapRequiring(retry, again); again.buttons["Sweep"].tap(); waitGone(again)
            waitGone(retry); XCTAssertFalse(cancel.exists)
        }
    }

    func testReadOnlyDisablesWritesButAllowsBrowseSearchAndLocalCancel() {
        launch("unlocked", ["-uiTestReadOnly", "-uiTestSearchQuery", "ทะเล"])
        let banner = element("banner.readOnly")
        waitFor(banner)
        XCTAssertTrue(banner.label.contains("Read-Only Token"))
        for id in ["files.add", "files.newFolder"] {
            let button = app.buttons[id]
            waitFor(button); XCTAssertFalse(button.isEnabled, id)
        }
        let folder = app.staticTexts["files.row.รูปภาพ"]
        waitFor(folder); folder.tap()
        waitFor(app.staticTexts["files.row.ทะเล.jpg"])
        let menu = app.buttons["files.menu.ทะเล.jpg"]
        menu.tap()
        for id in ["files.action.rename", "files.action.move", "files.action.delete"] {
            let button = app.buttons[id]
            waitFor(button); XCTAssertFalse(button.isEnabled, id)
        }
        XCTAssertTrue(app.buttons["files.action.pin"].isEnabled)
        XCTAssertTrue(app.buttons["Export"].isEnabled)
        app.buttons["files.action.open"].tap()
        waitFor(element("lightbox.image")); app.buttons["lightbox.close"].tap()
        app.tabBars.buttons["Search"].tap()
        let result = app.staticTexts["search.row.ทะเล.jpg"]
        waitFor(result); result.tap()
        waitFor(app.staticTexts["files.row.ทะเล.jpg"])
        app.tabBars.buttons["Settings"].tap()
        waitFor(app.buttons["settings.changePassword"])
        XCTAssertFalse(app.buttons["settings.changePassword"].isEnabled)
        let publish = app.buttons["maintenance.checkpoint.publish"]
        reveal(publish); XCTAssertFalse(publish.isEnabled)
        let preview = app.buttons["maintenance.gc.preview"], declare = app.buttons["maintenance.gc.declare"]
        reveal(preview)
        // Do not scroll toward declare while the async GC preview is still settling.
        tapRequiring(preview, element("maintenance.gc.live"))
        reveal(declare); XCTAssertFalse(declare.isEnabled)
        let seal = app.buttons["maintenance.sweep.preview"], confirm = app.buttons["maintenance.sweep.confirm"]
        reveal(seal); seal.tap(); reveal(confirm); XCTAssertFalse(confirm.isEnabled)
        let cancel = app.buttons["maintenance.sweep.cancel"], retry = app.buttons["maintenance.sweep.retry"]
        reveal(cancel); XCTAssertTrue(retry.exists); XCTAssertFalse(retry.isEnabled)
        XCTAssertTrue(cancel.isEnabled); cancel.tap(); waitGone(cancel)
    }

    // MARK: - Change Password sheet

    func testChangePasswordSheet() {
        launch("unlocked")
        app.tabBars.buttons["Settings"].tap()
        waitFor(app.buttons["settings.changePassword"])
        app.buttons["settings.changePassword"].tap()
        waitFor(app.secureTextFields["pw.new"])
        app.buttons["pw.cancel"].tap()
    }

    // MARK: - Lock -> LockedView

    func testLockReturnsToLockedView() {
        launch("unlocked")
        waitFor(app.buttons["nav.lock"])
        app.buttons["nav.lock"].tap()
        waitFor(app.secureTextFields["unlock.password"])
    }

    // MARK: - MUST-2 / SHOULD-6: real decoded image rendering in the lightbox

    func testLightboxRendersRealImage() {
        launch("unlocked")
        waitFor(app.staticTexts["files.row.รูปภาพ"])
        app.staticTexts["files.row.รูปภาพ"].tap()
        waitFor(app.staticTexts["files.row.ทะเล.jpg"])
        app.staticTexts["files.row.ทะเล.jpg"].tap()
        waitFor(app.buttons["lightbox.close"])
        waitFor(app.descendants(matching: .any)["lightbox.image"].firstMatch)
        app.buttons["lightbox.close"].tap()
        waitFor(app.buttons["files.newFolder"])
    }

    // MARK: - SHOULD-6: privacy shield covers content

    func testPrivacyShieldCoversContent() {
        launch("unlocked")
        app.tabBars.buttons["Settings"].tap()
        toggleSetting("Lock on Background")
        app.buttons["settings.changePassword"].tap()
        let modal = app.secureTextFields["pw.new"]
        waitFor(modal)
        XCUIDevice.shared.press(.home)
        XCTAssertTrue(app.wait(for: .runningBackground, timeout: 5) || app.state == .runningBackgroundSuspended)
        // Inspect the system's actual app-switcher card, not a forced in-app overlay.
        let board = XCUIApplication(bundleIdentifier: "com.apple.springboard")
        let start = board.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.995))
        let end = board.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.45))
        start.press(forDuration: 0.05, thenDragTo: end, withVelocity: .slow, thenHoldForDuration: 0.7)
        let card = board.otherElements.matching(NSPredicate(format: "identifier BEGINSWITH 'card:io.acaz.ssync.ios:'")).firstMatch
        waitFor(card)
        let snapshot = card.screenshot()
        let attachment = XCTAttachment(screenshot: snapshot); attachment.name = "Background card"; add(attachment)
        XCTAssertTrue(opaquePrivacyCard(snapshot.image), "Switcher snapshot should contain the black cover, not the password sheet")
        app.activate()
        waitGone(modal)
        let field = app.secureTextFields["unlock.password"]
        let interactive = XCTNSPredicateExpectation(predicate: NSPredicate { _, _ in field.exists && field.isHittable }, object: nil)
        XCTAssertEqual(XCTWaiter.wait(for: [interactive], timeout: 5), .completed)
        XCTAssertFalse(app.buttons["files.newFolder"].exists)
    }

    private func opaquePrivacyCard(_ image: UIImage) -> Bool {
        guard let cg = image.cgImage else { return false }
        // Sample the card interior, excluding its title, corners and central shield glyph.
        var pixels = [UInt8](repeating: 0, count: 100 * 100)
        let rendered = pixels.withUnsafeMutableBytes { storage -> Bool in
            guard let ctx = CGContext(data: storage.baseAddress, width: 100, height: 100, bitsPerComponent: 8,
                                      bytesPerRow: 100, space: CGColorSpaceCreateDeviceGray(), bitmapInfo: 0) else { return false }
            ctx.draw(cg, in: CGRect(x: 0, y: 0, width: 100, height: 100))
            return true
        }
        guard rendered else { return false }
        let samples = (20..<80).flatMap { y in (20..<80).compactMap { x in (40..<60).contains(y) ? nil : pixels[y * 100 + x] } }
        return samples.filter { $0 < 20 }.count > samples.count * 99 / 100
    }

    /// Taps a switch and requires the flipped value with bounded re-taps: the hit can
    /// land while the lazy List is still decelerating from the reveal swipe and silently
    /// no-op the toggle. Require the caller's target value (Wi-Fi pins flips 1 -> 0).
    private func toggleSetting(_ name: String, expected: String = "1") {
        let toggle = app.switches[name].firstMatch
        for _ in 0..<5 where !toggle.isHittable { app.swipeUp() }
        XCTAssertTrue(toggle.isHittable)
        for _ in 0..<3 {
            usleep(300_000)
            if toggle.value as? String == expected { return }
            toggle.switches.firstMatch.exists ? toggle.switches.firstMatch.tap() : toggle.tap()
            let flipped = XCTNSPredicateExpectation(predicate: NSPredicate(format: "value == %@", expected), object: toggle)
            if XCTWaiter().wait(for: [flipped], timeout: 3) == .completed { return }
        }
        XCTFail("toggle \(name) never reached value \(expected)")
    }

    // MARK: - MUST-1 / SHOULD-6: Forget Local Vault double confirmation from the locked screen

    func testForgetVaultDoubleConfirmation() {
        launch("locked")
        waitFor(app.secureTextFields["unlock.password"])
        app.buttons["locked.forgetVault"].tap()
        let proceed = app.buttons["locked.forgetVault.continue"].firstMatch
        waitFor(proceed)
        proceed.tap()
        let confirm = app.buttons["locked.forgetVault.confirm"].firstMatch
        waitFor(confirm)
        confirm.tap()
        waitFor(app.textFields["setup.server"])
    }

    // MARK: - MUST-3 / SHOULD-6: Pins summary, Wi-Fi indicator and Unpin

    func testPinsSummaryWifiAndUnpin() {
        launch("unlocked")
        waitFor(app.buttons["files.menu.งบประมาณ.xlsx"])
        app.buttons["files.menu.งบประมาณ.xlsx"].tap()
        app.buttons["files.action.pin"].tap()
        app.tabBars.buttons["Pins"].tap()
        let row = app.descendants(matching: .any)["pins.row.งบประมาณ.xlsx"].firstMatch
        waitFor(row)
        XCTAssertTrue(app.descendants(matching: .any)["pins.summary"].firstMatch.exists, "pins summary")
        XCTAssertTrue(app.descendants(matching: .any)["pins.wifiOnly"].firstMatch.exists, "Wi-Fi-only badge")
        app.tabBars.buttons["Settings"].tap()
        toggleSetting("Wi-Fi Only Pins", expected: "0")
        app.tabBars.buttons["Pins"].tap()
        waitGone(app.descendants(matching: .any)["pins.wifiOnly"].firstMatch)
        row.swipeLeft()
        waitFor(app.buttons["pins.unpin.งบประมาณ.xlsx"])
        app.buttons["pins.unpin.งบประมาณ.xlsx"].tap()
        let confirm = app.buttons["pins.unpin.confirm"].firstMatch
        waitFor(confirm)
        confirm.tap()
        waitGone(row)
    }

    // MARK: - SHOULD-6: HTTP connection warning alert

    func testHTTPWarningAlert() {
        launch("setup")
        waitFor(app.textFields["setup.server"])
        app.textFields["setup.server"].tap()
        app.textFields["setup.server"].typeText("http://x")
        app.secureTextFields["setup.token"].tap()
        app.secureTextFields["setup.token"].typeText("demo-token\n")
        let probe = app.buttons["setup.probe"]
        XCTAssertTrue(probe.isEnabled && probe.isHittable)
        probe.tap()
        let warning = app.alerts["Unencrypted connection"]
        waitFor(warning)
        warning.buttons["Cancel"].tap()
        waitGone(warning)
        // Cancelling the warning never probes the empty peer or disables joining.
        app.segmentedControls.firstMatch.buttons["Join Existing Vault"].tap()
        reveal(app.buttons["setup.join"])
        XCTAssertTrue(app.buttons["setup.join"].isEnabled)
    }

    func testUploadConflictSheetResolution() throws {
        let folder = try pickerFolder()
        let sheet = app.navigationBars["Duplicate Resolution"]
        func checkText(_ file: String, _ text: String) {
            app.staticTexts["files.row.\(file)"].tap()
            waitFor(app.staticTexts.containing(NSPredicate(format: "label CONTAINS %@", text)).firstMatch)
            app.buttons["lightbox.close"].tap()
        }
        for decision in ["Skip mismatch", "Cancel All", "Keep Both", "Overwrite"] {
            launch("unlocked")
            app.buttons["files.add"].tap(); app.buttons["Upload Files"].tap()
            let notes = app.cells["notes, txt"].firstMatch
            let subfolder = app.cells["Conflicts, Folder"].firstMatch
            if !app.buttons["Conflicts, Actions Menu"].waitForExistence(timeout: 1) {
                if !subfolder.exists { openPickerFolder(folder) }
                waitFor(subfolder); subfolder.tap()
            }
            let source = decision == "Skip mismatch" ? app.cells["Documents"].firstMatch : notes
            waitFor(source); source.tap()
            if app.buttons["Open"].exists { app.buttons["Open"].tap() }
            waitFor(sheet)
            app.buttons["Apply to All"].tap(); app.buttons[decision == "Keep Both" ? decision : "Overwrite"].tap()
            if decision == "Skip mismatch" {
                XCTAssertEqual(app.buttons["conflict.resolution.Documents"].label, "Resolution, Skip")
                XCTAssertFalse(app.buttons["conflict.resolution.Documents"].isEnabled)
            }
            let commit = app.buttons.matching(identifier: decision == "Cancel All" ? decision : "Continue Upload")
            try XCTUnwrap(commit.allElementsBoundByIndex.first(where: \.isHittable)).tap()
            waitGone(sheet)
            if decision == "Keep Both" {
                waitFor(app.staticTexts["files.row.notes (2).txt"])
                checkText("notes (2).txt", "from document picker")
            } else if decision == "Cancel All" { XCTAssertFalse(app.staticTexts["files.row.notes (2).txt"].exists) }
            checkText("notes.txt", decision == "Overwrite" ? "from document picker" : "hello world")
            if decision == "Skip mismatch" {
                app.staticTexts["files.row.Documents"].tap()
                waitFor(app.staticTexts["files.row.README.md"])
            }
        }
    }

    // Also invoked in isolation by sim-test.sh if a run is interrupted after seeding.
    func testCleanupTrackedPhotos() {
        cleanupTrackedPhotos()
    }

    private func cleanupTrackedPhotos() {
        launch("setup", ["-uiTestCleanupPhotos"])
        // Launch does not publish the demo until the exact-ID refetch is empty.
        finishPhotoLaunch(at: app.textFields["setup.server"])
    }

    private func finishPhotoLaunch(at target: XCUIElement) {
        let board = XCUIApplication(bundleIdentifier: "com.apple.springboard")
        let allow = board.buttons["Allow Full Access"].firstMatch
        let delete = board.alerts.buttons["Delete"].firstMatch
        // simctl can grant legacy permission; PhotoKit may ask to upgrade it. Recovery
        // of an interrupted run may then prompt to delete the journalled assets.
        for _ in 0..<3 {
            let ready = XCTNSPredicateExpectation(predicate: NSPredicate { _, _ in
                target.exists || allow.exists || delete.exists
            }, object: nil)
            XCTAssertEqual(XCTWaiter.wait(for: [ready], timeout: 5), .completed)
            if target.exists { return }
            if allow.exists { allow.tap() } else if delete.exists { delete.tap() }
        }
        waitFor(target)
    }

    func testPhotoPickerJPEGAndVideoUpload() {
        addTeardownBlock { self.cleanupTrackedPhotos() }
        launch("unlocked", ["-uiTestSeedPhotos"])
        finishPhotoLaunch(at: app.buttons["files.add"])
        app.buttons["files.add"].tap()
        app.buttons["Upload Photos & Videos"].tap()
        // Match our distinctive capture year, never just the first generic photo/video.
        for prefix in ["Photo,", "Video,"] {
            let asset = app.images.matching(NSPredicate(format: "identifier == 'PXGGridLayout-Info' AND label BEGINSWITH %@ AND (label CONTAINS '2097' OR label CONTAINS '2640')", prefix)).firstMatch
            waitFor(asset)
            asset.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap()
        }
        app.buttons.matching(identifier: "Add").matching(NSPredicate(format: "identifier == 'Add'")).firstMatch.tap()
        let jpeg = app.staticTexts.matching(NSPredicate(format: "identifier BEGINSWITH 'files.row.AuditPhoto' AND (identifier ENDSWITH '.jpg' OR identifier ENDSWITH '.jpeg')")).firstMatch
        let video = app.staticTexts.matching(NSPredicate(format: "identifier BEGINSWITH 'files.row.AuditVideo' AND (identifier ENDSWITH '.mp4' OR identifier ENDSWITH '.mov')")).firstMatch
        waitFor(jpeg); waitFor(video)
        XCTAssertFalse(app.staticTexts["Local storage I/O failed."].exists)
        jpeg.tap()
        waitFor(app.descendants(matching: .any)["lightbox.image"].firstMatch)
        app.buttons["lightbox.close"].tap()
    }

    func testVideoPlaybackCloseAndLock() throws {
        // Exercise the player independently of PhotoKit transcoding and picker import.
        let folder = try pickerFolder()
        launch("unlocked")
        app.tabBars.buttons["Settings"].tap(); toggleSetting("Lock on Background"); app.tabBars.buttons["Files"].tap()
        app.buttons["files.add"].tap(); app.buttons["Upload Files"].tap()
        let clip = app.cells["AuditVideo, mp4"].firstMatch
        if !clip.waitForExistence(timeout: 1) { openPickerFolder(folder) }
        waitFor(clip); clip.tap()
        if app.buttons["Open"].exists { app.buttons["Open"].tap() }
        let video = app.staticTexts["files.row.AuditVideo.mp4"]
        waitFor(video); video.tap()
        let player = app.otherElements["Video"].firstMatch
        func play() {
            waitFor(player)
            player.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap()
            // Inspect decoded video pixels, not a control whose label can change
            // while buffering. The clip alternates pure blue and red once per second.
            var red = false, blue = false
            let frames = XCTNSPredicateExpectation(predicate: NSPredicate { _, _ in
                guard let image = player.screenshot().image.cgImage,
                      let pixel = image.cropping(to: CGRect(x: image.width / 5, y: image.height / 2, width: 1, height: 1)) else { return false }
                var rgba = [UInt8](repeating: 0, count: 4)
                rgba.withUnsafeMutableBytes { bytes in
                    let ctx = CGContext(data: bytes.baseAddress, width: 1, height: 1, bitsPerComponent: 8, bytesPerRow: 4,
                                        space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)
                    ctx?.draw(pixel, in: CGRect(x: 0, y: 0, width: 1, height: 1))
                }
                red = red || Int(rgba[0]) - Int(rgba[2]) > 50
                blue = blue || Int(rgba[2]) - Int(rgba[0]) > 50
                return red && blue
            }, object: nil)
            XCTAssertEqual(XCTWaiter.wait(for: [frames], timeout: 5), .completed)
        }
        play()
        app.buttons["lightbox.close"].tap(); waitGone(player)
        video.tap(); play()
        XCUIDevice.shared.press(.home)
        XCTAssertTrue(app.wait(for: .runningBackground, timeout: 5) || app.state == .runningBackgroundSuspended)
        app.activate(); waitFor(app.secureTextFields["unlock.password"])
        waitGone(player); waitGone(app.buttons["lightbox.close"])
    }

    private func pickerFolder() throws -> String {
        try XCTUnwrap(ProcessInfo.processInfo.environment["SSYNC_PICKER_FOLDER"], "Run via ios/scripts/sim-test.sh to seed Files")
    }

    private func recordPickerHierarchy(_ stage: String) {
        XCTContext.runActivity(named: "Files picker hierarchy: \(stage)") { activity in
            let attachment = XCTAttachment(string: app.debugDescription)
            attachment.name = "Files picker \(stage)"
            attachment.lifetime = .keepAlways
            activity.add(attachment)
        }
    }

    private func openPickerFolder(_ folder: String) {
        let entry = app.cells.matching(NSPredicate(format: "label BEGINSWITH %@", folder)).firstMatch
        if entry.exists && entry.isHittable { entry.tap(); return }
        recordPickerHierarchy("before provider navigation")
        let navigation = app.navigationBars["FullDocumentManagerViewControllerNavigationBar"]
        let current = navigation.buttons["\(folder), Actions Menu"]
        let back = navigation.buttons["BackButton"]
        let browse = app.tabBars.buttons["Browse"].firstMatch
        let local = app.staticTexts["On My iPhone"].firstMatch
        // Exactly one explicit wait, at the original helper's 5s bound. Navigation
        // is separately bounded to four actions, as before; tap() synchronizes UI
        // transitions. Do not charge that work against a presentation deadline and
        // fail immediately after Back without inspecting the destination it reached.
        let ready = XCTNSPredicateExpectation(predicate: NSPredicate { _, _ in
            entry.exists || [current, back, local, browse].contains { $0.exists && $0.isHittable }
        }, object: nil)
        guard XCTWaiter.wait(for: [ready], timeout: 5) == .completed else {
            recordPickerHierarchy("picker not ready")
            XCTFail("Files picker not ready: \(folder)")
            return
        }
        recordPickerHierarchy("ready before bounded navigation")
        for action in 0...4 {
            if current.exists && current.isHittable { return }
            guard action < 4 else { break }
            // XCTest scrolls an existing offscreen folder into view when tapping.
            if entry.exists { entry.tap(); return }
            if back.exists && back.isHittable { back.tap() }
            else if local.exists && local.isHittable { local.tap() }
            else if browse.exists && browse.isHittable { browse.tap() }
            else { break }
        }
        recordPickerHierarchy("seeded folder missing")
        XCTFail("missing seeded Files folder: \(folder)")
    }

    func testExportIntoNestedPickerFolder() throws {
        let folder = try pickerFolder()
        launch("unlocked")
        app.buttons["Sort and Select"].tap(); app.buttons["Edit"].tap()
        app.staticTexts["files.row.งบประมาณ.xlsx"].tap()
        app.buttons["Export"].tap()
        openPickerFolder(folder)
        // The Files picker runs out of process, so XCTest's app-idle synchronization does
        // not cover its push transitions. openPickerFolder returns right after tapping the
        // seeded folder, and on iOS 26.5 the nested Conflicts cell sits in the same grid
        // slot (same tap point), so an unsynchronized follow-up tap/check raced the push in
        // the recorded cold and warm audit runs. Require the seeded folder to be the
        // settled destination before the nested tap, then require the nested destination
        // with the same bounded helper the reopen step below uses.
        let parent = app.navigationBars["FullDocumentManagerViewControllerNavigationBar"].buttons["\(folder), Actions Menu"]
        waitFor(parent)
        XCTAssertTrue(parent.isHittable, "seeded folder is not the settled picker destination")
        let conflicts = app.cells["Conflicts, Folder"].firstMatch
        waitFor(conflicts)
        conflicts.tap()
        waitFor(app.buttons["Conflicts, Actions Menu"])
        recordPickerHierarchy("nested export destination")
        let open = app.buttons["Open"]
        open.tap(); waitGone(open)
        // Reopen the same export picker and prove its retained location, rather
        // than inferring export state from the separate import picker.
        app.buttons["Export"].tap()
        waitFor(app.buttons["Conflicts, Actions Menu"])
        recordPickerHierarchy("retained nested export precondition")
        // This export picker has no Cancel button on iOS 26. End the process
        // without another export (which would prompt to replace the same file).
        app.terminate()
    }

    func testExportTextAndPreviewPDF() throws {
        let folder = try pickerFolder()
        launch("unlocked")
        app.staticTexts["files.row.notes.txt"].tap()
        waitFor(app.staticTexts.containing(NSPredicate(format: "label CONTAINS 'hello world'")).firstMatch)
        app.buttons["lightbox.close"].tap()
        app.buttons["Sort and Select"].tap(); app.buttons["Edit"].tap()
        app.staticTexts["files.row.notes.txt"].tap()
        app.staticTexts["files.row.งบประมาณ.xlsx"].tap()
        app.buttons["Export"].tap()
        openPickerFolder(folder)
        let open = app.buttons["Open"]
        open.tap()
        waitGone(open)
        // The host checks both files byte-for-byte after the suites exit.
        app.buttons["Sort and Select"].tap(); app.buttons["Done"].tap()
        let add = app.buttons["files.add"]
        // After the export picker dismisses, XCTest can classify this SwiftUI
        // Menu as Button/PopUpButton inconsistently and synthesize {-1, -1}.
        // Use the live element's center (not a fixed screen point), and fail
        // rather than tapping elsewhere if its visible geometry is invalid.
        XCTAssertTrue(add.exists && add.isEnabled)
        let frame = add.frame
        XCTAssertFalse(frame.isEmpty)
        XCTAssertTrue(app.frame.contains(frame))
        add.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap()
        app.buttons["Upload Files"].tap()
        let pdf = app.cells.containing(NSPredicate(format: "label BEGINSWITH 'Preview'" )).firstMatch
        if !pdf.waitForExistence(timeout: 1) { openPickerFolder(folder) }
        waitFor(pdf); pdf.tap()
        if app.buttons["Open"].exists { app.buttons["Open"].tap() }
        let row = app.staticTexts["files.row.Preview.pdf"]
        waitFor(row); row.tap()
        waitFor(app.buttons["lightbox.close"])
        waitFor(app.staticTexts["sSync PDF preview"].firstMatch)
        app.buttons["lightbox.close"].tap()
        waitFor(row)
    }
}
