#if !(SSYNC_QUEUE_UI_FIXTURE || SSYNC_RECOVERY_UI_FIXTURE)
import Foundation
import LocalAuthentication
import Security
import Synchronization

/// A keychain item read result. `userProtected` is false for the login Keychain fallback
/// item, which has no `SecAccessControl` and therefore hands over its bytes without any system
/// prompt; `KeychainSessionStore` never returns such bytes without an explicit user confirmation.
public struct KeychainItem: Sendable {
    public let data: Data
    public let userProtected: Bool
    public init(data: Data, userProtected: Bool) {
        self.data = data
        self.userProtected = userProtected
    }
}

/// Low level Keychain access, abstracted so the session logic can be tested without a Keychain.
public protocol KeychainBackend: Sendable {
    /// Adds the item, replacing an existing one.
    func store(_ data: Data, requireBiometry: Bool) throws(SessionKeyStoreError)
    /// Reads the item, letting the system prompt with `context`. Nil when absent.
    func read(context: LAContext?, reason: String) throws(SessionKeyStoreError) -> KeychainItem?
    /// True when the item exists. Never prompts.
    func exists() -> Bool
    /// Deletes the item; succeeds when it is absent.
    func delete() -> Bool
}

/// Small key/value store for the locked mark, abstracted for tests.
public protocol MarkStore: Sendable {
    func bool(forKey key: String) -> Bool
    /// Returns true when the value was written and reads back.
    func set(_ value: Bool, forKey key: String) -> Bool
}

public struct UserDefaultsMarkStore: MarkStore, @unchecked Sendable {
    // UserDefaults is thread safe.
    let defaults: UserDefaults
    public init(defaults: UserDefaults = .standard) { self.defaults = defaults }
    public func bool(forKey key: String) -> Bool { defaults.bool(forKey: key) }
    public func set(_ value: Bool, forKey key: String) -> Bool {
        defaults.set(value, forKey: key)
        return defaults.bool(forKey: key) == value
    }
}

/// Decides whether Touch ID is available. Abstracted for tests.
public protocol BiometryProbe: Sendable {
    func currentStatus() -> BiometryStatus
    /// Asks the user to confirm with Touch ID or the Mac password. Used only for the legacy-Keychain fallback.
    func confirmUser(reason: String) async throws(SessionKeyStoreError)
}

public struct LocalAuthenticationProbe: BiometryProbe {
    public init() {}

    public func currentStatus() -> BiometryStatus {
        let ctx = LAContext()
        var error: NSError?
        if ctx.canEvaluatePolicy(.deviceOwnerAuthenticationWithBiometrics, error: &error), ctx.biometryType == .touchID
            || ctx.biometryType == .opticID || ctx.biometryType == .faceID
        {
            return .touchID
        }
        if LAContext().canEvaluatePolicy(.deviceOwnerAuthentication, error: nil) { return .devicePasscodeOnly }
        return .unavailable
    }

    public func confirmUser(reason: String) async throws(SessionKeyStoreError) {
        let ctx = LAContext()
        do {
            let ok = try await ctx.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason)
            if !ok { throw SessionKeyStoreError.authenticationFailed }
        } catch let e as LAError where e.code == .userCancel || e.code == .appCancel || e.code == .systemCancel {
            throw .userCancelled
        } catch {
            throw .authenticationFailed
        }
    }
}

/// Keychain backend: a generic password item gated by `SecAccessControl`.
///
/// The item lives in the data protection Keychain with `kSecAttrAccessibleWhenUnlockedThisDeviceOnly` and
/// `.biometryCurrentSet` (or `.userPresence` when the Mac has no Touch ID). A development build without a
/// `keychain-access-groups` entitlement (ad-hoc signed) cannot use the data protection Keychain
/// (`errSecMissingEntitlement`) and may fall back to the login Keychain; shipping builds fail closed instead
/// and never store an item without access control. Every read that lands on the login Keychain fallback is
/// reported as `userProtected: false`, and `KeychainSessionStore` demands an explicit `LAContext`
/// confirmation before returning those bytes — on every start, including cold restarts.
public final class SecKeychainBackend: KeychainBackend, @unchecked Sendable {
    // @unchecked: `usesLegacy` is guarded by a Mutex; everything else is immutable.
    public static let defaultService = "io.acaz.ssync.mac.session"
    public let service: String
    public let account: String
    /// Set by the most recent `store()`. Never consulted for security decisions: a cold restart
    /// resets it, so the read gate in `KeychainSessionStore.load` decides from the tier each read
    /// actually hit instead.
    private let legacy = Mutex<Bool?>(nil)

    public static func accountName(forSlotID slotID: String) -> String {
        slotID == HostInstanceSlot.defaultID ? "session-key" : "session-key.\(slotID)"
    }

    public init(service: String = SecKeychainBackend.defaultService, account: String = "session-key") {
        self.service = service
        self.account = account
    }

    /// True when the last store went to the login Keychain because the data protection Keychain is not
    /// available to this build. Informational only; see `legacy`.
    public var usesLegacyKeychain: Bool { legacy.withLock { $0 ?? false } }

    private func baseQuery(dataProtection: Bool) -> [String: Any] {
        var q: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        if dataProtection { q[kSecUseDataProtectionKeychain as String] = true }
        return q
    }

    public func store(_ data: Data, requireBiometry: Bool) throws(SessionKeyStoreError) {
        _ = delete()
        var cfError: Unmanaged<CFError>?
        let flags: SecAccessControlCreateFlags = requireBiometry ? .biometryCurrentSet : .userPresence
        guard
            let access = SecAccessControlCreateWithFlags(
                nil, kSecAttrAccessibleWhenUnlockedThisDeviceOnly, flags, &cfError)
        else {
            cfError?.release()
            throw .keychain(errSecParam)
        }
        var q = baseQuery(dataProtection: true)
        q[kSecAttrAccessControl as String] = access
        q[kSecValueData as String] = data
        q[kSecAttrLabel as String] = "sSync session"
        var status = SecItemAdd(q as CFDictionary, nil)
        #if DEBUG
        // Development-only fallback for ad-hoc signed builds: the login Keychain item has no
        // access control, so its reads must (and do) demand explicit user confirmation.
        if status == errSecMissingEntitlement {
            var lq = baseQuery(dataProtection: false)
            lq[kSecValueData as String] = data
            lq[kSecAttrLabel as String] = "sSync session"
            lq[kSecAttrAccessible as String] = kSecAttrAccessibleWhenUnlockedThisDeviceOnly
            status = SecItemAdd(lq as CFDictionary, nil)
            if status == errSecSuccess { legacy.withLock { $0 = true } }
        } else if status == errSecSuccess {
            legacy.withLock { $0 = false }
        }
        #else
        // Shipping builds fail closed on `errSecMissingEntitlement`: a session key is never
        // written outside the data protection Keychain without access control.
        if status == errSecSuccess { legacy.withLock { $0 = false } }
        #endif
        guard status == errSecSuccess else { throw .keychain(status) }
    }

    public func read(context: LAContext?, reason: String) throws(SessionKeyStoreError) -> KeychainItem? {
        for dataProtection in [true, false] {
            var q = baseQuery(dataProtection: dataProtection)
            q[kSecReturnData as String] = true
            q[kSecMatchLimit as String] = kSecMatchLimitOne
            if let context {
                context.localizedReason = reason
                q[kSecUseAuthenticationContext as String] = context
            }
            var out: CFTypeRef?
            let status = SecItemCopyMatching(q as CFDictionary, &out)
            switch status {
            case errSecSuccess:
                return (out as? Data).map { KeychainItem(data: $0, userProtected: dataProtection) }
            case errSecItemNotFound, errSecMissingEntitlement:
                continue
            case errSecUserCanceled:
                throw .userCancelled
            case errSecAuthFailed, errSecInteractionNotAllowed:
                throw .authenticationFailed
            default:
                throw .keychain(status)
            }
        }
        return nil
    }

    public func exists() -> Bool {
        for dataProtection in [true, false] {
            var q = baseQuery(dataProtection: dataProtection)
            q[kSecReturnAttributes as String] = true
            q[kSecMatchLimit as String] = kSecMatchLimitOne
            let ctx = LAContext()
            ctx.interactionNotAllowed = true
            q[kSecUseAuthenticationContext as String] = ctx
            let status = SecItemCopyMatching(q as CFDictionary, nil)
            if status == errSecSuccess || status == errSecInteractionNotAllowed { return true }
        }
        return false
    }

    public func delete() -> Bool {
        var ok = true
        for dataProtection in [true, false] {
            let status = SecItemDelete(baseQuery(dataProtection: dataProtection) as CFDictionary)
            if status != errSecSuccess && status != errSecItemNotFound && status != errSecMissingEntitlement {
                ok = false
            }
        }
        return ok
    }
}

/// The saved vault session behind Touch ID, plus an explicit "locked" mark.
///
/// Rules:
/// - Only the 32-byte `session_key_b64` is stored, never a password, token or recovery key.
/// - A read of a legacy (login Keychain) fallback item always demands an explicit `LAContext`
///   confirmation before any key byte is returned; the decision comes from the tier the read
///   hit, never from RAM state.
/// - `eraseAndMarkLocked` deletes the item and stores the mark in `UserDefaults`; these do not depend on each
///   other. A start restores a session only when the mark is absent *and* the item exists, so a Keychain item
///   that could not be deleted is never used again.
/// - `save` clears the mark only after the item was written.
public final class KeychainSessionStore: SessionKeyStore, @unchecked Sendable {
    // @unchecked: all stored properties are immutable and Sendable or thread-safe.
    public static let lockedMarkKey = "io.acaz.ssync.mac.session.lockedMark"

    public static func lockedMarkKey(forSlotID slotID: String) -> String {
        slotID == HostInstanceSlot.defaultID ? lockedMarkKey : "\(lockedMarkKey).\(slotID)"
    }

    private let backend: any KeychainBackend
    private let marks: any MarkStore
    private let probe: any BiometryProbe
    private let markKey: String

    public init(
        backend: any KeychainBackend = SecKeychainBackend(),
        marks: any MarkStore = UserDefaultsMarkStore(),
        probe: any BiometryProbe = LocalAuthenticationProbe(),
        markKey: String = KeychainSessionStore.lockedMarkKey
    ) {
        self.backend = backend
        self.marks = marks
        self.probe = probe
        self.markKey = markKey
    }

    public convenience init(
        slotID: String,
        marks: any MarkStore = UserDefaultsMarkStore(),
        probe: any BiometryProbe = LocalAuthenticationProbe()
    ) {
        self.init(
            backend: SecKeychainBackend(account: SecKeychainBackend.accountName(forSlotID: slotID)),
            marks: marks,
            probe: probe,
            markKey: Self.lockedMarkKey(forSlotID: slotID)
        )
    }

    public var biometryStatus: BiometryStatus { probe.currentStatus() }

    public var isLockedMarkSet: Bool { marks.bool(forKey: markKey) }

    public func hasUsableSession() -> Bool {
        if isLockedMarkSet {
            // Retry the deletion that failed earlier; the mark keeps refusing the session either way.
            if backend.exists() { _ = backend.delete() }
            return false
        }
        return backend.exists()
    }

    public func save(sessionKeyB64: String) throws {
        guard SessionKeyValidation.isValid(sessionKeyB64) else { throw SessionKeyStoreError.invalidKey }
        let status = probe.currentStatus()
        guard status.canRemember else { throw SessionKeyStoreError.authenticationFailed }
        try backend.store(Data(sessionKeyB64.utf8), requireBiometry: status == .touchID)
        guard marks.set(false, forKey: markKey) else {
            // The mark would keep refusing the session; do not leave an unusable item around.
            _ = backend.delete()
            throw SessionKeyStoreError.keychain(errSecIO)
        }
    }

    public func load(reason: String) async throws -> String? {
        guard hasUsableSession() else { return nil }
        let context = LAContext()
        guard let item = try backend.read(context: context, reason: reason) else { return nil }
        // A legacy (login Keychain) item hands over bytes without any system prompt. Require an
        // explicit user confirmation for every such read, before any key byte is returned. This
        // decides from the tier the read actually hit, so a cold restart cannot bypass it.
        if !item.userProtected { try await probe.confirmUser(reason: reason) }
        guard let key = String(data: item.data, encoding: .utf8), SessionKeyValidation.isValid(key) else {
            _ = backend.delete()
            throw SessionKeyStoreError.invalidKey
        }
        return key
    }

    @discardableResult
    public func eraseAndMarkLocked() -> SessionEraseOutcome {
        let marked = marks.set(true, forKey: markKey)
        let erased = backend.delete()
        return SessionEraseOutcome(keyErased: erased, lockedMarkStored: marked)
    }
}
#endif
