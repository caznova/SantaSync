// Session key storage abstractions (mockable for tests).
import Foundation
import LocalAuthentication

public enum SessionKeyStoreError: Error, Sendable, Hashable {
    case invalidKey
    case keychain(OSStatus)
    case authenticationFailed
    case userCancelled
    case io
}

/// Biometric / passcode capability of the device.
public enum BiometryStatus: String, Sendable, Hashable {
    case faceID
    case touchID
    case devicePasscodeOnly
    case biometryLockedOut
    case unavailable

    /// True when a session key may be remembered behind user verification.
    public var canRemember: Bool {
        switch self {
        case .faceID, .touchID, .devicePasscodeOnly: return true
        case .unavailable, .biometryLockedOut: return false
        }
    }
}

/// The saved vault session (32-byte session key) behind biometrics, plus an explicit locked mark.
public protocol SessionKeyStore: Sendable {
    var biometryStatus: BiometryStatus { get }
    var isLockedMarkSet: Bool { get }
    func hasUsableSession() -> Bool
    /// Stage behind a durable deny mark. Only the current ticket may clear the mark.
    func stage(sessionKey: SecretBytes) throws -> UUID
    func commit(_ ticket: UUID) throws
    /// Loads the session key after user verification. Nil when absent.
    func load(reason: String) async throws -> SecretBytes?
    /// Deletes the item and records a deny in the store's domain. If deletion fails, a
    /// mark-only receipt requires evidence that the surviving item belongs to that domain.
    @discardableResult
    func eraseAndMarkLocked() -> SessionEraseOutcome
}

/// Result of a revoke attempt; the two halves are independent.
public struct RevocationOutcome: Sendable, Hashable {
    public let keyAbsent: Bool
    public let denyMarked: Bool
    public var deniesUnlock: Bool { keyAbsent || denyMarked }

    public init(keyAbsent: Bool, denyMarked: Bool) {
        self.keyAbsent = keyAbsent; self.denyMarked = denyMarked
    }

    public var keyErased: Bool { keyAbsent }
    public var lockedMarkStored: Bool { denyMarked }
    public init(keyErased: Bool, lockedMarkStored: Bool) {
        self.init(keyAbsent: keyErased, denyMarked: lockedMarkStored)
    }
}
public typealias SessionEraseOutcome = RevocationOutcome

public enum SessionKeyValidation {
    /// The vault session key is exactly 32 bytes.
    public static let keyLength = 32

    public static func isValid(_ key: SecretBytes) -> Bool {
        key.count == keyLength
    }
}

public enum KeychainDomainBinding: Sendable, Equatable {
    case absent, bound(Data), unbound, unreadable
}

/// Low-level Keychain access, abstracted so session logic can be tested without a Keychain.
public protocol KeychainBackend: Sendable {
    /// Adds the item, replacing an existing one.
    func store(_ data: SecretBytes, requireBiometry: Bool, markDomain: Data) throws(SessionKeyStoreError)
    /// Reads the item, letting the system prompt with `context`. Nil when absent.
    func read(context: LAContext?, reason: String, expectedMarkDomain: Data) throws(SessionKeyStoreError) -> SecretBytes?
    /// Inspect only the surviving item's attributes. Never prompts or reads key material.
    func storedMarkDomain() -> KeychainDomainBinding
    /// True when the item exists and matches the expected binding. Never prompts.
    func exists(expectedMarkDomain: Data) -> Bool
    /// Deletes the item; succeeds when it is absent.
    func delete() -> Bool
}

public extension KeychainBackend {
    func exists(expectedMarkDomain: Data) -> Bool {
        expectedMarkDomain.count == 32 && storedMarkDomain() == .bound(expectedMarkDomain)
    }
}

/// Small key/value store for the locked mark, abstracted for tests.
public protocol MarkStore: Sendable {
    /// Stable canonical persistent namespace across launches. Test adapters must provide
    /// an explicit test namespace too; nil and empty strings cannot authorize an item.
    var domainIdentity: String? { get }
    func bool(forKey key: String) -> Bool
    /// Returns true when the value was written and reads back.
    func set(_ value: Bool, forKey key: String) -> Bool
}

public extension MarkStore { var domainIdentity: String? { nil } }

/// Decides whether biometrics/passcode are available. Abstracted for tests.
public protocol BiometryProbe: Sendable {
    func currentStatus() -> BiometryStatus
    /// Asks the user to confirm with Face ID / Touch ID or the device passcode.
    func confirmUser(reason: String) async throws(SessionKeyStoreError)
}

public struct LocalAuthenticationProbe: BiometryProbe {
    public init() {}

    public func currentStatus() -> BiometryStatus {
        let context = LAContext()
        var error: NSError?
        if context.canEvaluatePolicy(.deviceOwnerAuthenticationWithBiometrics, error: &error) {
            switch context.biometryType {
            case .faceID: return .faceID
            case .touchID: return .touchID
            default: return .unavailable
            }
        }
        return Self.classifyFailure((error as? LAError)?.code,
                                    passcodeAvailable: context.canEvaluatePolicy(.deviceOwnerAuthentication, error: nil))
    }

    static func classifyFailure(_ code: LAError.Code?, passcodeAvailable: Bool) -> BiometryStatus {
        switch code {
        case .biometryLockout: return .biometryLockedOut
        case .biometryNotAvailable, .biometryNotEnrolled: return passcodeAvailable ? .devicePasscodeOnly : .unavailable
        default: return .unavailable
        }
    }

    public func confirmUser(reason: String) async throws(SessionKeyStoreError) {
        let context = LAContext()
        do {
            let ok = try await context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason)
            if !ok { throw SessionKeyStoreError.authenticationFailed }
        } catch let error as LAError where error.code == .userCancel || error.code == .appCancel || error.code == .systemCancel {
            throw .userCancelled
        } catch {
            throw .authenticationFailed
        }
    }
}
