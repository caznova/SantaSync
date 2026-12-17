import SsyncMacCore
import SwiftUI

struct PinsPane: View {
    @EnvironmentObject private var browser: VaultBrowserViewModel

    var body: some View {
        VStack(spacing: 0) {
            PinsSummary()
                .padding(16)
            Divider()
            if browser.pins.isEmpty {
                PaneMessage(
                    symbol: "pin.slash", title: "No offline pins",
                    detail: "Pin a file or folder to keep it on this Mac. Right-click it in Files and choose Keep Offline (Pin). Files added later to a pinned folder download automatically.",
                    actionTitle: "Go to Files"
                ) { browser.section = .files }
            } else {
                List {
                    ForEach(browser.pins) { pin in
                        PinRow(pin: pin)
                            .onAppear {
                                if pin.id == browser.pins.last?.id {
                                    DispatchQueue.main.async {
                                        Task { @MainActor in await browser.loadMorePins() }
                                    }
                                }
                            }
                    }
                }
                .listStyle(.inset)
            }
        }
        .navigationTitle("Offline Pins")
        .task { await browser.refreshPins() }
    }
}

private struct PinsSummary: View {
    @EnvironmentObject private var browser: VaultBrowserViewModel

    private var totals: (files: UInt64, local: UInt64, bytes: UInt64, localBytes: UInt64) {
        browser.pins.reduce((0, 0, 0, 0)) { acc, p in
            (acc.0 &+ p.fileCount, acc.1 &+ p.localFileCount, acc.2 &+ p.totalBytes, acc.3 &+ p.localBytes)
        }
    }

    var body: some View {
        let t = totals
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .firstTextBaseline) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(headline(t)).font(.headline)
                    Text(detail(t)).font(.callout.monospacedDigit()).foregroundStyle(.secondary)
                }
                Spacer()
                if browser.isDownloadingPins {
                    Button {
                        browser.stopPinDownload()
                    } label: {
                        Label("Stop", systemImage: "stop.fill")
                    }
                    .help("Stop after the current step. Downloaded files are kept.")
                } else {
                    Button {
                        Task { await browser.downloadPinsNow() }
                    } label: {
                        Label("Download Now", systemImage: "arrow.down.circle")
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(browser.pins.isEmpty)
                }
            }
            if browser.isDownloadingPins, let d = browser.pinDownload {
                ProgressView(value: d.fraction)
                Text(
                    "\(UserMessages.bytes(d.downloadedBytes)) downloaded · \(UserMessages.bytes(d.remainingBytes)) left in \(UserMessages.count(d.remainingFiles, "file"))"
                )
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
            } else if t.bytes > 0 {
                ProgressView(value: min(1, Double(t.localBytes) / Double(max(t.bytes, 1))))
            }
            if browser.pausedForSpace {
                Label(UserMessages.noSpaceAfterEviction, systemImage: "exclamationmark.triangle.fill")
                    .font(.callout)
                    .foregroundStyle(.orange)
            } else if let failed = browser.pinDownload?.failedFiles, failed > 0, !browser.isDownloadingPins {
                Label(
                    "\(UserMessages.count(failed, "file")) could not be downloaded and will be tried again.",
                    systemImage: "exclamationmark.circle"
                )
                .font(.callout)
                .foregroundStyle(.secondary)
            }
        }
    }

    private func headline(_ t: (files: UInt64, local: UInt64, bytes: UInt64, localBytes: UInt64)) -> String {
        if browser.pins.isEmpty { return "Nothing pinned" }
        if browser.isDownloadingPins { return "Downloading pinned files…" }
        return t.local >= t.files ? "All pinned files are on this Mac" : "Some pinned files are not downloaded yet"
    }

    private func detail(_ t: (files: UInt64, local: UInt64, bytes: UInt64, localBytes: UInt64)) -> String {
        "\(UserMessages.count(browser.pinCount, "pin")) · \(t.local.formatted()) of \(UserMessages.count(t.files, "file")) · \(UserMessages.bytes(t.localBytes)) of \(UserMessages.bytes(t.bytes))"
    }
}

private struct PinRow: View {
    @EnvironmentObject private var browser: VaultBrowserViewModel
    let pin: PinInfo

    var body: some View {
        HStack(spacing: 10) {
            NodeIcon(node: pin.node, size: 28)
            VStack(alignment: .leading, spacing: 3) {
                Text(pin.node.displayName).lineLimit(1).truncationMode(.middle)
                ProgressView(value: pin.fraction)
                    .controlSize(.small)
                    .tint(pin.isComplete ? .green : .accentColor)
                Text(
                    "\(pin.localFileCount.formatted()) of \(UserMessages.count(pin.fileCount, "file")) · \(UserMessages.bytes(pin.localBytes)) of \(UserMessages.bytes(pin.totalBytes))"
                )
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
            }
            Spacer(minLength: 12)
            if pin.isComplete {
                Image(systemName: "checkmark.circle.fill").foregroundStyle(.green).help("On this Mac")
                    .accessibilityLabel("On this Mac")
            }
            Button("Show") { Task { await browser.openContainingFolder(pin.node) } }
                .buttonStyle(.borderless)
            Button("Unpin") { Task { await browser.setPinned(pin.node, pinned: false) } }
                .help("Stop keeping this offline. Downloaded files become cache and can be cleared.")
        }
        .padding(.vertical, 4)
        .contextMenu { NodeActions(node: pin.node, showOpen: false, showInFolder: true) }
    }
}
