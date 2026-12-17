import AVFoundation
import AVKit
import AppKit
import ImageIO
import PDFKit
import SsyncMacCore
import SwiftUI

/// In-memory ImageIO decoder supporting HEIC, HEIF, AVIF, RAW/DNG, WebP, GIF, TIFF, PNG, and JPEG
/// with EXIF orientation applied and bounded pixel dimensions. Never touches disk.
enum InMemoryImageDecoder {
    static func decode(_ data: Data, maxPixelSize: Int = 4096) -> NSImage? {
        let srcOptions: [CFString: Any] = [
            kCGImageSourceShouldCache: false,
            kCGImageSourceShouldCacheImmediately: false,
        ]
        if let src = CGImageSourceCreateWithData(data as CFData, srcOptions as CFDictionary),
            CGImageSourceGetCount(src) > 0
        {
            if CGImageSourceGetCount(src) > 1, let animated = NSImage(data: data) {
                return animated
            }
            let thumbOptions: [CFString: Any] = [
                kCGImageSourceShouldCache: false,
                kCGImageSourceShouldCacheImmediately: false,
                kCGImageSourceCreateThumbnailFromImageAlways: true,
                kCGImageSourceCreateThumbnailWithTransform: true,
                kCGImageSourceThumbnailMaxPixelSize: maxPixelSize,
            ]
            if let cgImage = CGImageSourceCreateThumbnailAtIndex(src, 0, thumbOptions as CFDictionary) {
                return NSImage(cgImage: cgImage, size: NSSize(width: cgImage.width, height: cgImage.height))
            }
        }
        return NSImage(data: data)
    }
}

/// Full-window gallery & media viewer for vault files. Everything is decrypted into memory only:
/// images (including HEIC/HEIF/AVIF) through `InMemoryImageDecoder`, PDFs through `PDFDocument(data:)`,
/// text as a string, and audio / video streamed by `InMemoryVaultResourceLoader` over `read_file_range`.
/// No plaintext temp file is ever written.
struct MediaLightboxSheet: View {
    static let maxInMemoryBytes: UInt64 = 256 * 1024 * 1024
    static let maxTextBytes: UInt64 = 512 * 1024
    static let readChunk: UInt32 = 2 * 1024 * 1024

    @EnvironmentObject private var browser: VaultBrowserViewModel
    @EnvironmentObject private var explorer: ExplorerUIState
    @Environment(\.dismiss) private var dismiss

    @State private var node: VaultNode
    @State private var content: LightboxContent = .loading
    @State private var loadTask: Task<Void, Never>?
    @State private var media: MediaSession?
    @State private var zoom = ImageZoom()
    @State private var loadedBytes: UInt64 = 0
    @State private var isExpanded = false
    @State private var hoveringCanvas = false

    init(initial: VaultNode) {
        _node = State(initialValue: initial)
    }

    private var siblings: [VaultNode] {
        let files = browser.previewableFiles
        return files.contains(where: { $0.id == node.id }) ? files : [node]
    }

    private var index: Int? { siblings.firstIndex(where: { $0.id == node.id }) }
    private var canGoPrevious: Bool { (index ?? 0) > 0 }
    private var canGoNext: Bool { index.map { $0 < siblings.count - 1 } ?? false }
    private var isCinemaCanvas: Bool { node.isImage || node.isVideo || node.isAudio }

    /// The node as currently listed (pin state changes while the viewer is open).
    private var liveNode: VaultNode {
        browser.items.first(where: { $0.id == node.id }) ?? browser.searchResults.first(where: { $0.id == node.id })
            ?? node
    }

    private var targetSize: CGSize {
        if isExpanded, let screen = NSScreen.main?.visibleFrame {
            return CGSize(width: max(960, screen.width - 48), height: max(640, screen.height - 72))
        }
        return CGSize(width: 1080, height: 740)
    }

    var body: some View {
        VStack(spacing: 0) {
            toolbar
            Divider()
            HStack(spacing: 0) {
                if siblings.count > 1 {
                    navigationGutter(
                        enabled: canGoPrevious,
                        symbol: "chevron.left",
                        help: "Previous file (←)"
                    ) {
                        step(-1)
                    }
                }
                viewer
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .padding(.vertical, isCinemaCanvas ? 8 : 0)
                if siblings.count > 1 {
                    navigationGutter(
                        enabled: canGoNext,
                        symbol: "chevron.right",
                        help: "Next file (→)"
                    ) {
                        step(1)
                    }
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(isCinemaCanvas ? Color(white: 0.07) : Color(nsColor: .underPageBackgroundColor))
            .onHover { hoveringCanvas = $0 }
            if siblings.count > 1 {
                Divider()
                filmstrip
            }
            Divider()
            footer
        }
        .frame(
            minWidth: 820, idealWidth: targetSize.width,
            minHeight: 560, idealHeight: targetSize.height
        )
        .activateSheetWindow()
        .background(shortcuts)
        .onAppear { load() }
        .onDisappear { teardown() }
        .onChange(of: node.id) { _, _ in load() }
        .onChange(of: explorer.wipeGeneration) { _, _ in close() }
        .onChange(of: browser.isUnlocked) { _, unlocked in if !unlocked { close() } }
    }

    // MARK: Toolbar

    private var toolbar: some View {
        HStack(spacing: 10) {
            ControlGroup {
                Button {
                    step(-1)
                } label: {
                    Label("Previous", systemImage: "chevron.left")
                }
                .disabled(!canGoPrevious)
                .help("Previous (←)")
                Button {
                    step(1)
                } label: {
                    Label("Next", systemImage: "chevron.right")
                }
                .disabled(!canGoNext)
                .help("Next (→)")
            }
            .controlGroupStyle(.navigation)
            .fixedSize()

            Image(systemName: node.symbolName).foregroundStyle(.secondary)
            VStack(alignment: .leading, spacing: 0) {
                Text(node.displayName)
                    .font(.headline)
                    .lineLimit(1)
                    .truncationMode(.middle)
                if let index, siblings.count > 1 {
                    Text("\((index + 1).formatted()) of \(siblings.count.formatted())")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                }
            }
            Spacer(minLength: 8)

            let pinned = liveNode.pin == .pinned
            Menu {
                Button {
                    let n = liveNode
                    Task { await browser.togglePin(n) }
                } label: {
                    Label(pinned ? "Unpin Offline Copy" : "Pin Offline Copy", systemImage: pinned ? "pin.slash" : "pin")
                }

                Button {
                    ExportPanel.run(node, browser: browser)
                } label: {
                    Label("Export Copy…", systemImage: "square.and.arrow.down")
                }

                if case .image = content {
                    Divider()
                    Button { zoom.zoomIn() } label: { Label("Zoom In (⌘+)", systemImage: "plus.magnifyingglass") }
                    Button { zoom.zoomOut() } label: { Label("Zoom Out (⌘-)", systemImage: "minus.magnifyingglass") }
                    Button { zoom.actualSize() } label: { Label("Actual Size (1:1)", systemImage: "1.magnifyingglass") }
                    Button { zoom.reset() } label: {
                        Label("Fit to Window (⌘0)", systemImage: "arrow.down.right.and.arrow.up.left")
                    }
                }

                Divider()
                Button {
                    withAnimation(.easeInOut(duration: 0.18)) { isExpanded.toggle() }
                } label: {
                    Label(
                        isExpanded ? "Standard Window Size" : "Expand Viewer Window",
                        systemImage: isExpanded
                            ? "arrow.down.right.and.arrow.up.left" : "arrow.up.left.and.arrow.down.right"
                    )
                }
            } label: {
                Label("More Actions", systemImage: "ellipsis.circle")
            }
            .menuIndicator(.hidden)
            .fixedSize()
            .help("Actions & View Options")

            Button {
                close()
            } label: {
                Label("Close", systemImage: "xmark.circle.fill")
            }
            .keyboardShortcut(.cancelAction)
            .help("Close (Esc or Space)")
        }
        .labelStyle(.iconOnly)
        .controlSize(.small)
        .padding(.horizontal, 12)
        .padding(.vertical, 6)
        .background(.bar)
    }

    /// Dedicated side gutter outside the media stage so `<` / `>` paddles never cover image or video pixels.
    private func navigationGutter(
        enabled: Bool,
        symbol: String,
        help: String,
        action: @escaping () -> Void
    ) -> some View {
        ZStack {
            if enabled {
                Button(action: action) {
                    Image(systemName: symbol)
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(isCinemaCanvas ? Color.white : Color.primary)
                        .frame(width: 34, height: 34)
                        .background(
                            isCinemaCanvas ? Color.white.opacity(0.14) : Color.primary.opacity(0.08),
                            in: Circle()
                        )
                        .overlay(
                            Circle().strokeBorder(
                                isCinemaCanvas ? Color.white.opacity(0.20) : Color.primary.opacity(0.14),
                                lineWidth: 1
                            )
                        )
                }
                .buttonStyle(.plain)
                .help(help)
                .opacity(hoveringCanvas ? 1.0 : 0.65)
                .animation(.easeInOut(duration: 0.15), value: hoveringCanvas)
            }
        }
        .frame(width: 50)
        .frame(maxHeight: .infinity)
    }

    /// Bottom filmstrip showing neighboring previewable images & videos for instant gallery browsing.
    private var filmstrip: some View {
        ScrollViewReader { proxy in
            ScrollView(.horizontal, showsIndicators: false) {
                LazyHStack(spacing: 8) {
                    ForEach(siblings) { item in
                        let active = item.id == node.id
                        Button {
                            guard item.id != node.id else { return }
                            node = item
                            browser.select(item)
                        } label: {
                            ZStack(alignment: .bottomTrailing) {
                                NodeIcon(node: item, size: 44)
                                    .frame(width: 44, height: 44)
                                    .background(Color.primary.opacity(0.08), in: RoundedRectangle(cornerRadius: 7))
                                    .clipShape(RoundedRectangle(cornerRadius: 7))
                                if item.isVideo {
                                    Image(systemName: "play.circle.fill")
                                        .font(.system(size: 14, weight: .semibold))
                                        .symbolRenderingMode(.palette)
                                        .foregroundStyle(.white, .black.opacity(0.65))
                                        .padding(3)
                                }
                            }
                            .overlay(
                                RoundedRectangle(cornerRadius: 7)
                                    .strokeBorder(active ? Color.accentColor : Color.clear, lineWidth: 2.5)
                            )
                            .scaleEffect(active ? 1.04 : 0.96)
                        }
                        .buttonStyle(.plain)
                        .id(item.id)
                        .help(item.displayName)
                    }
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 7)
            }
            .frame(height: 58)
            .background(.bar)
            .onAppear { proxy.scrollTo(node.id, anchor: .center) }
            .onChange(of: node.id) { _, newID in
                withAnimation(.easeInOut(duration: 0.18)) {
                    proxy.scrollTo(newID, anchor: .center)
                }
            }
        }
    }

    /// Invisible buttons carrying the viewer's key equivalents.
    private var shortcuts: some View {
        Group {
            Button("Close") { close() }.keyboardShortcut(.space, modifiers: [])
            Button("Previous") { step(-1) }.keyboardShortcut(.leftArrow, modifiers: [])
            Button("Next") { step(1) }.keyboardShortcut(.rightArrow, modifiers: [])
            Button("Zoom In") { zoom.zoomIn() }.keyboardShortcut("+", modifiers: .command)
            Button("Zoom In") { zoom.zoomIn() }.keyboardShortcut("=", modifiers: .command)
            Button("Zoom Out") { zoom.zoomOut() }.keyboardShortcut("-", modifiers: .command)
            Button("Reset Zoom") { zoom.reset() }.keyboardShortcut("0", modifiers: .command)
        }
        .opacity(0)
        .frame(width: 0, height: 0)
        .accessibilityHidden(true)
    }

    private var footer: some View {
        HStack(spacing: 8) {
            Text(Format.kind(node))
            Text("·").foregroundStyle(.tertiary)
            Text(UserMessages.bytes(node.size))
            if node.width > 0 && node.height > 0 {
                Text("·").foregroundStyle(.tertiary)
                Text("\(node.width) × \(node.height)")
            }
            if node.durationMs > 0 {
                Text("·").foregroundStyle(.tertiary)
                Text(UserMessages.duration(ms: node.durationMs))
            }
            Spacer()
            Label("Decrypted in memory only", systemImage: "lock.shield")
                .labelStyle(.titleAndIcon)
        }
        .font(.caption.monospacedDigit())
        .foregroundStyle(.secondary)
        .lineLimit(1)
        .padding(.horizontal, 12)
        .frame(height: 24)
        .background(.bar)
    }

    // MARK: Viewer

    @ViewBuilder
    private var viewer: some View {
        switch content {
        case .loading:
            VStack(spacing: 10) {
                if node.size > 0 && loadedBytes > 0 {
                    ProgressView(value: min(1, Double(loadedBytes) / Double(max(1, node.size))))
                        .frame(width: 220)
                } else {
                    ProgressView()
                }
                Text("Decrypting “\(node.displayName)”…")
                    .font(.callout)
                    .foregroundStyle(isCinemaCanvas ? Color.white.opacity(0.75) : .secondary)
            }
        case .image(let image):
            ZoomableImage(image: image, zoom: $zoom) { delta in
                step(delta)
            }
            .accessibilityLabel("Image \(node.displayName)")
        case .pdf(let document):
            PDFKitView(document: document)
        case .text(let text, let truncated):
            VStack(spacing: 0) {
                ScrollView([.vertical, .horizontal]) {
                    Text(text)
                        .font(.system(.body, design: .monospaced))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .topLeading)
                        .padding(16)
                }
                .background(Color(nsColor: .textBackgroundColor))
                if truncated {
                    Divider()
                    Text("Showing the first \(UserMessages.bytes(Self.maxTextBytes)). Export a copy to see all of it.")
                        .font(.caption).foregroundStyle(.secondary)
                        .padding(6)
                }
            }
        case .media:
            if let media {
                VideoPlayer(player: media.player)
                    .overlay {
                        if node.isAudio {
                            VStack(spacing: 10) {
                                Image(systemName: "waveform.circle.fill")
                                    .font(.system(size: 84, weight: .light))
                                    .foregroundStyle(.white.opacity(0.8))
                                Text(node.displayName).font(.title3).foregroundStyle(.white)
                            }
                            .allowsHitTesting(false)
                        }
                    }
            }
        case .unavailable(let reason):
            UnavailableCard(node: node, reason: reason) { ExportPanel.run(node, browser: browser) }
        }
    }

    // MARK: Loading

    private func step(_ delta: Int) {
        guard let index else { return }
        let target = index + delta
        guard siblings.indices.contains(target) else { return }
        node = siblings[target]
        browser.select(node)
    }

    private func close() {
        teardown()
        explorer.previewTarget = nil
        dismiss()
    }

    /// Stops every read, releases the player and drops the decrypted bytes.
    private func teardown() {
        loadTask?.cancel()
        loadTask = nil
        media?.stop()
        media = nil
        content = .loading
        loadedBytes = 0
    }

    private func load() {
        teardown()
        zoom = ImageZoom()
        let n = node
        guard browser.isUnlocked else { return }
        if n.isVideo || n.isAudio {
            let session = MediaSession(node: n, browser: browser)
            media = session
            content = .media
            session.player.play()
            return
        }
        if n.isImage || n.isPDF {
            guard n.size <= Self.maxInMemoryBytes else {
                content = .unavailable(
                    "This file exceeds the \(UserMessages.bytes(Self.maxInMemoryBytes)) in-memory viewer cap.")
                return
            }
        } else if !n.isText {
            content = .unavailable("There is no built-in viewer for this kind of file.")
            return
        }
        let limit = n.isText ? min(max(n.size, 1), Self.maxTextBytes) : max(n.size, 1)
        loadTask = Task {
            do {
                let (data, total) = try await readAll(n, limit: limit)
                guard !Task.isCancelled, node.id == n.id else { return }
                content = Self.render(n, data: data, total: total)
            } catch is CancellationError {
            } catch {
                guard !Task.isCancelled, node.id == n.id else { return }
                content = .unavailable(UserMessages.describe(error))
            }
        }
    }

    /// Reads up to `limit` bytes of `n` in `readChunk` slices. Returns the bytes and the file's total size.
    private func readAll(_ n: VaultNode, limit: UInt64) async throws -> (Data, UInt64) {
        var data = Data()
        data.reserveCapacity(Int(clamping: limit))
        var offset: UInt64 = 0
        var total = n.size
        while offset < limit {
            try Task.checkCancellation()
            let length = UInt32(min(UInt64(Self.readChunk), limit - offset))
            let r = try await browser.readFileRange(id: n.id, offset: offset, length: length)
            try Task.checkCancellation()
            if r.size > 0 { total = r.size }
            let bytes = r.data
            data.append(bytes)
            offset += UInt64(bytes.count)
            loadedBytes = offset
            if r.eof || bytes.isEmpty { break }
            if total > 0 && offset >= total { break }
        }
        return (data, total)
    }

    private static func render(_ n: VaultNode, data: Data, total: UInt64) -> LightboxContent {
        if n.isImage {
            guard let image = InMemoryImageDecoder.decode(data, maxPixelSize: 4096) else {
                return .unavailable("This image could not be decoded in memory.")
            }
            return .image(image)
        }
        if n.isPDF {
            guard let doc = PDFDocument(data: data) else {
                return .unavailable("This PDF could not be opened in memory.")
            }
            return .pdf(doc)
        }
        if data.contains(0) { return .unavailable("This file does not look like text.") }
        return .text(String(decoding: data, as: UTF8.self), truncated: UInt64(data.count) < total)
    }
}

/// What the viewer shows. Holds decrypted content in memory only.
enum LightboxContent {
    case loading
    case image(NSImage)
    case pdf(PDFDocument)
    case text(String, truncated: Bool)
    case media
    case unavailable(String)
}

/// An `AVPlayer` fed by `InMemoryVaultResourceLoader`; `stop()` releases everything.
@MainActor
final class MediaSession {
    let player: AVPlayer
    private let loader: InMemoryVaultResourceLoader

    init(node: VaultNode, browser: VaultBrowserViewModel) {
        let id = node.id
        loader = InMemoryVaultResourceLoader(node: node) { offset, length in
            try await browser.readFileRange(id: id, offset: offset, length: length)
        }
        let asset = AVURLAsset(url: InMemoryVaultResourceLoader.url(for: node))
        asset.resourceLoader.setDelegate(loader, queue: loader.queue)
        player = AVPlayer(playerItem: AVPlayerItem(asset: asset))
    }

    func stop() {
        player.pause()
        player.replaceCurrentItem(with: nil)
        loader.invalidate()
    }
}

// MARK: - Image zoom

struct ImageZoom: Equatable {
    /// nil means "fit to window".
    var scale: CGFloat?

    static let steps: [CGFloat] = [0.1, 0.25, 0.5, 0.75, 1, 1.5, 2, 3, 4, 6, 8]

    mutating func reset() { scale = nil }
    mutating func actualSize() { scale = 1 }

    mutating func zoomIn(from fit: CGFloat = 1) {
        let s = scale ?? fit
        scale = Self.steps.first(where: { $0 > s + 0.001 }) ?? Self.steps.last
    }

    mutating func zoomOut(from fit: CGFloat = 1) {
        let s = scale ?? fit
        scale = Self.steps.last(where: { $0 < s - 0.001 }) ?? Self.steps.first
    }
}

private struct ZoomableImage: View {
    let image: NSImage
    @Binding var zoom: ImageZoom
    var onHorizontalSwipe: (Int) -> Void = { _ in }
    @State private var dragOffset: CGFloat = 0

    var body: some View {
        GeometryReader { geo in
            let viewW = max(1, geo.size.width.isFinite ? geo.size.width : 1)
            let viewH = max(1, geo.size.height.isFinite ? geo.size.height : 1)
            let rawSize = pixelSize
            let imgW = max(1, rawSize.width.isFinite ? rawSize.width : 1)
            let imgH = max(1, rawSize.height.isFinite ? rawSize.height : 1)
            if let scale = zoom.scale, scale.isFinite, scale > 0 {
                ScrollView([.horizontal, .vertical]) {
                    Image(nsImage: image)
                        .resizable()
                        .interpolation(scale >= 2 ? .none : .high)
                        .frame(width: max(1, imgW * scale), height: max(1, imgH * scale))
                        .frame(minWidth: viewW, minHeight: viewH)
                        .onTapGesture(count: 2) { zoom.reset() }
                }
            } else {
                Image(nsImage: image)
                    .resizable()
                    .interpolation(.high)
                    .aspectRatio(contentMode: .fit)
                    .frame(
                        maxWidth: max(1, min(viewW, imgW)), maxHeight: max(1, min(viewH, imgH))
                    )
                    .frame(width: viewW, height: viewH)
                    .offset(x: dragOffset)
                    .contentShape(Rectangle())
                    .onTapGesture(count: 2) { zoom.actualSize() }
                    .gesture(
                        DragGesture(minimumDistance: 24)
                            .onChanged { value in
                                if abs(value.translation.width) > abs(value.translation.height) {
                                    dragOffset = value.translation.width * 0.35
                                }
                            }
                            .onEnded { value in
                                let dx = value.translation.width
                                let dy = value.translation.height
                                withAnimation(.spring(duration: 0.2)) { dragOffset = 0 }
                                if abs(dx) > 60 && abs(dx) > abs(dy) * 1.3 {
                                    onHorizontalSwipe(dx < 0 ? 1 : -1)
                                }
                            }
                    )
            }
        }
        .padding(zoom.scale == nil ? 12 : 0)
    }

    /// The image's size in pixels (points of a 1x rep), falling back to its point size.
    private var pixelSize: CGSize {
        if let rep = image.representations.first, rep.pixelsWide > 0, rep.pixelsHigh > 0 {
            return CGSize(width: rep.pixelsWide, height: rep.pixelsHigh)
        }
        return image.size
    }
}

// MARK: - PDF

private struct PDFKitView: NSViewRepresentable {
    let document: PDFDocument

    func makeNSView(context: Context) -> PDFView {
        let view = PDFView()
        view.autoScales = true
        view.displayMode = .singlePageContinuous
        view.displaysPageBreaks = true
        view.backgroundColor = .underPageBackgroundColor
        view.document = document
        return view
    }

    func updateNSView(_ view: PDFView, context: Context) {
        if view.document !== document {
            view.document = document
            view.autoScales = true
        }
    }

    static func dismantleNSView(_ view: PDFView, coordinator: ()) {
        view.document = nil
    }
}

// MARK: - Fallback

private struct UnavailableCard: View {
    let node: VaultNode
    let reason: String
    let export: () -> Void

    var body: some View {
        VStack(spacing: 12) {
            NodeIcon(node: node, size: 96)
            Text(node.displayName).font(.title3.weight(.semibold)).lineLimit(2).multilineTextAlignment(.center)
            Text("\(Format.kind(node)) · \(UserMessages.bytes(node.size)) · Modified \(UserMessages.date(node.modified))")
                .font(.callout).foregroundStyle(.secondary)
            Text(reason).font(.callout).foregroundStyle(.secondary).multilineTextAlignment(.center)
                .frame(maxWidth: 420)
            Button("Export Copy…", action: export)
                .buttonStyle(.borderedProminent)
                .padding(.top, 4)
        }
        .padding(28)
        .background(.background, in: RoundedRectangle(cornerRadius: 14))
        .overlay(RoundedRectangle(cornerRadius: 14).strokeBorder(.separator))
        .padding(30)
    }
}
