import SsyncMacCore
import SwiftUI

/// The main window: setup / unlock when locked, a three-column browser when unlocked.
struct VaultBrowserWindow: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState

    var body: some View {
        Group {
            if let recovery = vm.pendingRecoveryKey {
                GateContainer { RecoveryKeyView(result: recovery) }
            } else {
                switch vm.screen {
                case .unlocked:
                    BrowserSplitView()
                        .task(id: browser.currentFolderId) {
                            await vm.setDurableFocus(browser.currentFolderId)
                        }
                case .connecting:
                    ProgressView("Starting sSync…").frame(maxWidth: .infinity, maxHeight: .infinity)
                case .setup:
                    GateContainer { SetupView() }
                case .locked, .recoveryRequired:
                    GateContainer { LockedView() }
                case .helperUnavailable(let message):
                    GateContainer { HelperUnavailableView(message: message) }
                }
            }
        }
        .frame(minWidth: 760, minHeight: 460)
        .trackStandardWindow(.browser)
        .sheet(item: $vm.pendingConflictBatch) { batch in
            UploadConflictSheet(batch: batch)
        }
        .sheet(isPresented: $explorer.changePasswordPresented) {
            ChangePasswordSheet()
        }
        .sheet(isPresented: $explorer.rotateRecoveryKeyPresented) {
            RotateRecoveryKeySheet()
        }
        .sheet(isPresented: $explorer.changeServerPresented) {
            ChangeServerSheet()
        }
        .explorerDialogs()
        .onAppear {
            BrowserKeyMonitor.install()
            explorer.consumePendingBrowserSheetIfNeeded()
        }
        .onChange(of: explorer.pendingBrowserSheet) { _, _ in
            explorer.consumePendingBrowserSheetIfNeeded()
        }
        .onChange(of: browser.isUnlocked) { _, unlocked in
            if !unlocked { DecodedThumbnailMemoryCache.clear() }
        }
        .onChange(of: explorer.wipeGeneration) { _, _ in
            DecodedThumbnailMemoryCache.clear()
        }
    }
}

/// Centers a menu-bar-sized page (setup, unlock, error) in the window, with the shared message banners.
private struct GateContainer<Content: View>: View {
    @ViewBuilder var content: Content

    var body: some View {
        ScrollView {
            VStack(spacing: 12) {
                MessagesView().padding(.horizontal, -14)
                content
            }
            .frame(width: 400)
            .padding(28)
            .background(.background, in: RoundedRectangle(cornerRadius: 12))
            .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(.separator))
            .padding(.vertical, 40)
            .frame(maxWidth: .infinity)
        }
        .background(.windowBackground)
    }
}

private struct BrowserSplitView: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState
    @State private var columns: NavigationSplitViewVisibility = .all

    var body: some View {
        NavigationSplitView(columnVisibility: $columns) {
            BrowserSidebar()
                .navigationSplitViewColumnWidth(min: 190, ideal: 210, max: 260)
        } detail: {
            // Avoid SwiftUI's `.inspector(isPresented:)` on `NavigationSplitView`: on macOS 27
            // collapsing its `NSSplitViewItem` (e.g. clearing selection when opening a folder)
            // triggers an AppKit AutoLayout constraint-update loop and crashes (`NSGenericException`).
            HStack(spacing: 0) {
                VStack(spacing: 0) {
                    if vm.currentError != nil || vm.infoMessage != nil {
                        MessagesView().padding(.bottom, 8)
                        Divider()
                    }
                    detail
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                if inspectorShown {
                    Divider()
                    inspectorContent
                        .frame(width: 290)
                        .frame(maxHeight: .infinity)
                        .background(.background)
                }
            }
        }
    }

    private var inspectorShown: Bool {
        explorer.inspectorVisible && !browser.selectedIDs.isEmpty
            && (browser.section == .files || browser.section == .search)
    }

    @ViewBuilder
    private var inspectorContent: some View {
        if let node = browser.selectedNode {
            InspectorPane(node: node)
        } else if browser.selectedIDs.count > 1 {
            MultiSelectionInspector(nodes: browser.selectedNodes)
        } else {
            PaneMessage(symbol: "info.circle", title: "No Selection", detail: "Select an item to see its details.")
        }
    }

    @ViewBuilder
    private var detail: some View {
        switch browser.section {
        case .files: FilesPane()
        case .search: SearchPane()
        case .pins: PinsPane()
        case .trash: TrashPane()
        case .storage: StoragePane()
        }
    }
}

private struct BrowserSidebar: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel

    var body: some View {
        List(selection: Binding(get: { Optional(browser.section) }, set: { if let s = $0 { browser.section = s } })) {
            Section {
                ForEach(BrowserSection.allCases) { section in
                    Label(section.title, systemImage: section.symbol)
                        .badge(sidebarBadge(for: section))
                        .accessibilityIdentifier("browser-section-\(section.rawValue)")
                        .tag(section)
                }
            }
        }
        .listStyle(.sidebar)
        .safeAreaInset(edge: .bottom, spacing: 0) { SidebarFooter() }
    }

    private func sidebarBadge(for section: BrowserSection) -> Text? {
        switch section {
        case .pins where browser.pinCount > 0: Text(browser.pinCount.formatted())
        case .trash where browser.trashCount > 0: Text(browser.trashCount.formatted())
        default: nil
        }
    }
}

private struct SidebarFooter: View {
    @EnvironmentObject private var vm: VaultViewModel

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Divider()
            HStack(spacing: 6) {
                Image(systemName: vm.isMounted ? "externaldrive.fill.badge.checkmark" : "externaldrive")
                    .foregroundStyle(vm.isMounted ? .green : .secondary)
                VStack(alignment: .leading, spacing: 0) {
                    Text(vm.isMounted ? "Mounted" : "Not mounted").font(.caption.weight(.medium))
                    Text(vm.isSyncing ? "Syncing…" : "seq \(vm.status?.headSeq ?? 0)")
                        .font(.caption2.monospacedDigit())
                        .foregroundStyle(.secondary)
                }
                Spacer(minLength: 0)
                if let busy = vm.busyAction {
                    ProgressView().controlSize(.small).help(busy)
                }
            }
            if vm.isServerOffline {
                OfflineBadge().font(.caption)
            }
            HStack(spacing: 6) {
                Button {
                    Task { await vm.syncNow() }
                } label: {
                    Label("Sync Now", systemImage: "arrow.clockwise").frame(maxWidth: .infinity)
                }
                .disabled(vm.isSyncing || vm.isBusy)
                .help("Fetch changes from the server")
                Button {
                    Task { await vm.lockNow() }
                } label: {
                    Label("Lock", systemImage: "lock").frame(maxWidth: .infinity)
                }
                .help("Lock the vault and forget its keys")
            }
            .controlSize(.small)
        }
        .padding(.horizontal, 12)
        .padding(.bottom, 10)
    }
}
