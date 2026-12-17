import Foundation
import ImageIO
import zlib
import Testing
@testable import SsyncIOSCore

// Flat color fixtures: 2400 x 1800 PPM -> cjpeg (-optimize / -progressive), PNG -> sips HEIC.
enum TestImages {
    static func u32(_ value: Int) -> Data {
        var n = UInt32(value).bigEndian; return withUnsafeBytes(of: &n) { Data($0) }
    }
    static func chunk(_ name: String, _ body: Data) -> Data {
        let bytes = Data(name.utf8) + body
        let crc = bytes.withUnsafeBytes { crc32(0,$0.bindMemory(to: UInt8.self).baseAddress,uInt($0.count)) }
        return u32(body.count) + bytes + u32(Int(crc))
    }
    static func adam7Header(width: Int, height: Int, depth: UInt8) -> Data {
        Data([137,80,78,71,13,10,26,10]) + chunk("IHDR",u32(width) + u32(height) + Data([depth,6,0,0,1]))
    }
    static func photo(_ name: String) throws -> Data {
        let url = try #require(Bundle.module.url(forResource: name, withExtension: nil, subdirectory: "MediaFixtures"))
        return try Data(contentsOf: url)
    }

    static func bitmap(_ width: Int, height: Int = 1) throws -> CGImage {
        let ctx = try #require(CGContext(data: nil, width: width, height: height, bitsPerComponent: 8,
            bytesPerRow: width * 4, space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue))
        return try #require(ctx.makeImage())
    }

    static func png(width: Int) throws -> Data {
        let data = NSMutableData()
        let dst = try #require(CGImageDestinationCreateWithData(data, "public.png" as CFString, 1, nil))
        CGImageDestinationAddImage(dst, try bitmap(width), nil)
        try #require(CGImageDestinationFinalize(dst))
        return data as Data
    }
}

// The raw-client contract suite on macOS deliberately opens the transport without a
// view model. Its no-argument conveniences live only in the test target.
@MainActor private let rawTestGate: VaultSessionGate = {
    let gate = VaultSessionGate(); gate.open(); return gate
}()
@MainActor func unmanagedLeaseForTesting() throws -> SessionLease {
    try rawTestGate.acquire()
}
#if os(macOS)
extension InMemoryMediaLoader {
    func loadText(node: VaultNode) async throws -> Data { try await loadText(node: node, lease: unmanagedLeaseForTesting()) }
    func loadImage(node: VaultNode) async throws -> Data { try await loadImage(node: node, lease: unmanagedLeaseForTesting()) }
}
#endif
