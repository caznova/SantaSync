import AVFoundation
import CoreGraphics
import Foundation
import UniformTypeIdentifiers

public struct InMemoryMediaLoader: Sendable {
    public static let pdfCap = 32 << 20, textCap = 512 << 10
    private let client: any VaultClient
    private let ownerID: UUID

    @MainActor public init(vault: VaultViewModel) {
        self.init(client: vault.client, ownerID: vault.gate.ownerID)
    }
    init(client: any VaultClient, ownerID: UUID) {
        self.client = client; self.ownerID = ownerID
    }
    #if os(iOS)
    // Source compatibility only: a raw transport has no authority to select a gate.
    // Never adopt the first lease a caller happens to present.
    @available(*, deprecated, message: "Use init(vault:) to authorize media reads")
    public init(client: any VaultClient) { self.init(client: client, ownerID: UUID()) }
    #endif

    private func check(_ lease: SessionLease) throws {
        try lease.check(ownerID: ownerID)
        try Task.checkCancellation()
    }
    public func loadImage(node: VaultNode, lease: SessionLease) async throws -> Data {
        let bytes = try await load(node, cap: ViewerBudget.encodedCap, lease: lease)
        _ = try await decode(bytes, lease: lease); try check(lease); return bytes
    }
    public func loadPreviewImage(node: VaultNode, lease: SessionLease) async throws -> DecodedImagePreview {
        let preview = try await decode(load(node, cap: ViewerBudget.encodedCap, lease: lease), lease: lease); try check(lease); return preview
    }
    /// Loads and downsamples any ImageIO-supported photo (including multi-extent / HDR iPhone HEIC, AVIF, WebP, GIF,
    /// large camera JPEG/PNG) in memory without writing temporary files to disk.
    public func loadGalleryPreviewImage(node: VaultNode, lease: SessionLease, maxPixelSize: Int = 3072) async throws -> DecodedImagePreview {
        let bytes = try await load(node, cap: ViewerBudget.galleryEncodedCap, lease: lease)
        let token = VaultCancellationToken()
        let preview = try await withTaskCancellationHandler {
            try await BlockingIO.images.run {
                try ViewerBudget.decodeGallery(bytes, maxPixelSize: maxPixelSize) {
                    try check(lease)
                    if token.isCancelled() { throw CancellationError() }
                }
            }
        } onCancel: { token.cancel() }
        try check(lease); return preview
    }
    private func decode(_ bytes: Data, lease: SessionLease) async throws -> DecodedImagePreview {
        // OperationQueue workers don't inherit Task.isCancelled once the job starts.
        let token = VaultCancellationToken()
        let preview = try await withTaskCancellationHandler {
            try await BlockingIO.images.run {
                try ViewerBudget.decode(bytes) {
                    try check(lease)
                    if token.isCancelled() { throw CancellationError() }
                }
            }
        } onCancel: { token.cancel() }
        try check(lease); return preview
    }
    public func loadPDF(node: VaultNode, lease: SessionLease) async throws -> Data {
        let bytes = try await load(node, cap: Self.pdfCap, lease: lease); try check(lease); return bytes
    }
    public func loadText(node: VaultNode, lease: SessionLease) async throws -> Data {
        let bytes = try await load(node, cap: Self.textCap, lease: lease)
        guard String(data: bytes, encoding: .utf8) != nil else { throw SsyncClientError.unsupportedMedia }
        try check(lease); return bytes
    }
    private func load(_ node: VaultNode, cap: Int, lease: SessionLease) async throws -> Data {
        try check(lease)
        let reader = try await lease.call { try check(lease); return try await client.openFile(id: node.id) }
        let result = try await BlockingIO.shared.run {
            try check(lease); let size = try reader.size()
            guard size <= cap else { throw SsyncClientError.budgetExceeded }
            var bytes = Data()
            while true {
                try check(lease); let chunk = try reader.readNext(len: FileHandleByteSource.chunkSize)
                try check(lease); if chunk.isEmpty { break }; guard chunk.count <= cap-bytes.count else { throw SsyncClientError.budgetExceeded }; bytes.append(chunk)
            }
            guard bytes.count == size else { throw SsyncClientError.contentHashMismatch }; return bytes
        }; try check(lease); return result
    }
    #if os(iOS)
    // Migration shims for the app's DownloadGuard closures. A caller outside a
    // guarded operation has no capability and must never reach the native client.
    private func requiredLease() throws -> SessionLease {
        guard let lease = SessionLease.performing else { throw SsyncClientError.locked }; return lease
    }
    @available(*, deprecated, message: "Pass the original session lease explicitly")
    public func loadText(node: VaultNode) async throws -> Data {
        let lease = try requiredLease(), result = try await loadText(node: node, lease: lease)
        try check(lease); return result
    }
    @available(*, deprecated, message: "Pass the original session lease explicitly")
    public func loadPDF(node: VaultNode) async throws -> Data {
        let lease = try requiredLease(), result = try await loadPDF(node: node, lease: lease)
        try check(lease); return result
    }
    @available(*, deprecated, message: "Pass the original session lease explicitly")
    public func loadImage(node: VaultNode) async throws -> Data {
        let lease = try requiredLease(), result = try await loadImage(node: node, lease: lease)
        try check(lease); return result
    }
    @available(*, deprecated, message: "Pass the original session lease explicitly")
    public func loadPreviewImage(node: VaultNode) async throws -> DecodedImagePreview {
        let lease = try requiredLease(), result = try await loadPreviewImage(node: node, lease: lease)
        try check(lease); return result
    }
    #endif
}

/// Queue-confined interface; workers never retain the AV request or call into AVFoundation.
protocol MediaLoadingRequest: AnyObject {
    var key: ObjectIdentifier { get }
    var isTerminal: Bool { get }
    func configure(length: Int64, type: String) throws
    func range(length: UInt64) -> Range<UInt64>?
    func respond(_ bytes: Data)
    func finish(_ error: Error?)
}

extension AVAssetResourceLoadingRequest: MediaLoadingRequest {
    var key: ObjectIdentifier { ObjectIdentifier(self) }
    var isTerminal: Bool { isCancelled || isFinished }
    func configure(length: Int64, type: String) throws {
        guard let info = contentInformationRequest else { return }
        info.contentType = try InMemoryAVResourceLoader.negotiate(type, allowed: info.allowedContentTypes)
        info.contentLength = length
        info.isByteRangeAccessSupported = true
    }
    func range(length: UInt64) -> Range<UInt64>? {
        guard let data = dataRequest else { return nil }
        let start = UInt64(max(data.currentOffset, data.requestedOffset, 0))
        let end = data.requestsAllDataToEndOfResource ? length : min(length, UInt64(max(0, data.requestedOffset)) + UInt64(max(0, data.requestedLength)))
        return start..<max(start, end)
    }
    func respond(_ bytes: Data) { dataRequest?.respond(with: bytes) }
    func finish(_ error: Error?) {
        if let error { finishLoading(with: error) } else { finishLoading() }
    }
}

/// All AV objects and terminal decisions are confined to `queue`. Workers carry only a
/// request key and range; cancellation/invalidation remove the entry before finishing it.
public final class InMemoryAVResourceLoader: NSObject, AVAssetResourceLoaderDelegate, @unchecked Sendable {
    public static let scheme = "ssync-mem", chunkSize: UInt32 = 1024 * 1024
    public typealias RangeReader = @Sendable (UInt64, UInt32) async throws -> (data: Data, eof: Bool)
    public let contentLength: Int64, contentType: String
    public let queue = DispatchQueue(label: "io.acaz.ssync.ios.media-loader")
    private let intent = NSLock()
    private var revoked = false
    private let lease: SessionLease?
    private var workers: [UUID: Task<Void,Never>] = [:]
    private var read: RangeReader?
    private let deliveryQueued: (@Sendable () -> Void)?
    private func checkDelivery() throws {
        if intent.withLock({ revoked }) { throw CancellationError() }; try lease?.check()
    }
    private struct Pending {
        let request: any MediaLoadingRequest
        // ObjectIdentifier may be reused after AV cancels and releases a request.
        let token = UUID()
        var task: Task<Void, Never>?
    }
    private var pending: [ObjectIdentifier: Pending] = [:]

    init(node: VaultNode, contentLength: UInt64, contentType: String, lease: SessionLease? = nil, deliveryQueued: (@Sendable () -> Void)? = nil, read: @escaping RangeReader) {
        self.deliveryQueued = deliveryQueued; self.lease = lease; self.contentLength = Int64(clamping: contentLength); self.contentType = contentType; self.read = read
        super.init()
    }
    static func make(client: any VaultClient, node: VaultNode) async throws -> InMemoryAVResourceLoader {
        let snapshot = try await client.openSnapshot(id: node.id), size = try await BlockingIO.shared.run { try snapshot.reader.size() }
        return InMemoryAVResourceLoader(node: node, contentLength: size, contentType: contentType(for: node)) { offset, n in
            let data = try await BlockingIO.shared.run { try snapshot.reader.read(offset: offset, len: n) }; return (data, offset + UInt64(data.count) >= size)
        }
    }
    @MainActor public static func make(vault: VaultViewModel, node: VaultNode) async throws -> InMemoryAVResourceLoader {
        let lease = try vault.gate.acquire()
        let snapshot = try await DownloadGuard.run(vault: vault, lease: lease) { try await vault.client.openSnapshot(id: node.id) }
        let size = try await BlockingIO.shared.run { try lease.check(); return try snapshot.reader.size() }
        let loader = InMemoryAVResourceLoader(node: node, contentLength: size, contentType: contentType(for: node), lease: lease) { offset,n in
            let data = try await DownloadGuard.run(vault: vault, lease: lease) {
                try await BlockingIO.shared.run { try lease.check(); return try snapshot.reader.read(offset: offset,len: n) }
            }; return (data,offset + UInt64(data.count) >= size)
        }; try lease.check(); vault.observeWipe(loader) { [weak loader] in loader?.invalidate() }; return loader
    }
    public static func url(for node: VaultNode) -> URL {
        URL(string: "ssync-mem://node")!.appendingPathComponent(node.id).appendingPathExtension(node.fileExtension.isEmpty ? "bin" : node.fileExtension)
    }
    public static func contentType(for node: VaultNode) -> String {
        let ext = UTType(filenameExtension: node.fileExtension), mime = UTType(mimeType: node.mime)
        if let mime, !mime.isDynamic, mime != .data, mime != .item { return mime.identifier }; return ext?.identifier ?? UTType.data.identifier
    }
    static func negotiate(_ actual: String, allowed: [String]?) throws -> String {
        guard let allowed, !allowed.isEmpty else { return actual }; if allowed.contains(actual) { return actual }
        if let type = UTType(actual), let match = allowed.first(where: { UTType($0).map(type.conforms(to:)) == true }) { return match }; throw SsyncClientError.unsupportedMedia
    }
    func readRange(offset: UInt64, length: UInt32) async throws -> (data: Data, eof: Bool) {
        try checkDelivery()
        let remaining = UInt64(contentLength) - min(offset, UInt64(contentLength)), n = min(length,Self.chunkSize,UInt32(clamping: remaining))
        if n == 0 { return (Data(),remaining == 0) }
        guard let reader = intent.withLock({ read }) else { throw CancellationError() }
        let result = try await reader(offset,n)
        try checkDelivery()
        let count = UInt64(result.data.count)
        guard count > 0, count <= n, !result.eof || count == remaining else { throw SsyncClientError.io }
        return (result.data, count == remaining)
    }
    public func invalidate() {
        let tasks = intent.withLock {
            revoked = true; read = nil
            defer { workers.removeAll() }; return Array(workers.values)
        }
        tasks.forEach { $0.cancel() }
        queue.async { [self] in for key in Array(pending.keys) { finish(key,error: CancellationError()) } }
    }
    private func finish(_ key: ObjectIdentifier, error: Error? = nil) {
        guard let p = pending.removeValue(forKey: key) else { return }; retire(p)
        guard !p.request.isTerminal else { return }
        if let error { p.request.finish(error); return }
        do { try checkDelivery(); p.request.finish(nil) } catch { p.request.finish(error) }
    }
    public func resourceLoader(_ resourceLoader: AVAssetResourceLoader, shouldWaitForLoadingOfRequestedResource request: AVAssetResourceLoadingRequest) -> Bool {
        dispatchPrecondition(condition: .onQueue(queue))
        guard request.request.url?.scheme == Self.scheme else { return false }
        return accept(request)
    }
    func accept(_ request: any MediaLoadingRequest) -> Bool {
        dispatchPrecondition(condition: .onQueue(queue))
        guard (try? checkDelivery()) != nil else { return false }
        let key = request.key
        guard pending[key] == nil else { return false }; pending[key] = Pending(request: request)
        do {
            try request.configure(length: contentLength, type: contentType)
            guard let range = request.range(length: UInt64(contentLength)) else { finish(key); return true }
            deliver(key, offset: range.lowerBound, end: range.upperBound)
        } catch { finish(key,error: error) }; return true
    }
    private func deliver(_ key: ObjectIdentifier, offset: UInt64, end: UInt64) {
        guard offset < end else { finish(key); return }
        guard let token = pending[key]?.token else { return }
        let task = Task {
            do {
                try Task.checkCancellation(); let result = try await readRange(offset: offset,length: UInt32(clamping: end-offset))
                queue.async { [self] in
                    guard let p = pending[key], p.token == token else { return }
                    if p.request.isTerminal { finish(key); return }
                    do { try checkDelivery() } catch { finish(key,error: error); return }
                    p.request.respond(result.data); deliver(key,offset: offset + UInt64(result.data.count),end: end)
                }
                deliveryQueued?()
            } catch { queue.async { [self] in if pending[key]?.token == token { finish(key,error: error) } } }
        }
        pending[key]?.task = task
        let cancel = intent.withLock { if revoked { return true }; workers[token] = task; return false }
        if cancel { task.cancel() }
    }
    private func retire(_ p: Pending) {
        intent.withLock { workers[p.token] = nil }; p.task?.cancel()
    }
    public func resourceLoader(_ resourceLoader: AVAssetResourceLoader, didCancel request: AVAssetResourceLoadingRequest) {
        dispatchPrecondition(condition: .onQueue(queue)); if let p = pending.removeValue(forKey: ObjectIdentifier(request)) { retire(p) }
    }
}

public struct VideoUploadPoster: Sendable, Equatable {
    public let jpeg: Data
    public let width: UInt32
    public let height: UInt32
    public let durationMs: UInt64
}

/// Extracts first-frame video posters in memory via `InMemoryAVResourceLoader` + `AVAssetImageGenerator`
/// without ever writing decrypted or temporary video files to disk.
public enum InMemoryVideoPoster {
    public static func isAppleVideo(name: String, mime: String) -> Bool {
        let lowerMime = mime.lowercased()
        if lowerMime.hasPrefix("video/") { return true }
        let ext = (name as NSString).pathExtension.lowercased()
        return ["mp4", "mov", "m4v", "3gp"].contains(ext)
    }

    public static func isAppleHEIFImage(name: String, mime: String) -> Bool {
        let lowerMime = mime.lowercased()
        if ["image/heic", "image/heif", "image/avif"].contains(lowerMime) { return true }
        let ext = (name as NSString).pathExtension.lowercased()
        return ["heic", "heif", "avif"].contains(ext)
    }

    public static func isAppleRasterImage(name: String, mime: String) -> Bool {
        let lowerMime = mime.lowercased()
        if lowerMime.hasPrefix("image/") { return true }
        let ext = (name as NSString).pathExtension.lowercased()
        return ["jpg", "jpeg", "png", "webp", "gif", "bmp", "tif", "tiff", "dng", "heic", "heif", "avif"].contains(ext)
    }

    public static func extractUploadPoster(
        from source: any VaultByteSource,
        displayName: String,
        mime: String,
        size: UInt64,
        check: @escaping @Sendable () throws -> Void = {}
    ) async -> VideoUploadPoster? {
        guard size > 0 else { return nil }
        let safeName = displayName.isEmpty ? "video.mp4" : displayName
        let dummy = VaultNode(
            id: "upload-\(UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased())",
            parentID: VaultNode.rootID,
            name: safeName,
            displayName: safeName,
            kind: .file,
            size: size,
            mime: mime
        )
        let loader = InMemoryAVResourceLoader(
            node: dummy,
            contentLength: size,
            contentType: InMemoryAVResourceLoader.contentType(for: dummy)
        ) { offset, len in
            let bytes = try await BlockingIO.transfer.run {
                try check()
                return try source.read(offset: offset, len: len)
            }
            return (bytes, offset + UInt64(bytes.count) >= size)
        }
        defer { loader.invalidate() }

        let asset = AVURLAsset(
            url: InMemoryAVResourceLoader.url(for: dummy),
            options: [AVURLAssetPreferPreciseDurationAndTimingKey: false]
        )
        asset.resourceLoader.setDelegate(loader, queue: loader.queue)

        var durationMs: UInt64 = 0
        if let duration = try? await asset.load(.duration),
           duration.isNumeric,
           duration.seconds.isFinite,
           duration.seconds > 0 {
            durationMs = UInt64((duration.seconds * 1000.0).rounded())
        }

        var videoW: UInt32 = 0
        var videoH: UInt32 = 0
        if let tracks = try? await asset.loadTracks(withMediaType: .video),
           let track = tracks.first,
           let natural = try? await track.load(.naturalSize),
           let transform = try? await track.load(.preferredTransform) {
            let rect = CGRect(origin: .zero, size: natural).applying(transform)
            videoW = UInt32(max(0, Int(abs(rect.width).rounded())))
            videoH = UInt32(max(0, Int(abs(rect.height).rounded())))
        }

        guard let cgImage = await firstFrame(of: asset, maxPixelSize: 320),
              (try? check()) != nil,
              let jpeg = RamJPEGThumbnailer.encodeBoundedJPEG(cgImage, cap: RamJPEGThumbnailer.maxBytes) else {
            return nil
        }
        if videoW == 0 || videoH == 0 {
            videoW = UInt32(cgImage.width)
            videoH = UInt32(cgImage.height)
        }
        return VideoUploadPoster(jpeg: jpeg, width: videoW, height: videoH, durationMs: durationMs)
    }

    @MainActor
    public static func extractVaultPoster(
        vault: VaultViewModel,
        node: VaultNode,
        lease: SessionLease,
        maxPixelSize: Int = 480
    ) async throws -> CGImage {
        try lease.check()
        let loader = try await InMemoryAVResourceLoader.make(vault: vault, node: node)
        defer { loader.invalidate() }
        let asset = AVURLAsset(
            url: InMemoryAVResourceLoader.url(for: node),
            options: [AVURLAssetPreferPreciseDurationAndTimingKey: false]
        )
        asset.resourceLoader.setDelegate(loader, queue: loader.queue)
        guard let cgImage = await firstFrame(of: asset, maxPixelSize: maxPixelSize) else {
            throw SsyncClientError.unsupportedMedia
        }
        try lease.check()
        return cgImage
    }

    private static func firstFrame(of asset: AVURLAsset, maxPixelSize: Int) async -> CGImage? {
        let generator = AVAssetImageGenerator(asset: asset)
        generator.appliesPreferredTrackTransform = true
        generator.maximumSize = CGSize(width: maxPixelSize, height: maxPixelSize)
        generator.requestedTimeToleranceBefore = .zero
        generator.requestedTimeToleranceAfter = .positiveInfinity
        if let first = try? await generator.image(at: .zero).image {
            return first
        }
        generator.requestedTimeToleranceBefore = .positiveInfinity
        return try? await generator.image(at: CMTime(seconds: 0.1, preferredTimescale: 600)).image
    }
}

public final class TransientShareExporter: @unchecked Sendable {
    private let owner: StagingCoordinator, client: any VaultClient
    private let boundToVault: Bool
    @MainActor private var jobs: [UUID: VaultCancellationToken] = [:]
    private weak var vault: VaultViewModel?
    private var availabilityObserver: (any NSObjectProtocol)?
    deinit { if let availabilityObserver { NotificationCenter.default.removeObserver(availabilityObserver) } }
    init(paths: VaultStoragePaths, client: any VaultClient) { boundToVault = false; owner = paths.staging; self.client = client }
    @MainActor public init(paths: VaultStoragePaths, vault: VaultViewModel) {
        boundToVault = true; owner = paths.staging; client = vault.client; self.vault = vault
        vault.setStagingCleanupReceipt { [self] in await awaitCleanupReceipt() }
        vault.observeWipe(self) { [weak self] in
            guard let self else { return }
            owner.revoke()
            Task { await self.retryCleanup() }
        }
        availabilityObserver = NotificationCenter.default.addObserver(forName: AutoLockNotifications.protectedDataAvailable, object: nil, queue: nil) { [weak self] _ in
            Task { await self?.retryCleanup() }
        }
    }
    @MainActor public func cancelStage(jobId: UUID) { jobs[jobId]?.cancel() }
    @MainActor public func stage(node: VaultNode, jobId: UUID = UUID()) async throws -> URL {
        let vault = self.vault
        guard !boundToVault || vault != nil else { throw SsyncClientError.locked }
        let lease = try vault?.gate.acquire(), token = VaultCancellationToken()
        guard jobs[jobId] == nil else { throw CancellationError() }
        jobs[jobId] = token; defer { jobs[jobId] = nil }
        var staged: URL?
        do {
            let url = try await withTaskCancellationHandler {
                if let vault, let lease {
                    return try await DownloadGuard.run(vault: vault, lease: lease) {
                        let url = try await stageFile(node, lease: lease, token: token); staged = url; return url
                    }
                }
                let url = try await stageFile(node, lease: nil, token: token); staged = url; return url
            } onCancel: { token.cancel() }
            try lease?.check(); try Task.checkCancellation()
            guard !token.isCancelled() else { throw CancellationError() }; return url
        } catch {
            if let staged { _ = await deleteOnCompletion(staged) }; throw error
        }
    }
    private func stageFile(_ node: VaultNode, lease: SessionLease?, token: VaultCancellationToken) async throws -> URL {
        @Sendable func check() throws {
            try lease?.check(); if token.isCancelled() { throw CancellationError() }
        }
        let name = try NameValidator.exportLeaf(node.name), ticket = try await BlockingIO.shared.run { [owner] in try owner.ticket() }
        try check(); let reader = try await client.openFile(id: node.id)
        let staged = try await BlockingIO.shared.run { [owner] in
            try check(); let size = try reader.size(), leaf = try owner.begin(name,ticket: ticket)
            let url = leaf.parent.url.appendingPathComponent(name)
            let cleanup = token.onCancel { [self] in
                Task { await self.deleteOnCompletion(url) }
            }
            defer { token.removeHandler(cleanup) }
            do {
                var done: UInt64 = 0
                while true {
                    try check(); let chunk = try reader.readNext(len: FileHandleByteSource.chunkSize)
                    try check(); _ = try owner.finish(leaf,ticket: ticket); if chunk.isEmpty { break }
                    try leaf.handle.write(contentsOf: chunk); done += UInt64(chunk.count)
                }
                guard done == size else { throw SsyncClientError.contentHashMismatch }
                try leaf.handle.synchronize() // Keep the fd pinned for the eventual unlink receipt.
                return try owner.finish(leaf,ticket: ticket)
            } catch { try owner.delete(url); throw error }
        }
        do { try check(); return staged } catch { _ = await deleteOnCompletion(staged); throw error }
    }
    @discardableResult public func deleteOnCompletion(_ url: URL) async -> Result<Void, Error> {
        await cleanup { [owner] in try owner.delete(url) }
    }
    @MainActor @discardableResult func retryCleanup(requireEmpty: Bool = false) async -> Result<Void, Error> {
        await cleanup { [owner] in try owner.retryCleanup(requireEmpty: requireEmpty) }
    }
    public func awaitCleanupReceipt() async -> Bool {
        if case .success = await retryCleanup(requireEmpty: true) { return true }; return false
    }
    @MainActor @discardableResult public func sweepAll() async -> Result<Void, Error> {
        owner.revoke()
        return await retryCleanup()
    }
    private func cleanup(_ body: @escaping @Sendable () throws -> Void) async -> Result<Void, Error> {
        do { try await BlockingIO.cleanup.run(evenIfCancelled: true, body); return .success(()) }
        catch {
            await MainActor.run { vault?.showError("Could not remove a shared copy. Cleanup will be retried.") }
            return .failure(error)
        }
    }
}
