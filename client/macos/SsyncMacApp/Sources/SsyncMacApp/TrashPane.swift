import AppKit
import SsyncMacCore
import SwiftUI

private enum TrashSubtab: String, CaseIterable, Identifiable {
    case inTrash
    case deletedHistory

    var id: String { rawValue }

    var label: String {
        switch self {
        case .inTrash: "In Trash"
        case .deletedHistory: "Deleted History (Emptied)"
        }
    }
}

/// Sidebar section showing soft-deleted items in Trash AND permanently deleted / emptied nodes
/// whose historical versions can still be inspected and restored to Head.
struct TrashPane: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState

    @State private var subtab: TrashSubtab = .inTrash
    @State private var selectedTrashIDs: Set<String> = []
    @State private var purgeTargets: [TrashItem] = []
    @State private var confirmEmptyTrash = false
    @State private var filterDebounce: Task<Void, Never>?

    private var selectedTrashItems: [TrashItem] {
        browser.trashItems.filter { selectedTrashIDs.contains($0.id) }
    }

    var body: some View {
        VStack(spacing: 0) {
            headerBar
            Divider()
            if vm.isReadOnly {
                ReadOnlyBanner().padding(.horizontal, 10).padding(.vertical, 6)
                Divider()
            }
            switch subtab {
            case .inTrash:
                inTrashContent
            case .deletedHistory:
                deletedHistoryContent
            }
            Divider()
            footerBar
        }
        .navigationTitle("Trash")
        .toolbar {
            ToolbarItemGroup(placement: .primaryAction) {
                Button {
                    Task {
                        await browser.refreshTrash()
                        await browser.refreshDeletedNodes()
                    }
                } label: {
                    Label("Refresh", systemImage: "arrow.clockwise")
                }
                .disabled(browser.isLoadingTrash || browser.isLoadingDeleted)
                .help("Refresh Trash and Deleted History")

                if subtab == .inTrash {
                    Button(role: .destructive) {
                        confirmEmptyTrash = true
                    } label: {
                        Label("Empty Trash…", systemImage: "trash.slash")
                    }
                    .disabled(vm.isReadOnly || browser.trashItems.isEmpty)
                    .help(vm.isReadOnly ? ReadOnlyCopy.help : "Permanently remove all items currently in Trash")
                }
            }
        }
        .task {
            await browser.refreshVersionHistoryLimit()
            await browser.refreshTrash()
            await browser.refreshDeletedNodes()
        }
        .onChange(of: subtab) { _, next in
            filterDebounce?.cancel()
            Task {
                if next == .inTrash {
                    await browser.refreshTrash()
                } else {
                    await browser.refreshDeletedNodes()
                }
            }
        }
        .onChange(of: browser.deletedSearchQuery) { _, _ in
            if subtab == .deletedHistory {
                scheduleDeletedFilter(now: false)
            }
        }
        .onDisappear {
            filterDebounce?.cancel()
        }
        .onChange(of: browser.isUnlocked) { _, unlocked in
            if !unlocked {
                filterDebounce?.cancel()
                selectedTrashIDs = []
                purgeTargets = []
                confirmEmptyTrash = false
            }
        }
        .confirmationDialog(
            purgeDialogTitle,
            isPresented: Binding(get: { !purgeTargets.isEmpty }, set: { if !$0 { purgeTargets = [] } }),
            titleVisibility: .visible
        ) {
            let targets = purgeTargets
            Button(purgeButtonTitle(targets), role: .destructive) {
                selectedTrashIDs.subtract(targets.map(\.id))
                Task { await browser.purgeTrashNodes(targets) }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text(
                "These items will be removed from Trash across all devices. You can still inspect up to \(browser.versionHistoryLimit) recent versions and restore them as Head under “Deleted History (Emptied)” while their encrypted blobs remain on the server."
            )
        }
        .confirmationDialog(
            "Empty Trash (\(UserMessages.count(browser.trashCount, "item")))?",
            isPresented: $confirmEmptyTrash,
            titleVisibility: .visible
        ) {
            Button("Empty Trash", role: .destructive) {
                selectedTrashIDs = []
                Task { await browser.emptyTrash() }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text(
                "All items in Trash will be permanently deleted across your devices. Emptied items remain listed in “Deleted History (Emptied)” so you can view up to \(browser.versionHistoryLimit) versions and restore any version back to Head."
            )
        }
    }

    private var headerBar: some View {
        HStack(spacing: 12) {
            Picker("Mode", selection: $subtab) {
                ForEach(TrashSubtab.allCases) { tab in
                    Text(tab.label).tag(tab)
                }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .frame(maxWidth: 360)

            Spacer()

            if subtab == .inTrash && !selectedTrashItems.isEmpty {
                HStack(spacing: 6) {
                    Button {
                        let targets = selectedTrashItems
                        selectedTrashIDs = []
                        Task { await browser.restoreTrashNodes(targets) }
                    } label: {
                        Label("Put Back", systemImage: "arrow.uturn.backward")
                    }
                    .disabled(vm.isReadOnly)

                    if selectedTrashItems.count == 1, let single = selectedTrashItems.first {
                        Button {
                            explorer.versionHistoryTarget = .trashed(single)
                        } label: {
                            Label("Versions…", systemImage: "clock.arrow.circlepath")
                        }
                    }

                    Button(role: .destructive) {
                        purgeTargets = selectedTrashItems
                    } label: {
                        Label("Delete Permanently…", systemImage: "trash.slash")
                    }
                    .disabled(vm.isReadOnly)
                }
                .controlSize(.small)
            } else if subtab == .deletedHistory {
                HStack(spacing: 6) {
                    Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
                    TextField("Filter deleted items…", text: $browser.deletedSearchQuery)
                        .textFieldStyle(.roundedBorder)
                        .controlSize(.small)
                        .frame(width: 210)
                        .onSubmit {
                            scheduleDeletedFilter(now: true)
                        }
                    if !browser.deletedSearchQuery.isEmpty {
                        Button {
                            browser.deletedSearchQuery = ""
                            scheduleDeletedFilter(now: true)
                        } label: {
                            Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(.bar)
    }

    @ViewBuilder
    private var inTrashContent: some View {
        if browser.trashItems.isEmpty && browser.isLoadingTrash {
            ProgressView().controlSize(.small).frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if browser.trashItems.isEmpty {
            PaneMessage(
                symbol: "trash",
                title: "Trash is Empty",
                detail: "Items you move to Trash appear here before permanent deletion. Looking for an item after Empty Trash? Switch to “Deleted History (Emptied)” above to view and restore its versions.",
                actionTitle: browser.deletedTotal > 0 ? "View Deleted History" : nil
            ) {
                subtab = .deletedHistory
            }
        } else {
            Table(of: TrashItem.self, selection: $selectedTrashIDs) {
                TableColumn("Name") { item in
                    HStack(spacing: 8) {
                        NodeIcon(node: item.node, size: 20)
                        Text(item.node.displayName).lineLimit(1).truncationMode(.middle)
                    }
                }
                .width(min: 180, ideal: 260)

                TableColumn("Original Location") { item in
                    Text(item.originalParentPath)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
                .width(min: 120, ideal: 200)

                TableColumn("Trashed") { item in
                    Text(Format.shortDate(item.trashedDate))
                        .foregroundStyle(.secondary)
                        .monospacedDigit()
                }
                .width(min: 120, ideal: 150)

                TableColumn("Size") { item in
                    Text(Format.size(item.node))
                        .foregroundStyle(.secondary)
                        .monospacedDigit()
                        .frame(maxWidth: .infinity, alignment: .trailing)
                }
                .width(min: 64, ideal: 84)

                TableColumn("Actions") { item in
                    HStack(spacing: 6) {
                        Button("Put Back") {
                            Task { await browser.restoreTrashNodes([item]) }
                        }
                        .disabled(vm.isReadOnly)

                        Button("Versions…") {
                            explorer.versionHistoryTarget = .trashed(item)
                        }

                        Button(role: .destructive) {
                            purgeTargets = [item]
                        } label: {
                            Image(systemName: "trash.slash")
                        }
                        .help("Delete Permanently…")
                        .disabled(vm.isReadOnly)
                    }
                    .controlSize(.mini)
                }
                .width(min: 165, ideal: 185)
            } rows: {
                ForEach(browser.trashItems) { item in
                    TableRow(item)
                }
            }
            .contextMenu(forSelectionType: TrashItem.ID.self) { ids in
                let targets = browser.trashItems.filter { ids.contains($0.id) }
                if !targets.isEmpty {
                    Button(targets.count == 1 ? "Put Back" : "Put Back \(targets.count) Items") {
                        Task { await browser.restoreTrashNodes(targets) }
                    }
                    .disabled(vm.isReadOnly)
                    if targets.count == 1, let single = targets.first {
                        Button("Version History…") {
                            explorer.versionHistoryTarget = .trashed(single)
                        }
                    }
                    Divider()
                    Button(
                        targets.count == 1 ? "Delete Permanently…" : "Delete \(targets.count) Items Permanently…",
                        role: .destructive
                    ) {
                        purgeTargets = targets
                    }
                    .disabled(vm.isReadOnly)
                }
            } primaryAction: { ids in
                if ids.count == 1, let id = ids.first, let item = browser.trashItems.first(where: { $0.id == id }) {
                    explorer.versionHistoryTarget = .trashed(item)
                }
            }
        }
    }

    @ViewBuilder
    private var deletedHistoryContent: some View {
        if browser.deletedItems.isEmpty && browser.isLoadingDeleted {
            ProgressView().controlSize(.small).frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if browser.deletedItems.isEmpty {
            let unsearched = browser.searchedDeletedQuery.isEmpty
                && browser.deletedSearchQuery.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            PaneMessage(
                symbol: "clock.arrow.circlepath",
                title: unsearched ? "No Emptied or Deleted Items" : "No Matching Deleted Items",
                detail: unsearched
                    ? "Nodes removed via Empty Trash or permanent deletion appear here so you can inspect up to \(browser.versionHistoryLimit) versions and restore any version back to Head."
                    : "Try a different filter term."
            )
        } else {
            Table(browser.deletedItems) {
                TableColumn("Name") { item in
                    HStack(spacing: 8) {
                        Image(systemName: item.symbolName)
                            .foregroundStyle(item.isDirectory ? Color.accentColor : .secondary)
                            .frame(width: 20)
                        Text(item.name).lineLimit(1).truncationMode(.middle)
                    }
                }
                .width(min: 180, ideal: 260)

                TableColumn("Original Location") { item in
                    Text(item.originalParentPath)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
                .width(min: 120, ideal: 190)

                TableColumn("Deleted") { item in
                    VStack(alignment: .leading, spacing: 1) {
                        Text(Format.shortDate(item.deletedDate)).monospacedDigit()
                        if !item.deviceName.isEmpty {
                            Text(item.deviceName).font(.caption2).foregroundStyle(.tertiary)
                        }
                    }
                    .foregroundStyle(.secondary)
                }
                .width(min: 120, ideal: 155)

                TableColumn("Size") { item in
                    Text(item.isDirectory ? "—" : UserMessages.bytes(item.size))
                        .foregroundStyle(.secondary)
                        .monospacedDigit()
                        .frame(maxWidth: .infinity, alignment: .trailing)
                }
                .width(min: 64, ideal: 84)

                TableColumn("History") { item in
                    HStack(spacing: 8) {
                        Text("\(item.versionCount) ver")
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(.quaternary.opacity(0.6), in: Capsule())
                        Button("Versions & Restore…") {
                            explorer.versionHistoryTarget = .purged(item)
                        }
                        .controlSize(.mini)
                    }
                }
                .width(min: 185, ideal: 210)
            }
        }
    }

    private var footerBar: some View {
        HStack(spacing: 8) {
            if subtab == .inTrash {
                Text(browser.trashTotal == 0 ? "No items in Trash" : UserMessages.count(browser.trashTotal, "item") + " in Trash")
                Spacer()
                if browser.hasMoreTrash {
                    Button("Load More") { Task { await browser.loadMoreTrash() } }
                        .buttonStyle(.link)
                        .disabled(browser.isLoadingTrash)
                }
            } else {
                Text(
                    browser.deletedTotal == 0
                        ? "No deleted items"
                        : "\(browser.deletedItems.count.formatted()) of \(browser.deletedTotal.formatted()) deleted items · showing up to \(browser.versionHistoryLimit) versions per node"
                )
                Spacer()
                if browser.hasMoreDeleted {
                    Button("Load More") { Task { await browser.loadMoreDeletedNodes() } }
                        .buttonStyle(.link)
                        .disabled(browser.isLoadingDeleted)
                }
            }
        }
        .font(.caption.monospacedDigit())
        .foregroundStyle(.secondary)
        .padding(.horizontal, 12)
        .frame(height: 24)
        .background(.bar)
    }

    private func scheduleDeletedFilter(now: Bool) {
        filterDebounce?.cancel()
        filterDebounce = Task {
            if !now {
                try? await Task.sleep(for: .milliseconds(250))
                if Task.isCancelled { return }
            }
            await browser.refreshDeletedNodes()
        }
    }

    private var purgeDialogTitle: String {
        purgeTargets.count == 1
            ? "Permanently delete “\(purgeTargets[0].node.displayName)”?"
            : "Permanently delete \(purgeTargets.count.formatted()) items?"
    }

    private func purgeButtonTitle(_ targets: [TrashItem]) -> String {
        targets.count == 1 ? "Delete Permanently" : "Delete \(targets.count.formatted()) Items Permanently"
    }
}
