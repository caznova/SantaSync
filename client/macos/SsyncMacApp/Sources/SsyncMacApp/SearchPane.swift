import SsyncMacCore
import SwiftUI

struct SearchPane: View {
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @FocusState private var fieldFocused: Bool
    @State private var debounce: Task<Void, Never>?

    var body: some View {
        VStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 6) {
                    Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
                    TextField("Search names", text: $browser.searchQuery)
                        .textFieldStyle(.plain)
                        .font(.title3)
                        .autocorrectionDisabled()
                        .textContentType(nil)
                        .focused($fieldFocused)
                        .onSubmit { run(now: true) }
                    if browser.isSearching { ProgressView().controlSize(.small) }
                    if !browser.searchQuery.isEmpty {
                        Button {
                            browser.clearSearch()
                            fieldFocused = true
                        } label: {
                            Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                        .help("Clear search")
                    }
                }
                .padding(8)
                .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 8))
                Text(UserMessages.searchScopeNote)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            .padding(12)
            Divider()
            results.frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .navigationTitle("Search")
        .onAppear {
            // Focus on the next runloop tick: the window may not be key yet in `onAppear`.
            DispatchQueue.main.async { fieldFocused = true }
        }
        .onChange(of: browser.searchQuery) { _, _ in run(now: false) }
        .onDisappear { debounce?.cancel() }
    }

    @ViewBuilder
    private var results: some View {
        if browser.searchedQuery.isEmpty {
            PaneMessage(
                symbol: "magnifyingglass", title: "Find files and folders",
                detail: "Type part of a name. Every word must match; letter case is ignored.")
        } else if browser.searchResults.isEmpty && !browser.isSearching {
            PaneMessage(
                symbol: "questionmark.folder", title: "No names match “\(browser.searchedQuery)”",
                detail: "Only names are searched, not file contents. Try fewer or shorter words.",
                actionTitle: "Clear Search"
            ) { browser.clearSearch() }
        } else {
            Table(browser.searchResults, selection: selection) {
                TableColumn("Name") { node in
                    HStack(spacing: 8) {
                        NodeIcon(node: node, size: 20)
                        Text(node.displayName).lineLimit(1).truncationMode(.middle)
                        Spacer(minLength: 4)
                        NodeStateBadges(node: node, compact: true).font(.caption)
                    }
                    .onAppear {
                        if browser.searchHasMore, !browser.isSearching, node.id == browser.searchResults.last?.id {
                            DispatchQueue.main.async {
                                Task { @MainActor in await browser.loadMoreSearch() }
                            }
                        }
                    }
                }
                .width(min: 220, ideal: 360)
                TableColumn("Date Modified") { node in
                    Text(Format.shortDate(node.modified)).foregroundStyle(.secondary).monospacedDigit()
                }
                .width(min: 120, ideal: 160)
                TableColumn("Size") { node in
                    Text(Format.size(node)).foregroundStyle(.secondary).monospacedDigit()
                        .frame(maxWidth: .infinity, alignment: .trailing)
                }
                .width(min: 60, ideal: 80)
                TableColumn("") { node in
                    Button("Show in Folder") { Task { await browser.openContainingFolder(node) } }
                        .buttonStyle(.link)
                        .font(.callout)
                }
                .width(110)
            }
            .contextMenu(forSelectionType: VaultNode.ID.self) { ids in
                let nodes = browser.searchResults.filter { ids.contains($0.id) }
                if nodes.count == 1, let node = nodes.first {
                    NodeActions(node: node, showOpen: false, showInFolder: true)
                } else if nodes.count > 1 {
                    MultiNodeActions(nodes: nodes)
                }
            } primaryAction: { ids in
                guard ids.count == 1, let node = node(ids.first) else { return }
                Task {
                    if node.isDirectory {
                        browser.section = .files
                        await browser.openFolder(node.id)
                    } else {
                        await browser.openContainingFolder(node)
                    }
                }
            }
        }
    }

    private var selection: Binding<Set<VaultNode.ID>> {
        Binding(get: { browser.selectedIDs }, set: { browser.setSelection($0) })
    }

    private func node(_ id: VaultNode.ID?) -> VaultNode? {
        id.flatMap { id in browser.searchResults.first(where: { $0.id == id }) }
    }

    private func run(now: Bool) {
        debounce?.cancel()
        debounce = Task {
            if !now {
                try? await Task.sleep(for: .milliseconds(250))
                if Task.isCancelled { return }
            }
            await browser.runSearch()
        }
    }
}
