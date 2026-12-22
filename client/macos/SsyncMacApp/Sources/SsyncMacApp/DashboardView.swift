import AppKit
import SsyncMacCore
import SwiftUI
import UniformTypeIdentifiers

struct DashboardView: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if vm.isReadOnly { ReadOnlyBanner() }

            // Primary action: open full Vault Browser window
            Button {
                openVaultBrowser(openWindow)
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: "macwindow")
                        .font(.system(size: 13, weight: .semibold))
                    Text("Open Vault Browser")
                        .font(.callout.weight(.semibold))
                    Spacer()
                    Text("⌘O")
                        .font(.caption2.monospaced())
                        .opacity(0.75)
                }
                .padding(.horizontal, 4)
                .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .controlSize(.large)
            .keyboardShortcut("o")
            .disabled(vm.isBusy)

            // Finder mount card with inline Open & Mount/Unmount controls
            MountBadge()

            // Sync & Local Storage overview card
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 6) {
                    Image(systemName: vm.isSyncing ? "arrow.triangle.2.circlepath" : "checkmark.icloud.fill")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(vm.isSyncing ? .blue : .green)
                    Text(vm.isSyncing ? "Syncing changes…" : syncSummary)
                        .font(.caption.weight(.semibold))
                    Text("· seq \(vm.status?.headSeq ?? 0)")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                    Spacer()
                    Button {
                        Task { await vm.syncNow() }
                    } label: {
                        Label("Sync", systemImage: "arrow.clockwise")
                            .font(.caption.weight(.medium))
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.mini)
                    .disabled(vm.isSyncing || vm.isBusy)
                }

                Divider().opacity(0.5)

                Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 8) {
                    GridRow {
                        StatTile(
                            title: "Local Vault Data",
                            value: UserMessages.bytes(vm.storage?.totalBytes ?? 0),
                            symbol: "internaldrive"
                        )
                        StatTile(
                            title: "Free on This Mac",
                            value: browser.freeBytes.map(UserMessages.bytes) ?? "—",
                            symbol: "externaldrive"
                        )
                    }
                    GridRow {
                        StatTile(
                            title: "Offline Pins",
                            value: pinSummary,
                            symbol: browser.isDownloadingPins ? "arrow.down.circle.fill" : "pin"
                        )
                        StatTile(
                            title: "Pending Uploads",
                            value: "\(vm.status?.pendingUploads ?? 0)",
                            symbol: "icloud.and.arrow.up"
                        )
                    }
                    GridRow {
                        StatTile(
                            title: "Last Sync",
                            value: lastSyncText,
                            symbol: "clock.arrow.circlepath"
                        )
                    }
                }

                if let storage = vm.storage, storage.totalBytes > 0 {
                    StorageBar(stats: storage)
                }
            }
            .padding(11)
            .background(Color.primary.opacity(0.035), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .strokeBorder(Color.primary.opacity(0.08), lineWidth: 1)
            )

            // Drag & drop upload strip
            if !vm.isReadOnly {
                DropZone()
            }

            // Secondary quick-actions bar (preserves `open-transfers` UI test contract)
            VStack(spacing: 6) {
                HStack(spacing: 6) {
                    ActionButton(transfersTitle, symbol: "arrow.up.arrow.down.circle") {
                        showTransfersWindow(openWindow)
                    }
                    .accessibilityIdentifier("open-transfers")

                    ActionButton(
                        browser.isDownloadingPins ? "Stop Pins" : "Download Pins",
                        symbol: browser.isDownloadingPins ? "stop.circle" : "arrow.down.circle"
                    ) {
                        if browser.isDownloadingPins {
                            browser.stopPinDownload()
                        } else {
                            Task { await browser.downloadPinsNow() }
                        }
                    }
                    .disabled(browser.pinCount == 0 && !browser.isDownloadingPins)
                }

                HStack(spacing: 6) {
                    ActionButton("Lock Vault", symbol: "lock.fill") {
                        Task { await vm.lockNow() }
                    }
                    ActionButton("Require Password", symbol: "key.fill") {
                        Task { await vm.lockAndRequirePassword() }
                    }
                    .help("Lock the vault and clear any saved Touch ID session")
                }
            }
            .disabled(vm.isBusy)
        }
        .task { await vm.refreshStorage() }
    }

    private var transfersTitle: String {
        let o = vm.overallTransferProgress
        return vm.hasActiveTransfers ? "Transfers \(o.filesDone)/\(o.filesTotal)" : "Transfers"
    }

    private var syncSummary: String {
        guard let s = vm.lastSync else { return "Up to date" }
        if s.rejectedRecords > 0 { return "\(s.rejectedRecords) rejected" }
        return s.changed ? "+\(s.appliedRecords) synced" : "Up to date"
    }

    private var pinSummary: String {
        if browser.isDownloadingPins, let d = browser.pinDownload {
            return "\(Int(d.fraction * 100))% · \(UserMessages.bytes(d.remainingBytes))"
        }
        return browser.pinCount == 0 ? "None" : browser.pinCount.formatted()
    }

    private var lastSyncText: String {
        guard let date = vm.status?.lastSync else { return "Never" }
        return date.formatted(date: .abbreviated, time: .shortened)
    }
}

struct MountBadge: View {
    @EnvironmentObject private var vm: VaultViewModel

    var body: some View {
        HStack(spacing: 9) {
            ZStack {
                Circle()
                    .fill((vm.isMounted ? Color.green : Color.secondary).opacity(0.15))
                    .frame(width: 28, height: 28)
                Image(systemName: vm.isMounted ? "externaldrive.fill.badge.checkmark" : "externaldrive")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(vm.isMounted ? .green : .secondary)
            }
            VStack(alignment: .leading, spacing: 1) {
                Text(vm.isMounted ? "Mounted in Finder" : "Finder Drive Unmounted")
                    .font(.callout.weight(.semibold))
                    .lineLimit(1)
                Text(vm.displayMountPath)
                    .font(.caption2.monospaced())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            Spacer(minLength: 4)
            if vm.isMounted {
                Button {
                    Task { await vm.openInFinder() }
                } label: {
                    Image(systemName: "folder")
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .help("Open Mounted Folder in Finder")
                .disabled(vm.isBusy)
            }
            Button(vm.isMounted ? "Unmount" : "Mount") {
                Task { await vm.toggleMount() }
            }
            .buttonStyle(.bordered)
            .controlSize(.small)
            .disabled(vm.isBusy)
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 9)
        .background(
            (vm.isMounted ? Color.green : Color.primary).opacity(vm.isMounted ? 0.08 : 0.035),
            in: RoundedRectangle(cornerRadius: 10, style: .continuous)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder((vm.isMounted ? Color.green : Color.primary).opacity(vm.isMounted ? 0.22 : 0.08), lineWidth: 1)
        )
    }
}

struct StatTile: View {
    let title: String
    let value: String
    let symbol: String

    var body: some View {
        HStack(spacing: 7) {
            Image(systemName: symbol)
                .font(.caption)
                .foregroundStyle(.secondary)
                .frame(width: 15)
            VStack(alignment: .leading, spacing: 1) {
                Text(title)
                    .font(.system(size: 10, weight: .medium))
                    .foregroundStyle(.secondary)
                Text(value)
                    .font(.callout.weight(.medium).monospacedDigit())
                    .lineLimit(1)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

struct StorageBar: View {
    let stats: StorageStats

    var body: some View {
        let parts: [(String, UInt64, Color)] = [
            ("Pinned", stats.pinnedBytes, .blue),
            ("Cache", stats.cacheBytes, .teal),
            ("Thumbs", stats.thumbBytes, .purple),
            ("Index", stats.indexBytes, .gray),
        ]
        let total = max(Double(stats.totalBytes), 1)
        VStack(alignment: .leading, spacing: 5) {
            GeometryReader { geo in
                let totalWidth = max(1, geo.size.width.isFinite ? geo.size.width : 1)
                HStack(spacing: 1) {
                    ForEach(parts, id: \.0) { part in
                        if part.1 > 0 {
                            Rectangle()
                                .fill(part.2)
                                .frame(width: max(2, totalWidth * Double(part.1) / total))
                        }
                    }
                }
            }
            .frame(height: 6)
            .background(Color.primary.opacity(0.06))
            .clipShape(Capsule())

            HStack(spacing: 8) {
                ForEach(parts, id: \.0) { part in
                    HStack(spacing: 3) {
                        Circle().fill(part.2).frame(width: 5, height: 5)
                        Text("\(part.0) \(UserMessages.bytes(part.1))")
                            .lineLimit(1)
                    }
                }
            }
            .font(.system(size: 10))
            .foregroundStyle(.secondary)
        }
    }
}

struct DropZone: View {
    @EnvironmentObject private var vm: VaultViewModel
    @State private var targeted = false

    var body: some View {
        VStack(spacing: 6) {
            if vm.hasActiveTransfers {
                let o = vm.overallTransferProgress
                HStack {
                    Image(systemName: "arrow.up.circle.fill")
                        .foregroundStyle(Color.accentColor)
                    Text(o.currentFileName.map { "Uploading “\($0)”" } ?? "Uploading…")
                        .font(.callout.weight(.medium))
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer()
                    Text(UserMessages.percent(o.fraction))
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                }
                ProgressView(value: o.fraction)
                    .controlSize(.small)
                HStack {
                    Text("\(o.filesDone) of \(o.filesTotal) files")
                        .font(.caption2.monospacedDigit())
                    Spacer()
                    Text(
                        [UserMessages.rate(o.bytesPerSecond), UserMessages.eta(o.etaSeconds)]
                            .filter { !$0.isEmpty }.joined(separator: " · ")
                    )
                    .font(.caption2.monospacedDigit())
                }
                .foregroundStyle(.secondary)
            } else if vm.isCheckingConflicts {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Checking for duplicates…").font(.callout)
                    Spacer()
                }
            } else {
                HStack(spacing: 10) {
                    Image(systemName: "square.and.arrow.up.on.square")
                        .font(.system(size: 16, weight: .medium))
                        .foregroundStyle(targeted ? Color.accentColor : .secondary)
                        .frame(width: 26)
                    VStack(alignment: .leading, spacing: 1) {
                        Text("Drop files to encrypt & upload")
                            .font(.callout.weight(.medium))
                        Text("Client-side XChaCha20-Poly1305")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                    Spacer(minLength: 4)
                    Button("Upload…") {
                        UploadPanel.run(vm: vm, browser: nil)
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .disabled(vm.isBusy || vm.isReadOnly)
                }
            }
        }
        .padding(.horizontal, 11)
        .padding(.vertical, 9)
        .frame(maxWidth: .infinity)
        .background(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder(
                    targeted ? Color.accentColor : Color.primary.opacity(0.16),
                    style: StrokeStyle(lineWidth: targeted ? 1.5 : 1, dash: [5, 3])
                )
        )
        .background(
            (targeted ? Color.accentColor.opacity(0.09) : Color.primary.opacity(0.02)),
            in: RoundedRectangle(cornerRadius: 10, style: .continuous)
        )
        .dropDestination(for: URL.self) { urls, _ in
            let files = urls.filter(\.isFileURL)
            guard !files.isEmpty else { return false }
            Task { await vm.upload(files) }
            return true
        } isTargeted: { targeted = $0 }
    }
}

struct ActionButton: View {
    let title: String
    let symbol: String
    let action: () -> Void

    init(_ title: String, symbol: String, action: @escaping () -> Void) {
        self.title = title
        self.symbol = symbol
        self.action = action
    }

    var body: some View {
        Button(action: action) {
            HStack(spacing: 5) {
                Image(systemName: symbol)
                    .font(.system(size: 12, weight: .medium))
                Text(title)
                    .font(.callout.weight(.medium))
                    .lineLimit(1)
                    .minimumScaleFactor(0.85)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 2)
        }
        .buttonStyle(.bordered)
        .controlSize(.regular)
    }
}
