import AppKit
import SsyncMacCore
import SwiftUI

struct FilesPane: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState
    @State private var dropTargeted = false

    var body: some View {
        VStack(spacing: 0) {
            BreadcrumbBar()
            Divider()
            if vm.isReadOnly {
                ReadOnlyBanner().padding(.horizontal, 10).padding(.vertical, 6)
                Divider()
            }
            if vm.hasActiveTransfers || vm.isCheckingConflicts {
                UploadStrip()
                Divider()
            }
            if browser.selectedIDs.count > 1 {
                SelectionActionBar()
                Divider()
            }
            content
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .overlay { if dropTargeted { dropOverlay } }
            Divider()
            FilesStatusBar()
        }
        .navigationTitle(browser.currentFolderName)
        .toolbar { FilesToolbar() }
        .dropDestination(for: URL.self) { urls, _ in
            let files = urls.filter(\.isFileURL)
            guard !files.isEmpty, !vm.isReadOnly else { return false }
            UploadPanel.upload(files, vm: vm, browser: browser)
            return true
        } isTargeted: { dropTargeted = $0 && !vm.isReadOnly }
    }

    private var dropOverlay: some View {
        RoundedRectangle(cornerRadius: 8)
            .strokeBorder(Color.accentColor, lineWidth: 2)
            .background(Color.accentColor.opacity(0.06), in: RoundedRectangle(cornerRadius: 8))
            .overlay(alignment: .bottom) {
                Label("Upload to “\(browser.currentFolderName)”", systemImage: "arrow.up.doc")
                    .font(.callout.weight(.medium))
                    .padding(.horizontal, 10).padding(.vertical, 5)
                    .background(.regularMaterial, in: Capsule())
                    .padding(12)
            }
            .padding(4)
            .allowsHitTesting(false)
    }

    @ViewBuilder
    private var content: some View {
        if let error = browser.loadError {
            PaneMessage(
                symbol: "exclamationmark.triangle", title: "This folder could not be opened", detail: error,
                actionTitle: "Try Again"
            ) { Task { await browser.reloadCurrentFolder() } }
        } else if browser.items.isEmpty && browser.isLoading {
            ProgressView().controlSize(.small)
        } else if browser.items.isEmpty {
            if vm.isReadOnly {
                PaneMessage(
                    symbol: "folder", title: "“\(browser.currentFolderName)” is empty",
                    detail: "This server token is read-only, so nothing can be added here.")
            } else {
                PaneMessage(
                    symbol: "folder", title: "“\(browser.currentFolderName)” is empty",
                    detail: "Drop files or folders here, or upload them. Everything is encrypted on this Mac first.",
                    actionTitle: "Upload Files…"
                ) { UploadPanel.run(vm: vm, browser: browser) }
                .contextMenu { FolderBackgroundActions() }
            }
        } else if browser.viewMode == .grid {
            FilesGrid()
        } else {
            FilesList()
        }
    }
}

// MARK: - Toolbar

private struct FilesToolbar: ToolbarContent {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState

    var body: some ToolbarContent {
        ToolbarItemGroup(placement: .navigation) {
            ControlGroup {
                Button {
                    Task { await browser.goBack() }
                } label: {
                    Label("Back", systemImage: "chevron.left")
                }
                .disabled(!browser.canGoBack)
                .help("Back (⌘[)")
                Button {
                    Task { await browser.goForward() }
                } label: {
                    Label("Forward", systemImage: "chevron.right")
                }
                .disabled(!browser.canGoForward)
                .help("Forward (⌘])")
            }
            .controlGroupStyle(.navigation)
        }

        ToolbarItemGroup(placement: .primaryAction) {
            Picker("View", selection: $browser.viewMode) {
                Label("List", systemImage: "list.bullet").tag(BrowserViewMode.list)
                Label("Grid", systemImage: "square.grid.2x2").tag(BrowserViewMode.grid)
            }
            .pickerStyle(.segmented)
            .help("Show as list (⌘1) or grid (⌘2)")

            SortMenu()

            Button {
                explorer.newFolderPresented = true
            } label: {
                Label("New Folder", systemImage: "folder.badge.plus")
            }
            .disabled(vm.isReadOnly)
            .help(vm.isReadOnly ? ReadOnlyCopy.help : "New folder in “\(browser.currentFolderName)” (⇧⌘N)")

            Button {
                if let node = browser.selectedNode { explorer.renameTarget = node }
            } label: {
                Label("Rename", systemImage: "pencil")
            }
            .disabled(browser.selectedNode == nil || vm.isReadOnly)
            .help(vm.isReadOnly ? ReadOnlyCopy.help : "Rename the selected item")

            Button {
                explorer.moveTargets = browser.selectedNodes
            } label: {
                Label("Move to…", systemImage: "folder.badge.gearshape")
            }
            .disabled(browser.selectedIDs.isEmpty || vm.isReadOnly)
            .help(vm.isReadOnly ? ReadOnlyCopy.help : "Move the selected items to another folder (⇧⌘M)")

            Button {
                if let node = browser.selectedNode {
                    explorer.versionHistoryTarget = .live(node)
                }
            } label: {
                Label("Versions", systemImage: "clock.arrow.circlepath")
            }
            .disabled(browser.selectedNode == nil)
            .help("Inspect Version History and restore past versions (⇧⌘H)")

            Button {
                explorer.deleteTargets = browser.selectedNodes
            } label: {
                Label("Move to Trash", systemImage: "trash")
            }
            .disabled(browser.selectedIDs.isEmpty || vm.isReadOnly)
            .help(vm.isReadOnly ? ReadOnlyCopy.help : "Move the selected items to Trash (⌘⌫)")

            TransfersToolbarButton()

            Button {
                UploadPanel.run(vm: vm, browser: browser)
            } label: {
                Label("Upload…", systemImage: "arrow.up.doc")
            }
            .disabled(vm.isReadOnly)
            .help(vm.isReadOnly ? ReadOnlyCopy.help : "Upload files or folders to “\(browser.currentFolderName)” (⇧⌘U)")

            Button {
                explorer.inspectorVisible.toggle()
            } label: {
                Label("Inspector", systemImage: "sidebar.trailing")
            }
            .help(explorer.inspectorVisible ? "Hide Inspector (⌥⌘I)" : "Show Inspector (⌥⌘I)")
        }
    }
}

private struct SortMenu: View {
    @EnvironmentObject private var browser: VaultBrowserViewModel

    var body: some View {
        Menu {
            Picker("Sort By", selection: Binding(
                get: { browser.sortKey }, set: { k in Task { await browser.setSort(k) } }
            )) {
                ForEach(SortKey.allCases) { Text($0.label).tag($0) }
            }
            .pickerStyle(.inline)
            Picker("Order", selection: Binding(
                get: { browser.descending }, set: { d in Task { await browser.setDescending(d) } }
            )) {
                Text("Ascending").tag(false)
                Text("Descending").tag(true)
            }
            .pickerStyle(.inline)
        } label: {
            Label("Sort", systemImage: "arrow.up.arrow.down")
        }
        .help("Sort: \(browser.sortKey.label), \(browser.descending ? "descending" : "ascending")")
    }
}

/// Small circular gauge with `done/total` while files upload; opens the Transfers window.
struct TransfersToolbarButton: View {
    @EnvironmentObject private var vm: VaultViewModel
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        Button {
            showTransfersWindow(openWindow)
        } label: {
            if vm.hasActiveTransfers {
                let o = vm.overallTransferProgress
                HStack(spacing: 5) {
                    Gauge(value: o.fraction) { EmptyView() }
                        .gaugeStyle(.accessoryCircularCapacity)
                        .scaleEffect(0.32)
                        .frame(width: 16, height: 16)
                    Text("\(o.filesDone)/\(o.filesTotal)")
                        .font(.caption.monospacedDigit())
                }
                .accessibilityLabel("Transfers, \(o.filesDone) of \(o.filesTotal) files")
            } else {
                Label("Transfers", systemImage: "arrow.up.arrow.down.circle")
            }
        }
        .help("Show Transfers (⌥⌘T)")
    }
}

/// Upload entry points. Uploads from the browser go into the open folder (by id); elsewhere into the
/// upload folder preference. Duplicates always open the Duplicate Resolution sheet first.
@MainActor
enum UploadPanel {
    static func run(vm: VaultViewModel, browser: VaultBrowserViewModel?) {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = true
        panel.prompt = "Upload"
        if let browser, browser.isUnlocked {
            panel.message = "Choose files or folders to upload to “\(browser.currentFolderName)”"
        } else {
            panel.message = "Choose files or folders to upload to the vault"
        }
        WindowActivationCoordinator.shared.activateApp()
        guard panel.runModal() == .OK else { return }
        upload(panel.urls, vm: vm, browser: browser)
    }

    static func upload(_ urls: [URL], vm: VaultViewModel, browser: VaultBrowserViewModel?) {
        if let browser, browser.isUnlocked, browser.section == .files || browser.section == .search {
            let id = browser.currentFolderId
            let name = browser.currentFolderName
            Task { await vm.prepareUpload(urls, parentID: id, folderName: name) }
        } else {
            Task { await vm.upload(urls) }
        }
    }
}

// MARK: - Breadcrumbs

private struct BreadcrumbBar: View {
    @EnvironmentObject private var browser: VaultBrowserViewModel

    var body: some View {
        HStack(spacing: 4) {
            ScrollViewReader { proxy in
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 1) {
                        Crumb(title: "Vault", id: VaultNode.rootID, isLast: browser.breadcrumbs.isEmpty, symbol: "lock.shield")
                        ForEach(Array(browser.breadcrumbs.enumerated()), id: \.element.id) { i, node in
                            Image(systemName: "chevron.right")
                                .font(.system(size: 9, weight: .semibold))
                                .foregroundStyle(.tertiary)
                            Crumb(
                                title: node.displayName, id: node.id, isLast: i == browser.breadcrumbs.count - 1,
                                symbol: nil)
                        }
                        Color.clear.frame(width: 1).id("end")
                    }
                    .frame(height: 28)
                }
                .fixedSize(horizontal: false, vertical: true)
                .onChange(of: browser.currentFolderId) { _, _ in proxy.scrollTo("end", anchor: .trailing) }
            }
            if browser.isLoading { ProgressView().controlSize(.mini) }
        }
        .padding(.horizontal, 10)
        .frame(height: 28)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.bar)
        .clipped()
    }
}

private struct Crumb: View {
    @EnvironmentObject private var browser: VaultBrowserViewModel
    let title: String
    let id: String
    let isLast: Bool
    let symbol: String?
    @State private var hovering = false
    @State private var dropTargeted = false

    var body: some View {
        Button {
            if !isLast { Task { await browser.openFolder(id) } }
        } label: {
            HStack(spacing: 4) {
                if let symbol { Image(systemName: symbol).foregroundStyle(.secondary) }
                Text(title).lineLimit(1)
            }
            .font(.subheadline.weight(isLast ? .semibold : .regular))
            .foregroundStyle(isLast ? .primary : .secondary)
            .padding(.horizontal, 5).padding(.vertical, 2)
            .background(
                hovering && !isLast ? Color.primary.opacity(0.07) : .clear, in: RoundedRectangle(cornerRadius: 4)
            )
            .overlay(DropHighlight(active: dropTargeted, cornerRadius: 4))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { hovering = $0 }
        .help(isLast ? title : "Go to “\(title)” (drop items here to move them)")
        .vaultMoveDropTarget(folderID: id, isTargeted: $dropTargeted)
    }
}

// MARK: - Status bar

/// Finder-style footer: item count, selection, mount and sync state.
private struct FilesStatusBar: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel

    var body: some View {
        HStack(spacing: 8) {
            Text(itemsLabel)
            if !browser.selectedIDs.isEmpty {
                Text("·").foregroundStyle(.tertiary)
                Text(selectionLabel)
            }
            Spacer(minLength: 8)
            if browser.hasMore {
                Button("Load More") { Task { await browser.loadMore() } }
                    .buttonStyle(.link)
                    .disabled(browser.isLoading)
            }
            if vm.isServerOffline {
                OfflineBadge()
            } else {
                HStack(spacing: 4) {
                    Image(systemName: vm.isSyncing ? "arrow.triangle.2.circlepath" : "checkmark.icloud")
                    Text(vm.isSyncing ? "Syncing…" : "Synced")
                }
            }
            HStack(spacing: 4) {
                Image(systemName: vm.isMounted ? "externaldrive.fill.badge.checkmark" : "externaldrive")
                Text(vm.isMounted ? "Mounted" : "Not mounted")
            }
            .help(vm.isMounted ? vm.displayMountPath : "The vault is not mounted in Finder")
        }
        .font(.caption.monospacedDigit())
        .foregroundStyle(.secondary)
        .lineLimit(1)
        .padding(.horizontal, 12)
        .frame(height: 24)
        .background(.bar)
    }

    private var itemsLabel: String {
        if browser.total == 0 { return browser.isLoading ? "Loading…" : "No items" }
        if !browser.cutNodeIDs.isEmpty {
            return UserMessages.count(browser.total, "item") + " · \(browser.cutNodeIDs.count.formatted()) cut (⌥⌘V moves here)"
        }
        if browser.hasMore { return "\(browser.items.count.formatted()) of \(browser.total.formatted()) items" }
        return UserMessages.count(browser.total, "item")
    }

    private var selectionLabel: String {
        let n = browser.selectedIDs.count
        let bytes = browser.selectedTotalBytes
        return bytes > 0 ? "\(n.formatted()) selected, \(UserMessages.bytes(bytes))" : "\(n.formatted()) selected"
    }
}

/// Shown when 2+ items are selected.
private struct SelectionActionBar: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState

    var body: some View {
        let nodes = browser.selectedNodes
        let allPinned = !nodes.isEmpty && nodes.allSatisfy { $0.pin == .pinned }
        HStack(spacing: 8) {
            Text("\(nodes.count.formatted()) items selected")
                .font(.callout.weight(.medium))
                .monospacedDigit()
            if browser.selectedTotalBytes > 0 {
                Text(UserMessages.bytes(browser.selectedTotalBytes))
                    .font(.callout.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
            Spacer()
            Button {
                Task { for n in nodes { await browser.setPinned(n, pinned: !allPinned) } }
            } label: {
                Label(allPinned ? "Unpin" : "Pin", systemImage: allPinned ? "pin.slash" : "pin")
            }
            Button {
                explorer.moveTargets = nodes
            } label: {
                Label("Move to…", systemImage: "folder.badge.gearshape")
            }
            .disabled(vm.isReadOnly)
            .help("Move to another folder (⇧⌘M)")
            Button {
                ExportPanel.runMulti(nodes, vm: vm)
            } label: {
                Label("Export…", systemImage: "square.and.arrow.down")
            }
            .help("Export decrypted copies to a folder (⇧⌘E)")
            Button(role: .destructive) {
                explorer.deleteTargets = nodes
            } label: {
                Label("Move to Trash…", systemImage: "trash")
            }
            .disabled(vm.isReadOnly)
            Button("Deselect") { browser.clearSelection() }
        }
        .controlSize(.small)
        .padding(.horizontal, 12)
        .padding(.vertical, 6)
        .background(Color.accentColor.opacity(0.06))
    }
}

// MARK: - List

private struct FilesList: View {
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState
    @State private var paginationScheduled = false

    private var selection: Binding<Set<VaultNode.ID>> {
        Binding(get: { browser.selectedIDs }, set: { browser.setSelection($0) })
    }

    var body: some View {
        Table(of: VaultNode.self, selection: selection) {
            TableColumn("Name") { node in
                ListNameCell(node: node, cut: browser.cutNodeIDs.contains(node.id))
                    .onAppear { loadMoreIfLast(node) }
            }
            .width(min: 220, ideal: 380)
            TableColumn("Date Modified") { node in
                Text(Format.shortDate(node.modified)).foregroundStyle(.secondary).monospacedDigit()
                    .opacity(browser.cutNodeIDs.contains(node.id) ? 0.5 : 1)
            }
            .width(min: 120, ideal: 160)
            TableColumn("Size") { node in
                Text(Format.size(node)).foregroundStyle(.secondary).monospacedDigit()
                    .frame(maxWidth: .infinity, alignment: .trailing)
                    .opacity(browser.cutNodeIDs.contains(node.id) ? 0.5 : 1)
            }
            .width(min: 64, ideal: 84)
            TableColumn("Kind") { node in
                Text(Format.kind(node)).foregroundStyle(.secondary).lineLimit(1)
                    .opacity(browser.cutNodeIDs.contains(node.id) ? 0.5 : 1)
            }
            .width(min: 80, ideal: 120)
        } rows: {
            ForEach(browser.items) { node in
                TableRow(node)
                    .draggable(dragPayload(for: node))
            }
        }
        .contextMenu(forSelectionType: VaultNode.ID.self) { ids in
            let nodes = browser.items.filter { ids.contains($0.id) }
            if nodes.count == 1, let node = nodes.first {
                NodeActions(node: node)
            } else if nodes.count > 1 {
                MultiNodeActions(nodes: nodes)
            } else {
                FolderBackgroundActions()
            }
        } primaryAction: { ids in
            if ids.count == 1, let id = ids.first, let node = browser.items.first(where: { $0.id == id }) {
                if node.isDirectory {
                    Task { await browser.open(node) }
                } else {
                    browser.select(node)
                    explorer.preview(node)
                }
            }
        }
    }

    private func dragPayload(for node: VaultNode) -> String {
        let ids =
            browser.selectedIDs.contains(node.id) && browser.selectedIDs.count > 1
            ? browser.selectedNodes.map(\.id) : [node.id]
        return NodeDragPayload.encode(ids)
    }

    private func loadMoreIfLast(_ node: VaultNode) {
        guard browser.hasMore, !browser.isLoading, !paginationScheduled, node.id == browser.items.last?.id else {
            return
        }
        paginationScheduled = true
        DispatchQueue.main.async {
            Task { @MainActor in
                await browser.loadMore()
                paginationScheduled = false
            }
        }
    }
}

// MARK: - Grid

private struct FilesGrid: View {
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState

    var body: some View {
        ScrollView {
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 142, maximum: 184), spacing: 14)], spacing: 14) {
                ForEach(browser.items) { node in
                    GridCell(node: node, selected: browser.selectedIDs.contains(node.id))
                        .opacity(browser.cutNodeIDs.contains(node.id) ? 0.5 : 1)
                        .onTapGesture(count: 2) {
                            if node.isDirectory {
                                Task { await browser.open(node) }
                            } else {
                                browser.select(node)
                                explorer.preview(node)
                            }
                        }
                        .onTapGesture { click(node) }
                        .vaultDraggable(node)
                        .contextMenu {
                            if browser.selectedIDs.count > 1 && browser.selectedIDs.contains(node.id) {
                                MultiNodeActions(nodes: browser.selectedNodes)
                            } else {
                                NodeActions(node: node)
                            }
                        }
                        .onAppear {
                            if browser.hasMore, !browser.isLoading, node.id == browser.items.last?.id {
                                DispatchQueue.main.async {
                                    Task { @MainActor in await browser.loadMore() }
                                }
                            }
                        }
                }
            }
            .padding(14)
        }
        .background {
            // Clicking empty space clears the selection, like Finder.
            Color.clear
                .contentShape(Rectangle())
                .onTapGesture { browser.clearSelection() }
                .contextMenu { FolderBackgroundActions() }
        }
    }

    private func click(_ node: VaultNode) {
        let flags = NSEvent.modifierFlags
        if flags.contains(.command) {
            browser.toggleSelection(node)
        } else if flags.contains(.shift) {
            browser.extendSelection(to: node)
        } else {
            browser.select(node)
        }
    }
}

private struct GridCell: View {
    @EnvironmentObject private var browser: VaultBrowserViewModel
    let node: VaultNode
    let selected: Bool
    @State private var hovering = false
    @State private var dropTargeted = false

    private var badgeLabel: String? {
        if node.isDirectory { return nil }
        let ext = node.fileExtension.uppercased()
        if !ext.isEmpty && ext.count <= 5 { return ext }
        if node.isVideo { return "VIDEO" }
        if node.isImage { return "IMG" }
        return nil
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            ZStack {
                if let data = browser.thumbnail(for: node),
                    let image = DecodedThumbnailMemoryCache.image(
                        for: node, data: data, browser: browser, maxPixelSize: 512)
                {
                    GeometryReader { geo in
                        Image(nsImage: image)
                            .resizable()
                            .aspectRatio(contentMode: .fill)
                            .frame(width: max(1, geo.size.width), height: max(1, geo.size.height))
                            .clipped()
                    }
                } else if node.isVideo {
                    LinearGradient(
                        colors: [Color(red: 0.11, green: 0.13, blue: 0.20), Color(red: 0.06, green: 0.07, blue: 0.11)],
                        startPoint: .topLeading, endPoint: .bottomTrailing
                    )
                } else {
                    Color.primary.opacity(node.isDirectory ? 0.045 : 0.035)
                    NodeIcon(node: node, size: node.isDirectory ? 58 : 50)
                }

                if node.isVideo {
                    Circle()
                        .fill(.black.opacity(0.58))
                        .frame(width: 36, height: 36)
                        .overlay(
                            Image(systemName: "play.fill")
                                .font(.system(size: 14, weight: .bold))
                                .foregroundStyle(.white)
                                .offset(x: 1)
                        )
                        .overlay(Circle().strokeBorder(.white.opacity(0.28), lineWidth: 1))
                }
            }
            .frame(height: 112)
            .frame(maxWidth: .infinity)
            .clipShape(RoundedRectangle(cornerRadius: 10))
            .overlay(
                RoundedRectangle(cornerRadius: 10)
                    .strokeBorder(
                        selected ? Color.accentColor : Color.primary.opacity(hovering ? 0.18 : 0.08),
                        lineWidth: selected ? 2.5 : 1
                    )
            )
            .overlay(DropHighlight(active: dropTargeted, cornerRadius: 10))
            .overlay(alignment: .topLeading) {
                if let badgeLabel, node.isImage || node.isVideo || node.isPDF {
                    Text(badgeLabel)
                        .font(.system(size: 9, weight: .bold, design: .rounded))
                        .foregroundStyle(.white)
                        .padding(.horizontal, 5)
                        .padding(.vertical, 2)
                        .background(.black.opacity(0.55), in: Capsule())
                        .padding(6)
                }
            }
            .overlay(alignment: .topTrailing) {
                NodeStateBadges(node: node, compact: true)
                    .font(.caption)
                    .padding(6)
            }
            .overlay(alignment: .bottomTrailing) {
                if node.isVideo && node.durationMs > 0 {
                    Text(UserMessages.duration(ms: node.durationMs))
                        .font(.system(size: 10, weight: .semibold).monospacedDigit())
                        .foregroundStyle(.white)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(.black.opacity(0.65), in: Capsule())
                        .padding(6)
                }
            }
            .task(id: "\(node.id):\(node.mtimeMs):\(node.size):\(node.hasThumb)") {
                if node.hasThumb {
                    await browser.loadThumbnail(for: node)
                } else if node.isVideo || node.isImage {
                    await InMemoryVideoPosterExtractor.shared.loadIfNeeded(for: node, browser: browser)
                }
            }

            VStack(alignment: .leading, spacing: 2) {
                Text(node.displayName)
                    .font(.callout.weight(.medium))
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .foregroundStyle(selected ? Color.accentColor : .primary)
                HStack(spacing: 4) {
                    Text(node.isDirectory ? "Folder" : UserMessages.bytes(node.size))
                    if !node.isDirectory, node.width > 0, node.height > 0 {
                        Text("·")
                        Text("\(node.width)×\(node.height)")
                    }
                }
                .font(.caption2.monospacedDigit())
                .foregroundStyle(.secondary)
                .lineLimit(1)
            }
            .padding(.horizontal, 2)
        }
        .padding(7)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            selected ? Color.accentColor.opacity(0.11) : (hovering ? Color.primary.opacity(0.04) : .clear),
            in: RoundedRectangle(cornerRadius: 12)
        )
        .contentShape(Rectangle())
        .onHover { hovering = $0 }
        .modifier(FolderDropIfDirectory(node: node, isTargeted: $dropTargeted))
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}

// MARK: - Upload progress

/// Compact live progress above the list while files upload.
private struct UploadStrip: View {
    @EnvironmentObject private var vm: VaultViewModel
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        let o = vm.overallTransferProgress
        HStack(spacing: 10) {
            if vm.isCheckingConflicts && !vm.hasActiveTransfers {
                ProgressView().controlSize(.small)
                Text("Checking for duplicates…").font(.callout)
                Spacer()
            } else {
                Image(systemName: symbol).foregroundStyle(vm.isTransfersPaused ? Color.orange : .secondary)
                VStack(alignment: .leading, spacing: 3) {
                    HStack(spacing: 6) {
                        Text(headline)
                            .font(.callout)
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Spacer(minLength: 6)
                        Text(detail(o))
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                    ProgressView(value: o.fraction).controlSize(.small)
                }
                PauseResumeButton()
                    .labelStyle(.iconOnly)
                    .buttonStyle(.borderless)
                Button("Details…") { showTransfersWindow(openWindow) }
                    .controlSize(.small)
                Button {
                    Task { await vm.cancelAllTransfers() }
                } label: {
                    Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
                }
                .buttonStyle(.borderless)
                .help("Cancel all transfers")
                .accessibilityLabel("Cancel all transfers")
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 7)
        .background(.bar)
    }

    private var current: UploadTransferItem? { vm.transfers.first { $0.status.isActive } }

    private var symbol: String {
        if vm.isTransfersPaused { return "pause.circle" }
        return current?.isExport == true ? "arrow.down.circle" : "arrow.up.circle"
    }

    private var headline: String {
        if let c = current {
            let verb = c.isExport ? "Exporting" : "Uploading"
            return "\(verb) “\(c.fileName)”" + (vm.isTransfersPaused ? " · pausing after this item" : "")
        }
        if vm.isTransfersPaused {
            return "Transfers paused · \(UserMessages.count(UInt64(vm.pausedQueuedCount), "item")) waiting"
        }
        return "Transferring…"
    }

    private func detail(_ o: TransferOverview) -> String {
        var parts = ["\(o.filesDone)/\(o.filesTotal)", UserMessages.percent(o.fraction)]
        let rate = UserMessages.rate(o.bytesPerSecond)
        if !rate.isEmpty { parts.append(rate) }
        let eta = UserMessages.eta(o.etaSeconds)
        if !eta.isEmpty { parts.append(eta) }
        return parts.joined(separator: " · ")
    }
}

// MARK: - Name cell, drag and drop, offline badge

/// Name column of the list: icon, name, badges; dimmed while cut; a drag source and (for folders) a drop target.
private struct ListNameCell: View {
    let node: VaultNode
    let cut: Bool
    @State private var dropTargeted = false

    var body: some View {
        HStack(spacing: 8) {
            NodeIcon(node: node, size: 18)
            Text(node.displayName).lineLimit(1).truncationMode(.middle)
            Spacer(minLength: 4)
            NodeStateBadges(node: node, compact: true).font(.caption)
        }
        .opacity(cut ? 0.5 : 1)
        .padding(.horizontal, 2)
        .overlay(DropHighlight(active: dropTargeted, cornerRadius: 4).padding(-2))
        .modifier(FolderDropIfDirectory(node: node, isTargeted: $dropTargeted))
    }
}

/// Subtle accent ring shown while a drag hovers a valid folder.
struct DropHighlight: View {
    let active: Bool
    var cornerRadius: CGFloat = 6

    var body: some View {
        RoundedRectangle(cornerRadius: cornerRadius)
            .strokeBorder(Color.accentColor, lineWidth: 2)
            .background(Color.accentColor.opacity(0.10), in: RoundedRectangle(cornerRadius: cornerRadius))
            .opacity(active ? 1 : 0)
            .allowsHitTesting(false)
    }
}

/// Makes folders accept vault-node drops; files are left alone.
private struct FolderDropIfDirectory: ViewModifier {
    let node: VaultNode
    @Binding var isTargeted: Bool

    func body(content: Content) -> some View {
        if node.isDirectory {
            content.vaultMoveDropTarget(folderID: node.id, isTargeted: $isTargeted)
        } else {
            content
        }
    }
}

private struct VaultDraggable: ViewModifier {
    @EnvironmentObject private var browser: VaultBrowserViewModel
    let node: VaultNode

    func body(content: Content) -> some View {
        content.draggable(payload) {
            HStack(spacing: 6) {
                NodeIcon(node: node, size: 28)
                Text(count > 1 ? "\(count.formatted()) items" : node.displayName)
                    .font(.callout)
                    .lineLimit(1)
            }
            .padding(6)
            .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 6))
        }
    }

    /// Dragging a selected item drags the whole selection, like Finder.
    private var ids: [String] {
        browser.selectedIDs.contains(node.id) && browser.selectedIDs.count > 1
            ? browser.selectedNodes.map(\.id) : [node.id]
    }

    private var count: Int { ids.count }
    private var payload: String { NodeDragPayload.encode(ids) }
}

private struct VaultMoveDropTarget: ViewModifier {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    let folderID: String
    @Binding var isTargeted: Bool

    func body(content: Content) -> some View {
        content.dropDestination(for: String.self) { strings, _ in
            guard !vm.isReadOnly, let ids = strings.lazy.compactMap(NodeDragPayload.decode).first else { return false }
            guard !ids.contains(folderID) else { return false }
            Task { await browser.moveDropped(ids: ids, to: folderID) }
            return true
        } isTargeted: { isTargeted = $0 && !vm.isReadOnly }
    }
}

extension View {
    /// Lets the node be dragged onto folders in the Vault Browser (private `ssync-move-nodes:` payload).
    func vaultDraggable(_ node: VaultNode) -> some View { modifier(VaultDraggable(node: node)) }

    /// Accepts dragged vault nodes and moves them into `folderID`.
    func vaultMoveDropTarget(folderID: String, isTargeted: Binding<Bool>) -> some View {
        modifier(VaultMoveDropTarget(folderID: folderID, isTargeted: isTargeted))
    }
}

/// Small "Offline" warning with a Retry action, shown when the server could not be reached.
struct OfflineBadge: View {
    @EnvironmentObject private var vm: VaultViewModel

    var body: some View {
        HStack(spacing: 4) {
            Image(systemName: "wifi.exclamationmark").foregroundStyle(.orange)
            Text("Offline")
            Button("Retry") { Task { await vm.retryServerConnection() } }
                .buttonStyle(.link)
                .disabled(vm.isSyncing || vm.isBusy)
        }
        .help("The server could not be reached. Local browsing still works; changes sync when it is back.")
        .accessibilityElement(children: .combine)
        .accessibilityLabel("Server offline")
    }
}
