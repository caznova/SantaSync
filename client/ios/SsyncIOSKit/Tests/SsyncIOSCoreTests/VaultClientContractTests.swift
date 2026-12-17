import Foundation
import ImageIO
import zlib
import Testing
import func SsyncBindings.blake3Digest
@testable import SsyncIOSCore

/// An 8-bit CMYK JPEG expands to 14.4 MB of Rgb8, not 19.2 MB of Cmyk8.
private func compressedCMYKJPEG() throws -> Data {
    let w = 2400, h = 2000
    let provider = try #require(CGDataProvider(data: Data(repeating: 32, count: w*h*4) as CFData))
    let image = try #require(CGImage(width: w, height: h, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: w*4,
                                     space: CGColorSpaceCreateDeviceCMYK(), bitmapInfo: [], provider: provider,
                                     decode: nil, shouldInterpolate: false, intent: .defaultIntent))
    let data = NSMutableData()
    let dest = try #require(CGImageDestinationCreateWithData(data, "public.jpeg" as CFString, 1, nil))
    CGImageDestinationAddImage(dest, image, nil)
    try #require(CGImageDestinationFinalize(dest) && data.length <= 4 << 20)
    let src = try #require(CGImageSourceCreateWithData(data, nil))
    let props = try #require(CGImageSourceCopyPropertiesAtIndex(src, 0, nil) as? [CFString: Any])
    try #require(props[kCGImagePropertyColorModel] as? String == kCGImagePropertyColorModelCMYK as String)
    try #require(props[kCGImagePropertyDepth] as? Int == 8)
    return data as Data
}

/// Write IHDR explicitly: an image encoder may silently reduce constant RGBA16 pixels to 8 bits.
private func compressedRGBA16() throws -> Data {
    let w = 2048, h = 1536, rows = [UInt8](repeating: 0, count: (1 + w * 8) * h)
    var size = compressBound(UInt(rows.count)), compressed = [UInt8](repeating: 0, count: Int(size))
    let status = compress2(&compressed, &size, rows, UInt(rows.count), Z_BEST_SPEED)
    try #require(status == Z_OK && size < 4 << 20)
    func u32(_ n: Int) -> Data { withUnsafeBytes(of: UInt32(n).bigEndian) { Data($0) } }
    func chunk(_ name: String, _ payload: Data) -> Data {
        let bytes = Data(name.utf8) + payload
        let crc = bytes.withUnsafeBytes { crc32(0, $0.bindMemory(to: UInt8.self).baseAddress, UInt32(bytes.count)) }
        return u32(payload.count) + bytes + u32(Int(crc))
    }
    return Data([137, 80, 78, 71, 13, 10, 26, 10]) + chunk("IHDR", u32(w) + u32(h) + Data([16, 6, 0, 0, 0]))
        + chunk("IDAT", Data(compressed.prefix(Int(size)))) + chunk("IEND", Data())
}

/// Run unchanged against the default fake and the Rust-backed loopback fixture. Use
/// a dedicated parent: neither fixture's seed tree nor the device's locale defines order.
func checkClientContract(_ client: any VaultClient, password: String) async throws {
    let parent = try await client.createFolder(parentId: VaultNode.rootID, name: "contract").id
    for name in ["cafe", "caf\u{e9}", #"left\right"#, "Z"] {
        let node = try await client.createFolder(parentId: parent, name: name)
        let exact = try await client.lookupExactChildren(parentId: parent, name: name)
        #expect(exact.map(\.id) == [node.id])
    }
    var fileIDs: [String] = []
    for name in ["z-file", "A-file"] {
        let request = UploadRequest(parentID: parent, name: name, size: 2)
        let result = try await client.uploadStream(request: request, source: DataByteSource(data: Data([42, 43])), progress: nil, cancel: VaultCancellationToken())
        fileIDs.append(result.node.id)
    }
    let byName = try await client.listChildren(parentId: parent, sort: .name, descending: true, offset: 0, limit: 10)
    #expect(byName.map(\.name) == [#"left\right"#, "caf\u{e9}", "cafe", "Z", "z-file", "A-file"])
    for sort in [SortKey.size, .takenAt, .mtime] {
        let rows = try await client.listChildren(parentId: parent, sort: sort, descending: true, offset: 0, limit: 10)
        #expect(rows.map(\.kind) == [.dir, .dir, .dir, .dir, .file, .file])
    }
    let old = try await client.openFile(id: fileIDs[0]); #expect(try old.readNext(len: 1) == Data([42]))
    let before = try await client.openSnapshot(id: fileIDs[0])
    let replacement = Data([1, 2, 3]), thumb = try TestImages.png(width: 4)
    for name in ["absent", "z-file"] {
        let request = UploadRequest(parentID: parent, name: name, size: 3, conflictPolicy: .cancelAll)
        let prior = try await client.listChildren(parentId: parent, sort: .name, descending: true, offset: 0, limit: 10)
        let head = try await client.serverStats().logHead
        await #expect(throws: SsyncClientError.cancelled) {
            try await client.uploadStream(request: request, source: DataByteSource(data: replacement), progress: nil, cancel: VaultCancellationToken())
        }
        #expect(try await client.serverStats().logHead == head)
        #expect(try await client.listChildren(parentId: parent, sort: .name, descending: true, offset: 0, limit: 10) == prior)
    }
    let edit = UploadRequest(parentID: parent, name: "z-file", mime: "image/jpeg", size: 3, mtimeMs: 12345, width: 4, height: 5, thumb: thumb, conflictPolicy: .overwrite, expectedOverwriteTarget: .init(nodeID: fileIDs[0], sequence: before.sequence))
    let updated = try await client.uploadStream(request: edit, source: DataByteSource(data: replacement), progress: nil, cancel: VaultCancellationToken())
    #expect(updated.node.id == fileIDs[0]); #expect(updated.node.size == 3); #expect(updated.node.mtimeMs == 12345)
    #expect(updated.node.hasThumb); #expect(updated.node.width == 4); #expect(updated.node.height == 5)
    // Core normalizes even caller-supplied thumbnails to metadata-free JPEGs.
    let preview = try #require(try await client.thumbnail(id: fileIDs[0]))
    let imageSource = try #require(CGImageSourceCreateWithData(preview as CFData, nil))
    #expect(CGImageSourceGetType(imageSource) as String? == "public.jpeg")
    let image = try #require(CGImageSourceCreateImageAtIndex(imageSource, 0, nil))
    #expect(image.width == 4); #expect(image.height == 1)
    #expect(try before.reader.readNext(len: 2) == Data([42, 43]))
    let source = try await client.nodeSource(id: fileIDs[0]); #expect(source.seq > before.sequence)
    #expect(source.contentHash.count == 32); #expect(source.contentHash == blake3Digest(data: replacement))
    await #expect(throws: SsyncClientError.conflict) {
        try await client.uploadStream(request: edit, source: DataByteSource(data: replacement), progress: nil, cancel: VaultCancellationToken())
    }
    var invalid = edit; invalid.expectedOverwriteTarget = .init(nodeID: source.id, sequence: source.seq); invalid.thumbnailPolicy = .provided(Data([0, 1, 2]))
    let unthumbed = try await client.uploadStream(request: invalid, source: DataByteSource(data: replacement), progress: nil, cancel: VaultCancellationToken())
    #expect(unthumbed.node.id == fileIDs[0]); #expect(!unthumbed.node.hasThumb); #expect(try await client.thumbnail(id: fileIDs[0]) == nil)
    let reviewedID = fileIDs[0], other = try #require(try await client.lookupExactChildren(parentId: parent, name: "cafe").first)
    for move in [false, true] {
        let seq = try await client.nodeSource(id: reviewedID).seq
        var stale = edit; stale.expectedOverwriteTarget = .init(nodeID: reviewedID, sequence: seq)
        if move {
            _ = try await client.moveNodes(ids: [reviewedID], destParentId: other.id)
            _ = try await client.moveNodes(ids: [reviewedID], destParentId: parent)
        } else {
            _ = try await client.renameNode(id: reviewedID, newName: "away")
            _ = try await client.renameNode(id: reviewedID, newName: "z-file")
        }
        let current = try await client.nodeSource(id: reviewedID).seq
        #expect(current > seq); #expect(try await client.openSnapshot(id: reviewedID).sequence == current)
        await #expect(throws: SsyncClientError.conflict) {
            try await client.uploadStream(request: stale, source: DataByteSource(data: replacement), progress: nil, cancel: VaultCancellationToken())
        }
    }
    let gif = try #require(Data(base64Encoded: "R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="))
    for (name, data, policy, expected) in [
        ("heic", try TestImages.photo("photo.heic"), UploadThumbnailPolicy.auto, false),
        ("rgba16", try compressedRGBA16(), .auto, false), ("cmyk", try compressedCMYKJPEG(), .auto, true),
        ("gif", gif, .auto, true), ("no-preview", thumb, .none, false),
        ("invalid-provided", thumb, .provided(Data([0])), false)
    ] {
        let req = UploadRequest(parentID: parent, name: name, size: UInt64(data.count), thumbnailPolicy: policy)
        let node = try await client.uploadStream(request: req, source: DataByteSource(data: data), progress: nil, cancel: VaultCancellationToken()).node
        #expect(node.hasThumb == expected)
        let bytes = try await client.thumbnail(id: node.id)
        if expected {
            let jpeg = try #require(bytes)
            let src = try #require(CGImageSourceCreateWithData(jpeg as CFData, nil))
            #expect(CGImageSourceGetType(src) as String? == "public.jpeg"); #expect(CGImageSourceCreateImageAtIndex(src, 0, nil) != nil)
        } else { #expect(bytes == nil) }
    }
    try await client.lock(); try await client.unlockWithPassword(password: password)
    #expect(await client.state() == .unlocked)
    #expect(throws: SsyncClientError.locked) { try old.readNext(len: 1) }
    #expect(throws: SsyncClientError.locked) { try old.read(offset: 0, len: 1) }
    #expect(throws: SsyncClientError.locked) { try old.size() }
    let fresh = try await client.openFile(id: fileIDs[0]); #expect(try fresh.readNext(len: 3) == replacement)
}

func checkExportConfinement(paths: VaultStoragePaths) throws {
    for root in [paths.dataDir, paths.cacheDir, paths.shareStagingDir, paths.exportStagingDir, paths.metadataAnchor.url] {
        #expect(throws: SsyncClientError.destinationInsideVault) {
            try ExportDirectory(root: root, excluding: [], workspace: paths.exportWorkspace)
        }
    }
    let tmp = try TempDirectory(), link = tmp.url.appendingPathComponent("redirect")
    try FileManager.default.createSymbolicLink(at: link, withDestinationURL: paths.shareStagingDir)
    #expect(throws: (any Error).self) { try ExportDirectory(root: link, excluding: [], workspace: paths.exportWorkspace) }
}

@Suite struct VaultClientContractTests {
    @Test func fakeExportConfinement() async throws {
        let tmp = try TempDirectory(), paths = try tmp.paths()
        try checkExportConfinement(paths: paths)
    }
    @Test func fakeNamesListingAndReaderRevocation() async throws {
        try await checkClientContract(unlockedFake(), password: "test-password")
    }
}
