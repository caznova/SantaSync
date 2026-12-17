import Testing

@testable import SsyncMacCore

@Suite("WindowActivationPolicyTracker")
struct WindowActivationPolicyTrackerTests {
    @Test("starts in accessory mode with no windows open")
    func startsAccessory() {
        let tracker = WindowActivationPolicyTracker()
        #expect(tracker.openWindowIDs.isEmpty)
        #expect(tracker.activationMode == .accessory)
    }

    @Test("opening one window switches to regular")
    func firstWindowOpens() {
        var tracker = WindowActivationPolicyTracker()
        #expect(tracker.windowOpened("browser") == .regular)
        #expect(tracker.openWindowIDs == ["browser"])
        #expect(tracker.activationMode == .regular)
    }

    @Test("a second window keeps regular mode")
    func secondWindowOpens() {
        var tracker = WindowActivationPolicyTracker()
        tracker.windowOpened("browser")
        #expect(tracker.windowOpened("transfers") == .regular)
        #expect(tracker.openWindowIDs == ["browser", "transfers"])
    }

    @Test("closing one of two windows keeps regular mode")
    func closingFirstKeepsRegular() {
        var tracker = WindowActivationPolicyTracker()
        tracker.windowOpened("browser")
        tracker.windowOpened("transfers")
        #expect(tracker.windowClosed("browser") == .regular)
        #expect(tracker.openWindowIDs == ["transfers"])
    }

    @Test("closing the last window returns to accessory")
    func closingLastReturnsAccessory() {
        var tracker = WindowActivationPolicyTracker()
        tracker.windowOpened("browser")
        #expect(tracker.windowClosed("browser") == .accessory)
        #expect(tracker.openWindowIDs.isEmpty)
    }

    @Test("opening and closing are idempotent")
    func idempotentOpenAndClose() {
        var tracker = WindowActivationPolicyTracker()
        #expect(tracker.windowOpened("browser") == .regular)
        #expect(tracker.windowOpened("browser") == .regular)
        #expect(tracker.openWindowIDs == ["browser"])
        #expect(tracker.windowClosed("browser") == .accessory)
        #expect(tracker.windowClosed("browser") == .accessory)
        #expect(tracker.openWindowIDs.isEmpty)
    }

    @Test("closing an unknown window is harmless")
    func closeUnknownWindow() {
        var tracker = WindowActivationPolicyTracker()
        #expect(tracker.windowClosed("never-opened") == .accessory)
        #expect(tracker.openWindowIDs.isEmpty)
    }

    @Test("retainOnly prunes stale identifiers")
    func retainOnlyPrunes() {
        var tracker = WindowActivationPolicyTracker()
        tracker.windowOpened("browser")
        tracker.windowOpened("transfers")
        #expect(tracker.retainOnly(["transfers"]) == .regular)
        #expect(tracker.openWindowIDs == ["transfers"])
    }

    @Test("retainOnly with nothing active drops every window")
    func retainOnlyEmpty() {
        var tracker = WindowActivationPolicyTracker()
        tracker.windowOpened("browser")
        tracker.windowOpened("transfers")
        #expect(tracker.retainOnly([]) == .accessory)
        #expect(tracker.openWindowIDs.isEmpty)
    }

    @Test("retainOnly keeps live identifiers and ignores unknown ones")
    func retainOnlyNoOp() {
        var tracker = WindowActivationPolicyTracker()
        tracker.windowOpened("browser")
        #expect(tracker.retainOnly(["browser", "unknown"]) == .regular)
        #expect(tracker.openWindowIDs == ["browser"])
    }
}

@Suite("BrowserPendingSheet")
struct BrowserPendingSheetTests {
    @Test("has both cases and they are distinct")
    func casesAreDistinct() {
        #expect(BrowserPendingSheet.changePassword != BrowserPendingSheet.changeServer)
    }

    @Test("is equatable")
    func isEquatable() {
        #expect(BrowserPendingSheet.changePassword == BrowserPendingSheet.changePassword)
        #expect(BrowserPendingSheet.changeServer == BrowserPendingSheet.changeServer)
    }

    @Test("is Sendable by value")
    func sendableValue() {
        let sheets: [BrowserPendingSheet] = [.changePassword, .changeServer]
        #expect(sheets.first == .changePassword)
        #expect(sheets.last == .changeServer)
    }
}

@Suite("AppActivationMode")
struct AppActivationModeTests {
    @Test("accessory and regular are distinct")
    func distinct() {
        #expect(AppActivationMode.accessory != AppActivationMode.regular)
    }
}
