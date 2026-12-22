// FakeVaultClient: full in-memory vault used by unit tests and DEBUG UI tests.
//
// Implements the whole `VaultClient` surface with Thai + English sample nodes, CRUD,
// upload conflicts, password change, pins, storage/server stats and lock/unlock.
import Foundation
@_spi(FakeTesting) import SsyncIOSCore

/// In-memory `VaultByteReader` with `readNext` cursor support.
public final class FakeByteReader: VaultByteReader, @unchecked Sendable {
    private let lock = NSLock()
    private let bytes: Data
    private var cursor: UInt64
    private let epoch: VaultCancellationToken
    public let sequence: UInt64

    public init(bytes: Data, sequence: UInt64 = 1, cursor: UInt64 = 0, epoch: VaultCancellationToken = VaultCancellationToken()) {
        self.epoch = epoch
        self.bytes = bytes
        self.sequence = sequence
        self.cursor = cursor
    }

    public func read(offset: UInt64, len: UInt32) throws -> Data {
        try lock.withLock {
            guard !epoch.isCancelled() else { throw SsyncClientError.locked }
            guard offset <= UInt64(bytes.count) else { return Data() }
            let start = Int(offset)
            let end = min(bytes.count, start + Int(len))
            return bytes.subdata(in: start..<end)
        }
    }

    public func readNext(len: UInt32) throws -> Data {
        try lock.withLock {
            guard !epoch.isCancelled() else { throw SsyncClientError.locked }
            let start = Int(cursor)
            let end = min(bytes.count, start + Int(len))
            defer { cursor = UInt64(end) }
            guard start < bytes.count else { return Data() }
            return bytes.subdata(in: start..<end)
        }
    }

    public func size() throws -> UInt64 {
        try lock.withLock {
            guard !epoch.isCancelled() else { throw SsyncClientError.locked }
            return UInt64(bytes.count)
        }
    }
}

/// In-memory vault client.
public class FakeVaultClient: VaultClient, @unchecked Sendable {
    // @unchecked: every access is guarded by `lock`.
    private let lock = NSLock()

    // MARK: Stored state

    private var epoch = VaultCancellationToken()
    private var vaultState: VaultState = .notConfigured
    private var nodes: [String: VaultNode] = [:]
    private var contents: [String: Data] = [:]
    private var versions: [String: UInt64] = [:]
    private var thumbs: [String: Data] = [:]
    private var pinned: Set<String> = []
    private struct FakeVersionSnapshot {
        var versionSeq: UInt64
        var parentID: String
        var name: String
        var kind: NodeKind
        var size: UInt64
        var mtimeMs: Int64
        var mime: String
        var data: Data?
        var thumb: Data?
    }
    private var versionLog: [String: [FakeVersionSnapshot]] = [:]
    private var trashedNodes: [String: (item: VaultTrashItem, subtree: [String: VaultNode])] = [:]
    private var purgedNodes: [String: VaultDeletedNode] = [:]
    private var historyLimit: UInt32 = VersionHistoryLimits.defaultMaxVersions
    private var password: String?
    private var recoveryKey: String?
    private var sessionKey: Data?
    private var configured: (url: String, token: String, deviceName: String)?
    private var sequence: UInt64 = 1
    private var lastSyncMs: Int64?
    private var nextID: Int = 1
    private var transferLimits: (upload: UInt64, download: UInt64) = (0, 0)
    private var cacheBytes: UInt64 = 0
    // Phase 3 durable queue, focus and policy (CLIENT_API §7). All reset by lock/reset.
    private struct FakeTransferJob {
        var request: UploadRequest
        var state: VaultTransferState = .queued
        var bytesDone: UInt64 = 0
        var nodeID: String = ""
        var error: String?
    }
    private var transferJobs: [UInt64: FakeTransferJob] = [:]
    private var nextJobID: UInt64 = 1
    private var activeFolderID: String?
    private var transferPolicy = VaultTransferPolicy.unrestricted
    private var networkClass: VaultNetworkClass = .unknown
    private var driverRunning = false

    // MARK: Test knobs

    private var utcMinuteSource: (@Sendable () -> UInt16?)?
    /// Optional wall clock for the schedule (UTC minute of the day; nil = missing wall time).
    /// Without one the fake keeps its conservative default: any window blocks. Called under
    /// the fake's lock, so it must not call back into the client.
    public var scheduleMinute: (@Sendable () -> UInt16?)? {
        get { lock.withLock { utcMinuteSource } }
        set { lock.withLock { utcMinuteSource = newValue } }
    }

    /// When true, `probeServer` reports an initialized remote vault (join flow).
    private var initialized = false
    private var authRequests: [String] = []
    /// Authentication operations observed by tests; credentials and endpoints are omitted.
    public var authenticationRequests: [String] { lock.withLock { authRequests } }
    public var serverVaultInitialized: Bool {
        get { lock.withLock { initialized } }
        set { lock.withLock { initialized = newValue } }
    }
    /// Optional delay (seconds) applied to every async call to exercise stale-reply paths.
    private var delay: UInt64 = 0
    public var callDelayNanos: UInt64 {
        get { lock.withLock { delay } }
        set { lock.withLock { delay = newValue } }
    }
    /// Error thrown by the next call (then cleared).
    private var errorToThrow: SsyncClientError?
    public var nextError: SsyncClientError? {
        get { lock.withLock { errorToThrow } }
        set { lock.withLock { errorToThrow = newValue } }
    }

    // MARK: Phase 2 maintenance knobs

    /// Deterministic Phase 2 answers. `nil` results fall back to demo-friendly defaults.
    public struct MaintenanceKnobs: Sendable {
        public var storageFeatures: VaultStorageFeatures? = VaultStorageFeatures(checkpoint: true, maxCheckpointBytes: 16 << 20, gc: .plan)
        public var publishCheckpointResult: VaultPublishOutcome?
        public var gcLivePreviewResult: VaultGcLivePreview?
        public var gcDeclareResult: VaultGcInspection?
        public var managedSweepPreviewResult: VaultManagedPreview?
        public var managedSweepPendingList: [VaultManagedSweepPending] = []
        public var managedSweepConfirmResult: VaultManagedSweepOutcome?
        public var managedSweepConfirmDelayNanos: UInt64 = 0
        public var isReadOnlyToken = false
        public var diskFreeBytes: UInt64? = 64 << 30
        public var diskTotalBytes: UInt64? = 128 << 30
        public var diskWarning: Bool? = false
        public var lastScrubMs: Int64? = 1_700_000_000_000
        public var scrubCorruptCount: UInt64? = 0
        public var quotaBytes: UInt64?
        public var usedBytes: UInt64?
        public var devices = [
            VaultDevice(id: "device-current", name: "iPhone", isCurrent: true),
            VaultDevice(id: "device-laptop", name: "Laptop", role: "ro", lastSyncAtMs: 1_700_000_000_000),
        ]
        public var pairingCode: String? = "FAKE-CODE"
        public var checkpointTrust = false
        public var firstSyncCheckpointTrust: Bool?
        public var joinablePassword: String?
        public var transferDriverDelayNanos: UInt64 = 0
        public var calls: [String] = []
        public init() {}
    }
    private var knobs = MaintenanceKnobs()
    private func knob<T>(_ path: WritableKeyPath<MaintenanceKnobs, T>) -> T { lock.withLock { knobs[keyPath: path] } }
    private func setKnob<T>(_ path: WritableKeyPath<MaintenanceKnobs, T>, _ value: T) { lock.withLock { knobs[keyPath: path] = value } }
    public var storageFeaturesResult: VaultStorageFeatures? { get { knob(\.storageFeatures) } set { setKnob(\.storageFeatures, newValue) } }
    public var publishCheckpointResult: VaultPublishOutcome? { get { knob(\.publishCheckpointResult) } set { setKnob(\.publishCheckpointResult, newValue) } }
    public var gcLivePreviewResult: VaultGcLivePreview? { get { knob(\.gcLivePreviewResult) } set { setKnob(\.gcLivePreviewResult, newValue) } }
    public var gcDeclareResult: VaultGcInspection? { get { knob(\.gcDeclareResult) } set { setKnob(\.gcDeclareResult, newValue) } }
    public var managedSweepPreviewResult: VaultManagedPreview? { get { knob(\.managedSweepPreviewResult) } set { setKnob(\.managedSweepPreviewResult, newValue) } }
    public var managedSweepPendingList: [VaultManagedSweepPending] { get { knob(\.managedSweepPendingList) } set { setKnob(\.managedSweepPendingList, newValue) } }
    public var managedSweepConfirmResult: VaultManagedSweepOutcome? { get { knob(\.managedSweepConfirmResult) } set { setKnob(\.managedSweepConfirmResult, newValue) } }
    /// Delay inside `managedSweepConfirm` (observes its cancel token and the session epoch).
    public var managedSweepConfirmDelayNanos: UInt64 { get { knob(\.managedSweepConfirmDelayNanos) } set { setKnob(\.managedSweepConfirmDelayNanos, newValue) } }
    /// Simulates a `read_only` bearer: every remote mutation is refused with `.readOnly`.
    public var isReadOnlyToken: Bool { get { knob(\.isReadOnlyToken) } set { setKnob(\.isReadOnlyToken, newValue) } }
    /// Delay applied by the durable driver between jobs (exercises cancel-during-run and `conflict`).
    public var transferDriverDelayNanos: UInt64 { get { knob(\.transferDriverDelayNanos) } set { setKnob(\.transferDriverDelayNanos, newValue) } }
    public var diskFreeBytes: UInt64? { get { knob(\.diskFreeBytes) } set { setKnob(\.diskFreeBytes, newValue) } }
    public var diskTotalBytes: UInt64? { get { knob(\.diskTotalBytes) } set { setKnob(\.diskTotalBytes, newValue) } }
    public var diskWarning: Bool? { get { knob(\.diskWarning) } set { setKnob(\.diskWarning, newValue) } }
    public var lastScrubMs: Int64? { get { knob(\.lastScrubMs) } set { setKnob(\.lastScrubMs, newValue) } }
    public var scrubCorruptCount: UInt64? { get { knob(\.scrubCorruptCount) } set { setKnob(\.scrubCorruptCount, newValue) } }
    public var quotaBytes: UInt64? { get { knob(\.quotaBytes) } set { setKnob(\.quotaBytes, newValue) } }
    public var usedBytes: UInt64? { get { knob(\.usedBytes) } set { setKnob(\.usedBytes, newValue) } }
    public var registeredDevices: [VaultDevice] { get { knob(\.devices) } set { setKnob(\.devices, newValue) } }
    /// The one code `joinWithPairingURI` accepts; spent by a successful claim.
    public var pairingCode: String? { get { knob(\.pairingCode) } set { setKnob(\.pairingCode, newValue) } }
    /// Session-only checkpoint trust (reset by lock/reset; never persisted).
    public var checkpointTrustValue: Bool { get { knob(\.checkpointTrust) } set { setKnob(\.checkpointTrust, newValue) } }
    /// Checkpoint consent observed by the first successful sync (end-to-end UI test inspection).
    public var firstSyncCheckpointTrustValue: Bool? { knob(\.firstSyncCheckpointTrust) }
    /// Password of a simulated pre-existing server vault that `joinVault` adopts (join-flow demos/tests).
    public var joinablePasswordValue: String? { get { knob(\.joinablePassword) } set { setKnob(\.joinablePassword, newValue) } }
    /// Names of maintenance calls in order (test inspection).
    public var maintenanceCalls: [String] { knob(\.calls) }

    private func requireWritable() throws {
        if lock.withLock({ knobs.isReadOnlyToken }) { throw SsyncClientError.readOnly }
    }
    private func record(_ call: String) { lock.withLock { knobs.calls.append(call) } }

    // MARK: Init

    private let paths: VaultStoragePaths?
    public init(seedSamples: Bool = true, paths: VaultStoragePaths? = nil) {
        self.paths = paths
        if seedSamples { attachSamples() }
    }

    /// Thai + English sample content, stored detached from any vault until `attachSamples()`.
    private static let photo = Data(base64Encoded: "/9j/4AAQSkZJRgABAQAASABIAAD/4QBMRXhpZgAATU0AKgAAAAgAAYdpAAQAAAABAAAAGgAAAAAAA6ABAAMAAAABAAEAAKACAAQAAAABAAAAAaADAAQAAAABAAAAAQAAAAD/7QA4UGhvdG9zaG9wIDMuMAA4QklNBAQAAAAAAAA4QklNBCUAAAAAABDUHYzZjwCyBOmACZjs+EJ+/8AAEQgAAQABAwEiAAIRAQMRAf/EAB8AAAEFAQEBAQEBAAAAAAAAAAABAgMEBQYHCAkKC//EALUQAAIBAwMCBAMFBQQEAAABfQECAwAEEQUSITFBBhNRYQcicRQygZGhCCNCscEVUtHwJDNicoIJChYXGBkaJSYnKCkqNDU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6g4SFhoeIiYqSk5SVlpeYmZqio6Slpqeoqaqys7S1tre4ubrCw8TFxsfIycrS09TV1tfY2drh4uPk5ebn6Onq8fLz9PX29/j5+v/EAB8BAAMBAQEBAQEBAQEAAAAAAAABAgMEBQYHCAkKC//EALURAAIBAgQEAwQHBQQEAAECdwABAgMRBAUhMQYSQVEHYXETIjKBCBRCkaGxwQkjM1LwFWJy0QoWJDThJfEXGBkaJicoKSo1Njc4OTpDREVGR0hJSlNUVVZXWFlaY2RlZmdoaWpzdHV2d3h5eoKDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uLj5OXm5+jp6vLz9PX29/j5+v/bAEMAAgICAgICAwICAwUDAwMFBgUFBQUGCAYGBgYGCAoICAgICAgKCgoKCgoKCgwMDAwMDA4ODg4ODw8PDw8PDw8PD//bAEMBAgICBAQEBwQEBxALCQsQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEP/dAAQAAf/aAAwDAQACEQMRAD8A8vooor9wP4/P/9k=")!

    public static func seedSampleNodes() -> [VaultNode] {
        let root = VaultNode.rootID
        return [
            VaultNode(id: "sample-photos", parentID: root, name: "รูปภาพ", displayName: "รูปภาพ", kind: .dir),
            VaultNode(id: "sample-docs", parentID: root, name: "Documents", displayName: "Documents", kind: .dir),
            VaultNode(id: "sample-notes", parentID: root, name: "notes.txt", displayName: "notes.txt", kind: .file, size: 12, mime: "text/plain"),
            VaultNode(id: "sample-budget", parentID: root, name: "งบประมาณ.xlsx", displayName: "งบประมาณ.xlsx", kind: .file, size: 2048, mime: "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
            VaultNode(id: "sample-photo1", parentID: "sample-photos", name: "ทะเล.jpg", displayName: "ทะเล.jpg", kind: .file, size: UInt64(photo.count), mime: "image/jpeg", width: 1, height: 1, hasThumb: true),
            VaultNode(id: "sample-readme", parentID: "sample-docs", name: "README.md", displayName: "README.md", kind: .file, size: 8, mime: "text/markdown"),
        ]
    }

    /// Seeds the sample tree into this fake.
    public func attachSamples() {
        lock.withLock {
            for node in Self.seedSampleNodes() { nodes[node.id] = node }
            contents["sample-notes"] = Data("hello world\n".utf8)
            contents["sample-budget"] = Data(repeating: 0xAB, count: 2048)
            contents["sample-photo1"] = Self.photo
            contents["sample-readme"] = Data("# sSync\n".utf8)
            for node in nodes.values {
                recordVersionLocked(node, seq: 1, data: contents[node.id], thumb: thumbs[node.id])
            }
        }
    }

    private func recordVersionLocked(_ node: VaultNode, seq: UInt64, data: Data?, thumb: Data?) {
        var list = versionLog[node.id] ?? []
        if let last = list.last, node.kind == .file, let d1 = last.data, let d2 = data, d1 == d2 {
            list[list.count - 1].versionSeq = seq
            list[list.count - 1].mtimeMs = node.mtimeMs
            versionLog[node.id] = list
            return
        }
        list.append(
            FakeVersionSnapshot(
                versionSeq: seq, parentID: node.parentID, name: node.name, kind: node.kind,
                size: node.size, mtimeMs: node.mtimeMs, mime: node.mime, data: data, thumb: thumb))
        versionLog[node.id] = list
    }

    private func parentPathLocked(_ parentID: String) -> String {
        guard parentID != VaultNode.rootID else { return "/" }
        var segments: [String] = []
        var cur = nodes[parentID]
        while let n = cur, n.id != VaultNode.rootID {
            segments.append(n.displayName)
            cur = nodes[n.parentID]
        }
        return segments.isEmpty ? "/" : "/" + segments.reversed().joined(separator: "/")
    }

    // MARK: Helpers

    private func pause() async {
        if callDelayNanos > 0 {
            try? await Task.sleep(nanoseconds: callDelayNanos)
        }
    }

    private func takeError() -> SsyncClientError? {
        lock.withLock {
            defer { errorToThrow = nil }; return errorToThrow
        }
    }

    private func requireUnlocked() throws {
        try VaultTestSupport.checkLease()
        guard vaultState == .unlocked else { throw SsyncClientError.locked }
    }

    private func withSession<T>(_ body: () throws -> T) async throws -> T {
        let original = try lock.withLock { try requireUnlocked(); return epoch }
        await pause()
        if let error = takeError() { throw error }
        return try lock.withLock {
            guard original === epoch else { throw SsyncClientError.locked }
            try requireUnlocked(); return try body()
        }
    }

    private func makeNode(
        parentID: String, name: String, kind: NodeKind, size: UInt64 = 0, mime: String = "",
        width: UInt32 = 0, height: UInt32 = 0, data: Data? = nil
    ) -> VaultNode {
        let id = "fake-\(nextID)"
        nextID += 1
        let node = VaultNode(
            id: id, parentID: parentID, name: name, displayName: name, kind: kind,
            size: size, mtimeMs: Int64(sequence * 1000), mime: mime, width: width, height: height,
            hasThumb: kind == .file && mime.hasPrefix("image/")
        )
        nodes[id] = node
        if let data { contents[id] = data }
        sequence += 1; versions[id] = sequence
        recordVersionLocked(node, seq: sequence, data: data, thumb: nil)
        return node
    }

    private func children(of parentID: String) -> [VaultNode] {
        nodes.values.filter { $0.parentID == parentID }
    }

    private func isDescendantLocked(ancestorId: String, candidateId: String) -> Bool {
        var current = nodes[candidateId]
        while let node = current {
            if node.id == ancestorId { return true }
            current = nodes[node.parentID]
        }
        return false
    }

    private func subtreeIDs(_ id: String) -> [String] {
        var out = [id]
        var queue = [id]
        while let next = queue.popLast() {
            for child in children(of: next) {
                out.append(child.id)
                if child.kind == .dir { queue.append(child.id) }
            }
        }
        return out
    }

    // MARK: Setup / connection

    public func probeServer(url: String, token: String) async throws -> ServerInfo {
        await pause()
        if let error = takeError() { throw error }
        return lock.withLock { ServerInfo(
            protocolVersion: 1, serverVersion: "fake-1.0", vaultInitialized: initialized,
            blobCount: UInt64(contents.count), blobBytes: contents.values.reduce(0) { $0 + UInt64($1.count) },
            logHead: sequence, logBytes: sequence * 128
        ) }
    }

    public func serverStats() async throws -> ServerInfo {
        try await withSession { ServerInfo(protocolVersion: 1, serverVersion: "fake-1.0", vaultInitialized: true,
            blobCount: UInt64(contents.count), blobBytes: contents.values.reduce(0) { $0 + UInt64($1.count) }, logHead: sequence, logBytes: sequence * 128,
            diskFreeBytes: knobs.diskFreeBytes, diskTotalBytes: knobs.diskTotalBytes, diskWarning: knobs.diskWarning,
            lastScrubMs: knobs.lastScrubMs, scrubCorruptCount: knobs.scrubCorruptCount,
            quotaBytes: knobs.quotaBytes, usedBytes: knobs.usedBytes) }
    }

    public func createVault(url: String, token: String, deviceName: String, password: String) async throws -> SecretBytes {
        lock.withLock { authRequests.append("create") }
        await pause()
        if let error = takeError() { throw error }
        return try lock.withLock {
            guard vaultState == .notConfigured else { throw SsyncClientError.alreadyInitialized }
            configured = (url, token, deviceName)
            self.password = password
            recoveryKey = "FAKE-RECOVERY-KEY-0000-1111-2222-3333"
            vaultState = .unlocked; knobs.checkpointTrust = false
            return VaultTestSupport.secret(recoveryKey!)
        }
    }

    public func joinVault(url: String, token: String, deviceName: String, password: String) async throws {
        lock.withLock { authRequests.append("join") }
        await pause()
        if let error = takeError() { throw error }
        lock.withLock {
            configured = (url, token, deviceName)
            // Simulates an existing server vault whose password is only known to the joiner.
            if self.password == nil, let existing = knobs.joinablePassword { self.password = existing }
        }
        try Task.checkCancellation()
        try await unlockWithPassword(password: password)
    }

    public func configure(url: String, token: String, deviceName: String) async throws {
        await pause()
        if let error = takeError() { throw error }
        try lock.withLock {
            guard !url.isEmpty, !token.isEmpty else { throw SsyncClientError.invalidServer }
            configured = (url, token, deviceName)
        }
    }

    public func updateConnection(url: String, token: String, deviceName: String) async throws {
        // Mirrors RealVaultClient: consent never survives an attempted endpoint change.
        defer { lock.withLock { knobs.checkpointTrust = false } }
        try await withSession { configured = (url, token, deviceName) }
    }

    // MARK: Device pairing

    public func createDevicePairing(nameHint: String?, role: String, ttlSeconds: UInt32) async throws -> VaultPairingCode {
        try requireWritable()
        return try await withSession {
            guard ["rw", "ro"].contains(role), (60...900).contains(ttlSeconds) else { throw SsyncClientError.invalidArgument }
            knobs.pairingCode = "FAKE-CODE"
            // Finder-like pattern, not a scannable symbol.
            return VaultPairingCode(uri: "ssync://pair?u=https%3A%2F%2Fdemo.ssync.test&c=FAKE-CODE", role: role,
                                    expiresAtMs: Int64(Date().timeIntervalSince1970 * 1000) + Int64(ttlSeconds) * 1000,
                                    width: 21, modules: (0..<441).map { ($0 / 21 + $0 % 21) % 2 == 0 })
        }
    }

    public func joinWithPairingURI(pairingURI: String, deviceName: String) async throws -> VaultPairedConnection {
        lock.withLock { authRequests.append("pair") }
        await pause()
        if let error = takeError() { throw error }
        guard let server = PairingLink.serverURL(pairingURI) else { throw SsyncClientError.invalidArgument }
        return try lock.withLock {
            guard vaultState == .notConfigured else { throw SsyncClientError.alreadyInitialized }
            guard let code = knobs.pairingCode, pairingURI.hasSuffix("c=" + code) else { throw SsyncClientError.notFound }
            knobs.pairingCode = nil
            if password == nil { password = knobs.joinablePassword }
            if recoveryKey == nil { recoveryKey = "FAKE-RECOVERY-KEY-0000-1111-2222-3333" }
            return VaultPairedConnection(serverURL: server, deviceName: deviceName, role: "rw", token: "fake-device-token")
        }
    }

    public func listDevices() async throws -> [VaultDevice] {
        try await withSession { knobs.devices }
    }

    public func revokeDevice(deviceId: String) async throws {
        try requireWritable()
        try await withSession {
            guard let index = knobs.devices.firstIndex(where: { $0.id == deviceId }) else { throw SsyncClientError.notFound }
            guard knobs.devices[index].canRevoke else { throw SsyncClientError.conflict }
            knobs.devices.remove(at: index)
        }
    }

    // MARK: Session

    public func state() async -> VaultState {
        lock.withLock { vaultState }
    }

    public func unlockWithPassword(password: String) async throws {
        await pause()
        if let error = takeError() { throw error }
        try lock.withLock {
            guard vaultState != .unlocked else { return }
            knobs.checkpointTrust = false
            guard let expected = self.password, expected == password else {
                throw SsyncClientError.wrongPassword
            }
            vaultState = .unlocked
        }
    }

    public func unlockWithRecoveryKey(recoveryKey: String) async throws {
        await pause()
        if let error = takeError() { throw error }
        try lock.withLock {
            guard let expected = self.recoveryKey, expected == recoveryKey else {
                throw SsyncClientError.wrongPassword
            }
            vaultState = .unlocked; knobs.checkpointTrust = false
        }
    }

    public func unlockWithSessionKey(key: SecretBytes) async throws {
        await pause()
        if let error = takeError() { throw error }
        try lock.withLock {
            guard let expected = sessionKey, try VaultTestSupport.matches(key, expected: expected) else {
                throw SsyncClientError.wrongPassword
            }
            vaultState = .unlocked; knobs.checkpointTrust = false
        }
    }

    public func exportSessionKey() async throws -> SecretBytes {
        try await withSession {
            let key = sessionKey ?? Data((0..<32).map { _ in UInt8.random(in: 0...255) })
            sessionKey = key
            return SecretBytes.copying(key)
        }
    }

    public func lock() async throws {
        await pause()
        if let error = takeError() { throw error }
        lock.withLock {
            epoch.cancel(); epoch = VaultCancellationToken(); knobs.checkpointTrust = false
            activeFolderID = nil; transferPolicy = .unrestricted; networkClass = .unknown
            if vaultState != .notConfigured { vaultState = .locked }
        }
    }

    public func reset() async throws {
        await pause()
        if let error = takeError() { throw error }
        lock.withLock {
            epoch.cancel(); epoch = VaultCancellationToken()
            knobs.checkpointTrust = false; knobs.managedSweepPendingList = []
            vaultState = .notConfigured
            nodes.removeAll()
            contents.removeAll()
            versions.removeAll(); thumbs.removeAll()
            versionLog.removeAll(); trashedNodes.removeAll(); purgedNodes.removeAll()
            historyLimit = VersionHistoryLimits.defaultMaxVersions
            pinned.removeAll()
            password = nil
            recoveryKey = nil
            sessionKey = nil
            configured = nil; lastSyncMs = nil
            transferJobs.removeAll(); nextJobID = 1
            activeFolderID = nil; transferPolicy = .unrestricted; networkClass = .unknown
        }
    }

    public func changePassword(credential: SecretBytes, recovery: Bool, newPassword: SecretBytes) async throws {
        try requireWritable()
        try await withSession {
            guard let old = credential.displayString(), old == (recovery ? recoveryKey : password),
                  let new = newPassword.displayString() else { throw SsyncClientError.wrongPassword }
            password = new
        }
    }

    public func rotateRecoveryKey(credential: SecretBytes, recovery: Bool) async throws -> SecretBytes {
        try requireWritable()
        return try await withSession {
            guard let raw = credential.displayString() else { throw SsyncClientError.wrongPassword }
            let candidate = recovery ? raw.trimmingCharacters(in: .whitespacesAndNewlines) : raw
            guard candidate == (recovery ? recoveryKey : password) else { throw SsyncClientError.wrongPassword }
            sequence &+= 1
            let next = String(format: "FAKE-RK-%04llu-ABCD-EFGH-IJKL", sequence)
            recoveryKey = next
            return .copying(Data(next.utf8))
        }
    }

    // MARK: Sync

    public func syncNow() async throws -> SyncResult {
        return try await withSession {
            if knobs.firstSyncCheckpointTrust == nil { knobs.firstSyncCheckpointTrust = knobs.checkpointTrust }
            lastSyncMs = Int64(Date().timeIntervalSince1970 * 1000)
            return SyncResult(headSeq: sequence, appliedRecords: 0, rejectedRecords: 0, changed: false)
        }
    }

    public func lastSyncAtMs() async throws -> Int64? {
        try await withSession { lastSyncMs }
    }

    public func waitForChanges(timeoutS: UInt32) async throws -> Bool {
        try await withSession { false }
    }

    // MARK: Browsing

    public func listChildren(parentId: String, sort: SortKey, descending: Bool, offset: UInt32, limit: UInt32) async throws -> [VaultNode] {
        return try await withSession {
            var items = children(of: parentId)
            items.sort { lhs, rhs in
                let (a, b) = descending ? (rhs, lhs) : (lhs, rhs)
                if lhs.kind != rhs.kind { return lhs.kind == .dir }
                // Match SQLite's binary collation. Only the requested key reverses;
                // display/id tie breakers stay ascending so offsets are stable.
                switch sort {
                case .name where a.name != b.name: return a.name.utf8.lexicographicallyPrecedes(b.name.utf8)
                case .mtime where a.mtimeMs != b.mtimeMs: return a.mtimeMs < b.mtimeMs
                case .size where a.size != b.size: return a.size < b.size
                case .takenAt where a.takenAtMs != b.takenAtMs: return a.takenAtMs < b.takenAtMs
                default:
                    if lhs.displayName != rhs.displayName { return lhs.displayName.utf8.lexicographicallyPrecedes(rhs.displayName.utf8) }
                    return lhs.id < rhs.id
                }
            }
            let start = Int(offset)
            guard start < items.count else { return [] }
            let end = min(items.count, start + Int(limit))
            return Array(items[start..<end])
        }
    }

    public func getNode(id: String) async throws -> VaultNode {
        return try await withSession {
            guard let node = nodes[id] else { throw SsyncClientError.notFound }
            return node
        }
    }

    public func ancestors(id: String) async throws -> [VaultNode] {
        return try await withSession {
            var chain: [VaultNode] = []
            var current = nodes[id].flatMap { nodes[$0.parentID] }
            while let node = current, node.id != VaultNode.rootID {
                chain.append(node)
                current = nodes[node.parentID]
            }
            return chain.reversed()
        }
    }

    public func childCount(parentId: String) async throws -> UInt64 {
        try await withSession { UInt64(children(of: parentId).count) }
    }

    public func search(query: String, offset: UInt32, limit: UInt32) async throws -> [VaultNode] {
        return try await withSession {
            let needle = query.folding(options: [.caseInsensitive, .diacriticInsensitive], locale: nil)
            let matches = nodes.values
                .filter { $0.id != VaultNode.rootID }
                .filter {
                    $0.name.folding(options: [.caseInsensitive, .diacriticInsensitive], locale: nil).contains(needle)
                }
                .sorted { $0.name < $1.name }
            let start = Int(offset)
            guard start < matches.count else { return [] }
            let end = min(matches.count, start + Int(limit))
            return Array(matches[start..<end])
        }
    }

    public func folderStats(id: String) async throws -> FolderStats {
        return try await withSession {
            let ids = Set(subtreeIDs(id))
            let subtree = nodes.values.filter { ids.contains($0.id) }
            return FolderStats(
                fileCount: UInt64(subtree.filter { $0.kind == .file }.count),
                dirCount: UInt64(subtree.filter { $0.kind == .dir && $0.id != id }.count),
                totalBytes: subtree.reduce(0) { $0 + $1.size },
                localBytes: subtree.filter { $0.local == .full }.reduce(0) { $0 + $1.size }
            )
        }
    }

    public func lookupExactChildren(parentId: String, name: String) async throws -> [VaultNode] {
        try await withSession {
            children(of: parentId).filter { $0.name == name }
        }
    }

    public func isDescendant(ancestorId: String, candidateId: String) async throws -> Bool {
        try await withSession { isDescendantLocked(ancestorId: ancestorId, candidateId: candidateId) }
    }

    public func resolveDirPath(remoteDir: String) async throws -> String? {
        try await withSession { remoteDir.isEmpty ? nil : remoteDir }
    }

    // MARK: Mutations

    public func createFolder(parentId: String, name: String) async throws -> VaultNode {
        try requireWritable()
        return try await withSession {
            let valid = try NameValidator.validate(name)
            guard nodes[parentId] != nil || parentId == VaultNode.rootID else { throw SsyncClientError.notFound }
            try NameValidator.checkCollision(valid, siblings: children(of: parentId).map(\.name))
            return makeNode(parentID: parentId, name: valid, kind: .dir)
        }
    }

    public func renameNode(id: String, newName: String) async throws -> VaultNode {
        try requireWritable()
        return try await withSession {
            guard let old = nodes[id] else { throw SsyncClientError.notFound }
            let valid = try NameValidator.validate(newName)
            try NameValidator.checkCollision(
                valid, siblings: children(of: old.parentID).map(\.name), ignoring: old.name
            )
            let updated = VaultNode(
                id: old.id, parentID: old.parentID, name: valid, displayName: valid, kind: old.kind,
                size: old.size, mtimeMs: Int64(sequence * 1000), mime: old.mime,
                width: old.width, height: old.height, durationMs: old.durationMs,
                takenAtMs: old.takenAtMs, hasThumb: old.hasThumb, pin: old.pin, local: old.local
            )
            nodes[id] = updated
            sequence += 1; versions[id] = sequence
            return updated
        }
    }

    public func moveNodes(ids: [String], destParentId: String) async throws -> [VaultNode] {
        try requireWritable()
        return try await withSession {
            guard nodes[destParentId] != nil || destParentId == VaultNode.rootID else {
                throw SsyncClientError.notFound
            }
            for id in ids {
                guard let node = nodes[id] else { throw SsyncClientError.notFound }
                if node.kind == .dir, id == destParentId || isDescendantLocked(ancestorId: id, candidateId: destParentId) {
                    throw SsyncClientError.cycleDetected
                }
            }
            var result: [VaultNode] = []
            for id in ids {
                guard let old = nodes[id] else { continue }
                if old.parentID != destParentId {
                    let siblings = children(of: destParentId).map(\.name)
                    try NameValidator.checkCollision(old.name, siblings: siblings)
                }
                let updated = VaultNode(
                    id: old.id, parentID: destParentId, name: old.name, displayName: old.displayName,
                    kind: old.kind, size: old.size, mtimeMs: Int64(sequence * 1000), mime: old.mime,
                    width: old.width, height: old.height, durationMs: old.durationMs,
                    takenAtMs: old.takenAtMs, hasThumb: old.hasThumb, pin: old.pin, local: old.local
                )
                nodes[id] = updated
                result.append(updated)
                sequence += 1; versions[id] = sequence
            }
            return result
        }
    }

    public func deleteNodes(ids: [String]) async throws -> UInt64 {
        try requireWritable()
        return try await withSession {
            var deleted: Set<String> = []
            for id in ids {
                guard nodes[id] != nil else { throw SsyncClientError.notFound }
                for victim in subtreeIDs(id) where nodes[victim] != nil {
                    deleted.insert(victim)
                }
            }
            for id in deleted {
                if let victim = nodes.removeValue(forKey: id) {
                    let count = UInt32(max(1, min(Int(historyLimit), versionLog[id]?.count ?? 1)))
                    purgedNodes[id] = VaultDeletedNode(
                        id: victim.id, name: victim.displayName, kind: victim.kind, size: victim.size,
                        mtimeMs: victim.mtimeMs, deletedSeq: sequence + 1, deletedAtMs: Int64((sequence + 1) * 1000),
                        deviceName: configured?.deviceName ?? "iOS", originalParentID: victim.parentID,
                        originalParentPath: parentPathLocked(victim.parentID), versionCount: count)
                }
                contents.removeValue(forKey: id)
                thumbs.removeValue(forKey: id)
                versions.removeValue(forKey: id)
                pinned.remove(id)
            }
            sequence += 1
            return UInt64(deleted.count)
        }
    }

    // MARK: Uploads

    public func checkUploadConflicts(parentId: String, candidates: [UploadCandidate]) async throws -> [UploadConflict] {
        return try await withSession {
            var conflicts: [UploadConflict] = []
            for (index, candidate) in candidates.enumerated() {
                let name = (candidate.relativePath as NSString).lastPathComponent
                guard let existing = children(of: parentId).first(where: { $0.name == name }) else { continue }
                let kindMismatch = (candidate.kind == .file) != (existing.kind == .file)
                conflicts.append(UploadConflict(
                    index: UInt64(index), relativePath: candidate.relativePath,
                    conflictKind: kindMismatch ? .kindMismatch : .sameName,
                    existingNode: existing,
                    likelyIdentical: !kindMismatch && candidate.size == existing.size
                ))
            }
            return conflicts
        }
    }

    public func uploadStream(
        request: UploadRequest,
        source: any VaultByteSource,
        progress: (any VaultTransferProgress)?,
        cancel: any VaultCancelToken
    ) async throws -> UploadOutcome {
        guard request.conflictPolicy != .cancelAll else { throw SsyncClientError.cancelled }
        let initial = try lock.withLock { try requireUnlocked(); return epoch }
        await pause()
        if let error = takeError() { throw error }
        try requireWritable()
        let bytes = try await VaultTestSupport.readBytes {
            let total = try source.len()
            var bytes = Data(), offset: UInt64 = 0
            while offset < total {
                if cancel.isCancelled() || initial.isCancelled() { throw SsyncClientError.cancelled }
                let chunk = try source.read(offset: offset, len: 256 * 1024)
                guard !chunk.isEmpty else { throw SsyncClientError.io }
                bytes.append(chunk); offset += UInt64(chunk.count)
                progress?.onProgress(bytesDone: offset, totalBytes: total)
            }
            guard try source.len() == offset else { throw SsyncClientError.io }
            return bytes
        }
        let thumbnail: Data? = switch request.thumbnailPolicy {
        case .none: nil
        case .provided(let data): try await VaultTestSupport.normalizeThumbnail(data)
        case .auto: try await VaultTestSupport.normalizeThumbnail(bytes)
        }
        return try publish(request: request, bytes: bytes, thumbnail: thumbnail, initial: initial, cancel: cancel)
    }

    /// The one-shot and durable drivers publish through the same conflict rules.
    private func publish(request: UploadRequest, bytes: Data, thumbnail: Data?, initial: VaultCancellationToken, cancel: any VaultCancelToken) throws -> UploadOutcome {
        return try lock.withLock {
            try requireUnlocked()
            guard epoch === initial, !cancel.isCancelled() else { throw SsyncClientError.cancelled }
            let existing = children(of: request.parentID).first(where: { $0.name == request.name })
            let id: String, name: String, status: UploadStatus
            if request.conflictPolicy == .overwrite, let target = request.expectedOverwriteTarget {
                let expected = target.nodeID, seq = target.sequence
                guard existing?.kind == .file, existing?.id == expected, versions[expected, default: 1] == seq else { throw SsyncClientError.conflict }
            }
            if let existing {
                switch request.conflictPolicy {
                case .cancelAll: throw SsyncClientError.cancelled
                case .skip: return UploadOutcome(status: .skipped, node: existing)
                case .overwrite:
                    guard existing.kind == .file else { throw SsyncClientError.conflict }
                    id = existing.id; name = existing.name; status = .overwritten
                case .keepBoth:
                    id = "fake-\(nextID)"; nextID += 1; status = .keptBoth
                    name = Self.uniqueName(request.name, siblings: children(of: request.parentID).map(\.name))
                }
            } else {
                id = "fake-\(nextID)"; nextID += 1; name = request.name; status = .uploaded
            }
            let node = VaultNode(id: id, parentID: request.parentID, name: name, displayName: name, kind: .file,
                                 size: UInt64(bytes.count), mtimeMs: request.mtimeMs, mime: request.mime,
                                 width: request.width, height: request.height, durationMs: request.durationMs,
                                 takenAtMs: request.takenAtMs, hasThumb: thumbnail != nil)
            sequence += 1; versions[id] = sequence
            contents[id] = bytes; nodes[id] = node; thumbs[id] = thumbnail
            recordVersionLocked(node, seq: sequence, data: bytes, thumb: thumbnail)
            return UploadOutcome(status: status, node: node)
        }
    }

    /// `name (2).ext`-style uniquifier used by `keepBoth`.
    public static func uniqueName(_ name: String, siblings: [String]) -> String {
        guard NameValidator.collides(name, withSiblings: siblings) else { return name }
        let ns = name as NSString
        let ext = ns.pathExtension
        let base = ns.deletingPathExtension
        for n in 2...9999 {
            let candidate = ext.isEmpty ? "\(base) (\(n))" : "\(base) (\(n)).\(ext)"
            if !NameValidator.collides(candidate, withSiblings: siblings) { return candidate }
        }
        return "\(name) (\(UUID().uuidString))"
    }

    public func nodeSource(id: String) async throws -> NodeSourceInfo {
        return try await withSession {
            guard let node = nodes[id] else { throw SsyncClientError.notFound }
            let data = contents[id] ?? Data()
            return NodeSourceInfo(
                id: node.id, parentID: node.parentID, name: node.name, kind: node.kind,
                mtimeMs: node.mtimeMs, seq: versions[id] ?? 1, size: node.size, chunkSize: 256 * 1024,
                contentHash: ssyncBlake3Digest(data), mime: node.mime
            )
        }
    }

    // MARK: Content

    public func readFile(id: String, offset: UInt64, len: UInt32) async throws -> Data {
        try await openFile(id: id).read(offset: offset, len: len)
    }

    public func readFileRange(id: String, offset: UInt64, len: UInt32) async throws -> Data {
        try await readFile(id: id, offset: offset, len: len)
    }

    public func openFile(id: String) async throws -> any VaultByteReader {
        return try await withSession {
            guard nodes[id] != nil else { throw SsyncClientError.notFound }
            guard let data = contents[id] else { throw SsyncClientError.missingFile }
            return FakeByteReader(bytes: data, sequence: versions[id] ?? 1, epoch: epoch)
        }
    }

    public func openSnapshot(id: String) async throws -> VaultSnapshot {
        try await withSession {
            guard let bytes = contents[id] else { throw SsyncClientError.missingFile }
            return VaultSnapshot(reader: FakeByteReader(bytes: bytes, sequence: versions[id] ?? 1, epoch: epoch), sequence: versions[id] ?? 1)
        }
    }

    public func thumbnail(id: String) async throws -> Data? {
        return try await withSession {
            guard let node = nodes[id], node.hasThumb, contents[id] != nil else { return nil }
            return thumbs[id] ?? Self.photo
        }
    }

    // MARK: Pins & storage

    public func setPinned(id: String, pinned: Bool) async throws {
        return try await withSession {
            guard nodes[id] != nil else { throw SsyncClientError.notFound }
            if pinned { self.pinned.insert(id) } else { self.pinned.remove(id) }
        }
    }

    public func listPins(offset: UInt32, limit: UInt32) async throws -> [PinInfo] {
        return try await withSession {
            let infos = pinned.compactMap { id -> PinInfo? in
                guard let node = nodes[id] else { return nil }
                let ids = Set(subtreeIDs(id))
                let subtree = nodes.values.filter { ids.contains($0.id) && $0.kind == .file }
                return PinInfo(
                    node: node,
                    fileCount: UInt64(subtree.count),
                    totalBytes: subtree.reduce(0) { $0 + $1.size },
                    localFileCount: UInt64(subtree.filter { $0.local == .full }.count),
                    localBytes: subtree.filter { $0.local == .full }.reduce(0) { $0 + $1.size }
                )
            }.sorted { $0.node.name < $1.node.name }
            let start = Int(offset)
            guard start < infos.count else { return [] }
            let end = min(infos.count, start + Int(limit))
            return Array(infos[start..<end])
        }
    }

    public func pinCount() async throws -> UInt64 {
        try await withSession { UInt64(pinned.count) }
    }

    public func pinDownloadStep(maxBytes: UInt64) async throws -> PinProgress {
        return try await withSession {
            cacheBytes += min(maxBytes, UInt64(32 * 1024 * 1024))
            return PinProgress(downloadedBytes: cacheBytes, remainingBytes: 0, remainingFiles: 0, failedFiles: 0, done: true)
        }
    }

    public func setSpaceReserve(bytes: UInt64) async throws {
        try await withSession {}
    }

    public func evictCache(bytesToFree: UInt64) async throws -> UInt64 {
        return try await withSession {
            let freed = min(cacheBytes, bytesToFree)
            cacheBytes -= freed
            return freed
        }
    }

    public func clearCache() async throws -> UInt64 {
        return try await withSession {
            let freed = cacheBytes
            cacheBytes = 0
            return freed
        }
    }

    public func storageStats() async throws -> StorageStats {
        return try await withSession {
            StorageStats(
                pinnedBytes: pinned.reduce(UInt64(0)) { $0 + UInt64(contents[$1]?.count ?? 0) },
                cacheBytes: cacheBytes,
                thumbBytes: UInt64(nodes.values.filter { $0.hasThumb }.count * 64),
                indexBytes: UInt64(nodes.count * 256)
            )
        }
    }

    // MARK: Transfer limits & exports

    public func setTransferLimits(maxUploadBps: UInt64, maxDownloadBps: UInt64) async throws {
        try await withSession { transferLimits = (maxUploadBps, maxDownloadBps) }
    }

    // MARK: Phase 3 durable upload queue, focus and policy (CLIENT_API §7)

    public func transferEnqueue(request: UploadRequest) async throws -> UInt64 {
        guard request.conflictPolicy != .cancelAll else { throw SsyncClientError.cancelled }
        record("transferEnqueue")
        return try await withSession {
            if let existing = transferJobs.first(where: { $0.value.state == .queued && $0.value.request.parentID == request.parentID
                && $0.value.request.name == request.name && $0.value.request.size == request.size
                && $0.value.request.mtimeMs == request.mtimeMs && $0.value.request.conflictPolicy == request.conflictPolicy }) { return existing.key }
            let id = nextJobID; nextJobID += 1
            transferJobs[id] = FakeTransferJob(request: request)
            return id
        }
    }

    public func transferList(offset: UInt32, limit: UInt32) async throws -> [VaultTransferJob] {
        record("transferList")
        return try await withSession {
            transferJobs.sorted { $0.key > $1.key }.dropFirst(Int(offset)).prefix(Int(min(limit, 1000))).map { id, job in
                VaultTransferJob(id: id, kind: .upload, state: job.state, parentID: job.request.parentID, name: job.request.name,
                                 size: job.request.size, bytesDone: job.bytesDone, nodeID: job.nodeID, error: job.error)
            }
        }
    }

    /// Like Core: `conflict` while a driver runs, `notFound` for unknown ids, and terminal
    /// rows are not resurrected by cancel.
    private func changeJob(_ id: UInt64, record call: String, _ body: (inout FakeTransferJob) throws -> Void) async throws {
        record(call)
        try await withSession {
            guard !driverRunning else { throw SsyncClientError.conflict }
            guard var job = transferJobs[id] else { throw SsyncClientError.notFound }
            try body(&job); transferJobs[id] = job
        }
    }

    public func transferCancel(job: UInt64) async throws {
        try await changeJob(job, record: "transferCancel") { job in
            guard job.state.isUnfinished else { return }; job.state = .cancelled
        }
    }

    public func transferResume(job: UInt64) async throws {
        try await changeJob(job, record: "transferResume") { job in
            guard job.state == .failed || job.state == .cancelled else { throw SsyncClientError.invalidArgument }
            job.state = .queued; job.error = nil
        }
    }

    public func transferRemove(job: UInt64) async throws {
        record("transferRemove")
        try await withSession { _ = transferJobs.removeValue(forKey: job) }
    }

    public func transferRun(job: UInt64, source: any VaultByteSource, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> VaultTransferJob {
        record("transferRun")
        return try await withDriver(cancel) { [self] in
            try await runJob(job, source: source, progress: progress, cancel: cancel, epoch: $0)
        }
    }

    public func transferRunQueue(maxJobs: UInt32, sources: any VaultTransferSources, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UInt32 {
        record("transferRunQueue")
        guard maxJobs >= 1 else { throw SsyncClientError.invalidArgument }
        return try await withDriver(cancel) { [self] epoch in
            var done: UInt32 = 0, count: UInt32 = 0
            while count < maxJobs, !cancel.isCancelled() {
                guard let next = lock.withLock({ readyJobs().first }) else { break }
                if transferDriverDelayNanos > 0, count > 0 { try await Task.sleep(nanoseconds: transferDriverDelayNanos) }
                let job: VaultTransferJob
                do {
                    let source = try sources.open(job: next)
                    job = try await runJob(next, source: source, progress: progress, cancel: cancel, epoch: epoch)
                } catch {
                    job = try settleFailed(next, error: error)
                }
                if job.state == .done { done += 1 }
                count += 1
            }
            return done
        }
    }

    public func transferRunQueueEligible(eligible: [UInt64], maxJobs: UInt32, sources: any VaultTransferSources, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken) async throws -> UInt32 {
        record("transferRunQueueEligible")
        guard (1...1000).contains(maxJobs), eligible.count <= 1000 else { throw SsyncClientError.invalidArgument }
        let owned = Set(eligible)
        guard !owned.isEmpty else { return 0 }
        return try await withDriver(cancel) { [self] epoch in
            var done: UInt32 = 0
            while true {
                guard !epoch.isCancelled() else { throw SsyncClientError.locked }
                guard !cancel.isCancelled() else { throw SsyncClientError.cancelled }
                if transferDriverDelayNanos > 0 && done > 0 {
                    try await Task.sleep(nanoseconds: transferDriverDelayNanos)
                    guard !cancel.isCancelled() else { throw SsyncClientError.cancelled }
                }
                let next = try lock.withLock {
                    try requireUnlocked()
                    let next = readyJobs(newestFirst: false).first(where: owned.contains)
                    if next != nil, policyBlock() != nil { throw SsyncClientError.policyBlocked }
                    return next
                }
                guard let next else { return done }
                let source: any VaultByteSource
                do { source = try sources.open(job: next) }
                catch {
                    if cancel.isCancelled() || error as? SsyncClientError == .cancelled { throw SsyncClientError.cancelled }
                    if error as? SsyncClientError == .locked { throw error }
                    _ = try settleFailed(next, error: error, scoped: true)
                    continue
                }
                do {
                    let result = try await runJob(next, source: source, progress: progress, cancel: cancel, epoch: epoch, scoped: true)
                    if result.state == .done { done += 1 }
                } catch SsyncClientError.notFound {
                    continue
                }
            }
        }
    }

    private func readyJobs(newestFirst: Bool = true) -> [UInt64] {
        let queued = transferJobs.filter { $0.value.state == .queued }.map(\.key).sorted()
        let ordered = newestFirst ? Array(queued.reversed()) : queued
        guard let focus = activeFolderID else { return ordered }
        func inFocus(_ id: UInt64) -> Bool {
            var parent = transferJobs[id]?.request.parentID
            while let p = parent {
                if p == focus { return true }
                if p == VaultNode.rootID { break }
                parent = nodes[p]?.parentID
            }
            return false
        }
        return ordered.filter(inFocus) + ordered.filter { !inFocus($0) }
    }

    private func withDriver<T>(_ cancel: any VaultCancelToken, _ body: (VaultCancellationToken) async throws -> T) async throws -> T {
        await pause()
        if let error = takeError() { throw error }
        let initial = try lock.withLock { try requireUnlocked(); guard !driverRunning else { throw SsyncClientError.conflict }; driverRunning = true; return epoch }
        defer { lock.withLock { driverRunning = false } }
        return try await body(initial)
    }

    /// Admission is checked before any source opens (Core's observed order); a block leaves
    /// the row queued with its acknowledged bytes intact.
    private func runJob(_ id: UInt64, source: any VaultByteSource, progress: (any VaultTransferProgress)?, cancel: any VaultCancelToken, epoch initial: VaultCancellationToken, scoped: Bool = false) async throws -> VaultTransferJob {
        let request = try lock.withLock { () -> UploadRequest in
            try requireUnlocked(); guard var job = transferJobs[id] else { throw SsyncClientError.notFound }
            guard job.state == .queued else { throw SsyncClientError.invalidArgument }
            if policyBlock() != nil { throw SsyncClientError.policyBlocked }
            job.state = .running; job.error = nil; transferJobs[id] = job
            return job.request
        }
        do {
            try requireWritable()
            let bytes = try await VaultTestSupport.readBytes {
                let total = try source.len()
                var bytes = Data(), offset: UInt64 = 0
                while offset < total {
                    if cancel.isCancelled() || initial.isCancelled() { throw SsyncClientError.cancelled }
                    let chunk = try source.read(offset: offset, len: 256 * 1024)
                    guard !chunk.isEmpty else { throw SsyncClientError.io }
                    bytes.append(chunk); offset += UInt64(chunk.count)
                    progress?.onProgress(bytesDone: offset, totalBytes: total)
                    self.lock.withLock { self.transferJobs[id]?.bytesDone = offset }
                }
                guard try source.len() == offset else { throw SsyncClientError.io }
                return bytes
            }
            let thumbnail: Data? = switch request.thumbnailPolicy {
            case .none: nil
            case .provided(let data): try await VaultTestSupport.normalizeThumbnail(data)
            case .auto: try await VaultTestSupport.normalizeThumbnail(bytes)
            }
            let outcome = try publish(request: request, bytes: bytes, thumbnail: thumbnail, initial: initial, cancel: cancel)
            return try lock.withLock {
                try requireUnlocked(); guard initial === epoch else { throw SsyncClientError.locked }
                transferJobs[id]?.state = .done; transferJobs[id]?.bytesDone = UInt64(bytes.count)
                transferJobs[id]?.nodeID = outcome.node.id; transferJobs[id]?.error = nil
                return try currentJob(id)
            }
        } catch {
            if scoped && initial.isCancelled() { throw SsyncClientError.locked }
            return try settleFailed(id, error: error, scoped: scoped)
        }
    }

    private func settleFailed(_ id: UInt64, error: Error, scoped: Bool = false) throws -> VaultTransferJob {
        let job = try lock.withLock {
            try requireUnlocked()
            guard transferJobs[id] != nil else { throw SsyncClientError.notFound }
            let cancelled = (error as? SsyncClientError) == .cancelled
            // A policy block or a server `upload_busy` deferral suspends the row: it stays
            // queued in Core for the next admission (nothing was committed).
            let suspended: Bool
            if case .uploadBusy = error as? SsyncClientError { suspended = true }
            else { suspended = (error as? SsyncClientError) == .policyBlocked }
            transferJobs[id]?.state = suspended || (scoped && cancelled) ? .queued : cancelled ? .cancelled : .failed
            transferJobs[id]?.error = (error as? SsyncClientError)?.message ?? SsyncClientError.internalError.message
            return try currentJob(id)
        }
        if scoped && job.state == .queued { throw error }
        return job
    }

    private func currentJob(_ id: UInt64) throws -> VaultTransferJob {
        guard let job = transferJobs[id] else { throw SsyncClientError.notFound }
        return VaultTransferJob(id: id, kind: .upload, state: job.state, parentID: job.request.parentID, name: job.request.name,
                                size: job.request.size, bytesDone: job.bytesDone, nodeID: job.nodeID, error: job.error)
    }

    public func setActiveFolder(_ folderID: String?) async throws {
        record("setActiveFolder")
        try await withSession {
            if let folderID, folderID != VaultNode.rootID {
                guard let node = nodes[folderID] else { throw SsyncClientError.notFound }
                guard node.kind == .dir else { throw SsyncClientError.invalidArgument }
            }
            activeFolderID = folderID
        }
    }

    public func activeFolder() async throws -> String? { record("activeFolder"); return try await withSession { activeFolderID } }

    public func setTransferPolicy(_ policy: VaultTransferPolicy) async throws {
        record("setTransferPolicy")
        guard policy.isValid else { throw SsyncClientError.invalidArgument }
        try await withSession { transferPolicy = policy }
    }

    public func setNetworkClass(_ network: VaultNetworkClass) async throws {
        record("setNetworkClass"); try await withSession { networkClass = network }
    }

    public func transferPolicyBlock() async throws -> VaultPolicyBlock? {
        record("transferPolicyBlock"); return try await withSession { policyBlock() }
    }

    /// Core's precedence: pause, then network (offline always; unknown/cellular when
    /// Wi-Fi/LAN-only), then schedule.
    private func policyBlock() -> VaultPolicyBlock? {
        if transferPolicy.paused { return .paused }
        switch networkClass {
        case .offline: return .network
        case .unknown, .cellular: if transferPolicy.wifiLanOnly { return .network }
        case .wifi, .lan: break
        }
        if !transferPolicy.windows.isEmpty {
            // Without an injected clock a window always blocks.
            guard let minute = utcMinuteSource else { return .schedule }
            return transferPolicy.scheduleBlock(utcMinute: minute())
        }
        return nil
    }

    // MARK: Phase 2 storage maintenance

    public func storageFeatures() async throws -> VaultStorageFeatures? {
        record("storageFeatures"); return try await withSession { knobs.storageFeatures }
    }

    public func publishCheckpoint() async throws -> VaultPublishOutcome {
        record("publishCheckpoint"); try requireWritable()
        return try await withSession {
            if let result = knobs.publishCheckpointResult { return result }
            guard knobs.storageFeatures?.checkpoint == true else { return .unsupported }
            return .published(seq: sequence, etag: "\"fake-\(sequence)\"")
        }
    }

    public func setCheckpointTrust(_ allow: Bool) async throws {
        record("setCheckpointTrust(\(allow))")
        if !allow { lock.withLock { knobs.checkpointTrust = false }; return }
        try await withSession { knobs.checkpointTrust = true }
    }

    public func checkpointTrust() async throws -> Bool { lock.withLock { knobs.checkpointTrust } }

    public func gcLivePreview() async throws -> VaultGcLivePreview {
        record("gcLivePreview")
        return try await withSession { knobs.gcLivePreviewResult ?? VaultGcLivePreview(liveIds: UInt64(contents.count), cursor: sequence) }
    }

    public func gcDeclare() async throws -> VaultGcInspection {
        record("gcDeclare"); try requireWritable()
        return try await withSession {
            if let result = knobs.gcDeclareResult { return result }
            guard knobs.storageFeatures?.gc != nil else { return .unsupported }
            let live = UInt64(contents.count), digest = String(repeating: "d", count: 64)
            let status = VaultGcStatus(plan: "fake-plan", state: "declared", head: sequence, epoch: 1, markedIds: live,
                                       candidateIds: 0, candidateBytes: 0, sweepable: false, reason: "legacy_v1")
            return .done(VaultGcReport(plan: "fake-plan", state: "declared", head: sequence, declaredIds: live, pages: 1, digest: digest, status: status))
        }
    }

    public func managedSweepPending() async throws -> [VaultManagedSweepPending] {
        record("managedSweepPending"); return try await withSession { knobs.managedSweepPendingList }
    }

    public func managedSweepPreview() async throws -> VaultManagedPreview {
        record("managedSweepPreview")
        return try await withSession {
            knobs.managedSweepPreviewResult ?? .done(VaultManagedSweepManifest(manifest: String(repeating: "a", count: 64), sealedAt: 1_700_000_000))
        }
    }

    public func managedSweepConfirm(manifest: String, cancel: VaultCancellationToken) async throws -> VaultManagedSweepOutcome {
        record("managedSweepConfirm"); try requireWritable()
        let (initial, delay) = try lock.withLock { try requireUnlocked(); return (epoch, knobs.managedSweepConfirmDelayNanos) }
        if delay > 0 {
            let deadline = DispatchTime.now().uptimeNanoseconds + delay
            while DispatchTime.now().uptimeNanoseconds < deadline {
                if cancel.isCancelled() || initial.isCancelled() { throw SsyncClientError.cancelled }
                try? await Task.sleep(nanoseconds: 2_000_000)
            }
        }
        return try await withSession {
            guard epoch === initial, !cancel.isCancelled() else { throw SsyncClientError.cancelled }
            knobs.managedSweepPendingList.removeAll { $0.manifest == manifest }
            return knobs.managedSweepConfirmResult ?? .done(VaultManagedSweepReceipt(manifest: manifest, request: String(repeating: "b", count: 64), reclaimedAt: 1_700_000_100))
        }
    }

    public func managedSweepCancel(manifest: String) async throws -> VaultManagedSweepPending {
        record("managedSweepCancel")
        return try await withSession {
            guard let index = knobs.managedSweepPendingList.firstIndex(where: { $0.manifest == manifest }) else { throw SsyncClientError.notFound }
            return knobs.managedSweepPendingList.remove(at: index)
        }
    }

    // MARK: Test introspection

    /// Current transfer limits recorded by `setTransferLimits`.
    public var recordedTransferLimits: (upload: UInt64, download: UInt64) {
        lock.withLock { transferLimits }
    }

    /// All nodes currently stored (test inspection).
    public var allNodes: [VaultNode] {
        lock.withLock { Array(nodes.values) }
    }

    /// Content bytes for a node (test inspection).
    public func content(for id: String) -> Data? {
        lock.withLock { contents[id] }
    }

    /// Force-creates a node with content (test setup convenience).
    public func insertNode(_ node: VaultNode, content: Data? = nil) {
        lock.withLock {
            nodes[node.id] = node
            if let content { contents[node.id] = content }
            sequence += 1; versions[node.id] = sequence
            recordVersionLocked(node, seq: sequence, data: content ?? contents[node.id], thumb: thumbs[node.id])
        }
    }

    // MARK: Trash & Version History

    public func versionHistoryLimit() async throws -> UInt32 {
        try await withSession { historyLimit }
    }

    public func setVersionHistoryLimit(_ limit: UInt32) async throws {
        guard (VersionHistoryLimits.minVersions...VersionHistoryLimits.maxVersions).contains(limit) else {
            throw SsyncClientError.invalidArgument
        }
        try await withSession { historyLimit = limit }
    }

    public func trashNodes(ids: [String]) async throws -> UInt64 {
        try requireWritable()
        guard !ids.isEmpty else { throw SsyncClientError.invalidArgument }
        return try await withSession {
            var uniqueIDs: [String] = []
            var seen = Set<String>()
            for id in ids {
                guard id != VaultNode.rootID, nodes[id] != nil else { throw SsyncClientError.notFound }
                if seen.insert(id).inserted {
                    uniqueIDs.append(id)
                }
            }
            let topLevelIDs = uniqueIDs.filter { id in
                var currentParent = nodes[id]?.parentID
                while let pid = currentParent, pid != VaultNode.rootID {
                    if seen.contains(pid) { return false }
                    currentParent = nodes[pid]?.parentID
                }
                return true
            }
            var count: UInt64 = 0
            for id in topLevelIDs {
                guard let node = nodes[id] else { continue }
                let origPath = parentPathLocked(node.parentID)
                var subtree: [String: VaultNode] = [:]
                for subID in subtreeIDs(id) {
                    if let sub = nodes.removeValue(forKey: subID) {
                        subtree[subID] = sub
                    }
                    pinned.remove(subID)
                }
                sequence += 1
                let item = VaultTrashItem(
                    node: node, originalParentID: node.parentID, originalParentPath: origPath,
                    trashedSeq: sequence, trashedAtMs: Int64(sequence * 1000))
                trashedNodes[id] = (item, subtree)
                count += 1
            }
            return count
        }
    }

    public func trashCount() async throws -> UInt64 {
        try await withSession { UInt64(trashedNodes.count) }
    }

    public func listTrash(offset: UInt32, limit: UInt32) async throws -> [VaultTrashItem] {
        try await withSession {
            let sorted = trashedNodes.values.map(\.item).sorted {
                if $0.trashedSeq != $1.trashedSeq { return $0.trashedSeq > $1.trashedSeq }
                return $0.node.displayName < $1.node.displayName
            }
            let start = Int(offset)
            guard start < sorted.count, limit > 0 else { return [] }
            return Array(sorted[start..<min(sorted.count, start + Int(limit))])
        }
    }

    public func restoreTrashNodes(ids: [String]) async throws -> [VaultNode] {
        try requireWritable()
        guard !ids.isEmpty else { throw SsyncClientError.invalidArgument }
        return try await withSession {
            var out: [VaultNode] = []
            for id in ids {
                guard let entry = trashedNodes.removeValue(forKey: id) else { throw SsyncClientError.notFound }
                let targetParent = (entry.item.originalParentID == VaultNode.rootID || nodes[entry.item.originalParentID]?.kind == .dir)
                    ? entry.item.originalParentID : VaultNode.rootID
                let safeName = Self.uniqueName(entry.item.node.name, siblings: children(of: targetParent).map(\.name))
                sequence += 1
                for (subID, subNode) in entry.subtree where subID != id {
                    nodes[subID] = subNode
                }
                let restored = VaultNode(
                    id: entry.item.node.id, parentID: targetParent, name: safeName, displayName: safeName,
                    kind: entry.item.node.kind, size: entry.item.node.size, mtimeMs: entry.item.node.mtimeMs,
                    mime: entry.item.node.mime, width: entry.item.node.width, height: entry.item.node.height,
                    durationMs: entry.item.node.durationMs, takenAtMs: entry.item.node.takenAtMs,
                    hasThumb: entry.item.node.hasThumb)
                nodes[id] = restored
                versions[id] = sequence
                out.append(restored)
            }
            return out
        }
    }

    public func purgeTrashNodes(ids: [String]) async throws -> UInt64 {
        try requireWritable()
        guard !ids.isEmpty else { throw SsyncClientError.invalidArgument }
        return try await withSession {
            var count: UInt64 = 0
            for id in ids {
                guard let entry = trashedNodes.removeValue(forKey: id) else { throw SsyncClientError.notFound }
                sequence += 1
                for (_, subNode) in entry.subtree {
                    let verCount = UInt32(max(1, min(Int(historyLimit), versionLog[subNode.id]?.count ?? 1)))
                    purgedNodes[subNode.id] = VaultDeletedNode(
                        id: subNode.id, name: subNode.displayName, kind: subNode.kind, size: subNode.size,
                        mtimeMs: subNode.mtimeMs, deletedSeq: sequence, deletedAtMs: Int64(sequence * 1000),
                        deviceName: configured?.deviceName ?? "iOS",
                        originalParentID: subNode.id == id ? entry.item.originalParentID : subNode.parentID,
                        originalParentPath: subNode.id == id ? entry.item.originalParentPath : parentPathLocked(subNode.parentID),
                        versionCount: verCount)
                    contents.removeValue(forKey: subNode.id)
                    thumbs.removeValue(forKey: subNode.id)
                }
                count += 1
            }
            return count
        }
    }

    public func emptyTrash() async throws -> UInt64 {
        try requireWritable()
        let ids = lock.withLock { Array(trashedNodes.keys) }
        if ids.isEmpty { return try await withSession { 0 } }
        return try await purgeTrashNodes(ids: ids)
    }

    public func listNodeVersions(id: String) async throws -> [VaultNodeVersion] {
        try await withSession {
            let lifecycle: VaultNodeLifecycle
            if nodes[id] != nil {
                lifecycle = .live
            } else if trashedNodes[id] != nil || trashedNodes.values.contains(where: { $0.subtree[id] != nil }) {
                lifecycle = .trashed
            } else if purgedNodes[id] != nil {
                lifecycle = .purged
            } else {
                throw SsyncClientError.notFound
            }
            let raw = (versionLog[id] ?? []).sorted { $0.versionSeq > $1.versionSeq }
            let capped = Array(raw.prefix(Int(historyLimit)))
            if capped.isEmpty, let node = nodes[id] ?? trashedNodes[id]?.item.node {
                return [
                    VaultNodeVersion(
                        nodeID: id, versionSeq: versions[id] ?? 1, name: node.displayName,
                        parentID: node.parentID, parentPath: parentPathLocked(node.parentID),
                        kind: node.kind, size: node.size, mtimeMs: node.mtimeMs, createdAtMs: node.mtimeMs,
                        deviceName: configured?.deviceName ?? "iOS", hasThumb: node.hasThumb,
                        isCurrentHead: lifecycle == .live, lifecycle: lifecycle)
                ]
            }
            return capped.enumerated().map { idx, snap in
                let hashHex = snap.data.map { ssyncBlake3Digest($0).map { String(format: "%02x", $0) }.joined() } ?? ""
                return VaultNodeVersion(
                    nodeID: id, versionSeq: snap.versionSeq, sourceSeq: snap.versionSeq, sourceOp: 0,
                    name: snap.name, parentID: snap.parentID, parentPath: parentPathLocked(snap.parentID),
                    kind: snap.kind, size: snap.size, mtimeMs: snap.mtimeMs, createdAtMs: snap.mtimeMs,
                    deviceName: configured?.deviceName ?? "iOS", contentHashHex: hashHex,
                    hasThumb: snap.thumb != nil, isCurrentHead: lifecycle == .live && idx == 0,
                    lifecycle: lifecycle)
            }
        }
    }

    public func deletedNodeCount(parentId: String?) async throws -> UInt64 {
        try await withSession {
            if let parentId {
                return UInt64(purgedNodes.values.filter { $0.originalParentID == parentId }.count)
            }
            return UInt64(purgedNodes.count)
        }
    }

    public func listDeletedNodes(
        parentId: String?, query: String?, offset: UInt32, limit: UInt32
    ) async throws -> [VaultDeletedNode] {
        try await withSession {
            let needle = query?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            var matches = Array(purgedNodes.values)
            if let parentId {
                matches = matches.filter { $0.originalParentID == parentId }
            }
            if !needle.isEmpty {
                matches = matches.filter { $0.name.localizedCaseInsensitiveContains(needle) }
            }
            matches.sort {
                if $0.deletedSeq != $1.deletedSeq { return $0.deletedSeq > $1.deletedSeq }
                return $0.name < $1.name
            }
            let start = Int(offset)
            guard start < matches.count, limit > 0 else { return [] }
            return Array(matches[start..<min(matches.count, start + Int(limit))]).map { item in
                var copy = item
                copy.versionCount = min(copy.versionCount, historyLimit)
                return copy
            }
        }
    }

    public func restoreNodeVersion(id: String, versionSeq: UInt64) async throws -> VaultNode {
        try requireWritable()
        return try await withSession {
            let snaps = versionLog[id] ?? []
            guard let snap = snaps.first(where: { $0.versionSeq == versionSeq }) else {
                throw SsyncClientError.notFound
            }
            let wasLive = nodes[id] != nil
            if let trashed = trashedNodes.removeValue(forKey: id) {
                for (subID, subNode) in trashed.subtree where subID != id {
                    nodes[subID] = subNode
                }
            }
            for ancestorID in Array(trashedNodes.keys) {
                trashedNodes[ancestorID]?.subtree.removeValue(forKey: id)
            }
            let purged = purgedNodes.removeValue(forKey: id)
            var destParent = wasLive ? (nodes[id]?.parentID ?? snap.parentID) : (purged?.originalParentID ?? snap.parentID)
            if destParent != VaultNode.rootID && nodes[destParent] == nil {
                if let purgedParent = purgedNodes.removeValue(forKey: destParent) {
                    let parentParent = (purgedParent.originalParentID == VaultNode.rootID || nodes[purgedParent.originalParentID]?.kind == .dir)
                        ? purgedParent.originalParentID : VaultNode.rootID
                    let revivedDir = VaultNode(
                        id: purgedParent.id, parentID: parentParent, name: purgedParent.name,
                        displayName: purgedParent.name, kind: .dir, mtimeMs: purgedParent.mtimeMs)
                    nodes[revivedDir.id] = revivedDir
                } else {
                    destParent = VaultNode.rootID
                }
            }
            let desiredName = wasLive ? (nodes[id]?.name ?? snap.name) : snap.name
            let siblings = children(of: destParent).filter { $0.id != id }.map(\.name)
            let safeName = Self.uniqueName(desiredName, siblings: siblings)
            sequence += 1
            let restored = VaultNode(
                id: id, parentID: destParent, name: safeName, displayName: safeName, kind: snap.kind,
                size: snap.size, mtimeMs: snap.mtimeMs, mime: snap.mime, hasThumb: snap.thumb != nil)
            nodes[id] = restored
            if let data = snap.data { contents[id] = data }
            if let thumb = snap.thumb { thumbs[id] = thumb }
            versions[id] = sequence
            recordVersionLocked(restored, seq: sequence, data: snap.data, thumb: snap.thumb)
            return restored
        }
    }

    public func openNodeVersion(id: String, versionSeq: UInt64) async throws -> any VaultByteReader {
        try await withSession {
            guard let snap = (versionLog[id] ?? []).first(where: { $0.versionSeq == versionSeq }),
                  snap.kind == .file, let data = snap.data else {
                throw SsyncClientError.notFound
            }
            return FakeByteReader(bytes: data, sequence: snap.versionSeq, epoch: epoch)
        }
    }

    public func readNodeVersionRange(id: String, versionSeq: UInt64, offset: UInt64, len: UInt32) async throws -> Data {
        try await openNodeVersion(id: id, versionSeq: versionSeq).read(offset: offset, len: len)
    }

    public func nodeVersionThumbnail(id: String, versionSeq: UInt64) async throws -> Data? {
        try await withSession {
            (versionLog[id] ?? []).first(where: { $0.versionSeq == versionSeq })?.thumb
        }
    }
}

extension FakeVaultClient: RedactedDiagnostics {}
extension FakeByteReader: RedactedDiagnostics {}
