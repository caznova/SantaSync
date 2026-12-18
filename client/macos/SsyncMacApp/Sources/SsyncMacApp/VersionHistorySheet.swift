import AppKit
import SsyncMacCore
import SwiftUI

/// Inspects up to `versionHistoryLimit` (default 5) historical versions of a live, trashed, or
/// permanently deleted (`removed = 1` / Emptied from Trash) node, previews file versions in RAM,
/// exports copies, or restores any version to become the new live Head.
struct VersionHistorySheet: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState
    @Environment(\.dismiss) private var dismiss

    let subject: VersionHistorySubject

    @State private var versions: [VaultNodeVersion] = []
    @State private var maxVersions: UInt32 = VersionHistoryLimits.defaultMaxVersions
    @State private var selectedVersionID: String?
    @State private var isLoading = true
    @State private var errorMessage: String?
    @State private var isRestoring = false
    @State private var preview: FilePreviewData?
    @State private var isLoadingPreview = false
    @State private var previewGeneration: UInt64 = 0

    private var selectedVersion: VaultNodeVersion? {
        if let id = selectedVersionID, let found = versions.first(where: { $0.id == id }) {
            return found
        }
        return versions.first
    }

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            content
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            Divider()
            footer
        }
        .frame(width: 740, height: 480)
        .activateSheetWindow()
        .task(id: subject.id) {
            await loadVersions()
        }
        .onChange(of: selectedVersionID) { _, _ in
            Task { await loadVersionPreview() }
        }
        .onChange(of: explorer.wipeGeneration) { _, _ in
            wipePreviewAndClose()
        }
        .onChange(of: browser.isUnlocked) { _, unlocked in
            if !unlocked { wipePreviewAndClose() }
        }
    }

    private var header: some View {
        HStack(spacing: 12) {
            Image(systemName: subject.isDirectory ? "folder.fill" : "clock.arrow.circlepath")
                .font(.system(size: 24))
                .foregroundStyle(subject.isDirectory ? Color.accentColor : .secondary)
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 8) {
                    Text(subject.displayName)
                        .font(.headline)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    lifecyclePill(subject.lifecycle)
                }
                Text(subtitleText)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            Spacer()
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 12)
        .background(.bar)
    }

    private var subtitleText: String {
        var parts = ["Showing up to \(maxVersions) most recent versions (configurable in Settings)"]
        if let origin = subject.originPath, !origin.isEmpty {
            parts.insert("Original folder: \(origin)", at: 0)
        }
        return parts.joined(separator: " · ")
    }

    @ViewBuilder
    private var content: some View {
        if isLoading {
            ProgressView("Loading version history…")
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if let errorMessage {
            PaneMessage(
                symbol: "exclamationmark.triangle",
                title: "Could Not Load Version History",
                detail: errorMessage,
                actionTitle: "Try Again"
            ) {
                Task { await loadVersions() }
            }
        } else if versions.isEmpty {
            PaneMessage(
                symbol: "clock",
                title: "No Versions Recorded",
                detail: "No version entries are available for this item."
            )
        } else {
            HSplitView {
                versionsList
                    .frame(minWidth: 260, idealWidth: 290, maxWidth: 340)
                versionDetailPane
                    .frame(minWidth: 360, maxWidth: .infinity)
            }
        }
    }

    private var versionsList: some View {
        List(versions, selection: $selectedVersionID) { v in
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 6) {
                    Text("Seq #\(v.versionSeq)")
                        .font(.callout.weight(.semibold).monospacedDigit())
                    if v.isCurrentHead {
                        Text("Current Head")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(.green)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 1)
                            .background(Color.green.opacity(0.14), in: Capsule())
                    }
                    Spacer()
                    if !v.isDirectory {
                        Text(UserMessages.bytes(v.size))
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                }
                Text(Format.shortDate(v.created ?? v.modified))
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
                HStack(spacing: 4) {
                    Text(v.name)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    if !v.deviceName.isEmpty {
                        Text("·")
                        Text(v.deviceName).lineLimit(1)
                    }
                }
                .font(.caption2)
                .foregroundStyle(.tertiary)
            }
            .padding(.vertical, 3)
            .tag(v.id)
        }
        .listStyle(.inset)
    }

    @ViewBuilder
    private var versionDetailPane: some View {
        if let v = selectedVersion {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    HStack(alignment: .firstTextBaseline) {
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Version #\(v.versionSeq)")
                                .font(.title3.weight(.semibold).monospacedDigit())
                            Text("Path at version: \(v.parentPath == "/" ? "" : v.parentPath)/\(v.name)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .textSelection(.enabled)
                        }
                        Spacer()
                        if !v.isDirectory {
                            Button {
                                ExportPanel.runVersion(v, browser: browser)
                            } label: {
                                Label("Export Copy…", systemImage: "square.and.arrow.down")
                            }
                            .controlSize(.small)
                        }
                    }

                    versionPreviewArea(for: v)

                    Divider()

                    Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 6) {
                        metaRow("Status", v.isCurrentHead ? "Current Live Head" : v.lifecycle.label)
                        if !v.isDirectory {
                            metaRow("Size", UserMessages.bytes(v.size))
                        }
                        metaRow("Modified", UserMessages.date(v.modified))
                        metaRow("Recorded", UserMessages.date(v.created))
                        if !v.deviceName.isEmpty {
                            metaRow("Device", v.deviceName)
                        }
                        if !v.shortHash.isEmpty {
                            metaRow("Content Hash", v.shortHash + "…")
                        }
                    }
                    .font(.callout)
                }
                .padding(16)
            }
        } else {
            PaneMessage(symbol: "clock", title: "Select a Version", detail: "Pick a version on the left to inspect or restore it.")
        }
    }

    @ViewBuilder
    private func versionPreviewArea(for v: VaultNodeVersion) -> some View {
        if v.isDirectory {
            HStack(spacing: 10) {
                Image(systemName: "folder.fill").font(.title2).foregroundStyle(Color.accentColor)
                Text(
                    v.lifecycle == .purged
                        ? "Restoring this folder revives the folder and its deleted contents back into the live vault."
                        : "Folder snapshot metadata."
                )
                .font(.callout)
                .foregroundStyle(.secondary)
            }
            .padding(12)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(.quaternary.opacity(0.35), in: RoundedRectangle(cornerRadius: 8))
        } else if isLoadingPreview {
            ProgressView("Decrypting preview in memory…")
                .controlSize(.small)
                .frame(maxWidth: .infinity)
                .frame(height: 160)
                .background(.quaternary.opacity(0.25), in: RoundedRectangle(cornerRadius: 8))
        } else if let preview, preview.nodeID == v.id {
            switch preview.content {
            case .image(let data):
                if let image = InMemoryImageDecoder.decode(data, maxPixelSize: 1024) {
                    Image(nsImage: image)
                        .resizable()
                        .aspectRatio(contentMode: .fit)
                        .frame(maxWidth: .infinity, maxHeight: 220)
                        .clipShape(RoundedRectangle(cornerRadius: 8))
                } else {
                    previewNote("Image preview could not be decoded. Export a copy to inspect it.")
                }
            case .text(let text):
                VStack(alignment: .leading, spacing: 4) {
                    ScrollView {
                        Text(text)
                            .font(.system(.caption, design: .monospaced))
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(8)
                    }
                    .frame(height: 180)
                    .background(.quaternary.opacity(0.35), in: RoundedRectangle(cornerRadius: 8))
                    if preview.truncated {
                        Text("Showing first \(UserMessages.bytes(UInt64(VaultBrowserViewModel.maxTextPreviewBytes))) in memory.")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                }
            case .unavailable(let reason):
                previewNote(reason)
            }
        }
    }

    private func previewNote(_ reason: String) -> some View {
        HStack(spacing: 8) {
            Image(systemName: "doc").foregroundStyle(.secondary)
            Text(reason).font(.caption).foregroundStyle(.secondary)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.quaternary.opacity(0.3), in: RoundedRectangle(cornerRadius: 8))
    }

    private var footer: some View {
        HStack {
            if vm.isReadOnly {
                Label(ReadOnlyCopy.help, systemImage: "lock.doc")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else if let v = selectedVersion, v.isCurrentHead && subject.lifecycle == .live {
                Text("This version is already the active Head.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else if selectedVersion != nil {
                Text("Restoring publishes a new signed Head record without overwriting older log history.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            if isRestoring {
                ProgressView().controlSize(.small)
            }
            Button("Close", role: .cancel) {
                preview = nil
                dismiss()
            }
            .keyboardShortcut(.cancelAction)

            if let v = selectedVersion {
                Button {
                    restore(v)
                } label: {
                    Label(restoreButtonLabel(for: v), systemImage: "arrow.uturn.backward.circle.fill")
                }
                .keyboardShortcut(.defaultAction)
                .buttonStyle(.borderedProminent)
                .disabled(vm.isReadOnly || isRestoring || (v.isCurrentHead && subject.lifecycle == .live))
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        .background(.bar)
    }

    private func restoreButtonLabel(for v: VaultNodeVersion) -> String {
        switch subject.lifecycle {
        case .live: "Restore Seq #\(v.versionSeq) as Head"
        case .trashed: "Restore from Trash as Head"
        case .purged: "Recover Deleted Seq #\(v.versionSeq) as Head"
        }
    }

    @ViewBuilder
    private func lifecyclePill(_ lifecycle: VaultNodeLifecycle) -> some View {
        let color: Color =
            switch lifecycle {
            case .live: .blue
            case .trashed: .orange
            case .purged: .red
            }
        Text(lifecycle.label)
            .font(.caption2.weight(.semibold))
            .foregroundStyle(color)
            .padding(.horizontal, 7)
            .padding(.vertical, 2)
            .background(color.opacity(0.13), in: Capsule())
    }

    private func metaRow(_ label: String, _ value: String) -> some View {
        GridRow {
            Text(label).foregroundStyle(.secondary).gridColumnAlignment(.trailing)
            Text(value).monospacedDigit().textSelection(.enabled)
        }
    }

    private func loadVersions() async {
        isLoading = true
        errorMessage = nil
        do {
            let list = try await browser.listNodeVersions(id: subject.id)
            versions = list.items
            maxVersions = list.maxVersions
            if selectedVersionID == nil || !versions.contains(where: { $0.id == selectedVersionID }) {
                selectedVersionID = versions.first?.id
            }
            isLoading = false
            await loadVersionPreview()
        } catch {
            errorMessage = UserMessages.describe(error)
            isLoading = false
        }
    }

    private func loadVersionPreview() async {
        previewGeneration &+= 1
        let pg = previewGeneration
        preview = nil
        isLoadingPreview = false
        guard browser.isUnlocked, let v = selectedVersion, !v.isDirectory else { return }
        let maxBytes: UInt32
        if v.isText {
            maxBytes = VaultBrowserViewModel.maxTextPreviewBytes
        } else if v.isImage && v.size <= UInt64(VaultBrowserViewModel.maxPreviewBytes) {
            maxBytes = VaultBrowserViewModel.maxPreviewBytes
        } else {
            preview = FilePreviewData(
                nodeID: v.id,
                content: .unavailable("In-memory preview is available for text and images up to 8 MB. Use “Export Copy…” to inspect other files."),
                mime: "", size: v.size, truncated: false)
            return
        }
        isLoadingPreview = true
        defer { if pg == previewGeneration { isLoadingPreview = false } }
        do {
            let res = try await browser.readNodeVersionPreview(id: v.nodeID, versionSeq: v.versionSeq, maxBytes: maxBytes)
            guard pg == previewGeneration, browser.isUnlocked else { return }
            guard let data = Data(base64Encoded: res.dataB64) else { return }
            let content: FilePreviewData.Content
            if v.isText || res.mime.hasPrefix("text/") {
                content = data.contains(0)
                    ? .unavailable("Binary file — export a copy to open it.")
                    : .text(String(decoding: data, as: UTF8.self))
            } else if res.truncated {
                content = .unavailable("Image exceeds preview limit — export a copy to view it.")
            } else {
                content = .image(data)
            }
            preview = FilePreviewData(
                nodeID: v.id, content: content, mime: res.mime, size: res.size, truncated: res.truncated)
        } catch {
            guard pg == previewGeneration else { return }
            preview = FilePreviewData(
                nodeID: v.id, content: .unavailable(UserMessages.describe(error)), mime: "", size: v.size,
                truncated: false)
        }
    }

    private func restore(_ v: VaultNodeVersion) {
        guard !isRestoring, !vm.isReadOnly else { return }
        isRestoring = true
        Task {
            let restored = await browser.restoreNodeVersion(
                id: v.nodeID, versionSeq: v.versionSeq, displayName: v.name)
            isRestoring = false
            if restored != nil {
                preview = nil
                dismiss()
            }
        }
    }

    private func wipePreviewAndClose() {
        previewGeneration &+= 1
        preview = nil
        versions = []
        dismiss()
    }
}

/// Shared picker/stepper for configuring `version_history_limit` (1–50, default 5) inside SQLCipher `store.db`.
struct VersionHistoryLimitControl: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    var compact = false

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 8) {
                Text("Max versions shown")
                Spacer()
                if vm.vaultState == .unlocked {
                    Stepper(
                        value: Binding(
                            get: { Int(browser.versionHistoryLimit) },
                            set: { next in
                                let clamped = UInt32(min(max(next, Int(VersionHistoryLimits.minVersions)), Int(VersionHistoryLimits.maxVersions)))
                                Task { await browser.setVersionHistoryLimit(clamped) }
                            }
                        ),
                        in: Int(VersionHistoryLimits.minVersions)...Int(VersionHistoryLimits.maxVersions)
                    ) {
                        Text("\(browser.versionHistoryLimit)")
                            .font(.callout.monospacedDigit().weight(.medium))
                            .frame(minWidth: 24, alignment: .trailing)
                    }
                    .disabled(browser.isApplyingVersionLimit)

                    Button("Default (5)") {
                        Task { await browser.setVersionHistoryLimit(VersionHistoryLimits.defaultMaxVersions) }
                    }
                    .controlSize(.small)
                    .disabled(
                        browser.isApplyingVersionLimit
                            || browser.versionHistoryLimit == VersionHistoryLimits.defaultMaxVersions
                    )
                } else {
                    Text("Default \(VersionHistoryLimits.defaultMaxVersions) (unlock to change)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            if !compact {
                Text(
                    "Caps how many recent versions appear in Version History (including items emptied from Trash). Stored encrypted inside the local vault database."
                )
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            }
        }
        .task(id: vm.vaultState) {
            if vm.vaultState == .unlocked {
                await browser.refreshVersionHistoryLimit()
            }
        }
    }
}
