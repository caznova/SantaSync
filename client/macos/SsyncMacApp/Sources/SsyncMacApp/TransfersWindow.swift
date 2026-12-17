import SsyncMacCore
import SwiftUI

/// Session upload/export history and the opt-in persistent upload queue.
struct TransfersWindow: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel

    enum Filter: String, CaseIterable, Identifiable {
        case all = "All"
        case active = "Active"
        case uploads = "Uploads"
        case downloads = "Downloads"
        case issues = "Issues"
        var id: String { rawValue }
    }

    @State private var filter: Filter = .all
    @State private var showDurableQueue = false

    var body: some View {
        Group {
            if vm.screen != .unlocked {
                PaneMessage(
                    symbol: "lock", title: "The vault is locked",
                    detail: "Unlock the vault to upload, export, or view queued files.")
            } else {
                VStack(spacing: 0) {
                    Picker("Transfer list", selection: $showDurableQueue) {
                        Text("Session").tag(false)
                        Text("Persistent Queue").tag(true)
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .padding(10)
                    Divider()
                    if showDurableQueue { DurableQueuePane() }
                    else { sessionTransfers }
                }
            }
        }
        .frame(minWidth: 460, minHeight: 280)
        .trackStandardWindow(.transfers)
        .background(.windowBackground)
        .navigationTitle("Transfers")
    }

    @ViewBuilder
    private var sessionTransfers: some View {
        if vm.transfers.isEmpty {
            PaneMessage(
                symbol: "arrow.up.arrow.down.circle", title: "No transfers",
                detail: "Files you upload or export appear here with their progress.",
                actionTitle: "Upload Files…"
            ) {
                UploadPanel.run(vm: vm, browser: browser)
            }
        } else {
            VStack(spacing: 0) {
                TransferSummaryBar(filter: $filter)
                Divider()
                list
            }
        }
    }

    private var filtered: [UploadTransferItem] {
        switch filter {
        case .all: vm.transfers
        case .active: vm.transfers.filter { $0.status.isPending }
        case .uploads: vm.transfers.filter(\.isUpload)
        case .downloads: vm.transfers.filter(\.isExport)
        case .issues: vm.transfers.filter { $0.status.isIssue }
        }
    }

    @ViewBuilder
    private var list: some View {
        let rows = filtered
        if rows.isEmpty {
            PaneMessage(
                symbol: filter == .issues ? "checkmark.circle" : "pause.circle",
                title: emptyTitle,
                actionTitle: "Show All"
            ) { filter = .all }
        } else {
            List(rows) { item in
                TransferRow(item: item)
                    .listRowSeparator(.visible)
            }
            .listStyle(.inset)
        }
    }

    private var emptyTitle: String {
        switch filter {
        case .all: "No transfers"
        case .active: "Nothing is transferring"
        case .uploads: "No uploads"
        case .downloads: "No exports"
        case .issues: "No failed or cancelled transfers"
        }
    }
}

/// Overall progress with speed, ETA and batch actions.
private struct TransferSummaryBar: View {
    @EnvironmentObject private var vm: VaultViewModel
    @Binding var filter: TransfersWindow.Filter

    var body: some View {
        let o = vm.overallTransferProgress
        let active = vm.hasActiveTransfers
        VStack(alignment: .leading, spacing: 8) {
            if vm.isTransfersPaused {
                HStack(spacing: 6) {
                    Image(systemName: "pause.circle.fill").foregroundStyle(.orange)
                    Text(pausedText).font(.callout)
                    Spacer()
                    Button("Resume") { Task { await vm.resumeTransfers() } }
                        .controlSize(.small)
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .background(Color.orange.opacity(0.10), in: RoundedRectangle(cornerRadius: 6))
            }
            HStack(alignment: .firstTextBaseline) {
                Text(headline(o, active: active))
                    .font(.headline)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Spacer()
                if active {
                    Text(UserMessages.percent(o.fraction))
                        .font(.callout.weight(.medium).monospacedDigit())
                }
            }
            ProgressView(value: o.fraction)
                .progressViewStyle(.linear)
                .tint(vm.failedTransfersCount > 0 && !active ? .orange : .accentColor)
            HStack(spacing: 6) {
                Text("\(o.filesDone.formatted()) of \(o.filesTotal.formatted()) files")
                Text("·").foregroundStyle(.tertiary)
                Text("\(UserMessages.bytes(o.bytesDone)) of \(UserMessages.bytes(o.bytesTotal))")
                if active, o.bytesPerSecond > 0 {
                    Text("·").foregroundStyle(.tertiary)
                    Text(UserMessages.rate(o.bytesPerSecond))
                }
                if active, let eta = o.etaSeconds {
                    Text("·").foregroundStyle(.tertiary)
                    Text(UserMessages.eta(eta))
                }
                Spacer(minLength: 8)
            }
            .font(.caption.monospacedDigit())
            .foregroundStyle(.secondary)
            .lineLimit(1)

            HStack(spacing: 8) {
                Picker("Show", selection: $filter) {
                    ForEach(TransfersWindow.Filter.allCases) { Text($0.rawValue).tag($0) }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
                Spacer()
                PauseResumeButton()
                Button("Clear Finished") { vm.clearFinishedTransfers() }
                    .disabled(!vm.transfers.contains { $0.status.isFinished })
                Button("Cancel All", role: .destructive) { Task { await vm.cancelAllTransfers() } }
                    .disabled(!active)
            }
            .controlSize(.small)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 12)
        .background(.bar)
    }

    private var pausedText: String {
        let n = vm.pausedQueuedCount
        let running = vm.transfers.contains { $0.status.isActive }
        var t = "Transfers paused"
        if n > 0 { t += " · \(UserMessages.count(UInt64(n), "item")) waiting" }
        if running { t += " · the current item finishes first" }
        return t
    }

    private func headline(_ o: TransferOverview, active: Bool) -> String {
        let current = vm.transfers.first { $0.status.isActive }
        if let current {
            let verb = current.isExport ? "Exporting" : "Uploading"
            return "\(verb) “\(current.fileName)”"
        }
        if active { return vm.isTransfersPaused ? "Paused" : "Transferring…" }
        let failed = vm.failedTransfersCount
        if failed > 0 { return "\(UserMessages.count(UInt64(failed), "transfer")) failed" }
        return "All transfers finished"
    }
}

/// Pauses the queue (the item in flight finishes) or resumes it.
struct PauseResumeButton: View {
    @EnvironmentObject private var vm: VaultViewModel

    var body: some View {
        if vm.isTransfersPaused {
            Button {
                Task { await vm.resumeTransfers() }
            } label: {
                Label("Resume", systemImage: "play.fill")
            }
            .help("Start the queued transfers again")
        } else {
            Button {
                vm.pauseTransfers()
            } label: {
                Label("Pause", systemImage: "pause.fill")
            }
            .disabled(!vm.hasActiveTransfers)
            .help("Pause after the current item; queued transfers wait")
        }
    }
}

/// One file: icon, name and destination, progress while running, a status pill and Cancel / Retry.
private struct TransferRow: View {
    @EnvironmentObject private var vm: VaultViewModel
    let item: UploadTransferItem

    var body: some View {
        HStack(alignment: .center, spacing: 10) {
            ZStack(alignment: .bottomTrailing) {
                Image(systemName: item.isExport ? "folder" : Self.symbol(for: item.fileName))
                    .font(.system(size: 18))
                    .foregroundStyle(.secondary)
                    .frame(width: 24, height: 24)
                Image(systemName: item.isExport ? "arrow.down.circle.fill" : "arrow.up.circle.fill")
                    .font(.system(size: 10))
                    .foregroundStyle(item.isExport ? Color.green : Color.accentColor)
                    .background(Circle().fill(.background))
                    .offset(x: 4, y: 3)
                    .accessibilityLabel(item.isExport ? "Export" : "Upload")
            }
            .frame(width: 28)
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Text(item.fileName)
                        .font(.callout.weight(.medium))
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer(minLength: 6)
                    TransferStatusPill(item: item, paused: vm.isTransfersPaused)
                }
                if item.status.isActive {
                    ProgressView(value: item.fraction)
                        .progressViewStyle(.linear)
                        .controlSize(.small)
                }
                detailLine
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }
            actionButton
                .frame(width: 22)
        }
        .padding(.vertical, 3)
        .accessibilityElement(children: .combine)
    }

    @ViewBuilder
    private var detailLine: some View {
        switch item.status {
        case .uploading, .preparing, .committing, .exporting:
            HStack(spacing: 4) {
                if item.isExport && item.filesTotal > 1 {
                    Text("\(item.filesDone.formatted()) of \(item.filesTotal.formatted()) files ·")
                }
                Text("\(UserMessages.bytes(item.bytesDone)) of \(UserMessages.bytes(item.bytesTotal))")
                if item.bytesPerSecond > 0 {
                    Text("· \(UserMessages.rate(item.bytesPerSecond))")
                }
                if let eta = item.etaSeconds { Text("· \(UserMessages.eta(eta))") }
                Spacer(minLength: 0)
            }
        case .failed(let message):
            Text(message)
        case .queued where vm.isTransfersPaused:
            Text("Paused · \(UserMessages.bytes(item.bytesTotal)) · to “\(item.destinationCaption)”")
        default:
            Text("\(UserMessages.bytes(item.bytesTotal)) · to “\(item.destinationCaption)”")
        }
    }

    @ViewBuilder
    private var actionButton: some View {
        if item.status.isPending {
            Button {
                Task { await vm.cancelTransfer(id: item.id) }
            } label: {
                Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
            }
            .buttonStyle(.borderless)
            .help(item.isExport ? "Cancel this export" : "Cancel this upload")
            .accessibilityLabel("Cancel \(item.isExport ? "export" : "upload") of \(item.fileName)")
        } else if item.status.canRetry {
            Button {
                Task { await vm.retryTransfer(id: item.id) }
            } label: {
                Image(systemName: "arrow.clockwise")
            }
            .buttonStyle(.borderless)
            .help(item.isExport ? "Try this export again" : "Try this upload again")
            .accessibilityLabel("Retry \(item.isExport ? "export" : "upload") of \(item.fileName)")
        } else {
            Color.clear
        }
    }

    static func symbol(for name: String) -> String {
        switch (name as NSString).pathExtension.lowercased() {
        case "jpg", "jpeg", "png", "heic", "heif", "gif", "tif", "tiff", "webp", "raw", "dng": "photo"
        case "mov", "mp4", "m4v", "avi", "mkv": "film"
        case "mp3", "m4a", "aac", "wav", "flac", "aiff": "waveform"
        case "pdf": "doc.richtext"
        case "txt", "md", "json", "csv", "log", "xml", "yaml", "yml": "doc.text"
        case "zip", "gz", "tar", "7z", "rar": "doc.zipper"
        default: "doc"
        }
    }
}

/// Status as icon + text + a light tint, so colour never carries the meaning alone.
struct TransferStatusPill: View {
    let item: UploadTransferItem
    var paused = false

    var body: some View {
        let (text, symbol, tint) =
            paused && item.status == .queued ? ("Paused", "pause.circle", Color.orange) : Self.style(item)
        Label {
            Text(text).monospacedDigit()
        } icon: {
            Image(systemName: symbol)
        }
        .labelStyle(.titleAndIcon)
        .font(.caption.weight(.medium))
        .foregroundStyle(tint)
        .padding(.horizontal, 7)
        .padding(.vertical, 2)
        .background(tint.opacity(0.12), in: RoundedRectangle(cornerRadius: 5))
        .fixedSize()
    }

    static func style(_ item: UploadTransferItem) -> (String, String, Color) {
        switch item.status {
        case .queued: ("Queued", "clock", .secondary)
        case .preparing: ("Preparing…", "hourglass", .secondary)
        case .uploading: ("Uploading \(UserMessages.percent(item.fraction))", "arrow.up.circle", .accentColor)
        case .exporting: ("Exporting \(UserMessages.percent(item.fraction))", "arrow.down.circle", .accentColor)
        case .committing: ("Committing…", "arrow.triangle.2.circlepath", .accentColor)
        case .completed(let overwritten):
            item.isExport
                ? ("Exported", "checkmark.circle.fill", .green)
                : overwritten
                    ? ("Overwritten", "arrow.triangle.swap", .green) : ("Uploaded", "checkmark.circle.fill", .green)
        case .skipped: ("Skipped", "forward.end", .secondary)
        case .cancelled: ("Cancelled", "xmark.circle", .secondary)
        case .failed: ("Failed", "exclamationmark.triangle.fill", .red)
        }
    }
}
