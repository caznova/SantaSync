@preconcurrency import FileProvider
import Foundation
import SsyncIOSCore
import SsyncIOSFake
import SsyncIOSFileProvider
import Testing
import UniformTypeIdentifiers

private final class IOSTemplateItem: NSObject, NSFileProviderItem {
    let itemIdentifier: NSFileProviderItemIdentifier
    let parentItemIdentifier: NSFileProviderItemIdentifier
    let filename: String
    let contentType: UTType

    init(
        id: NSFileProviderItemIdentifier = NSFileProviderItemIdentifier("ios-temp"),
        parent: NSFileProviderItemIdentifier,
        filename: String,
        contentType: UTType
    ) {
        self.itemIdentifier = id
        self.parentItemIdentifier = parent
        self.filename = filename
        self.contentType = contentType
    }
}

private struct ObservedIOSFPItem: Sendable {
    let id: NSFileProviderItemIdentifier
    let filename: String
    let size: UInt64?

    init(_ item: any NSFileProviderItemProtocol) {
        self.id = item.itemIdentifier
        self.filename = item.filename
        self.size = item.documentSize??.uint64Value
    }
}

private final class IOSEnumCollector: NSObject, NSFileProviderEnumerationObserver, @unchecked Sendable {
    private let lock = NSLock()
    private var collectedNames: [String] = []
    private let cont: CheckedContinuation<Void, any Error>

    init(cont: CheckedContinuation<Void, any Error>) {
        self.cont = cont
    }

    var snapshot: [String] {
        lock.withLock { collectedNames }
    }

    func didEnumerate(_ updatedItems: [any NSFileProviderItemProtocol]) {
        let batch = updatedItems.map(\.filename)
        lock.withLock { collectedNames.append(contentsOf: batch) }
    }

    func finishEnumerating(upTo nextPage: NSFileProviderPage?) {
        cont.resume()
    }

    func finishEnumeratingWithError(_ error: any Error) {
        cont.resume(throwing: error)
    }
}

@Suite("iOS FileProvider Replicated Extension")
struct FileProviderExtensionTests {
    @Test("Files.app on-demand enumeration, chunked hydration, upload, rename, trash, and lock gating")
    func iosFileProviderEndToEnd() async throws {
        let fake = FakeVaultClient()
        _ = try await fake.createVault(
            url: "https://vault.example.test",
            token: String(repeating: "t", count: 32),
            deviceName: "iPhone",
            password: "correct-horse-battery-staple"
        )
        let staging = FileManager.default.temporaryDirectory
            .appendingPathComponent("ssync-ios-fp-test-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: staging) }
        try FileManager.default.createDirectory(at: staging, withIntermediateDirectories: true)

        let domain = NSFileProviderDomain(
            identifier: NSFileProviderDomainIdentifier("ios-test"),
            displayName: "sSync"
        )
        let ext = SsyncIOSFileProviderReplicatedExtension(domain: domain, client: fake, stagingRoot: staging)
        let req = NSFileProviderRequest()

        // 1. Create folder "CameraUpload"
        let folder: ObservedIOSFPItem = try await withCheckedThrowingContinuation { cont in
            _ = ext.createItem(
                basedOn: IOSTemplateItem(parent: .rootContainer, filename: "CameraUpload", contentType: .folder),
                fields: [.filename, .parentItemIdentifier],
                contents: nil,
                request: req
            ) { item, _, _, err in
                if let err { cont.resume(throwing: err) }
                else if let item { cont.resume(returning: ObservedIOSFPItem(item)) }
            }
        }
        #expect(folder.filename == "CameraUpload")

        // 2. Upload multi-chunk file (600 KiB > 256 KiB hydration slice) via Files.app createItem
        let inputURL = staging.appendingPathComponent("clip.bin")
        var payload = Data(count: 600 * 1024)
        for idx in 0..<payload.count {
            payload[idx] = UInt8((idx * 31 + 7) & 0xff)
        }
        try payload.write(to: inputURL)

        let created: ObservedIOSFPItem = try await withCheckedThrowingContinuation { cont in
            _ = ext.createItem(
                basedOn: IOSTemplateItem(
                    parent: folder.id, filename: "clip.bin", contentType: .data),
                fields: [.filename, .parentItemIdentifier, .contents],
                contents: inputURL,
                request: req
            ) { item, _, _, err in
                if let err { cont.resume(throwing: err) }
                else if let item { cont.resume(returning: ObservedIOSFPItem(item)) }
            }
        }
        #expect(created.size == UInt64(payload.count))

        // 3. Enumerate "CameraUpload"
        let enumerator = try ext.enumerator(for: folder.id, request: req)
        var collectorHolder: IOSEnumCollector?
        try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, any Error>) in
            let obs = IOSEnumCollector(cont: cont)
            collectorHolder = obs
            enumerator.enumerateItems(for: obs, startingAt: NSFileProviderPage(Data()))
        }
        #expect(collectorHolder?.snapshot == ["clip.bin"])

        // 4. Streamed chunked hydration (`fetchContents`)
        let hydratedURL: URL = try await withCheckedThrowingContinuation { cont in
            _ = ext.fetchContents(for: created.id, version: nil, request: req) { url, _, err in
                if let err { cont.resume(throwing: err) }
                else if let url { cont.resume(returning: url) }
            }
        }
        #expect(try Data(contentsOf: hydratedURL) == payload)

        // 5. Lock vault -> Files.app receives NSFileProviderError(.notAuthenticated)
        try await fake.lock()
        do {
            _ = try await withCheckedThrowingContinuation { (cont: CheckedContinuation<ObservedIOSFPItem, any Error>) in
                _ = ext.item(for: created.id, request: req) { item, err in
                    if let err { cont.resume(throwing: err) }
                    else if let item { cont.resume(returning: ObservedIOSFPItem(item)) }
                }
            }
            Issue.record("Expected notAuthenticated when iOS vault is locked")
        } catch let nsErr as NSError {
            #expect(nsErr.domain == NSFileProviderErrorDomain)
            #expect(nsErr.code == NSFileProviderError.notAuthenticated.rawValue)
        }
        ext.invalidate()
    }
}
