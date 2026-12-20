import AppKit
import SsyncMacCore
import SwiftUI
import UniformTypeIdentifiers

/// Decoded `NSImage` cache keyed by `<generation>:<nodeID>` so 60fps trackpad scrolling never
/// re-decodes JPEGs synchronously on the main thread during `NSTableView` / `LazyVGrid` layout passes.
/// Automatically invalidated whenever `currentGeneration` changes (such as on lock or wipe).
@MainActor
enum DecodedThumbnailMemoryCache {
    private static let cache: NSCache<NSString, NSImage> = {
        let c = NSCache<NSString, NSImage>()
        c.countLimit = 400
        return c
    }()
    private static var trackedGeneration: UInt64 = 0

    static func image(for node: VaultNode, data: Data, browser: VaultBrowserViewModel, maxPixelSize: Int = 320) -> NSImage? {
        guard browser.isUnlocked else {
            clear()
            return nil
        }
        let gen = browser.currentGeneration
        if gen != trackedGeneration {
            trackedGeneration = gen
            cache.removeAllObjects()
        }
        let key = "\(gen):\(maxPixelSize):\(node.id):\(node.mtimeMs):\(node.size):\(data.hashValue)" as NSString
        if let cached = cache.object(forKey: key) {
            return cached
        }
        guard let decoded = InMemoryImageDecoder.decode(data, maxPixelSize: maxPixelSize) else {
            return nil
        }
        cache.setObject(decoded, forKey: key)
        return decoded
    }

    static func clear() {
        cache.removeAllObjects()
    }
}

/// Thumbnail when the node has one (loaded lazily into the in-memory cache), otherwise a type icon.
struct NodeIcon: View {
    @EnvironmentObject private var browser: VaultBrowserViewModel
    let node: VaultNode
    var size: CGFloat = 20

    var body: some View {
        Group {
            if let data = browser.thumbnail(for: node),
                let image = DecodedThumbnailMemoryCache.image(
                    for: node, data: data, browser: browser, maxPixelSize: max(64, Int(size * 3)))
            {
                Image(nsImage: image)
                    .resizable()
                    .aspectRatio(contentMode: .fill)
                    .frame(width: max(1, size), height: max(1, size))
                    .clipShape(RoundedRectangle(cornerRadius: max(2, size / 8)))
            } else {
                Image(systemName: node.symbolName)
                    .font(.system(size: max(8, size * 0.7)))
                    .foregroundStyle(node.isDirectory ? Color.accentColor : .secondary)
                    .frame(width: max(1, size), height: max(1, size))
            }
        }
        .task(id: "\(node.id):\(node.mtimeMs):\(node.size):\(node.hasThumb)") {
            if node.hasThumb {
                await browser.loadThumbnail(for: node)
            } else if node.isVideo || node.isImage {
                await InMemoryVideoPosterExtractor.shared.loadIfNeeded(for: node, browser: browser)
            }
        }
        .accessibilityHidden(true)
    }
}

/// Pin / local state, shown as icon + text so colour never carries the meaning alone.
struct NodeStateBadges: View {
    let node: VaultNode
    var compact = false

    var body: some View {
        HStack(spacing: 6) {
            switch node.pin {
            case .pinned: badge("Pinned", "pin.fill", .orange)
            case .inherited: badge("Pinned by folder", "pin", .orange)
            case .none: EmptyView()
            }
            if !node.isDirectory {
                switch node.local {
                case .full: badge("On device", "checkmark.circle.fill", .green)
                case .partial: badge("Partial", "circle.lefthalf.filled", .secondary)
                case .none: EmptyView()
                }
            }
        }
    }

    @ViewBuilder
    private func badge(_ text: String, _ symbol: String, _ color: Color) -> some View {
        if compact {
            Image(systemName: symbol).foregroundStyle(color).help(text).accessibilityLabel(text)
        } else {
            Label(text, systemImage: symbol)
                .labelStyle(.titleAndIcon)
                .font(.caption)
                .foregroundStyle(color)
        }
    }
}

/// Context-menu actions for a single node.
struct NodeActions: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState
    let node: VaultNode
    var showOpen = true
    var showInFolder = false

    var body: some View {
        if showOpen && node.isDirectory {
            Button("Open") { Task { await browser.open(node) } }
        }
        if !node.isDirectory {
            Button("Quick Preview") { explorer.preview(node) }
        }
        Button("Version History…") { explorer.versionHistoryTarget = .live(node) }
        if showInFolder {
            Button("Show in Folder") { Task { await browser.openContainingFolder(node) } }
        }
        Divider()
        Button("Rename…") { explorer.renameTarget = node }
            .disabled(vm.isReadOnly)
        Button("Move to…") { explorer.moveTargets = [node] }
            .disabled(vm.isReadOnly)
        if browser.section == .files && !vm.isReadOnly {
            Button("Cut") { browser.select(node); browser.cutSelection() }
            if browser.canPasteMove {
                Button(PasteTitle.title(browser)) { Task { await browser.pasteMoveIntoCurrentFolder() } }
            }
            if node.isDirectory && !browser.cutNodes.isEmpty
                && MoveValidation.problem(moving: browser.cutNodes, into: node.id) == nil
            {
                Button("Move \(PasteTitle.count(browser)) Into “\(node.displayName)”") {
                    Task {
                        if await browser.moveDropped(ids: browser.cutNodes.map(\.id), to: node.id) { browser.clearCut() }
                    }
                }
            }
        }
        Divider()
        Button(node.pin == .pinned ? "Unpin" : "Keep Offline (Pin)") { Task { await browser.togglePin(node) } }
        if !node.isDirectory {
            Button("Export Copy…") { ExportPanel.run(node, browser: browser) }
        }
        Button(node.isDirectory ? "Export Folder…" : "Export to Folder…") { ExportPanel.runMulti([node], vm: vm) }
        if vm.isMounted {
            Button("Reveal in Mounted Folder") { Task { await browser.revealInMount(node) } }
        }
        Divider()
        Button("Move “\(node.displayName)” to Trash…", role: .destructive) { explorer.deleteTargets = [node] }
            .disabled(vm.isReadOnly)
    }
}

/// Context-menu actions for several selected nodes.
struct MultiNodeActions: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState
    let nodes: [VaultNode]

    var body: some View {
        let allPinned = nodes.allSatisfy { $0.pin == .pinned }
        Button("Move \(nodes.count) Items to…") { explorer.moveTargets = nodes }
            .disabled(vm.isReadOnly)
        if browser.section == .files && !vm.isReadOnly {
            Button("Cut \(nodes.count) Items") {
                browser.setSelection(Set(nodes.map(\.id)))
                browser.cutSelection()
            }
            if browser.canPasteMove {
                Button(PasteTitle.title(browser)) { Task { await browser.pasteMoveIntoCurrentFolder() } }
            }
        }
        Button("Export \(nodes.count) Items…") { ExportPanel.runMulti(nodes, vm: vm) }
        Divider()
        Button(allPinned ? "Unpin \(nodes.count) Items" : "Keep \(nodes.count) Items Offline (Pin)") {
            Task { for n in nodes { await browser.setPinned(n, pinned: !allPinned) } }
        }
        Divider()
        Button("Move \(nodes.count) Items to Trash…", role: .destructive) { explorer.deleteTargets = nodes }
            .disabled(vm.isReadOnly)
    }
}

/// Context menu on empty space in a folder.
struct FolderBackgroundActions: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState

    var body: some View {
        Button("New Folder…") { explorer.newFolderPresented = true }
            .disabled(vm.isReadOnly)
        Button("Upload Files…") { UploadPanel.run(vm: vm, browser: browser) }
            .disabled(vm.isReadOnly)
        if !browser.cutNodeIDs.isEmpty && !vm.isReadOnly {
            Divider()
            Button(PasteTitle.title(browser)) { Task { await browser.pasteMoveIntoCurrentFolder() } }
                .disabled(!browser.canPasteMove)
            Button("Clear Cut Items") { browser.clearCut() }
        }
        if !browser.items.isEmpty {
            Button("Select All") { browser.selectAll() }
        }
        Divider()
        Button("Sync Now") { Task { await vm.syncNow() } }
            .disabled(vm.isSyncing)
    }
}

/// Attaches the rename and new-folder sheets and the delete confirmation driven by `ExplorerUIState`.
struct ExplorerDialogs: ViewModifier {
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState

    func body(content: Content) -> some View {
        content
            .sheet(item: $explorer.renameTarget) { node in
                RenameNodeSheet(node: node)
            }
            .sheet(isPresented: $explorer.newFolderPresented) {
                NewFolderSheet()
            }
            .sheet(isPresented: $explorer.moveSheetPresented) {
                MoveNodesSheet(nodes: explorer.moveTargets)
            }
            .sheet(item: $explorer.previewTarget) { node in
                MediaLightboxSheet(initial: node)
            }
            .sheet(item: $explorer.versionHistoryTarget) { subject in
                VersionHistorySheet(subject: subject)
            }
            .confirmationDialog(
                deleteTitle, isPresented: $explorer.deleteDialogPresented, titleVisibility: .visible
            ) {
                let targets = explorer.deleteTargets
                Button(deleteButton(targets), role: .destructive) {
                    Task { await browser.trashNodes(targets) }
                }
                Button("Cancel", role: .cancel) {}
            } message: {
                Text(deleteMessage)
            }
    }

    private var deleteTitle: String {
        let t = explorer.deleteTargets
        return t.count == 1 ? "Move “\(t[0].displayName)” to Trash?" : "Move \(t.count.formatted()) items to Trash?"
    }

    private func deleteButton(_ t: [VaultNode]) -> String {
        t.count == 1 ? "Move “\(t[0].displayName)” to Trash" : "Move \(t.count.formatted()) Items to Trash"
    }

    private var deleteMessage: String {
        let t = explorer.deleteTargets
        let folders = t.contains(where: \.isDirectory)
        let what = folders
            ? (t.count == 1 ? "This folder and everything in it" : "These items, including folder contents,")
            : (t.count == 1 ? "This file" : "These files")
        return "\(what) will be moved to Trash across your devices. You can put them back from Trash, or inspect and restore past versions even after Empty Trash."
    }
}

extension View {
    func explorerDialogs() -> some View { modifier(ExplorerDialogs()) }
}

/// Asks where to save a decrypted copy. Nothing is written unless the user picks a place.
@MainActor
enum ExportPanel {
    static func run(_ node: VaultNode, browser: VaultBrowserViewModel) {
        let panel = NSSavePanel()
        panel.nameFieldStringValue = node.displayName
        panel.canCreateDirectories = true
        panel.isExtensionHidden = false
        panel.title = "Export Copy"
        panel.prompt = "Export"
        panel.message = "A decrypted copy of “\(node.displayName)” is written here."
        if let type = UTType(mimeType: node.mime) { panel.allowedContentTypes = [type] }
        panel.allowsOtherFileTypes = true
        WindowActivationCoordinator.shared.activateApp()
        guard panel.runModal() == .OK, let url = panel.url else { return }
        Task { await browser.exportFile(node, to: url) }
    }

    static func runVersion(_ version: VaultNodeVersion, browser: VaultBrowserViewModel) {
        let panel = NSSavePanel()
        let ext = (version.name as NSString).pathExtension
        let stem = (version.name as NSString).deletingPathExtension
        panel.nameFieldStringValue =
            ext.isEmpty ? "\(version.name)-v\(version.versionSeq)" : "\(stem)-v\(version.versionSeq).\(ext)"
        panel.canCreateDirectories = true
        panel.isExtensionHidden = false
        panel.title = "Export Version #\(version.versionSeq)"
        panel.prompt = "Export"
        panel.message = "A decrypted copy of “\(version.name)” (version #\(version.versionSeq)) is written here."
        panel.allowsOtherFileTypes = true
        WindowActivationCoordinator.shared.activateApp()
        guard panel.runModal() == .OK, let url = panel.url else { return }
        Task {
            await browser.exportNodeVersion(
                id: version.nodeID, versionSeq: version.versionSeq, destPath: url.path, displayName: version.name)
        }
    }
}

extension ExportPanel {
    /// Asks for a local folder and queues one export of `nodes` (folders with everything in them) into it.
    static func runMulti(_ nodes: [VaultNode], vm: VaultViewModel) {
        guard !nodes.isEmpty else { return }
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.canCreateDirectories = true
        panel.allowsMultipleSelection = false
        panel.title = "Export"
        panel.prompt = "Export Here"
        panel.message =
            nodes.count == 1
            ? "Choose a folder for a decrypted copy of “\(nodes[0].displayName)”."
            : "Choose a folder for decrypted copies of \(nodes.count.formatted()) items."
        WindowActivationCoordinator.shared.activateApp()
        guard panel.runModal() == .OK, let url = panel.url else { return }
        Task { await vm.exportNodes(nodes, to: url) }
    }
}

/// Titles for Move Items Here.
@MainActor
enum PasteTitle {
    static func count(_ browser: VaultBrowserViewModel) -> String {
        let n = browser.cutNodeIDs.count
        return n == 1 ? "1 Item" : "\(n.formatted()) Items"
    }

    static func title(_ browser: VaultBrowserViewModel) -> String { "Move \(count(browser)) Here" }
}

/// Centered, quiet empty / error state with at most one action.
struct PaneMessage: View {
    let symbol: String
    let title: String
    var detail: String?
    var actionTitle: String?
    var action: (() -> Void)?

    var body: some View {
        VStack(spacing: 8) {
            Image(systemName: symbol).font(.system(size: 34, weight: .light)).foregroundStyle(.tertiary)
            Text(title).font(.headline)
            if let detail {
                Text(detail).font(.callout).foregroundStyle(.secondary).multilineTextAlignment(.center)
                    .frame(maxWidth: 380)
            }
            if let actionTitle, let action {
                Button(actionTitle, action: action).padding(.top, 4)
            }
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}

enum Format {
    static func size(_ node: VaultNode) -> String {
        node.isDirectory ? "—" : UserMessages.bytes(node.size)
    }

    static func shortDate(_ date: Date?) -> String {
        guard let date else { return "—" }
        return date.formatted(date: .abbreviated, time: .shortened)
    }

    static func kind(_ node: VaultNode) -> String {
        if node.isDirectory { return "Folder" }
        if let t = UTType(mimeType: node.mime), let d = t.localizedDescription { return d }
        let ext = (node.displayName as NSString).pathExtension
        return ext.isEmpty ? "Document" : ext.uppercased() + " file"
    }
}

/// "Minimum free space to keep"; pushes each change to the helper (`set_space_reserve`).
struct SpaceReservePicker: View {
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var prefs: AppPreferences
    var label = "Minimum free space to keep"

    var body: some View {
        Picker(label, selection: Binding(
            get: { prefs.spaceReserve },
            set: { value in Task { await browser.setSpaceReserve(value.bytes) } }
        )) {
            ForEach(SpaceReserve.allCases) { Text($0.label).tag($0) }
        }
        .disabled(browser.isApplyingReserve)
    }
}
