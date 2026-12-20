import AppKit
#if SSYNC_QUEUE_UI_FIXTURE || SSYNC_RECOVERY_UI_FIXTURE
import MachO
#else
import Network
#endif
import SsyncMacCore
import SwiftUI

/// Owns the helper connection and the view models for the life of the app.
@MainActor
final class AppEnvironment {
    static let shared = AppEnvironment()
    static let browserWindowID = "vault-browser"
    static let transfersWindowID = "transfers"

    let client: DaemonClient
    let preferences: AppPreferences
    let viewModel: VaultViewModel
    let browserViewModel: VaultBrowserViewModel
    #if !SSYNC_RECOVERY_UI_FIXTURE && !SSYNC_QUEUE_UI_FIXTURE
    /// Observes the host network path so an unlocked helper is told `set_network_class` changes.
    /// The recovery UI fixture compiles the monitor out entirely: its synthetic provider refuses
    /// that call and the UI test asserts the exact audit of every helper request.
    private let networkMonitor = NWPathMonitor()
    #endif
    /// Sheets, dialogs and the inspector toggle shared by the browser window and the menu commands.
    let explorer = ExplorerUIState()
    /// Opens (or focuses) the Vault Browser window; registered by the first SwiftUI view that appears.
    var openBrowserWindow: (() -> Void)?
    /// Opens (or focuses) the Transfers window; registered with `openBrowserWindow`.
    var openTransfersWindow: (() -> Void)?

    private init() {
        #if SSYNC_QUEUE_UI_FIXTURE
        let bundle = Bundle.main.bundleURL
        let root = bundle.deletingLastPathComponent()
        let state = root.appendingPathComponent("state")
        let prefix = "io.acaz.ssync.queue-ui-fixture."
        var stateInfo = stat()
        guard lstat(state.path, &stateInfo) == -1, errno == ENOENT,
              let id = Bundle.main.bundleIdentifier, id.hasPrefix(prefix),
              UUID(uuidString: String(id.dropFirst(prefix.count))) != nil,
              let gate = ProcessInfo.processInfo.environment["SSYNC_QUEUE_ALLOW_RUN"], gate.hasPrefix("/"),
              lstat(gate, &stateInfo) == -1, errno == ENOENT,
              let helper = embeddedFixtureHelper() else {
            fatalError("Invalid credential-free Queue fixture bundle")
        }
        let client = DaemonClient(embeddedHelperSource: helper, stateDirectory: state)
        let sessionStore = QueueFixtureSessionStore()
        let prefs = AppPreferences(queueFixtureMountPath: root.appendingPathComponent("mount").path)
        let vault = VaultViewModel(transport: client, sessionStore: sessionStore, preferences: prefs,
                                   workspace: QueueFixtureWorkspace(), launchAtLogin: QueueFixtureLogin())
        #elseif SSYNC_RECOVERY_UI_FIXTURE
        // This build cannot fall back to a real helper, vault directory, Keychain, login-item service
        // or the host's defaults: none of them is compiled in.
        let root = Bundle.main.bundleURL.deletingLastPathComponent()
        let state = root.appendingPathComponent("state")
        let prefix = "io.acaz.ssync.recovery-ui-fixture."
        var stateInfo = stat()
        guard lstat(state.path, &stateInfo) == -1, errno == ENOENT,
              let id = Bundle.main.bundleIdentifier, id.hasPrefix(prefix),
              UUID(uuidString: String(id.dropFirst(prefix.count))) != nil,
              let helper = embeddedFixtureHelper() else {
            fatalError("Invalid credential-free Recovery fixture bundle")
        }
        let client = DaemonClient(embeddedHelperSource: helper, stateDirectory: state)
        let prefs = AppPreferences(recoveryFixtureMountPath: root.appendingPathComponent("mount").path)
        let vault = VaultViewModel(transport: client, sessionStore: RecoveryFixtureSessionStore(), preferences: prefs,
                                   workspace: RecoveryFixtureWorkspace(), launchAtLogin: RecoveryFixtureLogin())
        #else
        let stateDir: URL
        #if DEBUG
        // Development-only override; shipping always uses the fixed Application Support state
        // directory (see DaemonLocator for the matching helper-path gating).
        if let override = ProcessInfo.processInfo.environment["SSYNC_MAC_STATE_DIR"], !override.isEmpty {
            stateDir = URL(fileURLWithPath: (override as NSString).expandingTildeInPath, isDirectory: true)
        } else {
            stateDir = DaemonLocator.defaultStateDirectory
        }
        #else
        stateDir = DaemonLocator.defaultStateDirectory
        #endif
        let prefs = AppPreferences()
        let client = DaemonClient(stateDirectory: stateDir, initialSlotID: prefs.activeInstanceID)
        let sessionStore = KeychainSessionStore()
        let vault = VaultViewModel(
            transport: client,
            sessionStore: sessionStore,
            preferences: prefs,
            autoLock: AutoLockController(
                lockOnSleep: prefs.lockOnSleep,
                lockOnScreenLock: prefs.lockOnScreenLock,
                idleTimeout: prefs.idleTimeout))
        #endif
        self.client = client
        preferences = prefs
        viewModel = vault
        #if SSYNC_QUEUE_UI_FIXTURE
        browserViewModel = VaultBrowserViewModel(vault: vault, localFreeBytes: { nil })
        #else
        browserViewModel = VaultBrowserViewModel(vault: vault)
        #endif
        let browserOnScreenChange = vault.onScreenChange
        let explorerState = explorer
        vault.onScreenChange = { screen in
            browserOnScreenChange?(screen)
            if screen != .unlocked {
                explorerState.wipe()
            }
        }

        #if !SSYNC_RECOVERY_UI_FIXTURE && !SSYNC_QUEUE_UI_FIXTURE
        observeHostNetworkPath()
        #endif
        Task { [weak viewModel] in
            while let viewModel {
                do { try await Task.sleep(for: .seconds(5)) }
                catch { return }
                guard viewModel.automaticallyRunDurableQueue else { continue }
                // A retired helper request must not hold up ticks for a new unlock.
                Task { await viewModel.tickDurableQueue() }
            }
        }
    }

    #if !SSYNC_RECOVERY_UI_FIXTURE && !SSYNC_QUEUE_UI_FIXTURE
    /// Forwards host path changes to the helper while a vault is unlocked. Shipping only: the fixture
    /// build must not leak an unmodeled `set_network_class` into the UI test's exact helper audit.
    private func observeHostNetworkPath() {
        let (paths, updates) = AsyncStream<NetworkClass>.makeStream(bufferingPolicy: .bufferingNewest(1))
        networkMonitor.pathUpdateHandler = { path in
            let network = NetworkClass.classify(
                satisfied: path.status == .satisfied,
                wired: path.usesInterfaceType(.wiredEthernet),
                wifi: path.usesInterfaceType(.wifi),
                cellular: path.usesInterfaceType(.cellular),
                expensive: path.isExpensive)
            updates.yield(network)
        }
        networkMonitor.start(queue: DispatchQueue(label: "io.acaz.ssync.network-path"))
        Task { [weak viewModel] in
            for await network in paths {
                guard let viewModel else { return }
                viewModel.observeDurableNetwork(network)
            }
        }
    }
    #endif
}

#if SSYNC_QUEUE_UI_FIXTURE
private final class QueueFixtureSessionStore: SessionKeyStore {
    let biometryStatus = BiometryStatus.unavailable
    func hasUsableSession() -> Bool { false }
    func save(sessionKeyB64: String) throws { throw SessionKeyStoreError.authenticationFailed }
    func load(reason: String) async throws -> String? { nil }
    func eraseAndMarkLocked() -> SessionEraseOutcome { .init(keyErased: true, lockedMarkStored: false) }
}

private final class QueueFixtureWorkspace: WorkspaceActions {
    func openInFinder(_ path: String) {}
    func reveal(_ path: String) {}
}

private final class QueueFixtureLogin: LaunchAtLoginService {
    let isEnabled = false
    func setEnabled(_ enabled: Bool) throws { throw DaemonError(code: .invalidArgument, message: "Queue fixture") }
}
#endif

#if SSYNC_RECOVERY_UI_FIXTURE
private final class RecoveryFixtureSessionStore: SessionKeyStore {
    let biometryStatus = BiometryStatus.unavailable
    func hasUsableSession() -> Bool { false }
    func save(sessionKeyB64: String) throws { throw SessionKeyStoreError.authenticationFailed }
    func load(reason: String) async throws -> String? { nil }
    func eraseAndMarkLocked() -> SessionEraseOutcome { .init(keyErased: true, lockedMarkStored: false) }
}

private final class RecoveryFixtureWorkspace: WorkspaceActions {
    func openInFinder(_ path: String) {}
    func reveal(_ path: String) {}
}

private final class RecoveryFixtureLogin: LaunchAtLoginService {
    let isEnabled = false
    func setEnabled(_ enabled: Bool) throws { throw DaemonError(code: .invalidArgument, message: "Recovery fixture") }
}
#endif

#if SSYNC_QUEUE_UI_FIXTURE || SSYNC_RECOVERY_UI_FIXTURE
/// The synthetic helper's source, as the fixture preparation linked it into this executable
/// (`__TEXT,__ssync_helper`). It is part of the signed image the UI test runner verifies before this
/// process runs, so the helper that executes is exactly the one that was verified; nil if absent.
private func embeddedFixtureHelper() -> String? {
    var size: UInt = 0
    let header = UnsafeRawPointer(#dsohandle).assumingMemoryBound(to: mach_header_64.self)
    guard let bytes = getsectiondata(header, "__TEXT", "__ssync_helper", &size), size > 0,
          let source = String(bytes: UnsafeBufferPointer(start: bytes, count: Int(size)), encoding: .utf8),
          !source.utf8.contains(0) else { return nil }
    return source
}
#endif

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    private var terminationAttempt: UUID?
    private(set) var teardownTask: Task<Void, Never>?
    private var terminationTimedOut = false
    // Tests drive the actual delegate without starting AppEnvironment or using a wall clock.
    private let lockForTermination: () async -> Bool
    private let shutdown: () async throws -> Void
    private let scheduleTimeout: (@escaping @MainActor @Sendable () -> Void) -> Void
    private let reply: (NSApplication, Bool) -> Void

    override convenience init() {
        self.init(
            lockForTermination: {
                let vm = AppEnvironment.shared.viewModel
                await vm.lockNow(reason: .terminate)
                return vm.vaultState != .unlocked
            },
            shutdown: { try await AppEnvironment.shared.client.lockAndShutdown() },
            scheduleTimeout: { action in
                DispatchQueue.main.asyncAfter(deadline: .now() + 10, execute: action)
            },
            reply: { $0.reply(toApplicationShouldTerminate: $1) })
    }

    init(
        lockForTermination: @escaping () async -> Bool,
        shutdown: @escaping () async throws -> Void,
        scheduleTimeout: @escaping (@escaping @MainActor @Sendable () -> Void) -> Void,
        reply: @escaping (NSApplication, Bool) -> Void
    ) {
        self.lockForTermination = lockForTermination
        self.shutdown = shutdown
        self.scheduleTimeout = scheduleTimeout
        self.reply = reply
        super.init()
    }

    #if SSYNC_QUEUE_UI_FIXTURE || SSYNC_RECOVERY_UI_FIXTURE
    func applicationShouldSaveSecureApplicationState(_ app: NSApplication) -> Bool { false }
    func applicationShouldRestoreSecureApplicationState(_ app: NSApplication) -> Bool { false }
    #endif

    func applicationDidFinishLaunching(_ notification: Notification) {
        MainActor.assumeIsolated {
            let vm = AppEnvironment.shared.viewModel
            Task { await vm.start() }
        }
    }

    /// Opening the app again (Finder, Spotlight, `open`) brings up the Vault Browser window.
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        MainActor.assumeIsolated {
            AppEnvironment.shared.openBrowserWindow?()
        }
        return true
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        // Do not exit (or kill the helper) until the daemon confirms a safe lock and shutdown.
        // If the bounded retry cannot complete, cancel termination and keep the stage recoverable.
        MainActor.assumeIsolated {
            guard terminationAttempt == nil else {
                reply(sender, false)
                return
            }
            let attempt = UUID()
            terminationAttempt = attempt
            terminationTimedOut = false
            var replied = false
            // RPC cancellation is cooperative at its next reply boundary. Retire this attempt at
            // timeout so a late reply cannot authorize shutdown or poison a later quit attempt.
            scheduleTimeout { [weak self] in
                guard let self, self.terminationAttempt == attempt, !replied else { return }
                replied = true
                self.terminationTimedOut = true
                self.terminationAttempt = nil
                self.teardownTask?.cancel()
                self.teardownTask = nil
                fputs("sSync: quit cancelled; lock is still unconfirmed and helper remains available.\n", stderr)
                self.reply(sender, false)
            }
            teardownTask = Task { @MainActor [weak self] in
                guard let self else { return }
                let didShutdown: Bool
                do {
                    let locked = await self.lockForTermination()
                    guard self.terminationAttempt == attempt, !self.terminationTimedOut else { return }
                    guard locked else {
                        throw DaemonError(code: .uploadBusy,
                            message: "The vault lock is unconfirmed; staged data remains in the helper.")
                    }
                    try await self.shutdown()
                    didShutdown = true
                } catch {
                    didShutdown = false
                    if self.terminationAttempt == attempt, !self.terminationTimedOut, !replied {
                        replied = true
                        fputs("sSync: quit cancelled; helper retained for pending upload recovery: \(error.localizedDescription)\n", stderr)
                        self.reply(sender, false)
                    }
                }
                guard self.terminationAttempt == attempt else { return }
                if !self.terminationTimedOut, !replied, didShutdown {
                    replied = true
                    self.reply(sender, true)
                }
                self.terminationAttempt = nil
                self.terminationTimedOut = false
                self.teardownTask = nil
            }
        }
        return .terminateLater
    }
}

/// Opens (or focuses) the Vault Browser window and brings the app to the front.
@MainActor
func openVaultBrowser(_ openWindow: OpenWindowAction) {
    openStandardWindow(role: .browser, id: AppEnvironment.browserWindowID, openWindow)
}

/// Opens (or focuses) the Transfers window and brings the app to the front.
@MainActor
func showTransfersWindow(_ openWindow: OpenWindowAction) {
    openStandardWindow(role: .transfers, id: AppEnvironment.transfersWindowID, openWindow)
}

/// Opens (or focuses) a standard window. The app switches to a regular activation policy first so
/// the window can take key focus and the standard menu bar (Edit, Vault, File) appears.
@MainActor
private func openStandardWindow(role: StandardWindowRole, id: String, _ openWindow: OpenWindowAction) {
    let coordinator = WindowActivationCoordinator.shared
    coordinator.prepareForStandardWindow()
    if !coordinator.focusExistingWindow(role: role) {
        openWindow(id: id)
    }
    // Follow up on the next runloop tick: SwiftUI sets its windows up asynchronously.
    DispatchQueue.main.async {
        WindowActivationCoordinator.shared.activateApp()
        _ = WindowActivationCoordinator.shared.focusExistingWindow(role: role)
    }
}

/// What the menu commands and the browser window present: sheets, the delete dialog, the inspector.
@MainActor
final class ExplorerUIState: ObservableObject {
    @Published var renameTarget: VaultNode?
    @Published var newFolderPresented = false
    /// Non-empty while the delete confirmation is shown.
    @Published var deleteTargets: [VaultNode] = []
    @Published var inspectorVisible = true
    /// Shows the Change Vault Password sheet on the Vault Browser window.
    @Published var changePasswordPresented = false
    /// Shows the Rotate Recovery Key sheet on the Vault Browser window.
    @Published var rotateRecoveryKeyPresented = false
    /// Shows the Change Server / Token sheet on the Vault Browser window.
    @Published var changeServerPresented = false
    /// A sheet the Vault Browser window should present as soon as its window exists and is key.
    @Published var pendingBrowserSheet: BrowserPendingSheet?
    /// Non-empty while the Move sheet is shown for these nodes.
    @Published var moveTargets: [VaultNode] = []
    /// The file shown in the full-screen lightbox (in-memory only); nil when closed.
    @Published var previewTarget: VaultNode?
    /// The live, trashed, or emptied node shown in the Version History sheet; nil when closed.
    @Published var versionHistoryTarget: VersionHistorySubject?
    /// Bumped on lock so open lightbox views release players and decrypted bytes immediately.
    @Published private(set) var wipeGeneration: UInt64 = 0

    var moveSheetPresented: Bool {
        get { !moveTargets.isEmpty }
        set { if !newValue { moveTargets = [] } }
    }

    /// Opens the lightbox for `node` when it is a file (folders are opened by the caller instead).
    func preview(_ node: VaultNode?) {
        guard let node, !node.isDirectory else { return }
        previewTarget = node
    }

    var deleteDialogPresented: Bool {
        get { !deleteTargets.isEmpty }
        set { if !newValue { deleteTargets = [] } }
    }

    /// Presents `sheet` on the Vault Browser window, opening that window first when needed.
    ///
    /// Sheets are never presented from the `MenuBarExtra` window: that breaks macOS key-window
    /// routing and text fields inside the sheet stop accepting keyboard input.
    func requestBrowserSheet(_ sheet: BrowserPendingSheet, openBrowser: () -> Void) {
        if WindowActivationCoordinator.shared.isWindowVisible(role: .browser) {
            openBrowser()
            DispatchQueue.main.async { [weak self] in
                self?.presentBrowserSheet(sheet)
            }
        } else {
            // The window does not exist yet (or is miniaturized): it consumes the pending sheet
            // when it appears or when the request arrives.
            pendingBrowserSheet = sheet
            openBrowser()
        }
    }

    /// Presents a pending sheet once the Vault Browser window is up and key
    /// (called by `VaultBrowserWindow` on appear and when the pending sheet changes).
    func consumePendingBrowserSheetIfNeeded() {
        guard let sheet = pendingBrowserSheet else { return }
        pendingBrowserSheet = nil
        DispatchQueue.main.async { [weak self] in
            self?.presentBrowserSheet(sheet)
        }
    }

    private func presentBrowserSheet(_ sheet: BrowserPendingSheet) {
        switch sheet {
        case .changePassword: changePasswordPresented = true
        case .rotateRecoveryKey: rotateRecoveryKeyPresented = true
        case .changeServer: changeServerPresented = true
        }
    }

    var hasActiveModal: Bool {
        renameTarget != nil || newFolderPresented || deleteDialogPresented || moveSheetPresented
            || previewTarget != nil || versionHistoryTarget != nil || changePasswordPresented
            || rotateRecoveryKeyPresented || changeServerPresented
    }

    /// Forgets every node held for a sheet or dialog (called when the vault locks).
    func wipe() {
        renameTarget = nil
        newFolderPresented = false
        deleteTargets = []
        changePasswordPresented = false
        rotateRecoveryKeyPresented = false
        changeServerPresented = false
        pendingBrowserSheet = nil
        moveTargets = []
        previewTarget = nil
        versionHistoryTarget = nil
        wipeGeneration &+= 1
        DecodedThumbnailMemoryCache.clear()
        InMemoryVideoPosterExtractor.shared.clear()
    }
}

@main
struct SsyncMacApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate
    @ObservedObject private var viewModel = AppEnvironment.shared.viewModel
    @ObservedObject private var browser = AppEnvironment.shared.browserViewModel
    @ObservedObject private var preferences = AppEnvironment.shared.preferences
    @ObservedObject private var explorer = AppEnvironment.shared.explorer

    var body: some Scene {
        MenuBarExtra {
            RootView()
                .environmentObject(viewModel)
                .environmentObject(browser)
                .environmentObject(preferences)
                .environmentObject(explorer)
        } label: {
            MenuBarLabel(symbol: viewModel.menuBarSymbol, vm: viewModel)
        }
        .menuBarExtraStyle(.window)

        Window("sSync Vault", id: AppEnvironment.browserWindowID) {
            VaultBrowserWindow()
                .environmentObject(viewModel)
                .environmentObject(browser)
                .environmentObject(preferences)
                .environmentObject(explorer)
        }
        .defaultSize(width: 1040, height: 660)
        .windowResizability(.contentMinSize)
        .windowToolbarStyle(.unified)
        .defaultLaunchBehavior(.suppressed)
        .commands {
            CommandGroup(replacing: .newItem) {}
            ExplorerFileCommands(vm: viewModel, browser: browser, explorer: explorer)
            ExplorerEditCommands(vm: viewModel, browser: browser, explorer: explorer)
            ExplorerViewCommands(vm: viewModel, browser: browser, explorer: explorer)
            VaultCommands(vm: viewModel, browser: browser, explorer: explorer)
        }

        Window("Transfers", id: AppEnvironment.transfersWindowID) {
            TransfersWindow()
                .environmentObject(viewModel)
                .environmentObject(browser)
                .environmentObject(preferences)
                .environmentObject(explorer)
        }
        .defaultSize(width: 560, height: 420)
        .windowResizability(.contentMinSize)
        .defaultLaunchBehavior(.suppressed)
    }
}

/// The menu bar icon. Registers the window openers and brings up the Vault Browser when an upload has
/// duplicates to resolve (the Duplicate Resolution sheet lives on that window), even if it was closed.
private struct MenuBarLabel: View {
    let symbol: String
    @ObservedObject var vm: VaultViewModel
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        Image(systemName: symbol)
            .accessibilityLabel("sSync")
            .onAppear {
                let open = openWindow
                AppEnvironment.shared.openBrowserWindow = { openVaultBrowser(open) }
                AppEnvironment.shared.openTransfersWindow = { showTransfersWindow(open) }
            }
            .onChange(of: vm.pendingConflictBatch?.id) { _, id in
                if id != nil { openVaultBrowser(openWindow) }
            }
            .onChange(of: vm.screen) { _, screen in
                if screen != .unlocked { AppEnvironment.shared.explorer.wipe() }
            }
    }
}

/// File menu: upload, new folder, rename, delete, transfers.
private struct ExplorerFileCommands: Commands {
    @ObservedObject var vm: VaultViewModel
    @ObservedObject var browser: VaultBrowserViewModel
    @ObservedObject var explorer: ExplorerUIState

    private var unlocked: Bool { vm.screen == .unlocked && vm.pendingRecoveryKey == nil }
    private var hasModal: Bool { explorer.hasActiveModal || vm.pendingConflictBatch != nil }
    private var inFiles: Bool { unlocked && !hasModal && browser.section == .files }

    var body: some Commands {
        CommandGroup(after: .newItem) {
            Button("Upload Files…") {
                AppEnvironment.shared.openBrowserWindow?()
                UploadPanel.run(vm: vm, browser: browser)
            }
            .keyboardShortcut("u", modifiers: [.command, .shift])
            .disabled(!unlocked || hasModal || vm.isReadOnly)
            Button("New Folder…") {
                browser.section = .files
                explorer.newFolderPresented = true
            }
            .keyboardShortcut("n", modifiers: [.command, .shift])
            .disabled(!unlocked || hasModal || vm.isReadOnly)
            Divider()
            // Space, Return, ⌘A, ⌘X and ⌘⌫ are handled by `BrowserKeyMonitor` so text fields keep them.
            Button("Quick Look  (Space)") { explorer.preview(browser.selectedNode) }
                .disabled(!canQuickLook)
            Button("Version History…") {
                if let node = browser.selectedNode { explorer.versionHistoryTarget = .live(node) }
            }
            .keyboardShortcut("h", modifiers: [.command, .shift])
            .disabled(!inBrowserList || browser.selectedNode == nil)
            Button("Rename…") {
                if let node = browser.selectedNode { explorer.renameTarget = node }
            }
            .disabled(!inBrowserList || vm.isReadOnly || browser.selectedNode == nil)
            Button(moveTitle) { explorer.moveTargets = browser.selectedNodes }
                .keyboardShortcut("m", modifiers: [.command, .shift])
                .disabled(!inBrowserList || vm.isReadOnly || browser.selectedIDs.isEmpty)
            Button(exportTitle) {
                let nodes = browser.selectedNodes
                AppEnvironment.shared.openBrowserWindow?()
                ExportPanel.runMulti(nodes, vm: vm)
            }
            .keyboardShortcut("e", modifiers: [.command, .shift])
            .disabled(!inBrowserList || browser.selectedIDs.isEmpty)
            Button(deleteTitle) {
                explorer.deleteTargets = browser.selectedNodes
            }
            .disabled(!inFiles || vm.isReadOnly || browser.selectedIDs.isEmpty)
            Divider()
            Button("Show Transfers") { AppEnvironment.shared.openTransfersWindow?() }
                .keyboardShortcut("t", modifiers: [.command, .option])
        }
    }

    private var deleteTitle: String {
        browser.selectedIDs.count > 1
            ? "Move \(browser.selectedIDs.count) Items to Trash…  (⌘⌫)"
            : "Move to Trash…  (⌘⌫)"
    }

    private var inBrowserList: Bool {
        unlocked && !hasModal && (browser.section == .files || browser.section == .search)
    }

    private var canQuickLook: Bool {
        inBrowserList && explorer.previewTarget == nil && browser.selectedNode.map { !$0.isDirectory } == true
    }

    private var moveTitle: String {
        browser.selectedIDs.count > 1 ? "Move \(browser.selectedIDs.count) Items to…" : "Move to…"
    }

    private var exportTitle: String {
        browser.selectedIDs.count > 1 ? "Export \(browser.selectedIDs.count) Items…" : "Export…"
    }
}

/// Edit menu additions: Finder-style Select All, Cut and Move Items Here for vault items.
private struct ExplorerEditCommands: Commands {
    @ObservedObject var vm: VaultViewModel
    @ObservedObject var browser: VaultBrowserViewModel
    @ObservedObject var explorer: ExplorerUIState

    private var inFiles: Bool {
        vm.screen == .unlocked && vm.pendingRecoveryKey == nil && !explorer.hasActiveModal
            && vm.pendingConflictBatch == nil && browser.section == .files
    }

    var body: some Commands {
        CommandGroup(after: .pasteboard) {
            Divider()
            // ⌘X / ⌘A reach these through `BrowserKeyMonitor` while the file list (not a text field) is focused,
            // so the standard Cut / Select All keep working in text fields.
            Button("Cut Items  (⌘X)") { browser.cutSelection() }
                .disabled(!inFiles || vm.isReadOnly || browser.selectedIDs.isEmpty)
            Button(pasteTitle) { Task { await browser.pasteMoveIntoCurrentFolder() } }
                .keyboardShortcut("v", modifiers: [.command, .option])
                .disabled(!inFiles || vm.isReadOnly || !browser.canPasteMove)
            if !browser.cutNodeIDs.isEmpty {
                Button("Clear Cut Items") { browser.clearCut() }
            }
            Button("Select All Items  (⌘A)") { browser.selectAll() }
                .disabled(!inFiles || browser.items.isEmpty)
        }
    }

    private var pasteTitle: String {
        let n = browser.cutNodeIDs.count
        return n > 1 ? "Move \(n) Items Here" : "Move Item Here"
    }
}

/// View and Go commands: list/grid, inspector, history.
private struct ExplorerViewCommands: Commands {
    @ObservedObject var vm: VaultViewModel
    @ObservedObject var browser: VaultBrowserViewModel
    @ObservedObject var explorer: ExplorerUIState

    private var unlocked: Bool { vm.screen == .unlocked }

    var body: some Commands {
        CommandGroup(before: .toolbar) {
            Button("View as List") { browser.viewMode = .list }
                .keyboardShortcut("1")
                .disabled(!unlocked)
            Button("View as Grid") { browser.viewMode = .grid }
                .keyboardShortcut("2")
                .disabled(!unlocked)
            Divider()
            Button(explorer.inspectorVisible ? "Hide Inspector" : "Show Inspector") {
                explorer.inspectorVisible.toggle()
            }
            .keyboardShortcut("i", modifiers: [.command, .option])
            Divider()
        }
    }
}

/// Menu commands shown while the Vault Browser window is active.
private struct VaultCommands: Commands {
    @ObservedObject var vm: VaultViewModel
    @ObservedObject var browser: VaultBrowserViewModel
    @ObservedObject var explorer: ExplorerUIState

    private var inFiles: Bool {
        vm.screen == .unlocked && vm.pendingRecoveryKey == nil && !explorer.hasActiveModal
            && vm.pendingConflictBatch == nil && browser.section == .files
    }

    var body: some Commands {
        CommandMenu("Vault") {
            Button("Sync Now") { Task { await vm.syncNow() } }
                .keyboardShortcut("r", modifiers: [.command, .shift])
                .disabled(vm.screen != .unlocked || vm.pendingRecoveryKey != nil || vm.isSyncing)
            Button("Find…") { browser.section = .search }
                .keyboardShortcut("f")
                .disabled(vm.screen != .unlocked || vm.pendingRecoveryKey != nil || explorer.hasActiveModal)
            Button("Trash & Deleted History") { browser.section = .trash }
                .disabled(vm.screen != .unlocked || vm.pendingRecoveryKey != nil || explorer.hasActiveModal)
            Divider()
            // ⌘[, ⌘] and ⌘↑ are handled by `BrowserKeyMonitor` so text fields and non-Files panes are never hijacked.
            Button("Back  (⌘[)") { Task { await browser.goBack() } }
                .disabled(!inFiles || !browser.canGoBack)
            Button("Forward  (⌘])") { Task { await browser.goForward() } }
                .disabled(!inFiles || !browser.canGoForward)
            Button("Enclosing Folder  (⌘↑)") {
                Task { await browser.goUp() }
            }
            .disabled(!inFiles || browser.breadcrumbs.isEmpty)
            Divider()
            Button("Change Vault Password…") {
                explorer.requestBrowserSheet(.changePassword) {
                    AppEnvironment.shared.openBrowserWindow?()
                }
            }
            .disabled(vm.screen != .unlocked || vm.isBusy || vm.isReadOnly)
            Button("Rotate Recovery Key…") {
                explorer.requestBrowserSheet(.rotateRecoveryKey) {
                    AppEnvironment.shared.openBrowserWindow?()
                }
            }
            .disabled(vm.screen != .unlocked || vm.isBusy || vm.isReadOnly)
            Button("Lock Now") { Task { await vm.lockNow() } }
                .keyboardShortcut("l", modifiers: [.command, .control])
                .disabled(vm.screen != .unlocked)
        }
    }
}
