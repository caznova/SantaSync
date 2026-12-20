import CryptoKit
import Darwin
import Foundation

/// Persistent, vault-keyed identity receipt, not a source path or bookmark. Re-selection is
/// deliberate: provider capabilities are never silently reacquired. Missing/corrupt receipts
/// fail closed for restored jobs (including a crash between enqueue and receipt creation).
/// Only a MAC of the exact inode/version and job ID reaches disk, under the protected vault
/// root. The vault's existing erase operation owns these receipts too.
struct DurableSourceIdentity: Sendable {
    let directory: AnchoredDirectory

    func removeAll() throws {
        try directory.verify()
        var removed = false
        for name in try directory.entries() where Self.isReceiptName(name) {
            guard let identity = try directory.entry(name), try directory.remove(name, identity: identity) else { throw SsyncClientError.io }
            removed = true
        }
        if removed { try synchronizeDirectory() }
        try directory.verify()
    }

    static func leaf(_ job: UInt64) -> String { "upload-source-\(job).mac" }

    /// Final receipts and their crash-left atomic-publication siblings are owned data.
    static func isReceiptName(_ name: String) -> Bool { receiptJobID(name) != nil }

    static func receiptJobID(_ name: String) -> UInt64? {
        let finalPrefix = "upload-source-"
        if name.hasPrefix(finalPrefix), name.hasSuffix(".mac") {
            return UInt64(name.dropFirst(finalPrefix.count).dropLast(".mac".count))
        }
        let temporaryPrefix = ".upload-source-"
        guard name.hasPrefix(temporaryPrefix),
              let marker = name.range(of: ".mac.tmp-", options: .backwards) else { return nil }
        let job = name[name.index(name.startIndex, offsetBy: temporaryPrefix.count)..<marker.lowerBound]
        let uuid = name[marker.upperBound...]
        guard UUID(uuidString: String(uuid)) != nil else { return nil }
        return UInt64(job)
    }

    private func synchronizeDirectory() throws {
        let fd = openat(directory.fd, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC)
        guard fd >= 0 else { throw SsyncClientError.io }
        defer { close(fd) }
        guard fsync(fd) == 0 else { throw SsyncClientError.io }
    }

    /// Forgets one job's receipt once Core no longer holds the job (Clear Finished).
    func remove(job: UInt64) throws {
        try directory.verify()
        var removed = false
        for name in try directory.entries() where Self.receiptJobID(name) == job {
            guard let identity = try directory.entry(name), try directory.remove(name, identity: identity) else { throw SsyncClientError.io }
            removed = true
        }
        if removed { try synchronizeDirectory() }
        try directory.verify()
    }

    func removeOrphans(activeJobIDs: Set<UInt64>, beforeRemove: (UInt64) throws -> Void = { _ in }) throws {
        try directory.verify()
        var removed = false
        for name in try directory.entries() {
            guard let job = Self.receiptJobID(name), !activeJobIDs.contains(job) else { continue }
            try beforeRemove(job)
            guard let identity = try directory.entry(name), try directory.remove(name, identity: identity) else {
                throw SsyncClientError.io
            }
            removed = true
        }
        if removed { try synchronizeDirectory() }
        try directory.verify()
    }

    func bind(job: UInt64, pin: PinnedUploadSource, key: SecretBytes, restored: Bool) throws {
        try directory.verify()
        _ = try FileHandleByteSource(pinned: pin).len()
        let payload: Data
        if let logicalIdentity = pin.logicalIdentity, !logicalIdentity.isEmpty {
            payload = Data("ssync-ios-source-logical-v1:\(job):\(pin.size):\(logicalIdentity)".utf8)
        } else {
            let encoder = JSONEncoder(); encoder.outputFormatting = .sortedKeys
            var raw = Data("ssync-ios-source-v1:\(job):".utf8)
            raw.append(try encoder.encode(pin.version))
            payload = raw
        }
        let (subkey, receipt) = try key.withData { secret -> (SymmetricKey, Data) in
            // Domain-separated subkey: the vault master key never MACs host data directly.
            let subkey = HKDF<SHA256>.deriveKey(inputKeyMaterial: SymmetricKey(data: secret),
                                                info: Data("ssync-ios/upload-source-receipt/v1".utf8), outputByteCount: 32)
            return (subkey, Data(HMAC<SHA256>.authenticationCode(for: payload, using: subkey)))
        }
        let name = Self.leaf(job)
        if try directory.entry(name) != nil {
            let fd = openat(directory.fd, name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
            guard fd >= 0 else { throw SsyncClientError.io }
            let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
            guard try FileVersion(fd: fd).size == 32,
                  let existingBytes = try handle.read(upToCount: 33),
                  existingBytes.count == 32,
                  HMAC<SHA256>.isValidAuthenticationCode(existingBytes, authenticating: payload, using: subkey) else {
                throw SsyncClientError.conflict
            }
            try directory.verify()
            return
        }
        guard !restored else { throw SsyncClientError.missingFile }
        let tempName = ".\(name).tmp-\(UUID().uuidString)"
        let leaf = try OwnedLeaf(parent: directory, name: tempName)
        do {
            #if os(iOS) && !targetEnvironment(simulator)
            // Simulator has no device data protection (F_SETPROTECTIONCLASS fails with
            // EPERM). Keep the fd-anchored, fail-closed check on physical iOS devices;
            // simulator/host runs qualify the MAC/atomic receipt, not data protection.
            // Anchor protection class on the open fd before writing receipt bytes.
            guard fcntl(leaf.handle.fileDescriptor, F_SETPROTECTIONCLASS, 1) == 0,
                  fcntl(leaf.handle.fileDescriptor, F_GETPROTECTIONCLASS) == 1 else {
                throw SsyncClientError.io
            }
            #endif
            try leaf.handle.write(contentsOf: receipt)
            try leaf.handle.synchronize()
            guard renameat(directory.fd, tempName, directory.fd, name) == 0 else { throw SsyncClientError.io }
            let syncFD = openat(directory.fd, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC)
            guard syncFD >= 0 else { throw SsyncClientError.io }
            defer { close(syncFD) }
            guard fsync(syncFD) == 0 else { throw SsyncClientError.io }
            try directory.verify()
        } catch {
            try? leaf.remove()
            try? synchronizeDirectory()
            throw error
        }
    }
}
