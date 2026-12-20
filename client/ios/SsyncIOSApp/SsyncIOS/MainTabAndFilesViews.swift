import PhotosUI
import SsyncIOSCore
import SwiftUI
import UniformTypeIdentifiers

enum ExplorerAction {
    case show, preview, details, versions, rename, move, pin, share, export, delete

    var requiresWriteAccess: Bool {
        switch self {
        case .rename, .move, .delete: true
        case .show, .preview, .details, .versions, .pin, .share, .export: false
        }
    }
}
struct ExplorerRequest: Identifiable {
    let id = UUID()
    let node: VaultNode
    let action: ExplorerAction
}

struct MainTabView: View {
    let container: AppContainer
    @Environment(\.horizontalSizeClass) private var width
    @State private var tab = 0
    @State private var request: ExplorerRequest?
    var body: some View {
        Group {
            if width == .regular {
                NavigationSplitView {
                    List(selection: Binding<Int?>(get: { tab }, set: { if let value = $0 { tab = value } })) {
                        Label("Files", systemImage: "folder").tag(0).accessibilityIdentifier("tab.files")
                        Label("Search", systemImage: "magnifyingglass").tag(1).accessibilityIdentifier("tab.search")
                        Label("Pins", systemImage: "pin").tag(2).accessibilityIdentifier("tab.pins")
                        Label("Trash", systemImage: "trash").tag(3).accessibilityIdentifier("tab.trash")
                        Label("Settings", systemImage: "gearshape").tag(4).accessibilityIdentifier("tab.settings")
                    }.navigationTitle("sSync")
                } detail: { pane(tab) }
            } else {
                TabView(selection: $tab) {
                    pane(0).tabItem { Label("Files", systemImage: "folder") }.tag(0).accessibilityIdentifier("tab.files")
                    pane(1).tabItem { Label("Search", systemImage: "magnifyingglass") }.tag(1).accessibilityIdentifier("tab.search")
                    pane(2).tabItem { Label("Pins", systemImage: "pin") }.tag(2).accessibilityIdentifier("tab.pins")
                    pane(3).tabItem { Label("Trash", systemImage: "trash") }.tag(3).accessibilityIdentifier("tab.trash")
                    pane(4).tabItem { Label("Settings", systemImage: "gearshape") }.tag(4).accessibilityIdentifier("tab.settings")
                }
            }
        }
        .overlay {
            // A quick import can finish while PhotosPicker is still dismissing.
            // Don't race that transition by presenting a second, short-lived sheet.
            if container.imports.busy {
                Color.black.opacity(0.2).ignoresSafeArea()
                VStack(spacing: 16) {
                    if container.imports.totalToPrepare > 0 {
                        ProgressView("Preparing upload (\(container.imports.preparedCount)/\(container.imports.totalToPrepare))…")
                    } else {
                        ProgressView("Preparing upload…")
                    }
                    Button("Cancel All", role: .destructive) { container.imports.cancel(container) }
                }.padding().background(.regularMaterial, in: RoundedRectangle(cornerRadius: 16))
            }
        }
        .sheet(isPresented: Binding(get: { container.transfers.isAwaitingConflictDecision || container.imports.folderConflict != nil }, set: { _ in })) {
            UploadConflictSheet(container: container)
        }
        .onChange(of: container.vault.isReadOnlySession) { _, readOnly in
            if readOnly { container.imports.cancel(container) }
        }
        .onChange(of: container.transfers.items) { _, rows in container.imports.prune(rows) }
        .onChange(of: container.transfers.isProcessing) { _, busy in if !busy { Task { await container.browser.reload() } } }
        .onChange(of: container.browser.lastError) { _, error in
            if let error, error != container.browser.pinRunFailureMessage { container.vault.showError(error) }
        }
        .onChange(of: container.transfers.lastError) { _, error in if let error { container.vault.showError(error) } }
        .bannerMessages(container: container)
    }
    @ViewBuilder private func pane(_ selection: Int) -> some View {
        switch selection {
        case 0: FilesView(container: container, request: $request)
        case 1: SearchView(container: container) { node, action in
            let gen = container.vault.lockGeneration
            Task {
                guard !action.requiresWriteAccess || !container.vault.isReadOnlySession else { return }
                if action == .show {
                    guard await container.browser.showInFolder(node) else {
                        if gen == container.vault.lockGeneration { container.vault.showError("search.resultMissing") }
                        return
                    }
                } else { await container.browser.openFolder(id: node.parentID) }
                guard gen == container.vault.lockGeneration else { return }
                request = ExplorerRequest(node: node, action: action); tab = 0
            }
        }
        case 2: PinsView(container: container)
        case 3: TrashView(container: container)
        default: StorageSettingsView(container: container)
        }
    }
}

struct SessionToolbar: ViewModifier {
    let container: AppContainer
    @State private var presented = false
    /// SHOULD-2: aggregate count + progress of in-flight (non-terminal) transfers.
    private var activeCount: Int { container.transfers.items.filter { !$0.status.isTerminal }.count }
    private var aggregateProgress: Double {
        let active = container.transfers.items.filter { !$0.status.isTerminal }
        guard !active.isEmpty else { return 0 }
        return active.map(\.fraction).reduce(0, +) / Double(active.count)
    }
    func body(content: Content) -> some View {
        content.toolbar {
            ToolbarItemGroup(placement: .topBarLeading) {
                Button { presented = true } label: {
                    Label("Transfers", systemImage: "arrow.triangle.2.circlepath")
                        .overlay(alignment: .topTrailing) {
                            if activeCount > 0 || container.transfers.isAwaitingConflictDecision {
                                VStack(spacing: 1) {
                                    Text("\(activeCount)").font(.system(size: 9, weight: .bold))
                                    if activeCount > 0 {
                                        ProgressView(value: aggregateProgress).frame(width: 22)
                                    }
                                }
                                .padding(.horizontal, 5).padding(.vertical, 2)
                                .background(Capsule().fill(.red)).foregroundStyle(.white)
                                .offset(x: 12, y: -10)
                                .accessibilityIdentifier("nav.transfers.pill")
                            }
                        }
                }
                .accessibilityIdentifier("nav.transfers")
                Button { container.vault.lock() } label: { Label("Lock Now", systemImage: "lock") }
                    .accessibilityIdentifier("nav.lock")
            }
        }.sheet(isPresented: $presented) { TransfersSheet(container: container) }
    }
}

struct FilesView: View {
    let container: AppContainer
    @Binding var request: ExplorerRequest?
    @State private var newFolder = false
    @State private var rename: VaultNode?
    @State private var moving: [VaultNode] = []
    @State private var deleting: [VaultNode] = []
    @State private var details: VaultNode?
    @State private var versionSubject: VersionHistorySubject?
    @State private var lightbox: VaultNode?
    @State private var share: VaultNode?
    @State private var editMode: EditMode = .inactive
    private var editing: Bool { editMode.isEditing }
    @State private var focusedNode: String?
    @State private var initialized = false
    @State private var loading = false
    @State private var picker = false
    @State private var photoPicker = false
    @State private var photoDayPicker = false
    @State private var photos: [PhotosPickerItem] = []
    @State private var pickerKind = PickerKind.files
    @State private var pickerGeneration: UInt64 = 0
    @State private var pickerParent = VaultNode.rootID
    @State private var exportNodes: [VaultNode] = []
    private enum PickerKind { case files, folder, export }
    private var browser: VaultBrowserViewModel { container.browser }
    private var readOnly: Bool { container.vault.isReadOnlySession }
    private var parent: String { browser.currentFolder?.id ?? VaultNode.rootID }

    var body: some View {
        NavigationStack {
            ScrollViewReader { proxy in
                content
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .task(id: request?.id) {
                        guard let request, request.action == .show else { return }
                        let found = await browser.locateInCurrentFolder(nodeID: request.node.id)
                        guard !Task.isCancelled, request.id == self.request?.id, container.vault.screen == .unlocked else { return }
                        if found {
                            focusedNode = request.node.id
                            proxy.scrollTo(request.node.id, anchor: .center)
                        } else { container.vault.showError("search.resultMissing") }
                        self.request = nil
                    }
            }
            .safeAreaInset(edge: .top, spacing: 0) {
                VStack(spacing: 0) {
                    breadcrumb
                    Divider()
                }
                .background(.bar)
            }
            .safeAreaInset(edge: .bottom, spacing: 0) {
                if editing { selectionBar }
            }
            .navigationTitle(browser.currentFolder?.displayName ?? String(localized: "Vault"))
            .toolbar { ToolbarItemGroup(placement: .topBarTrailing) { tools } }
            .modifier(SessionToolbar(container: container))
            .task {
                guard !initialized else { return }; initialized = true; loading = true
                if browser.currentFolder == nil && browser.items.isEmpty { await browser.openRoot() }; loading = false
            }
            .task(id: request?.id) {
                guard let request, request.action != .show, container.vault.screen == .unlocked else { return }
                self.request = nil
                guard !request.action.requiresWriteAccess || !readOnly else { return }
                let node = request.node
                switch request.action {
                case .show: break // Handled inside the ScrollViewReader.
                case .preview: lightbox = node
                case .details: details = node
                case .versions: versionSubject = .live(node)
                case .rename: rename = node
                case .move: moving = [node]
                case .pin: await container.togglePin(node)
                case .share: share = node
                case .export: pick(.export, nodes: [node])
                case .delete: deleting = [node]
                }
            }
            .refreshable { await container.vault.syncNow(); if !Task.isCancelled { await browser.reload() } }
            .onChange(of: readOnly) { _, value in
                guard value else { return }
                newFolder = false; rename = nil; moving = []; deleting = []
                if pickerKind != .export { picker = false }
                photoPicker = false; photoDayPicker = false; photos = []
            }
            .sheet(isPresented: $newFolder) {
                InputSheet(title: "New Folder", label: "Folder name", initial: "", identifier: "sheet.newFolder", submitLabel: "Create") { name in
                    guard !readOnly else { return false }
                    return await browser.createFolder(named: name) != nil
                }
            }
            .sheet(item: $rename) { node in
                InputSheet(title: "Rename", label: "New name", initial: node.name, identifier: "sheet.rename", submitLabel: "Save") { name in
                    guard !readOnly else { return false }
                    return await browser.renameNode(node, to: name)
                }
            }
            .sheet(isPresented: Binding(get: { !moving.isEmpty }, set: { if !$0 { moving = [] } })) { MovePickerSheet(container: container, nodes: moving) }
            .sheet(item: $details) { NodeDetailsSheet(container: container, node: $0) }
            .sheet(item: $versionSubject) { VersionHistorySheet(container: container, subject: $0) }
            .sheet(item: $share) { ShareCopySheet(container: container, node: $0) }
            .sheet(isPresented: Binding(get: { !deleting.isEmpty }, set: { if !$0 { deleting = [] } })) {
                VStack(spacing: 16) {
                    Text("Move selected items to Trash?").font(.headline)
                    Text(deleting.map(\.displayName).joined(separator: ", ")).lineLimit(2)
                    Text("You can restore items from the Trash tab, or recover past versions even after Empty Trash.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .multilineTextAlignment(.center)
                    Button("Move to Trash", role: .destructive) {
                        let ids = deleting.map(\.id); deleting = []
                        Task { if !readOnly { _ = await browser.trashNodes(ids) } }
                    }.disabled(readOnly).accessibilityIdentifier("dialog.delete.confirm")
                    Button("Cancel", role: .cancel) { deleting = [] }.accessibilityIdentifier("dialog.delete.cancel")
                }.padding().presentationDetents([.height(270)])
            }
            .fullScreenCover(item: $lightbox) { node in MediaLightboxView(container: container, node: node) { lightbox = nil } }
            .fileImporter(isPresented: $picker, allowedContentTypes: pickerKind == .files ? [.item] : [.folder], allowsMultipleSelection: pickerKind == .files) { result in
                guard pickerGeneration == container.vault.lockGeneration, container.vault.screen == .unlocked,
                      pickerKind == .export || !readOnly else { return }
                do {
                    let urls = try result.get()
                    if pickerKind == .export, let url = urls.first {
                        let nodes = exportNodes; exportNodes = []
                        try container.imports.export(nodes, to: url, in: container)
                    } else { container.imports.start(urls: urls, parent: pickerParent, in: container) }
                } catch { if (error as NSError).code != NSUserCancelledError { container.vault.showError(VaultMessage.key(for: error)) } }
            }
            .photosPicker(isPresented: $photoPicker, selection: $photos, matching: .any(of: [.images, .videos]), preferredItemEncoding: .current)
            .sheet(isPresented: $photoDayPicker) {
                PhotoDayPickerSheet { selectedAssetIDs in
                    if !readOnly, pickerGeneration == container.vault.lockGeneration {
                        container.imports.start(photoAssetIDs: selectedAssetIDs, parent: pickerParent, in: container)
                    }
                }
            }
            .onChange(of: photos) { _, chosen in
                guard !chosen.isEmpty else { return }; photos = []
                if !readOnly, pickerGeneration == container.vault.lockGeneration {
                    container.imports.start(photos: chosen, parent: pickerParent, in: container)
                }
            }
        }
    }
    private var tools: some View {
        Group {
            Menu {
                Button(editing ? "Done" : "Edit") { editMode = editing ? .inactive : .active; browser.clearSelection() }
                ForEach(SortKey.allCases, id: \.self) { key in Button(sortLabel(key)) { browser.setSort(key) } }
                Button(browser.sortDescending ? "Ascending" : "Descending") { browser.setSort(browser.sortKey, descending: !browser.sortDescending) }
            } label: { Label("Sort and Select", systemImage: "arrow.up.arrow.down") }
            Button { browser.setViewMode(grid: !browser.viewModeIsGrid) } label: { Label("List / Grid", systemImage: browser.viewModeIsGrid ? "list.bullet" : "square.grid.2x2") }
                .accessibilityIdentifier("files.viewToggle")
            Menu {
                Button("New Folder") { newFolder = true }
                Button("Select Photos & Videos by Day") { preparePicker(); photoDayPicker = true }
                    .accessibilityIdentifier("files.uploadPhotosByDay")
                Button("Upload Photos & Videos") { preparePicker(); photoPicker = true }
                Button("Upload Files") { pick(.files) }
                Button("Upload Folder") { pick(.folder) }
            } label: { Label("Add", systemImage: "plus") }
            .accessibilityIdentifier("files.add").disabled(container.imports.busy || readOnly)
        }
    }
    private func sortLabel(_ key: SortKey) -> LocalizedStringKey {
        switch key { case .name: "Name"; case .mtime: "Date"; case .size: "Size"; case .takenAt: "Taken" }
    }
    private func preparePicker() { pickerGeneration = container.vault.lockGeneration; pickerParent = parent }
    private func pick(_ kind: PickerKind, nodes: [VaultNode] = []) {
        guard kind == .export || !readOnly else { return }
        preparePicker(); pickerKind = kind; exportNodes = nodes; picker = true
    }
    private var breadcrumb: some View {
        HStack(spacing: 8) {
            path
            Spacer(minLength: 4)
            #if DEBUG
            if let fake = container.client as? FakeVaultClient {
                let _ = container.vault.lastSync
                Text(fake.firstSyncCheckpointTrustValue.map { $0 ? "true" : "false" } ?? "nil")
                    .font(.caption2)
                    .frame(width: 1, height: 1)
                    .opacity(0.01)
                    .accessibilityIdentifier("debug.firstSyncCheckpointTrust")
            }
            #endif
            Button { newFolder = true } label: { Label("New Folder", systemImage: "folder.badge.plus").labelStyle(.iconOnly) }
                .disabled(readOnly).accessibilityIdentifier("files.newFolder").padding(.trailing)
        }
        .frame(minHeight: 38)
        .fixedSize(horizontal: false, vertical: true)
    }
    private var path: some View {
        ScrollViewReader { crumbProxy in
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    Button("Vault") { Task { await browser.openRoot() } }.accessibilityIdentifier("files.breadcrumb.root")
                    ForEach(browser.ancestors.filter { $0.id != VaultNode.rootID }) { folder in
                        Image(systemName: "chevron.right").font(.caption).foregroundStyle(.secondary)
                        Button(folder.displayName) { Task { await browser.openFolder(id: folder.id) } }.accessibilityIdentifier("files.breadcrumb.\(folder.displayName)")
                    }
                    Color.clear.frame(width: 1, height: 1).id("crumb.tail")
                }
                .font(.callout)
                .padding(.horizontal)
                .padding(.vertical, 8)
            }
            .contentMargins(.vertical, 0, for: .scrollContent)
            .scrollBounceBehavior(.basedOnSize, axes: .horizontal)
            .fixedSize(horizontal: false, vertical: true)
            .onChange(of: browser.currentFolder?.id) { _, _ in
                crumbProxy.scrollTo("crumb.tail", anchor: .trailing)
            }
        }
    }
    @ViewBuilder private var content: some View {
        if loading && browser.items.isEmpty { ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity) }
        else if browser.items.isEmpty { ScrollView { ContentUnavailableView("Empty Folder", systemImage: "photo.on.rectangle.angled") } }
        else if browser.viewModeIsGrid {
            ScrollView {
                LazyVGrid(columns: [GridItem(.adaptive(minimum: 112, maximum: 168), spacing: 10)], spacing: 12) {
                    ForEach(browser.items) { node in
                        Button { open(node) } label: {
                            GalleryGridTile(
                                container: container,
                                node: node,
                                editing: editing,
                                selected: browser.selectedIDs.contains(node.id),
                                focused: focusedNode == node.id
                            )
                        }
                        .buttonStyle(.plain)
                        .id(node.id)
                        .accessibilityAddTraits(focusedNode == node.id ? .isSelected : [])
                        .accessibilityIdentifier("files.grid.\(node.displayName)")
                        .contextMenu { actions(node) }
                    }
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 10)
                more.padding(.bottom, 12)
            }
        } else {
            // Use List's native two-finger multiselect; row tags and the accessible Edit
            // command share the same selection and EditMode binding.
            List(selection: Binding(get: { browser.selectedIDs }, set: { ids in
                browser.setSelection(ids)
                if !ids.isEmpty { editMode = .active }
            })) {
                ForEach(browser.items) { node in
                    HStack(spacing: 12) {
                        Button { open(node) } label: {
                            HStack(spacing: 12) {
                                NodeIcon(container: container, node: node, size: 44)
                                VStack(alignment: .leading, spacing: 3) {
                                    Text(node.displayName)
                                        .font(.body.weight(.medium))
                                        .lineLimit(1)
                                        .accessibilityIdentifier("files.row.\(node.displayName)")
                                    HStack(spacing: 6) {
                                        if node.isDirectory {
                                            Text("Folder")
                                        } else {
                                            Text(byteLabel(node.size))
                                        }
                                        if node.durationMs > 0 {
                                            Text("·")
                                            Text(durationLabel(node.durationMs))
                                        }
                                        badges(node)
                                    }
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                }
                                Spacer()
                            }.contentShape(Rectangle())
                        }.buttonStyle(.plain)
                        Menu { actions(node) } label: { Label("Actions", systemImage: "ellipsis.circle").labelStyle(.iconOnly).font(.title3).foregroundStyle(.secondary) }.accessibilityIdentifier("files.menu.\(node.displayName)")
                    }.id(node.id).tag(node.id)
                        .listRowBackground(focusedNode == node.id ? Color.accentColor.opacity(0.2) : nil)
                        .accessibilityAddTraits(focusedNode == node.id ? .isSelected : []).contextMenu { actions(node) }
                        // SHOULD-4: swipe actions on file rows (Delete with confirmation, Pin/Unpin).
                        .swipeActions(edge: .trailing) {
                            if !readOnly {
                                Button("Move to Trash", role: .destructive) { deleting = [node] }
                                    .accessibilityIdentifier("files.swipe.delete.\(node.displayName)")
                            }
                        }
                        .swipeActions(edge: .leading) {
                            Button(node.pin == .pinned ? "Unpin" : "Pin") { Task { await container.togglePin(node) } }
                                .accessibilityIdentifier("files.swipe.pin.\(node.displayName)")
                        }
                }; more
            }.listStyle(.plain).environment(\.editMode, $editMode)
        }
    }
    @ViewBuilder private var more: some View { if browser.hasMore { Button("Load More") { Task { await browser.loadMore() } } } }
    @ViewBuilder private func badges(_ node: VaultNode) -> some View {
        HStack {
            if editing && browser.viewModeIsGrid { Image(systemName: browser.selectedIDs.contains(node.id) ? "checkmark.circle.fill" : "circle") }
            if node.pin != .none { Label("Pinned", systemImage: "pin.fill").labelStyle(.iconOnly) }
            if node.local != .none { Label(node.local == .full ? "Local" : "Partially Local", systemImage: node.local == .full ? "checkmark.circle" : "circle.lefthalf.filled").labelStyle(.iconOnly) }
        }.font(.caption)
    }
    private func open(_ node: VaultNode) {
        if editing { browser.toggleSelection(node.id) }
        else if node.isDirectory { Task { await browser.openFolder(id: node.id) } }
        else if node.isViewable { lightbox = node } else { details = node }
    }
    @ViewBuilder private func actions(_ node: VaultNode) -> some View {
        if node.isViewable { Button("Preview") { lightbox = node }.accessibilityIdentifier("files.action.open") }
        Button("Details") { details = node }
        Button("Version History") { versionSubject = .live(node) }.accessibilityIdentifier("files.action.versions")
        Button("Rename") { if !readOnly { rename = node } }.disabled(readOnly).accessibilityIdentifier("files.action.rename")
        Button("Move") { if !readOnly { moving = [node] } }.disabled(readOnly).accessibilityIdentifier("files.action.move")
        Button(node.pin == .pinned ? "Unpin" : "Pin") { Task { await container.togglePin(node) } }.accessibilityIdentifier("files.action.pin")
        if !node.isDirectory { Button("Share") { share = node } }
        Button("Export") { pick(.export, nodes: [node]) }.disabled(container.imports.exporting)
        Button("Move to Trash", role: .destructive) { if !readOnly { deleting = [node] } }.disabled(readOnly).accessibilityIdentifier("files.action.delete")
    }
    private var selectionBar: some View {
        let nodes = browser.selectedNodes, pinned = !nodes.isEmpty && nodes.allSatisfy { $0.pin == .pinned }
        return VStack {
            Text("\(nodes.count) selected · \(byteLabel(nodes.reduce(0) { $0 &+ $1.size }))").font(.caption)
            HStack {
                Button("Move") { moving = nodes }.disabled(readOnly); Spacer()
                Button(pinned ? "Unpin" : "Pin") {
                    let gen = container.vault.lockGeneration
                    Task { for node in nodes where gen == container.vault.lockGeneration { await browser.setPinned(node, pinned: !pinned) }; if gen == container.vault.lockGeneration { await browser.reload() } }
                }; Spacer()
                Button("Export") { pick(.export, nodes: nodes) }.disabled(container.imports.exporting); Spacer()
                Button("Move to Trash", role: .destructive) { deleting = nodes }.disabled(readOnly)
            }.disabled(nodes.isEmpty)
        }.padding().background(.bar)
    }
}

extension VaultNode {
    var iconName: String {
        if isDirectory { return "folder.fill" }
        switch viewableKind { case .image: return "photo"; case .video: return "film"; case .audio: return "waveform"; case .pdf: return "doc.richtext"; case .text: return "doc.text"; case .other: return "doc" }
    }
}

private struct GalleryGridTile: View {
    let container: AppContainer
    let node: VaultNode
    let editing: Bool
    let selected: Bool
    let focused: Bool
    @State private var thumbnail: UIImage?

    private var badgeText: String? {
        if node.isDirectory { return nil }
        let ext = node.fileExtension.uppercased()
        if !ext.isEmpty && ext.count <= 5 { return ext }
        return nil
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            ZStack {
                if let thumbnail {
                    GeometryReader { geo in
                        Image(uiImage: thumbnail)
                            .resizable()
                            .scaledToFill()
                            .frame(width: geo.size.width, height: geo.size.height)
                            .clipped()
                    }
                } else if node.isVideo {
                    LinearGradient(
                        colors: [Color(red: 0.12, green: 0.14, blue: 0.22), Color(red: 0.06, green: 0.07, blue: 0.12)],
                        startPoint: .topLeading, endPoint: .bottomTrailing
                    )
                } else {
                    Color(.secondarySystemFill)
                    Image(systemName: node.iconName)
                        .font(.system(size: node.isDirectory ? 42 : 34))
                        .foregroundStyle(node.isDirectory ? Color.accentColor : .secondary)
                }

                if node.isVideo {
                    Circle()
                        .fill(.black.opacity(0.55))
                        .frame(width: 34, height: 34)
                        .overlay(
                            Image(systemName: "play.fill")
                                .font(.system(size: 13, weight: .bold))
                                .foregroundStyle(.white)
                                .offset(x: 1)
                        )
                        .overlay(Circle().strokeBorder(.white.opacity(0.28), lineWidth: 1))
                }
            }
            .aspectRatio(1.08, contentMode: .fit)
            .clipShape(RoundedRectangle(cornerRadius: 12))
            .overlay(
                RoundedRectangle(cornerRadius: 12)
                    .strokeBorder(
                        (selected || focused) ? Color.accentColor : Color.primary.opacity(0.08),
                        lineWidth: (selected || focused) ? 2.5 : 1
                    )
            )
            .overlay(alignment: .topLeading) {
                if let badgeText, node.isImage || node.isVideo || node.isPDF {
                    Text(badgeText)
                        .font(.system(size: 9, weight: .bold, design: .rounded))
                        .foregroundStyle(.white)
                        .padding(.horizontal, 5)
                        .padding(.vertical, 2)
                        .background(.black.opacity(0.55), in: Capsule())
                        .padding(6)
                }
            }
            .overlay(alignment: .topTrailing) {
                HStack(spacing: 3) {
                    if editing {
                        Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                            .foregroundStyle(selected ? Color.accentColor : .white)
                            .background(Circle().fill(.black.opacity(0.35)))
                    }
                    if node.pin != .none {
                        Image(systemName: "pin.fill")
                            .font(.system(size: 10))
                            .foregroundStyle(.orange)
                            .padding(4)
                            .background(.ultraThinMaterial, in: Circle())
                    }
                }
                .padding(6)
            }
            .overlay(alignment: .bottomTrailing) {
                if node.isVideo && node.durationMs > 0 {
                    Text(durationLabel(node.durationMs))
                        .font(.system(size: 10, weight: .semibold).monospacedDigit())
                        .foregroundStyle(.white)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(.black.opacity(0.65), in: Capsule())
                        .padding(6)
                }
            }

            Text(node.displayName)
                .font(.footnote.weight(.medium))
                .foregroundStyle(.primary)
                .lineLimit(1)
                .truncationMode(.middle)
            Text(node.isDirectory ? "Folder" : byteLabel(node.size))
                .font(.caption2)
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .padding(4)
        .background(focused ? Color.accentColor.opacity(0.16) : .clear, in: RoundedRectangle(cornerRadius: 14))
        .task(id: MediaRevision(node, epoch: container.vault.gate.contentRevision)) {
            thumbnail = nil
            if node.hasThumb {
                await container.browser.loadThumbnail(for: node)
            } else if node.isVideo || node.viewableKind == .image {
                await container.browser.loadVideoPosterIfNeeded(for: node)
            }
            if !Task.isCancelled { thumbnail = container.browser.thumbnail(for: node).map { UIImage(cgImage: $0) } }
        }
        .onDisappear { thumbnail = nil }
    }
}

private struct NodeIcon: View {
    let container: AppContainer
    let node: VaultNode
    let size: CGFloat
    @State private var thumbnail: UIImage?
    var body: some View {
        ZStack {
            if let thumbnail {
                Image(uiImage: thumbnail)
                    .resizable()
                    .scaledToFill()
                    .frame(width: size, height: size)
                    .clipped()
            } else {
                Color(.secondarySystemFill)
                Image(systemName: node.iconName)
                    .font(.system(size: size * 0.5))
                    .foregroundStyle(node.isDirectory ? Color.accentColor : .secondary)
            }
            if node.isVideo {
                Image(systemName: "play.circle.fill")
                    .font(.system(size: size * 0.42))
                    .symbolRenderingMode(.palette)
                    .foregroundStyle(.white, .black.opacity(0.6))
            }
        }
        .frame(width: size, height: size)
        .clipShape(RoundedRectangle(cornerRadius: max(6, size * 0.2)))
        .task(id: MediaRevision(node, epoch: container.vault.gate.contentRevision)) {
            thumbnail = nil
            if node.hasThumb {
                await container.browser.loadThumbnail(for: node)
            } else if node.isVideo || node.viewableKind == .image {
                await container.browser.loadVideoPosterIfNeeded(for: node)
            }
            if !Task.isCancelled { thumbnail = container.browser.thumbnail(for: node).map { UIImage(cgImage: $0) } }
        }.onDisappear { thumbnail = nil }
    }
}

struct InputSheet: View {
    let title: LocalizedStringKey
    let label: LocalizedStringKey
    let initial: String
    let identifier: String
    let submitLabel: LocalizedStringKey
    let onSubmit: (String) async -> Bool
    @Environment(\.dismiss) private var dismiss
    @State private var text = ""
    @State private var failed = false
    var body: some View {
        NavigationStack {
            Form {
                if initial.isEmpty {
                    TextField(label, text: $text).accessibilityIdentifier("\(identifier).name")
                } else {
                    RenameField(text: $text, identifier: "\(identifier).name").frame(minHeight: 32)
                }
                Button(submitLabel) { Task { if await onSubmit(text) { dismiss() } else { failed = true } } }
                    .disabled(text.trimmingCharacters(in: .whitespaces).isEmpty).accessibilityIdentifier("\(identifier).submit")
                if failed { Text("Could not save this name.").foregroundStyle(.red) }
            }.navigationTitle(title).toolbar { Button("Cancel") { dismiss() }.accessibilityIdentifier("\(identifier).cancel") }
            .onAppear { text = initial }
        }
    }
}

private struct RenameField: UIViewRepresentable {
    @Binding var text: String
    let identifier: String
    final class Coordinator: NSObject, UITextFieldDelegate {
        let text: Binding<String>
        init(text: Binding<String>) { self.text = text }
        @objc func changed(_ field: UITextField) { text.wrappedValue = field.text ?? "" }
        func textFieldDidBeginEditing(_ field: UITextField) {
            DispatchQueue.main.async {
                let name = field.text ?? ""
                let count = name[NameValidator.baseNameRange(in: name)].utf16.count
                if let end = field.position(from: field.beginningOfDocument, offset: count) {
                    field.selectedTextRange = field.textRange(from: field.beginningOfDocument, to: end)
                }
            }
        }
    }
    func makeCoordinator() -> Coordinator { Coordinator(text: $text) }
    func makeUIView(context: Context) -> UITextField {
        let field = UITextField(); field.delegate = context.coordinator
        field.accessibilityIdentifier = identifier; field.accessibilityLabel = String(localized: "New name")
        field.autocorrectionType = .no; field.autocapitalizationType = .none
        field.addTarget(context.coordinator, action: #selector(Coordinator.changed), for: .editingChanged)
        return field
    }
    func updateUIView(_ field: UITextField, context: Context) { if field.text != text { field.text = text } }
}

struct MovePickerSheet: View {
    let container: AppContainer
    let nodes: [VaultNode]
    @Environment(\.dismiss) private var dismiss
    @State private var stack: [VaultNode] = []
    @State private var folders: [VaultNode] = []
    @State private var failed = false
    private var parent: String { stack.last?.id ?? VaultNode.rootID }
    private var movedIDs: Set<String> { Set(nodes.map(\.id)) }
    // A folder is inside a moved subtree if we navigated into a moved folder (which we block) or
    // if it is the moved folder itself or a direct child of one. Together this disables the whole
    // subtree of every moved folder (SHOULD-1).
    private var insideMovedSubtree: Bool { stack.contains { movedIDs.contains($0.id) } }
    private func isBlocked(_ folder: VaultNode) -> Bool {
        movedIDs.contains(folder.id) || movedIDs.contains(folder.parentID) || insideMovedSubtree
    }
    private var alreadyHere: [VaultNode] { nodes.filter { $0.parentID == parent } }
    private var toMove: [VaultNode] { nodes.filter { $0.parentID != parent } }
    private var destinationBlocked: Bool { movedIDs.contains(parent) || insideMovedSubtree }
    var body: some View {
        NavigationStack {
            List {
                if !stack.isEmpty { Button("Up") { stack.removeLast() }.accessibilityIdentifier("sheet.move.up") }
                ForEach(folders) { folder in
                    Button { stack.append(folder) } label: { Label(folder.displayName, systemImage: "folder") }
                        .disabled(isBlocked(folder)).accessibilityIdentifier("sheet.move.row.\(folder.displayName)")
                }
                if !nodes.isEmpty && toMove.isEmpty {
                    Text("All selected items are already in this folder.").font(.caption).foregroundStyle(.secondary)
                        .accessibilityIdentifier("sheet.move.status")
                }
                Button("Move Here") {
                    Task {
                        guard !container.vault.isReadOnlySession else { return }
                        if await container.browser.moveNodes(toMove.map(\.id), to: parent) { dismiss() } else { failed = true }
                    }
                }.disabled(toMove.isEmpty || destinationBlocked || container.vault.isReadOnlySession).accessibilityIdentifier("sheet.move.confirm")
                if failed { Text("Could not move these items.") }
            }.navigationTitle("Move to…").toolbar { Button("Cancel") { dismiss() }.accessibilityIdentifier("sheet.move.cancel") }
            .task(id: parent) {
                folders = []; failed = false
                let id = parent, gen = container.vault.lockGeneration
                var offset: UInt32 = 0
                do {
                    while true {
                        guard gen == container.vault.lockGeneration, let lease = container.vault.gate.lease else { return }
                let page = try await lease.call { try await container.client.listChildren(parentId: id, sort: .name, descending: false, offset: offset, limit: 100) }
                        guard !Task.isCancelled, gen == container.vault.lockGeneration else { return }
                        folders += page.filter(\.isDirectory)
                        if page.count < 100 { break }; offset += UInt32(page.count)
                    }
                } catch { if !Task.isCancelled { failed = true } }
            }
        }
    }
}
