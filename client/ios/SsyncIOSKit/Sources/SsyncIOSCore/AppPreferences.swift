// Non-sensitive user settings.
//
// SECURITY: this store must never contain URLs, bearer tokens, session keys, recovery keys,
// passwords or decrypted filenames — only UI/transfer preferences and the session locked mark.
import Foundation
import CoreFoundation
import CryptoKit

/// Non-secret metadata for a configured local vault instance slot on iOS.
/// Never contains server URLs, bearer tokens, passwords, or decrypted filenames.
public struct VaultInstanceSlot: Codable, Hashable, Identifiable, Sendable {
    public static let defaultID = "default"
    public static let maxSlots = 16
    public var id: String
    public var alias: String

    public init(id: String, alias: String) {
        self.id = id
        self.alias = alias
    }

    public static func isValidSlotID(_ id: String) -> Bool {
        if id == defaultID { return true }
        guard id.hasPrefix("inst-"), id.utf8.count == 21 else { return false }
        let hex = id.utf8.dropFirst(5)
        return hex.allSatisfy { ($0 >= 48 && $0 <= 57) || ($0 >= 97 && $0 <= 102) }
    }

    public static func encodeList(_ list: [VaultInstanceSlot]) -> String? {
        guard !list.isEmpty, list.count <= maxSlots else { return nil }
        var seen = Set<String>()
        var parts: [String] = []
        for item in list {
            let trimmed = item.alias.trimmingCharacters(in: .whitespacesAndNewlines)
            guard isValidSlotID(item.id), seen.insert(item.id).inserted,
                  !trimmed.isEmpty, trimmed.count <= 40 else { return nil }
            let b64 = Data(trimmed.utf8).base64EncodedString()
            parts.append("\(item.id)|\(b64)")
        }
        return parts.joined(separator: ",")
    }

    public static func decodeList(_ raw: String) -> [VaultInstanceSlot]? {
        guard !raw.isEmpty, raw.utf8.count <= 4096 else { return nil }
        let entries = raw.split(separator: ",", omittingEmptySubsequences: false)
        guard !entries.isEmpty, entries.count <= maxSlots else { return nil }
        var seen = Set<String>()
        var out: [VaultInstanceSlot] = []
        for entry in entries {
            let pieces = entry.split(separator: "|", omittingEmptySubsequences: false)
            guard pieces.count == 2 else { return nil }
            let id = String(pieces[0])
            guard isValidSlotID(id), seen.insert(id).inserted,
                  let aliasData = Data(base64Encoded: String(pieces[1])),
                  let alias = String(data: aliasData, encoding: .utf8) else { return nil }
            let trimmed = alias.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty, trimmed.count <= 40 else { return nil }
            out.append(VaultInstanceSlot(id: id, alias: trimmed))
        }
        return out
    }
}

public final class AppPreferences: @unchecked Sendable {
    // @unchecked: UserDefaults is thread-safe.
    private let defaults: UserDefaults

    let suiteName: String

    /// Keys known to this store. Anything else must never be written here.
    public static let allowedKeys: Set<String> = [
        "autoLockSeconds", "lockOnBackground", "biometricEnabled", "spaceReserveBytes",
        "wifiOnlyPins", "viewMode", "sortKey",
        "sortDescending", "lockedMark", "legacyLockedLatch", "pendingErase", "sessionEnrollmentGeneration",
        "transferPolicyPaused", "transferPolicyWifiLanOnly", "transferPolicyWindows",
        "stealthLockScreen", "activeInstanceId", "vaultInstances",
    ]

    init(defaults: UserDefaults, suiteName: String) {
        self.defaults = defaults; self.suiteName = suiteName
        if lockedMark { _ = latchLegacyDeny() }
    }
    public convenience init(suiteName: String) { self.init(defaults: UserDefaults(suiteName: suiteName)!, suiteName: suiteName) }
    public convenience init() { self.init(defaults: .standard, suiteName: Bundle.main.bundleIdentifier ?? ProcessInfo.processInfo.processName) }
    // Reject Bool/float NSNumbers as well as strings; NSNumber bridging via `as? Int`
    // alone would accept true and integral doubles.
    private func integer(_ key: String, range: ClosedRange<Int>, fallback: Int) -> Int {
        guard let stored = defaults.object(forKey: key) else { return fallback }
        guard let n = stored as? NSNumber, CFGetTypeID(n) != CFBooleanGetTypeID(),
              !["d", "f"].contains(String(cString: n.objCType)),
              let value = Int(n.stringValue), range.contains(value) else {
            defaults.set(fallback, forKey: key); return fallback
        }
        return value
    }

    private func boolean(_ key: String, fallback: Bool, malformed: Bool? = nil, persistentOnly: Bool = false) -> Bool {
        let value: Any?
        if persistentOnly { value = defaults.persistentDomain(forName: suiteName)?[key] }
        else { value = defaults.object(forKey: key) }
        guard let stored = value else { return fallback }
        guard let n = stored as? NSNumber, CFGetTypeID(n) == CFBooleanGetTypeID() else {
            let repaired = malformed ?? fallback
            defaults.set(repaired, forKey: key); return repaired
        }
        return n.boolValue
    }

    // MARK: Settings

    /// Idle auto-lock timeout in seconds; 0 disables idle locking.
    public var autoLockSeconds: Int {
        get { integer("autoLockSeconds", range: 0...3600, fallback: 900) }
        set { defaults.set(newValue, forKey: "autoLockSeconds") }
    }

    /// Lock the vault as soon as the app leaves the foreground.
    public var lockOnBackground: Bool {
        get { boolean("lockOnBackground", fallback: true) }
        set { defaults.set(newValue, forKey: "lockOnBackground") }
    }

    /// Offer biometric unlock when a saved session exists.
    public var biometricEnabled: Bool {
        get { boolean("biometricEnabled", fallback: true, malformed: false) }
        set { defaults.set(newValue, forKey: "biometricEnabled") }
    }

    /// Hide instance selector on Lock screen and auto-route password to matching host instance (default ON).
    public var stealthLockScreen: Bool {
        get { boolean("stealthLockScreen", fallback: true) }
        set { defaults.set(newValue, forKey: "stealthLockScreen") }
    }

    /// Active vault instance slot (`"default"` uses the original vault and cache directories).
    public var activeInstanceId: String {
        get {
            guard let raw = defaults.string(forKey: "activeInstanceId"),
                  VaultInstanceSlot.isValidSlotID(raw) else { return VaultInstanceSlot.defaultID }
            let list = vaultInstances
            return list.contains(where: { $0.id == raw }) ? raw : (list.first?.id ?? VaultInstanceSlot.defaultID)
        }
        set {
            let clean = VaultInstanceSlot.isValidSlotID(newValue) ? newValue : VaultInstanceSlot.defaultID
            defaults.set(clean, forKey: "activeInstanceId")
        }
    }

    /// Configured non-secret vault instance slots.
    public var vaultInstances: [VaultInstanceSlot] {
        get {
            if let raw = defaults.string(forKey: "vaultInstances"),
               let decoded = VaultInstanceSlot.decodeList(raw) {
                return decoded
            }
            return [VaultInstanceSlot(id: VaultInstanceSlot.defaultID, alias: "Primary Vault")]
        }
        set {
            if let encoded = VaultInstanceSlot.encodeList(newValue) {
                defaults.set(encoded, forKey: "vaultInstances")
            }
        }
    }

    public var activeInstanceAlias: String {
        vaultInstances.first(where: { $0.id == activeInstanceId })?.alias ?? "Primary Vault"
    }

    @discardableResult
    public func createHostInstanceSlot(alias: String? = nil) -> VaultInstanceSlot {
        var current = vaultInstances
        let hex = String(UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased().prefix(16))
        let id = "inst-\(hex)"
        let trimmed = (alias ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let label = trimmed.isEmpty ? "Vault \(current.count + 1)" : String(trimmed.prefix(40))
        let slot = VaultInstanceSlot(id: id, alias: label)
        if current.count < VaultInstanceSlot.maxSlots {
            current.append(slot)
            vaultInstances = current
        }
        return slot
    }

    public func renameHostInstance(id: String, alias: String) {
        let trimmed = alias.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        var current = vaultInstances
        guard let idx = current.firstIndex(where: { $0.id == id }) else { return }
        current[idx].alias = String(trimmed.prefix(40))
        vaultInstances = current
    }

    public func removeHostInstance(id: String) {
        var updated = vaultInstances.filter { $0.id != id }
        if updated.isEmpty {
            updated = [VaultInstanceSlot(id: VaultInstanceSlot.defaultID, alias: "Primary Vault")]
        }
        vaultInstances = updated
        if !updated.contains(where: { $0.id == activeInstanceId }) {
            activeInstanceId = updated[0].id
        }
    }

    /// Free space to keep available when downloading pins / caching.
    public var spaceReserveBytes: UInt64 {
        get { UInt64(integer("spaceReserveBytes", range: 0...(1 << 40), fallback: 512 << 20)) }
        set { defaults.set(Int(min(newValue, UInt64(Int.max))), forKey: "spaceReserveBytes") }
    }

    /// Download pins over Wi-Fi only.
    public var wifiOnlyPins: Bool {
        get { boolean("wifiOnlyPins", fallback: true) }
        set { defaults.set(newValue, forKey: "wifiOnlyPins") }
    }

    // MARK: Phase 3 transfer policy (CLIENT_API §7.3). Non-vault preferences, re-applied
    // natively after every unlock; Core holds them session-local only.

    /// Explicit pause of all transfer work (uploads; queued work is kept, not discarded).
    public var transferPolicyPaused: Bool {
        get { boolean("transferPolicyPaused", fallback: false) }
        set { defaults.set(newValue, forKey: "transferPolicyPaused") }
    }

    /// Transfers wait for Wi-Fi or LAN (unknown and cellular are blocked, fail closed).
    public var transferPolicyWifiLanOnly: Bool {
        get { boolean("transferPolicyWifiLanOnly", fallback: false) }
        set { defaults.set(newValue, forKey: "transferPolicyWifiLanOnly") }
    }

    static let transferPolicyWindowsKey = "transferPolicyWindows"

    /// What the launch audit leaves in place of an unreadable schedule: not decodable, so the
    /// repair state survives relaunches while the untrusted bytes themselves are dropped.
    static let transferScheduleCorruptMarker = "corrupt"

    /// The stored schedule, validated whole. `[]` when nothing was ever stored (the documented
    /// default: no windows = all day); `nil` when a value is present but malformed, of the wrong
    /// type or oversized. A damaged schedule is never read as "no windows": that would turn a
    /// restrictive schedule into unrestricted hours. Reading never rewrites the stored value.
    private func storedTransferWindows() -> [VaultTimeWindow]? {
        guard let stored = defaults.object(forKey: Self.transferPolicyWindowsKey) else { return [] }
        return (stored as? String).flatMap(VaultTransferPolicy.decodeWindows)
    }

    /// The daily UTC windows (CLIENT_API §7.3), persisted as `VaultTransferPolicy.encodeWindows`.
    /// Empty while `transferScheduleNeedsRepair` is true; in that state `transferPolicy` blocks
    /// all transfer work, so the empty list is never applied as "all day".
    public var transferPolicyWindows: [VaultTimeWindow] {
        get { storedTransferWindows() ?? [] }
        set {
            // Bounded input: an invalid or oversized list is not stored; the previous value (or
            // the repair state) stays. A valid list, including the explicit empty one, replaces
            // a damaged value: that is the only way out of the repair state.
            guard VaultTransferPolicy(windows: newValue).isValid else { return }
            defaults.set(VaultTransferPolicy.encodeWindows(newValue), forKey: Self.transferPolicyWindowsKey)
        }
    }

    /// True when a schedule is stored but cannot be trusted. Transfers stay blocked (fail
    /// closed) until the user stores a valid replacement or explicitly clears the schedule.
    public var transferScheduleNeedsRepair: Bool { storedTransferWindows() == nil }

    /// The policy to re-apply after unlock (pause, network class restriction and UTC windows).
    /// An unreadable schedule is applied as an explicit pause: Core then refuses every transfer
    /// instead of running them at hours the lost schedule may have excluded.
    public var transferPolicy: VaultTransferPolicy {
        get {
            let windows = storedTransferWindows()
            return VaultTransferPolicy(paused: transferPolicyPaused || windows == nil, wifiLanOnly: transferPolicyWifiLanOnly, windows: windows ?? [])
        }
    }

    /// Upload bandwidth cap in bytes/second; 0 is unlimited.
    private let rateLock = NSLock()
    private var uploadRate: UInt64 = 0
    private var downloadRate: UInt64 = 0
    public var maxUploadBps: UInt64 {
        get { rateLock.withLock { uploadRate } }
        set { rateLock.withLock { uploadRate = newValue } }
    }

    /// Download bandwidth cap in bytes/second; 0 is unlimited.
    public var maxDownloadBps: UInt64 {
        get { rateLock.withLock { downloadRate } }
        set { rateLock.withLock { downloadRate = newValue } }
    }

    /// `list` or `grid`.
    public var viewMode: String {
        get { defaults.string(forKey: "viewMode") == "grid" ? "grid" : "list" }
        set { defaults.set(newValue == "grid" ? "grid" : "list", forKey: "viewMode") }
    }

    /// Raw value of `SortKey`.
    public var sortKey: String {
        get { (SortKey(rawValue: defaults.string(forKey: "sortKey") ?? "") ?? .name).rawValue }
        set { defaults.set((SortKey(rawValue: newValue) ?? .name).rawValue, forKey: "sortKey") }
    }

    public var sortDescending: Bool {
        get { boolean("sortDescending", fallback: false) }
        set { defaults.set(newValue, forKey: "sortDescending") }
    }

    /// Independent revoke mark for the biometric session. Non-sensitive.
    public var lockedMark: Bool {
        get { boolean("lockedMark", fallback: false, malformed: true, persistentOnly: true) }
        set {
            if !newValue, lockedMark, !latchLegacyDeny() { return }
            defaults.set(newValue, forKey: "lockedMark")
        }
    }

    // The two legacy schemas shared a prefix; a single digest can deny different items.
    // Never clear those inputs on enrollment. Only the v2 key names one unambiguous allow.
    private static let denyPrefix = "sessionDeny."
    private static let denyV2Prefix = "sessionDeny.v2."
    private static func framedDigest(service: String, account: String) -> String {
        SHA256.hash(data: Data("\(service.utf8.count):\(service):\(account.utf8.count):\(account)".utf8)).map { String(format: "%02x", $0) }.joined()
    }
    public static func denyMarkKey(service: String, account: String) -> String {
        denyV2Prefix + framedDigest(service: service, account: account)
    }
    static func legacyFramedDenyKey(service: String, account: String) -> String {
        denyPrefix + framedDigest(service: service, account: account)
    }
    static func legacyNulDenyKey(service: String, account: String) -> String {
        denyPrefix + SHA256.hash(data: Data((service + "\0" + account).utf8)).map { String(format: "%02x", $0) }.joined()
    }
    static let defaultDenyKey = denyMarkKey(service: SecKeychainBackend.defaultService, account: "session-key")
    static func isDenyKey(_ key: String) -> Bool {
        qualified(key, prefix: denyV2Prefix) || qualified(key, prefix: denyPrefix)
    }
    private static func qualified(_ key: String, prefix: String) -> Bool {
        guard key.hasPrefix(prefix) else { return false }
        let hex = key.utf8.dropFirst(prefix.utf8.count)
        return hex.count == 64 && hex.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
    }
    private func latchLegacyDeny() -> Bool {
        defaults.set(true, forKey: "legacyLockedLatch")
        guard defaults.synchronize(), let stored = defaults.persistentDomain(forName: suiteName)?["legacyLockedLatch"] as? NSNumber else { return false }
        return CFGetTypeID(stored) == CFBooleanGetTypeID() && stored.boolValue
    }
    func denied(_ key: String, legacyKeys: [String] = []) -> Bool {
        let domain = defaults.persistentDomain(forName: suiteName)
        func denies(_ name: String) -> Bool {
            guard let value = domain?[name] else { return false }
            guard let n = value as? NSNumber, CFGetTypeID(n) == CFBooleanGetTypeID() else { return true }
            return n.boolValue
        }
        if domain?[key] != nil { return denies(key) || (key == Self.defaultDenyKey && denies("lockedMark")) }
        return denies("lockedMark") || denies("legacyLockedLatch") || legacyKeys.contains(where: denies)
    }
    func persistDeny(_ value: Bool, key: String) -> Bool {
        guard Self.qualified(key, prefix: Self.denyV2Prefix) else { return false }
        if !value, key == Self.defaultDenyKey, lockedMark, !latchLegacyDeny() { return false }
        defaults.set(value, forKey: key)
        if key == Self.defaultDenyKey { defaults.set(value, forKey: "lockedMark") } // Latched above.
        return defaults.synchronize() && defaults.persistentDomain(forName: suiteName)?[key] != nil && denied(key) == value
    }

    /// The typed sort key.
    public var sortKeyValue: SortKey {
        get { SortKey(rawValue: sortKey) ?? .name }
        set { sortKey = newValue.rawValue }
    }

    // MARK: Safety net

    public var pendingErase: Bool {
        get { boolean("pendingErase", fallback: false, malformed: true, persistentOnly: true) }
        set { defaults.set(newValue, forKey: "pendingErase") }
    }

    func persistPendingErase(_ value: Bool) -> Bool {
        pendingErase = value
        if defaults.synchronize(), pendingErase == value { return true }
        // A failed clear is not a receipt. Leave even this process's cached domain quarantined.
        if !value { pendingErase = true; _ = defaults.synchronize() }
        return false
    }

    private static let generationPrefix = "sessionEnrollmentGeneration."
    private static let generationV2Prefix = "sessionEnrollmentGeneration.v2."
    private func generationKey(_ key: String) -> String {
        Self.generationV2Prefix + key.dropFirst(Self.denyV2Prefix.count)
    }
    func enrollmentGeneration(for key: String) -> UUID? {
        (defaults.persistentDomain(forName: suiteName)?[generationKey(key)] as? String).flatMap(UUID.init(uuidString:))
    }
    func persistGeneration(_ value: UUID, for key: String) -> Bool {
        defaults.set(value.uuidString, forKey: generationKey(key))
        return defaults.synchronize() && enrollmentGeneration(for: key) == value
    }

    /// Audit only the explicitly owned persistent domain, not registration, managed
    /// or global defaults. Never return untrusted keys to a caller or diagnostic.
    @discardableResult
    public func purgeUnexpectedKeys() -> Int {
        guard let domain = defaults.persistentDomain(forName: suiteName) else { return 0 }
        var repairs = 0
        for (key, value) in domain {
            if key.hasPrefix(Self.generationPrefix) {
                // Preserve the schema (including a possible v2. component) on fail-closed repair.
                let deny = Self.denyPrefix + key.dropFirst(Self.generationPrefix.count)
                if !Self.isDenyKey(deny) || (value as? String).flatMap(UUID.init(uuidString:)) == nil {
                    repairs += 1; defaults.removeObject(forKey: key)
                    if Self.isDenyKey(deny) { defaults.set(true, forKey: deny) }
                }
                continue
            }
            let valid: Bool
            switch key {
            case "viewMode": valid = (value as? String).map { ["grid", "list"].contains($0) } ?? false
            case "sortKey": valid = (value as? String).flatMap(SortKey.init(rawValue:)) != nil
            case "sessionEnrollmentGeneration": valid = (value as? String).flatMap(UUID.init(uuidString:)) != nil
            case "activeInstanceId": valid = (value as? String).map(VaultInstanceSlot.isValidSlotID) ?? false
            case "vaultInstances": valid = (value as? String).flatMap(VaultInstanceSlot.decodeList) != nil
            case Self.transferPolicyWindowsKey:
                valid = (value as? String).map { $0 == Self.transferScheduleCorruptMarker || VaultTransferPolicy.decodeWindows($0) != nil } ?? false
            case "autoLockSeconds", "spaceReserveBytes":
                let range = 0...(key == "autoLockSeconds" ? 3600 : (1 << 40))
                valid = (value as? NSNumber).map { n in
                    CFGetTypeID(n) != CFBooleanGetTypeID() && !["d", "f"].contains(String(cString: n.objCType)) && Int(n.stringValue).map(range.contains) == true
                } ?? false
            default:
                valid = (Self.allowedKeys.contains(key) || Self.isDenyKey(key)) && (value as? NSNumber).map { CFGetTypeID($0) == CFBooleanGetTypeID() } == true
            }
            if !valid {
                repairs += 1
                switch key {
                case "spaceReserveBytes": defaults.set(512 << 20, forKey: key)
                case "autoLockSeconds": defaults.set(900, forKey: key)
                case "viewMode": defaults.set("list", forKey: key)
                case "sortKey": defaults.set(SortKey.name.rawValue, forKey: key)
                case "activeInstanceId": defaults.set(VaultInstanceSlot.defaultID, forKey: key)
                case "vaultInstances": defaults.removeObject(forKey: key)
                case "lockOnBackground", "wifiOnlyPins", "lockedMark", "legacyLockedLatch", "pendingErase", "stealthLockScreen": defaults.set(true, forKey: key)
                case "sortDescending", "biometricEnabled", "transferPolicyPaused", "transferPolicyWifiLanOnly": defaults.set(false, forKey: key)
                case "sessionEnrollmentGeneration": lockedMark = true; defaults.removeObject(forKey: key)
                // Fail closed: drop the untrusted bytes but keep the key undecodable, so transfers
                // stay blocked until the user replaces or clears the schedule in Settings.
                case Self.transferPolicyWindowsKey: defaults.set(Self.transferScheduleCorruptMarker, forKey: key)
                default:
                    if Self.isDenyKey(key) { defaults.set(true, forKey: key) } else { defaults.removeObject(forKey: key) }
                }
            }
        }
        if lockedMark { _ = latchLegacyDeny() }
        return repairs
    }
}
