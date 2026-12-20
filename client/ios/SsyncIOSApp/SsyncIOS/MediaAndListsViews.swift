import AVKit
import PDFKit
import SwiftUI
import SsyncIOSCore
import UIKit

struct MediaRevision: Hashable {
    let id: String, size: UInt64, mtimeMs: Int64, epoch: UInt64
    init(_ node: VaultNode, epoch: UInt64) {
        id = node.id; size = node.size; mtimeMs = node.mtimeMs; self.epoch = epoch
    }
}

/// The container wipes the current page synchronously, before Rust locks the vault.
@MainActor @Observable final class PreviewSession {
    enum Page {
        case loading, image(UIImage), pdf(PDFDocument), player(AVPlayer), text(String), unavailable
    }
    private(set) var page: Page = .loading
    private(set) var revision: MediaRevision?
    private var request = UUID()
    private var loader: InMemoryAVResourceLoader?

    func clear() {
        request = UUID(); revision = nil
        if case .player(let player) = page { player.pause(); player.replaceCurrentItem(with: nil) }
        loader?.invalidate(); loader = nil; page = .loading
    }

    func load(_ node: VaultNode, in container: AppContainer) async {
        guard !Task.isCancelled else { return }
        clear()
        guard let lease = container.vault.gate.lease else { return }
        revision = MediaRevision(node, epoch: container.vault.gate.contentRevision)
        let id = request
        do {
            let next: Page
            switch node.viewableKind {
            case .image:
                // Bounded ImageIO downsampling loader renders iPhone HEIC/HEIF/AVIF/WebP/GIF and high-MP
                // camera JPEGs/PNGs directly in memory without decoding the full native bitmap (no OOM, no temp file).
                let image = try await DownloadGuard.run(vault: container.vault, lease: lease) {
                    try await container.mediaLoader.loadGalleryPreviewImage(node: node, lease: lease, maxPixelSize: 3072)
                }
                guard lease.isValid, request == id, !Task.isCancelled else { return }
                next = .image(UIImage(cgImage: image.cgImage))
            case .pdf:
                let data = try await DownloadGuard.run(vault: container.vault, lease: lease) { try await container.mediaLoader.loadPDF(node: node, lease: lease) }
                guard lease.isValid, request == id, !Task.isCancelled else { return }
                next = PDFDocument(data: data).map(Page.pdf) ?? .unavailable
            case .text:
                let data = try await DownloadGuard.run(vault: container.vault, lease: lease) { try await container.mediaLoader.loadText(node: node, lease: lease) }
                guard lease.isValid, request == id, !Task.isCancelled else { return }
                next = String(data: data, encoding: .utf8).map(Page.text) ?? .unavailable
            case .audio, .video:
                let source = try await InMemoryAVResourceLoader.make(vault: container.vault, node: node)
                guard request == id, !Task.isCancelled else { source.invalidate(); return }
                let asset = AVURLAsset(url: InMemoryAVResourceLoader.url(for: node))
                asset.resourceLoader.setDelegate(source, queue: source.queue)
                loader = source
                let avPlayer = AVPlayer(playerItem: AVPlayerItem(asset: asset))
                if node.isVideo { avPlayer.play() }
                next = .player(avPlayer)
            case .other: next = .unavailable
            }
            guard id == request, !Task.isCancelled else { return }; page = next
        } catch { if request == id, !Task.isCancelled { page = .unavailable } }
    }
}

struct MediaLightboxView: View {
    let container: AppContainer
    let onClose: () -> Void
    @State private var selected: String
    @State private var share: VaultNode?
    @State private var details: VaultNode?
    @State private var versionSubject: VersionHistorySubject?
    @State private var siblings: [VaultNode]
    @State private var hasPrevious = false
    @State private var hasNext = false
    @State private var lookupFailed = false
    @State private var attempt = UUID()
    @State private var extensionRequest: (anchor: String, direction: LightboxDirection, epoch: UInt64)?
    private let initial: VaultNode
    init(container: AppContainer, node: VaultNode, onClose: @escaping () -> Void) {
        self.container = container; initial = node; self.onClose = onClose
        _selected = State(initialValue: node.id)
        _siblings = State(initialValue: [node])
    }
    private var current: VaultNode { siblings.first { $0.id == selected } ?? initial }
    private var revision: MediaRevision { MediaRevision(current, epoch: container.vault.gate.contentRevision) }
    private struct WindowRequest: Hashable {
        let id: String, epoch: UInt64, listed: MediaRevision?, attempt: UUID
    }
    private var windowRequest: WindowRequest {
        let epoch = container.vault.gate.contentRevision
        return WindowRequest(id: selected, epoch: epoch,
            listed: container.browser.items.first { $0.id == selected }.map { MediaRevision($0, epoch: epoch) }, attempt: attempt)
    }
    private var currentIndex: Int? { siblings.firstIndex { $0.id == selected } }
    private var canStepPrevious: Bool { (currentIndex ?? 0) > 0 }
    private var canStepNext: Bool { currentIndex.map { $0 < siblings.count - 1 } ?? false }
    private func step(_ delta: Int) {
        guard let idx = currentIndex else { return }
        let nextIdx = idx + delta
        guard siblings.indices.contains(nextIdx) else { return }
        withAnimation(.easeInOut(duration: 0.2)) { selected = siblings[nextIdx].id }
    }
    var body: some View {
        VStack(spacing: 0) {
            if container.vault.isReadOnlySession { ReadOnlyTokenBanner() }
            HStack(spacing: 10) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(current.displayName)
                        .font(.subheadline.weight(.semibold))
                        .lineLimit(1)
                        .truncationMode(.middle)
                    HStack(spacing: 6) {
                        if let idx = currentIndex, siblings.count > 1 {
                            Text("\(idx + 1) / \(siblings.count)")
                                .monospacedDigit()
                        }
                        if !current.fileExtension.isEmpty {
                            Text(current.fileExtension.uppercased())
                        }
                        Text(byteLabel(current.size))
                        if current.durationMs > 0 {
                            Text(durationLabel(current.durationMs))
                        }
                    }
                    .font(.caption2)
                    .foregroundStyle(.white.opacity(0.72))
                }
                Spacer(minLength: 8)
                Menu {
                    Button {
                        let node = current
                        Task { await container.togglePin(node) }
                    } label: {
                        Label(
                            current.pin == .pinned ? "Unpin Offline Copy" : "Pin Offline Copy",
                            systemImage: current.pin == .pinned ? "pin.slash" : "pin"
                        )
                    }
                    Button { share = current } label: {
                        Label("Open in Another App / Share…", systemImage: "square.and.arrow.up")
                    }
                    Button { details = current } label: {
                        Label("File Details", systemImage: "info.circle")
                    }
                    Button { versionSubject = .live(current) } label: {
                        Label("Version History", systemImage: "clock.arrow.circlepath")
                    }
                } label: {
                    Image(systemName: "ellipsis.circle")
                        .font(.system(size: 20, weight: .medium))
                        .frame(width: 32, height: 32)
                }
                .accessibilityLabel("More actions")
                .accessibilityIdentifier("lightbox.more")

                Button { close() } label: {
                    Image(systemName: "xmark.circle.fill")
                        .font(.system(size: 21, weight: .medium))
                        .frame(width: 32, height: 32)
                }
                .accessibilityLabel("Close")
                .accessibilityIdentifier("lightbox.close")
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 8)
            .background(Color.black.opacity(0.92))

            TabView(selection: $selected) {
                ForEach(siblings) { node in
                    Group {
                        if node.id == selected && container.preview.revision == revision {
                            activePage.id(revision)
                        } else {
                            LightboxPlaceholderPage(container: container, node: node)
                        }
                    }
                    .padding(.horizontal, 8)
                    .padding(.vertical, 8)
                    .tag(node.id)
                }
            }
            .tabViewStyle(.page(indexDisplayMode: .never))
            .frame(maxWidth: .infinity, maxHeight: .infinity)

            if siblings.count > 1 {
                HStack(spacing: 6) {
                    Button { step(-1) } label: {
                        Image(systemName: "chevron.left")
                            .font(.system(size: 14, weight: .semibold))
                            .frame(width: 30, height: 30)
                            .background(.white.opacity(0.12), in: Circle())
                    }
                    .disabled(!canStepPrevious)
                    .opacity(canStepPrevious ? 1 : 0.3)
                    .accessibilityLabel("Previous")

                    ScrollViewReader { proxy in
                        ScrollView(.horizontal, showsIndicators: false) {
                            LazyHStack(spacing: 8) {
                                ForEach(siblings) { item in
                                    let isCurrent = item.id == selected
                                    Button {
                                        withAnimation(.easeInOut(duration: 0.18)) { selected = item.id }
                                    } label: {
                                        LightboxFilmstripCell(container: container, node: item, active: isCurrent)
                                    }
                                    .buttonStyle(.plain)
                                    .id(item.id)
                                }
                            }
                            .padding(.horizontal, 6)
                            .padding(.vertical, 6)
                        }
                        .onAppear { proxy.scrollTo(selected, anchor: .center) }
                        .onChange(of: selected) { _, newID in
                            withAnimation(.easeInOut(duration: 0.18)) { proxy.scrollTo(newID, anchor: .center) }
                        }
                    }

                    Button { step(1) } label: {
                        Image(systemName: "chevron.right")
                            .font(.system(size: 14, weight: .semibold))
                            .frame(width: 30, height: 30)
                            .background(.white.opacity(0.12), in: Circle())
                    }
                    .disabled(!canStepNext)
                    .opacity(canStepNext ? 1 : 0.3)
                    .accessibilityLabel("Next")
                }
                .padding(.horizontal, 10)
                .frame(height: 56)
                .background(Color.black.opacity(0.92))
            }

            if lookupFailed {
                HStack(spacing: 12) {
                    Text("Could not load nearby files.").font(.caption)
                    Button("Retry") { extensionRequest = nil; attempt = UUID() }.font(.caption.weight(.semibold))
                }
                .padding(.vertical, 6)
            } else if (hasPrevious && selected == siblings.first?.id) || (hasNext && selected == siblings.last?.id) {
                HStack(spacing: 16) {
                    if hasPrevious && selected == siblings.first?.id { Button("Find previous files") { extend(.previous) } }
                    if hasNext && selected == siblings.last?.id { Button("Find next files") { extend(.next) } }
                }
                .font(.caption.weight(.semibold))
                .padding(.vertical, 6)
            }
        }
        .background(Color.black).foregroundStyle(.white).tint(.white)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("lightbox")
        .task(id: windowRequest) {
            container.preview.clear(); lookupFailed = false; hasPrevious = false; hasNext = false
            let id = selected, browser = container.browser
            let result: LightboxAnchorState
            if let request = extensionRequest, request.anchor == id, request.epoch == revision.epoch {
                extensionRequest = nil
                result = await browser.extendLightboxWindow(direction: request.direction)
            } else { result = await browser.loadLightboxAnchor(node: current) }
            guard !Task.isCancelled, selected == id, container.vault.gate.lease != nil else { return }
            switch result {
            case .deleted: close()
            case .lookupFailed: lookupFailed = true
            case let .found(window, previous, next):
                guard let node = window.first(where: { $0.id == id }) else { lookupFailed = true; return }
                siblings = window; hasPrevious = previous; hasNext = next
                await container.preview.load(node, in: container)
            }
        }
        .onDisappear { container.preview.clear() }
        .onReceive(NotificationCenter.default.publisher(for: AppContainer.didWipe, object: container)) { _ in close() }
        .sheet(item: $share) { ShareCopySheet(container: container, node: $0) }
        .sheet(item: $details) { NodeDetailsSheet(container: container, node: $0) }
        .sheet(item: $versionSubject) { VersionHistorySheet(container: container, subject: $0) }
    }
    private func extend(_ direction: LightboxDirection) {
        extensionRequest = (selected, direction, revision.epoch); attempt = UUID()
    }
    private func close() { container.preview.clear(); onClose() }
    @ViewBuilder private var activePage: some View {
        switch container.preview.page {
        case .loading:
            LightboxPlaceholderPage(container: container, node: current, showSpinner: true)
        case .image(let image):
            ZoomImage(image: image).accessibilityIdentifier("lightbox.image")
        case .pdf(let document):
            PDFKitView(document: document)
        case .player(let player):
            VideoPlayer(player: player)
                .overlay {
                    if current.isAudio {
                        VStack(spacing: 10) {
                            Image(systemName: "waveform.circle.fill")
                                .font(.system(size: 76, weight: .light))
                                .foregroundStyle(.white.opacity(0.85))
                            Text(current.displayName).font(.headline).lineLimit(2).multilineTextAlignment(.center)
                        }
                        .padding()
                        .allowsHitTesting(false)
                    }
                }
        case .text(let string):
            ScrollView {
                Text(verbatim: string)
                    .font(.system(.body, design: .monospaced))
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding()
            }
        case .unavailable:
            VStack(spacing: 12) {
                Image(systemName: current.iconName).font(.system(size: 48)).foregroundStyle(.white.opacity(0.6))
                Text("Preview unavailable for this file.").font(.callout).foregroundStyle(.white.opacity(0.8))
            }
            .padding()
        }
    }
}

private struct LightboxPlaceholderPage: View {
    let container: AppContainer
    let node: VaultNode
    var showSpinner = false
    @State private var thumb: UIImage?

    var body: some View {
        ZStack {
            if let thumb {
                Image(uiImage: thumb)
                    .resizable()
                    .scaledToFit()
                    .opacity(showSpinner ? 0.55 : 0.85)
            } else {
                Image(systemName: node.iconName)
                    .font(.system(size: 56, weight: .light))
                    .foregroundStyle(.white.opacity(0.35))
            }
            if node.isVideo && !showSpinner {
                Image(systemName: "play.circle.fill")
                    .font(.system(size: 52))
                    .symbolRenderingMode(.palette)
                    .foregroundStyle(.white, .black.opacity(0.55))
            }
            if showSpinner {
                ProgressView()
                    .tint(.white)
                    .scaleEffect(1.2)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .task(id: MediaRevision(node, epoch: container.vault.gate.contentRevision)) {
            if let cg = container.browser.thumbnail(for: node) {
                thumb = UIImage(cgImage: cg)
                return
            }
            if node.hasThumb {
                await container.browser.loadThumbnail(for: node)
            } else if node.isVideo || node.viewableKind == .image {
                await container.browser.loadVideoPosterIfNeeded(for: node)
            }
            if !Task.isCancelled {
                thumb = container.browser.thumbnail(for: node).map { UIImage(cgImage: $0) }
            }
        }
    }
}

private struct LightboxFilmstripCell: View {
    let container: AppContainer
    let node: VaultNode
    let active: Bool
    @State private var thumb: UIImage?

    var body: some View {
        ZStack(alignment: .bottomTrailing) {
            Group {
                if let thumb {
                    Image(uiImage: thumb)
                        .resizable()
                        .scaledToFill()
                } else {
                    Color.white.opacity(0.12)
                        .overlay(
                            Image(systemName: node.iconName)
                                .font(.system(size: 18))
                                .foregroundStyle(.white.opacity(0.75))
                        )
                }
            }
            .frame(width: 44, height: 44)
            .clipShape(RoundedRectangle(cornerRadius: 7))

            if node.isVideo {
                Image(systemName: "play.circle.fill")
                    .font(.system(size: 13))
                    .symbolRenderingMode(.palette)
                    .foregroundStyle(.white, .black.opacity(0.65))
                    .padding(3)
            }
        }
        .overlay(
            RoundedRectangle(cornerRadius: 7)
                .strokeBorder(active ? Color.white : Color.clear, lineWidth: 2)
        )
        .opacity(active ? 1 : 0.65)
        .task(id: MediaRevision(node, epoch: container.vault.gate.contentRevision)) {
            if let cg = container.browser.thumbnail(for: node) {
                thumb = UIImage(cgImage: cg)
                return
            }
            if node.hasThumb {
                await container.browser.loadThumbnail(for: node)
            } else if node.isVideo || node.viewableKind == .image {
                await container.browser.loadVideoPosterIfNeeded(for: node)
            }
            if !Task.isCancelled {
                thumb = container.browser.thumbnail(for: node).map { UIImage(cgImage: $0) }
            }
        }
    }
}

func durationLabel(_ ms: UInt64) -> String {
    let totalSec = Int(ms / 1000)
    let h = totalSec / 3600
    let m = (totalSec % 3600) / 60
    let s = totalSec % 60
    return h > 0 ? String(format: "%d:%02d:%02d", h, m, s) : String(format: "%d:%02d", m, s)
}

private struct ZoomImage: UIViewRepresentable {
    let image: UIImage
    final class Coordinator: NSObject, UIScrollViewDelegate {
        let imageView = UIImageView()
        weak var scrollView: UIScrollView?
        func viewForZooming(in scrollView: UIScrollView) -> UIView? { imageView }
        @objc func handleDoubleTap(_ recognizer: UITapGestureRecognizer) {
            guard let sv = scrollView else { return }
            if sv.zoomScale > 1.01 {
                sv.setZoomScale(1.0, animated: true)
            } else {
                let point = recognizer.location(in: imageView)
                let size = CGSize(width: sv.bounds.width / 2.5, height: sv.bounds.height / 2.5)
                let origin = CGPoint(x: point.x - size.width / 2, y: point.y - size.height / 2)
                sv.zoom(to: CGRect(origin: origin, size: size), animated: true)
            }
        }
    }
    func makeCoordinator() -> Coordinator { Coordinator() }
    func makeUIView(context: Context) -> UIScrollView {
        let view = UIScrollView(), imageView = context.coordinator.imageView
        context.coordinator.scrollView = view
        view.showsHorizontalScrollIndicator = false
        view.showsVerticalScrollIndicator = false
        imageView.contentMode = .scaleAspectFit; imageView.image = image
        imageView.frame = view.bounds; imageView.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        view.addSubview(imageView); view.delegate = context.coordinator; view.maximumZoomScale = 5
        let doubleTap = UITapGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handleDoubleTap(_:)))
        doubleTap.numberOfTapsRequired = 2
        view.addGestureRecognizer(doubleTap)
        return view
    }
    func updateUIView(_ view: UIScrollView, context: Context) {
        // NOTE 10: refresh the bitmap when content changes under the same node id.
        if context.coordinator.imageView.image !== image {
            view.zoomScale = 1.0
            context.coordinator.imageView.image = image
        }
    }
}

private struct PDFKitView: UIViewRepresentable {
    let document: PDFDocument
    func makeUIView(context: Context) -> PDFView {
        let view = PDFView(); view.autoScales = true; view.document = document; return view
    }
    func updateUIView(_ view: PDFView, context: Context) {}
}

struct ShareCopySheet: View {
    let container: AppContainer
    let node: VaultNode
    @Environment(\.dismiss) private var dismiss
    @State private var url: URL?
    @State private var failureKey: String?
    @State private var jobId: UUID?
    var body: some View {
        Group {
            if let url {
                ActivitySheet(url: url, exporter: container.shareExporter) { dismiss() }
            } else if let failureKey { Text(verbatim: VaultMessage.localized(failureKey)) }
            else {
                VStack { ProgressView("Preparing copy…"); Button("Cancel") { cleanup(); dismiss() } }
            }
        }
        .task {
            let gen = container.vault.lockGeneration
            guard container.vault.screen == .unlocked, !Task.isCancelled else { return }
            let id = UUID(); jobId = id
            do {
                let copy = try await container.shareExporter.stage(node: node, jobId: id)
                guard jobId == id, !Task.isCancelled, gen == container.vault.lockGeneration else {
                    await container.shareExporter.deleteOnCompletion(copy); return
                }
                url = copy
            } catch { if jobId == id, !Task.isCancelled { failureKey = VaultMessage.key(for: error) } }
        }
        .onDisappear { cleanup() }
    }
    private func cleanup() {
        if let jobId { container.shareExporter.cancelStage(jobId: jobId); self.jobId = nil }
        if let url { Task { await container.shareExporter.deleteOnCompletion(url) } }
    }
}

private struct ActivitySheet: UIViewControllerRepresentable {
    let url: URL
    let exporter: TransientShareExporter
    let done: () -> Void
    func makeUIViewController(context: Context) -> UIActivityViewController {
        let sheet = UIActivityViewController(activityItems: [url], applicationActivities: nil)
        sheet.completionWithItemsHandler = { _, _, _, _ in Task { @MainActor in await exporter.deleteOnCompletion(url); done() } }
        return sheet
    }
    func updateUIViewController(_ controller: UIActivityViewController, context: Context) {}
}

extension AppContainer {
    func togglePin(_ node: VaultNode) async {
        let gen = vault.lockGeneration
        await browser.setPinned(node, pinned: node.pin != .pinned)
        if gen == vault.lockGeneration { await browser.reload() }
    }
}

struct NodeDetailsSheet: View {
    let container: AppContainer
    let node: VaultNode
    @Environment(\.dismiss) private var dismiss
    @State private var share = false
    @State private var showVersions = false
    @State private var stats: FolderStats?
    private var liveNode: VaultNode {
        container.browser.items.first { $0.id == node.id }
            ?? container.browser.searchResults.first { $0.id == node.id }
            ?? container.browser.pins.first { $0.id == node.id }?.node
            ?? node
    }
    var body: some View {
        NavigationStack {
            Form {
                Section {
                    LabeledContent("Name", value: liveNode.displayName)
                    LabeledContent("Size", value: byteLabel(stats?.totalBytes ?? liveNode.size))
                    if let stats { LabeledContent("Files", value: stats.fileCount.formatted()) }
                    if !liveNode.mime.isEmpty { LabeledContent("Type", value: liveNode.mime) }
                    if liveNode.mtimeMs > 0 { LabeledContent("Modified", value: dateLabel(liveNode.mtimeMs)) }
                    if liveNode.takenAtMs > 0 { LabeledContent("Taken", value: dateLabel(liveNode.takenAtMs)) }
                    if liveNode.width > 0 { LabeledContent("Dimensions", value: "\(liveNode.width) × \(liveNode.height)") }
                }
                Button("Version History") { showVersions = true }
                Button(liveNode.pin == .pinned ? "Unpin" : "Pin") { Task { await container.togglePin(liveNode) } }
                if !liveNode.isDirectory { Button("Share / Export Copy") { share = true } }
            }
            .navigationTitle("Details").toolbar { Button("Close") { dismiss() } }
            .task(id: liveNode.id) {
                guard liveNode.isDirectory else { return }
                guard let lease = container.vault.gate.lease else { return }
                let id = liveNode.id
                let result = try? await lease.call { try await container.client.folderStats(id: id) }
                guard lease.isValid else { return }
                if !Task.isCancelled { stats = result }
            }
            .sheet(isPresented: $share) { ShareCopySheet(container: container, node: liveNode) }
            .sheet(isPresented: $showVersions) { VersionHistorySheet(container: container, subject: .live(liveNode)) }
        }
    }
}

func byteLabel(_ value: UInt64) -> String { ByteCountFormatter.string(fromByteCount: Int64(clamping: value), countStyle: .file) }
func dateLabel(_ ms: Int64) -> String { Date(timeIntervalSince1970: Double(ms) / 1000).formatted() }

// SHOULD-3: zero-trap clamping for metadata-derived rates and ETAs.
func speedLabel(_ bps: Double) -> String {
    guard bps.isFinite, bps > 0 else { return byteLabel(0) }
    return byteLabel(UInt64(min(bps, Double(UInt64.max >> 2))))
}
func etaText(_ seconds: Double) -> Text {
    guard seconds.isFinite, seconds >= 0, seconds < 99 * 3600 else { return Text("99h+") }
    return Text("ETA: \(Int(seconds)) s")
}

struct SearchView: View {
    let container: AppContainer
    let perform: (VaultNode, ExplorerAction) -> Void
    @State private var query = ""
    var body: some View {
        NavigationStack {
            List {
                ForEach(container.browser.searchResults) { node in
                    Button { perform(node, .show) } label: {
                        HStack { Image(systemName: node.iconName); Text(node.displayName).accessibilityIdentifier("search.row.\(node.displayName)") }
                    }
                        .contextMenu {
                            Button("Show in Folder") { perform(node, .show) }
                            if node.isViewable { Button("Preview") { perform(node, .preview) } }
                            Button("Details") { perform(node, .details) }
                            Button("Version History") { perform(node, .versions) }
                            Button("Rename") { perform(node, .rename) }.disabled(container.vault.isReadOnlySession)
                            Button("Move") { perform(node, .move) }.disabled(container.vault.isReadOnlySession)
                            Button(node.pin == .pinned ? "Unpin" : "Pin") { perform(node, .pin) }
                            if !node.isDirectory { Button("Share") { perform(node, .share) } }
                            Button("Export") { perform(node, .export) }
                            Button("Move to Trash", role: .destructive) { perform(node, .delete) }.disabled(container.vault.isReadOnlySession)
                        }
                }
                if container.browser.searchHasMore { Button("Load More Results") { Task { await container.browser.loadMoreSearchResults() } } }
            }.navigationTitle("Search").modifier(SessionToolbar(container: container))
                .searchable(text: $query, placement: .navigationBarDrawer(displayMode: .always), prompt: "Search files")
                .onChange(of: query) { _, value in container.browser.search(value) }
                #if DEBUG
                .task {
                    if let seeded = AppContainer.uiTestSearchQuery, query.isEmpty { query = seeded }
                }
                #endif
        }
    }
}

struct PinsView: View {
    let container: AppContainer
    @State private var unpinned: PinInfo?
    private var browser: VaultBrowserViewModel { container.browser }
    private var pins: [PinInfo] { browser.pins }
    private var failure: String? {
        switch browser.pinRunFailureKey {
        case "partial": "pins.partialFailure"
        case "wifi": "pins.wifiRequired"
        default: browser.pinRunFailureMessage
        }
    }
    var body: some View {
        NavigationStack {
            List {
                if container.browser.isDownloadingPins {
                    Button("Stop") { container.browser.stopPinDownload() }.accessibilityIdentifier("pins.stop")
                } else {
                    Button("Download Pinned Files Now") { Task { await browser.downloadPinsNow() } }
                        .accessibilityIdentifier("pins.download")
                }
                Section {
                    Text("\(pins.count) pinned · \(byteLabel(browser.authoritativePinnedBytes)) on device")
                        .font(.subheadline).foregroundStyle(.secondary)
                        .accessibilityIdentifier("pins.summary")
                    if browser.pinInventoryMayBeStale { Text("Pin list may be out of date.") }
                    if browser.wifiOnlyPins {
                        Label("Wi-Fi only", systemImage: "wifi").font(.caption)
                            .accessibilityIdentifier("pins.wifiOnly")
                    }
                }
                // MUST-3: live download progress + partial-failure banner.
                if browser.isDownloadingPins {
                    Section {
                        ProgressView(value: browser.pinRunLogicalProgress).accessibilityIdentifier("pins.progress")
                        Text("\(byteLabel(browser.pinRunTotalReceivedBytes)) received").font(.caption)
                        Text("\(Int64(clamping: browser.pinRunRemainingFiles)) files remaining").font(.caption)
                    }
                }
                if let failure {
                    Section { BannerView(text: failure, style: .error, onDismiss: browser.dismissPinRunFailure)
                        .accessibilityIdentifier("pins.partialFailure") }
                }
                if container.browser.pins.isEmpty {
                    ContentUnavailableView("No pinned files", systemImage: "pin.slash", description: Text("Pin files from the Files tab to keep them available offline."))
                }
                ForEach(pins) { info in
                    LabeledContent { Text("Logical size: \(byteLabel(info.totalBytes))") } label: { Text(info.node.displayName) }
                        .accessibilityIdentifier("pins.row.\(info.node.displayName)")
                        // MUST-3: Unpin via swipe AND context menu, both with confirmation.
                        .swipeActions(edge: .trailing) {
                            Button("Unpin", role: .destructive) { unpinned = info }
                                .accessibilityIdentifier("pins.unpin.\(info.node.displayName)")
                        }
                        .contextMenu { Button("Unpin", role: .destructive) { unpinned = info } }
                }
            }.navigationTitle("Offline Pins").modifier(SessionToolbar(container: container)).task { await container.browser.listPins() }
            .confirmationDialog("Unpin this file?", isPresented: Binding(get: { unpinned != nil }, set: { if !$0 { unpinned = nil } }), titleVisibility: .visible) {
                Button("Unpin", role: .destructive) {
                    if let info = unpinned { let node = info.node; Task { await browser.setPinned(node, pinned: false) } }
                    unpinned = nil
                }.accessibilityIdentifier("pins.unpin.confirm")
                Button("Cancel", role: .cancel) { unpinned = nil }
            } message: { Text("This pin will no longer keep the item offline. Cached copies and copies kept by other pins may remain.") }
        }
    }
}

struct TransfersSheet: View {
    let container: AppContainer
    @Environment(\.dismiss) private var dismiss
    @State private var filter = TransferFilter.all
    @State private var freshUpload: TransferRow?
    private func uploadBlocked(_ item: TransferRow) -> Bool { item.direction == .upload && container.vault.isReadOnlySession }
    private func observation(_ value: UnconfirmedObservation) -> LocalizedStringKey {
        switch value {
        case .none: "Destination not checked."
        case .matchingContentPresent: "Matching content is present at the destination."
        case .differentContentPresent: "Different content is present at the destination."
        case .absentAtDestination: "No file found at the destination."
        }
    }
    var body: some View {
        NavigationStack {
            List {
                if container.transfers.hasAmbiguousExportPublication || container.paths.hasAmbiguousExportPublishes {
                    UncertainExportAcknowledgement { Task { await container.transfers.acknowledgeAmbiguousExportPublications() } }
                }
                Picker("Filter", selection: $filter) {
                    ForEach(TransferFilter.allCases, id: \.self) { Text(LocalizedStringKey($0.rawValue)).tag($0) }
                }
                ForEach(container.transfers.items(matching: filter)) { item in
                    VStack(alignment: .leading) {
                        Text(item.name)
                        ProgressView(value: item.fraction).accessibilityIdentifier("transfers.progress.\(item.name)")
                        Text(LocalizedStringKey(item.status.rawValue)).font(.caption)
                        Text("\(byteLabel(item.bytesDone)) of \(byteLabel(item.bytesTotal)) · \(speedLabel(item.speedBps))/s")
                        if let message = item.errorMessage, item.status != .unconfirmed { Text(verbatim: VaultMessage.localized(message)).font(.caption) }
                        if let eta = item.etaSeconds { etaText(eta) }
                        if item.status == .unconfirmed {
                            Text(observation(item.observation)).font(.caption)
                            Button("Reconcile") { Task { await container.transfers.reconcileUnconfirmed(id: item.id) } }
                            Button("Start New Upload…") { freshUpload = item }.disabled(uploadBlocked(item))
                            Button("Discard", role: .destructive) { container.transfers.discardUnconfirmed(id: item.id) }
                            Text("Discard removes this record, not a file in the vault.").font(.caption)
                        }
                        HStack {
                            if item.status == .paused {
                                Button("Resume") { Task { if !uploadBlocked(item) { await container.transfers.resume(item.id) } } }
                                    .disabled(uploadBlocked(item))
                            }
                            if item.status == .active || item.status == .queued { Button("Pause") { container.transfers.pause(item.id) } }
                            if item.status == .failed {
                                if item.canRetry {
                                    Button("Retry") { Task { if !uploadBlocked(item) { await container.transfers.retryItem(item.id) } } }
                                        .disabled(uploadBlocked(item))
                                }
                                else { Text("Select the source or destination again to start a new transfer.").font(.caption) }
                            }
                            if !item.status.isTerminal {
                                Button("Cancel") { container.transfers.cancelItem(item.id) }.accessibilityIdentifier("transfers.cancel.\(item.name)")
                            }
                        }.buttonStyle(.borderless)
                    }.buttonStyle(.borderless).accessibilityIdentifier("transfers.row.\(item.name)")
                }
                Button("Cancel All", role: .destructive) { container.imports.cancel(container); container.transfers.cancelAll() }
            }.confirmationDialog("Start a new upload to the same folder?", isPresented: Binding(get: { freshUpload != nil }, set: { if !$0 { freshUpload = nil } }), presenting: freshUpload) { row in
                Button("Start New Upload…") {
                    dismiss()
                    Task { if !uploadBlocked(row) { await container.transfers.startFreshUploadFromUnconfirmed(id: row.id) } }
                }.disabled(uploadBlocked(row))
                Button("Cancel", role: .cancel) {}
            } message: { _ in Text("The original upload may have succeeded. A new upload can create another copy.") }
            .navigationTitle("Transfers").toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Close") { dismiss() }.accessibilityIdentifier("transfers.close") }
                ToolbarItem { Button("Clear Finished") { container.transfers.clearFinished() }.accessibilityIdentifier("transfers.clear") }
            }
        }
    }
}

// MARK: - Trash, Deleted History & Version History

struct TrashView: View {
    let container: AppContainer
    @State private var mode = 0
    @State private var purgeTarget: VaultTrashItem?
    @State private var confirmEmpty = false
    @State private var versionSubject: VersionHistorySubject?
    @State private var filterText = ""
    private var browser: VaultBrowserViewModel { container.browser }
    private var readOnly: Bool { container.vault.isReadOnlySession }

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                Picker("Trash Mode", selection: $mode) {
                    Text("In Trash").tag(0)
                    Text("Deleted History").tag(1)
                }
                .pickerStyle(.segmented)
                .padding(.horizontal)
                .padding(.vertical, 8)
                .accessibilityIdentifier("trash.mode")

                if mode == 0 {
                    inTrashList
                } else {
                    deletedHistoryList
                }
            }
            .navigationTitle("Trash")
            .modifier(SessionToolbar(container: container))
            .toolbar {
                ToolbarItemGroup(placement: .topBarTrailing) {
                    if mode == 0 && !browser.trashItems.isEmpty {
                        Button("Empty Trash", role: .destructive) { confirmEmpty = true }
                            .disabled(readOnly)
                            .accessibilityIdentifier("trash.empty")
                    }
                }
            }
            .task {
                await browser.refreshVersionHistoryLimit()
                await browser.refreshTrash()
                await browser.refreshDeletedNodes()
            }
            .refreshable {
                await container.vault.syncNow()
                if !Task.isCancelled {
                    await browser.refreshTrash()
                    await browser.refreshDeletedNodes()
                }
            }
            .onChange(of: mode) { _, next in
                Task {
                    if next == 0 { await browser.refreshTrash() }
                    else { await browser.refreshDeletedNodes() }
                }
            }
            .onReceive(NotificationCenter.default.publisher(for: AppContainer.didWipe, object: container)) { _ in
                purgeTarget = nil
                confirmEmpty = false
                versionSubject = nil
                filterText = ""
            }
            .sheet(item: $versionSubject) { VersionHistorySheet(container: container, subject: $0) }
            .confirmationDialog(
                "Permanently delete this item?",
                isPresented: Binding(get: { purgeTarget != nil }, set: { if !$0 { purgeTarget = nil } }),
                titleVisibility: .visible
            ) {
                Button("Delete Permanently", role: .destructive) {
                    if let target = purgeTarget {
                        purgeTarget = nil
                        Task { if !readOnly { _ = await browser.purgeTrashNodes([target.id]) } }
                    }
                }
                .accessibilityIdentifier("trash.purge.confirm")
                Button("Cancel", role: .cancel) { purgeTarget = nil }
            } message: {
                Text("The item is removed from Trash. You can still inspect and restore past versions under Deleted History.")
            }
            .confirmationDialog("Empty Trash?", isPresented: $confirmEmpty, titleVisibility: .visible) {
                Button("Empty Trash", role: .destructive) {
                    Task { if !readOnly { _ = await browser.emptyTrash() } }
                }
                .accessibilityIdentifier("trash.empty.confirm")
                Button("Cancel", role: .cancel) {}
            } message: {
                Text("All items in Trash are removed across your devices. Emptied items remain recoverable in Deleted History.")
            }
        }
    }

    @ViewBuilder
    private var inTrashList: some View {
        if browser.isLoadingTrash && browser.trashItems.isEmpty {
            ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if browser.trashItems.isEmpty {
            ContentUnavailableView(
                "Trash is Empty",
                systemImage: "trash",
                description: Text("Items moved to Trash stay here before permanent deletion. Switch to Deleted History to restore items after Empty Trash.")
            )
        } else {
            List {
                ForEach(browser.trashItems) { item in
                    HStack(spacing: 12) {
                        Image(systemName: item.node.iconName)
                            .foregroundStyle(item.node.isDirectory ? Color.accentColor : .secondary)
                            .frame(width: 28)
                        VStack(alignment: .leading, spacing: 3) {
                            Text(item.node.displayName)
                                .font(.body.weight(.medium))
                                .lineLimit(1)
                                .accessibilityIdentifier("trash.row.\(item.node.displayName)")
                            Text("Original folder: \(item.originalParentPath)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                            if !item.node.isDirectory {
                                Text(byteLabel(item.node.size))
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                            }
                        }
                        Spacer()
                        Menu {
                            Button("Put Back") {
                                Task { if !readOnly { _ = await browser.restoreTrashNodes([item.id]) } }
                            }.disabled(readOnly)
                            Button("Version History") { versionSubject = .trashed(item) }
                            Button("Delete Permanently", role: .destructive) { purgeTarget = item }
                                .disabled(readOnly)
                        } label: {
                            Label("Actions", systemImage: "ellipsis.circle").labelStyle(.iconOnly)
                        }
                        .accessibilityIdentifier("trash.menu.\(item.node.displayName)")
                    }
                    .swipeActions(edge: .leading) {
                        if !readOnly {
                            Button("Put Back") {
                                Task { _ = await browser.restoreTrashNodes([item.id]) }
                            }.tint(.green)
                        }
                    }
                    .swipeActions(edge: .trailing) {
                        if !readOnly {
                            Button("Delete Permanently", role: .destructive) { purgeTarget = item }
                        }
                    }
                }
                if browser.hasMoreTrash {
                    Button("Load More") { Task { await browser.loadMoreTrash() } }
                }
            }
            .listStyle(.plain)
        }
    }

    @ViewBuilder
    private var deletedHistoryList: some View {
        List {
            if browser.isLoadingDeleted && browser.deletedItems.isEmpty {
                ProgressView()
            } else if browser.deletedItems.isEmpty {
                ContentUnavailableView(
                    "No Deleted History",
                    systemImage: "clock.arrow.circlepath",
                    description: Text("Items removed via Empty Trash appear here so you can inspect up to \(Int64(browser.versionHistoryLimit)) versions and restore any version back to Head.")
                )
            } else {
                ForEach(browser.deletedItems) { item in
                    Button {
                        versionSubject = .purged(item)
                    } label: {
                        HStack(spacing: 12) {
                            Image(systemName: item.isDirectory ? "folder.fill" : "doc")
                                .foregroundStyle(item.isDirectory ? Color.accentColor : .secondary)
                                .frame(width: 28)
                            VStack(alignment: .leading, spacing: 3) {
                                Text(item.name)
                                    .font(.body.weight(.medium))
                                    .foregroundStyle(.primary)
                                    .lineLimit(1)
                                    .accessibilityIdentifier("deleted.row.\(item.name)")
                                Text("Original folder: \(item.originalParentPath)")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                    .lineLimit(1)
                                HStack(spacing: 6) {
                                    if !item.isDirectory {
                                        Text(byteLabel(item.size))
                                    }
                                    if item.deletedAtMs > 0 {
                                        Text(dateLabel(item.deletedAtMs))
                                    }
                                }
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                            }
                            Spacer()
                            Image(systemName: "clock.arrow.circlepath")
                                .foregroundStyle(Color.accentColor)
                        }
                    }
                }
                if browser.hasMoreDeleted {
                    Button("Load More") { Task { await browser.loadMoreDeletedNodes() } }
                }
            }
        }
        .listStyle(.plain)
        .searchable(text: $filterText, prompt: "Search deleted items")
        .onChange(of: filterText) { _, q in
            browser.searchDeletedNodes(q)
        }
    }
}

struct VersionHistorySheet: View {
    let container: AppContainer
    let subject: VersionHistorySubject
    @Environment(\.dismiss) private var dismiss

    @State private var versions: [VaultNodeVersion] = []
    @State private var loading = true
    @State private var loadErrorKey: String?
    @State private var restoringSeq: UInt64?
    @State private var previewSeq: UInt64?
    @State private var previewText: String?
    @State private var previewImage: UIImage?
    @State private var loadingPreview = false
    @State private var previewTask: Task<Void, Never>?

    private var browser: VaultBrowserViewModel { container.browser }
    private var readOnly: Bool { container.vault.isReadOnlySession }

    var body: some View {
        NavigationStack {
            List {
                Section {
                    LabeledContent("Name", value: subject.displayName)
                    if let origin = subject.originPath, !origin.isEmpty {
                        LabeledContent("Original folder", value: origin)
                    }
                    Text("Showing up to \(Int64(browser.versionHistoryLimit)) recent versions (configurable in Settings).")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }

                if loading {
                    Section { ProgressView("Loading…") }
                } else if let loadErrorKey {
                    Section {
                        Text(verbatim: VaultMessage.localized(loadErrorKey))
                            .foregroundStyle(.red)
                        Button("Retry") {
                            Task { await reloadVersions() }
                        }
                    }
                } else if versions.isEmpty {
                    Section { Text("No versions available.").foregroundStyle(.secondary) }
                } else {
                    Section("Version History") {
                        ForEach(versions) { v in
                            VStack(alignment: .leading, spacing: 6) {
                                HStack {
                                    Text("Version #\(Int64(clamping: v.versionSeq))")
                                        .font(.subheadline.weight(.semibold).monospacedDigit())
                                    if v.isCurrentHead {
                                        Text("Current Head")
                                            .font(.caption2.weight(.semibold))
                                            .foregroundStyle(.green)
                                            .padding(.horizontal, 6)
                                            .padding(.vertical, 2)
                                            .background(Color.green.opacity(0.14), in: Capsule())
                                    }
                                    Spacer()
                                    if !v.isDirectory {
                                        Text(byteLabel(v.size))
                                            .font(.caption.monospacedDigit())
                                            .foregroundStyle(.secondary)
                                    }
                                }

                                if v.createdAtMs > 0 {
                                    Text(dateLabel(v.createdAtMs))
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                }
                                if !v.deviceName.isEmpty {
                                    Text(v.deviceName)
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                }

                                if previewSeq == v.versionSeq {
                                    if let previewImage {
                                        Image(uiImage: previewImage)
                                            .resizable()
                                            .scaledToFit()
                                            .frame(maxWidth: .infinity, maxHeight: 240)
                                            .clipShape(RoundedRectangle(cornerRadius: 8))
                                    } else if let previewText {
                                        Text(verbatim: previewText)
                                            .font(.system(.caption, design: .monospaced))
                                            .lineLimit(12)
                                            .padding(8)
                                            .frame(maxWidth: .infinity, alignment: .leading)
                                            .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 8))
                                    } else if loadingPreview {
                                        ProgressView()
                                    }
                                }

                                HStack(spacing: 12) {
                                    if v.isTextPreviewable || v.isImagePreviewable {
                                        Button(previewSeq == v.versionSeq ? "Hide Preview" : "Preview") {
                                            togglePreview(v)
                                        }
                                        .disabled(loadingPreview && previewSeq == v.versionSeq)
                                    }
                                    if !(v.isCurrentHead && subject.lifecycle == .live) {
                                        Button("Restore as Head") {
                                            restore(v)
                                        }
                                        .disabled(readOnly || restoringSeq != nil)
                                        .accessibilityIdentifier("versions.restore.\(v.versionSeq)")
                                    }
                                }
                                .font(.callout)
                                .buttonStyle(.borderless)
                            }
                            .padding(.vertical, 4)
                            .accessibilityIdentifier("versions.row.\(v.versionSeq)")
                        }
                    }
                }
            }
            .navigationTitle("Version History")
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") {
                        clearPreview()
                        dismiss()
                    }
                    .accessibilityIdentifier("versions.close")
                }
            }
            .task(id: subject.id) {
                await reloadVersions()
            }
            .onDisappear {
                clearPreview()
                versions = []
            }
            .onReceive(NotificationCenter.default.publisher(for: AppContainer.didWipe, object: container)) { _ in
                clearPreview()
                versions = []
                dismiss()
            }
        }
    }

    private func clearPreview() {
        previewTask?.cancel()
        previewTask = nil
        previewSeq = nil
        previewText = nil
        previewImage = nil
        loadingPreview = false
    }

    private func reloadVersions() async {
        loading = true
        loadErrorKey = nil
        let gen = container.vault.lockGeneration
        do {
            let list = try await browser.listNodeVersions(id: subject.id)
            guard !Task.isCancelled, gen == container.vault.lockGeneration else { return }
            versions = list
            loading = false
        } catch is CancellationError {
            return
        } catch {
            guard !Task.isCancelled, gen == container.vault.lockGeneration else { return }
            loadErrorKey = VaultMessage.key(for: error)
            loading = false
        }
    }

    private func togglePreview(_ v: VaultNodeVersion) {
        if previewSeq == v.versionSeq {
            clearPreview()
            return
        }
        previewTask?.cancel()
        loadingPreview = true
        previewSeq = v.versionSeq
        previewText = nil
        previewImage = nil
        let gen = container.vault.lockGeneration
        let targetSeq = v.versionSeq
        previewTask = Task {
            if v.isImagePreviewable {
                let cg = await browser.readVersionImagePreview(id: v.nodeID, versionSeq: targetSeq, size: v.size)
                guard !Task.isCancelled, gen == container.vault.lockGeneration, previewSeq == targetSeq else { return }
                loadingPreview = false
                if let cg {
                    previewImage = UIImage(cgImage: cg)
                } else {
                    previewSeq = nil
                    container.vault.showError(SsyncClientError.unsupportedMedia.localizationKey)
                }
            } else {
                let text = await browser.readVersionTextPreview(id: v.nodeID, versionSeq: targetSeq)
                guard !Task.isCancelled, gen == container.vault.lockGeneration, previewSeq == targetSeq else { return }
                loadingPreview = false
                if let text {
                    previewText = text
                } else {
                    previewSeq = nil
                    container.vault.showError(SsyncClientError.unsupportedMedia.localizationKey)
                }
            }
        }
    }

    private func restore(_ v: VaultNodeVersion) {
        guard !readOnly, restoringSeq == nil else { return }
        restoringSeq = v.versionSeq
        let gen = container.vault.lockGeneration
        Task {
            let restored = await browser.restoreNodeVersion(id: v.nodeID, versionSeq: v.versionSeq)
            guard gen == container.vault.lockGeneration else { return }
            restoringSeq = nil
            if restored != nil {
                clearPreview()
                dismiss()
            }
        }
    }
}
