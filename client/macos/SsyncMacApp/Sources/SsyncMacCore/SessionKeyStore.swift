import Foundation

/// What the Mac can offer for gating the saved session.
public enum BiometryStatus: Sendable, Hashable {
    /// Touch ID is present and has enrolled fingers.
    case touchID
    /// No usable biometry; the saved session is gated by the login password instead (`.userPresence`).
    case devicePasscodeOnly
    /// Neither biometry nor a device password can be evaluated.
    case unavailable

    public var canRemember: Bool { self != .unavailable }

    public var displayName: String {
        switch self {
        case .touchID: "Touch ID"
        case .devicePasscodeOnly: "Mac password"
        case .unavailable: "Unavailable"
        }
    }
}

/// Result of erasing the saved session at `Lock & Require Password`.
///
/// The two steps do not depend on each other. The saved session is refused at the next start
/// when at least one of them succeeded.
public struct SessionEraseOutcome: Sendable, Hashable {
    public var keyErased: Bool
    public var lockedMarkStored: Bool

    public init(keyErased: Bool, lockedMarkStored: Bool) {
        self.keyErased = keyErased
        self.lockedMarkStored = lockedMarkStored
    }

    /// False only when both steps failed: the saved session stays usable until a later lock succeeds.
    public var sessionRevoked: Bool { keyErased || lockedMarkStored }
}

public enum SessionKeyStoreError: Error, Sendable, Hashable, LocalizedError {
    /// The user cancelled the Touch ID / password prompt.
    case userCancelled
    /// Authentication failed or the biometric set changed (the item is gone).
    case authenticationFailed
    /// The value is not a base64 encoded 32-byte key.
    case invalidKey
    /// The Keychain refused the operation (OSStatus).
    case keychain(Int32)

    public var errorDescription: String? {
        switch self {
        case .userCancelled: "Touch ID was cancelled."
        case .authenticationFailed: "Touch ID did not confirm. Unlock with your password."
        case .invalidKey: "The saved session is not valid. Unlock with your password."
        case .keychain(let s): "The Keychain could not be used (error \(s)). Unlock with your password."
        }
    }
}

/// Keeps the 32-byte vault session key behind Touch ID.
///
/// Implementations never log the key.
public protocol SessionKeyStore: AnyObject, Sendable {
    var biometryStatus: BiometryStatus { get }
    /// True when a saved session exists and the locked mark is absent. Does not prompt.
    func hasUsableSession() -> Bool
    /// Stores the key (replacing any previous one) and clears the locked mark.
    func save(sessionKeyB64: String) throws
    /// Prompts with Touch ID and returns the key; nil when no usable session exists.
    func load(reason: String) async throws -> String?
    /// Deletes the key and stores the locked mark; each step runs even if the other fails.
    @discardableResult
    func eraseAndMarkLocked() -> SessionEraseOutcome
}

public enum SessionKeyValidation {
    /// A session key is the standard base64 encoding of exactly 32 bytes.
    public static func isValid(_ b64: String) -> Bool {
        guard let data = Data(base64Encoded: b64) else { return false }
        return data.count == 32
    }
}
