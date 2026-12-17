import SsyncMacCore
import SwiftUI

/// Picks a destination folder for a move: starts at the vault root, drills into folders with breadcrumbs and
/// refuses targets that make no sense (a moved folder itself, anything inside it, or the folder that already
/// holds every moved item).
struct MoveNodesSheet: View {
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @Environment(\.dismiss) private var dismiss
    let nodes: [VaultNode]

    /// Folders from below the root down to the folder being shown (empty at the root).
    @State private var path: [VaultNode] = []
    @State private var folders: [VaultNode] = []
    @State private var loading = false
    @State private var loadError: String?
    @State private var working = false
    @State private var highlighted: VaultNode.ID?
    @State private var loadTask: Task<Void, Never>?

    private var currentID: String { path.last?.id ?? VaultNode.rootID }
    private var currentName: String { path.last?.displayName ?? "Vault" }
    private var movingIDs: Set<String> { Set(nodes.map(\.id)) }

    private var problem: String? {
        MoveValidation.problem(moving: nodes, into: currentID, targetPath: path.map(\.id))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
                .padding([.horizontal, .top], 18)
                .padding(.bottom, 10)
            crumbs
                .padding(.horizontal, 14)
            Divider()
            list
                .frame(minHeight: 260)
            Divider()
            footer
                .padding(14)
        }
        .frame(width: 480, height: 460)
        .activateSheetWindow()
        .onAppear { load(VaultNode.rootID) }
        .onDisappear { loadTask?.cancel() }
        .onChange(of: browser.isUnlocked) { _, unlocked in if !unlocked { dismiss() } }
    }

    private var header: some View {
        HStack(alignment: .top, spacing: 12) {
            Image(systemName: "folder.badge.gearshape")
                .font(.system(size: 26))
                .foregroundStyle(Color.accentColor)
                .frame(width: 34)
            VStack(alignment: .leading, spacing: 2) {
                Text(nodes.count == 1 ? "Move “\(nodes[0].displayName)”" : "Move \(nodes.count.formatted()) Items")
                    .font(.headline)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Text("Choose a folder in the vault.").font(.callout).foregroundStyle(.secondary)
            }
        }
    }

    private var crumbs: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 2) {
                crumb("Vault", symbol: "lock.shield", index: -1)
                ForEach(Array(path.enumerated()), id: \.element.id) { i, node in
                    Image(systemName: "chevron.right")
                        .font(.system(size: 9, weight: .semibold))
                        .foregroundStyle(.tertiary)
                    crumb(node.displayName, symbol: nil, index: i)
                }
            }
            .frame(height: 28)
        }
        .fixedSize(horizontal: false, vertical: true)
    }

    private func crumb(_ title: String, symbol: String?, index: Int) -> some View {
        let isLast = index == path.count - 1
        return Button {
            guard !isLast else { return }
            path = Array(path.prefix(index + 1))
            load(currentID)
        } label: {
            HStack(spacing: 4) {
                if let symbol { Image(systemName: symbol).foregroundStyle(.secondary) }
                Text(title).lineLimit(1)
            }
            .font(.subheadline.weight(isLast ? .semibold : .regular))
            .foregroundStyle(isLast ? .primary : .secondary)
            .padding(.horizontal, 4)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    @ViewBuilder
    private var list: some View {
        if let loadError {
            PaneMessage(
                symbol: "exclamationmark.triangle", title: "This folder could not be opened", detail: loadError,
                actionTitle: "Try Again"
            ) { load(currentID) }
        } else if loading && folders.isEmpty {
            ProgressView().controlSize(.small).frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if folders.isEmpty {
            PaneMessage(symbol: "folder", title: "No folders in “\(currentName)”", detail: "You can move the items here.")
        } else {
            List(selection: $highlighted) {
                ForEach(folders) { folder in
                    let blocked = movingIDs.contains(folder.id)
                    HStack(spacing: 8) {
                        Image(systemName: "folder.fill").foregroundStyle(blocked ? Color.secondary : Color.accentColor)
                        Text(folder.displayName).lineLimit(1).truncationMode(.middle)
                        Spacer()
                        if blocked {
                            Text("Being moved").font(.caption).foregroundStyle(.secondary)
                        } else {
                            Image(systemName: "chevron.right").font(.caption).foregroundStyle(.tertiary)
                        }
                    }
                    .opacity(blocked ? 0.5 : 1)
                    .contentShape(Rectangle())
                    .tag(folder.id)
                    .onTapGesture(count: 2) { if !blocked { drill(into: folder) } }
                    .onTapGesture { highlighted = folder.id }
                }
            }
            .listStyle(.inset)
            .onKeyPress(.rightArrow) {
                guard let id = highlighted, let f = folders.first(where: { $0.id == id }), !movingIDs.contains(id)
                else { return .ignored }
                drill(into: f)
                return .handled
            }
            .onKeyPress(.leftArrow) {
                guard !path.isEmpty else { return .ignored }
                path.removeLast()
                load(currentID)
                return .handled
            }
        }
    }

    private var footer: some View {
        HStack(spacing: 8) {
            if let problem {
                Label(problem, systemImage: "exclamationmark.circle")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            } else {
                Text("Move into “\(currentName)”").font(.caption).foregroundStyle(.secondary).lineLimit(1)
            }
            Spacer()
            if working { ProgressView().controlSize(.small) }
            Button("Cancel", role: .cancel) { dismiss() }
                .keyboardShortcut(.cancelAction)
            Button("Move Here") { move() }
                .keyboardShortcut(.defaultAction)
                .buttonStyle(.borderedProminent)
                .disabled(problem != nil || working || loading)
        }
    }

    private func drill(into folder: VaultNode) {
        path.append(folder)
        load(folder.id)
    }

    private func load(_ id: String) {
        loadTask?.cancel()
        loading = true
        loadError = nil
        folders = []
        highlighted = nil
        loadTask = Task {
            do {
                let list = try await browser.listSubfolders(in: id)
                guard !Task.isCancelled, id == currentID else { return }
                folders = list
                loading = false
            } catch {
                guard !Task.isCancelled, id == currentID else { return }
                loadError = UserMessages.describe(error)
                loading = false
            }
        }
    }

    private func move() {
        guard problem == nil, !working else { return }
        working = true
        let target = currentID
        Task {
            let ok = await browser.moveNodes(nodes, to: target)
            working = false
            if ok { dismiss() }
        }
    }
}
