import SsyncMacCore
import SwiftUI

/// Shown before an upload when some of the chosen files already exist in the target folder.
/// Nothing is uploaded until the user confirms; Cancel All drops the whole batch.
struct UploadConflictSheet: View {
    @EnvironmentObject private var vm: VaultViewModel
    @Environment(\.dismiss) private var dismiss
    let batch: PendingUploadBatch

    @State private var decisions: [String: ConflictPolicy]

    init(batch: PendingUploadBatch) {
        self.batch = batch
        _decisions = State(initialValue: batch.defaultDecisions)
    }

    private var outcome: (upload: Int, overwrite: Int, keepBoth: Int, skip: Int) { batch.outcome(decisions) }

    var body: some View {
        VStack(spacing: 0) {
            header
                .padding(.horizontal, 20)
                .padding(.top, 20)
                .padding(.bottom, 12)
            bulkBar
                .padding(.horizontal, 20)
                .padding(.bottom, 10)
            Divider()
            List {
                ForEach(batch.conflicts) { conflict in
                    ConflictRow(conflict: conflict, policy: binding(for: conflict))
                        .listRowSeparator(.visible)
                }
            }
            .listStyle(.inset)
            .alternatingRowBackgrounds(.enabled)
            Divider()
            footer
                .padding(.horizontal, 20)
                .padding(.vertical, 14)
                .background(.bar)
        }
        .frame(width: 620)
        .frame(minHeight: 380, idealHeight: 480)
    }

    // MARK: Parts

    private var header: some View {
        HStack(alignment: .top, spacing: 12) {
            Image(systemName: "doc.on.doc")
                .font(.system(size: 26))
                .foregroundStyle(.secondary)
                .frame(width: 36)
            VStack(alignment: .leading, spacing: 3) {
                Text(title).font(.headline).lineLimit(2)
                Text(subtitle)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .monospacedDigit()
            }
            Spacer(minLength: 0)
        }
    }

    private var title: String {
        let n = batch.conflicts.count
        return "\(n.formatted()) \(n == 1 ? "item already exists" : "items already exist") in “\(batch.targetFolderName)”"
    }

    private var subtitle: String {
        let selected = UserMessages.count(UInt64(batch.totalFiles), "file")
        let new = batch.newFilesCount
        return new == 0
            ? "All \(selected) selected for upload are duplicates. Choose what to do with each."
            : "\(selected) selected · \(new.formatted()) new · \(batch.conflicts.count.formatted()) duplicate\(batch.conflicts.count == 1 ? "" : "s")"
    }

    private var bulkBar: some View {
        HStack(spacing: 8) {
            Text("Apply to all:").font(.callout).foregroundStyle(.secondary)
            Button("Skip All") { setAll(.skip) }
            Button("Overwrite All") { setAll(.overwrite) }
                .disabled(!batch.conflicts.contains { $0.conflictKind == .sameName })
            Button("Keep Both for All") { setAll(.keepBoth) }
                .disabled(!batch.conflicts.contains { $0.conflictKind == .sameName })
            Spacer()
        }
        .controlSize(.small)
    }

    private var footer: some View {
        HStack(spacing: 10) {
            Text(footnote)
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(2)
            Spacer()
            Button("Cancel All", role: .cancel) {
                vm.cancelPendingConflictBatch()
                dismiss()
            }
            .keyboardShortcut(.cancelAction)
            .help("Upload nothing from this selection")
            Button(primaryTitle) {
                let chosen = decisions
                let targetBatch = batch
                Task { await vm.confirmConflictResolution(chosen, batch: targetBatch) }
            }
            .keyboardShortcut(.defaultAction)
            .buttonStyle(.borderedProminent)
            .disabled(outcome.upload == 0 && outcome.skip == 0)
        }
    }

    private var footnote: String {
        if outcome.overwrite > 0 {
            return "Overwritten files are replaced in the vault on every device."
        }
        return "Keep Both adds a number to the new file’s name."
    }

    private var primaryTitle: String {
        let o = outcome
        if o.upload == 0 { return "Skip All Duplicates" }
        let files = "\(o.upload.formatted()) \(o.upload == 1 ? "File" : "Files")"
        var detail: [String] = []
        if o.overwrite > 0 { detail.append("\(o.overwrite.formatted()) Overwrite") }
        if o.skip > 0 { detail.append("\(o.skip.formatted()) Skip") }
        if detail.isEmpty && o.keepBoth == 0 { return "Upload \(o.upload.formatted()) New \(o.upload == 1 ? "File" : "Files")" }
        return detail.isEmpty ? "Upload \(files)" : "Upload \(files) (\(detail.joined(separator: ", ")))"
    }

    // MARK: Decisions

    private func binding(for c: UploadConflictItem) -> Binding<ConflictPolicy> {
        Binding(
            get: { PendingUploadBatch.effectivePolicy(c, decisions[c.relativePath]) },
            set: { decisions[c.relativePath] = c.allowedPolicies.contains($0) ? $0 : .skip })
    }

    private func setAll(_ policy: ConflictPolicy) {
        for c in batch.conflicts {
            decisions[c.relativePath] = c.allowedPolicies.contains(policy) ? policy : .skip
        }
    }
}

/// One duplicate: the local copy against the vault copy, plus the per-file decision.
private struct ConflictRow: View {
    let conflict: UploadConflictItem
    @Binding var policy: ConflictPolicy

    var body: some View {
        HStack(alignment: .center, spacing: 12) {
            Image(systemName: conflict.localKind == .dir ? "folder" : "doc")
                .font(.system(size: 18))
                .foregroundStyle(.secondary)
                .frame(width: 24)
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Text(conflict.relativePath)
                        .font(.callout.weight(.medium))
                        .lineLimit(1)
                        .truncationMode(.middle)
                    MatchBadge(conflict: conflict)
                }
                Grid(alignment: .leading, horizontalSpacing: 6, verticalSpacing: 1) {
                    GridRow {
                        Text("This Mac").foregroundStyle(.tertiary)
                        Text(describe(size: conflict.localSize, date: conflict.localModified, kind: conflict.localKind))
                    }
                    GridRow {
                        Text("In Vault").foregroundStyle(.tertiary)
                        Text(describe(
                            size: conflict.existing.size, date: conflict.existing.modified, kind: conflict.existing.kind))
                    }
                }
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
            }
            Spacer(minLength: 8)
            if conflict.conflictKind == .kindMismatch {
                Text("Skip")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .frame(width: 120, alignment: .trailing)
                    .help("A file and a folder can’t share a name, so this item can only be skipped.")
            } else {
                Picker("Action", selection: $policy) {
                    ForEach(conflict.allowedPolicies) { Text($0.label).tag($0) }
                }
                .labelsHidden()
                .pickerStyle(.menu)
                .frame(width: 120)
            }
        }
        .padding(.vertical, 4)
        .accessibilityElement(children: .contain)
    }

    private func describe(size: UInt64, date: Date?, kind: NodeKind) -> String {
        let s = kind == .dir ? "Folder" : UserMessages.bytes(size)
        guard let date else { return s }
        return "\(s) · \(date.formatted(date: .abbreviated, time: .shortened))"
    }
}

private struct MatchBadge: View {
    let conflict: UploadConflictItem

    var body: some View {
        let (text, symbol, tint): (String, String, Color) =
            if conflict.conflictKind == .kindMismatch {
                ("Folder conflict", "exclamationmark.triangle", .orange)
            } else if conflict.likelyIdentical {
                ("Likely identical", "equal.circle", .green)
            } else {
                ("Different", "arrow.left.arrow.right.circle", .secondary)
            }
        Label(text, systemImage: symbol)
            .labelStyle(.titleAndIcon)
            .font(.caption2.weight(.medium))
            .foregroundStyle(tint)
            .padding(.horizontal, 6)
            .padding(.vertical, 1)
            .background(tint.opacity(0.12), in: RoundedRectangle(cornerRadius: 4))
            .fixedSize()
    }
}
