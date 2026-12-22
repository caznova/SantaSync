import CryptoKit
import Foundation

public enum SessionRevocationStatus: Sendable { case idle, pending, confirmed, failed }

public enum VaultScreen: Sendable, Hashable { case setup, unlock, unlocked }

@MainActor private final class TransferLimitCoordinator {
    private var revision: UInt64 = 0
    private var tail: Task<Void, Error>?
    func apply(_ client: any VaultClient, _ prefs: AppPreferences, lease: SessionLease?) async throws {
        revision += 1
        let version = revision, prior = tail, up = prefs.maxUploadBps, down = prefs.maxDownloadBps
        let task = Task {
            _ = await prior?.result
            guard version == revision else { return }
            try lease?.check()
            try await SessionLease.$performing.withValue(lease) { try await client.setTransferLimits(maxUploadBps: up, maxDownloadBps: down) }
        }
        tail = task
        defer { if revision == version { tail = nil } }
        try await task.value
    }
}

@MainActor private final class TransferPolicyCoordinator {
    private var revision: UInt64 = 0
    private var tail: Task<Void, Error>?
    /// Policies and connectivity are session-local in Core (reset on lock/reset), so the host
    /// re-applies them after every unlock, before any worker starts, and whenever they change.
    func apply(_ client: any VaultClient, policy: VaultTransferPolicy, network: VaultNetworkClass, lease: SessionLease?) async throws {
        revision += 1
        let version = revision, prior = tail
        let task = Task {
            _ = await prior?.result
            guard version == revision else { return }
            try lease?.check()
            try await SessionLease.$performing.withValue(lease) {
                try await client.setTransferPolicy(policy)
                try await client.setNetworkClass(network)
            }
        }
        tail = task
        defer { if revision == version { tail = nil } }
        try await task.value
    }
}

@MainActor @Observable
public final class VaultViewModel {
    public let gate = VaultSessionGate()
    public var lockGeneration: UInt64 { gate.generation }
    public private(set) var state: VaultState = .notConfigured
    public private(set) var screen: VaultScreen = .setup
    private var recoverySecret: SecretBytes?
    public var hasRecoveryKey: Bool { recoverySecret != nil }
    /// Only materialize a String at the display/clipboard boundary.
    public var pendingRecoveryKey: String? { recoverySecret?.displayString() }
    public private(set) var errorMessages: [String] = []
    public private(set) var infoMessage: String?
    public private(set) var isBusy = false
    public private(set) var isResetting = false
    public private(set) var closeUnconfirmed = false
    public enum CleanupStatus: Sendable, Equatable { case idle, pending, confirmed, failed }
    public private(set) var cleanupStatus: CleanupStatus = .idle
    @ObservationIgnored private var cleanupTask: Task<Bool, Never>?
    private var cleanupRevision: UInt64 = 0
    private static let cleanupWarning = "Local staging cleanup is incomplete. Retry when protected data is available."
    private static let cleanupUnsupportedMetadataWarning = "Private app storage cleanup is blocked. Use Forget Local Vault if you want to remove local data."
    private static let eraseKeyThenReinstallWarning = "Saved Keychain session key has not been deleted yet, and private app storage cleanup is also blocked. Tap Retry Erase before reinstalling the app."
    private static let eraseKeyOnlyWarning = "Saved Keychain session key has not been deleted yet. Tap Retry Erase to finish removing it."
    private static let incompleteEraseWarning = "Local erase is incomplete. Retry Forget Local Vault."
    private static let unsupportedMetadataWarning = "Local cleanup is blocked in private app storage. Tap Retry Erase, or delete and reinstall the app if retrying does not resolve this."
    public private(set) var hasUnsupportedMetadata: Bool
    public private(set) var eraseIncomplete = false
    public private(set) var erasePendingKeyDeletion: Bool
    public var canEscalateUnsupportedMetadataToReinstall: Bool {
        eraseIncomplete && hasUnsupportedMetadata && !erasePendingKeyDeletion
    }
    public private(set) var serverStats: ServerInfo?
    public private(set) var isOffline = false
    public private(set) var lastSync: SyncResult?
    public private(set) var lastSyncAtMs: Int64?
    /// nil until loaded for this session.
    public private(set) var devices: [VaultDevice]?
    public private(set) var devicesError: String?
    /// Pairing link waiting in Setup (deep link, scan or paste).
    public var pairingLink: String?
    /// Claimed but not yet unlocked. The code is single-use, so this survives lock() (memory only).
    public private(set) var pendingPairing: VaultPairedConnection?
    public private(set) var hasSavedSession = false
    public private(set) var sessionRevocationStatus: SessionRevocationStatus = .idle
    public private(set) var requiresPassword = false
    public private(set) var passwordChangeSecretCount = 0
    // Phase 2 session-scoped maintenance state. Every field is wiped synchronously on
    // lock/reset/endpoint change; replies are fenced by lease, endpoint and maintenance revision.
    public private(set) var isReadOnlySession = false
    public private(set) var maintenanceFeatures: VaultStorageFeatures?
    public private(set) var checkpointTrust = false
    public private(set) var checkpointBusy = false
    public private(set) var checkpointOutcome: VaultPublishOutcome?
    /// Localization key for the last publish outcome (the App layer owns the text).
    public private(set) var checkpointNoticeKey: String?
    public private(set) var gcPreview: VaultGcLivePreview?
    public private(set) var gcInspection: VaultGcInspection?
    public private(set) var gcBusy = false
    public private(set) var managedPending: [VaultManagedSweepPending] = []
    public private(set) var managedPreview: VaultManagedSweepManifest?
    public private(set) var managedUnsupported = false
    public private(set) var sweepOutcome: VaultManagedSweepOutcome?
    public private(set) var isSweeping = false
    public private(set) var maintenanceError: String?
    private var maintenanceRevision: UInt64 = 0
    @ObservationIgnored private var sweepToken: VaultCancellationToken?
    public let client: any VaultClient
    public let preferences: AppPreferences
    public static let maxErrorBanners = 5
    public nonisolated static let pairingRefusedMessage = "This pairing code was not accepted. Create a new one on a connected device."
    public nonisolated static let pairingAlreadyConfiguredMessage = "This device already has a vault. Add a new host instance before pairing."
    private static let revocationWarning = "Saved session revocation failed. Retry Lock & Require Password before leaving the app."
    public var onOpen: (() -> Void)?
    public var onLockWipe: (() -> Void)?
    /// Fired after the transfer policy or connectivity changed natively and the session is open,
    /// so paused-by-policy transfers can be re-admitted.
    public var onAdmissionChanged: (@MainActor () -> Void)?
    public var onIndexMayHaveChanged: (@MainActor () -> Void)?
    public var lifecycleAllowsOpen: @MainActor () -> Bool = { true }
    @ObservationIgnored private var wipeObservers: [ObjectIdentifier: () -> Bool] = [:]
    @ObservationIgnored private var opening: Task<Bool, Never>?
    @ObservationIgnored private var closing: Task<Void, Never>?
    @ObservationIgnored private var revoking: Task<Void, Never>?
    @ObservationIgnored private var transientSecrets: [ObjectIdentifier: SecretBytes] = [:]
    @ObservationIgnored private var biometricRead: Task<SecretBytes?, Error>?
    @ObservationIgnored private var changing: Task<Void, Error>?
    private var changeID: UUID?
    private var changeSecrets: [SecretBytes] = []
    @ObservationIgnored private var participants: [String: @Sendable () async -> Bool] = [:]
    private static let storageReceiptID = "real-storage-staging"
    public func registerCleanupParticipant(id: String, receipt: @escaping @Sendable () async -> Bool) {
        guard id != Self.storageReceiptID else { return }
        participants[id] = receipt
    }
    public func unregisterCleanupParticipant(id: String) {
        guard id != Self.storageReceiptID else { return }
        participants.removeValue(forKey: id)
    }
    private func joinCleanup() async -> Bool {
        // Verify the layout after live participants have finished their rollbacks.
        var receipts = participants
        let verify = receipts.removeValue(forKey: Self.storageReceiptID)
        let clean = await withTaskGroup(of: Bool.self) { group in
            for receipt in receipts.values { group.addTask { await receipt() } }
            var clean = true
            for await result in group { if !result { clean = false } }
            return clean
        }
        let verified = await verify?() ?? true
        return clean && verified
    }
    public func setStagingCleanupReceipt(_ provider: @escaping @Sendable () async -> Bool) {
        registerCleanupParticipant(id: "share-staging", receipt: provider)
    }
    private let enrollment: SessionEnrollment?
    private let volumeSpace: DownloadGuard.VolumeSpace
    private let cacheDir: URL
    func cacheFreeBytes() async throws -> UInt64 {
        try await BlockingIO.cleanup.run { [volumeSpace, cacheDir] in try volumeSpace(cacheDir) }
    }
    @ObservationIgnored private var endpointUpdate: Task<Bool, Never>?
    private(set) var endpointRevision: UInt64 = 0
    private var reachabilitySeq: UInt64 = 0
    private var statsSeq: UInt64 = 0
    private var syncSeq: UInt64 = 0
    private let limits = TransferLimitCoordinator()
    private var probeRevision: UInt64 = 0
    // Core re-decides schedule admission on every call from wall time, but nothing in Core wakes
    // the host when a UTC window opens or closes. With saved windows and an open session, one
    // cancellable task re-reads the block at the next start/end boundary so policy-paused work
    // is re-admitted and the Settings status stays truthful. It only runs while this process is
    // active: iOS still decides when the app may run at all (no OS execution guarantee).
    @ObservationIgnored private var scheduleRefresh: Task<Void, Never>?
    /// Whether a boundary re-read is pending (tests): only with saved windows and an open session.
    var scheduleRefreshArmed: Bool { scheduleRefresh != nil }
    /// Fences every policy read. Bumped by each edit, connectivity change, reconciliation,
    /// unlock and lock, so a read that started under an older policy (or session) can neither
    /// publish its block, notify the queue, nor own the boundary timer.
    private var policyRevision: UInt64 = 0
    var currentPolicyRevision: UInt64 { policyRevision }
    /// Internal test seams: the wall clock the boundary is computed from and the wait itself.
    @ObservationIgnored var scheduleClock: @Sendable () -> Date = { Date() }
    @ObservationIgnored var scheduleSleeper: @Sendable (TimeInterval) async throws -> Void = { try await Task.sleep(for: .seconds($0)) }
    /// The boundary wait is cut into steps so a wall clock that moved differently from the
    /// elapsed time (set by the user, corrected by the network, or the process was suspended)
    /// is noticed within one step even without a system notification.
    static let scheduleSleepStep: TimeInterval = 60
    static let scheduleClockTolerance: TimeInterval = 5
    // A denied authentication never opens a session or schedules a retry. Also fence
    // repeated user taps with a monotonic floor scoped to endpoint+credential (without
    // retaining raw credentials); lock/close must not clear this floor.
    private struct AuthRateLimitEntry {
        let received: ContinuousClock.Instant
        let delay: TimeInterval
        let error: SsyncClientError
    }
    @ObservationIgnored private var authenticationRateLimits: [String: AuthRateLimitEntry] = [:]

    private static func rateLimitScope(kind: String, endpoint: String = "", credential: String = "") -> String {
        var hasher = SHA256()
        hasher.update(data: Data(kind.utf8))
        hasher.update(data: Data([0]))
        hasher.update(data: Data(endpoint.utf8))
        hasher.update(data: Data([0]))
        hasher.update(data: Data(credential.utf8))
        return hasher.finalize().map { String(format: "%02x", $0) }.joined()
    }

    public init(client: any VaultClient, preferences: AppPreferences = AppPreferences(), sessionStore: (any SessionKeyStore)? = nil,
                volumeSpace: @escaping DownloadGuard.VolumeSpace = DownloadGuard.availableSpace,
                stagingCleanupJoin: (@Sendable () async -> Bool)? = nil) {
        let pendingErase = preferences.pendingErase
        self.erasePendingKeyDeletion = sessionStore != nil && pendingErase
        self.hasUnsupportedMetadata = (client as? RealVaultClient)?.hasUnsupportedMetadata ?? false
        self.volumeSpace = volumeSpace
        self.cacheDir = (client as? RealVaultClient).map { URL(fileURLWithPath: $0.cacheDir) } ?? FileManager.default.temporaryDirectory
        self.client = client; self.preferences = preferences
        self.enrollment = sessionStore.map(SessionEnrollment.init)
        if let real = client as? RealVaultClient {
            real.associate(gate)
            participants[Self.storageReceiptID] = { await real.cleanupStagingOnClose() }
        }
        if let stagingCleanupJoin { setStagingCleanupReceipt(stagingCleanupJoin) }
        if pendingErase { eraseIncomplete = true; setState(.locked) }
    }

    func observeWipe(_ owner: AnyObject, action: @escaping () -> Void) {
        wipeObservers[ObjectIdentifier(owner)] = { [weak owner] in
            guard owner != nil else { return false }; action(); return true
        }
    }

    public func setup() async {
        preferences.purgeUnexpectedKeys()
        if preferences.pendingErase { await resetVault(); return }
        let gen = lockGeneration
        await closing?.value
        guard gen == lockGeneration, !isBusy, !isResetting, !eraseIncomplete, gate.lease == nil else { return }
        let initial = await client.state()
        guard gen == lockGeneration, !isBusy, gate.lease == nil else { return }
        // Never adopt an already unlocked native handle, even on first attachment.
        if initial == .unlocked || closeUnconfirmed { lock(); await waitForClose() }
        else {
            setState(initial)
            if initial == .notConfigured { hasUnsupportedMetadata = (client as? RealVaultClient)?.hasUnsupportedMetadata ?? false }
        }
        await refreshSessionAvailability()
    }

    private func setState(_ new: VaultState) {
        state = new
        switch new {
        case .notConfigured: screen = .setup
        case .locked: screen = .unlock
        case .unlocked: screen = .unlocked
        }
    }

    public var currentError: String? { errorMessages.first }
    public func showError(_ message: String) {
        errorMessages.append(message)
        if errorMessages.count > Self.maxErrorBanners { errorMessages.removeFirst() }
    }
    public func dismissError() {
        guard let current = errorMessages.first else { return }
        errorMessages.removeAll { $0 == current }
    }
    public func showInfo(_ message: String) { infoMessage = message }
    public func dismissInfo() { infoMessage = nil }
    private func report(_ error: Error) {
        if error as? SsyncClientError == .readOnly { markReadOnlySession() }
        showError(SsyncClientError.safeMessage(error))
    }

    public func probeServer(url: String, token: String) async -> ServerInfo? {
        guard !isResetting, !eraseIncomplete, !preferences.pendingErase, !closeUnconfirmed else { return nil }
        probeRevision += 1
        let request = probeRevision, gen = lockGeneration, endpoint = endpointRevision
        func current() -> Bool { gen == lockGeneration && request == probeRevision && endpoint == endpointRevision && !preferences.pendingErase }
        do {
            let address = try ServerAddress.normalize(url)
            await closing?.value
            guard current(), !closeUnconfirmed else { return nil }
            let info = try await client.probeServer(url: address, token: token)
            guard current() else { return nil }
            return info
        } catch {
            guard current() else { return nil }
            report(error); return nil
        }
    }
    public static func isPlainHTTP(_ url: String) -> Bool { ServerAddress.isInsecureHTTP(url) }

    public func createVault(url: String, token: String, deviceName: String, password: String, trustCheckpoint: Bool = false) async -> Bool {
        let normalized = (try? ServerAddress.normalize(url)) ?? url
        let scopeEndpoint = (try? ServerAddress.admissionScope(normalized)) ?? normalized
        let scope = Self.rateLimitScope(kind: "setupAuthentication", endpoint: scopeEndpoint, credential: token)
        return await authenticate(trustCheckpoint: trustCheckpoint, rateLimitScope: scope) { [client] in
            try await client.createVault(url: ServerAddress.normalize(url), token: token, deviceName: deviceName, password: password)
        }
    }
    public func joinVault(url: String, token: String, deviceName: String, password: String, trustCheckpoint: Bool = false) async -> Bool {
        let normalized = (try? ServerAddress.normalize(url)) ?? url
        let scopeEndpoint = (try? ServerAddress.admissionScope(normalized)) ?? normalized
        let scope = Self.rateLimitScope(kind: "setupAuthentication", endpoint: scopeEndpoint, credential: token)
        return await authenticate(trustCheckpoint: trustCheckpoint, rateLimitScope: scope) { [client] in
            try await client.joinVault(url: ServerAddress.normalize(url), token: token, deviceName: deviceName, password: password)
            return nil
        }
    }
    public func joinWithPairingURI(_ uri: String, deviceName: String) async -> Bool {
        guard gate.lease == nil, screen == .setup, pendingPairing == nil, !isBusy, !isResetting, !eraseIncomplete,
              !preferences.pendingErase, !closeUnconfirmed else { return false }
        let gen = lockGeneration
        isBusy = true
        defer { if gen == lockGeneration { isBusy = false } }
        // Unstructured: cancelling the view must not drop the reply to an already spent code.
        let claim = Task { [client] in try await client.joinWithPairingURI(pairingURI: uri, deviceName: deviceName) }
        do {
            let paired = try await claim.value
            guard !isResetting, !preferences.pendingErase else { return false }
            pendingPairing = paired; pairingLink = nil
            return true
        } catch {
            guard gen == lockGeneration else { return false }
            switch error as? SsyncClientError {
            case .notFound, .protocolError, .invalidArgument, .conflict: showError(Self.pairingRefusedMessage)
            default: report(error)
            }
            return false
        }
    }
    public func unlockPairedVault(secret: String, useRecoveryKey: Bool) async -> Bool {
        guard let paired = pendingPairing else { return false }
        guard useRecoveryKey else {
            return await joinVault(url: paired.serverURL, token: paired.token, deviceName: paired.deviceName, password: secret)
        }
        let scope = Self.rateLimitScope(kind: "setupAuthentication", endpoint: paired.serverURL, credential: paired.token)
        return await authenticate(rateLimitScope: scope) { [client] in
            try await client.configure(url: paired.serverURL, token: paired.token, deviceName: paired.deviceName)
            try await client.unlockWithRecoveryKey(recoveryKey: secret)
            return nil
        }
    }
    public func abandonPairing() { pendingPairing = nil; pairingLink = nil }

    public func unlockWithPassword(_ password: String, suppressWrongPasswordWipe: Bool = false) async -> Bool {
        let scope = Self.rateLimitScope(kind: "unlockPassword", credential: password)
        return await authenticate(suppressWrongPasswordWipe: suppressWrongPasswordWipe, rateLimitScope: scope) { [client] in try await client.unlockWithPassword(password: password); return nil }
    }
    public func unlockWithRecoveryKey(_ key: String, suppressWrongPasswordWipe: Bool = false) async -> Bool {
        let scope = Self.rateLimitScope(kind: "unlockRecoveryKey", credential: key)
        return await authenticate(suppressWrongPasswordWipe: suppressWrongPasswordWipe, rateLimitScope: scope) { [client] in try await client.unlockWithRecoveryKey(recoveryKey: key); return nil }
    }

    private func authenticate(remember: Bool = true, trustCheckpoint: Bool = false, suppressWrongPasswordWipe: Bool = false, rateLimitScope: String = VaultViewModel.rateLimitScope(kind: "session"), _ operation: @escaping @MainActor () async throws -> SecretBytes?) async -> Bool {
        guard gate.lease == nil, !isBusy, !isResetting, !eraseIncomplete, !preferences.pendingErase, lifecycleAllowsOpen() else { return false }
        if let entry = authenticationRateLimits[rateLimitScope] {
            let elapsed = entry.received.duration(to: .now).components
            let seconds = Double(elapsed.seconds) + Double(elapsed.attoseconds) / 1e18
            if seconds < entry.delay {
                report(entry.error)
                return false
            }
            authenticationRateLimits.removeValue(forKey: rateLimitScope)
        }
        let gen = lockGeneration, barrier = closing, revoke = revoking
        isBusy = true
        defer { if gen == lockGeneration { isBusy = false } }
        let task = SessionLease.$performing.withValue(nil) { Task { @MainActor in
            await barrier?.value; await revoke?.value
            guard gen == lockGeneration, lifecycleAllowsOpen() else { return false }
            do {
                let initial = await client.state()
                guard gen == lockGeneration else { return false }
                if closeUnconfirmed || initial == .unlocked {
                    guard await confirmClose(generation: gen), gen == lockGeneration else { return false }
                }
                guard lifecycleAllowsOpen(), !eraseIncomplete, !preferences.pendingErase else { return false }
                let recovery = try await operation()
                var adopted = false
                defer { if !adopted { recovery?.wipe() } }
                guard gen == lockGeneration else { return false }
                if let recovery { track(recovery) }
                defer { if let recovery { untrack(recovery) } }
                try await client.setSpaceReserve(bytes: preferences.spaceReserveBytes)
                guard gen == lockGeneration else { return false }
                try await limits.apply(client, preferences, lease: nil)
                guard gen == lockGeneration else { return false }
                // Session-only consent, set before the first sync of this session can run.
                if trustCheckpoint {
                    try await client.setCheckpointTrust(true)
                    guard gen == lockGeneration else { return false }
                }
                // Core resets policy and connectivity on lock: restore them before any worker runs.
                // The saved policy and the network snapshot are compared again after the block
                // query, so the gate never opens on a decision read for superseded inputs.
                var block: VaultPolicyBlock?
                while true {
                    let network = networkClass, saved = preferences.transferPolicy
                    try await policy.apply(client, policy: saved, network: network, lease: nil)
                    guard gen == lockGeneration else { return false }
                    block = try await client.transferPolicyBlock()
                    guard gen == lockGeneration else { return false }
                    if network == networkClass, saved == preferences.transferPolicy { break }
                }
                guard lifecycleAllowsOpen() else { lock(); return false }
                guard !eraseIncomplete, !preferences.pendingErase else { markEraseIncomplete(); lock(); return false }
                gate.open(); requiresPassword = false; abandonPairing(); recoverySecret = recovery; adopted = true
                let sticky: Set<String> = [
                    enrollment?.revocationFailed == true ? Self.revocationWarning : nil,
                    cleanupStatus == .failed ? Self.cleanupWarning : nil,
                    cleanupStatus == .failed ? Self.cleanupUnsupportedMetadataWarning : nil,
                ].compactMap { $0 }.reduce(into: Set<String>()) { $0.insert($1) }
                errorMessages.removeAll { !sticky.contains($0) }
                checkpointTrust = trustCheckpoint
                policyRevision &+= 1; policyBlock = block
                setState(.unlocked)
                if let lease = gate.lease { armScheduleRefresh(revision: policyRevision, lease: lease) }
                onOpen?()
                // A synchronous lifecycle observer can close again from onOpen.
                return gen == lockGeneration
            } catch {
                guard gen == lockGeneration else { return false }
                if case let SsyncClientError.rateLimited(retryAfter) = error {
                    // Missing/zero hints still get a short local anti-spin floor. Keep
                    // the original optional hint intact in the typed error and UX.
                    let delay = retryAfter.flatMap { $0.isFinite && $0 >= 0 ? $0 : nil } ?? 1
                    authenticationRateLimits[rateLimitScope] = AuthRateLimitEntry(
                        received: .now,
                        delay: max(1, delay),
                        error: .rateLimited(retryAfter: retryAfter)
                    )
                }
                if suppressWrongPasswordWipe, remember, case SsyncClientError.wrongPassword = error {
                    return false
                }
                // A multi-step auth or reserve/limits setup may have left a live handle.
                if !remember, case SsyncClientError.wrongPassword = error { lockAndRequirePassword() }
                else { lock() }
                report(error); return false
            }
        }
        }
        opening = task
        let success = await task.value
        guard gen == lockGeneration else { return false }
        opening = nil
        guard success, let lease = gate.lease else { return false }
        if remember { await enroll(lease: lease) }
        guard lease.isValid else { return false }
        await refreshSessionAvailability()
        guard lease.isValid else { return false }
        Task { @MainActor [weak self] in
            guard lease.isValid else { return }
            // Maintenance first: published stats then imply the non-fatal feature probe has settled.
            await self?.refreshLastSyncAt()
            await self?.refreshMaintenance()
            guard lease.isValid else { return }
            await self?.refreshServerStats()
        }
        return lease.isValid
    }

    private func track(_ secret: SecretBytes) { transientSecrets[ObjectIdentifier(secret)] = secret }

    // MARK: Phase 3 transfer policy (CLIENT_API §7.3)

    private let policy = TransferPolicyCoordinator()
    /// Last connectivity the host reported; `unknown` until a monitor classifies the path.
    public private(set) var networkClass: VaultNetworkClass = .unknown
    public private(set) var policyBlock: VaultPolicyBlock?

    /// True while the stored schedule is unreadable: the applied policy then blocks every
    /// transfer until Settings stores a valid schedule or explicitly clears it.
    public var transferScheduleNeedsRepair: Bool { preferences.transferScheduleNeedsRepair }

    /// Host-reported interface classification (from the path monitor). Re-applies it natively
    /// for the open session; unknown/cellular block when Wi-Fi/LAN-only is on (fail closed).
    public func reportNetworkClass(_ network: VaultNetworkClass) async {
        guard networkClass != network else { return }
        networkClass = network
        await reapplyTransferPolicy()
    }

    /// Applies a changed saved policy (Settings) and lets paused transfers re-admit.
    public func transferPolicyDidChange() async { await reapplyTransferPolicy() }

    /// The app became active again or the wall clock changed: the pending boundary wait was
    /// computed from a clock reading that may no longer hold. Re-applies the saved policy in
    /// order with any edit (the coordinator serializes it), re-reads Core's decision and lets
    /// paused transfers re-admit. Without saved windows nothing depends on the clock.
    public func reconcileTransferSchedule() async {
        guard !preferences.transferPolicy.windows.isEmpty else { return }
        await reapplyTransferPolicy()
    }

    private func policyCurrent(_ revision: UInt64, _ lease: SessionLease) -> Bool {
        revision == policyRevision && lease.isValid && gate.lease === lease
    }

    private func reapplyTransferPolicy() async {
        guard let lease = gate.lease, lease.isValid else { return }
        while true {
            // A newer request retires every older read and the pending boundary wait at once.
            policyRevision &+= 1
            let revision = policyRevision
            scheduleRefresh?.cancel(); scheduleRefresh = nil
            do {
                let saved = preferences.transferPolicy, network = networkClass
                try await policy.apply(client, policy: saved, network: network, lease: lease)
                guard policyCurrent(revision, lease) else { return }
                let block = try await SessionLease.$performing.withValue(lease) { try await client.transferPolicyBlock() }
                guard policyCurrent(revision, lease) else { return }
                // The inputs can change without a request having reached this method yet (Settings
                // stores the preference, then starts its task): never publish a block for them.
                guard saved == preferences.transferPolicy, network == networkClass else { continue }
                publishPolicyBlock(block, notify: true, revision: revision, lease: lease)
                return
            } catch {
                guard policyCurrent(revision, lease), error as? SsyncClientError != .locked else { return }
                report(error); return
            }
        }
    }

    /// The only place a post-unlock read becomes visible. The caller has just verified
    /// `policyCurrent`; nothing suspends between that check and the timer being re-armed.
    private func publishPolicyBlock(_ block: VaultPolicyBlock?, notify: Bool, revision: UInt64, lease: SessionLease) {
        policyBlock = block
        if notify { onAdmissionChanged?() }
        armScheduleRefresh(revision: revision, lease: lease) // The callback may have locked: re-checked inside.
    }

    /// Schedules the next boundary re-read for this revision of the policy and this session.
    /// Any change of policy, connectivity or session retires it; lock wipes it.
    private func armScheduleRefresh(revision: UInt64, lease: SessionLease) {
        scheduleRefresh?.cancel(); scheduleRefresh = nil
        guard policyCurrent(revision, lease) else { return }
        let windows = preferences.transferPolicy.windows
        guard !windows.isEmpty else { return }
        let clock = scheduleClock, sleeper = scheduleSleeper
        scheduleRefresh = Task { @MainActor [weak self] in
            var now = clock()
            let deadline = VaultTransferPolicy.nextBoundary(after: now, windows: windows)
            while true {
                let remaining = deadline.timeIntervalSince(now)
                guard remaining > 0 else { break }
                let step = min(remaining, Self.scheduleSleepStep)
                do { try await sleeper(step) } catch { return }
                guard !Task.isCancelled else { return }
                let later = clock()
                // The wall clock did not advance with the wait: stop trusting the deadline.
                if abs(later.timeIntervalSince(now) - step) > Self.scheduleClockTolerance { break }
                now = later
            }
            guard !Task.isCancelled, let self else { return }
            await self.scheduleBoundaryReached(revision: revision, lease: lease)
        }
    }

    /// A UTC window boundary passed (or the clock moved): re-read Core's decision. Nothing else
    /// about the policy changed, so Core is not re-set. The task stays the stored handle while
    /// it awaits Core, so an edit or lock cancels it, and its result is dropped unless both
    /// the revision and the lease are still the ones it started with.
    func scheduleBoundaryReached(revision: UInt64, lease: SessionLease) async {
        guard policyCurrent(revision, lease) else { return }
        do {
            let block = try await SessionLease.$performing.withValue(lease) { try await client.transferPolicyBlock() }
            guard policyCurrent(revision, lease) else { return }
            // An open decision always wakes the queue: a row may have recorded its policy pause
            // only after an earlier wake-up scanned it. A still-blocked, unchanged decision does not.
            publishPolicyBlock(block, notify: block == nil || block != policyBlock, revision: revision, lease: lease)
        } catch {
            guard policyCurrent(revision, lease), error as? SsyncClientError != .locked else { return }
            report(error)
            armScheduleRefresh(revision: revision, lease: lease) // The next boundary tries again.
        }
    }
    private func untrack(_ secret: SecretBytes) { transientSecrets[ObjectIdentifier(secret)] = nil }

    private func enroll(lease: SessionLease) async {
        guard lease.isValid, preferences.biometricEnabled, let enrollment else { return }
        let revision = enrollment.consentRevision
        do {
            let key = try await SessionLease.$performing.withValue(lease) { try await client.exportSessionKey() }
            defer { key.wipe(); untrack(key) }
            guard lease.isValid, revision == enrollment.consentRevision, preferences.biometricEnabled else { return }
            track(key)
            try await enrollment.save(key, lease: lease, revision: revision, preferences: preferences)
            if lease.isValid, revision == enrollment.consentRevision { sessionRevocationStatus = .idle }
        } catch { if lease.isValid, revision == enrollment.consentRevision { report(error) } }
    }

    public func rememberSession(_ enabled: Bool) {
        preferences.biometricEnabled = enabled
        if !enabled { lockAndRequirePassword(); return }
        guard let lease = gate.lease else { return }
        Task { await enroll(lease: lease); if lease.isValid { await refreshSessionAvailability() } }
    }

    public func unlockWithBiometrics(reason: String = "Unlock your sSync vault") async -> Bool {
        guard canUnlockWithBiometrics, lifecycleAllowsOpen(), biometricRead == nil, let enrollment else { return false }
        let gen = lockGeneration, revision = enrollment.consentRevision
        let read = Task { try await enrollment.store.load(reason: reason) }
        biometricRead = read
        defer { if gen == lockGeneration { biometricRead = nil } }
        do {
            guard let key = try await withTaskCancellationHandler(operation: { try await read.value }, onCancel: { read.cancel() }) else { return false }
            defer { key.wipe(); untrack(key) }
            guard gen == lockGeneration, revision == enrollment.consentRevision, canUnlockWithBiometrics else { return false }
            track(key)
            return await authenticate(remember: false) { [client] in try await client.unlockWithSessionKey(key: key); return nil }
        } catch { if gen == lockGeneration { report(error) }; return false }
    }

    private func wipe() {
        (client as? RealVaultClient)?.revokeStaging()
        gate.close(); policyRevision &+= 1; scheduleRefresh?.cancel(); scheduleRefresh = nil
        biometricRead?.cancel(); biometricRead = nil; opening?.cancel(); setState(.locked)
        endpointUpdate = nil // Retired completion cannot change a successor's state.
        wipeSecrets(); serverStats = nil; lastSync = nil; lastSyncAtMs = nil; isOffline = false; isBusy = false
        resetMaintenanceState()
        errorMessages.removeAll(); infoMessage = nil
        // A later lifecycle wipe must not hide an unresolved durable-revocation failure.
        if enrollment?.revocationFailed == true { showError(Self.revocationWarning) }
        wipeObservers = wipeObservers.filter { $0.value() }; onLockWipe?()
    }

    private func lockClient(afterWipe: Bool) async throws {
        if let real = client as? RealVaultClient { try await real.lock(stagingAlreadyRevoked: afterWipe) }
        else { try await client.lock() }
    }

    private func confirmClose(generation: UInt64, afterWipe: Bool = false, reportFailure: Bool = true) async -> Bool {
        do {
            try await lockClient(afterWipe: afterWipe)
            let result = try await client.confirmedState()
            guard result != .unlocked else { throw SsyncClientError.locked }
            if generation == lockGeneration { closeUnconfirmed = false; if !eraseIncomplete { setState(result) } }
            return true
        } catch {
            if generation == lockGeneration {
                closeUnconfirmed = true; setState(.locked)
                if reportFailure { showError("Could not confirm vault lock. Access is blocked until lock succeeds.") }
            }
            return false
        }
    }

    private func startCleanup() {
        let prior = cleanupTask
        cleanupRevision += 1
        let revision = cleanupRevision
        cleanupStatus = .pending
        cleanupTask = Task {
            _ = await prior?.value
            let clean = await joinCleanup()
            if revision == cleanupRevision {
                cleanupStatus = clean ? .confirmed : .failed
                hasUnsupportedMetadata = (client as? RealVaultClient)?.hasUnsupportedMetadata ?? false
                errorMessages.removeAll { $0 == Self.cleanupWarning || $0 == Self.cleanupUnsupportedMetadataWarning }
                if !clean && !eraseIncomplete { showError(hasUnsupportedMetadata ? Self.cleanupUnsupportedMetadataWarning : Self.cleanupWarning) }
                cleanupTask = nil
            }
            return clean
        }
    }
    public func awaitPendingCleanup() async -> Bool {
        await cleanupTask?.value ?? (cleanupStatus != .failed)
    }
    public func retryPendingCleanup() async -> Bool {
        if cleanupStatus == .pending, await awaitPendingCleanup() { return true }
        if cleanupStatus == .failed { startCleanup() }
        return await awaitPendingCleanup()
    }

    public func lock() {
        guard !isResetting else { return }
        let prior = closing, auth = opening, retiring = gate.lease
        wipe(); opening = nil
        startCleanup()
        let gen = lockGeneration
        closing = SessionLease.$performing.withValue(nil) { Task {
            await prior?.value
            try? await client.setCheckpointTrust(false)
            if let auth {
                // Interrupt native work now, then fence an older open that may finish after it.
                try? await lockClient(afterWipe: true); _ = await auth.value
            }
            _ = await confirmClose(generation: gen, afterWipe: true)
            await retiring?.drainNative()
            if gen == lockGeneration { closing = nil }
        } }
    }

    /// Joins the accepted close/reset and any Keychain revocation requested alongside it.
    public func waitForClose() async { await closing?.value; await revoking?.value }

    @discardableResult private func revokeSession() -> Task<RevocationOutcome, Never>? {
        requiresPassword = true; hasSavedSession = false
        guard let enrollment else { sessionRevocationStatus = .confirmed; return nil }
        sessionRevocationStatus = .pending
        let task = enrollment.revoke(), revision = enrollment.consentRevision
        revoking = Task {
            let outcome = await task.value
            guard revision == enrollment.consentRevision else { return }
            errorMessages.removeAll { $0 == Self.revocationWarning }
            sessionRevocationStatus = outcome.deniesUnlock ? .confirmed : .failed
            if !outcome.deniesUnlock { showError(Self.revocationWarning) }
            revoking = nil
        }
        return task
    }
    public func lockAndRequirePassword() {
        guard !isResetting else { return } // Reset already owns a joined revocation.
        lock(); revokeSession()
    }
    public func wipeSecrets() {
        for secret in transientSecrets.values { secret.wipe() }; transientSecrets.removeAll()
        acknowledgeRecoveryKey(); cancelPasswordChange()
    }
    public func acknowledgeRecoveryKey() { recoverySecret?.wipe(); recoverySecret = nil }
    public func refreshSessionAvailability() async {
        guard let enrollment, preferences.biometricEnabled, !requiresPassword else { hasSavedSession = false; return }
        let gen = lockGeneration, revision = enrollment.consentRevision
        let usable = await enrollment.availability()
        if gen == lockGeneration, revision == enrollment.consentRevision { hasSavedSession = usable }
    }
    public var canUnlockWithBiometrics: Bool {
        !closeUnconfirmed && !eraseIncomplete && !preferences.pendingErase && !isResetting && preferences.biometricEnabled && !requiresPassword && hasSavedSession
    }

    public func changePassword(auth: PasswordChangeAuth, newPassword: String) async -> Bool {
        let (credential, recovery) = auth.secretCredential
        return await changePassword(credential: credential, recovery: recovery, newPassword: .utf8(newPassword))
    }

    /// Takes ownership of both buffers. Cancellation retires local work, not a remote commit.
    public func changePassword(credential: SecretBytes, recovery: Bool, newPassword: SecretBytes) async -> Bool {
        defer { credential.wipe(); newPassword.wipe() }
        guard !isBusy, let lease = gate.lease else { return false }
        let id = UUID(); changeID = id
        changeSecrets = [credential, newPassword]; isBusy = true; passwordChangeSecretCount = 2
        let task = Task { try await lease.call {
            try Task.checkCancellation()
            try await client.changePassword(credential: credential, recovery: recovery, newPassword: newPassword)
        } }
        changing = task
        defer { if changeID == id { cancelPasswordChange() } }
        do {
            try await withTaskCancellationHandler {
                try await task.value
            } onCancel: {
                task.cancel(); credential.wipe(); newPassword.wipe()
            }
            guard !Task.isCancelled, changeID == id, lease.isValid else { return false }
            credential.wipe(); newPassword.wipe(); passwordChangeSecretCount = 0
            showInfo("Password changed."); await syncNow(); return changeID == id && lease.isValid
        } catch { if !Task.isCancelled, changeID == id, lease.isValid { report(error) }; return false }
    }
    public func cancelPasswordChange() {
        guard changeID != nil else { return }
        changeID = nil; changing?.cancel(); changing = nil
        changeSecrets.forEach { $0.wipe() }; changeSecrets.removeAll()
        isBusy = false; passwordChangeSecretCount = 0
    }

    public func rotateRecoveryKey(auth: PasswordChangeAuth) async -> Bool {
        let (credential, recovery) = auth.secretCredential
        return await rotateRecoveryKey(credential: credential, recovery: recovery)
    }

    /// Rotates the recovery key and publishes the new one-time secret to `recoverySecret` (`pendingRecoveryKey`).
    public func rotateRecoveryKey(credential: SecretBytes, recovery: Bool) async -> Bool {
        defer { credential.wipe() }
        guard !isBusy, !isReadOnlySession, let lease = gate.lease else { return false }
        let id = UUID(); changeID = id
        changeSecrets = [credential]; isBusy = true; passwordChangeSecretCount = 1
        let task = Task<SecretBytes, Error> { try await lease.call {
            try Task.checkCancellation()
            return try await client.rotateRecoveryKey(credential: credential, recovery: recovery)
        } }
        defer { if changeID == id { cancelPasswordChange() } }
        do {
            let newSecret = try await withTaskCancellationHandler {
                try await task.value
            } onCancel: {
                task.cancel(); credential.wipe()
            }
            guard !Task.isCancelled, changeID == id, lease.isValid else {
                newSecret.wipe()
                return false
            }
            credential.wipe(); passwordChangeSecretCount = 0
            recoverySecret?.wipe()
            recoverySecret = newSecret
            await syncNow()
            return changeID == id && lease.isValid
        } catch {
            if !Task.isCancelled, changeID == id, lease.isValid { report(error) }
            return false
        }
    }

    public func updateConnection(url: String, token: String, deviceName: String) async -> Bool {
        guard let lease = gate.lease, !isBusy, endpointUpdate == nil, !Task.isCancelled else { return false }
        let address: String
        do { address = try ServerAddress.normalize(url) } catch { report(error); return false }
        isBusy = true
        resetMaintenanceState() // Prior-endpoint features/role/journal state must not survive.
        let task = Task {
            let result: Result<Void, Error>
            do {
                try await lease.call { try await client.updateConnection(url: address, token: token, deviceName: deviceName) }
                result = .success(())
            } catch { result = .failure(error) }
            guard lease.isValid else { return false } // wipe() already retired this task.
            endpointUpdate = nil; isBusy = false
            switch result {
            case .success:
                endpointRevision += 1; isOffline = false; serverStats = nil; lastSync = nil
                resetMaintenanceState()
                onIndexMayHaveChanged?()
                await refreshLastSyncAt()
                await refreshMaintenance()
                return true
            case .failure(let error):
                report(error)
                // The attempted endpoint did not replace the active connection, but
                // maintenance state was cleared before the attempt; repopulate it.
                await refreshMaintenance()
                return false
            }
        }
        endpointUpdate = task
        return await BlockingIO.waitForResult(of: task)
    }

    public func resetVault() async {
        if isResetting { await waitForClose(); return }
        let prior = closing, auth = opening, retiring = gate.lease
        isResetting = true; wipe(); abandonPairing(); opening = nil
        // This task belongs to the coordinator, not the confirmation sheet/caller. Later
        // lifecycle locks coalesce into it and cannot skip the destructive command.
        let task = SessionLease.$performing.withValue(nil) { Task {
            defer { isResetting = false; closing = nil }
            let alreadyAccepted = eraseIncomplete || preferences.pendingErase
            let accepted = (try? await BlockingIO.marks.run(evenIfCancelled: true, { [preferences] in preferences.persistPendingErase(true) })) == true
            var confirmedKeyAbsent = enrollment == nil
            erasePendingKeyDeletion = !confirmedKeyAbsent
            if alreadyAccepted || accepted { eraseIncomplete = true }
            let revoke = accepted ? revokeSession() : nil
            startCleanup()
            await prior?.value
            try? await client.setCheckpointTrust(false)
            try? await lockClient(afterWipe: true); _ = await auth?.value; await retiring?.drainNative()
            guard accepted else {
                let locked = await confirmClose(generation: lockGeneration, afterWipe: true, reportFailure: false)
                if alreadyAccepted || preferences.pendingErase { markEraseIncomplete(); return }
                showError(locked ? "Could not record Forget Local Vault; vault is locked." : "Could not record Forget Local Vault and could not confirm vault lock.")
                return
            }
            do {
                let erased: Bool
                do {
                    if let real = client as? RealVaultClient { try await real.reset(stagingAlreadyRevoked: true) }
                    else { try await client.reset() }
                    guard try await client.confirmedState() == .notConfigured else { throw SsyncClientError.io }
                    if let real = client as? RealVaultClient { try await real.verifyErase() }
                    erased = true
                } catch { erased = false }
                let keyAbsent = await revoke?.value.keyAbsent ?? true // No store configured: no saved key.
                confirmedKeyAbsent = keyAbsent
                await revoking?.value
                erasePendingKeyDeletion = !confirmedKeyAbsent
                guard await awaitPendingCleanup(), erased, keyAbsent else { throw SsyncClientError.io }
                guard try await BlockingIO.marks.run(evenIfCancelled: true, { [preferences] in preferences.persistPendingErase(false) }) else { throw SsyncClientError.io }
                closeUnconfirmed = false; eraseIncomplete = false; hasUnsupportedMetadata = false; erasePendingKeyDeletion = false; setState(.notConfigured)
            } catch {
                markEraseIncomplete()
            }
        }
        }
        closing = task; await task.value
    }

    private func markEraseIncomplete() {
        // A pending erase discovered during authentication has no deletion receipt yet.
        if !eraseIncomplete { erasePendingKeyDeletion = enrollment != nil }
        eraseIncomplete = true; closeUnconfirmed = true; setState(.locked)
        hasUnsupportedMetadata = (client as? RealVaultClient)?.hasUnsupportedMetadata ?? false
        errorMessages.removeAll { $0 == Self.unsupportedMetadataWarning || $0 == Self.eraseKeyThenReinstallWarning || $0 == Self.eraseKeyOnlyWarning ||
            $0 == Self.cleanupUnsupportedMetadataWarning || $0 == Self.incompleteEraseWarning }
        if canEscalateUnsupportedMetadataToReinstall { showError(Self.unsupportedMetadataWarning) }
        else if hasUnsupportedMetadata { showError(Self.eraseKeyThenReinstallWarning) }
        else if erasePendingKeyDeletion { showError(Self.eraseKeyOnlyWarning) }
        else { showError(Self.incompleteEraseWarning) }
    }

    private func networkFailure(_ error: Error) {
        if case SsyncClientError.network = error { isOffline = true } else { isOffline = false }
    }
    public func syncNow() async {
        guard let lease = gate.lease, endpointUpdate == nil else { return }
        // Even a later-page error can follow a committed index update.
        defer { if lease.isValid { onIndexMayHaveChanged?() } }
        reachabilitySeq += 1; syncSeq += 1
        let reach = reachabilitySeq, request = syncSeq, endpoint = endpointRevision
        do {
            let result = try await lease.call { try await client.syncNow() }
            guard lease.isValid, endpointUpdate == nil, endpoint == endpointRevision else { return }
            if result.changed { gate.invalidateContent() }
            if request == syncSeq { lastSync = result }; if reach == reachabilitySeq { isOffline = false }
            await refreshLastSyncAt()
        } catch {
            if lease.isValid { gate.invalidateContent() }
            guard lease.isValid, endpointUpdate == nil, endpoint == endpointRevision, request == syncSeq else { return }
            if reach == reachabilitySeq { networkFailure(error) }; report(error)
        }
    }
    private func refreshLastSyncAt() async {
        guard let lease = gate.lease else { return }
        if let at = try? await lease.call({ try await client.lastSyncAtMs() }), lease.isValid { lastSyncAtMs = at }
    }

    // MARK: Connected devices

    public func refreshDevices() async {
        guard let fence = maintenanceFence() else { return }
        if let list = await manageDevices(fence, { [client] in try await client.listDevices() }) { devices = list }
    }
    public func revokeDevice(_ device: VaultDevice) async {
        guard device.canRevoke, let fence = maintenanceFence() else { return }
        guard await manageDevices(fence, { [client] in try await client.revokeDevice(deviceId: device.id) }) != nil else { return }
        devices?.removeAll { $0.id == device.id }
        await refreshDevices()
    }
    public func createDevicePairing(nameHint: String?, role: String, ttlSeconds: UInt32 = 300) async -> VaultPairingCode? {
        guard let fence = maintenanceFence() else { return nil }
        return await manageDevices(fence) { [client] in
            try await client.createDevicePairing(nameHint: nameHint, role: role, ttlSeconds: ttlSeconds)
        }
    }
    private func manageDevices<T: Sendable>(_ fence: MaintenanceFence, _ operation: @escaping @MainActor () async throws -> T) async -> T? {
        do {
            let value = try await fence.lease.call { try await operation() }
            guard isCurrent(fence) else { return nil }
            devicesError = nil
            return value
        } catch {
            guard isCurrent(fence) else { return nil }
            if error as? SsyncClientError == .readOnly { markReadOnlySession() }
            devicesError = SsyncClientError.safeMessage(error)
            return nil
        }
    }

    public func refreshServerStats() async {
        guard let lease = gate.lease, endpointUpdate == nil else { return }
        reachabilitySeq += 1; statsSeq += 1
        let reach = reachabilitySeq, request = statsSeq, endpoint = endpointRevision
        do {
            let stats = try await lease.call { try await client.serverStats() }
            guard lease.isValid, endpointUpdate == nil, endpoint == endpointRevision, request == statsSeq else { return }; serverStats = stats
            if reach == reachabilitySeq { isOffline = false }
        } catch {
            guard lease.isValid, endpointUpdate == nil, endpoint == endpointRevision, request == statsSeq else { return }
            serverStats = nil; if reach == reachabilitySeq { networkFailure(error) }; report(error)
        }
    }
    // MARK: Phase 2 maintenance

    private func resetMaintenanceState() {
        maintenanceRevision += 1
        sweepToken?.cancel(); sweepToken = nil
        isReadOnlySession = false; checkpointTrust = false; maintenanceFeatures = nil; policyBlock = nil
        checkpointOutcome = nil; checkpointNoticeKey = nil; checkpointBusy = false
        gcPreview = nil; gcInspection = nil; gcBusy = false
        managedPending = []; managedPreview = nil; managedUnsupported = false
        sweepOutcome = nil; isSweeping = false; maintenanceError = nil
        devices = nil; devicesError = nil
    }

    /// A `403 forbidden` was observed for this session's bearer. No-op without a live session.
    public func markReadOnlySession() {
        guard gate.lease != nil else { return }
        isReadOnlySession = true
    }
    public func clearMaintenanceError() { maintenanceError = nil }

    private struct MaintenanceFence {
        let lease: SessionLease, endpoint: UInt64, revision: UInt64
    }
    private func maintenanceFence() -> MaintenanceFence? {
        guard let lease = gate.lease, endpointUpdate == nil else { return nil }
        return MaintenanceFence(lease: lease, endpoint: endpointRevision, revision: maintenanceRevision)
    }
    private func isCurrent(_ fence: MaintenanceFence) -> Bool {
        fence.lease.isValid && gate.lease === fence.lease && endpointUpdate == nil
            && fence.endpoint == endpointRevision && fence.revision == maintenanceRevision
    }
    /// Runs one maintenance call; returns nil (and applies nothing) if the session moved on.
    private func maintain<T: Sendable>(_ fence: MaintenanceFence, surface: Bool = true,
                                       _ operation: @escaping @MainActor () async throws -> T) async -> T? {
        do {
            let value = try await fence.lease.call { try await operation() }
            return isCurrent(fence) ? value : nil
        } catch {
            guard isCurrent(fence) else { return nil }
            if error as? SsyncClientError == .readOnly { markReadOnlySession() }
            if surface { maintenanceError = SsyncClientError.safeMessage(error) }
            return nil
        }
    }

    /// Non-fatal: a v1 server leaves `maintenanceFeatures == nil` and never marks offline.
    public func refreshMaintenance() async {
        guard let fence = maintenanceFence() else { return }
        let client = client
        if let features = await maintain(fence, surface: false, { try await client.storageFeatures() }) { maintenanceFeatures = features }
        guard isCurrent(fence) else { return }
        if let trust = await maintain(fence, surface: false, { try await client.checkpointTrust() }) { checkpointTrust = trust }
        guard isCurrent(fence) else { return }
        if let pending = await maintain(fence, surface: false, { try await client.managedSweepPending() }) { managedPending = pending }
    }

    public func setSessionCheckpointTrust(_ allow: Bool) async {
        guard let fence = maintenanceFence() else { return }
        let client = client
        guard await maintain(fence, { try await client.setCheckpointTrust(allow) }) != nil else { return }
        if let trust = await maintain(fence, { try await client.checkpointTrust() }) { checkpointTrust = trust }
    }

    public func publishCheckpoint() async {
        guard !checkpointBusy, !isReadOnlySession, let fence = maintenanceFence() else { return }
        checkpointBusy = true; maintenanceError = nil
        defer { if isCurrent(fence) { checkpointBusy = false } }
        let client = client
        guard let outcome = await maintain(fence, { try await client.publishCheckpoint() }) else { return }
        checkpointOutcome = outcome; checkpointNoticeKey = Self.noticeKey(outcome)
    }

    static func noticeKey(_ outcome: VaultPublishOutcome) -> String {
        let suffix = switch outcome {
        case .unsupported: "unsupported"
        case .empty: "empty"
        case .notCurrent: "notCurrent"
        case .unverified: "unverified"
        case .diverged: "diverged"
        case .tooLarge: "tooLarge"
        case .published: "published"
        case .superseded: "superseded"
        case .unresolved: "unresolved"
        }
        return "maintenance.checkpoint." + suffix
    }

    public func loadGcLivePreview() async {
        guard !gcBusy, let fence = maintenanceFence() else { return }
        gcBusy = true
        defer { if isCurrent(fence) { gcBusy = false } }
        let client = client
        if let preview = await maintain(fence, { try await client.gcLivePreview() }) { gcPreview = preview }
    }

    /// The confirmed, plan-only GC declaration. Never sweeps.
    public func declareGcPlan() async {
        guard !gcBusy, !isReadOnlySession, let fence = maintenanceFence() else { return }
        gcBusy = true; maintenanceError = nil
        defer { if isCurrent(fence) { gcBusy = false } }
        let client = client
        if let inspection = await maintain(fence, { try await client.gcDeclare() }) { gcInspection = inspection }
    }

    public func refreshManagedSweepPending() async {
        guard let fence = maintenanceFence() else { return }
        let client = client
        if let pending = await maintain(fence, { try await client.managedSweepPending() }) { managedPending = pending }
    }

    /// Look-only sealed preview: reclaims nothing.
    public func previewManagedSweep() async {
        guard !isSweeping, let fence = maintenanceFence() else { return }
        maintenanceError = nil
        let client = client
        guard let preview = await maintain(fence, { try await client.managedSweepPreview() }) else { return }
        switch preview {
        case .unsupported: managedUnsupported = true; managedPreview = nil
        case .done(let manifest): managedUnsupported = false; managedPreview = manifest
        }
    }

    /// The separate, explicitly confirmed reclaim of one sealed manifest. Single-flight.
    public func confirmManagedSweep(manifest: String) async {
        guard !isSweeping else { return }
        isSweeping = true // Before the first suspension: a double tap can never send twice.
        guard !isReadOnlySession, let fence = maintenanceFence() else { isSweeping = false; return }
        let token = VaultCancellationToken(); sweepToken = token; maintenanceError = nil
        defer { if isCurrent(fence) { isSweeping = false; if sweepToken === token { sweepToken = nil } } }
        let client = client
        let outcome = await maintain(fence) { try await client.managedSweepConfirm(manifest: manifest, cancel: token) }
        // Lost or uncertain replies keep the journaled request; always reload the pending list.
        if let pending = await maintain(fence, surface: false, { try await client.managedSweepPending() }) { managedPending = pending }
        guard let outcome, isCurrent(fence) else { return }
        sweepOutcome = outcome
        if managedPreview?.manifest == manifest { managedPreview = nil }
    }

    /// Local-only: forgets a journaled sweep identity and sends nothing.
    public func cancelManagedSweep(manifest: String) async {
        guard !isSweeping, let fence = maintenanceFence() else { return }
        let client = client
        guard await maintain(fence, { try await client.managedSweepCancel(manifest: manifest) }) != nil else { return }
        managedPending.removeAll { $0.manifest == manifest }
    }

    public func applyTransferLimits() async {
        guard let lease = gate.lease else { return }
        do { try await limits.apply(client, preferences, lease: lease) }
        catch { if lease.isValid { report(error) } }
    }
}

public struct LaunchRecoveryState: Sendable, Equatable {
    public var pendingErase: Bool
    public var verifiedObstruction: Bool
    public var pendingKeyDeletion: Bool
    public var eraseRecordFailed: Bool

    public init(pendingErase: Bool, verifiedObstruction: Bool, pendingKeyDeletion: Bool, eraseRecordFailed: Bool = false) {
        self.pendingErase = pendingErase; self.verifiedObstruction = verifiedObstruction
        self.pendingKeyDeletion = pendingKeyDeletion; self.eraseRecordFailed = eraseRecordFailed
    }

    public mutating func confirmForget(record: () async -> Bool) async -> Bool {
        if await record() { eraseRecordFailed = false; return true }
        eraseRecordFailed = true
        return false
    }
}

extension AppPreferences {
    /// Record confirmed launch-screen Forget intent before attempting to reopen storage.
    public func requestLaunchErase() async -> Bool {
        (try? await BlockingIO.marks.run { self.persistPendingErase(true) }) == true
    }
}
