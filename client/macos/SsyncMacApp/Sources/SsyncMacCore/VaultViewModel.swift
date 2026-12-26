import AppKit
import CryptoKit
import Foundation
import Synchronization

/// Thread-safe reference box around a non-copyable `Mutex<UInt64>` for Sendable closures.
private final class EventEpochBox: Sendable {
    let mutex = Mutex<UInt64>(0)
    func withLock<R: ~Copyable>(_ body: (inout sending UInt64) throws -> sending R) rethrows -> sending R {
        try mutex.withLock(body)
    }
}

/// Opens things in Finder; abstracted for tests.
@MainActor
public protocol WorkspaceActions: AnyObject {
    func openInFinder(_ path: String)
    /// Selects the item at `path` in a Finder window.
    func reveal(_ path: String)
}

@MainActor
public final class NSWorkspaceActions: WorkspaceActions {
    public init() {}
    public func openInFinder(_ path: String) {
        NSWorkspace.shared.open(URL(fileURLWithPath: path, isDirectory: true))
    }
    public func reveal(_ path: String) {
        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)])
    }
}

/// Which page the menu bar window shows.
public enum VaultScreen: Sendable, Hashable {
    case connecting
    case setup
    case locked
    /// The helper still holds the unlocked vault after an unconfirmed lock; only status, lock, or reauthentication is allowed.
    case recoveryRequired
    case unlocked
    case helperUnavailable(String)
}

/// How an unlock is proven.
public enum UnlockMethod: Sendable, Hashable {
    case password
    case recoveryKey
}

/// The state machine behind the menu bar window. All daemon calls go through the transport.
@MainActor
public final class VaultViewModel: ObservableObject {
    // MARK: Published state

    @Published public private(set) var screen: VaultScreen = .connecting {
        didSet {
            if oldValue != screen { onScreenChange?(screen) }
        }
    }
    @Published public private(set) var status: DaemonStatus?
    @Published public private(set) var storage: StorageStats?
    @Published public private(set) var lastSync: SyncResult?
    @Published public private(set) var probeResult: ProbeResult?
    /// Shown once after `init_vault`, until the user confirms it was saved.
    @Published public private(set) var pendingRecoveryKey: InitVaultResult?
    @Published public private(set) var uploadProgress: UploadProgress?
    /// Every file of every upload batch since the last unlock, queued to finished. Memory only.
    @Published public private(set) var transfers: [UploadTransferItem] = []
    @Published public private(set) var durableJobs: [DurableTransferJob] = []
    @Published public private(set) var durableProgress: DurableTransferProgress?
    @Published public private(set) var isRunningDurableQueue = false
    @Published public private(set) var isUpdatingDurablePolicy = false
    @Published public private(set) var durableNetwork: NetworkClass = .unknown
    @Published public private(set) var durableWindows: [TransferWindow] = []
    @Published public private(set) var durablePolicyBlock: String?
    @Published public private(set) var automaticallyRunDurableQueue = false {
        didSet { if !automaticallyRunDurableQueue { pendingDurableArm = nil } }
    }
    private var pendingDurableArm: UUID?
    private var durableArmGeneration: UInt64 = 0
    public private(set) var durableSession = UUID()
    private var durableSnapshotRevision: UInt64 = 0
    private var durableAdmissionRevision: UInt64 = 0
    // Network delivery/acknowledgement is independent of policy and automatic-mode revisions.
    private var durableNetworkGeneration: UInt64 = 0
    private var durablePolicyApplied = false
    private var durableNetworkApplied = false
    private var checkingDurableAdmission = false
    private var locking = false
    private var lockGeneration: UInt64 = 0
    private var activeLockTask: Task<LockResult, any Error>?
    private var unlockRPCInFlight = 0
    @Published public private(set) var recoveryAuthenticationRequired = false
    // Timing only: survives lock/helper loss/reset; no vault identity or secrets.
    // Conservative across vault switches, bounded to ssync-net's one-hour maximum.
    @Published private var uploadBusyUntil: ContinuousClock.Instant?
    var uploadNow: () -> ContinuousClock.Instant = { ContinuousClock.now }

    public var uploadRetryAfterMs: UInt64 {
        guard let until = uploadBusyUntil else { return 0 }
        let remaining = uploadNow().duration(to: until)
        guard remaining > .zero else { return 0 }
        let c = remaining.components
        return UInt64(c.seconds) * 1000 + UInt64((c.attoseconds + 999_999_999_999_999) / 1_000_000_000_000_000)
    }

    private func observeUploadBusy(_ error: any Error) {
        guard let e = error as? DaemonError, e.code == .uploadBusy, let ms = e.retryAfterMs else { return }
        let next = uploadNow().advanced(by: .milliseconds(Int64(min(ms, DaemonError.maxRetryAfterMs))))
        uploadBusyUntil = max(uploadBusyUntil ?? next, next)
    }

    private func clearExpiredUploadCooldown() {
        if uploadRetryAfterMs == 0 { uploadBusyUntil = nil }
    }
    /// Set while the Duplicate Resolution sheet must be shown; nothing of it is uploaded yet.
    @Published public var pendingConflictBatch: PendingUploadBatch?
    private var resolvedConflictBatchIDs: Set<String> = []
    @Published public private(set) var isCheckingConflicts = false
    /// True while the transfer queue is being worked through.
    @Published public private(set) var isUploading = false
    /// Short operation in progress (label shown next to a spinner); nil when idle.
    @Published public private(set) var busyAction: String?
    /// Error messages in arrival order; the first is shown until dismissed, later ones never replace it.
    @Published public private(set) var errorMessages: [String] = []
    @Published public private(set) var infoMessage: String?
    /// A successful unmount can still leave dirty staged files in the live helper after upload_busy.
    @Published public private(set) var unmountLeftPendingStage = false
    /// True when a usable Touch ID session is saved (and the locked mark is absent).
    @Published public private(set) var hasSavedSession = false
    /// Set when `Lock & Require Password` could neither delete the saved session nor store the locked mark.
    @Published public private(set) var sessionRevokeFailed = false
    @Published public private(set) var biometryStatus: BiometryStatus = .unavailable
    /// True while the transfer queue is paused: the file in flight finishes, queued ones wait.
    @Published public private(set) var isTransfersPaused = false
    /// What the server holds for this vault (`server_stats`); nil until loaded and after lock.
    @Published public private(set) var serverStats: ServerStats?
    @Published public private(set) var isLoadingServerStats = false

    @Published public private(set) var devices: [PairedDevice] = []
    @Published public private(set) var pairingQR: DevicePairingQr?
    @Published public private(set) var syncFolders: [SyncFolderInfo] = []
    // Server maintenance (checkpoint publication, plan-only GC declaration).
    @Published public private(set) var maintenanceFeatures: StorageFeaturesInfo?
    @Published public private(set) var checkpointTrust = false
    @Published public private(set) var checkpointNote: String?
    @Published public private(set) var checkpointSeq: UInt64?
    @Published public private(set) var gcPreview: GcLivePreviewResult?
    @Published public private(set) var gcReport: GcDeclareResult?
    @Published public private(set) var gcNote: String?
    /// Core's frozen, not yet settled GC declaration (`gc_declare_pending`); nil when none or an older helper.
    /// Only this exact snapshot can be retried or forgotten; the app never rebuilds one.
    @Published public private(set) var gcPending: GcPendingSnapshot?
    @Published public private(set) var gcPendingUnavailable = false
    @Published public private(set) var gcMismatch: GcMismatchedRecord?
    /// The helper's GC action contract (`gc_capabilities`), read with the pending state. nil when the helper lacks
    /// it, answered malformed, or the read failed: then Declare and the stale-head discard stay disabled.
    @Published public private(set) var gcCapabilities: GcCapabilities?
    private var gcPendingRead: UInt64 = 0
    /// Managed §11 sweep: journaled sweep identities that a reclaim will resume (`managed_sweep_pending`).
    @Published public private(set) var managedPending: [ManagedSweepPendingItem] = []
    /// The sealed manifest currently on screen (`managed_sweep_preview`); nil when nothing is sealed.
    @Published public private(set) var managedPreview: ManagedSweepPreview?
    /// The last reclaim receipt (`managed_sweep_confirm` → `done`).
    @Published public private(set) var managedReceipt: ManagedSweepReceipt?
    /// The last `managed_sweep_confirm` outcome string.
    @Published public private(set) var managedOutcome: String?
    @Published public private(set) var managedNote: String?
    /// True while a managed sweep call is in flight; every sweep control is disabled until it settles.
    @Published public private(set) var isManagedBusy = false
    /// True when the server token is read-only: `status.read_only`, or a `forbidden` reply this session.
    @Published public private(set) var isReadOnly = false {
        didSet { if isReadOnly && automaticallyRunDurableQueue { automaticallyRunDurableQueue = false } }
    }
    /// Why the last `server_stats` failed (other than being offline); nil when it worked.
    @Published public private(set) var serverStatsError: String?
    /// True after a sync or server request failed because the server could not be reached.
    @Published public private(set) var isServerOffline = false
    /// Mirrors the login item registration.
    @Published public private(set) var launchAtLoginEnabled: Bool
    /// Selected slot on the Lock screen when Stealth Mode is OFF (`"auto"` or a slot ID).
    @Published public var selectedLockSlotID: String = "auto" {
        didSet { refreshSessionAvailability() }
    }

    /// Called synchronously whenever `screen` changes. The Vault Browser uses it to wipe decrypted state the
    /// moment the vault stops being unlocked.
    public var onScreenChange: ((VaultScreen) -> Void)?
    /// Called after a sync that changed the index and after an upload batch was flushed.
    public var onContentChanged: (() -> Void)?

    // MARK: Dependencies

    public let transport: RecoveryFencedTransport
    public let sessionStore: any SessionKeyStore
    private let sessionStoreResolver: (String) -> any SessionKeyStore
    public let preferences: AppPreferences
    public let autoLock: AutoLockController?
    public let workspace: any WorkspaceActions
    public let launchAtLogin: any LaunchAtLoginService
    /// Sandbox access to the sources picked for the persistent queue; held until lock.
    public let sourceScopes: SecurityScopeRegistry
    /// Set by a `forbidden` reply; kept until lock, reset or a token change so an older helper that
    /// omits `read_only` still shows the read-only state.
    private var forbiddenSeen = false
    private var eventTask: Task<Void, Never>?
    private var eventContinuation: AsyncStream<(UInt64, DaemonEvent)>.Continuation?
    private let eventStreamEpoch = EventEpochBox()
    private var minUnlockedEventEpoch: UInt64 = 0
    private var unlockedSessionEpoch: UInt64 = 0
    private var postUnlockStorageTask: Task<Void, Never>?
    private var started = false

    public init(
        transport: any DaemonTransport,
        sessionStore: any SessionKeyStore,
        preferences: AppPreferences,
        autoLock: AutoLockController? = nil,
        workspace: any WorkspaceActions = NSWorkspaceActions(),
        launchAtLogin: (any LaunchAtLoginService)? = nil,
        sourceScopes: SecurityScopeRegistry = SecurityScopeRegistry(),
        sessionStoreResolver: ((String) -> any SessionKeyStore)? = nil
    ) {
        self.transport = RecoveryFencedTransport(base: transport)
        self.sessionStore = sessionStore
        self.sessionStoreResolver = sessionStoreResolver ?? { slotID in
            if slotID == HostInstanceSlot.defaultID { return sessionStore }
            #if !(SSYNC_QUEUE_UI_FIXTURE || SSYNC_RECOVERY_UI_FIXTURE)
            return KeychainSessionStore(slotID: slotID)
            #else
            return sessionStore
            #endif
        }
        self.preferences = preferences
        self.autoLock = autoLock
        self.workspace = workspace
        self.sourceScopes = sourceScopes
        #if SSYNC_QUEUE_UI_FIXTURE || SSYNC_RECOVERY_UI_FIXTURE
        // This build has no system login-item service to fall back to: the app must inject one.
        guard let injected = launchAtLogin else {
            fatalError("UI fixture builds must inject a LaunchAtLoginService")
        }
        let login = injected
        #else
        let login = launchAtLogin ?? SMAppServiceLaunchAtLogin()
        #endif
        self.launchAtLogin = login
        self.launchAtLoginEnabled = login.isEnabled

        let (stream, continuation) = AsyncStream<(UInt64, DaemonEvent)>.makeStream()
        eventContinuation = continuation
        let epochBox = eventStreamEpoch
        transport.setEventHandler { event in
            let tag = epochBox.withLock { $0 }
            continuation.yield((tag, event))
        }
        transport.setTerminationHandler { [weak self] message in
            Task { @MainActor in self?.helperExited(message) }
        }
        eventTask = Task { @MainActor [weak self] in
            for await (tag, event) in stream {
                guard let self else { return }
                self.handleTagged(event, epochTag: tag)
            }
        }

        autoLock?.lockOnSleep = preferences.lockOnSleep
        autoLock?.lockOnScreenLock = preferences.lockOnScreenLock
        autoLock?.idleTimeout = preferences.idleTimeout
        autoLock?.onLock = { [weak self] reason in
            guard let self else { return }
            if reason == .terminate {
                // AppDelegate owns the acknowledged lock/shutdown protocol; do not claim lock here.
            } else {
                Task { await self.lockNow(reason: reason) }
            }
        }
    }

    deinit {
        postUnlockStorageTask?.cancel()
        eventContinuation?.finish()
        eventTask?.cancel()
    }

    // MARK: Derived state

    private var effectiveTouchIDSlotID: String {
        if !preferences.stealthLockScreen,
           selectedLockSlotID != "auto",
           preferences.hostInstances.contains(where: { $0.id == selectedLockSlotID }) {
            return selectedLockSlotID
        }
        return preferences.activeInstanceID
    }

    private var activeSessionStore: any SessionKeyStore {
        sessionStoreResolver(preferences.activeInstanceID)
    }

    private var touchIDTargetSessionStore: any SessionKeyStore {
        sessionStoreResolver(effectiveTouchIDSlotID)
    }

    public var vaultState: VaultStateKind { status?.vaultState ?? .locked }
    public var isMounted: Bool { status?.mounted ?? false }
    public var mountPath: String { status?.mountPath ?? preferences.expandedMountPath }
    public var displayMountPath: String { AppPreferences.abbreviate(mountPath) }
    public var isSyncing: Bool { status?.syncing ?? false }
    public var currentError: String? { errorMessages.first }
    public var isBusy: Bool { busyAction != nil }
    public var canUnlockWithTouchID: Bool { hasSavedSession && biometryStatus.canRemember }

    /// True while mounted with a path or mode that differs from the preferences (a remount applies them).
    /// A field the helper did not report never counts as a change.
    public var mountSettingsChanged: Bool {
        guard isMounted, let s = status else { return false }
        let pathChanged = s.mountPath != nil && s.mountPath != preferences.expandedMountPath
        let modeChanged = s.mountMode != nil && s.mountMode != preferences.mountMode
        return pathChanged || modeChanged
    }

    /// SF Symbol for the menu bar.
    public var menuBarSymbol: String {
        switch screen {
        case .unlocked:
            if isSyncing || isUploading || isRunningDurableQueue || hasActiveTransfers ||
                (uploadProgress?.isActive ?? false) { return "arrow.triangle.2.circlepath" }
            return isMounted ? "externaldrive.fill.badge.checkmark" : "externaldrive.fill"
        case .setup: return "externaldrive.badge.questionmark"
        case .helperUnavailable: return "exclamationmark.triangle"
        case .connecting, .locked, .recoveryRequired: return "lock.shield"
        }
    }

    // MARK: Lifecycle

    /// Starts the helper and loads the current state.
    public func start() async {
        if !started {
            started = true
            autoLock?.start()
        }
        screen = .connecting
        refreshSessionAvailability()
        do {
            try await transport.switchInstanceSlot(preferences.activeInstanceID)
            try await transport.start()
            let s = try await transport.status()
            apply(status: s)
        } catch {
            screen = .helperUnavailable(UserMessages.describe(error))
        }
    }

    /// Re-applies settings changed in the Settings page to the auto-lock controller.
    public func preferencesChanged() {
        autoLock?.lockOnSleep = preferences.lockOnSleep
        autoLock?.lockOnScreenLock = preferences.lockOnScreenLock
        autoLock?.idleTimeout = preferences.idleTimeout
        if !preferences.rememberWithTouchID && hasSavedSession {
            forgetSavedSession()
        }
    }

    public func refreshStatus() async {
        do {
            apply(status: try await transport.status())
        } catch {
            report(error)
        }
    }

    public func dismissError() {
        guard let current = errorMessages.first else { return }
        errorMessages.removeAll { $0 == current }
    }

    public func dismissAllErrors() {
        errorMessages.removeAll()
    }

    public func dismissInfo() { infoMessage = nil }

    /// Shows a short confirmation from the UI layer or the Vault Browser.
    public func showInfo(_ message: String) { infoMessage = message }

    /// Queues a message from the UI layer (it is shown after any earlier message).
    public func showError(_ message: String) { errorMessages.append(message) }

    // MARK: Setup

    public func testConnection(url: String, token: String) async {
        guard let (u, t) = validateServer(url: url, token: token) else { return }
        probeResult = nil
        await performSetup("Testing connection…", url: u, token: t) {
            self.probeResult = try await self.transport.probeServer(url: u, token: t)
            self.infoMessage =
                self.probeResult!.vaultInitialized
                ? "Connected. The server holds a vault you can join."
                : "Connected. The server has no vault yet; you can create one."
        }
    }

    public func createVault(url: String, token: String, deviceName: String, password: String) async {
        guard let (u, t) = validateServer(url: url, token: token), validateNew(deviceName: deviceName, password: password)
        else { return }
        await performSetup("Creating vault…", url: u, token: t) {
            let r = try await self.transport.initVault(url: u, token: t, deviceName: deviceName, password: password)
            self.pendingRecoveryKey = r
            if let s = try? await self.transport.status() { self.apply(status: s) }
            try? await self.applyStoredDurablePolicy()
        }
    }

    /// The user confirmed that the recovery key is stored safely; it is dropped from memory.
    public func confirmRecoveryKeySaved() {
        pendingRecoveryKey = nil
    }

    /// Joins the vault on the server. `trustCheckpoint` (default off) lets the first sync start from the
    /// server's signed checkpoint instead of replaying the whole log.
    public func joinVault(
        url: String, token: String, deviceName: String, password: String, trustCheckpoint: Bool = false
    ) async {
        guard let (u, t) = validateServer(url: url, token: token), validateNew(deviceName: deviceName, password: password)
        else { return }
        await performSetup("Joining vault…", url: u, token: t) {
            _ = try await self.transport.configureAndJoin(
                url: u, token: t, deviceName: deviceName, password: password, trustCheckpoint: trustCheckpoint)
            if let s = try? await self.transport.status() { self.apply(status: s) }
            try? await self.applyStoredDurablePolicy()
        }
    }

    private func validateServer(url: String, token: String) -> (String, String)? {
        let u = ServerAddress.normalize(url)
        let t = token.trimmingCharacters(in: .whitespacesAndNewlines)
        guard ServerAddress.isValid(u) else {
            errorMessages.append("Enter the server address, starting with https://.")
            return nil
        }
        guard !t.isEmpty else {
            errorMessages.append("Enter the bearer token or load it from a file.")
            return nil
        }
        return (u, t)
    }

    private func validateNew(deviceName: String, password: String) -> Bool {
        if deviceName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            errorMessages.append("Enter a name for this Mac.")
            return false
        }
        if password.isEmpty {
            errorMessages.append("Enter the vault password.")
            return false
        }
        return true
    }

    /// True when the address uses plain HTTP; the UI must get a confirmation first.
    public nonisolated static func isInsecure(url: String) -> Bool { ServerAddress.isInsecure(url) }

    // MARK: Connection

    /// Changes the server address and/or token while unlocked. Local data, pins and cache stay.
    /// The UI must have confirmed an `http://` address first. Returns true on success.
    @discardableResult
    public func updateConnection(url: String, token: String, deviceName: String) async -> Bool {
        guard vaultState == .unlocked else {
            errorMessages.append("Unlock the vault before changing the server.")
            return false
        }
        guard let (u, t) = validateServer(url: url, token: token) else { return false }
        let name = deviceName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty else {
            errorMessages.append("Enter a name for this Mac.")
            return false
        }
        var ok = false
        await perform("Updating server…") {
            let r = try await self.transport.updateConnection(url: u, token: t, deviceName: name)
            // A new token may carry a different role: forget a `forbidden` seen with the old one.
            self.forbiddenSeen = false
            if var s = (try? await self.transport.status()) ?? self.status {
                // The fresh status carries the new token's `read_only`; the reply's fields win.
                s.serverURL = r.serverURL
                s.deviceName = r.deviceName
                self.apply(status: s)
            }
            self.infoMessage = "Server settings updated. Local files, pins and cache were kept."
            ok = true
        }
        return ok
    }

    // MARK: Vault password

    /// Changes the vault password while unlocked, proven by the current password or the recovery key.
    /// The helper re-wraps the vault key on the server; files are not re-encrypted and the recovery key stays.
    /// Returns true on success. Secrets are never stored or logged.
    @discardableResult
    public func changePassword(auth: PasswordChangeAuth, newPassword: String, confirmPassword: String) async -> Bool {
        guard vaultState == .unlocked else {
            errorMessages.append("Unlock the vault before changing the password.")
            return false
        }
        guard !refuseIfReadOnly("change the vault password") else { return false }
        if let problem = Self.passwordChangeProblem(auth: auth, newPassword: newPassword, confirmPassword: confirmPassword) {
            errorMessages.append(problem)
            return false
        }
        let sentAuth: PasswordChangeAuth
        switch auth {
        case .currentPassword: sentAuth = auth
        case .recoveryKey(let key): sentAuth = .recoveryKey(key.trimmingCharacters(in: .whitespacesAndNewlines))
        }
        var ok = false
        await perform("Changing password…") {
            do {
                _ = try await self.transport.changePassword(auth: sentAuth, newPassword: newPassword)
                self.infoMessage =
                    "Vault password changed. Other devices will switch to the new password on their next sync."
                ok = true
            } catch let e as DaemonError where e.code == .cancelled {
                // The server's precondition failed: another device changed the password first.
                self.errorMessages.append(
                    "The vault password changed on another device while saving. Sync and try again.")
            } catch let e as DaemonError where e.code == .wrongPassword {
                switch sentAuth {
                case .currentPassword: self.errorMessages.append("The current vault password is not correct.")
                case .recoveryKey: self.errorMessages.append("The recovery key is not correct.")
                }
            }
        }
        return ok
    }

    /// The first reason the inputs cannot be sent yet, or nil when they are valid. Used by the sheet too.
    public nonisolated static func passwordChangeProblem(
        auth: PasswordChangeAuth, newPassword: String, confirmPassword: String
    ) -> String? {
        switch auth {
        case .currentPassword(let old) where old.isEmpty:
            return "Enter your current vault password."
        case .recoveryKey(let key) where key.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty:
            return "Enter your recovery key."
        default: break
        }
        if newPassword.isEmpty { return "Enter a new vault password." }
        if newPassword != confirmPassword { return "New passwords do not match." }
        if case .currentPassword(let old) = auth, old == newPassword {
            return "Choose a new password that differs from the current one."
        }
        return nil
    }

    /// Validates input before rotating the recovery key.
    public nonisolated static func recoveryRotationProblem(auth: PasswordChangeAuth) -> String? {
        switch auth {
        case .currentPassword(let old) where old.isEmpty:
            return "Enter your current vault password."
        case .recoveryKey(let key) where key.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty:
            return "Enter your recovery key."
        default:
            return nil
        }
    }

    /// Rotates the vault recovery key while unlocked, proven by the current password or recovery key.
    /// Returns the one-time `InitVaultResult` on success without storing or logging the new key.
    public func rotateRecoveryKey(auth: PasswordChangeAuth) async -> InitVaultResult? {
        guard vaultState == .unlocked else {
            errorMessages.append("Unlock the vault before rotating the recovery key.")
            return nil
        }
        guard !refuseIfReadOnly("rotate the recovery key") else { return nil }
        if let problem = Self.recoveryRotationProblem(auth: auth) {
            errorMessages.append(problem)
            return nil
        }
        let sentAuth: PasswordChangeAuth
        switch auth {
        case .currentPassword: sentAuth = auth
        case .recoveryKey(let key): sentAuth = .recoveryKey(key.trimmingCharacters(in: .whitespacesAndNewlines))
        }
        var rotated: InitVaultResult?
        await perform("Rotating recovery key…") {
            do {
                rotated = try await self.transport.rotateRecoveryKey(auth: sentAuth)
            } catch let e as DaemonError where e.code == .cancelled {
                self.errorMessages.append(
                    "The vault header changed on another device while saving. Sync and try again.")
            } catch let e as DaemonError where e.code == .wrongPassword {
                switch sentAuth {
                case .currentPassword: self.errorMessages.append("The current vault password is not correct.")
                case .recoveryKey: self.errorMessages.append("The recovery key is not correct.")
                }
            }
        }
        return rotated
    }

    // MARK: Space reserve

    /// Sends the "minimum free space" preference to the helper. Called after every unlock and on change.
    public func applySpaceReserve() async {
        guard vaultState == .unlocked else { return }
        do {
            let r = try await transport.setSpaceReserve(bytes: preferences.minFreeBytes)
            if var s = status {
                s.spaceReserveBytes = r.reserveBytes
                status = s
            }
        } catch {
            report(error)
        }
    }

    // MARK: Unlock

    public func unlock(secret: String, method: UnlockMethod) async {
        guard !secret.isEmpty else {
            errorMessages.append(method == .password ? "Enter the vault password." : "Enter the recovery key.")
            return
        }
        let path = preferences.expandedMountPath
        let autoMount = recoveryAuthenticationRequired ? false : preferences.autoMount
        let mode = preferences.mountMode
        let cleanSecret = method == .recoveryKey ? secret.trimmingCharacters(in: .whitespacesAndNewlines) : secret

        func attemptUnlock() async throws -> UnlockResult {
            self.unlockRPCInFlight += 1
            defer { self.unlockRPCInFlight -= 1 }
            switch method {
            case .password:
                return try await self.transport.unlockPassword(
                    cleanSecret, mountPath: path, autoMount: autoMount, mountMode: mode)
            case .recoveryKey:
                return try await self.transport.unlockRecoveryKey(
                    cleanSecret, mountPath: path, autoMount: autoMount, mountMode: mode)
            }
        }

        await perform("Unlocking…", allowDuringRecovery: true) {
            let autoRoute = !self.recoveryAuthenticationRequired &&
                (self.preferences.stealthLockScreen || self.selectedLockSlotID == "auto")
            let explicitSlot = (!self.preferences.stealthLockScreen && self.selectedLockSlotID != "auto")
                ? self.selectedLockSlotID : nil
            let originalSlot = self.preferences.activeInstanceID

            if let explicitSlot, explicitSlot != originalSlot, !self.recoveryAuthenticationRequired {
                try await self.transport.switchInstanceSlot(explicitSlot)
                self.preferences.activeInstanceID = explicitSlot
            }

            do {
                let r = try await attemptUnlock()
                self.cancelInFlightLockForReunlock()
                self.sessionRevokeFailed = false
                self.clearRecoveryFence()
                await self.didUnlock(r)
                await self.rememberSessionIfWanted()
            } catch let firstError as DaemonError
                where autoRoute && self.preferences.hostInstances.count > 1 &&
                    (firstError.code == .wrongPassword || firstError.code == .notConfigured)
            {
                let otherSlots = self.preferences.hostInstances.map(\.id).filter { $0 != originalSlot }
                var matched: (String, UnlockResult)?
                for candidate in otherSlots {
                    do {
                        try await self.transport.switchInstanceSlot(candidate)
                        let res = try await attemptUnlock()
                        matched = (candidate, res)
                        break
                    } catch let candErr as DaemonError
                        where candErr.code == .wrongPassword || candErr.code == .notConfigured
                    {
                        continue
                    }
                }
                if let (matchedSlot, r) = matched {
                    self.cancelInFlightLockForReunlock()
                    self.preferences.activeInstanceID = matchedSlot
                    self.sessionRevokeFailed = false
                    self.clearRecoveryFence()
                    await self.didUnlock(r)
                    await self.rememberSessionIfWanted()
                } else {
                    try? await self.transport.switchInstanceSlot(originalSlot)
                    throw DaemonError(code: .wrongPassword, message: "Wrong password.")
                }
            }
        }
    }

    public func unlockWithTouchID() async {
        let path = preferences.expandedMountPath
        let autoMount = recoveryAuthenticationRequired ? false : preferences.autoMount
        let mode = preferences.mountMode
        let targetSlot = recoveryAuthenticationRequired ? preferences.activeInstanceID : effectiveTouchIDSlotID
        let store = sessionStoreResolver(targetSlot)
        busyAction = "Waiting for Touch ID…"
        defer { busyAction = nil }
        let key: String?
        do {
            key = try await store.load(reason: "unlock your sSync vault")
        } catch SessionKeyStoreError.userCancelled {
            return
        } catch {
            // Any Keychain failure means "no saved session": ask for the password.
            store.eraseAndMarkLocked()
            refreshSessionAvailability()
            errorMessages.append(UserMessages.describe(error))
            return
        }
        guard let key else {
            refreshSessionAvailability()
            errorMessages.append("No saved session. Unlock with your password.")
            return
        }
        busyAction = "Unlocking…"
        do {
            if !recoveryAuthenticationRequired && targetSlot != preferences.activeInstanceID {
                try await transport.switchInstanceSlot(targetSlot)
                preferences.activeInstanceID = targetSlot
            }
            let r: UnlockResult = try await {
                self.unlockRPCInFlight += 1
                defer { self.unlockRPCInFlight -= 1 }
                return try await self.transport.unlockSessionKey(
                    key, mountPath: path, autoMount: autoMount, mountMode: mode)
            }()
            cancelInFlightLockForReunlock()
            clearRecoveryFence()
            await didUnlock(r)
        } catch let e as DaemonError where e.code == .wrongPassword || e.code == .invalidArgument || e.code == .notConfigured {
            store.eraseAndMarkLocked()
            refreshSessionAvailability()
            errorMessages.append("The saved session is no longer valid. Unlock with your password.")
        } catch {
            report(error)
        }
    }

    private func didUnlock(_ r: UnlockResult) async {
        cancelPostUnlockStorageRefresh()
        errorMessages.removeAll()
        unmountLeftPendingStage = false
        var s = (try? await transport.status()) ?? status ?? DaemonStatus(vaultState: .unlocked)
        s.vaultState = .unlocked
        s.mounted = r.mounted
        if let p = r.mountPath { s.mountPath = p }
        if let m = r.mountMode { s.mountMode = m }
        s.headSeq = max(s.headSeq, r.headSeq)
        apply(status: s)
        await applySpaceReserve()
        await applyStoredTransferLimits()
        try? await applyStoredDurablePolicy()
        if s.storage == nil {
            await refreshStorage()
        } else {
            let epoch = unlockedSessionEpoch
            postUnlockStorageTask = Task { @MainActor [weak self] in
                guard let self, self.isUnlockedSessionActive(epoch) else { return }
                await self.refreshStorage()
            }
        }
        if r.mounted && preferences.openFinderOnUnlock {
            workspace.openInFinder(s.mountPath ?? preferences.expandedMountPath)
        }
    }

    private func cancelPostUnlockStorageRefresh() {
        unlockedSessionEpoch &+= 1
        postUnlockStorageTask?.cancel()
        postUnlockStorageTask = nil
    }

    private func isUnlockedSessionActive(_ epoch: UInt64) -> Bool {
        vaultState == .unlocked && !locking && !recoveryAuthenticationRequired
            && unlockedSessionEpoch == epoch
    }

    private func rememberSessionIfWanted() async {
        let store = activeSessionStore
        biometryStatus = store.biometryStatus
        guard preferences.rememberWithTouchID, biometryStatus.canRemember else {
            if hasSavedSession { forgetSavedSession() }
            return
        }
        do {
            let exported = try await transport.exportSessionKey()
            try store.save(sessionKeyB64: exported.sessionKeyB64)
        } catch {
            errorMessages.append("Touch ID could not be set up: \(UserMessages.describe(error))")
        }
        refreshSessionAvailability()
    }

    private func forgetSavedSession() {
        let outcome = activeSessionStore.eraseAndMarkLocked()
        sessionRevokeFailed = !outcome.sessionRevoked
        refreshSessionAvailability()
    }

    public func refreshSessionAvailability() {
        let store = touchIDTargetSessionStore
        biometryStatus = store.biometryStatus
        hasSavedSession = store.hasUsableSession()
    }

    // MARK: Multi-Host Instances

    /// Switches to another configured vault instance slot (locks the current vault first if unlocked).
    public func switchHostInstance(to slotID: String) async {
        guard HostInstanceSlot.isValidSlotID(slotID),
              preferences.hostInstances.contains(where: { $0.id == slotID }) else { return }
        if vaultState == .unlocked {
            await lockNow()
            guard vaultState != .unlocked, !recoveryAuthenticationRequired else { return }
        }
        guard !locking, !recoveryAuthenticationRequired else { return }
        await perform("Switching vault…") {
            try await self.transport.switchInstanceSlot(slotID)
            self.preferences.activeInstanceID = slotID
            self.selectedLockSlotID = self.preferences.stealthLockScreen ? "auto" : slotID
            self.probeResult = nil
            self.pendingRecoveryKey = nil
            self.status = nil
            self.refreshSessionAvailability()
            let s = try await self.transport.status()
            self.apply(status: s)
        }
    }

    /// Creates a new isolated host instance slot, locks the current vault if open, and enters Setup for the new host.
    public func beginAddHostInstance(alias: String? = nil) async {
        if vaultState == .unlocked {
            await lockNow()
            guard vaultState != .unlocked, !recoveryAuthenticationRequired else { return }
        }
        guard !locking, !recoveryAuthenticationRequired else { return }
        let newSlot = preferences.createHostInstanceSlot(alias: alias)
        await switchHostInstance(to: newSlot.id)
    }

    /// Cancels an unconfigured newly added host instance and returns to the first remaining instance.
    public func cancelUnconfiguredHostInstance() async {
        guard screen == .setup, preferences.hostInstances.count > 1 else { return }
        let currentID = preferences.activeInstanceID
        sessionStoreResolver(currentID).eraseAndMarkLocked()
        preferences.removeHostInstance(id: currentID)
        let fallbackID = preferences.activeInstanceID
        await switchHostInstance(to: fallbackID)
    }

    // MARK: Lock

    private func cancelInFlightLockForReunlock() {
        lockGeneration &+= 1
        activeLockTask?.cancel()
        activeLockTask = nil
        locking = false
    }

    /// Locks the vault. The Touch ID session stays saved, so the next unlock can use Touch ID.
    public func lockNow(reason: AutoLockReason? = nil) async {
        guard !locking, vaultState == .unlocked || reason == nil else { return }
        locking = true
        lockGeneration &+= 1
        let myGen = lockGeneration
        fenceUnlockedEvents()
        automaticallyRunDurableQueue = false
        pendingDurableArm = nil
        durableArmGeneration &+= 1
        durableAdmissionRevision &+= 1
        durableSession = UUID()
        sourceScopes.releaseAll()
        // Fence immediately: the lock flush/retry itself may take time, during which ordinary
        // UI requests must not race the security-triggered teardown.
        requireRecoveryAuthentication()
        let task = Task { @MainActor () -> LockResult in
            do {
                return try await self.transport.lock()
            } catch let error as DaemonError where error.code == .uploadBusy {
                guard let retryAfterMs = error.retryAfterMs else { throw error }
                try await Task.sleep(
                    for: .milliseconds(Int64(min(retryAfterMs, DaemonError.maxRetryAfterMs)) + 50))
                try Task.checkCancellation()
                while self.unlockRPCInFlight > 0 {
                    try await Task.sleep(for: .milliseconds(10))
                    try Task.checkCancellation()
                }
                guard self.lockGeneration == myGen else { throw CancellationError() }
                return try await self.transport.lock()
            }
        }
        activeLockTask = task
        defer {
            if lockGeneration == myGen {
                locking = false
                activeLockTask = nil
            }
        }
        do {
            _ = try await task.value
            guard lockGeneration == myGen, !Task.isCancelled else { return }
            clearRecoveryFence()
            applyLocked()
            if let s = try? await transport.status(), lockGeneration == myGen { apply(status: s) }
        } catch {
            guard lockGeneration == myGen, !(error is CancellationError) else { return }
            // Keep the dirty stage alive, but fence every ordinary helper request until the user
            // authenticates recovery or a later lock is positively acknowledged.
            requireRecoveryAuthentication()
            report(error)
            if let s = try? await transport.status(), lockGeneration == myGen { apply(status: s) }
        }
    }

    private func fenceUnlockedEvents() {
        minUnlockedEventEpoch = eventStreamEpoch.withLock {
            $0 &+= 1
            return $0
        }
    }

    /// Locks and forgets the Touch ID session, so the next unlock needs the password.
    public func lockAndRequirePassword() async {
        await lockNow()
        guard vaultState == .locked else {
            // An unconfirmed flush must not tell the user that credentials were revoked or the
            // helper's key was erased. Keep the helper fenced and preserve the session for recovery.
            refreshSessionAvailability()
            return
        }
        let outcome = activeSessionStore.eraseAndMarkLocked()
        sessionRevokeFailed = !outcome.sessionRevoked
        refreshSessionAvailability()
    }

    private func requireRecoveryAuthentication() {
        cancelPostUnlockStorageRefresh()
        gcMismatch = nil
        gcPendingRead &+= 1
        recoveryAuthenticationRequired = true
        transport.setRecoveryFence(true)
        if vaultState == .unlocked { screen = .recoveryRequired }
    }

    private func clearRecoveryFence() {
        recoveryAuthenticationRequired = false
        transport.setRecoveryFence(false)
    }

    private func applyLocked() {
        fenceUnlockedEvents()
        pendingRecoveryKey = nil
        var s = status ?? DaemonStatus(vaultState: .locked)
        if s.vaultState == .unlocked { s.vaultState = .locked }
        s.mounted = false
        s.syncing = false
        uploadProgress = nil
        wipeTransfers()
        storage = nil
        wipeServerState()
        apply(status: s)
    }

    /// Forgets the server dashboard, offline flag, every maintenance result (checkpoint, GC, managed sweep)
    /// and the read-only state. Called on lock, reset and whenever the vault stops being unlocked.
    private func wipeServerState() {
        cancelPostUnlockStorageRefresh()
        serverStats = nil
        serverStatsError = nil
        isLoadingServerStats = false
        devices = []
        pairingQR = nil
        syncFolders = []
        isServerOffline = false
        maintenanceFeatures = nil
        checkpointTrust = false
        checkpointNote = nil
        checkpointSeq = nil
        gcPreview = nil
        gcReport = nil
        gcNote = nil
        gcPendingRead &+= 1
        gcPendingUnavailable = false
        gcPending = nil
        gcMismatch = nil
        gcCapabilities = nil
        wipeManagedState()
        managedPending = []
        isManagedBusy = false
        forbiddenSeen = false
        isReadOnly = false
    }

    private func wipeManagedState() {
        managedPreview = nil
        managedReceipt = nil
        managedOutcome = nil
        managedNote = nil
    }

    /// True (and an explanation is queued) when the token is read-only, so a write is not even sent.
    public func refuseIfReadOnly(_ action: String) -> Bool {
        guard isReadOnly else { return false }
        errorMessages.append("This server token is read-only, so you cannot \(action). Use a token with write access.")
        return true
    }

    // MARK: Dashboard actions

    public func syncNow() async {
        await perform("Syncing…") {
            do {
                let r = try await self.transport.syncNow()
                self.isServerOffline = false
                self.applySync(r)
            } catch let e as DaemonError where e.code == .network {
                self.isServerOffline = true
                throw e
            }
        }
    }

    public func toggleMount() async {
        if isMounted { await unmount() } else { await mount() }
    }

    public func mount() async {
        guard !recoveryAuthenticationRequired else { return }
        await perform("Mounting…") { try await self.mountWithPreferences() }
    }

    public func unmount() async {
        guard !recoveryAuthenticationRequired else { return }
        unmountLeftPendingStage = false
        await perform("Unmounting…") { try await self.unmountNow() }
    }

    /// Applies the current mount path and mode: unmounts first when mounted, then mounts again.
    /// Does nothing while the vault is not unlocked.
    public func remount() async {
        guard vaultState == .unlocked, !recoveryAuthenticationRequired else { return }
        await perform("Remounting…") {
            if self.isMounted { try await self.unmountNow() }
            try await self.mountWithPreferences()
        }
    }

    private func mountWithPreferences() async throws {
        let path = preferences.expandedMountPath
        let mode = preferences.mountMode
        let r = try await transport.mount(at: path, mode: mode)
        applyMount(MountChanged(mounted: r.mounted, mountPath: r.mountPath ?? path, mountMode: r.mountMode))
    }

    private func unmountNow() async throws {
        do {
            let r = try await transport.unmount()
            applyMount(MountChanged(mounted: r.mounted, mountPath: status?.mountPath))
        } catch {
            if let s = try? await transport.status() {
                var merged = s
                merged.mountPath = s.mountPath ?? (s.mounted ? status?.mountPath : nil)
                merged.mountMode = s.mountMode ?? (s.mounted ? status?.mountMode : nil)
                apply(status: merged)
            }
            if (status?.pendingUploads ?? 0) > 0 {
                unmountLeftPendingStage = true
                if status?.mounted == false {
                    infoMessage = "Unmounted, but staged changes are still pending upload. They remain in this helper until recovery or a confirmed lock."
                }
            }
            throw error
        }
    }

    public func openInFinder() async {
        if !isMounted { await mount() }
        if isMounted { workspace.openInFinder(mountPath) }
    }

    public func refreshStorage() async {
        guard vaultState == .unlocked, !locking, !recoveryAuthenticationRequired else { return }
        let epoch = unlockedSessionEpoch
        if let s = try? await transport.storageStats() {
            guard isUnlockedSessionActive(epoch) else { return }
            storage = s
        }
        guard isUnlockedSessionActive(epoch) else { return }
        let features = try? await transport.storageFeatures()
        guard isUnlockedSessionActive(epoch) else { return }
        maintenanceFeatures = features
        let trusted = (try? await transport.checkpointTrust())?.trusted ?? false
        guard isUnlockedSessionActive(epoch) else { return }
        checkpointTrust = trusted
        await refreshGcPending()
        guard isUnlockedSessionActive(epoch) else { return }
        if features?.supported == true { await refreshManagedSweep() }
    }

    /// Opt this session into trusting the checkpoint publisher for a first
    /// fill of an empty catalog. Reset by locking; never persisted.
    public func setCheckpointTrust(_ allow: Bool) async {
        await perform(allow ? "Trusting checkpoint publisher…" : "Updating…") {
            self.checkpointTrust = (try await self.transport.setCheckpointTrust(allow)).trusted
        }
    }

    /// Publish the encrypted checkpoint at the verified head. The result is a
    /// hint for other devices, nothing more.
    public func publishCheckpoint() async {
        guard !refuseIfReadOnly("publish a checkpoint") else { return }
        await perform("Publishing checkpoint…") {
            let r = try await self.transport.publishCheckpoint()
            self.checkpointNote = nil
            switch r.outcome {
            case "published":
                self.checkpointSeq = r.seq
            case "superseded":
                self.checkpointSeq = r.seq
                self.checkpointNote = "Another device already published a newer checkpoint."
            case "empty": self.checkpointNote = "Nothing to publish yet."
            case "not_current": self.checkpointNote = "The server moved on while publishing; sync and try again."
            case "unverified": self.checkpointNote = "The log history could not be fully verified; sync and try again."
            case "diverged":
                self.checkpointNote = "This Mac's catalog does not match the verified history. Sync from scratch first."
            case "too_large": self.checkpointNote = "The vault state is larger than the server accepts."
            case "unsupported": self.checkpointNote = "The server does not offer the checkpoint cache to this credential."
            default: self.checkpointNote = "The publication reply was lost. Try again to learn the current state."
            }
        }
    }

    /// Local-only preview of what a declaration would cover. No network traffic.
    public func gcPreview() async {
        await perform("Inspecting live files…") {
            let p = try await self.transport.gcLivePreview()
            self.gcPreview = p
            self.gcReport = nil
            self.gcNote = nil
        }
    }

    /// The confirmed declaration, after the user's explicit consent. Plan
    /// only: nothing is ever deleted and no space is reclaimed.
    ///
    /// Fresh declarations only. A frozen declaration is resumed by `retryGcDeclaration` alone: the helper's
    /// fresh declare must never resume one. The confirmation can outlive the state it was opened on (and the
    /// helper can be replaced underneath it), so the helper's GC action contract and the pending state are read
    /// again after the consent; only a helper answering the supported version is sent `gc_declare_fresh`, which
    /// it runs cancellably and refuses with `conflict` while a declaration is pending.
    public func gcDeclare() async {
        guard vaultState == .unlocked, !locking, !isBusy, !gcPendingUnavailable else { return }
        guard gcPending == nil else {
            gcNote = Self.gcPendingBlocksDeclare
            return
        }
        guard !refuseIfReadOnly("declare a plan") else { return }
        await perform("Declaring live files…") {
            self.gcPendingRead &+= 1
            let read = self.gcPendingRead
            let capabilities = await self.readGcCapabilities()
            let (pending, unavailable) = await self.readGcPending()
            guard self.vaultState == .unlocked, !self.locking, read == self.gcPendingRead else { return }
            self.gcCapabilities = capabilities
            self.gcPending = pending
            self.gcPendingUnavailable = unavailable
            guard !unavailable else { return }
            // The helper may have been replaced since the last read: re-check its contract before sending.
            guard capabilities?.allowsFreshDeclare == true else {
                self.gcNote = Self.gcActionsUnavailable
                return
            }
            guard pending == nil else {
                self.gcNote = Self.gcPendingBlocksDeclare
                return
            }
            // A report of an earlier declaration says nothing about the one being made now.
            self.gcReport = nil
            let r = try await self.transport.gcDeclare()
            if r.isNotCurrent {
                self.gcReport = nil
                self.gcNote = "The server moved on while declaring; sync and try again."
            } else if r.isUnsupported {
                self.gcReport = nil
                self.gcNote = "The server does not offer plan declarations to this credential."
            } else {
                self.gcReport = r
                self.gcNote = nil
            }
        }
        // A lost reply or a `busy` refusal leaves Core's frozen declaration behind: show it for exact retry.
        await refreshGcPending()
    }

    /// Unavailable is distinct from an explicit empty pending state.
    public func refreshGcPending() async {
        guard vaultState == .unlocked, !locking, !recoveryAuthenticationRequired else { return }
        gcMismatch = nil
        gcPendingRead &+= 1
        let read = gcPendingRead
        let capabilities = await readGcCapabilities()
        let (pending, unavailable) = await readGcPending()
        guard vaultState == .unlocked, read == gcPendingRead else { return }
        gcCapabilities = capabilities
        gcPending = pending
        gcPendingUnavailable = unavailable
    }

    /// Fail closed: anything but a well-formed reply (older helper, error, malformed or unknown version) is nil.
    private func readGcCapabilities() async -> GcCapabilities? {
        try? await transport.gcCapabilities()
    }

    private func readGcPending() async -> (pending: GcPendingSnapshot?, unavailable: Bool) {
        do {
            return (try await transport.gcDeclarePending().pending, false)
        } catch {
            return (nil, true)
        }
    }

    static let gcActionsUnavailable =
        "This sSync helper does not offer the safe GC declaration contract this app needs. Declaring and discarding stale declarations are unavailable until the helper is updated."

    static let gcPendingBlocksDeclare =
        "A declaration is already pending on this Mac. Retry or forget it before declaring again."

    /// Whether a fresh declaration may be offered: never while one is frozen or its state is unknown, and only on
    /// a helper that answers exactly the GC action contract this app implements.
    public var canDeclareGc: Bool {
        vaultState == .unlocked && !isBusy && !isReadOnly && !gcPendingUnavailable && gcPending == nil
            && gcCapabilities?.allowsFreshDeclare == true
    }

    /// The helper is unlocked but did not answer the supported GC action contract.
    public var gcActionsUnavailable: Bool {
        vaultState == .unlocked && gcCapabilities.map { !$0.allowsFreshDeclare || !$0.allowsExactDiscard } ?? true
    }

    public var canInspectGcMismatch: Bool {
        gcRecoverySessionActive && !isBusy && !gcPendingUnavailable && gcPending != nil
            && gcCapabilities?.allowsMismatchRecovery == true
    }

    private var gcRecoverySessionActive: Bool {
        vaultState == .unlocked && !locking && !recoveryAuthenticationRequired
    }

    /// Inspection is explicit and local. Opening a new review invalidates the previous confirmation.
    public func inspectGcMismatch() async {
        guard canInspectGcMismatch, let snapshot = gcPending else { return }
        gcMismatch = nil
        gcPendingRead &+= 1
        let read = gcPendingRead
        await perform("Inspecting local declaration...") {
            let capabilities = await self.readGcCapabilities()
            guard self.gcRecoverySessionActive, read == self.gcPendingRead else { return }
            self.gcCapabilities = capabilities
            guard capabilities?.allowsMismatchRecovery == true else {
                self.gcNote = "This helper does not support local mismatch recovery. Nothing was cleared."
                return
            }
            do {
                let record = try await self.transport.gcInspectMismatch().record
                guard self.gcRecoverySessionActive, read == self.gcPendingRead else { return }
                guard let record else {
                    self.gcNote = "No eligible header mismatch was found. Nothing was cleared."
                    return
                }
                guard record.snapshot == snapshot, record.isReviewable else {
                    self.gcNote = "The inspected declaration does not match the displayed state. Refresh before inspecting again."
                    return
                }
                self.gcNote = nil
                self.gcMismatch = record
            } catch {
                guard self.gcRecoverySessionActive, read == self.gcPendingRead else { return }
                self.gcNote = "The helper could not verify eligibility for local recovery. Nothing was cleared."
            }
        }
    }

    public func cancelGcMismatchReview() { gcMismatch = nil }

    /// Only called after consent to the displayed record. Never re-inspect, retry or fall back here.
    public func recoverGcMismatch(_ record: GcMismatchedRecord) async {
        guard canInspectGcMismatch, gcMismatch == record, gcPending == record.snapshot else { return }
        gcMismatch = nil
        gcPendingRead &+= 1
        let read = gcPendingRead
        await perform("Recovering local declaration...") {
            let capabilities = await self.readGcCapabilities()
            guard self.gcRecoverySessionActive, read == self.gcPendingRead else { return }
            self.gcCapabilities = capabilities
            guard capabilities?.allowsMismatchRecovery == true else {
                self.gcNote = "This helper does not support local mismatch recovery. Nothing was cleared."
                return
            }
            self.gcPending = nil
            self.gcPendingUnavailable = true
            do {
                let result = try await self.transport.gcRecoverMismatch(record)
                guard self.gcRecoverySessionActive, read == self.gcPendingRead else { return }
                guard result.recovered else {
                    self.gcNote = Self.gcRecoveryUnconfirmed
                    return
                }
                self.gcNote = nil
                self.gcPreview = nil
                self.gcReport = nil
                self.infoMessage = "The mismatched declaration was cleared on this Mac. Nothing was sent to the server."
                await self.refreshGcPending()
            } catch {
                guard self.gcRecoverySessionActive, read == self.gcPendingRead else { return }
                self.gcNote = Self.gcRecoveryUnconfirmed
            }
        }
    }

    private static let gcRecoveryUnconfirmed =
        "Local recovery was not confirmed. Refresh Pending State and inspect again before taking any action."

    /// Resumes exactly the displayed frozen declaration (same request id, manifest and head). Core refuses a
    /// stale snapshot before any network call; this path can never mint a new declaration.
    public func retryGcDeclaration(_ snapshot: GcPendingSnapshot) async {
        guard gcPending == snapshot else { return }
        guard !refuseIfReadOnly("retry a plan declaration") else { return }
        var conflict: DaemonError?
        await perform("Retrying declaration…") {
            let r: GcDeclareResult
            do {
                r = try await self.transport.gcDeclareRetry(snapshot)
            } catch let e as DaemonError where e.code == .conflict {
                // Core can detect a conflict before sending or after the server accepts the create.
                conflict = e
                return
            }
            if r.isUnsupported {
                self.gcNote = "The server does not offer plan declarations to this credential."
            } else if r.isNotCurrent {
                self.gcNote = "The server moved on while declaring; sync and try again."
            } else {
                self.gcReport = r
                self.gcNote = nil
            }
        }
        await refreshGcPending()
        if let conflict {
            guard vaultState == .unlocked, !locking else { return }
            guard gcPending == snapshot else { return report(conflict) }
            gcNote = Self.gcRetryConflict
            errorMessages.append(Self.gcRetryConflict)
            return
        }
        if gcPending == snapshot, gcNote == nil {
            gcNote = "The declaration is still pending. It is kept on this Mac and can be retried later."
        }
    }

    static let gcRetryConflict =
        "The retry encountered a conflict. The declaration is still pending on this Mac. The request may have reached the server, and a plan may remain there until it expires. Use Forget on This Mac to try clearing only the local declaration."

    /// The exact discard of the unchanged displayed snapshot was refused: the journal does not belong to this
    /// vault's current identity (e.g. it was frozen under an earlier vault header). Core left it untouched.
    static let gcPendingStranded =
        "This Mac could not clear the pending declaration: it does not match this vault's current identity (for example, it was frozen under an earlier vault header). It was left unchanged. Nothing was sent to the server and no files were deleted. Declaring a new live set stays unavailable while it is pending; your files are not affected."

    /// Clears exactly the displayed frozen declaration on this Mac. Nothing is sent: a plan the server already
    /// holds stays until it expires there, so a new declaration may be refused as busy until then.
    public func forgetGcDeclaration(_ snapshot: GcPendingSnapshot) async {
        guard gcPending == snapshot else { return }
        var stranded: DaemonError?
        await perform("Forgetting pending declaration…") {
            do {
                _ = try await self.transport.gcDeclareForget(snapshot)
            } catch let e as DaemonError where e.code == .conflict {
                // Core refuses a conditional forget once the catalog moved past the frozen head. If the helper
                // still holds exactly this declaration, clear it with Core's atomic exact discard of the same
                // snapshot; anything else (replaced, settled, another configuration) stays a conflict. Only a
                // helper with the versioned contract is asked: an older one would ignore the snapshot.
                let capabilities = await self.readGcCapabilities()
                self.gcCapabilities = capabilities
                guard capabilities?.allowsExactDiscard == true else {
                    self.gcNote = Self.gcActionsUnavailable
                    throw e
                }
                guard try await self.transport.gcDeclarePending().pending == snapshot else { throw e }
                do {
                    _ = try await self.transport.gcDeclareDiscard(snapshot)
                } catch let d as DaemonError where d.code == .conflict {
                    // Never fall back to anything unconditional: explained below once the snapshot is re-read.
                    stranded = d
                    return
                }
            }
            self.gcNote = nil
            self.infoMessage = "The pending declaration was forgotten on this Mac. Nothing was sent or deleted."
        }
        await refreshGcPending()
        if let stranded {
            guard vaultState == .unlocked, !locking else { return }
            // A replacement (or a settled record) is an ordinary conflict, not a stranded journal.
            guard gcPending == snapshot else { return report(stranded) }
            gcNote = Self.gcPendingStranded
            errorMessages.append(Self.gcPendingStranded)
        }
    }

    // MARK: Managed §11 sweep

    /// Reads the local sweep journal. Costs nothing and seals nothing. An older helper leaves the list empty.
    public func refreshManagedSweep() async {
        guard vaultState == .unlocked, !locking, !recoveryAuthenticationRequired else { return }
        let epoch = unlockedSessionEpoch
        let items = (try? await transport.managedSweepPending())?.items ?? []
        guard isUnlockedSessionActive(epoch) else { return }
        managedPending = items
    }

    /// Seals the current eligible set and shows the bytes a reclaim would cover. Look-only: reclaims nothing.
    public func previewManagedSweep() async {
        guard vaultState == .unlocked, !isManagedBusy else { return }
        guard !refuseIfReadOnly("run a server sweep") else { return }
        isManagedBusy = true
        defer { isManagedBusy = false }
        do {
            let p = try await transport.managedSweepPreview()
            guard vaultState == .unlocked else { return }
            wipeManagedState()
            if p.isSealed {
                managedPreview = p
            } else {
                managedNote =
                    p.supported
                    ? "Nothing is eligible for a sweep right now."
                    : "The server does not offer the managed sweep to this credential."
            }
            await refreshManagedSweep()
        } catch {
            report(error)
        }
    }

    /// The confirmed reclaim of the sealed manifest, after the explicit confirmation in the UI. The in-flight
    /// guard is taken before the first suspension, so a second click while a slow reclaim runs is ignored.
    public func confirmManagedSweep() async {
        guard vaultState == .unlocked, !isManagedBusy, let manifest = managedPreview?.manifest, !manifest.isEmpty
        else { return }
        guard !refuseIfReadOnly("run a server sweep") else { return }
        isManagedBusy = true
        defer { isManagedBusy = false }
        do {
            let r = try await transport.managedSweepConfirm(manifest: manifest)
            guard vaultState == .unlocked else { return }
            managedOutcome = r.outcome
            switch r.outcome {
            case "done":
                managedReceipt = r.receipt
                managedPreview = nil
                managedNote = nil
            case "grace_pending":
                // Nothing changed yet: the seal stays for a later confirmation.
                managedNote = "The grace period has not passed yet. Confirm again later."
            case "unsupported":
                managedPreview = nil
                managedNote = "The server does not offer the managed sweep to this credential."
            case "absent":
                managedPreview = nil
                managedNote = "The server no longer holds this sealed manifest. Preview again."
            case "retired":
                managedPreview = nil
                managedNote = "This sealed manifest was retired. Preview again."
            case "executed":
                managedPreview = nil
                managedNote = "This sweep already ran. Nothing more to reclaim for it."
            default:
                managedNote = "The server answered “\(r.outcome)”. Preview again to see the current state."
            }
            await refreshManagedSweep()
        } catch {
            // The journaled identity survives a lost reply, so the seal stays for a retry.
            report(error)
        }
    }

    /// Forgets the sealed look (or the first journaled identity) on this Mac. Reclaims nothing.
    public func cancelManagedSweep() async {
        guard vaultState == .unlocked, !isManagedBusy else { return }
        guard let manifest = managedPreview?.manifest ?? managedPending.first?.manifest else {
            managedNote = "There is no pending sweep to cancel."
            return
        }
        isManagedBusy = true
        defer { isManagedBusy = false }
        do {
            let r = try await transport.managedSweepCancel(manifest: manifest)
            guard vaultState == .unlocked else { return }
            wipeManagedState()
            if !r.cancelled { managedNote = "There is no pending sweep to cancel." }
            await refreshManagedSweep()
        } catch let e as DaemonError where e.code == .notFound {
            wipeManagedState()
            managedNote = "There is no pending sweep to cancel."
        } catch {
            report(error)
        }
    }

    public func clearCache() async {
        await perform("Clearing cache…") {
            let r = try await self.transport.clearCache()
            self.infoMessage = "Freed \(UserMessages.bytes(r.freedBytes))."
            await self.refreshStorage()
        }
    }

    /// Removes the local vault from this Mac (after an explicit confirmation in the UI).
    public func resetLocalVault() async {
        guard !locking, !isBusy else { return }
        locking = true
        wipeTransfers()
        defer { locking = false }
        await perform("Resetting…", allowDuringRecovery: true) {
            let removedSlot = self.preferences.activeInstanceID
            let hadMultiple = self.preferences.hostInstances.count > 1
            _ = try await self.transport.reset()
            self.recoveryAuthenticationRequired = false
            self.sessionStoreResolver(removedSlot).eraseAndMarkLocked()
            self.storage = nil
            self.lastSync = nil
            self.probeResult = nil
            self.pendingRecoveryKey = nil
            self.uploadProgress = nil
            self.wipeTransfers()
            self.durableWindows = []
            self.wipeServerState()
            if hadMultiple {
                self.preferences.removeHostInstance(id: removedSlot)
                let nextSlot = self.preferences.activeInstanceID
                try? await self.transport.switchInstanceSlot(nextSlot)
            }
            self.refreshSessionAvailability()
            let s = (try? await self.transport.status()) ?? DaemonStatus(vaultState: .notConfigured)
            self.apply(status: s)
            self.infoMessage = "The local vault was removed from this Mac."
        }
    }

    // MARK: Uploads

    /// Queues files or folders for upload into the vault folder at path `remoteBase` (nil uses the upload
    /// folder preference). Same flow as `prepareUpload`: duplicates are resolved before any byte is sent.
    public func upload(_ urls: [URL], into remoteBase: String? = nil) async {
        let pref = preferences.remoteUploadDir.isEmpty ? "/" : preferences.remoteUploadDir
        await prepareUpload(urls, parentID: nil, into: remoteBase ?? pref)
    }

    /// Asks the helper which files `urls` expand to and which of them already exist in the target folder.
    /// Without duplicates the files are queued right away (Keep Both); with duplicates `pendingConflictBatch`
    /// is set and nothing is uploaded until `confirmConflictResolution` or `cancelPendingConflictBatch`.
    ///
    /// The target is `parentID` when given, otherwise the vault path `remoteDir` (the upload folder preference
    /// when both are nil). `folderName` names the target in the UI.
    public func prepareUpload(
        _ urls: [URL], parentID: String? = nil, into remoteDir: String? = nil, folderName: String? = nil
    ) async {
        guard vaultState == .unlocked else {
            errorMessages.append("Unlock the vault before uploading.")
            return
        }
        guard !refuseIfReadOnly("upload files") else { return }
        guard pendingConflictBatch == nil else {
            errorMessages.append("Finish choosing what to do with the duplicate files first.")
            return
        }
        let paths = urls.filter(\.isFileURL).map(\.path)
        guard !paths.isEmpty else { return }
        let dir: String? =
            parentID == nil
            ? (remoteDir ?? (preferences.remoteUploadDir.isEmpty ? "/" : preferences.remoteUploadDir)) : remoteDir
        let name = folderName ?? Self.folderName(forRemotePath: dir)
        isCheckingConflicts = true
        defer { isCheckingConflicts = false }
        let result: UploadConflictCheckResult
        do {
            result = try await transport.checkUploadConflicts(
                localPaths: paths, parentID: parentID, remoteDir: dir, sync: false)
        } catch {
            report(error)
            return
        }
        guard vaultState == .unlocked else { return }
        guard !result.items.isEmpty else {
            infoMessage = "No uploadable files found."
            return
        }
        let target = result.parentID ?? parentID
        if result.conflicts.isEmpty {
            enqueue(result.items, parentID: target, remoteDir: target == nil ? dir : nil, folderName: name, decisions: [:])
            await runTransfers()
        } else {
            pendingConflictBatch = PendingUploadBatch(
                parentID: target, remoteDir: target == nil ? dir : nil, targetFolderName: name, items: result.items,
                conflicts: result.conflicts)
        }
    }

    /// Uploads the pending batch with one decision per conflicting `relativePath` (a missing decision keeps
    /// both). Skipped files are listed as Skipped in Transfers and never sent.
    /// Accepts an explicit `batch` so SwiftUI `.sheet(item:)` dismissal clearing `pendingConflictBatch` cannot
    /// drop the remaining non-skipped files before this async task starts.
    public func confirmConflictResolution(
        _ decisions: [String: ConflictPolicy], batch explicitBatch: PendingUploadBatch? = nil
    ) async {
        guard let batch = explicitBatch ?? pendingConflictBatch else { return }
        guard !resolvedConflictBatchIDs.contains(batch.id) else { return }
        guard vaultState == .unlocked else { return }
        guard !refuseIfReadOnly("upload files") else { return }
        resolvedConflictBatchIDs.insert(batch.id)
        if pendingConflictBatch?.id == batch.id {
            pendingConflictBatch = nil
        }
        var resolved: [String: ConflictPolicy] = [:]
        for c in batch.conflicts {
            resolved[c.relativePath] = PendingUploadBatch.effectivePolicy(c, decisions[c.relativePath])
        }
        enqueue(
            batch.items, parentID: batch.parentID, remoteDir: batch.remoteDir, folderName: batch.targetFolderName,
            decisions: resolved)
        await runTransfers()
    }

    /// Drops the pending batch; nothing of it is uploaded.
    public func cancelPendingConflictBatch() {
        if let id = pendingConflictBatch?.id {
            resolvedConflictBatchIDs.insert(id)
        }
        pendingConflictBatch = nil
    }

    /// Cancels one transfer: a queued one never starts, a running one is stopped in the helper.
    public func cancelTransfer(id: String) async {
        guard let i = transfers.firstIndex(where: { $0.id == id }) else { return }
        let status = transfers[i].status
        guard status.isPending else { return }
        let direction = transfers[i].direction
        markCancelled(at: i)
        if status.isActive {
            do {
                switch direction {
                case .upload: _ = try await transport.cancelUpload(jobID: id)
                case .export: _ = try await transport.cancelExport(jobID: id)
                }
            } catch { report(error) }
        }
    }

    /// Cancels every queued and running transfer.
    public func cancelAllTransfers() async {
        let hadActiveUpload = transfers.contains { $0.status.isActive && $0.isUpload }
        let hadActiveExport = transfers.contains { $0.status.isActive && $0.isExport }
        let hadPending = transfers.contains { $0.status.isPending }
        guard hadPending else { return }
        for i in transfers.indices where transfers[i].status.isPending { markCancelled(at: i) }
        if hadActiveUpload || !hadActiveExport {
            do { _ = try await transport.cancelUpload(jobID: nil) } catch {
                if hadActiveUpload { report(error) }
            }
        }
        if hadActiveExport {
            do { _ = try await transport.cancelExport(jobID: nil) } catch { report(error) }
        }
    }

    /// Stops starting queued transfers. The file in flight finishes normally, so no sent bytes are wasted.
    public func pauseTransfers() {
        guard !isTransfersPaused else { return }
        isTransfersPaused = true
    }

    /// Starts the queue again after `pauseTransfers`.
    public func resumeTransfers() async {
        guard isTransfersPaused else { return }
        isTransfersPaused = false
        guard vaultState == .unlocked else { return }
        await runTransfers()
    }

    /// Queued items waiting because the queue is paused.
    public var pausedQueuedCount: Int {
        isTransfersPaused ? transfers.filter { $0.status == .queued }.count : 0
    }

    // MARK: Export

    /// Queues one export job writing decrypted copies of `nodes` (folders with their contents) into the local
    /// folder `destDir`, which the user picked in an open panel. Runs in the same queue as uploads.
    public func exportNodes(_ nodes: [VaultNode], to destDir: URL) async {
        guard vaultState == .unlocked else {
            errorMessages.append("Unlock the vault before exporting.")
            return
        }
        guard !nodes.isEmpty, destDir.isFileURL else { return }
        let name = nodes.count == 1 ? nodes[0].displayName : "\(nodes.count.formatted()) items"
        let bytes = nodes.reduce(UInt64(0)) { $0 &+ ($1.isDirectory ? 0 : $1.size) }
        let item = UploadTransferItem(
            localPath: destDir.path, relativePath: name, fileName: name, parentID: nil, remoteDir: nil,
            destinationName: destDir.lastPathComponent, conflictPolicy: .keepBoth, bytesTotal: bytes,
            direction: .export, exportNodeIDs: nodes.map(\.id), exportDestDir: destDir.path,
            filesTotal: UInt64(nodes.count))
        transfers.append(item)
        await runTransfers()
    }

    /// Queues a failed or cancelled transfer again under a new job id.
    public func retryTransfer(id: String) async {
        guard vaultState == .unlocked, let i = transfers.firstIndex(where: { $0.id == id }),
            transfers[i].status.canRetry
        else { return }
        if transfers[i].isUpload, refuseIfReadOnly("upload files") { return }
        var item = transfers[i]
        item.id = UUID().uuidString.lowercased()
        item.status = .queued
        item.bytesDone = 0
        item.bytesPerSecond = 0
        item.filesDone = 0
        item.startedAt = nil
        item.finishedAt = nil
        transfers[i] = item
        await runTransfers()
    }

    /// Removes completed, skipped, cancelled and failed rows from Transfers.
    public func clearFinishedTransfers() {
        transfers.removeAll { $0.status.isFinished }
    }

    /// Rows still queued or running.
    public var activeTransfers: [UploadTransferItem] { transfers.filter { $0.status.isPending } }
    public var completedTransfersCount: Int {
        transfers.filter { if case .completed = $0.status { return true } else { return false } }.count
    }
    public var hasActiveTransfers: Bool { transfers.contains { $0.status.isPending } }
    public var failedTransfersCount: Int {
        transfers.filter { if case .failed = $0.status { return true } else { return false } }.count
    }

    /// Totals for the Transfers summary bar. Skipped and cancelled files are left out.
    public var overallTransferProgress: TransferOverview {
        let relevant = transfers.filter { $0.status != .skipped && $0.status != .cancelled }
        guard !relevant.isEmpty else { return TransferOverview() }
        var o = TransferOverview()
        var remaining: UInt64 = 0
        for t in relevant {
            let files = t.isExport ? max(1, Int(clamping: t.filesTotal)) : 1
            o.filesTotal += files
            o.bytesTotal &+= t.bytesTotal
            if t.isExport, !t.status.isFinished { o.filesDone += min(files, Int(clamping: t.filesDone)) }
            switch t.status {
            case .completed:
                o.filesDone += files
                o.bytesDone &+= t.bytesTotal
            case .failed:
                o.bytesDone &+= min(t.bytesDone, t.bytesTotal)
            default:
                o.bytesDone &+= min(t.bytesDone, t.bytesTotal)
                remaining &+= t.bytesTotal &- min(t.bytesDone, t.bytesTotal)
            }
            if t.status.isActive {
                o.bytesPerSecond += t.bytesPerSecond
                if o.currentFileName == nil { o.currentFileName = t.fileName }
            }
        }
        if o.bytesTotal > 0 {
            o.fraction = min(1, Double(o.bytesDone) / Double(o.bytesTotal))
        } else {
            o.fraction = Double(o.filesDone) / Double(o.filesTotal)
        }
        if o.bytesPerSecond > 0, remaining > 0 { o.etaSeconds = Double(remaining) / o.bytesPerSecond }
        return o
    }

    /// Remote folder for a dropped item: a folder keeps its name below the upload folder.
    public func remoteDirectory(for url: URL, isDirectory: Bool, base explicitBase: String? = nil) -> String {
        let pref = preferences.remoteUploadDir.isEmpty ? "/" : preferences.remoteUploadDir
        let base = (explicitBase?.isEmpty == false) ? explicitBase! : pref
        guard isDirectory else { return base }
        let name = url.lastPathComponent.precomposedStringWithCanonicalMapping
        return base.hasSuffix("/") ? base + name : base + "/" + name
    }

    nonisolated static func folderName(forRemotePath path: String?) -> String {
        guard let path else { return "Vault" }
        let last = (path as NSString).lastPathComponent
        return (last.isEmpty || last == "/") ? "Vault" : last
    }

    private func enqueue(
        _ items: [ExpandedUploadItem], parentID: String?, remoteDir: String?, folderName: String,
        decisions: [String: ConflictPolicy]
    ) {
        let now = Date()
        for item in items {
            let policy = decisions[item.relativePath] ?? .keepBoth
            var t = UploadTransferItem(
                localPath: item.localPath, relativePath: item.relativePath, parentID: parentID, remoteDir: remoteDir,
                destinationName: folderName, conflictPolicy: policy, bytesTotal: item.size)
            if policy == .skip {
                t.status = .skipped
                t.finishedAt = now
                skippedBeforeUpload += 1
            }
            transfers.append(t)
        }
    }

    /// Files the user chose to skip in the duplicate sheet; reported in the next upload summary.
    private var skippedBeforeUpload = 0

    private func markCancelled(at i: Int) {
        transfers[i].status = .cancelled
        transfers[i].bytesPerSecond = 0
        transfers[i].finishedAt = Date()
    }

    /// Uploads queued transfers one at a time until none is left or the vault locks.
    private func runTransfers() async {
        guard !isUploading else { return }
        isUploading = true
        defer { isUploading = false }
        var uploaded = 0
        var overwritten = 0
        var skipped = skippedBeforeUpload
        skippedBeforeUpload = 0
        var failed = 0
        var exported: UInt64 = 0
        var exportFailed = 0
        var ran = skipped > 0
        var ranUpload = skipped > 0
        while vaultState == .unlocked, !isTransfersPaused,
            let next = transfers.first(where: { $0.status == .queued && ($0.isExport || !isReadOnly) })
        {
            ran = true
            if next.isExport {
                switch await runExport(next.id) {
                case .completed:
                    exported &+= transfers.first(where: { $0.id == next.id })?.filesDone ?? 0
                case .failed: exportFailed += 1
                default: break
                }
                continue
            }
            if uploadRetryAfterMs > 0 {
                isTransfersPaused = true
                infoMessage = "Uploads paused; retry after \(UserMessages.retryDelay(ms: uploadRetryAfterMs)). Resume in Transfers."
                break
            }
            ranUpload = true
            switch await runTransfer(next.id) {
            case .completed(let o): if o { overwritten += 1 } else { uploaded += 1 }
            case .skipped: skipped += 1
            case .failed: failed += 1
            default: break
            }
        }
        guard ran, vaultState == .unlocked else { return }
        if ranUpload {
            await refreshStorage()
            onContentChanged?()
        }
        var parts: [String] = []
        if uploaded > 0 { parts.append("Uploaded \(UserMessages.count(UInt64(uploaded), "file"))") }
        if overwritten > 0 { parts.append("\(overwritten.formatted()) overwritten") }
        if skipped > 0 { parts.append("\(skipped.formatted()) skipped") }
        if exported > 0 { parts.append("Exported \(UserMessages.count(exported, "file"))") }
        if !parts.isEmpty { infoMessage = parts.joined(separator: ", ") + "." }
        if failed > 0 {
            errorMessages.append(
                "\(UserMessages.count(UInt64(failed), "file")) could not be uploaded. Retry \(failed == 1 ? "it" : "them") in Transfers.")
        }
        if exportFailed > 0 {
            errorMessages.append(
                "\(UserMessages.count(UInt64(exportFailed), "export")) could not be finished. Retry in Transfers.")
        }
    }

    /// Runs one export job and returns its final status (or `.cancelled` when it vanished, e.g. on lock).
    private func runExport(_ id: String) async -> TransferStatus {
        guard let i = transfers.firstIndex(where: { $0.id == id }) else { return .cancelled }
        transfers[i].status = .preparing
        transfers[i].startedAt = Date()
        let item = transfers[i]
        guard let dest = item.exportDestDir, !item.exportNodeIDs.isEmpty else {
            transfers[i].status = .failed("Nothing to export.")
            transfers[i].finishedAt = Date()
            return transfers[i].status
        }
        let outcome: TransferStatus
        var result: ExportNodesResult?
        do {
            result = try await transport.exportNodes(ids: item.exportNodeIDs, destDir: dest, jobID: id)
            outcome = .completed(overwritten: false)
        } catch let e as DaemonError where e.code == .cancelled {
            outcome = .cancelled
        } catch let e as DaemonError where e.code == .locked {
            report(e)
            return .cancelled
        } catch {
            outcome = .failed(UserMessages.describe(error))
        }
        guard let j = transfers.firstIndex(where: { $0.id == id }) else { return .cancelled }
        if transfers[j].status == .cancelled {
            guard case .completed = outcome else { return .cancelled }
        }
        transfers[j].status = outcome
        transfers[j].bytesPerSecond = 0
        transfers[j].finishedAt = Date()
        if let r = result {
            transfers[j].bytesTotal = max(transfers[j].bytesTotal, r.bytesWritten)
            transfers[j].bytesDone = r.bytesWritten
            transfers[j].filesDone = r.exportedFiles
            transfers[j].filesTotal = max(r.exportedFiles, 1)
            if transfers[j].bytesTotal == 0 { transfers[j].bytesTotal = r.bytesWritten }
        }
        return outcome
    }

    /// Applies an `export_progress` event to the export with the same job id.
    private func applyExportProgress(_ p: ExportProgress) {
        guard let i = transfers.firstIndex(where: { $0.id == p.jobID }), transfers[i].isExport,
            transfers[i].status.isActive
        else { return }
        switch p.phase {
        case .preparing: transfers[i].status = .preparing
        case .exporting: transfers[i].status = .exporting
        case .done, .failed, .cancelled: break  // the export_nodes reply decides
        }
        if p.bytesTotal > 0 { transfers[i].bytesTotal = p.bytesTotal }
        transfers[i].bytesDone = min(p.bytesDone, max(transfers[i].bytesTotal, p.bytesDone))
        if p.filesTotal > 0 { transfers[i].filesTotal = p.filesTotal }
        transfers[i].filesDone = p.filesDone
        transfers[i].bytesPerSecond = p.bytesPerSecond
    }

    // MARK: Server health

    /// Loads `server_stats`. A network failure marks the server offline; success clears it.
    public func refreshServerStats() async {
        guard vaultState == .unlocked, !isLoadingServerStats else { return }
        isLoadingServerStats = true
        defer { isLoadingServerStats = false }
        do {
            let s = try await transport.serverStats()
            guard vaultState == .unlocked else { return }
            serverStats = s
            serverStatsError = nil
            isServerOffline = false
        } catch let e as DaemonError where e.code == .network {
            guard vaultState == .unlocked else { return }
            isServerOffline = true
            serverStatsError = UserMessages.describe(e)
        } catch let e as DaemonError where e.code == .locked {
            report(e)
        } catch let e as DaemonError where e.code == .forbidden {
            guard vaultState == .unlocked else { return }
            forbiddenSeen = true
            isReadOnly = true
            serverStatsError = UserMessages.describe(e)
        } catch {
            guard vaultState == .unlocked else { return }
            serverStatsError = UserMessages.describe(error)
        }
    }

    /// Retries the server after an offline state: a sync, then the dashboard numbers.
    public func retryServerConnection() async {
        await syncNow()
        if !isServerOffline { await refreshServerStats() }
    }

    // MARK: Bandwidth

    /// Stores new limits (bytes per second, 0 = unlimited) and pushes them to the helper while unlocked.
    public func applyTransferLimits(uploadBps: UInt64, downloadBps: UInt64) async {
        preferences.maxUploadBps = uploadBps
        preferences.maxDownloadBps = downloadBps
        guard vaultState == .unlocked else { return }
        do {
            let r = try await transport.setTransferLimits(maxUploadBps: uploadBps, maxDownloadBps: downloadBps)
            storeLimits(r)
        } catch {
            report(error)
        }
    }

    /// Best effort after unlock: an older helper without `set_transfer_limits` is ignored.
    private func applyStoredTransferLimits() async {
        guard vaultState == .unlocked else { return }
        let up = preferences.maxUploadBps
        let down = preferences.maxDownloadBps
        if let r = try? await transport.setTransferLimits(maxUploadBps: up, maxDownloadBps: down) {
            storeLimits(r)
        }
    }

    private func storeLimits(_ r: TransferLimits) {
        guard var s = status else { return }
        s.maxUploadBps = r.maxUploadBps
        s.maxDownloadBps = r.maxDownloadBps
        status = s
    }

    // MARK: Launch at login

    /// Registers or removes the login item. The published flag always reflects what the system reports.
    public func setLaunchAtLogin(_ enabled: Bool) {
        do {
            try launchAtLogin.setEnabled(enabled)
        } catch {
            errorMessages.append("Open at Login could not be changed: \(UserMessages.describe(error))")
        }
        launchAtLoginEnabled = launchAtLogin.isEnabled
    }

    /// Re-reads the login item state (e.g. after the user changed it in System Settings).
    public func refreshLaunchAtLogin() {
        launchAtLoginEnabled = launchAtLogin.isEnabled
    }

    /// Runs one transfer and returns its final status (or `.cancelled` when it vanished, e.g. on lock).
    private func runTransfer(_ id: String) async -> TransferStatus {
        guard let i = transfers.firstIndex(where: { $0.id == id }) else { return .cancelled }
        transfers[i].status = .preparing
        transfers[i].startedAt = Date()
        let item = transfers[i]
        uploadProgress = UploadProgress(
            jobID: id, phase: .preparing, filesTotal: 1, bytesTotal: item.bytesTotal, fileName: item.fileName)
        let outcome: TransferStatus
        do {
            let r = try await transport.uploadFile(
                localPath: item.localPath, parentID: item.parentID, remoteDir: item.remoteDir,
                relativePath: item.relativePath, conflictPolicy: item.conflictPolicy,
                thumbnails: preferences.uploadThumbnails, jobID: id)
            switch r.status {
            case .uploaded: outcome = .completed(overwritten: false)
            case .overwritten: outcome = .completed(overwritten: true)
            case .skipped: outcome = .skipped
            }
            if var s = status, vaultState == .unlocked, r.headSeq > s.headSeq {
                s.headSeq = r.headSeq
                apply(status: s)
            }
        } catch let e as DaemonError where e.code == .cancelled {
            outcome = .cancelled
        } catch let e as DaemonError where e.code == .locked {
            report(e)
            return .cancelled
        } catch let e as DaemonError where e.code == .forbidden {
            report(e)
            outcome = .failed(UserMessages.describe(e))
        } catch let e as DaemonError where e.code == .uploadBusy {
            observeUploadBusy(e)
            // One-shot uploads are not durable jobs. Stop even without a stated delay.
            if transfers.contains(where: { $0.id == id }) { isTransfersPaused = true }
            outcome = .failed(UserMessages.describe(e) + " Retry this file in Transfers, then resume the remaining files.")
        } catch {
            outcome = .failed(UserMessages.describe(error))
        }
        guard let j = transfers.firstIndex(where: { $0.id == id }) else { return .cancelled }
        // A cancel the helper could not honour in time still finished the upload: show what really happened.
        if transfers[j].status == .cancelled {
            guard case .completed = outcome else { return .cancelled }
        }
        transfers[j].status = outcome
        transfers[j].bytesPerSecond = 0
        transfers[j].finishedAt = Date()
        if case .completed = outcome { transfers[j].bytesDone = transfers[j].bytesTotal }
        if var p = uploadProgress, p.jobID == id {
            switch outcome {
            case .completed, .skipped: p.phase = .done
            case .cancelled: p.phase = .cancelled
            default: p.phase = .failed
            }
            p.filesDone = 1
            uploadProgress = p
        }
        return outcome
    }

    /// Applies an `upload_progress` event to the transfer with the same job id.
    private func applyTransferProgress(_ p: UploadProgress) {
        guard let i = transfers.firstIndex(where: { $0.id == p.jobID }), transfers[i].status.isActive else { return }
        switch p.phase {
        case .preparing: transfers[i].status = .preparing
        case .uploading: transfers[i].status = .uploading
        case .committing: transfers[i].status = .committing
        case .done, .failed, .cancelled: break  // the upload_file reply decides
        }
        if p.bytesTotal > 0 { transfers[i].bytesTotal = p.bytesTotal }
        transfers[i].bytesDone = min(p.bytesDone, transfers[i].bytesTotal)
        transfers[i].bytesPerSecond = p.bytesPerSecond
    }

    // MARK: Durable upload queue

    @discardableResult
    public func refreshDurableQueue() async -> Bool {
        let session = durableSession
        let revision = durableSnapshotRevision
        guard vaultState == .unlocked, !locking else { return false }
        do {
            var jobs: [DurableTransferJob] = []
            while true {
                let page = try await transport.transferList(offset: UInt32(jobs.count), limit: 1_000)
                guard session == durableSession, !locking else { return false }
                // A queue event or another request already supplied a newer complete snapshot.
                guard revision == durableSnapshotRevision else { return true }
                jobs.append(contentsOf: page.jobs)
                if page.jobs.count < 1_000 { break }
            }
            durableSnapshotRevision &+= 1
            durableJobs = jobs
            let activeJobIDs = Set(jobs.filter { $0.state != .done }.map(\.id))
            sourceScopes.releaseJobsNotIn(activeJobIDs)
            return true
        } catch {
            if session == durableSession, !locking { report(error) }
            return false
        }
    }

    public func setDurableFocus(_ folderID: String, session expectedSession: UUID? = nil) async {
        guard vaultState == .unlocked, !locking, !Task.isCancelled else { return }
        if let expectedSession, expectedSession != durableSession { return }
        let session = durableSession
        do { _ = try await transport.setActiveFolder(folderID) }
        catch { if session == durableSession, !locking, vaultState == .unlocked { report(error) } }
    }

    /// Queues picked files. Each source's sandbox scope (if the app has one) is held from before the
    /// helper first opens the path until the job's enqueue fails, the job completes/is removed, or lock;
    /// nothing is sent for a URL that is not a file.
    public func queueDurableFiles(_ urls: [URL], parentID: String, session expectedSession: UUID? = nil) async {
        guard vaultState == .unlocked, !locking, !refuseIfReadOnly("queue uploads") else { return }
        if let expectedSession, expectedSession != durableSession { return }
        let session = durableSession
        do {
            for url in urls {
                guard session == durableSession, vaultState == .unlocked, !locking, !isReadOnly, !Task.isCancelled else { return }
                guard let retained = sourceScopes.retain(url) else { continue }
                let job: DurableTransferJob
                do {
                    job = try await transport.transferEnqueue(localPath: retained.path, parentID: parentID, name: url.lastPathComponent)
                } catch {
                    sourceScopes.release(retained.lease)
                    throw error
                }
                guard session == durableSession, vaultState == .unlocked, !locking else {
                    sourceScopes.release(retained.lease)
                    return
                }
                durableSnapshotRevision &+= 1
                sourceScopes.bind(retained.lease, toJobID: job.id)
                // A completion event may precede the enqueue reply, while this lease is unbound.
                if job.state == .done || durableJobs.first(where: { $0.id == job.id })?.state == .done {
                    sourceScopes.releaseJob(job.id)
                }
            }
        } catch {
            if session == durableSession, !locking, vaultState == .unlocked { report(error) }
        }
    }

    /// A replacement is a new job; it never resumes chunk receipts from a different source.
    public func replaceDurableSource(_ url: URL, for job: DurableTransferJob, session expectedSession: UUID? = nil) async {
        guard vaultState == .unlocked, !locking, job.state == .failed || job.state == .cancelled,
            !refuseIfReadOnly("queue uploads") else { return }
        if let expectedSession, expectedSession != durableSession { return }
        let session = durableSession
        do {
            guard let retained = sourceScopes.retain(url) else { return }
            let newJob: DurableTransferJob
            do {
                newJob = try await transport.transferEnqueue(localPath: retained.path, parentID: job.parentID, name: job.name)
            } catch {
                sourceScopes.release(retained.lease)
                throw error
            }
            guard session == durableSession, vaultState == .unlocked, !locking else {
                sourceScopes.release(retained.lease)
                return
            }
            durableSnapshotRevision &+= 1
            sourceScopes.bind(retained.lease, toJobID: newJob.id)
            // Reconcile with events received while awaiting the (possibly older) enqueue payload.
            if newJob.state == .done || durableJobs.first(where: { $0.id == newJob.id })?.state == .done {
                sourceScopes.releaseJob(newJob.id)
            }
            guard !isReadOnly, !Task.isCancelled, newJob.id != job.id else { return }
            _ = try await transport.transferRemove(jobID: job.id)
            if session == durableSession { sourceScopes.releaseJob(job.id) }
        } catch {
            if session == durableSession, !locking, vaultState == .unlocked { report(error) }
        }
    }

    /// Record observations synchronously, without waiting behind a previous helper acknowledgement.
    public func observeDurableNetwork(_ network: NetworkClass) {
        recordDurableNetwork(network)
        let generation = durableNetworkGeneration
        let session = durableSession
        Task {
            guard session == durableSession, generation == durableNetworkGeneration,
                  vaultState == .unlocked, !locking else { return }
            try? await applyDurableNetwork()
        }
    }

    private func recordDurableNetwork(_ network: NetworkClass) {
        durableNetwork = network
        durableNetworkGeneration &+= 1
        durablePolicyBlock = nil
        durableNetworkApplied = false
        durableAdmissionRevision &+= 1
    }

    public func updateDurableNetwork(_ network: NetworkClass) async {
        recordDurableNetwork(network)
        guard vaultState == .unlocked, !locking else { return }
        // Older helpers need not support the persistent queue. Admission requires a successful update.
        try? await applyDurableNetwork()
    }

    private func applyDurableNetwork() async throws {
        let session = durableSession
        durableAdmissionRevision &+= 1
        let generation = durableNetworkGeneration
        _ = try await transport.setNetworkClass(durableNetwork)
        guard session == durableSession, generation == durableNetworkGeneration,
              vaultState == .unlocked, !locking else { return }
        durableNetworkApplied = true
    }

    @discardableResult
    public func updateDurablePolicy(paused: Bool, wifiLANOnly: Bool, windows: [TransferWindow]? = nil) async -> Bool {
        guard vaultState == .unlocked, !locking, !isBusy, !isUpdatingDurablePolicy else { return false }
        let windows = windows ?? durableWindows
        guard windows.count <= TransferWindow.maximumCount, windows.allSatisfy(\.isValid) else { return false }
        let session = durableSession
        durableAdmissionRevision &+= 1
        durablePolicyApplied = false
        isUpdatingDurablePolicy = true
        defer { if session == durableSession { isUpdatingDurablePolicy = false } }
        do {
            _ = try await transport.setTransferPolicy(paused: paused, wifiLanOnly: wifiLANOnly, windows: windows)
            guard session == durableSession, !locking else { return false }
            if preferences.durableQueuePaused != paused { preferences.durableQueuePaused = paused }
            if preferences.durableQueueWiFiLANOnly != wifiLANOnly { preferences.durableQueueWiFiLANOnly = wifiLANOnly }
            durableWindows = windows
            durablePolicyBlock = nil
            durablePolicyApplied = true
            return true
        } catch {
            if session == durableSession, !locking { report(error) }
            return false
        }
    }

    private func applyStoredDurablePolicy() async throws {
        guard !locking, !isUpdatingDurablePolicy else { return }
        let session = durableSession
        isUpdatingDurablePolicy = true
        defer { if session == durableSession { isUpdatingDurablePolicy = false } }
        _ = try await transport.setTransferPolicy(paused: preferences.durableQueuePaused,
                                                   wifiLanOnly: preferences.durableQueueWiFiLANOnly, windows: durableWindows)
        guard session == durableSession, !locking else { return }
        durablePolicyApplied = true
        try await applyDurableNetwork()
    }

    /// Runs a durable queue row action only within the unlocked session that initiated it.
    /// Locking while the RPC is in flight invalidates its eventual error as stale UI state.
    /// Local cancel/remove remain available read-only; retry/replacement require write access.
    public func performDurableRowAction(allowsReadOnly: Bool = false,
                                        session expectedSession: UUID? = nil,
                                        _ action: @escaping @MainActor () async throws -> Void) async {
        guard vaultState == .unlocked, !locking, allowsReadOnly || !isReadOnly else { return }
        if let expectedSession, expectedSession != durableSession { return }
        let session = durableSession
        do { try await action() }
        catch { if session == durableSession, !locking, vaultState == .unlocked { report(error) } }
    }

    public func setAutomaticDurableQueue(_ enabled: Bool) async {
        guard !enabled || (vaultState == .unlocked && !isReadOnly && !locking && !isBusy) else { return }
        guard enabled != automaticallyRunDurableQueue else { return }
        durableArmGeneration &+= 1
        durableAdmissionRevision &+= 1
        if !enabled {
            automaticallyRunDurableQueue = false
            return
        }
        let arm = UUID()
        let armGeneration = durableArmGeneration
        pendingDurableArm = arm
        automaticallyRunDurableQueue = true
        let refreshed = await refreshDurableQueue()
        guard pendingDurableArm == arm, armGeneration == durableArmGeneration else { return }
        pendingDurableArm = nil
        if refreshed { await tickDurableQueue() }
        else { automaticallyRunDurableQueue = false }
    }

    /// Called by the app even when the queue pane isn't visible. Core owns the wall clock and policy decision.
    public func tickDurableQueue() async {
        guard automaticallyRunDurableQueue, pendingDurableArm == nil,
              durableJobs.contains(where: { $0.state == .queued || $0.state == .running }) else { return }
        await driveDurableQueue(focus: nil, automatic: true)
    }

    public func runDurableQueue(focus: String) async {
        await driveDurableQueue(focus: focus, automatic: false)
    }

    private func driveDurableQueue(focus: String?, automatic: Bool) async {
        func eligible() -> Bool {
            vaultState == .unlocked && !locking && !isBusy && !isReadOnly && !isUpdatingDurablePolicy &&
                (!automatic || automaticallyRunDurableQueue) && !Task.isCancelled && uploadRetryAfterMs == 0
        }
        guard eligible(), !checkingDurableAdmission, !isRunningDurableQueue else { return }
        let session = durableSession
        let armGeneration = durableArmGeneration
        checkingDurableAdmission = true
        defer {
            if session == durableSession {
                checkingDurableAdmission = false
                isRunningDurableQueue = false
                durableProgress = nil
            }
        }
        do {
            if !durablePolicyApplied { try await applyStoredDurablePolicy() }
            guard session == durableSession, eligible(), durablePolicyApplied,
                  !automatic || armGeneration == durableArmGeneration else { return }
            if !durableNetworkApplied { try await applyDurableNetwork() }
            guard session == durableSession, eligible(), durableNetworkApplied,
                  !automatic || armGeneration == durableArmGeneration else { return }
            let revision = durableAdmissionRevision
            let block = try await transport.transferPolicyBlock().block
            guard session == durableSession, eligible(), revision == durableAdmissionRevision else { return }
            durablePolicyBlock = block
            if block != nil { return }
            if let focus { _ = try await transport.setActiveFolder(focus) }
            guard session == durableSession, eligible(), revision == durableAdmissionRevision else { return }
            isRunningDurableQueue = true
            let hadActive = durableJobs.contains { $0.state == .queued || $0.state == .running }
            let prevDoneCount = durableJobs.filter { $0.state == .done }.count
            let snapshot = durableSnapshotRevision
            let result = try await transport.transferRunQueue()
            guard session == durableSession, !locking else { return }
            // A success must not erase a newer busy event delivered during this call.
            clearExpiredUploadCooldown()
            let newDoneCount = result.jobs.filter { $0.state == .done }.count
            if snapshot == durableSnapshotRevision {
                durableSnapshotRevision &+= 1
                durableJobs = result.jobs
                let activeJobIDs = Set(result.jobs.filter { $0.state != .done }.map(\.id))
                sourceScopes.releaseJobsNotIn(activeJobIDs)
            }
            if hadActive || newDoneCount > prevDoneCount {
                onContentChanged?()
            }
        } catch {
            // Retain only timing from a retired session's reply, never sensitive results.
            observeUploadBusy(error)
            guard session == durableSession, !locking else { return }
            if automatic {
                guard armGeneration == durableArmGeneration, automaticallyRunDurableQueue else { return }
                if isTransientDurableError(error) || (error as? DaemonError)?.code == .policyBlocked { return }
                automaticallyRunDurableQueue = false
            }
            report(error)
        }
    }

    private func isTransientDurableError(_ error: Error) -> Bool {
        if error is CancellationError { return true }
        if let urlError = error as? URLError {
            switch urlError.code {
            case .timedOut, .networkConnectionLost, .notConnectedToInternet, .cannotFindHost, .cannotConnectToHost, .cancelled:
                return true
            default:
                break
            }
        }
        if let daemonError = error as? DaemonError {
            return daemonError.code == .cancelled || daemonError.code == .network || daemonError.code == .uploadBusy
        }
        return false
    }

    // MARK: Events

    private func handleTagged(_ event: DaemonEvent, epochTag: UInt64) {
        if epochTag < minUnlockedEventEpoch {
            switch event {
            case .stateChanged(let s) where s.vaultState == .unlocked:
                return
            case .syncUpdate, .uploadProgress, .exportProgress, .durableTransferProgress, .durableTransfersChanged:
                return
            default:
                break
            }
        }
        handle(event)
    }

    public func handle(_ event: DaemonEvent) {
        switch event {
        case .stateChanged(let s):
            if locking && s.vaultState == .unlocked { return }
            apply(status: s)
        case .syncUpdate(let u):
            guard !locking, vaultState == .unlocked else { return }
            isServerOffline = false
            applySync(u)
        case .uploadProgress(let p):
            if vaultState == .unlocked {
                uploadProgress = p
                applyTransferProgress(p)
            }
        case .mountChanged(let m):
            applyMount(m)
        case .exportProgress(let p):
            if vaultState == .unlocked { applyExportProgress(p) }
        case .durableTransferProgress(let p):
            if vaultState == .unlocked, isRunningDurableQueue { durableProgress = p }
        case .durableTransfersChanged(let list):
            if vaultState == .unlocked, !locking {
                durableSnapshotRevision &+= 1
                durableJobs = list.jobs
                // Failed/cancelled rows retain access for Retry; done/removed rows do not.
                sourceScopes.releaseJobsNotIn(Set(list.jobs.filter { $0.state != .done }.map(\.id)))
            }
        case .error(let e):
            observeUploadBusy(e)
            if e.code == .locked {
                let wasUnlocked = vaultState == .unlocked && !locking
                applyLocked()
                guard wasUnlocked else { return }
            }
            if e.code == .forbidden, vaultState == .unlocked {
                forbiddenSeen = true
                isReadOnly = true
            }
            errorMessages.append(UserMessages.describe(e))
        case .unknown:
            break
        }
    }

    private func helperExited(_ message: String) {
        // The helper held the keys; without it the vault is locked.
        cancelInFlightLockForReunlock()
        clearRecoveryFence()
        applyLocked()
        screen = .helperUnavailable(message)
    }

    // MARK: Helpers

    private func apply(status s: DaemonStatus) {
        let prev = status
        if prev?.vaultState == .unlocked && s.vaultState != .unlocked {
            pendingRecoveryKey = nil
        }
        var merged = s
        if s.vaultState == .unlocked {
            if !s.mounted {
                merged.mountPath = nil
                merged.mountMode = nil
            } else if prev?.vaultState == .unlocked {
                merged.mountPath = s.mountPath ?? prev?.mountPath
                merged.mountMode = s.mountMode ?? prev?.mountMode
            }
            if prev?.vaultState == .unlocked {
                merged.serverURL = s.serverURL ?? prev?.serverURL
                merged.deviceName = s.deviceName ?? prev?.deviceName
                merged.trashCount = s.trashCount ?? prev?.trashCount
                merged.pinCount = s.pinCount ?? prev?.pinCount
                merged.storage = s.storage ?? prev?.storage
                merged.spaceReserveBytes = s.spaceReserveBytes ?? prev?.spaceReserveBytes
                merged.freeBytes = s.freeBytes ?? prev?.freeBytes
                merged.maxUploadBps = s.maxUploadBps ?? prev?.maxUploadBps
                merged.maxDownloadBps = s.maxDownloadBps ?? prev?.maxDownloadBps
            } else if let prev, prev.vaultState != .notConfigured {
                merged.spaceReserveBytes = s.spaceReserveBytes ?? prev.spaceReserveBytes
                merged.freeBytes = s.freeBytes ?? prev.freeBytes
                merged.maxUploadBps = s.maxUploadBps ?? prev.maxUploadBps
                merged.maxDownloadBps = s.maxDownloadBps ?? prev.maxDownloadBps
            }
        } else {
            merged.mounted = false
            merged.mountPath = nil
            merged.mountMode = nil
            merged.serverURL = nil
            merged.trashCount = nil
            merged.pinCount = nil
            merged.storage = nil
            if s.vaultState == .notConfigured {
                merged.deviceName = nil
            } else if prev?.vaultState == .locked {
                merged.deviceName = s.deviceName ?? prev?.deviceName
                merged.spaceReserveBytes = s.spaceReserveBytes ?? prev?.spaceReserveBytes
                merged.freeBytes = s.freeBytes ?? prev?.freeBytes
                merged.maxUploadBps = s.maxUploadBps ?? prev?.maxUploadBps
                merged.maxDownloadBps = s.maxDownloadBps ?? prev?.maxDownloadBps
            }
        }
        status = merged
        if let st = merged.storage {
            storage = st
        } else if merged.vaultState != .unlocked {
            storage = nil
        }
        switch merged.vaultState {
        case .notConfigured:
            clearRecoveryFence()
            screen = .setup
        case .locked:
            clearRecoveryFence()
            screen = .locked
        case .unlocked:
            screen = recoveryAuthenticationRequired ? .recoveryRequired : .unlocked
        }
        autoLock?.isArmed = merged.vaultState == .unlocked
        if merged.vaultState != .unlocked {
            uploadProgress = nil
            wipeTransfers()
            wipeServerState()
        } else {
            isReadOnly = merged.readOnly || forbiddenSeen
        }
    }

    /// Drops every file name held for uploads (transfers and pending duplicates).
    private func wipeTransfers() {
        transfers.removeAll()
        sourceScopes.releaseAll()
        durableSession = UUID()
        durableJobs.removeAll()
        durableProgress = nil
        automaticallyRunDurableQueue = false
        durablePolicyBlock = nil
        durablePolicyApplied = false
        durableNetworkApplied = false
        checkingDurableAdmission = false
        isRunningDurableQueue = false
        isUpdatingDurablePolicy = false
        isTransfersPaused = false
        skippedBeforeUpload = 0
        pendingConflictBatch = nil
        resolvedConflictBatchIDs.removeAll()
        isCheckingConflicts = false
    }

    private func applySync(_ r: SyncResult) {
        lastSync = r
        if r.changed && vaultState == .unlocked { onContentChanged?() }
        guard var s = status else { return }
        s.headSeq = max(s.headSeq, r.headSeq)
        apply(status: s)
    }

    private func applyMount(_ m: MountChanged) {
        guard var s = status else { return }
        s.mounted = m.mounted
        if m.mounted {
            if let p = m.mountPath { s.mountPath = p }
            if let mode = m.mountMode { s.mountMode = mode }
        } else {
            s.mountPath = nil
            s.mountMode = nil
        }
        apply(status: s)
    }

    /// Shows an error; a `locked` error moves to the unlock page, `cancelled` is silent.
    public func report(_ error: any Error) {
        observeUploadBusy(error)
        if let e = error as? DaemonError, e.code == .locked {
            let wasUnlocked = vaultState == .unlocked && !locking
            applyLocked()
            guard wasUnlocked else { return }
        }
        if let e = error as? DaemonError, e.code == .forbidden, vaultState == .unlocked {
            forbiddenSeen = true
            isReadOnly = true
        }
        if let e = error as? DaemonError, e.code == .cancelled { return }
        errorMessages.append(UserMessages.describe(error))
    }

    private var rateLimitDeadlines: [String: ContinuousClock.Instant] = [:]

    private static func rateLimitScopeKey(url: String, token: String) -> String {
        // Keep only a digest in memory: the bearer itself is never retained by the fence.
        // Canonicalize the endpoint the same way Core routes root, /v1, host-case, and
        // default-port aliases before combining it with the independent bearer scope.
        let endpoint = ServerAddress.admissionScope(url) ?? ServerAddress.normalize(url)
        let digest = SHA256.hash(data: Data("\(endpoint)\n\(token)".utf8))
        return digest.map { String(format: "%02x", $0) }.joined()
    }

    private func checkRateLimitFence(url: String, token: String) -> Bool {
        let key = Self.rateLimitScopeKey(url: url, token: token)
        let now = ContinuousClock.now
        guard let deadline = rateLimitDeadlines[key] else { return true }
        if now >= deadline {
            rateLimitDeadlines.removeValue(forKey: key)
            return true
        }
        let remaining = now.duration(to: deadline)
        let ms = max(
            UInt64(1),
            UInt64(clamping: remaining.components.seconds) * 1000
                + UInt64(clamping: (remaining.components.attoseconds + 999_999_999_999_999) / 1_000_000_000_000_000)
        )
        report(DaemonError(code: .rateLimited, message: "rate limited", retryAfterMs: ms))
        return false
    }

    private func recordRateLimitFence(url: String, token: String, error: any Error) {
        guard let daemonError = error as? DaemonError,
            daemonError.code == .rateLimited,
            let ms = daemonError.retryAfterMs,
            ms > 0
        else { return }
        let key = Self.rateLimitScopeKey(url: url, token: token)
        let deadline = ContinuousClock.now.advanced(by: .milliseconds(Int64(clamping: ms)))
        if let existing = rateLimitDeadlines[key], existing > deadline {
            return
        }
        rateLimitDeadlines[key] = deadline
    }

    private func performSetup(
        _ label: String, url: String, token: String, _ body: @MainActor () async throws -> Void
    ) async {
        guard checkRateLimitFence(url: url, token: token) else { return }
        await perform(label) {
            do {
                try await body()
            } catch {
                self.recordRateLimitFence(url: url, token: token, error: error)
                throw error
            }
        }
    }

    private func perform(
        _ label: String, allowDuringRecovery: Bool = false, _ body: @MainActor () async throws -> Void
    ) async {
        if recoveryAuthenticationRequired && !allowDuringRecovery {
            if !locking {
                errorMessages.append("Authenticate to recover the pending vault lock before continuing.")
            }
            return
        }
        busyAction = label
        defer { busyAction = nil }
        do {
            try await body()
        } catch {
            report(error)
        }
    }

    // MARK: Device pairing & registry

    /// Claims the per-device token from an `ssync://pair?…` link (which configures the vault
    /// endpoint) and then unlocks with the Vault Password. Returns true when unlocked.
    @discardableResult
    public func joinVaultViaPairing(pairingUri: String, deviceName: String, password: String) async -> Bool {
        let uri = pairingUri.trimmingCharacters(in: .whitespacesAndNewlines)
        guard uri.hasPrefix("ssync://pair?") else {
            errorMessages.append("Paste a pairing link starting with ssync://pair?.")
            return false
        }
        guard validateNew(deviceName: deviceName, password: password) else { return false }
        var claimed = false
        await perform("Claiming pairing…") {
            _ = try await self.transport.joinWithPairingUri(pairingUri: uri, deviceName: deviceName)
            claimed = true
        }
        guard claimed else { return false }
        await unlock(secret: password, method: .password)
        return vaultState == .unlocked
    }

    public func refreshDevices() async {
        guard vaultState == .unlocked else { return }
        do {
            devices = try await transport.listDevices().devices
        } catch {
            report(error)
        }
    }

    public func createDevicePairing(nameHint: String, role: String = "rw", ttlSeconds: UInt32 = 300) async {
        await perform("Creating pairing…") {
            self.pairingQR = try await self.transport.createDevicePairing(
                nameHint: nameHint.isEmpty ? nil : nameHint, role: role, ttlSeconds: ttlSeconds)
        }
    }

    public func dismissDevicePairing() { pairingQR = nil }

    public func revokeDevice(_ device: PairedDevice) async {
        guard !refuseIfReadOnly("revoke devices") else { return }
        await perform("Revoking device…") {
            _ = try await self.transport.revokeDevice(deviceID: device.deviceID)
            self.devices = try await self.transport.listDevices().devices
        }
    }

    // MARK: Configured sync folders

    public func refreshSyncFolders() async {
        guard vaultState == .unlocked else { return }
        do {
            syncFolders = try await transport.listSyncFolders().folders
        } catch {
            report(error)
        }
    }

    public func addSyncFolder(localPath: String, remotePath: String, twoWay: Bool, intervalSecs: UInt64) async {
        await saveSyncFolder(SyncFolderInfo(
            id: UUID().uuidString, localPath: localPath, remotePath: remotePath,
            twoWay: twoWay, intervalSecs: intervalSecs, enabled: true))
    }

    public func saveSyncFolder(_ folder: SyncFolderInfo) async {
        guard !refuseIfReadOnly("configure sync folders") else { return }
        await perform("Saving sync folder…") {
            _ = try await self.transport.upsertSyncFolder(folder)
            self.syncFolders = try await self.transport.listSyncFolders().folders
        }
    }

    public func removeSyncFolder(_ folder: SyncFolderInfo) async {
        guard !refuseIfReadOnly("remove sync folders") else { return }
        await perform("Removing sync folder…") {
            _ = try await self.transport.removeSyncFolder(id: folder.id)
            self.syncFolders = try await self.transport.listSyncFolders().folders
        }
    }

    public func setSyncFolderEnabled(_ folder: SyncFolderInfo, enabled: Bool) async {
        guard !refuseIfReadOnly("change sync folders") else { return }
        await perform(enabled ? "Enabling sync folder…" : "Disabling sync folder…") {
            _ = try await self.transport.setSyncFolderEnabled(id: folder.id, enabled: enabled)
            self.syncFolders = try await self.transport.listSyncFolders().folders
        }
    }

    public func runSyncFolder(_ folder: SyncFolderInfo) async {
        guard !refuseIfReadOnly("sync folders") else { return }
        await perform("Syncing folder…") {
            _ = try await self.transport.runSyncFolder(id: folder.id)
            self.syncFolders = try await self.transport.listSyncFolders().folders
        }
    }
}
