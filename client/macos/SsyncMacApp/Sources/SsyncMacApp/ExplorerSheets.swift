import AppKit
import SsyncMacCore
import SwiftUI

/// Rename a file or folder. The name is pre-filled and focused; Return renames, Esc cancels.
struct RenameNodeSheet: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @Environment(\.dismiss) private var dismiss
    let node: VaultNode

    @State private var name: String
    @State private var working = false
    @FocusState private var focused: Bool

    init(node: VaultNode) {
        self.node = node
        _name = State(initialValue: node.displayName)
    }

    private var problem: String? {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed == node.displayName { return nil }
        return NodeNameValidation.problem(trimmed, siblings: browser.items, excludingID: node.id)
    }

    private var unchanged: Bool { name.trimmingCharacters(in: .whitespacesAndNewlines) == node.displayName }

    var body: some View {
        NameSheetLayout(
            symbol: node.symbolName,
            title: "Rename \(node.isDirectory ? "Folder" : "File")",
            subtitle: "“\(node.displayName)”",
            fieldLabel: "Name",
            name: $name,
            problem: problem,
            focused: $focused,
            primaryTitle: "Rename",
            primaryDisabled: problem != nil || unchanged || working || vm.isReadOnly,
            readOnly: vm.isReadOnly,
            working: working,
            onSubmit: submit,
            onCancel: { dismiss() }
        )
        .activateSheetWindow()
        .onAppear {
            // Focus on the next runloop tick: the sheet window is not key yet in `onAppear`, and
            // select the base name right after the field takes focus.
            DispatchQueue.main.async {
                focused = true
                selectBaseName()
            }
        }
    }

    private func submit() {
        guard problem == nil, !unchanged, !working, !vm.isReadOnly else { return }
        working = true
        Task {
            let ok = await browser.renameNode(node, to: name)
            working = false
            if ok { dismiss() }
        }
    }

    /// Selects the name without its extension, like Finder.
    private func selectBaseName() {
        guard !node.isDirectory else { return }
        DispatchQueue.main.async {
            guard let editor = NSApp.keyWindow?.firstResponder as? NSTextView else { return }
            let ext = (node.displayName as NSString).pathExtension
            let base = (node.displayName as NSString).length - (ext.isEmpty ? 0 : (ext as NSString).length + 1)
            if base > 0 { editor.setSelectedRange(NSRange(location: 0, length: base)) }
        }
    }
}

/// New folder in the current folder.
struct NewFolderSheet: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @Environment(\.dismiss) private var dismiss

    @State private var name = "untitled folder"
    @State private var working = false
    @FocusState private var focused: Bool

    private var problem: String? { NodeNameValidation.problem(name, siblings: browser.items) }

    var body: some View {
        NameSheetLayout(
            symbol: "folder.badge.plus",
            title: "New Folder",
            subtitle: "in “\(browser.currentFolderName)”",
            fieldLabel: "Name",
            name: $name,
            problem: problem,
            focused: $focused,
            primaryTitle: "Create",
            primaryDisabled: problem != nil || working || vm.isReadOnly,
            readOnly: vm.isReadOnly,
            working: working,
            onSubmit: submit,
            onCancel: { dismiss() }
        )
        .activateSheetWindow()
        .onAppear {
            name = uniqueDefault()
            // Focus on the next runloop tick: the sheet window is not key yet in `onAppear`.
            DispatchQueue.main.async { focused = true }
        }
    }

    private func submit() {
        guard problem == nil, !working, !vm.isReadOnly else { return }
        working = true
        Task {
            let created = await browser.createFolder(named: name)
            working = false
            if created != nil { dismiss() }
        }
    }

    private func uniqueDefault() -> String {
        let base = "untitled folder"
        let taken = Set(browser.items.map { $0.displayName.lowercased() })
        if !taken.contains(base) { return base }
        var i = 2
        while taken.contains("\(base) \(i)") { i += 1 }
        return "\(base) \(i)"
    }
}

/// Shared layout of the rename and new-folder sheets.
private struct NameSheetLayout: View {
    let symbol: String
    let title: String
    let subtitle: String
    let fieldLabel: String
    @Binding var name: String
    let problem: String?
    var focused: FocusState<Bool>.Binding
    let primaryTitle: String
    let primaryDisabled: Bool
    var readOnly = false
    let working: Bool
    let onSubmit: () -> Void
    let onCancel: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack(alignment: .top, spacing: 12) {
                Image(systemName: symbol)
                    .font(.system(size: 28, weight: .regular))
                    .foregroundStyle(.secondary)
                    .frame(width: 36)
                VStack(alignment: .leading, spacing: 2) {
                    Text(title).font(.headline)
                    Text(subtitle).font(.callout).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
                }
            }

            VStack(alignment: .leading, spacing: 6) {
                TextField(fieldLabel, text: $name)
                    .textFieldStyle(.roundedBorder)
                    .labelsHidden()
                    .focused(focused)
                    .onSubmit(onSubmit)
                    .autocorrectionDisabled()
                HStack(spacing: 4) {
                    if readOnly {
                        Image(systemName: "lock.doc").foregroundStyle(.orange)
                        Text(ReadOnlyCopy.help).foregroundStyle(.secondary)
                    } else if let problem {
                        Image(systemName: "exclamationmark.circle").foregroundStyle(.orange)
                        Text(problem).foregroundStyle(.secondary)
                    } else {
                        Text(" ")
                    }
                }
                .font(.caption)
                .accessibilityElement(children: .combine)
            }

            HStack {
                if working { ProgressView().controlSize(.small) }
                Spacer()
                Button("Cancel", role: .cancel, action: onCancel)
                    .keyboardShortcut(.cancelAction)
                Button(primaryTitle, action: onSubmit)
                    .keyboardShortcut(.defaultAction)
                    .buttonStyle(.borderedProminent)
                    .disabled(primaryDisabled)
            }
        }
        .padding(20)
        .frame(width: 400)
    }
}
