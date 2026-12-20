import AVFoundation
import CoreGraphics
import Foundation
import ImageIO
import SsyncMacCore
import UniformTypeIdentifiers

/// Streams a vault file to AVFoundation straight from memory.
///
/// The asset URL uses the private `ssync-mem://` scheme, so AVFoundation asks this delegate for every byte
/// range it needs; each range is fulfilled with `read_file_range` RPC chunks. Nothing is written to disk:
/// decrypted bytes only ever live in the buffers handed to `AVAssetResourceLoadingDataRequest.respond(with:)`.
///
/// All touches of `AVAssetResourceLoadingRequest` (`contentInformationRequest`, `respond(with:)`,
/// `finishLoading(...)`) are strictly confined to `queue` so rapid trackpad scroll cancellation and
/// `didCancel` / `invalidate()` can never race worker deliveries on concurrent threads.
final class InMemoryVaultResourceLoader: NSObject, AVAssetResourceLoaderDelegate, @unchecked Sendable {
    static let scheme = "ssync-mem"
    /// Bytes per RPC. Small enough to keep seeks responsive and NDJSON lines short.
    static let chunkSize: UInt32 = 1024 * 1024

    typealias RangeReader = @Sendable (_ offset: UInt64, _ length: UInt32) async throws -> FileRangeResult

    private struct Pending {
        let request: AVAssetResourceLoadingRequest
        let token = UUID()
        var task: Task<Void, Never>?
    }

    let contentLength: Int64
    let contentType: String
    let requestChunkSize: UInt32
    let queue = DispatchQueue(label: "io.acaz.ssync.mac.media-loader")
    private let lock = NSLock()
    private var read: RangeReader?
    private var workers: [UUID: Task<Void, Never>] = [:]
    private var invalidated = false
    /// Confined exclusively to `queue`.
    private var pending: [ObjectIdentifier: Pending] = [:]

    init(node: VaultNode, chunkSize: UInt32 = InMemoryVaultResourceLoader.chunkSize, read: @escaping RangeReader) {
        contentLength = Int64(clamping: node.size)
        contentType = Self.uti(for: node)
        requestChunkSize = max(64 * 1024, chunkSize)
        self.read = read
        super.init()
    }

    /// `ssync-mem://node/<id>.<ext>`: the extension helps AVFoundation pick a demuxer.
    static func url(for node: VaultNode) -> URL {
        let ext = node.fileExtension.isEmpty ? "bin" : node.fileExtension
        return URL(string: "\(scheme)://node/\(node.id).\(ext)") ?? URL(fileURLWithPath: "/dev/null")
    }

    static func uti(for node: VaultNode) -> String {
        if !node.mime.isEmpty, let t = UTType(mimeType: node.mime) { return t.identifier }
        if let t = UTType(filenameExtension: node.fileExtension) { return t.identifier }
        return node.isAudio ? UTType.audio.identifier : UTType.movie.identifier
    }

    private func checkActive() throws -> RangeReader {
        try lock.withLock {
            if invalidated { throw CancellationError() }
            guard let read else { throw CancellationError() }
            return read
        }
    }

    /// Cancels every pending read and refuses new ones (called when the viewer closes, row scrolls away, or vault locks).
    func invalidate() {
        let activeWorkers: [Task<Void, Never>] = lock.withLock {
            invalidated = true
            read = nil
            let all = Array(workers.values)
            workers.removeAll()
            return all
        }
        for t in activeWorkers { t.cancel() }
        queue.async { [self] in
            for key in Array(pending.keys) {
                finishOnQueue(key, error: CancellationError())
            }
        }
    }

    // MARK: AVAssetResourceLoaderDelegate (always invoked on `queue`)

    func resourceLoader(
        _ resourceLoader: AVAssetResourceLoader,
        shouldWaitForLoadingOfRequestedResource loadingRequest: AVAssetResourceLoadingRequest
    ) -> Bool {
        dispatchPrecondition(condition: .onQueue(queue))
        guard loadingRequest.request.url?.scheme == Self.scheme else { return false }
        guard (try? checkActive()) != nil else { return false }

        if let info = loadingRequest.contentInformationRequest {
            info.contentType = contentType
            info.contentLength = contentLength
            info.isByteRangeAccessSupported = true
        }
        guard let dataRequest = loadingRequest.dataRequest else {
            if !loadingRequest.isCancelled && !loadingRequest.isFinished {
                loadingRequest.finishLoading()
            }
            return true
        }

        let key = ObjectIdentifier(loadingRequest)
        guard pending[key] == nil else { return false }
        let entry = Pending(request: loadingRequest)
        pending[key] = entry

        let start = UInt64(max(0, dataRequest.currentOffset != 0 ? dataRequest.currentOffset : dataRequest.requestedOffset))
        let end: UInt64 =
            dataRequest.requestsAllDataToEndOfResource
            ? UInt64(max(0, contentLength))
            : min(
                UInt64(max(0, contentLength)),
                UInt64(max(0, dataRequest.requestedOffset)) + UInt64(max(0, dataRequest.requestedLength))
            )
        deliverOnQueue(key: key, token: entry.token, offset: start, end: end)
        return true
    }

    func resourceLoader(
        _ resourceLoader: AVAssetResourceLoader,
        didCancel loadingRequest: AVAssetResourceLoadingRequest
    ) {
        dispatchPrecondition(condition: .onQueue(queue))
        if let removed = pending.removeValue(forKey: ObjectIdentifier(loadingRequest)) {
            retire(removed)
        }
    }

    private func deliverOnQueue(key: ObjectIdentifier, token: UUID, offset: UInt64, end: UInt64) {
        dispatchPrecondition(condition: .onQueue(queue))
        guard offset < end else {
            finishOnQueue(key, error: nil)
            return
        }
        guard pending[key]?.token == token else { return }
        let chunkCap = requestChunkSize
        let task = Task { [weak self] in
            guard let self else { return }
            do {
                try Task.checkCancellation()
                let reader = try self.checkActive()
                let length = UInt32(min(UInt64(chunkCap), end - offset))
                let r = try await reader(offset, length)
                try Task.checkCancellation()
                _ = try self.checkActive()
                let bytes = r.data
                let eof = r.eof
                self.queue.async { [weak self] in
                    guard let self, let current = self.pending[key], current.token == token else { return }
                    if current.request.isCancelled || current.request.isFinished {
                        self.finishOnQueue(key, error: nil)
                        return
                    }
                    if !bytes.isEmpty {
                        current.request.dataRequest?.respond(with: bytes)
                    }
                    let nextOffset = offset + UInt64(bytes.count)
                    if bytes.isEmpty || eof || nextOffset >= end {
                        self.finishOnQueue(key, error: nil)
                    } else {
                        self.deliverOnQueue(key: key, token: token, offset: nextOffset, end: end)
                    }
                }
            } catch {
                self.queue.async { [weak self] in
                    guard let self, self.pending[key]?.token == token else { return }
                    self.finishOnQueue(key, error: error)
                }
            }
        }
        pending[key]?.task = task
        let shouldCancel = lock.withLock { () -> Bool in
            if invalidated { return true }
            workers[token] = task
            return false
        }
        if shouldCancel {
            task.cancel()
            finishOnQueue(key, error: CancellationError())
        }
    }

    private func finishOnQueue(_ key: ObjectIdentifier, error: Error?) {
        dispatchPrecondition(condition: .onQueue(queue))
        guard let removed = pending.removeValue(forKey: key) else { return }
        retire(removed)
        guard !removed.request.isCancelled && !removed.request.isFinished else { return }
        if let error {
            removed.request.finishLoading(with: error)
        } else if (try? checkActive()) != nil {
            removed.request.finishLoading()
        } else {
            removed.request.finishLoading(with: CancellationError())
        }
    }

    private func retire(_ entry: Pending) {
        lock.withLock { _ = workers.removeValue(forKey: entry.token) }
        entry.task?.cancel()
    }
}

/// Extracts first-frame JPEG posters (and fallback thumbnails for unthumbed images <= 32 MiB) on-the-fly in memory
/// so decrypted media bytes never touch disk, and caches posters inside `VaultBrowserViewModel` (wiped on lock).
@MainActor
final class InMemoryVideoPosterExtractor {
    static let shared = InMemoryVideoPosterExtractor()

    private static let maxConcurrency = 2
    private static let posterChunkSize: UInt32 = 256 * 1024
    private static let fallbackImageMaxBytes: UInt64 = 32 * 1024 * 1024
    private static let fallbackReadChunk: UInt32 = 1024 * 1024

    private var inFlight: Set<String> = []
    private var failed: Set<String> = []
    private var trackedGeneration: UInt64 = 0
    private var activeCount = 0
    private var waiters: [(id: UUID, continuation: CheckedContinuation<Bool, Never>)] = []

    func loadIfNeeded(for node: VaultNode, browser: VaultBrowserViewModel) async {
        let canFallbackImage = node.isImage && node.size <= Self.fallbackImageMaxBytes
        guard browser.isUnlocked,
            node.isVideo || canFallbackImage,
            !node.hasThumb,
            node.size > 0,
            browser.thumbnail(for: node) == nil
        else { return }

        let gen = browser.currentGeneration
        if gen != trackedGeneration {
            trackedGeneration = gen
            failed.removeAll()
        }
        let key = "\(gen):\(node.id):\(node.mtimeMs):\(node.size)"
        guard !inFlight.contains(key), !failed.contains(key) else { return }

        inFlight.insert(key)
        defer { inFlight.remove(key) }

        guard await acquireSlot() else { return }
        defer { releaseSlot() }

        guard !Task.isCancelled,
            browser.isUnlocked,
            browser.currentGeneration == gen,
            browser.thumbnail(for: node) == nil
        else { return }

        if node.isVideo {
            await extractVideoPoster(for: node, key: key, gen: gen, browser: browser)
        } else {
            await extractImageThumbnail(for: node, key: key, gen: gen, browser: browser)
        }
    }

    private func extractVideoPoster(
        for node: VaultNode, key: String, gen: UInt64, browser: VaultBrowserViewModel
    ) async {
        let nodeID = node.id
        let loader = InMemoryVaultResourceLoader(node: node, chunkSize: Self.posterChunkSize) { offset, length in
            try await browser.readFileRange(id: nodeID, offset: offset, length: length)
        }
        defer { loader.invalidate() }

        let asset = AVURLAsset(
            url: InMemoryVaultResourceLoader.url(for: node),
            options: [AVURLAssetPreferPreciseDurationAndTimingKey: false]
        )
        asset.resourceLoader.setDelegate(loader, queue: loader.queue)

        let generator = AVAssetImageGenerator(asset: asset)
        generator.appliesPreferredTrackTransform = true
        generator.maximumSize = CGSize(width: 480, height: 480)
        generator.requestedTimeToleranceBefore = .zero
        generator.requestedTimeToleranceAfter = .positiveInfinity

        let cgImage: CGImage?
        if let first = try? await generator.image(at: .zero).image {
            cgImage = first
        } else if !Task.isCancelled {
            generator.requestedTimeToleranceBefore = .positiveInfinity
            cgImage = try? await generator.image(at: CMTime(seconds: 0.1, preferredTimescale: 600)).image
        } else {
            cgImage = nil
        }

        guard !Task.isCancelled, browser.isUnlocked, browser.currentGeneration == gen else { return }
        guard let cgImage, let jpeg = Self.encodeJPEG(cgImage, quality: 0.78) else {
            failed.insert(key)
            return
        }
        browser.cacheGeneratedThumbnail(jpeg, for: node, expectedGeneration: gen)
    }

    private func extractImageThumbnail(
        for node: VaultNode, key: String, gen: UInt64, browser: VaultBrowserViewModel
    ) async {
        do {
            var data = Data()
            data.reserveCapacity(Int(clamping: min(node.size, Self.fallbackImageMaxBytes)))
            var offset: UInt64 = 0
            var total = node.size
            while offset < total && offset < Self.fallbackImageMaxBytes {
                try Task.checkCancellation()
                guard browser.isUnlocked, browser.currentGeneration == gen else { return }
                let len = UInt32(min(UInt64(Self.fallbackReadChunk), total - offset))
                let r = try await browser.readFileRange(id: node.id, offset: offset, length: len)
                if r.size > 0 { total = r.size }
                if total > Self.fallbackImageMaxBytes {
                    failed.insert(key)
                    return
                }
                data.append(r.data)
                offset += UInt64(r.data.count)
                if r.eof || r.data.isEmpty { break }
            }
            guard !Task.isCancelled, browser.isUnlocked, browser.currentGeneration == gen else { return }
            guard let cgImage = Self.downsampleImage(data, maxPixelSize: 320),
                let jpeg = Self.encodeJPEG(cgImage, quality: 0.78)
            else {
                failed.insert(key)
                return
            }
            browser.cacheGeneratedThumbnail(jpeg, for: node, expectedGeneration: gen)
        } catch is CancellationError {
        } catch {
            if !Task.isCancelled, browser.isUnlocked, browser.currentGeneration == gen {
                failed.insert(key)
            }
        }
    }

    private func acquireSlot() async -> Bool {
        guard !Task.isCancelled else { return false }
        if activeCount < Self.maxConcurrency {
            activeCount += 1
            return true
        }
        let id = UUID()
        return await withTaskCancellationHandler {
            await withCheckedContinuation { (cont: CheckedContinuation<Bool, Never>) in
                if Task.isCancelled {
                    cont.resume(returning: false)
                } else {
                    waiters.append((id: id, continuation: cont))
                }
            }
        } onCancel: {
            Task { @MainActor [weak self] in
                self?.cancelWaiter(id: id)
            }
        }
    }

    private func cancelWaiter(id: UUID) {
        if let idx = waiters.firstIndex(where: { $0.id == id }) {
            let entry = waiters.remove(at: idx)
            entry.continuation.resume(returning: false)
        }
    }

    private func releaseSlot() {
        if !waiters.isEmpty {
            let next = waiters.removeFirst()
            next.continuation.resume(returning: true)
        } else {
            activeCount = max(0, activeCount - 1)
        }
    }

    func clear() {
        failed.removeAll()
    }

    private nonisolated static func downsampleImage(_ data: Data, maxPixelSize: Int) -> CGImage? {
        guard !data.isEmpty else { return nil }
        let srcOpts: [CFString: Any] = [
            kCGImageSourceShouldCache: false,
            kCGImageSourceShouldCacheImmediately: false,
        ]
        guard let src = CGImageSourceCreateWithData(data as CFData, srcOpts as CFDictionary),
            CGImageSourceGetCount(src) > 0
        else { return nil }
        let thumbOpts: [CFString: Any] = [
            kCGImageSourceShouldCache: false,
            kCGImageSourceShouldCacheImmediately: false,
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: maxPixelSize,
        ]
        guard let img = CGImageSourceCreateThumbnailAtIndex(src, 0, thumbOpts as CFDictionary) else {
            return nil
        }
        return normalizeToSRGB(img)
    }

    private nonisolated static func normalizeToSRGB(_ image: CGImage) -> CGImage {
        let w = image.width
        let h = image.height
        guard w > 0, h > 0 else { return image }
        guard image.colorSpace?.model != .rgb || image.bitsPerComponent != 8,
            let cs = CGColorSpace(name: CGColorSpace.sRGB),
            let ctx = CGContext(
                data: nil,
                width: w,
                height: h,
                bitsPerComponent: 8,
                bytesPerRow: w * 4,
                space: cs,
                bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue
            )
        else { return image }
        ctx.interpolationQuality = .high
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: w, height: h))
        return ctx.makeImage() ?? image
    }

    private nonisolated static func encodeJPEG(_ image: CGImage, quality: Double) -> Data? {
        let normalized = normalizeToSRGB(image)
        let out = NSMutableData()
        guard
            let dest = CGImageDestinationCreateWithData(
                out as CFMutableData,
                UTType.jpeg.identifier as CFString,
                1,
                nil
            )
        else { return nil }
        let props: [CFString: Any] = [
            kCGImageDestinationLossyCompressionQuality: quality
        ]
        CGImageDestinationAddImage(dest, normalized, props as CFDictionary)
        guard CGImageDestinationFinalize(dest), out.length > 0 else { return nil }
        return out as Data
    }
}
