import Foundation
import func SsyncBindings.blake3Digest

@_spi(FakeTesting) public func ssyncBlake3Digest(_ data: Data) -> Data {
    SsyncBindings.blake3Digest(data: data)
}

// Keep the fake on the same cancellation and bounded I/O paths as the real client,
// without exposing the task-local setter, worker queues, or borrowed secret buffer.
@_spi(FakeTesting) public enum VaultTestSupport {
    public static func checkLease() throws { try SessionLease.performing?.check() }

    public static func secret(_ value: String) -> SecretBytes { SecretBytes.utf8(value) }

    public static func matches(_ key: SecretBytes, expected: Data) throws -> Bool {
        try key.withData { $0 == expected }
    }

    public static func readBytes(_ body: @escaping @Sendable () throws -> Data) async throws -> Data {
        try await BlockingIO.shared.run(body)
    }

    public static func normalizeThumbnail(_ data: Data) async throws -> Data? {
        try await BlockingIO.images.run { RamJPEGThumbnailer.normalizedUpload(data) }
    }
}
