import AppKit
import SsyncMacCore

/// Finder-style keys for the Vault Browser list that must never steal keys from text fields:
/// Space (Quick Look), Return (Rename), ⌘A (Select All) and ⌘X (Cut).
///
/// A local key-down monitor sees the event before menu key equivalents, so it only acts when the
/// browser window is key, no sheet is attached and the first responder is not a text editor.
@MainActor
enum BrowserKeyMonitor {
    private nonisolated(unsafe) static var monitor: Any?

    static func install() {
        guard monitor == nil else { return }
        monitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { event in
            let info = KeyInfo(event)
            let handled = MainActor.assumeIsolated { handle(info) }
            return handled ? nil : event
        }
    }

    /// True while a text field or text view in the key window is being edited.
    static func isEditingText(in window: NSWindow?) -> Bool {
        guard let responder = window?.firstResponder else { return false }
        if let text = responder as? NSTextView { return text.isEditable || text.isFieldEditor }
        return responder is NSTextField
    }

    /// The parts of a key event needed to decide, copied out so nothing non-Sendable crosses isolation.
    private struct KeyInfo: Sendable {
        let keyCode: UInt16
        let flags: NSEvent.ModifierFlags
        let key: String
        let windowNumber: Int

        init(_ event: NSEvent) {
            keyCode = event.keyCode
            flags = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
                .subtracting([.capsLock, .numericPad, .function])
            key = event.charactersIgnoringModifiers?.lowercased() ?? ""
            windowNumber = event.windowNumber
        }
    }

    private static func handle(_ event: KeyInfo) -> Bool {
        let env = AppEnvironment.shared
        let browser = env.browserViewModel
        let explorer = env.explorer
        guard env.viewModel.screen == .unlocked,
            browser.section == .files || browser.section == .search,
            let window = NSApp.window(withWindowNumber: event.windowNumber),
            WindowActivationCoordinator.shared.isWindow(window, role: .browser),
            window.attachedSheet == nil, window.isKeyWindow,
            explorer.previewTarget == nil, explorer.renameTarget == nil, !explorer.moveSheetPresented,
            explorer.versionHistoryTarget == nil,
            !isEditingText(in: window)
        else { return false }

        let flags = event.flags
        let key = event.key

        if flags.isEmpty {
            switch event.keyCode {
            case 49:  // Space
                guard let node = browser.selectedNode else { return false }
                if node.isDirectory { return true }
                explorer.preview(node)
                return true
            case 36, 76:  // Return, Enter
                guard !env.viewModel.isReadOnly, browser.selectedIDs.count == 1, let node = browser.selectedNode
                else { return false }
                explorer.renameTarget = node
                return true
            default:
                return false
            }
        }
        if flags == .command && browser.section == .files {
            switch key {
            case "a":
                browser.selectAll()
                return true
            case "x":
                guard !env.viewModel.isReadOnly, !browser.selectedIDs.isEmpty else { return false }
                browser.cutSelection()
                return true
            default:
                return false
            }
        }
        return false
    }
}
