import Foundation

/// Idle timeout choices offered in Settings.
public enum IdleTimeout: Int, CaseIterable, Sendable, Identifiable, Codable {
    case fiveMinutes = 300
    case fifteenMinutes = 900
    case thirtyMinutes = 1800
    case oneHour = 3600
    case off = 0

    public var id: Int { rawValue }
    public var seconds: TimeInterval? { self == .off ? nil : TimeInterval(rawValue) }

    public var label: String {
        switch self {
        case .fiveMinutes: "5 minutes"
        case .fifteenMinutes: "15 minutes"
        case .thirtyMinutes: "30 minutes"
        case .oneHour: "1 hour"
        case .off: "Off"
        }
    }
}

/// "Minimum free space to keep" choices. The helper refuses downloads that would go below it.
public enum SpaceReserve: UInt64, CaseIterable, Sendable, Identifiable, Codable {
    case mib512 = 536_870_912
    case gib1 = 1_073_741_824
    case gib2 = 2_147_483_648
    case gib5 = 5_368_709_120
    case gib10 = 10_737_418_240
    case off = 0

    public static let defaultValue: SpaceReserve = .gib1

    public var id: UInt64 { rawValue }
    public var bytes: UInt64 { rawValue }

    public var label: String {
        switch self {
        case .mib512: "512 MB"
        case .gib1: "1 GB"
        case .gib2: "2 GB"
        case .gib5: "5 GB"
        case .gib10: "10 GB"
        case .off: "Off"
        }
    }

    /// The preset for `bytes`, or nil when it is not one of them.
    public init?(bytes: UInt64) { self.init(rawValue: bytes) }
}

/// Bandwidth limit presets for uploads and downloads (bytes per second, 0 = unlimited).
public enum TransferBandwidthLimit: UInt64, CaseIterable, Sendable, Identifiable, Codable {
    case unlimited = 0
    case mb5 = 5_242_880
    case mb10 = 10_485_760
    case mb25 = 26_214_400
    case mb50 = 52_428_800

    public var id: UInt64 { rawValue }
    public var bytesPerSecond: UInt64 { rawValue }

    public var label: String {
        switch self {
        case .unlimited: "Unlimited"
        case .mb5: "5 MB/s"
        case .mb10: "10 MB/s"
        case .mb25: "25 MB/s"
        case .mb50: "50 MB/s"
        }
    }

    /// The preset for `bps`, or `.unlimited` when it is not one of them.
    public init(bps: UInt64) { self = TransferBandwidthLimit(rawValue: bps) ?? .unlimited }
}

/// How the helper presents the Finder mount (`mount_mode`).
public enum MountMode: String, CaseIterable, Sendable, Identifiable, Codable {
    /// Mounted with `nobrowse`: a plain folder, not listed on the Desktop or under Locations.
    case folder = "folder"
    /// A regular network volume, listed on the Desktop and under Locations.
    case drive = "drive"

    public var id: String { rawValue }

    public var label: String {
        switch self {
        case .folder: "Folder"
        case .drive: "Network Drive"
        }
    }

    public var description: String {
        switch self {
        case .folder: "Shows as a normal folder at ~/sSync without adding a network drive to Desktop or Locations."
        case .drive: "Shows as a mounted network drive in Finder Locations and Desktop."
        }
    }
}

/// How the Files pane lays out a folder.
public enum BrowserViewMode: String, CaseIterable, Sendable, Identifiable, Codable {
    case list
    case grid
    public var id: String { rawValue }
}

/// Non-secret metadata for a configured local vault slot. Never stores server URLs, tokens, or passwords.
public struct HostInstanceSlot: Codable, Hashable, Identifiable, Sendable {
    public static let defaultID = "default"
    public var id: String
    public var alias: String

    public init(id: String, alias: String) {
        self.id = id
        self.alias = alias
    }

    public static func isValidSlotID(_ id: String) -> Bool {
        if id == defaultID { return true }
        guard id.hasPrefix("inst-"), id.count >= 8, id.count <= 40 else { return false }
        return id.utf8.allSatisfy { ($0 >= 97 && $0 <= 122) || ($0 >= 48 && $0 <= 57) || $0 == 45 }
    }
}

/// Device preferences kept in `UserDefaults`. Holds no vault data, address, token or key.
///
/// The server address and device name are kept by the daemon in its state directory, not here.
@MainActor
public final class AppPreferences: ObservableObject {
    enum Key {
        static let mountPath = "mountPath"
        static let mountMode = "mountMode"
        static let lockOnSleep = "lockOnSleep"
        static let lockOnScreenLock = "lockOnScreenLock"
        static let idleTimeout = "idleTimeout"
        static let rememberWithTouchID = "rememberWithTouchID"
        static let autoMount = "autoMount"
        static let openFinderOnUnlock = "openFinderOnUnlock"
        static let uploadThumbnails = "uploadThumbnails"
        static let uploadJobs = "uploadJobs"
        static let remoteUploadDir = "remoteUploadDir"
        static let minFreeBytes = "minFreeBytes"
        static let browserSort = "browserSort"
        static let browserDescending = "browserDescending"
        static let browserViewMode = "browserViewMode"
        static let maxUploadBps = "maxUploadBps"
        static let maxDownloadBps = "maxDownloadBps"
        static let durableQueuePaused = "durableQueuePaused"
        static let durableQueueWiFiLANOnly = "durableQueueWiFiLANOnly"
        static let stealthLockScreen = "stealthLockScreen"
        static let activeInstanceID = "activeInstanceID"
        static let hostInstancesJSON = "hostInstancesJSON"
    }

    public static var defaultMountPath: String {
        FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("sSync").path
    }

    private let defaults: UserDefaults?

    @Published public var mountPath: String { didSet { defaults?.set(mountPath, forKey: Key.mountPath) } }
    @Published public var mountMode: MountMode { didSet { defaults?.set(mountMode.rawValue, forKey: Key.mountMode) } }
    @Published public var lockOnSleep: Bool { didSet { defaults?.set(lockOnSleep, forKey: Key.lockOnSleep) } }
    @Published public var lockOnScreenLock: Bool {
        didSet { defaults?.set(lockOnScreenLock, forKey: Key.lockOnScreenLock) }
    }
    @Published public var idleTimeout: IdleTimeout {
        didSet { defaults?.set(idleTimeout.rawValue, forKey: Key.idleTimeout) }
    }
    @Published public var rememberWithTouchID: Bool {
        didSet { defaults?.set(rememberWithTouchID, forKey: Key.rememberWithTouchID) }
    }
    @Published public var autoMount: Bool { didSet { defaults?.set(autoMount, forKey: Key.autoMount) } }
    @Published public var openFinderOnUnlock: Bool {
        didSet { defaults?.set(openFinderOnUnlock, forKey: Key.openFinderOnUnlock) }
    }
    @Published public var uploadThumbnails: Bool {
        didSet { defaults?.set(uploadThumbnails, forKey: Key.uploadThumbnails) }
    }
    @Published public var uploadJobs: Int { didSet { defaults?.set(uploadJobs, forKey: Key.uploadJobs) } }
    @Published public var remoteUploadDir: String {
        didSet { defaults?.set(remoteUploadDir, forKey: Key.remoteUploadDir) }
    }

    /// Free space the helper keeps on this Mac (`set_space_reserve`); 0 turns the reserve off.
    @Published public var minFreeBytes: UInt64 {
        didSet { defaults?.set(NSNumber(value: minFreeBytes), forKey: Key.minFreeBytes) }
    }
    @Published public var browserSort: SortKey {
        didSet { defaults?.set(browserSort.rawValue, forKey: Key.browserSort) }
    }
    @Published public var browserDescending: Bool {
        didSet { defaults?.set(browserDescending, forKey: Key.browserDescending) }
    }
    @Published public var browserViewMode: BrowserViewMode {
        didSet { defaults?.set(browserViewMode.rawValue, forKey: Key.browserViewMode) }
    }

    /// Upload bandwidth limit in bytes per second (0 = unlimited), pushed with `set_transfer_limits`.
    @Published public var maxUploadBps: UInt64 {
        didSet { defaults?.set(NSNumber(value: maxUploadBps), forKey: Key.maxUploadBps) }
    }
    /// Download / export bandwidth limit in bytes per second (0 = unlimited).
    @Published public var maxDownloadBps: UInt64 {
        didSet { defaults?.set(NSNumber(value: maxDownloadBps), forKey: Key.maxDownloadBps) }
    }

    @Published public var durableQueuePaused: Bool {
        didSet { defaults?.set(durableQueuePaused, forKey: Key.durableQueuePaused) }
    }
    @Published public var durableQueueWiFiLANOnly: Bool {
        didSet { defaults?.set(durableQueueWiFiLANOnly, forKey: Key.durableQueueWiFiLANOnly) }
    }

    /// When true (default), the Lock screen hides the host picker and routes solely by the entered password.
    @Published public var stealthLockScreen: Bool {
        didSet { defaults?.set(stealthLockScreen, forKey: Key.stealthLockScreen) }
    }

    /// Currently active vault instance slot (`"default"` preserves the original local vault & cache).
    @Published public var activeInstanceID: String {
        didSet {
            let clean = HostInstanceSlot.isValidSlotID(activeInstanceID) ? activeInstanceID : HostInstanceSlot.defaultID
            if activeInstanceID != clean { activeInstanceID = clean; return }
            defaults?.set(clean, forKey: Key.activeInstanceID)
        }
    }

    /// Configured non-secret vault instance slots.
    @Published public var hostInstances: [HostInstanceSlot] {
        didSet {
            if let data = try? JSONEncoder().encode(hostInstances),
               let text = String(data: data, encoding: .utf8) {
                defaults?.set(text, forKey: Key.hostInstancesJSON)
            }
        }
    }

    // A UI fixture build has no initializer that reaches `UserDefaults.standard`: its preferences
    // live in memory only, so nothing is read from or written to the host's defaults.
    #if SSYNC_QUEUE_UI_FIXTURE
    public convenience init(queueFixtureMountPath: String) {
        self.init(defaults: nil, fixtureMountPath: queueFixtureMountPath)
    }
    #elseif SSYNC_RECOVERY_UI_FIXTURE
    public convenience init(recoveryFixtureMountPath: String) {
        self.init(defaults: nil, fixtureMountPath: recoveryFixtureMountPath)
    }
    #else
    public convenience init(defaults: UserDefaults = .standard) {
        self.init(defaults: defaults, fixtureMountPath: nil)
    }
    #endif

    private init(defaults: UserDefaults?, fixtureMountPath: String?) {
        self.defaults = defaults
        func bool(_ k: String, _ d: Bool) -> Bool { defaults?.object(forKey: k) == nil ? d : (defaults?.bool(forKey: k) ?? d) }
        mountPath = fixtureMountPath ?? defaults?.string(forKey: Key.mountPath).flatMap { $0.isEmpty ? nil : $0 } ?? Self.defaultMountPath
        mountMode = defaults?.string(forKey: Key.mountMode).flatMap(MountMode.init(rawValue:)) ?? .folder
        lockOnSleep = bool(Key.lockOnSleep, true)
        lockOnScreenLock = bool(Key.lockOnScreenLock, true)
        idleTimeout =
            defaults?.object(forKey: Key.idleTimeout) == nil
            ? .fifteenMinutes : (IdleTimeout(rawValue: defaults?.integer(forKey: Key.idleTimeout) ?? 0) ?? .fifteenMinutes)
        rememberWithTouchID = bool(Key.rememberWithTouchID, fixtureMountPath == nil)
        autoMount = bool(Key.autoMount, fixtureMountPath == nil)
        openFinderOnUnlock = bool(Key.openFinderOnUnlock, false)
        uploadThumbnails = bool(Key.uploadThumbnails, true)
        let jobs = defaults?.integer(forKey: Key.uploadJobs) ?? 0
        uploadJobs = jobs > 0 ? min(jobs, 16) : 4
        remoteUploadDir = defaults?.string(forKey: Key.remoteUploadDir).flatMap { $0.isEmpty ? nil : $0 } ?? "/"
        minFreeBytes =
            (defaults?.object(forKey: Key.minFreeBytes) as? NSNumber)?.uint64Value ?? SpaceReserve.defaultValue.bytes
        browserSort = defaults?.string(forKey: Key.browserSort).flatMap(SortKey.init(rawValue:)) ?? .name
        browserDescending = bool(Key.browserDescending, false)
        browserViewMode = defaults?.string(forKey: Key.browserViewMode).flatMap(BrowserViewMode.init(rawValue:)) ?? .list
        maxUploadBps = (defaults?.object(forKey: Key.maxUploadBps) as? NSNumber)?.uint64Value ?? 0
        maxDownloadBps = (defaults?.object(forKey: Key.maxDownloadBps) as? NSNumber)?.uint64Value ?? 0
        durableQueuePaused = bool(Key.durableQueuePaused, false)
        durableQueueWiFiLANOnly = bool(Key.durableQueueWiFiLANOnly, false)
        stealthLockScreen = bool(Key.stealthLockScreen, true)
        let decodedInstances: [HostInstanceSlot] = {
            guard let raw = defaults?.string(forKey: Key.hostInstancesJSON),
                  let data = raw.data(using: .utf8),
                  let list = try? JSONDecoder().decode([HostInstanceSlot].self, from: data)
            else { return [] }
            var seen = Set<String>()
            return list.filter { HostInstanceSlot.isValidSlotID($0.id) && seen.insert($0.id).inserted }
        }()
        let initialInstances = decodedInstances.isEmpty
            ? [HostInstanceSlot(id: HostInstanceSlot.defaultID, alias: "Primary Vault")]
            : decodedInstances
        hostInstances = initialInstances
        let storedActive = defaults?.string(forKey: Key.activeInstanceID) ?? HostInstanceSlot.defaultID
        if HostInstanceSlot.isValidSlotID(storedActive), initialInstances.contains(where: { $0.id == storedActive }) {
            activeInstanceID = storedActive
        } else {
            activeInstanceID = initialInstances.first?.id ?? HostInstanceSlot.defaultID
        }
    }

    public var activeInstanceAlias: String {
        hostInstances.first(where: { $0.id == activeInstanceID })?.alias ?? "Primary Vault"
    }

    @discardableResult
    public func createHostInstanceSlot(alias: String? = nil) -> HostInstanceSlot {
        let hex = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased().prefix(16)
        let id = "inst-\(hex)"
        let trimmed = (alias ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let nextNumber = hostInstances.count + 1
        let slot = HostInstanceSlot(id: id, alias: trimmed.isEmpty ? "Vault \(nextNumber)" : String(trimmed.prefix(40)))
        hostInstances.append(slot)
        return slot
    }

    public func renameHostInstance(id: String, alias: String) {
        let trimmed = alias.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, let idx = hostInstances.firstIndex(where: { $0.id == id }) else { return }
        hostInstances[idx].alias = String(trimmed.prefix(40))
    }

    public func removeHostInstance(id: String) {
        var updated = hostInstances.filter { $0.id != id }
        if updated.isEmpty {
            updated = [HostInstanceSlot(id: HostInstanceSlot.defaultID, alias: "Primary Vault")]
        }
        hostInstances = updated
        if !updated.contains(where: { $0.id == activeInstanceID }) {
            activeInstanceID = updated[0].id
        }
    }

    /// The reserve as one of the presets (an unknown stored value shows as the default).
    public var spaceReserve: SpaceReserve {
        get { SpaceReserve(bytes: minFreeBytes) ?? .defaultValue }
        set { minFreeBytes = newValue.bytes }
    }

    /// The mount path with `~` expanded.
    public var expandedMountPath: String { (mountPath as NSString).expandingTildeInPath }

    /// The mount path with the home directory shown as `~`.
    public var displayMountPath: String { Self.abbreviate(expandedMountPath) }

    public static func abbreviate(_ path: String) -> String { (path as NSString).abbreviatingWithTildeInPath }
}
