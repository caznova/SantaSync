import AVFoundation
import Foundation
import Testing
@testable import SsyncIOSCore
@testable import SsyncIOSFake

/// Models the Rust reader contract: content-hash failure is delivered on the last sequential
/// chunk, not by read(offset:len:). Tests fail if a whole-file consumer ever uses ranged reads.
final class CheckedTestReader: VaultByteReader, @unchecked Sendable {
    let data: Data, length: UInt64, corrupt: Bool
    private let lock = NSLock()
    private var cursor = 0
    private var sequentialCalls = 0
    var reads: Int { lock.withLock { sequentialCalls } }
    private let beforeRead: @Sendable (Int) -> Void, atEOF: @Sendable () -> Void
    init(data: Data, length: UInt64? = nil, corrupt: Bool = false,
         atEOF: @escaping @Sendable () -> Void = {}, beforeRead: @escaping @Sendable (Int) -> Void = { _ in }) {
        self.data = data; self.length = length ?? UInt64(data.count); self.corrupt = corrupt
        self.beforeRead = beforeRead; self.atEOF = atEOF
    }
    func size() throws -> UInt64 { length }
    func read(offset: UInt64, len: UInt32) throws -> Data { throw SsyncClientError.internalError }
    func readNext(len: UInt32) throws -> Data {
        try lock.withLock {
            sequentialCalls += 1; beforeRead(sequentialCalls)
            if cursor == data.count { atEOF() }
            let end = min(data.count, cursor + min(Int(len), 5000))
            if corrupt && end == data.count { throw SsyncClientError.corrupt }
            defer { cursor = end }; return data.subdata(in: cursor..<end)
        }
    }
}
final class ReaderClient: FakeVaultClient, @unchecked Sendable {
    let reader: CheckedTestReader
    init(_ reader: CheckedTestReader) { self.reader = reader; super.init(seedSamples: false) }
    let opens = TestValue(0)
    override func openFile(id: String) async throws -> any VaultByteReader {
        opens.update { $0 += 1 }; return reader
    }
}
private final class ThumbnailClient: FakeVaultClient, @unchecked Sendable {
    let bytes = TestValue(Data())
    override func thumbnail(id: String) async throws -> Data? { bytes.value }
}
private final class PendingShare: FakeVaultClient, @unchecked Sendable {
    let gate = TestGate()
    override func openFile(id: String) async throws -> any VaultByteReader {
        let reader = try await super.openFile(id: id); await gate.enter(); return reader
    }
}

/// AVFoundation doesn't vend constructible loading requests. Exercise the same queue-confined
/// acceptance and delivery path with observable terminals; the asset test uses the real delegate.
private final class RequestProbe: MediaLoadingRequest, @unchecked Sendable {
    let requested: Range<UInt64>, allowed: [String]?, queue: DispatchQueue
    let finished = TestSignal()
    var bytes = Data(), terminalCount = 0, error: Error?, negotiated: String?
    init(_ requested: Range<UInt64>, _ loader: InMemoryAVResourceLoader, allowed: [String]? = nil) {
        self.requested = requested; self.allowed = allowed; queue = loader.queue
    }
    var key: ObjectIdentifier { ObjectIdentifier(self) }
    var isTerminal: Bool { terminalCount != 0 }
    func configure(length: Int64, type: String) throws {
        dispatchPrecondition(condition: .onQueue(queue)); negotiated = try InMemoryAVResourceLoader.negotiate(type, allowed: allowed)
    }
    func range(length: UInt64) -> Range<UInt64>? { requested }
    func respond(_ bytes: Data) { dispatchPrecondition(condition: .onQueue(queue)); self.bytes.append(bytes) }
    func finish(_ error: Error?) {
        dispatchPrecondition(condition: .onQueue(queue)); self.error = error; terminalCount += 1; finished.signal()
    }
}

#if os(macOS)
// Only the raw-transport contract suite has no VaultViewModel. Keep this overload
// and its gate in the test target, not in the production authorization path.
extension InMemoryMediaLoader {
    @MainActor init(client: RealVaultClient) throws {
        self.init(client: client, ownerID: try unmanagedLeaseForTesting().ownerID)
    }
}
#endif

@Suite struct InMemoryMediaLoaderTests {
    private let png = Data(base64Encoded: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC")!
    private func node(_ name: String) -> VaultNode {
        VaultNode(id: "file", parentID: VaultNode.rootID, name: name, displayName: name, kind: .file)
    }
    private func preview(_ kind: String, reader: CheckedTestReader) async throws -> Data {
        let lease = try await unmanagedLeaseForTesting(), loader = InMemoryMediaLoader(client: ReaderClient(reader), ownerID: lease.ownerID)
        switch kind {
        case "image": return try await loader.loadImage(node: node("image.png"), lease: lease)
        case "pdf": return try await loader.loadPDF(node: node("test.pdf"), lease: lease)
        default: return try await loader.loadText(node: node("test.txt"), lease: lease)
        }
    }
    @Test(arguments: ["image", "pdf", "text"]) func wholeFileConsumersVerifyThroughEOF(_ kind: String) async throws {
        let bytes = kind == "image" ? png : Data(repeating: 65, count: 40_000)
        let reader = CheckedTestReader(data: bytes); #expect(try await preview(kind, reader: reader) == bytes)
        #expect(reader.reads >= 2)
        let corrupt = CheckedTestReader(data: bytes, corrupt: true)
        await #expect(throws: SsyncClientError.corrupt) { try await preview(kind, reader: corrupt) }
    }
    @MainActor @Test(arguments: ["image", "pdf", "text"]) func finalPreviewReadCannotCrossSessions(_ kind: String) async throws {
        let eof = TestSignal(), release = DispatchSemaphore(value: 0), timedOut = TestValue(false)
        let reader = CheckedTestReader(data: kind == "image" ? png : Data("private".utf8)) {
            eof.signal(); if release.wait(timeout: .now() + 5) == .timedOut { timedOut.update { $0 = true } }
        }
        let fake = ReaderClient(reader), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let lease = try vault.gate.acquire(), loader = InMemoryMediaLoader(vault: vault), item = node(kind == "image" ? "image.png" : "test.\(kind)")
        let load = Task.detached {
            #expect(SessionLease.performing == nil)
            switch kind {
                case "image": return try await loader.loadImage(node: item, lease: lease)
                case "pdf": return try await loader.loadPDF(node: item, lease: lease)
                default: return try await loader.loadText(node: item, lease: lease)
            }
        }
        await eof.wait(); vault.lock(); await vault.waitForClose(); #expect(await vault.unlockWithPassword("p"))
        release.signal(); await #expect(throws: SsyncClientError.locked) { try await load.value }; #expect(!timedOut.value)
    }

    @MainActor @Test func liveForeignLeaseCannotOpenReader() async throws {
        let reader = CheckedTestReader(data: Data([65])), settings = TestSettings()
        let client = ReaderClient(reader), vault = VaultViewModel(client: client, preferences: settings.prefs), foreign = VaultSessionGate()
        vault.gate.open(); foreign.open()
        let loader = InMemoryMediaLoader(vault: vault), lease = try foreign.acquire()
        await #expect(throws: SsyncClientError.locked) { try await loader.loadText(node: node("foreign.txt"), lease: lease) }
        #expect(client.opens.value == 0)
        #expect(try await loader.loadText(node: node("local.txt"), lease: vault.gate.acquire()) == Data([65]))
    }

    @MainActor @Test func loaderAndLeaseDoNotKeepOwnerAlive() async throws {
        let reader = CheckedTestReader(data: Data([65])), settings = TestSettings()
        let client = ReaderClient(reader)
        var vault: VaultViewModel? = VaultViewModel(client: client, preferences: settings.prefs)
        vault!.gate.open()
        let loader = InMemoryMediaLoader(vault: vault!), lease = try vault!.gate.acquire()
        weak let gate = vault!.gate
        #expect(lease.isValid); vault = nil
        #expect(gate == nil); #expect(!lease.isValid)
        await #expect(throws: SsyncClientError.locked) { try await loader.loadText(node: node("retired.txt"), lease: lease) }
        #expect(client.opens.value == 0)
    }

    @Test func budgetsRejectBeforeFirstReadAndRejectTruncation() async throws {
        for (kind, limit) in [("image", 8 << 20), ("pdf", 32 << 20), ("text", 512 << 10)] {
            let reader = CheckedTestReader(data: Data(), length: UInt64(limit + 1))
            await #expect(throws: SsyncClientError.self) { try await preview(kind, reader: reader) }
            #expect(reader.reads == 0)
        }
        let truncated = CheckedTestReader(data: Data("abc".utf8), length: 4)
        await #expect(throws: SsyncClientError.contentHashMismatch) { try await preview("text", reader: truncated) }
        await #expect(throws: SsyncClientError.self) { try await preview("text", reader: CheckedTestReader(data: Data([0xff]))) }
        await #expect(throws: SsyncClientError.self) { try await preview("image", reader: CheckedTestReader(data: Data("not a png".utf8))) }
    }
    @Test(arguments: ["photo.jpg", "progressive.jpg", "photo.heic"]) func largeStaticPhotoIsDownsampled(_ file: String) async throws {
        let bytes = try TestImages.photo(file), profile = try ImageAdmission(bytes)
        let cost = file == "progressive.jpg" ? 32 : file == "photo.heic" ? 24 : 16
        #expect(profile.width == 2400); #expect(profile.height == 1800); #expect(profile.cost == cost)
        #expect(ViewerBudget.estimatedDecodedBytes(encodedLen: bytes.count, width: 2400, height: 1800, costPerPixel: cost) > ViewerBudget.decodeCeiling)
        let lease = try await unmanagedLeaseForTesting(), loader = InMemoryMediaLoader(client: ReaderClient(CheckedTestReader(data: bytes)), ownerID: lease.ownerID)
        // No properties of the importer-supplied node participate in admission.
        let misleading = VaultNode(id: "file", parentID: "root", name: "small.png", displayName: "small.png", kind: .file, mime: "image/png", width: 1, height: 1)
        let result = try await loader.loadPreviewImage(node: misleading, lease: lease)
        #expect(result.wasDownsampled); #expect(result.cgImage.width < profile.width)
        #expect(ViewerBudget.estimatedDecodedBytes(encodedLen: bytes.count, width: result.cgImage.width, height: result.cgImage.height, costPerPixel: cost) < ViewerBudget.decodeCeiling)
    }

    @MainActor @Test func browsingAdmitsOnlyBoundedStaticThumbnails() async throws {
        let fake = ThumbnailClient(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        try #require(await vault.createVault(url: "https://test", token: "t", deviceName: "d", password: "p"))
        let browser = VaultBrowserViewModel(vault: vault), item = try await fake.getNode(id: "sample-photo1")
        var crc = png; crc[crc.count - 1] ^= 1
        for bad in [crc, Data(repeating: 42, count: ViewerBudget.thumbnailCap + 1), try TestImages.png(width: 1025), Data("GIF89a".utf8)] {
            fake.bytes.update { $0 = bad }; await browser.loadThumbnail(for: item)
            #expect(browser.thumbnail(for: item.id) == nil); #expect(browser.thumbnailCacheBytes == 0)
        }
        let valid = try TestImages.png(width: 1024); fake.bytes.update { $0 = valid }
        await browser.loadThumbnail(for: item); #expect(browser.thumbnail(for: item.id)?.width == 1024)
    }

    @Test func incompleteCorruptOrAnimatedImagesFailBeforeDecode() throws {
        var badCRC = png; badCRC[badCRC.count - 13] ^= 1
        let jpeg = try TestImages.photo("progressive.jpg"), heic = try TestImages.photo("photo.heic")
        var sequence = heic; sequence.replaceSubrange(8..<12, with: "msf1".utf8)
        var compatibleSequence = heic; compatibleSequence.replaceSubrange(16..<20, with: "hevc".utf8)
        let animatedWebP = Data("RIFF".utf8) + Data([18,0,0,0]) + Data("WEBPANIM".utf8) + Data([6,0,0,0,0,0,0,0,0,0])
        let gif = Data(base64Encoded: "R0lGODlhAQABAIAAAAAAAP///yH5BAAAAAAALAAAAAABAAEAAAIBRAA7")!
        let apng = Data(base64Encoded: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAACGFjVEwAAAACAAAAAPONk3AAAAAMSURBVHicY/jPwAAAAwEBAMn+ku8AAAAASUVORK5CYII=")!
        var multi = heic
        let infe = try #require(multi.range(of: Data("infe".utf8)))
        multi[infe.upperBound + 3] = 0 // Expose a second image item in this static grid.
        var anmf = animatedWebP; anmf.replaceSubrange(12..<16, with: "ANMF".utf8)
        var avif = heic; avif.replaceSubrange(8..<12, with: "avif".utf8)
        for bytes in [apng, badCRC, Data(png.dropLast()), Data(jpeg.dropLast(2)), sequence, compatibleSequence, multi, animatedWebP, anmf, gif, avif] {
            #expect(throws: SsyncClientError.unsupportedMedia) { try ImageAdmission(bytes) }
        }
    }

    @Test(arguments: [UInt8(8), 16]) func adam7RejectedAtIHDR(_ depth: UInt8) {
        // No IDAT needed: budgetExceeded (rather than an incomplete-file error)
        // proves that the decision was made before inflating even one scanline.
        let header = TestImages.adam7Header(width: 8192,height: 7680,depth: depth)
        #expect(throws: SsyncClientError.budgetExceeded) { try ImageAdmission(header) }
        #expect(throws: SsyncClientError.budgetExceeded) { try ViewerBudget.decode(header) }
    }
    @Test func incompleteBaselineScan() throws {
        let jpeg = try TestImages.photo("photo.jpg"), sos = try #require(jpeg.range(of: Data([255,218]))).upperBound
        let start = sos+Int(jpeg[sos])*256+Int(jpeg[sos+1]), end = jpeg.count-2
        for length in [0,(end-start)/2,end-start-1] {
            let partial = jpeg.prefix(start+length) + jpeg.suffix(2)
            #expect(throws: SsyncClientError.unsupportedMedia) { try ImageAdmission(partial) }
            #expect(throws: SsyncClientError.unsupportedMedia) { try ViewerBudget.decode(partial) }
        }
    }
    @Test func gridBudgetIncludesHiddenItems() throws {
        let heic = try TestImages.photo("photo.heic")
        // Under this limit the visible grid + output + fixed overhead fits, but
        // its twenty hidden 512x512 coded pictures cannot fit alongside it.
        #expect(throws: SsyncClientError.budgetExceeded) { try ImageAdmission(heic, workingSetLimit: 32 << 20) }
        #expect(try ImageAdmission(heic).maxPixelSize > 0)
    }
    // Reuse the fixture's real 512x512 HEVC configuration. The synthetic slice bodies
    // exercise only preflight framing; they are deliberately never passed to ImageIO.
    private func heif(pictures: Int, slices: Int, alias: Bool = false, metadata: (String, Data)? = nil) throws -> Data {
        func u16(_ n: Int) -> Data { Data([UInt8(n >> 8), UInt8(truncatingIfNeeded: n)]) }
        func box(_ type: String, _ payload: Data) -> Data { TestImages.u32(8 + payload.count) + Data(type.utf8) + payload }
        let u32 = TestImages.u32, zero = u32(0), ftyp = box("ftyp", Data("heic".utf8) + zero)
        let template = try TestImages.photo("photo.heic"), tag = try #require(template.range(of: Data("hvcC".utf8)))
        let configLength = template[tag.lowerBound-4..<tag.lowerBound].reduce(0) { $0 * 256 + Int($1) }
        let config = template.subdata(in: tag.lowerBound-4..<tag.lowerBound-4+configLength)
        var picture = Data()
        for i in 0..<slices { picture += u32(3) + Data([38, 1, i == 0 ? 128 : 0]) }
        let count = pictures + (metadata == nil ? 0 : 1)
        var payload = Data(), locations = zero + Data([0x44,0]) + u16(count), items = zero + u16(count)
        var associations = zero + u32(pictures)
        for index in 0..<count {
            let coded = index < pictures, id = u16(index+1), kind = coded ? "hvc1" : metadata!.0
            let bytes = coded ? picture : metadata!.1
            let shared = coded && alias && index != 0, offset = ftyp.count + 8 + (shared ? 0 : payload.count)
            if !shared { payload += bytes }
            locations += id + u16(0) + u16(1) + u32(offset) + u32(bytes.count)
            items += box("infe", Data([2,0,0,index == 0 ? 0 : 1]) + id + u16(0) + Data(kind.utf8) + Data([0]))
            if coded { associations += id + Data([2,1,2]) }
        }
        let properties = box("ipco", box("ispe", zero + u32(512) + u32(512)) + config) + box("ipma", associations)
        let header = zero + box("pitm", zero + u16(1)) + box("iinf", items) + box("iloc", locations)
        return ftyp + box("mdat", payload) + box("meta", header + box("iprp", properties))
    }

    @Test func aliasedHEIFRejectsWithoutWalkingSlices() throws {
        let control = try heif(pictures: 20, slices: 200)
        #expect(try ImageAdmission(control).width == 512)
        func pollsBeforeRejection(slices: Int) throws -> Int {
            let bytes = try heif(pictures: 20, slices: slices, alias: true), polls = TestValue(0)
            #expect(throws: SsyncClientError.unsupportedMedia) {
                try ImageAdmission.admit(bytes) { polls.update { $0 += 1 } }
            }
            return polls.value
        }
        let one = try pollsBeforeRejection(slices: 1), many = try pollsBeforeRejection(slices: 400)
        #expect(one == many); #expect(many < 64)
    }

    @Test func heifNALBudgetIsCumulative() throws {
        // Both items fit individually; the extra NAL exceeds the shared 4096
        // limit (including the VPS/SPS/PPS) on the second picture.
        #expect(try ImageAdmission(heif(pictures: 2, slices: 2046)).width == 512)
        let tooMany = try heif(pictures: 2, slices: 2047)
        #expect(throws: SsyncClientError.budgetExceeded) { try ImageAdmission(tooMany) }
    }

    @Test(arguments: ["Exif", "mime"]) func oversizedHEIFMetadataIsRejected(_ kind: String) throws {
        let bytes = try heif(pictures: 1, slices: 1, metadata: (kind, Data(repeating: 0, count: (512 << 10) + 1)))
        #expect(throws: SsyncClientError.budgetExceeded) { try ImageAdmission(bytes) }
    }

    @Test func heifValidatesExifBodyAndRejectsMimeEvenBelowByteCap() throws {
        // Zero HEIF offset, little-endian TIFF, empty IFD at 8 and no next IFD.
        let good = Data([0,0,0,0, 0x49,0x49,42,0, 8,0,0,0, 0,0, 0,0,0,0])
        let control = try heif(pictures: 1, slices: 1, metadata: ("Exif", good))
        #expect(try ImageAdmission.admit(control).width == 512)
        var badOffset = good; badOffset[8] = 0xff
        for (kind, body) in [("Exif", badOffset), ("mime", Data("<xmp/>".utf8))] {
            let bytes = try heif(pictures: 1, slices: 1, metadata: (kind, body))
            #expect(throws: SsyncClientError.unsupportedMedia) { try ImageAdmission.admit(bytes) }
        }
    }

    @MainActor @Test func revokedPermitInterruptsPictureWalk() async throws {
        // One minimal picture measures the fixed box/item work. The following
        // file differs only by the number of slices within that same picture.
        let minimal = try heif(pictures: 1, slices: 1), baseline = TestValue(0)
        _ = try ImageAdmission.admit(minimal) { baseline.update { $0 += 1 } }
        let bytes = try heif(pictures: 1, slices: 4000), polls = TestValue(0), stop = baseline.value + 4
        let gate = VaultSessionGate(), entered = TestSignal(), release = DispatchSemaphore(value: 0)
        gate.open(); let lease = try gate.acquire()
        let parse = Task.detached {
            defer { entered.signal() }
            return try SessionLease.$performing.withValue(lease) {
                try ViewerBudget.decode(bytes) {
                    polls.update { $0 += 1 }
                    if polls.value == stop {
                        entered.signal(); guard release.wait(timeout: .now()+5) == .success else { throw SsyncClientError.io }
                    }
                }
            }
        }
        await entered.wait(); gate.close(); release.signal()
        await #expect(throws: SsyncClientError.locked) { try await parse.value }
        #expect(polls.value == stop)
    }

    @Test func thumbnailHelperTakesAlreadyReadBytes() throws {
        let thumbnail = try #require(ViewerBudget.makeBoundedJPEGThumbnail(from: TestImages.png(width: 32), maxPixelSize: 16))
        let profile = try ImageAdmission(thumbnail)
        #expect(profile.type == "public.jpeg"); #expect(profile.width == 16)
    }

    @Test func rejectsInvalidPNGMetadata() {
        let good = TestImages.chunk("sRGB",Data([0])); var bad = good; bad[bad.count-1] ^= 1
        for metadata in [bad,good+good,TestImages.chunk("iCCP",Data(repeating: 0,count: 512 << 10))] {
            let bytes = png.prefix(33) + metadata + png.dropFirst(33)
            #expect(throws: SsyncClientError.unsupportedMedia) { try ImageAdmission(bytes) }
        }
    }

    @Test func simpleWebPProfilesDecode() throws {
        for encoded in ["UklGRjIAAABXRUJQVlA4ICYAAABwAQCdASoDAAIAAgA0JZACdAFAAAD+5Qr/Wr3X+rSaQa70nIAAAA==", "UklGRh4AAABXRUJQVlA4TBEAAAAvAkAAAAdQuAIWqP+BiOh/AAA="] {
            let bytes = try #require(Data(base64Encoded: encoded)), profile = try ImageAdmission(bytes)
            #expect(profile.cost == 32); #expect(profile.width == 3); #expect(profile.height == 2)
            #expect(try ViewerBudget.decode(bytes).cgImage.width == 3)
        }
    }

    @MainActor @Test func playbackUsesOneSnapshotAndInvalidatesOnLock() async throws {
        let fake = try await unlockedFake(), settings = TestSettings(), vault = VaultViewModel(client: fake, preferences: settings.prefs)
        let item = node("movie.mp4"), bytes = Data((0..<80).map(UInt8.init)); fake.insertNode(item, content: bytes)
        #expect(await vault.unlockWithPassword("test-password"))
        let loader = try await InMemoryAVResourceLoader.make(vault: vault, node: item)
        #expect(InMemoryAVResourceLoader.url(for: item).scheme == "ssync-mem"); #expect(loader.contentLength == 80)
        fake.insertNode(item, content: Data(repeating: 0xab, count: 80))
        let tail = try await loader.readRange(offset: 70, length: 20), head = try await loader.readRange(offset: 3, length: 5)
        #expect(tail.data == bytes.suffix(10)); #expect(tail.eof); #expect(head.data == bytes.subdata(in: 3..<8)); #expect(!head.eof)
        vault.lock(); await #expect(throws: CancellationError.self) { try await loader.readRange(offset: 0, length: 10) }
    }
    @Test func concurrentSeeksAndInformationNegotiation() async throws {
        let firstRead = TestGate(), item = node("movie.mp4")
        let type = InMemoryAVResourceLoader.contentType(for: item)
        #expect(type == "public.mpeg-4")
        let loader = InMemoryAVResourceLoader(node: item, contentLength: 80, contentType: type) { offset, n in
            if offset == 0 { await firstRead.enter() }
            return (Data((offset..<offset + UInt64(n)).map(UInt8.init)), offset + UInt64(n) == 80)
        }
        let head = RequestProbe(0..<5, loader, allowed: ["public.movie"]), tail = RequestProbe(76..<80, loader)
        let mismatch = RequestProbe(0..<1, loader, allowed: ["public.png"])
        loader.queue.sync { #expect(loader.accept(head)) }
        await firstRead.waitForEntry()
        loader.queue.sync { #expect(loader.accept(tail)); #expect(loader.accept(mismatch)) }
        await tail.finished.wait(); await firstRead.release(); await head.finished.wait()
        loader.queue.sync {
            #expect(head.negotiated == "public.movie"); #expect(head.bytes == Data(0..<5)); #expect(head.error == nil)
            #expect(tail.bytes == Data(76..<80)); #expect(tail.error == nil)
            #expect(mismatch.error as? SsyncClientError == .unsupportedMedia); #expect(mismatch.bytes.isEmpty)
            for request in [head, tail, mismatch] { #expect(request.terminalCount == 1) }
        }
    }

    @Test func invalidateAcceptedRequestsBeforeWorkerCanRead() {
        let calls = TestValue(0), loader = InMemoryAVResourceLoader(node: node("movie.mp4"), contentLength: 8, contentType: "public.movie") { _, _ in
            calls.update { $0 += 1 }; return (Data(), true)
        }
        let request = RequestProbe(0..<8, loader)
        loader.queue.sync {
            #expect(loader.accept(request)); loader.invalidate(); loader.invalidate()
        }
        loader.queue.sync {
            #expect(request.error is CancellationError); #expect(request.terminalCount == 1); #expect(request.bytes.isEmpty)
            #expect(!loader.accept(RequestProbe(0..<1, loader)))
        }
        #expect(calls.value <= 1) // A worker admitted before invalidation may already be in read().
    }

    @Test func invalidateFinishesBlockedRequestWithoutWaitingForRead() async {
        let gate = TestGate(), loader = InMemoryAVResourceLoader(node: node("v.mp4"), contentLength: 4, contentType: "public.movie") { _, _ in
            await gate.enter(); return (Data(repeating: 0, count: 4), true)
        }
        let request = RequestProbe(0..<4, loader)
        loader.queue.sync { #expect(loader.accept(request)) }; await gate.waitForEntry()
        loader.invalidate(); loader.queue.sync { #expect(request.terminalCount == 1); #expect(request.error is CancellationError); #expect(request.bytes.isEmpty) }
        await gate.release()
    }

    @Test(arguments: [0, 2, 4]) func prematureEOFFailsRequest(_ count: Int) async {
        let loader = InMemoryAVResourceLoader(node: node("v.mp4"), contentLength: 8, contentType: "public.movie") { _, _ in
            (Data(repeating: 0, count: count), true)
        }
        let request = RequestProbe(0..<4, loader)
        loader.queue.sync { #expect(loader.accept(request)) }; await request.finished.wait()
        loader.queue.sync { #expect(request.error as? SsyncClientError == .io); #expect(request.bytes.isEmpty); #expect(request.terminalCount == 1) }
    }

    @Test func queuedReplyCannotCrossRevokeIntent() async throws {
        let gate = TestGate(), queued = TestSignal(), drained = TestSignal()
        let loader = InMemoryAVResourceLoader(node: node("sound.wav"),contentLength: 4,contentType: "public.audio",deliveryQueued: queued.signal) { _, _ in
            await gate.enter(); return (Data(repeating: 1,count: 4),true)
        }
        let request = RequestProbe(0..<4,loader,allowed: [])
        loader.queue.sync { #expect(loader.accept(request)) }; await gate.waitForEntry()
        loader.queue.suspend(); await gate.release(); await queued.wait()
        loader.invalidate(); loader.queue.async { drained.signal() }; loader.queue.resume()
        await drained.wait(); loader.queue.sync {
            #expect(request.negotiated == "public.audio"); #expect(request.bytes.isEmpty)
            #expect(request.terminalCount == 1); #expect(request.error is CancellationError)
        }
    }
    @MainActor @Test func realAssetSeekCancelledOverRevocation() async {
        let gate = TestGate(), returned = TestSignal(), seekFinished = TestSignal(), item = node("audio.wav")
        let loader = InMemoryAVResourceLoader(node: item,contentLength: 8044,contentType: InMemoryAVResourceLoader.contentType(for: item)) { _, len in
            await gate.enter(); returned.signal(); return (Data(repeating: 0,count: Int(len)),false)
        }
        let asset = AVURLAsset(url: InMemoryAVResourceLoader.url(for: item)); asset.resourceLoader.setDelegate(loader,queue: loader.queue)
        let loading = Task { try await asset.load(.duration) }, playerItem = AVPlayerItem(asset: asset), player = AVPlayer(playerItem: playerItem)
        await gate.waitForEntry()
        player.seek(to: CMTime(value: 1,timescale: 2)) { _ in seekFinished.signal() }
        playerItem.cancelPendingSeeks(); loader.invalidate(); asset.cancelLoading(); player.replaceCurrentItem(with: nil)
        await gate.release(); await returned.wait(); await seekFinished.wait()
        if case .success = await loading.result { Issue.record("cancelled asset published duration") }
    }
    @Test func realAVAssetLoadsFromDelegate() async throws {
        // A mono, 8-bit PCM WAVE containing one second of silence at 8000 Hz.
        let header: [UInt8] = [82,73,70,70,100,31,0,0,87,65,86,69,102,109,116,32,16,0,0,0,1,0,1,0,64,31,0,0,64,31,0,0,1,0,8,0,100,97,116,97,64,31,0,0]
        let wave = Data(header) + Data(repeating: 128, count: 8000), item = node("audio.wav")
        let loader = InMemoryAVResourceLoader(node: item, contentLength: UInt64(wave.count), contentType: InMemoryAVResourceLoader.contentType(for: item)) { offset, len in
            let end = Int(offset) + Int(len); return (wave.subdata(in: Int(offset)..<end), end == wave.count)
        }
        let asset = AVURLAsset(url: InMemoryAVResourceLoader.url(for: item)); asset.resourceLoader.setDelegate(loader, queue: loader.queue)
        defer { loader.invalidate() }
        let duration = try await asset.load(.duration); #expect(abs(duration.seconds - 1) < 0.01)
    }

    @Test func dismissDropsRangeInFlight() async throws {
        let gate = TestGate(), item = node("movie.mp4")
        let loader = InMemoryAVResourceLoader(node: item, contentLength: 20, contentType: "public.movie") { _, _ in
            await gate.enter(); return (Data([42]), false)
        }
        let read = Task { try await loader.readRange(offset: 0, length: 1) }
        await gate.waitForEntry(); loader.invalidate(); await gate.release()
        await #expect(throws: CancellationError.self) { try await read.value }
    }
    @MainActor @Test func shareCompletionErrorAndLockCleanup() async throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), fake = try await unlockedFake(), settings = TestSettings()
        let vault = VaultViewModel(client: fake, preferences: settings.prefs), share = TransientShareExporter(paths: paths, vault: vault)
        let notes = try await fake.getNode(id: "sample-notes")
        #expect(await vault.unlockWithPassword("test-password"))
        let first = try await share.stage(node: notes), second = try await share.stage(node: notes)
        #expect(first != second); #expect(try Data(contentsOf: first) == Data("hello world\n".utf8))
        try await share.deleteOnCompletion(first).get(); #expect(!FileManager.default.fileExists(atPath: first.path)); #expect(FileManager.default.fileExists(atPath: second.path))
        vault.lock(); try await eventually { (try? FileManager.default.contentsOfDirectory(atPath: paths.shareStagingDir.path).isEmpty) == true }
        let corrupt = ReaderClient(CheckedTestReader(data: Data(repeating: 42, count: 10001), corrupt: true))
        let badShare = TransientShareExporter(paths: paths, client: corrupt)
        await #expect(throws: SsyncClientError.self) { try await badShare.stage(node: notes) }
        #expect(try FileManager.default.contentsOfDirectory(atPath: paths.shareStagingDir.path).isEmpty)
    }
    @MainActor @Test func retainedExporterFailsClosedWithoutVault() async throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), fake = try await unlockedFake(), settings = TestSettings()
        var vault: VaultViewModel? = VaultViewModel(client: fake,preferences: settings.prefs)
        let share = TransientShareExporter(paths: paths,vault: vault!), item = try await fake.getNode(id: "sample-notes")
        weak let weakVault = vault; vault = nil; #expect(weakVault == nil)
        await #expect(throws: SsyncClientError.locked) { try await share.stage(node: item) }
        #expect(try FileManager.default.contentsOfDirectory(atPath: paths.shareStagingDir.path).isEmpty)
    }
    @MainActor @Test func cancelStageUnlinksWhileReaderIsHeldAtEOF() async throws {
        let entered = TestSignal(), release = DispatchSemaphore(value: 0), tmp = try TempDirectory(), paths = try tmp.paths()
        let client = ReaderClient(CheckedTestReader(data: Data([1])) { entered.signal(); _ = release.wait(timeout: .now()+10) })
        let share = TransientShareExporter(paths: paths,client: client), id = UUID(), item = node("test.txt")
        let task = Task { try await share.stage(node: item,jobId: id) }; await entered.wait(); defer { release.signal() }
        #expect(try !FileManager.default.contentsOfDirectory(atPath: paths.shareStagingDir.path).isEmpty)
        share.cancelStage(jobId: id)
        try await eventually { (try? FileManager.default.contentsOfDirectory(atPath: paths.shareStagingDir.path).isEmpty) == true }
        release.signal(); await #expect(throws: CancellationError.self) { try await task.value }
    }
    @MainActor @Test(arguments: [false, true]) func cancellingMidChunkUnlinksBeforeReaderReturns(cancelTask: Bool) async throws {
        let entered = TestSignal(), release = DispatchSemaphore(value: 0), timedOut = TestValue(false)
        let bytes = Data(repeating: 42, count: 9000), reader = CheckedTestReader(data: bytes, beforeRead: { call in
            if call == 2 {
                entered.signal()
                if release.wait(timeout: .now() + 10) == .timedOut { timedOut.update { $0 = true } }
            }
        })
        let tmp = try TempDirectory(), paths = try tmp.paths(), share = TransientShareExporter(paths: paths, client: ReaderClient(reader))
        let job = UUID(), item = node("test.txt"), fm = FileManager.default
        let task = Task { try await share.stage(node: item, jobId: job) }
        await entered.wait(); defer { release.signal() }
        let child = try #require(fm.contentsOfDirectory(at: paths.shareStagingDir, includingPropertiesForKeys: nil).first)
        #expect(try Data(contentsOf: child.appendingPathComponent(item.name)) == bytes.prefix(5000))
        if cancelTask { task.cancel() } else { share.cancelStage(jobId: job) }
        try await eventually { !fm.fileExists(atPath: child.path) }
        #expect(await share.awaitCleanupReceipt()); #expect(!timedOut.value)
        release.signal(); await #expect(throws: CancellationError.self) { try await task.value }
    }
    @Test func galleryPreviewImageDecodesAndDownsamplesWithoutAdmissionGate() async throws {
        let lease = try await unmanagedLeaseForTesting()
        let reader = CheckedTestReader(data: png)
        let loader = InMemoryMediaLoader(client: ReaderClient(reader), ownerID: lease.ownerID)
        let decoded = try await loader.loadGalleryPreviewImage(node: node("photo.heic"), lease: lease, maxPixelSize: 2048)
        #expect(decoded.cgImage.width == 1 && decoded.cgImage.height == 1)
        #expect(!decoded.wasDownsampled)
    }
    @Test func videoPosterExtractorDecodesFirstFrameInMemoryWithoutTempFiles() async throws {
        let repoRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let mp4URL = repoRoot.appendingPathComponent("android/app/src/fake/resources/demo/motion.mp4")
        let mp4Bytes = try Data(contentsOf: mp4URL)
        let source = DataByteSource(data: mp4Bytes)
        let poster = try #require(
            await InMemoryVideoPoster.extractUploadPoster(
                from: source,
                displayName: "motion.mp4",
                mime: "video/mp4",
                size: UInt64(mp4Bytes.count)
            )
        )
        #expect(poster.width == 320 && poster.height == 180)
        #expect(poster.durationMs >= 3500)
        #expect(!poster.jpeg.isEmpty && poster.jpeg.count <= RamJPEGThumbnailer.maxBytes)
    }
    @Test func sweepWhileOpeningCannotRecreatePlaintext() async throws {
        let tmp = try TempDirectory(), paths = try tmp.paths(), fake = PendingShare(); _ = try await unlockedFake(fake)
        let share = TransientShareExporter(paths: paths, client: fake)
        let notes = try await fake.getNode(id: "sample-notes"), pending = Task { try await share.stage(node: notes) }
        await fake.gate.waitForEntry(); try await share.sweepAll().get(); await fake.gate.release()
        await #expect(throws: CancellationError.self) { try await pending.value }
        #expect(try FileManager.default.contentsOfDirectory(atPath: paths.shareStagingDir.path).isEmpty)
    }
}
