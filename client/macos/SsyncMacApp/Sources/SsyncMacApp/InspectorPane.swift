import AVKit
import AppKit
import SsyncMacCore
import SwiftUI

/// Right column: in-memory preview plus metadata and actions for the selected node.
struct InspectorPane: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState
    let node: VaultNode

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                preview
                    .frame(maxWidth: .infinity)
                    .contentShape(Rectangle())
                    .onTapGesture {
                        if !node.isDirectory && !node.isVideo && !node.isAudio {
                            explorer.preview(node)
                        }
                    }
                    .help(node.isDirectory ? "" : "Click to open Quick Preview (Space)")

                VStack(alignment: .leading, spacing: 4) {
                    Text(node.displayName)
                        .font(.headline)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                    Text(Format.kind(node)).font(.callout).foregroundStyle(.secondary)
                    NodeStateBadges(node: node).padding(.top, 2)
                }

                actions

                Divider()
                metadata
            }
            .padding(16)
        }
    }

    // MARK: Preview

    @ViewBuilder
    private var preview: some View {
        if node.isDirectory {
            largeIcon
        } else if node.isVideo || node.isAudio {
            InlineInspectorMediaPlayer(node: node)
        } else if browser.isLoadingPreview && browser.selectedPreview == nil {
            ProgressView().frame(height: 180)
        } else if let p = browser.selectedPreview, p.nodeID == node.id {
            switch p.content {
            case .image(let data):
                if let image = InMemoryImageDecoder.decode(data, maxPixelSize: 1280) {
                    Image(nsImage: image)
                        .resizable()
                        .aspectRatio(contentMode: .fit)
                        .frame(maxHeight: 320)
                        .clipShape(RoundedRectangle(cornerRadius: 8))
                        .accessibilityLabel("Preview of \(node.displayName)")
                } else {
                    fallback("This image format could not be decoded.")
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
                    .frame(height: 260)
                    .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 6))
                    if p.truncated {
                        Text("Showing the first \(UserMessages.bytes(UInt64(VaultBrowserViewModel.maxTextPreviewBytes))).")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }
            case .unavailable(let reason):
                fallback(reason)
            }
        } else {
            largeIcon
        }
    }

    private var largeIcon: some View {
        NodeIcon(node: node, size: 120).frame(height: 150)
    }

    private func fallback(_ reason: String) -> some View {
        VStack(spacing: 8) {
            largeIcon
            Text(reason).font(.caption).foregroundStyle(.secondary).multilineTextAlignment(.center)
        }
    }

    // MARK: Actions

    private var actions: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Button {
                    Task { await browser.togglePin(node) }
                } label: {
                    Label(node.pin == .pinned ? "Unpin" : "Pin", systemImage: node.pin == .pinned ? "pin.slash" : "pin")
                }
                .help(node.pin == .pinned ? "Stop keeping this offline" : "Keep this on this Mac (offline)")
                if !node.isDirectory {
                    Button {
                        ExportPanel.run(node, browser: browser)
                    } label: {
                        Label("Export Copy…", systemImage: "square.and.arrow.down")
                    }
                }
                if vm.isMounted {
                    Button {
                        Task { await browser.revealInMount(node) }
                    } label: {
                        Label("Reveal", systemImage: "magnifyingglass")
                    }
                    .help("Reveal in Mounted Folder")
                }
            }
            HStack(spacing: 6) {
                if !node.isDirectory {
                    Button {
                        explorer.preview(node)
                    } label: {
                        Label("Quick Preview", systemImage: "eye")
                    }
                    .help("Open the in-memory viewer (Space)")
                }
                Button {
                    explorer.versionHistoryTarget = .live(node)
                } label: {
                    Label("Versions…", systemImage: "clock.arrow.circlepath")
                }
                .help("View recent versions and restore to Head (⇧⌘H)")
            }
            HStack(spacing: 6) {
                Button {
                    explorer.renameTarget = node
                } label: {
                    Label("Rename…", systemImage: "pencil")
                }
                Button {
                    explorer.moveTargets = [node]
                } label: {
                    Label("Move…", systemImage: "folder.badge.gearshape")
                }
                .help("Move to another folder (⇧⌘M)")
                Button(role: .destructive) {
                    explorer.deleteTargets = [node]
                } label: {
                    Label("Trash…", systemImage: "trash")
                }
            }
            .disabled(vm.isReadOnly)
            .help(vm.isReadOnly ? ReadOnlyCopy.help : "")
        }
        .controlSize(.small)
    }

    // MARK: Metadata

    private var metadata: some View {
        Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 10, verticalSpacing: 6) {
            if !node.isDirectory {
                meta("Size", UserMessages.bytes(node.size))
            }
            meta("Modified", UserMessages.date(node.modified))
            if let taken = node.taken { meta("Taken", UserMessages.date(taken)) }
            if node.width > 0 && node.height > 0 { meta("Dimensions", "\(node.width) × \(node.height)") }
            if node.durationMs > 0 { meta("Duration", UserMessages.duration(ms: node.durationMs)) }
            if !node.mime.isEmpty { meta("Type", node.mime) }
            meta("Offline", pinText)
            if !node.isDirectory { meta("On this Mac", localText) }
        }
        .font(.callout)
    }

    private var pinText: String {
        switch node.pin {
        case .pinned: "Pinned"
        case .inherited: "Pinned by folder"
        case .none: "Not pinned"
        }
    }

    private var localText: String {
        switch node.local {
        case .full: "Downloaded"
        case .partial: "Partly downloaded"
        case .none: "Not downloaded"
        }
    }

    private func meta(_ label: String, _ value: String) -> some View {
        GridRow {
            Text(label).foregroundStyle(.secondary).gridColumnAlignment(.trailing)
            Text(value).monospacedDigit().textSelection(.enabled)
        }
    }
}

/// Inspector content when several items are selected.
struct MultiSelectionInspector: View {
    @EnvironmentObject private var vm: VaultViewModel
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState
    let nodes: [VaultNode]

    var body: some View {
        let folders = nodes.filter(\.isDirectory).count
        let files = nodes.count - folders
        let allPinned = !nodes.isEmpty && nodes.allSatisfy { $0.pin == .pinned }
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                ZStack {
                    ForEach(Array(nodes.prefix(3).enumerated()), id: \.element.id) { i, node in
                        NodeIcon(node: node, size: 72)
                            .rotationEffect(.degrees(Double(i - 1) * 6))
                            .offset(x: CGFloat(i - 1) * 14)
                    }
                }
                .frame(maxWidth: .infinity)
                .frame(height: 120)

                VStack(alignment: .leading, spacing: 4) {
                    Text("\(nodes.count.formatted()) items").font(.headline).monospacedDigit()
                    Text(summary(files: files, folders: folders))
                        .font(.callout).foregroundStyle(.secondary).monospacedDigit()
                }

                HStack(spacing: 6) {
                    Button {
                        Task { for n in nodes { await browser.setPinned(n, pinned: !allPinned) } }
                    } label: {
                        Label(allPinned ? "Unpin All" : "Pin All", systemImage: allPinned ? "pin.slash" : "pin")
                    }
                    Button {
                        explorer.moveTargets = nodes
                    } label: {
                        Label("Move…", systemImage: "folder.badge.gearshape")
                    }
                    .disabled(vm.isReadOnly)
                    Button {
                        ExportPanel.runMulti(nodes, vm: vm)
                    } label: {
                        Label("Export…", systemImage: "square.and.arrow.down")
                    }
                }
                .controlSize(.small)
                HStack(spacing: 6) {
                    Button(role: .destructive) {
                        explorer.deleteTargets = nodes
                    } label: {
                        Label("Move to Trash…", systemImage: "trash")
                    }
                    .disabled(vm.isReadOnly)
                }
                .controlSize(.small)

                Divider()
                Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 10, verticalSpacing: 6) {
                    row("Files", files.formatted())
                    row("Folders", folders.formatted())
                    row("Size", UserMessages.bytes(browser.selectedTotalBytes))
                    row("Pinned", nodes.filter(\.isPinned).count.formatted())
                }
                .font(.callout)
            }
            .padding(16)
        }
    }

    private func summary(files: Int, folders: Int) -> String {
        var parts: [String] = []
        if files > 0 { parts.append(UserMessages.count(UInt64(files), "file")) }
        if folders > 0 { parts.append(UserMessages.count(UInt64(folders), "folder")) }
        let size = browser.selectedTotalBytes
        if size > 0 { parts.append(UserMessages.bytes(size)) }
        return parts.joined(separator: " · ")
    }

    private func row(_ label: String, _ value: String) -> some View {
        GridRow {
            Text(label).foregroundStyle(.secondary).gridColumnAlignment(.trailing)
            Text(value).monospacedDigit()
        }
    }
}

/// Inline in-memory streaming video/audio preview inside the Inspector sidebar.
private struct InlineInspectorMediaPlayer: View {
    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState
    let node: VaultNode
    @State private var session: MediaSession?

    var body: some View {
        ZStack(alignment: .topTrailing) {
            Group {
                if let session {
                    VideoPlayer(player: session.player)
                        .overlay {
                            if node.isAudio {
                                VStack(spacing: 6) {
                                    Image(systemName: "waveform.circle.fill")
                                        .font(.system(size: 46, weight: .light))
                                        .foregroundStyle(.white.opacity(0.85))
                                    Text(node.displayName)
                                        .font(.caption)
                                        .foregroundStyle(.white.opacity(0.9))
                                        .lineLimit(1)
                                }
                                .allowsHitTesting(false)
                            }
                        }
                } else {
                    ZStack {
                        Color.black.opacity(0.85)
                        ProgressView().controlSize(.small)
                    }
                }
            }
            .frame(height: node.isAudio ? 150 : 210)
            .clipShape(RoundedRectangle(cornerRadius: 8))
            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(.separator.opacity(0.5)))

            Button {
                session?.player.pause()
                explorer.preview(node)
            } label: {
                Image(systemName: "arrow.up.left.and.arrow.down.right")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(.white)
                    .padding(6)
                    .background(.black.opacity(0.6), in: Circle())
            }
            .buttonStyle(.plain)
            .padding(8)
            .help("Open Full Screen Viewer (Space)")
        }
        .onAppear { reload() }
        .onDisappear { teardown() }
        .onChange(of: node.id) { _, _ in reload() }
        .onChange(of: explorer.wipeGeneration) { _, _ in teardown() }
        .onChange(of: browser.isUnlocked) { _, unlocked in if !unlocked { teardown() } }
    }

    private func reload() {
        teardown()
        guard browser.isUnlocked else { return }
        session = MediaSession(node: node, browser: browser)
    }

    private func teardown() {
        session?.stop()
        session = nil
    }
}
