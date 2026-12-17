// Keychain-backed session key store for iOS.
//
// The 32-byte session key lives in the data-protection Keychain under the service
// `io.acaz.ssync.ios.session`, accessible `kSecAttrAccessibleWhenUnlockedThisDeviceOnly`, gated by
// `SecAccessControl` with `.biometryCurrentSet` (falling back to `.userPresence` when no biometrics
// are enrolled). A `lockedMark` in `AppPreferences` revokes the session even when the Keychain
// delete fails; the delete is retried on the next start.
import Foundation
import LocalAuthentication
import Security
import CryptoKit

/// Keychain backend: one generic-password item gated by `SecAccessControl`.
public final class SecKeychainBackend: KeychainBackend, @unchecked Sendable {
    // @unchecked: all stored properties are immutable.
    public static let defaultService = "io.acaz.ssync.ios.session"
    public let service: String
    public let account: String

    public init(service: String = SecKeychainBackend.defaultService, account: String = "session-key") {
        self.service = service
        self.account = account
    }

    private func baseQuery() -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecUseDataProtectionKeychain as String: true,
        ]
    }

    static func accessFlags(requireBiometry: Bool) -> SecAccessControlCreateFlags {
        requireBiometry ? .biometryCurrentSet : .userPresence
    }

    public func store(_ data: SecretBytes, requireBiometry: Bool, markDomain: Data) throws(SessionKeyStoreError) {
        guard markDomain.count == 32 else { throw .invalidKey }
        _ = delete()
        var cfError: Unmanaged<CFError>?
        let flags = Self.accessFlags(requireBiometry: requireBiometry)
        guard
            let access = SecAccessControlCreateWithFlags(
                nil, kSecAttrAccessibleWhenUnlockedThisDeviceOnly, flags, &cfError)
        else {
            cfError?.release()
            throw .keychain(errSecParam)
        }
        var query = baseQuery()
        query[kSecAttrAccessControl as String] = access
        query[kSecAttrGeneric as String] = markDomain
        query[kSecAttrLabel as String] = "sSync session"
        let status: OSStatus
        do {
            status = try Self.withItemData(data) { borrowed in
                query[kSecValueData as String] = borrowed
                defer { query.removeValue(forKey: kSecValueData as String) }
                return SecItemAdd(query as CFDictionary, nil)
            }
        } catch { throw .invalidKey }
        guard status == errSecSuccess else { throw .keychain(status) }
    }

    func matchesDomain(_ attrs: NSDictionary, _ expected: Data) -> Bool {
        expected.count == 32 && attrs[kSecAttrGeneric] as? Data == expected
    }

    public func read(context: LAContext?, reason: String, expectedMarkDomain: Data) throws(SessionKeyStoreError) -> SecretBytes? {
        var query = baseQuery()
        query[kSecReturnData as String] = true
        query[kSecReturnAttributes as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        if let context {
            context.localizedReason = reason
            query[kSecUseAuthenticationContext as String] = context
        }
        var out: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &out)
        switch status {
        case errSecSuccess:
            // The Swift Security overlay imports this Copy out-parameter as ARC-managed.
            // Never CFRelease/takeRetainedValue on it a second time.
            // Reject before copying any bytes out of Security's immutable result.
            guard let attrs = out as? NSDictionary, matchesDomain(attrs, expectedMarkDomain) else { return nil }
            guard let data = attrs[kSecValueData] as? NSData else { throw .invalidKey }
            return Self.copySecret(data as CFData)
        case errSecItemNotFound:
            return nil
        case errSecUserCanceled:
            throw .userCancelled
        case errSecAuthFailed, errSecInteractionNotAllowed:
            throw .authenticationFailed
        default:
            throw .keychain(status)
        }
    }

    static func withItemData(_ key: SecretBytes, _ add: (NSData) -> OSStatus) throws -> OSStatus {
        try key.withData { borrowed in
            borrowed.withUnsafeBytes { raw in
                guard let base = raw.baseAddress else { return errSecParam }
                return autoreleasepool {
                    add(NSData(bytesNoCopy: UnsafeMutableRawPointer(mutating: base), length: raw.count, freeWhenDone: false))
                }
            }
        }
    }

    static func copySecret(_ data: CFData) -> SecretBytes {
        withExtendedLifetime(data) { SecretBytes(copying: UnsafeRawBufferPointer(start: CFDataGetBytePtr(data), count: CFDataGetLength(data))) }
    }

    public func storedMarkDomain() -> KeychainDomainBinding {
        var query = baseQuery()
        query[kSecReturnAttributes as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        let context = LAContext()
        context.interactionNotAllowed = true
        query[kSecUseAuthenticationContext as String] = context
        var out: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &out)
        if status == errSecItemNotFound { return .absent }
        guard status == errSecSuccess, let attrs = out as? NSDictionary else { return .unreadable }
        guard let digest = attrs[kSecAttrGeneric] as? Data, digest.count == 32 else { return .unbound }
        return .bound(digest)
    }

    public func delete() -> Bool {
        let context = LAContext(); context.interactionNotAllowed = true
        var query = baseQuery(); query[kSecUseAuthenticationContext as String] = context
        let status = SecItemDelete(query as CFDictionary)
        return status == errSecSuccess || status == errSecItemNotFound
    }
}

/// Metadata and item mutations have distinct locks: an interactive read or a stalled
/// SecItemAdd/Delete cannot delay publication of the durable deny mark.
fileprivate final class ItemCoordinator: @unchecked Sendable {
    enum Identity: Hashable { case keychain(String, String) }
    private weak var liveBackend: AnyObject?
    private let isCustom: Bool
    let marks: any MarkStore
    let markIdentity: Data
    var denied = false
    init(_ marks: any MarkStore, _ identity: Data, custom: AnyObject? = nil) {
        self.marks = marks; markIdentity = identity; liveBackend = custom; isCustom = custom != nil
    }
    static func shared(_ id: Identity, marks: any MarkStore, identity: Data, custom: AnyObject?, registry: KeychainSessionStore.ProcessRegistry) -> ItemCoordinator? {
        registry.lock.withLock {
            if let existing = registry.named[id] {
                guard existing.isCustom == (custom != nil), existing.liveBackend == nil || existing.liveBackend === custom else { return nil }
                existing.liveBackend = custom; return existing
            }
            let result = ItemCoordinator(marks, identity, custom: custom); registry.named[id] = result; return result
        }
    }
    let metadata = NSLock(), item = NSLock(), prompts = NSLock()
    var generation = UUID(), staged: UUID?, prompt: LAContext?
    final class Prompt: @unchecked Sendable { let context = LAContext() }
    func cancelPrompt() { prompts.withLock { prompt?.invalidate() } }
}

/// The saved vault session behind biometrics, plus an independent locked mark.
///
/// Rules:
/// - Only the 32-byte session key is stored, never a password, token or recovery key.
/// - `eraseAndMarkLocked` deletes the item and stores the mark; these do not depend on each other.
/// - A mark-only receipt requires the surviving item to be bound to the marked domain.
///   Unbound items cannot be loaded; they require fresh enrollment.
/// - `save` clears the mark only after the item was written.
public final class KeychainSessionStore: SessionKeyStore, @unchecked Sendable {
    // @unchecked: all stored properties are immutable and Sendable or thread-safe.
    public static let lockedMarkKey = "io.acaz.ssync.ios.session.lockedMark"

    private let backend: any KeychainBackend
    private var marks: any MarkStore { owner.marks }
    private let markKey: String
    private let accepted: Bool
    private let canRevoke: Bool
    // Retain the identity box also for value-type custom adapters.
    private let backendIdentity: AnyObject?
    private let probe: any BiometryProbe
    private let owner: ItemCoordinator

    public convenience init(
        backend: any KeychainBackend = SecKeychainBackend(),
        marks: any MarkStore,
        probe: any BiometryProbe = LocalAuthenticationProbe(),
        service: String? = nil, account: String = "session-key"
    ) {
        self.init(backend: backend, marks: marks, probe: probe, service: service, account: account, registry: .shared)
    }

    /// A fresh registry represents a process restart; the Keychain item's binding must survive it.
    final class ProcessRegistry: @unchecked Sendable {
        static let shared = ProcessRegistry()
        fileprivate let lock = NSLock()
        fileprivate var named: [ItemCoordinator.Identity: ItemCoordinator] = [:]
    }
    init(backend: any KeychainBackend, marks: any MarkStore, probe: any BiometryProbe,
         service: String?, account: String, registry: ProcessRegistry) {
        let sec = backend as? SecKeychainBackend
        let service = sec?.service ?? service, account = sec?.account ?? account
        backendIdentity = sec == nil ? backend as AnyObject : nil
        let domain = marks.domainIdentity
        let identity = domain.map { Data(SHA256.hash(data: Data($0.utf8))) } ?? Data()
        let coordinator: ItemCoordinator?
        if let domain, !domain.isEmpty, let service, !service.isEmpty, !account.isEmpty {
            let bound = (marks as? PreferencesMarkStore)?.bound(service: service, account: account)
            coordinator = ItemCoordinator.shared(.keychain(service, account), marks: bound ?? marks, identity: identity,
                                                 custom: backendIdentity, registry: registry)
        } else { coordinator = nil }
        accepted = coordinator?.markIdentity == identity
        canRevoke = coordinator != nil // Same item, conflicting marks: revocation still targets its canonical domain.
        owner = coordinator ?? ItemCoordinator(marks, identity)
        markKey = AppPreferences.denyMarkKey(service: service ?? SecKeychainBackend.defaultService, account: account)
        self.backend = backend
        self.probe = probe
    }

    public var biometryStatus: BiometryStatus { probe.currentStatus() }

    public var isLockedMarkSet: Bool { marks.bool(forKey: markKey) }
    private var denied: Bool { !accepted || owner.denied || isLockedMarkSet }

    public func hasUsableSession() -> Bool {
        owner.item.withLock {
            guard accepted else { return false }
            let (marked, staged) = owner.metadata.withLock { (denied, owner.staged != nil) }
            if marked { if !staged { _ = backend.delete() }; return false }
            return backend.exists(expectedMarkDomain: owner.markIdentity) && owner.metadata.withLock { !denied }
        }
    }

    public func stage(sessionKey: SecretBytes) throws -> UUID {
        guard accepted else { throw SessionKeyStoreError.authenticationFailed }
        guard SessionKeyValidation.isValid(sessionKey) else { throw SessionKeyStoreError.invalidKey }
        let status = probe.currentStatus(), ticket = UUID()
        guard status.canRemember else { throw SessionKeyStoreError.authenticationFailed }
        return try owner.item.withLock {
            try owner.metadata.withLock {
                owner.denied = true; owner.staged = nil; owner.generation = ticket
                guard marks.set(true, forKey: markKey),
                      (marks as? PreferencesMarkStore)?.record(ticket, for: markKey) != false else { throw SessionKeyStoreError.io }
            }
            try backend.store(sessionKey, requireBiometry: status != .devicePasscodeOnly, markDomain: owner.markIdentity)
            return try owner.metadata.withLock {
                guard owner.generation == ticket else { throw SessionKeyStoreError.authenticationFailed }
                owner.staged = ticket; return ticket
            }
        }
    }

    public func commit(_ ticket: UUID) throws {
        try owner.metadata.withLock {
            guard accepted, owner.staged == ticket, owner.generation == ticket,
                  (marks as? PreferencesMarkStore)?.matches(ticket, for: markKey) != false else { throw SessionKeyStoreError.authenticationFailed }
            owner.staged = nil
            guard marks.set(false, forKey: markKey) else { throw SessionKeyStoreError.io }; owner.denied = false
        }
    }

    public func cancelPrompt() { owner.cancelPrompt() }
    public func load(reason: String) async throws -> SecretBytes? {
        let interactive = ItemCoordinator.Prompt()
        guard owner.prompts.withLock({ if owner.prompt != nil { return false }; owner.prompt = interactive.context; return true }) else { return nil }
        defer { owner.prompts.withLock { owner.prompt = nil } }
        return try await withTaskCancellationHandler {
            let result: SecretBytes? = try await BlockingIO.prompt.run { [self] in
                guard let start = owner.metadata.withLock({ denied ? nil : owner.generation }),
                      let key = try backend.read(context: interactive.context, reason: reason, expectedMarkDomain: owner.markIdentity) else { return nil }
                guard owner.metadata.withLock({ start == owner.generation && !denied }) else { key.wipe(); return nil }
                guard SessionKeyValidation.isValid(key) else {
                    key.wipe(); owner.item.withLock { if owner.metadata.withLock({ start == owner.generation }) { _ = backend.delete() } }
                    throw SessionKeyStoreError.invalidKey
                }
                return key
            }
            if Task.isCancelled { result?.wipe(); throw CancellationError() }
            return result
        } onCancel: { interactive.context.invalidate() }
    }

    struct Revocation: Sendable { let revision: UUID, marked: Bool }

    func markForRevocation() -> Revocation {
        let revision = UUID()
        guard canRevoke else { return Revocation(revision: revision, marked: false) }
        let marked = owner.metadata.withLock {
            owner.denied = true; owner.generation = revision; owner.staged = nil
            let result = marks.set(true, forKey: markKey)
            _ = (marks as? PreferencesMarkStore)?.record(revision, for: markKey)
            return result
        }
        cancelPrompt()
        return Revocation(revision: revision, marked: marked)
    }

    func finishRevocation(_ ticket: Revocation) -> SessionEraseOutcome {
        guard canRevoke else { return SessionEraseOutcome(keyErased: false, lockedMarkStored: false) }
        return owner.item.withLock {
            guard owner.metadata.withLock({ owner.generation == ticket.revision }) else {
                return SessionEraseOutcome(keyErased: false, lockedMarkStored: false)
            }
            if backend.delete() { return SessionEraseOutcome(keyErased: true, lockedMarkStored: ticket.marked) }
            // On a cold attach the coordinator knows our domain, not necessarily the item's.
            let binding = backend.storedMarkDomain()
            return SessionEraseOutcome(keyErased: false, lockedMarkStored: ticket.marked && binding == .bound(owner.markIdentity))
        }
    }

    @discardableResult
    public func eraseAndMarkLocked() -> SessionEraseOutcome {
        finishRevocation(markForRevocation())
    }

    func discardStaged(_ ticket: UUID) {
        owner.item.withLock {
            let ownsItem = owner.metadata.withLock {
                guard owner.staged == ticket else { return false }
                owner.staged = nil; return true
            }
            if ownsItem { _ = backend.delete() }
        }
    }
}

/// `MarkStore` over `AppPreferences` (the locked mark is non-sensitive state).
public struct PreferencesMarkStore: MarkStore, @unchecked Sendable {
    // @unchecked: AppPreferences is thread-safe.
    public static let lockedMarkKey = KeychainSessionStore.lockedMarkKey
    private let preferences: AppPreferences

    private var legacyKeys: [String] = []
    fileprivate func bound(service: String, account: String) -> Self {
        var copy = self
        copy.legacyKeys = [AppPreferences.legacyNulDenyKey(service: service, account: account),
                           AppPreferences.legacyFramedDenyKey(service: service, account: account)]
        return copy
    }

    public init(preferences: AppPreferences) {
        self.preferences = preferences
    }

    public var domainIdentity: String? { preferences.suiteName }
    fileprivate func record(_ ticket: UUID, for key: String) -> Bool { preferences.persistGeneration(ticket, for: key) }
    fileprivate func matches(_ ticket: UUID, for key: String) -> Bool { preferences.enrollmentGeneration(for: key) == ticket }

    public func bool(forKey key: String) -> Bool {
        AppPreferences.isDenyKey(key) && preferences.denied(key, legacyKeys: legacyKeys)
    }

    public func set(_ value: Bool, forKey key: String) -> Bool {
        preferences.persistDeny(value, key: key)
    }
}
