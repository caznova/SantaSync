import AppKit
import SsyncMacCore
import SwiftUI

/// What a tracked standard window is used for.
enum StandardWindowRole: String {
    case browser
    case transfers
}

/// Holds `NotificationCenter` observers and removes them again when the owning view goes away.
///
/// Its own `deinit` guarantees the observers never outlive their host, even when SwiftUI tears a
/// view hierarchy down without calling `dismantleNSView`.
final class ObserverBag {
    private var tokens: [NSObjectProtocol] = []

    /// Adds an observer token to be removed on teardown.
    func add(_ token: NSObjectProtocol) {
        tokens.append(token)
    }

    /// Removes every observer this bag owns.
    func removeAll() {
        for token in tokens {
            NotificationCenter.default.removeObserver(token)
        }
        tokens.removeAll()
    }

    deinit {
        removeAll()
    }
}

/// Owns macOS window activation and key focus for the app.
///
/// `SsyncMac.app` runs as an `LSUIElement` accessory app (no Dock icon, no standard menu bar).
/// On macOS 14+ cooperative activation alone is not enough to bring opened windows to key focus,
/// so this coordinator switches the activation policy explicitly whenever a standard window opens,
/// brings windows forward with `makeKeyAndOrderFront`, and makes sure the `MenuBarExtra` popover
/// and every sheet become key so `TextField` / `SecureField` always accept keyboard typing.
@MainActor
final class WindowActivationCoordinator {
    static let shared = WindowActivationCoordinator()

    private struct WindowEntry {
        weak var window: NSWindow?
        let role: StandardWindowRole
    }

    /// Pure decision state: which standard window identifiers are open.
    private var tracker = WindowActivationPolicyTracker()
    /// Tracked standard windows by registration token.
    private var entries: [String: WindowEntry] = [:]
    /// Registration token per window object, so registering the same window twice is idempotent.
    private var windowTokens: [ObjectIdentifier: String] = [:]
    /// `willClose` observers per window token; removed when the window closes.
    ///
    /// `nonisolated(unsafe)` is safe here: every mutation happens on the main actor, and `deinit`
    /// only removes the tokens from the (thread-safe) notification center.
    private nonisolated(unsafe) var closeObservers: [String: NSObjectProtocol] = [:]
    /// The `MenuBarExtra` popover window, while it is alive.
    private weak var menuBarPopover: NSWindow?
    /// Observer for the popover becoming visible; removed when replaced or unregistered.
    private nonisolated(unsafe) var popoverObserver: NSObjectProtocol?

    private init() {}

    deinit {
        for (_, token) in closeObservers {
            NotificationCenter.default.removeObserver(token)
        }
        closeObservers.removeAll()
        if let popoverObserver {
            NotificationCenter.default.removeObserver(popoverObserver)
        }
    }

    // MARK: - App activation

    /// Brings the whole app forward. Uses only APIs that are warning-free on macOS 15+.
    func activateApp() {
        NSApp.activate()
        _ = NSRunningApplication.current.activate(options: [.activateAllWindows])
    }

    /// Prepares for opening a standard window: dismisses the menu bar popover so it cannot steal
    /// focus or linger over the new window, switches to `.regular`, and activates the app.
    func prepareForStandardWindow() {
        if let popover = menuBarPopover, popover.isVisible {
            popover.orderOut(nil)
        }
        if NSApp.activationPolicy() != .regular {
            NSApp.setActivationPolicy(.regular)
        }
        activateApp()
    }

    // MARK: - Standard windows

    /// Tracks a standard window: records it for the activation policy, brings it front and key now
    /// and once more on the next runloop tick so asynchronous SwiftUI window setup never leaves it
    /// inactive.
    func registerStandardWindow(_ window: NSWindow, role: StandardWindowRole) {
        let objectID = ObjectIdentifier(window)
        if let token = windowTokens[objectID] {
            entries[token]?.window = window
            return
        }
        let token = UUID().uuidString
        windowTokens[objectID] = token
        entries[token] = WindowEntry(window: window, role: role)
        tracker.windowOpened(token)
        if NSApp.activationPolicy() != .regular {
            NSApp.setActivationPolicy(.regular)
        }
        focusWindow(window)
        closeObservers[token] = NotificationCenter.default.addObserver(
            forName: NSWindow.willCloseNotification, object: window, queue: .main
        ) { [weak window] _ in
            guard let window else { return }
            Task { @MainActor in
                WindowActivationCoordinator.shared.stopTracking(window)
            }
        }
        DispatchQueue.main.async { [weak window] in
            guard let window, window.isVisible else { return }
            WindowActivationCoordinator.shared.focusWindow(window)
        }
    }

    /// Unregisters a tracked window (it closed, or its SwiftUI host went away).
    func stopTracking(_ window: NSWindow) {
        let objectID = ObjectIdentifier(window)
        guard let token = windowTokens.removeValue(forKey: objectID) else { return }
        if let observer = closeObservers.removeValue(forKey: token) {
            NotificationCenter.default.removeObserver(observer)
        }
        entries.removeValue(forKey: token)
        tracker.windowClosed(token)
        DispatchQueue.main.async {
            WindowActivationCoordinator.shared.pruneDeadWindows()
        }
    }

    /// Drops entries whose windows are gone and falls back to `.accessory` when none are left, so
    /// the Dock icon does not flicker while switching between standard windows.
    private func pruneDeadWindows() {
        let live = entries.filter { $0.value.window != nil }
        if live.count != entries.count {
            entries = live
            tracker.retainOnly(Set(live.keys))
        }
        if tracker.activationMode == .accessory, NSApp.activationPolicy() != .accessory {
            NSApp.setActivationPolicy(.accessory)
        }
    }

    /// Brings the tracked window for `role` forward and key. Returns `false` when none is alive.
    @discardableResult
    func focusExistingWindow(role: StandardWindowRole) -> Bool {
        guard let window = liveWindow(for: role) else { return false }
        if NSApp.activationPolicy() != .regular {
            NSApp.setActivationPolicy(.regular)
        }
        focusWindow(window)
        return true
    }

    /// Whether `window` is currently tracked as an open standard window.
    func isTracking(_ window: NSWindow) -> Bool {
        windowTokens[ObjectIdentifier(window)] != nil
    }

    /// Whether `window` is the tracked standard window for `role`.
    func isWindow(_ window: NSWindow?, role: StandardWindowRole) -> Bool {
        guard let window else { return false }
        return entries.values.contains { $0.role == role && $0.window === window }
    }

    /// Whether a live tracked window for `role` is currently visible.
    func isWindowVisible(role: StandardWindowRole) -> Bool {
        guard let window = liveWindow(for: role) else { return false }
        return window.isVisible
    }

    private func liveWindow(for role: StandardWindowRole) -> NSWindow? {
        for entry in entries.values where entry.role == role {
            if let window = entry.window {
                return window
            }
        }
        return nil
    }

    /// Deminiaturizes when needed, activates the app, and makes the window (or its attached sheet) front and key.
    private func focusWindow(_ window: NSWindow) {
        if window.isMiniaturized {
            window.deminiaturize(nil)
        }
        activateApp()
        if let sheet = window.attachedSheet {
            window.orderFront(nil)
            sheet.makeKey()
        } else {
            window.makeKeyAndOrderFront(nil)
        }
    }

    // MARK: - Menu bar popover

    /// Remembers the `MenuBarExtra` popover window and makes it key.
    ///
    /// The popover never switches the app to `.regular`: with no standard window open the app stays
    /// Dock-free.
    func registerMenuBarPopover(_ window: NSWindow) {
        if menuBarPopover !== window {
            clearPopoverObserver()
            menuBarPopover = window
            popoverObserver = NotificationCenter.default.addObserver(
                forName: NSWindow.didChangeOcclusionStateNotification, object: window, queue: .main
            ) { [weak window] _ in
                Self.reactivateIfVisible(window)
            }
        }
        activateMenuBarPopover(window)
    }

    /// Stops watching a menu bar popover window (its SwiftUI host went away).
    func unregisterMenuBarPopover(_ window: NSWindow) {
        guard menuBarPopover === window else { return }
        clearPopoverObserver()
        menuBarPopover = nil
    }

    /// Makes the menu bar popover key so the text fields in `SetupView` / `LockedView` accept
    /// typing immediately, without stealing key focus away from an attached sheet/dialog.
    func activateMenuBarPopover(_ window: NSWindow) {
        if let panel = window as? NSPanel {
            panel.becomesKeyOnlyIfNeeded = false
        }
        activateApp()
        if let sheet = window.attachedSheet {
            window.orderFront(nil)
            sheet.makeKey()
            return
        }
        window.makeKeyAndOrderFront(nil)
        DispatchQueue.main.async { [weak window] in
            guard let window, window.isVisible else { return }
            if let sheet = window.attachedSheet {
                WindowActivationCoordinator.shared.activateApp()
                sheet.makeKey()
                return
            }
            guard !window.isKeyWindow else { return }
            WindowActivationCoordinator.shared.activateApp()
            window.makeKey()
        }
    }

    /// Re-activates the remembered popover (for example when `RootView` switches to setup/locked).
    func refreshMenuBarPopover() {
        guard let window = menuBarPopover, window.isVisible else { return }
        activateMenuBarPopover(window)
    }

    private func clearPopoverObserver() {
        if let popoverObserver {
            NotificationCenter.default.removeObserver(popoverObserver)
            self.popoverObserver = nil
        }
    }

    /// Runs on the main actor once the popover becomes visible (`MenuBarExtra` reuses one `NSPanel`
    /// across open/close cycles, so this must fire on every reopening).
    ///
    /// `nonisolated` so `@Sendable` notification handlers can call it; it hops to the main actor.
    nonisolated static func reactivateIfVisible(_ window: NSWindow?) {
        Task { @MainActor in
            guard let window, window.isVisible, window.occlusionState.contains(.visible), !window.isKeyWindow else {
                return
            }
            WindowActivationCoordinator.shared.activateMenuBarPopover(window)
        }
    }

    /// Re-registers a reused SwiftUI `Window` scene (e.g. Vault Browser or Transfers reopened after
    /// being closed via the red close button) when it becomes visible again.
    nonisolated static func reregisterStandardWindowIfVisible(_ window: NSWindow?, role: StandardWindowRole) {
        Task { @MainActor in
            guard let window, window.isVisible, window.occlusionState.contains(.visible) else { return }
            let coordinator = WindowActivationCoordinator.shared
            if !coordinator.isTracking(window) {
                coordinator.registerStandardWindow(window, role: role)
            }
        }
    }

    // MARK: - Sheets

    /// Makes a sheet window key so its fields accept typing, now and on the next runloop tick.
    func activateSheetWindow(_ window: NSWindow) {
        activateApp()
        window.makeKey()
        DispatchQueue.main.async { [weak window] in
            guard let window, window.isVisible, !window.isKeyWindow else { return }
            WindowActivationCoordinator.shared.activateApp()
            window.makeKey()
        }
    }
}

// MARK: - SwiftUI hooks

/// Where a `WindowHook` lives and what it should do with its `NSWindow`.
private enum WindowHookKind {
    case standard(StandardWindowRole)
    case menuBarPopover
    case sheet
}

/// Bridges `NSWindow` lifetime events into `WindowActivationCoordinator`.
///
/// Observers created here live in an `ObserverBag` that is emptied in `dismantleNSView` and in the
/// bag's own `deinit`, so nothing leaks when SwiftUI tears the hierarchy down.
private struct WindowHook: NSViewRepresentable {
    let kind: WindowHookKind

    final class HookNSView: NSView {
        var kind: WindowHookKind = .sheet
        var onAttach: ((NSWindow) -> Void)?
        /// `NotificationCenter` observers owned by this view.
        let observers = ObserverBag()
        private(set) weak var observedWindow: NSWindow?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            attachIfNeeded()
        }

        /// Runs the attach hook once per window, so re-renders never steal key focus.
        func attachIfNeeded() {
            guard let window else { return }
            guard observedWindow !== window else { return }
            observedWindow = window
            onAttach?(window)
        }

        /// Stops observing and forgets the window; called from `dismantleNSView`.
        func teardown() {
            observers.removeAll()
            observedWindow = nil
            onAttach = nil
        }
    }

    func makeNSView(context: Context) -> HookNSView {
        let view = HookNSView()
        view.kind = kind
        view.onAttach = { [weak view] window in
            // Defer off `viewDidMoveToWindow` / `updateNSView` so `makeKeyAndOrderFront` never
            // triggers a reentrant `NSHostingView` layout pass while SwiftUI is rendering.
            DispatchQueue.main.async { [weak view, weak window] in
                guard let view, let window else { return }
                WindowHook.activate(kind: view.kind, window: window, observers: view.observers)
            }
        }
        return view
    }

    func updateNSView(_ nsView: HookNSView, context: Context) {
        // Fallback for the rare case where the view already sits in its window without
        // `viewDidMoveToWindow` having fired (for example a reused `NSPanel` or reopened `Window`).
        nsView.attachIfNeeded()
        if case .standard(let role) = nsView.kind, let window = nsView.window, window.isVisible {
            DispatchQueue.main.async { [weak window] in
                guard let window, window.isVisible else { return }
                if !WindowActivationCoordinator.shared.isTracking(window) {
                    WindowActivationCoordinator.shared.registerStandardWindow(window, role: role)
                }
            }
        }
    }

    static func dismantleNSView(_ nsView: HookNSView, coordinator: ()) {
        let window = nsView.window ?? nsView.observedWindow
        let kind = nsView.kind
        nsView.teardown()
        guard let window else { return }
        MainActor.assumeIsolated {
            switch kind {
            case .standard:
                WindowActivationCoordinator.shared.stopTracking(window)
            case .menuBarPopover:
                WindowActivationCoordinator.shared.unregisterMenuBarPopover(window)
            case .sheet:
                break
            }
        }
    }

    /// Registers `window` with the coordinator according to `kind`.
    @MainActor
    private static func activate(kind: WindowHookKind, window: NSWindow, observers: ObserverBag) {
        switch kind {
        case .standard(let role):
            observers.removeAll()
            observers.add(
                NotificationCenter.default.addObserver(
                    forName: NSWindow.didChangeOcclusionStateNotification, object: window, queue: .main
                ) { [weak window] _ in
                    WindowActivationCoordinator.reregisterStandardWindowIfVisible(window, role: role)
                })
            WindowActivationCoordinator.shared.registerStandardWindow(window, role: role)
        case .menuBarPopover:
            WindowActivationCoordinator.shared.registerMenuBarPopover(window)
        case .sheet:
            WindowActivationCoordinator.shared.activateSheetWindow(window)
        }
    }
}

extension View {
    /// Tracks the window hosting this view as a standard window and keeps it front and key.
    /// Attach to `VaultBrowserWindow` (`.browser`) and `TransfersWindow` (`.transfers`).
    func trackStandardWindow(_ role: StandardWindowRole) -> some View {
        background(WindowHook(kind: .standard(role)))
    }

    /// Keeps the `MenuBarExtra` popover key whenever it becomes visible so the text fields in
    /// `SetupView` / `LockedView` accept typing immediately. Attach to `RootView`.
    func activateMenuBarPopover() -> some View {
        background(WindowHook(kind: .menuBarPopover))
    }

    /// Makes the sheet window key when the sheet appears so its fields accept typing.
    /// Attach to `ChangePasswordSheet`, `ChangeServerSheet`, `RenameNodeSheet`, `NewFolderSheet`.
    func activateSheetWindow() -> some View {
        background(WindowHook(kind: .sheet))
    }
}
