import CryptoKit
import Darwin
import Foundation
import ImageIO
import UniformTypeIdentifiers

struct FileVersion: Codable, Equatable, Sendable {
    let identity: FileIdentity
    let size: UInt64
    private let modifiedSeconds, modifiedNanos, changedSeconds, changedNanos: Int

    var mtimeMs: Int64 { Int64(modifiedSeconds) * 1000 + Int64(modifiedNanos) / 1_000_000 }

    init(fd: Int32) throws {
        var s = stat()
        guard fstat(fd, &s) == 0, s.st_mode & S_IFMT == S_IFREG, s.st_size >= 0 else { throw SsyncClientError.io }
        identity = FileIdentity(s); size = UInt64(s.st_size)
        modifiedSeconds = s.st_mtimespec.tv_sec; modifiedNanos = s.st_mtimespec.tv_nsec
        changedSeconds = s.st_ctimespec.tv_sec; changedNanos = s.st_ctimespec.tv_nsec
    }
}

/// A cache retains no authority by itself: the last source releases its parent chain.
final class ParentAnchorCache: @unchecked Sendable {
    static let shared = ParentAnchorCache(), maxDescriptors = 64
    private final class Weak { weak var dir: AnchoredDirectory?; init(_ dir: AnchoredDirectory) { self.dir = dir } }
    private let lock = NSLock(), countLock = NSLock()
    private static let disposal = DispatchQueue(label: "ssync.upload-close", qos: .utility)
    private var anchors: [Data: Weak] = [:], used = 0
    private func reserveDescriptor() throws {
        try countLock.withLock {
            guard used < Self.maxDescriptors else { throw SsyncClientError.invalidArgument }; used += 1
        }
    }
    fileprivate func reserve(parent components: ArraySlice<String>?) throws -> AnchoredDirectory? {
        try lock.withLock {
            anchors = anchors.filter { $0.value.dir != nil }
            var parent: AnchoredDirectory?, key = Data()
            if let components {
                for part in [""] + components {
                    key.append(47); key.append(contentsOf: part.utf8)
                    if let existing = anchors[key]?.dir { parent = existing }
                    else {
                        try reserveDescriptor()
                        do {
                            let next = try parent?.child(part, dispose: dispose) ?? AnchoredDirectory.root(dispose: dispose)
                            anchors[key] = Weak(next); parent = next
                        } catch { release(); throw error }
                    }
                }
                try parent?.verify()
            }
            try reserveDescriptor(); return parent
        }
    }
    fileprivate func release() { countLock.withLock { used -= 1 } }
    fileprivate func dispose(_ fd: Int32) {
        // Keep charging the slot until close returns, even if a provider stalls there.
        Self.disposal.async { close(fd); self.release() }
    }
    var descriptorCount: Int { countLock.withLock { used } }
}

public final class PinnedUploadSource: Sendable, RedactedDiagnostics {
    private let cache: ParentAnchorCache
    fileprivate let fd: Int32
    private let parent: AnchoredDirectory?
    private let leafName: String?
    private let scope: ReadScope?
    private final class ReadScope: Sendable {
        let url: URL
        init?(_ url: URL) {
            guard url.startAccessingSecurityScopedResource() else { return nil }; self.url = url
        }
        deinit { url.stopAccessingSecurityScopedResource() }
    }
    public let displayName: String, mime: String, originalURL: URL?
    public let logicalIdentity: String?
    public let takenAtMs: Int64
    public let pixelWidth: UInt32
    public let pixelHeight: UInt32
    let version: FileVersion
    public var size: UInt64 { version.size }
    public static let maxDescriptorCount = ParentAnchorCache.maxDescriptors
    public static var activeDescriptorCount: Int { ParentAnchorCache.shared.descriptorCount }

    private init(taking fd: Int32, cache: ParentAnchorCache, parent: AnchoredDirectory?, url: URL?, leafName: String? = nil, scope: ReadScope? = nil, displayName: String, mime: String, logicalIdentity: String? = nil, takenAtMs: Int64 = 0, pixelWidth: UInt32 = 0, pixelHeight: UInt32 = 0) throws {
        let flags = fcntl(fd, F_GETFL)
        guard flags >= 0, flags & O_ACCMODE != O_WRONLY, flags & O_EVTONLY == 0 else { close(fd); throw SsyncClientError.io }
        do { version = try FileVersion(fd: fd) } catch { close(fd); throw error }
        self.scope = scope; self.cache = cache; self.leafName = leafName
        self.fd = fd; self.parent = parent; originalURL = url; self.displayName = displayName; self.mime = mime
        self.logicalIdentity = logicalIdentity
        self.takenAtMs = max(0, takenAtMs)
        self.pixelWidth = pixelWidth
        self.pixelHeight = pixelHeight
    }
    public static func openOwnedDescriptor(
        fd: Int32,
        displayName: String,
        mime: String,
        logicalIdentity: String? = nil,
        takenAtMs: Int64 = 0,
        pixelWidth: UInt32 = 0,
        pixelHeight: UInt32 = 0
    ) throws -> PinnedUploadSource {
        let cache = ParentAnchorCache.shared
        _ = try cache.reserve(parent: nil)
        do {
            let copy = fcntl(fd, F_DUPFD_CLOEXEC, 0)
            guard copy >= 0 else { throw SsyncClientError.io }
            return try Self(
                taking: copy,
                cache: cache,
                parent: nil,
                url: nil,
                displayName: displayName,
                mime: mime,
                logicalIdentity: logicalIdentity,
                takenAtMs: takenAtMs,
                pixelWidth: pixelWidth,
                pixelHeight: pixelHeight
            )
        } catch { cache.release(); throw error }
    }
    /// Computes a deterministic content-bound logical identity (`"sha256:<hex>:<size>"`) from an open descriptor
    /// in bounded 256 KiB chunks so system-delivered temporary copies (whose inode/ctime differ on re-selection)
    /// can resume durable uploads safely while still rejecting altered or swapped content.
    public static func contentLogicalIdentity(fd: Int32) throws -> String {
        let initial = try FileVersion(fd: fd)
        var hasher = SHA256()
        var buffer = [UInt8](repeating: 0, count: 256 * 1024)
        var offset: UInt64 = 0
        while offset < initial.size {
            let toRead = Int(min(UInt64(buffer.count), initial.size - offset))
            let n = buffer.withUnsafeMutableBytes { raw in
                Darwin.pread(fd, raw.baseAddress!, toRead, off_t(offset))
            }
            if n < 0 && errno == EINTR { continue }
            guard n > 0 else { throw SsyncClientError.io }
            buffer.withUnsafeBytes { raw in
                hasher.update(bufferPointer: UnsafeRawBufferPointer(start: raw.baseAddress, count: n))
            }
            offset += UInt64(n)
        }
        guard try FileVersion(fd: fd) == initial else { throw SsyncClientError.io }
        let hex = hasher.finalize().map { String(format: "%02x", $0) }.joined()
        return "sha256:\(hex):\(initial.size)"
    }
    public static func pinFile(url: URL, displayName: String, mime: String) async throws -> PinnedUploadSource {
        try await BlockingIO.transfer.run { try open(url: url, displayName: displayName, mime: mime) }
    }
    static func open(url: URL, displayName: String, mime: String, cache: ParentAnchorCache = .shared) throws -> PinnedUploadSource {
        let scope = ReadScope(url), components = try AnchoredDirectory.components(url)
        guard let name = components.last, let parent = try cache.reserve(parent: components.dropLast()) else { throw SsyncClientError.io }
        let source: PinnedUploadSource
        do {
            let opened = openat(parent.fd, name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
            guard opened >= 0 else { throw SsyncClientError.io }
            source = try Self(taking: opened, cache: cache, parent: parent, url: url, leafName: name, scope: scope, displayName: displayName, mime: mime)
        } catch { cache.release(); throw error }
        try source.verify(); return source
    }
    fileprivate func verify() throws {
        guard try FileVersion(fd: fd) == version else { throw SsyncClientError.io }
        if let parent, let leafName {
            try parent.verify()
            guard try parent.entry(leafName) == version.identity else { throw SsyncClientError.io }
        }
    }
    deinit { cache.dispose(fd) }
}

public final class FileHandleByteSource: VaultByteSource, Sendable {
    public static let chunkSize: UInt32 = 256 * 1024
    private let pin: PinnedUploadSource
    public init(pinned: PinnedUploadSource) throws { pin = pinned; try pin.verify() }
    public convenience init(url: URL) throws {
        try self.init(pinned: PinnedUploadSource.open(url: url, displayName: url.lastPathComponent, mime: ""))
    }
    public func len() throws -> UInt64 { try pin.verify(); return pin.size }
    public func read(offset: UInt64, len: UInt32) throws -> Data {
        try pin.verify()
        guard offset <= pin.size else { throw SsyncClientError.io }
        let count = Int(min(pin.size - offset, UInt64(len)))
        var data = Data(count: count)
        if count > 0 {
            try data.withUnsafeMutableBytes { buffer in
                var done = 0
                while done < count {
                    let n = pread(pin.fd, buffer.baseAddress!.advanced(by: done), count - done, off_t(offset) + off_t(done))
                    if n < 0 && errno == EINTR { continue }
                    guard n > 0 else { throw SsyncClientError.io }; done += n
                }
            }
        }
        try pin.verify(); return data
    }
}

public enum RamJPEGThumbnailer {
    public static let maxBytes = 64 * 1024
    public static func makeThumbnail(from data: Data, maxPixelSize: Int = 256,
                                     check: @escaping @Sendable () throws -> Void = {}) -> Data? {
        guard let preview = try? ViewerBudget.decode(data, maxSide: min(maxPixelSize, 256), check: check) else { return nil }
        return encode(preview.cgImage, quality: 0.6, cap: maxBytes)
    }

    /// Generates a bounded `<= 64 KiB` JPEG thumbnail in memory for Apple HEIC/HEIF/AVIF photos using ImageIO
    /// downsampling without decoding the full native bitmap or writing temporary files.
    public static func makeGalleryFormatThumbnail(from data: Data, maxPixelSize: Int = 320,
                                                  check: @escaping @Sendable () throws -> Void = {}) -> Data? {
        guard let preview = try? ViewerBudget.decodeGallery(data, maxPixelSize: min(maxPixelSize, 320), check: check) else {
            return nil
        }
        return encodeBoundedJPEG(preview.cgImage, cap: maxBytes)
    }

    public static func encodeBoundedJPEG(_ image: CGImage, cap: Int = maxBytes) -> Data? {
        for quality in [0.72, 0.58, 0.45] {
            if let encoded = encode(image, quality: quality, cap: cap), !encoded.isEmpty {
                return encoded
            }
        }
        return nil
    }

    // Fake's upload normalizer follows core's input formats and budgets, not viewer admission.
    static func normalizedUpload(_ data: Data) -> Data? {
        guard !data.isEmpty, data.count <= 4 << 20 else { return nil }
        let options: [CFString: Any] = [kCGImageSourceShouldCache: false,
            kCGImageSourceCreateThumbnailFromImageAlways: true, kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: 512]
        guard let source = CGImageSourceCreateWithData(data as CFData, options as CFDictionary),
              let type = CGImageSourceGetType(source) as String?,
              [UTType.png, .jpeg, .gif, .webP].contains(where: { $0.identifier == type }),
              type != UTType.webP.identifier || validWebP(data), CGImageSourceGetStatus(source) == .statusComplete,
              let props = CGImageSourceCopyPropertiesAtIndex(source, 0, options as CFDictionary) as? [CFString: Any],
              let w = props[kCGImagePropertyPixelWidth] as? Int, let h = props[kCGImagePropertyPixelHeight] as? Int,
              (1...8192).contains(w), (1...8192).contains(h), withinDecodedBudget(props, type: type, pixels: w*h),
              let image = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary),
              CGImageSourceGetStatusAtIndex(source, 0) == .statusComplete, max(image.width, image.height) <= 512 else { return nil }
        return encode(image, quality: 0.82, cap: 1 << 20)
    }

    // ImageIO properties approximate image's expanded decoder type (not ImageIO row stride).
    // Palette/transparency expansion, codec scratch allocation and malformed-input handling can differ.
    private static func withinDecodedBudget(_ props: [CFString: Any], type: String, pixels: Int) -> Bool {
        let gray = props[kCGImagePropertyColorModel] as? String == kCGImagePropertyColorModelGray as String
        let alpha = props[kCGImagePropertyHasAlpha] as? Bool == true
        let bytesPerPixel: Int
        switch type {
        case UTType.jpeg.identifier: bytesPerPixel = gray ? 1 : 3 // CMYK/YCCK also decode to Rgb8.
        case UTType.gif.identifier: bytesPerPixel = 4
        case UTType.webP.identifier: bytesPerPixel = alpha ? 4 : 3
        case UTType.png.identifier:
            let channels = (gray ? 1 : 3) + (alpha ? 1 : 0)
            bytesPerPixel = channels * (props[kCGImagePropertyDepth] as? Int == 16 ? 2 : 1)
        default: return false
        }
        return pixels <= (16 << 20) / bytesPerPixel
    }

    private static func validWebP(_ data: Data) -> Bool {
        data.withUnsafeBytes { (b: UnsafeRawBufferPointer) in
            func size(_ i: Int) -> Int { (i..<i+4).reversed().reduce(0) { $0 << 8 | Int(b[$1]) } }
            func chunks(_ range: Range<Int>, frame: Bool) -> Bool {
                var i = range.lowerBound
                while i < range.upperBound {
                    guard range.upperBound - i >= 8 else { return false }
                    let n = size(i+4), end = i+8+n
                    guard end + n%2 <= range.upperBound else { return false }
                    if b[i..<i+4].elementsEqual("ANMF".utf8) {
                        guard !frame, n >= 16, chunks((i+24)..<end, frame: true) else { return false }
                    }
                    i = end + n%2
                }
                return true
            }
            return b.count >= 12 && size(4) == b.count-8 && chunks(12..<b.count, frame: false)
        }
    }

    private static func encode(_ image: CGImage, quality: Double, cap: Int) -> Data? {
        let normalized = normalizeToSRGBIfNeeded(image)
        let out = NSMutableData()
        guard let dest = CGImageDestinationCreateWithData(out, UTType.jpeg.identifier as CFString, 1, nil) else { return nil }
        CGImageDestinationAddImage(dest, normalized, [kCGImageDestinationLossyCompressionQuality: quality] as CFDictionary)
        guard CGImageDestinationFinalize(dest), out.length > 0, out.length <= cap else { return nil }
        return out as Data
    }

    private static func normalizeToSRGBIfNeeded(_ image: CGImage) -> CGImage {
        let w = image.width, h = image.height
        guard w > 0, h > 0 else { return image }
        let model = image.colorSpace?.model
        let needsRedraw = model != .rgb || image.bitsPerComponent != 8
        guard needsRedraw,
              let cs = CGColorSpace(name: CGColorSpace.sRGB),
              let ctx = CGContext(
                  data: nil,
                  width: w,
                  height: h,
                  bitsPerComponent: 8,
                  bytesPerRow: w * 4,
                  space: cs,
                  bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue
              ) else {
            return image
        }
        ctx.interpolationQuality = .high
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: w, height: h))
        return ctx.makeImage() ?? image
    }
}
