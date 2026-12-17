import Foundation

/// Pure window-activation state shared by the macOS app and its unit tests.
///
/// The app ships as an `LSUIElement` accessory app so the menu bar extra never shows a Dock icon.
/// As soon as a standard window (Vault Browser, Transfers) opens it must become a regular app so
/// the window can take key focus and the standard menu bar (Edit, Vault, File) appears. This file
/// holds the decision logic so it can be tested without AppKit.

/// The `NSApplication` activation policy the app should be using.
public enum AppActivationMode: Equatable, Sendable {
    /// No standard windows are open: stay out of the Dock and keep the menu bar popover light.
    case accessory
    /// At least one standard window is open: show the Dock icon and the standard menu bar.
    case regular
}

/// A sheet the Vault Browser window should present once its window exists and is key.
///
/// Sheets are never presented from the `MenuBarExtra` window: that breaks key-window routing on
/// macOS and text fields inside the sheet stop accepting keyboard input.
public enum BrowserPendingSheet: Equatable, Sendable {
    case changePassword
    case rotateRecoveryKey
    case changeServer
}

/// Tracks which standard windows are open and derives the app activation mode from it.
///
/// All identifiers are plain strings so the tracker is `Sendable` and fully unit-testable.
public struct WindowActivationPolicyTracker: Equatable, Sendable {
    /// Identifiers of the standard windows that are currently open.
    public private(set) var openWindowIDs: Set<String>

    public init() {
        openWindowIDs = []
    }

    /// `.regular` while any standard window is open, otherwise `.accessory`.
    public var activationMode: AppActivationMode {
        openWindowIDs.isEmpty ? .accessory : .regular
    }

    /// Records an opened window and returns the resulting activation mode. Idempotent.
    @discardableResult
    public mutating func windowOpened(_ id: String) -> AppActivationMode {
        openWindowIDs.insert(id)
        return activationMode
    }

    /// Records a closed window and returns the resulting activation mode. Idempotent.
    @discardableResult
    public mutating func windowClosed(_ id: String) -> AppActivationMode {
        openWindowIDs.remove(id)
        return activationMode
    }

    /// Drops tracked identifiers that are missing from `activeIDs` (stale windows) and returns the
    /// resulting activation mode.
    @discardableResult
    public mutating func retainOnly(_ activeIDs: Set<String>) -> AppActivationMode {
        openWindowIDs.formIntersection(activeIDs)
        return activationMode
    }
}
