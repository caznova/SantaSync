// Composition root for the SsyncIOS app.
//
// Live mode wires the REAL compiled Rust `SsyncIOSFFI` (via `RealVaultClient`) to the standard
// on-disk container layout. Hosted integration tests own their own isolated containers.
import Foundation
#if DEBUG
import Photos
#endif
import SsyncIOSCore
import UIKit

@MainActor
final class AppContainer {
    #if DEBUG
    static let demoPassword = "ssync-demo-pass-1234"
    #endif
    let privacy = WindowPrivacyCoordinator()

    let paths: VaultStoragePaths
    let preferences: AppPreferences
    let sessionStore: (any SessionKeyStore)?
    let client: any VaultClient
    let instanceID: String
    var onReplaceContainer: ((AppContainer) -> Void)?
    let vault: VaultViewModel
    let browser: VaultBrowserViewModel
    let transfers: TransferManager
    let mediaLoader: InMemoryMediaLoader
    let shareExporter: TransientShareExporter
    let autoLock: AutoLockController
    let preview = PreviewSession()
    let imports = ImportSession()
    var recoveryCopyChangeCount: Int?
    static let didWipe = Notification.Name("SsyncVaultDidWipe")
    private var clockObservers: [any NSObjectProtocol] = []

    init(
        client: any VaultClient,
        preferences: AppPreferences,
        sessionStore: (any SessionKeyStore)?,
        paths: VaultStoragePaths,
        instanceID: String = VaultInstanceSlot.defaultID
    ) {
        self.client = client
        self.preferences = preferences
        self.sessionStore = sessionStore
        self.paths = paths
        self.instanceID = instanceID
        vault = VaultViewModel(client: client, preferences: preferences, sessionStore: sessionStore)
        browser = VaultBrowserViewModel(vault: vault)
        transfers = TransferManager(vault: vault, protectedPaths: [paths.dataDir, paths.cacheDir, paths.shareStagingDir], storagePaths: paths)
        mediaLoader = InMemoryMediaLoader(vault: vault)
        shareExporter = TransientShareExporter(paths: paths, vault: vault)
        autoLock = AutoLockController(
            lockOnBackground: preferences.lockOnBackground,
            idleTimeout: IdleTimeout(secondsFromPreferences: preferences.autoLockSeconds)
        )
        vault.lifecycleAllowsOpen = { [weak autoLock] in autoLock?.allowsOpen == true }
        vault.onOpen = { [weak autoLock] in autoLock?.isArmed = true; autoLock?.isVaultLocked = false }
        // Phase 3: Core forgets policy/connectivity on lock; the open session gets the host's
        // current interface class before any transfer worker starts, and every later change
        // lets policy-paused transfers try admission again.
        let openAutoLock = vault.onOpen
        vault.onOpen = { [weak vault, weak browser, weak transfers] in
            openAutoLock?()
            Task { @MainActor [vault, browser, transfers] in
                guard let vault else { return }
                if let network = browser?.networkClass { await vault.reportNetworkClass(network) }
                await transfers?.restoreDurableUploads()
            }
        }
        vault.onAdmissionChanged = { [weak transfers] in transfers?.resumePolicyBlocked() }
        // The boundary wait is computed from the wall clock. When the user or the network sets
        // the clock, or the day changes, re-read the schedule instead of waiting out a stale delay.
        for name in [Notification.Name.NSSystemClockDidChange, UIApplication.significantTimeChangeNotification] {
            clockObservers.append(NotificationCenter.default.addObserver(forName: name, object: nil, queue: .main) { [weak vault] _ in
                Task { @MainActor [weak vault] in await vault?.reconcileTransferSchedule() }
            })
        }
        autoLock.onProtectedDataAvailable = { [weak self] in
            Task { @MainActor [weak self] in _ = await self?.vault.retryPendingCleanup() }
        }
        autoLock.onLock = { [weak self] _ in self?.vault.lock() }
        vault.onLockWipe = { [weak self] in
            guard let self else { return }
            privacy.wipe()
            preview.clear()
            imports.clear()
            finishRecovery()
            autoLock.isArmed = false
            NotificationCenter.default.post(name: Self.didWipe, object: self)
        }
        // TransferManager(vault:) registers its export-cleanup receipt with the same barrier.
        vault.registerCleanupParticipant(id: "share-staging") { [shareExporter] in await shareExporter.awaitCleanupReceipt() }
        transfers.onIndexMayHaveChanged = { [weak browser] in browser?.invalidateThumbnailsForIndexMutation() }
        vault.onIndexMayHaveChanged = transfers.onIndexMayHaveChanged
        autoLock.onSceneStateChange = { [weak self] state in
            guard let self else { return }
            privacy.sceneChanged(state)
            // Back in the foreground: time passed without this process observing it.
            if state == .active { Task { @MainActor [weak self] in await self?.vault.reconcileTransferSchedule() } }
            // A submitted authentication has a model-owned task. Cancelling the view's
            // waiter alone would let a late response open the vault after foregrounding.
            if state == .background, !autoLock.lockOnBackground, vault.screen != .unlocked,
               vault.isBusy, !vault.isResetting { vault.lock() }
        }
        autoLock.start()
    }

    func rememberSession(_ enabled: Bool) {
        vault.rememberSession(enabled)
        guard !enabled, sessionStore != nil else { return }
        let activeID = instanceID
        let otherSlotIDs = preferences.vaultInstances.map(\.id).filter { $0 != activeID }
        guard !otherSlotIDs.isEmpty else { return }
        let otherStores = otherSlotIDs.map { Self.makeSessionStore(for: $0, preferences: preferences) }
        Task.detached {
            for store in otherStores {
                _ = store.eraseAndMarkLocked()
            }
        }
    }

    /// True when running inside the XCTest harness (integration tests own the container).
    static var isTestHosted: Bool {
        ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] != nil
    }

    static func shouldShield(active: Bool) -> Bool {
        #if DEBUG
        if ProcessInfo.processInfo.arguments.contains("-uiTestPrivacyShield") { return true }
        #endif
        return !active
    }

    #if DEBUG
    /// Pre-seed the Search query to avoid slow character-by-character typing in tests.
    static var uiTestSearchQuery: String? {
        let args = ProcessInfo.processInfo.arguments
        guard let i = args.firstIndex(of: "-uiTestSearchQuery"), args.indices.contains(i + 1) else { return nil }
        return args[i + 1]
    }
    #endif

    /// One process-level container. Even if multiple scenes ever appear, they share this single
    /// vault session so lock/unlock and transfers stay consistent (spec §3.4 / §10).
    private static var inFlight: Task<AppContainer, Error>?
    static func sharedLaunchContainer() async throws -> AppContainer {
        if let inFlight { return try await inFlight.value }
        // The constructing task alone retires its failed slot, before waking waiters.
        let task = Task {
            do { return try await makeLaunchContainer() }
            catch { inFlight = nil; throw error }
        }
        inFlight = task
        return try await task.value
    }

    static func makeLaunchContainer() async throws -> AppContainer {
        #if DEBUG
        let args = ProcessInfo.processInfo.arguments
        let maintenance = args.contains("-uiTestMaintenance"), readOnly = args.contains("-uiTestReadOnly")
        if args.contains("-uiTestDemo") || maintenance || readOnly {
            var state = VaultScreenDemoState.unlocked
            if let index = args.firstIndex(of: "-demoState"), args.indices.contains(index + 1) {
                state = VaultScreenDemoState(rawValue: args[index + 1]) ?? .unlocked
            }
            if args.contains("-uiTestCleanupPhotos") || args.contains("-uiTestSeedPhotos") {
                try await PhotoKitTest.prepare(seed: args.contains("-uiTestSeedPhotos"))
            }
            return try await demo(state, maintenance: maintenance, readOnly: readOnly)
        }
        if isTestHosted {
            // Never touch on-disk vault storage while the test harness owns the app container.
            return try await demo(.unlocked)
        }
        #endif
        return try await live()
    }

    #if DEBUG
    enum VaultScreenDemoState: String {
        case setup, locked, unlocked
    }
    #endif

    struct LaunchFailure: Error {
        let state: LaunchRecoveryState
    }

    static func sessionAccount(for slotID: String) -> String {
        slotID == VaultInstanceSlot.defaultID ? "session-key" : "session-key.\(slotID)"
    }

    static func makeSessionStore(for slotID: String, preferences: AppPreferences) -> KeychainSessionStore {
        let account = sessionAccount(for: slotID)
        return KeychainSessionStore(
            backend: SecKeychainBackend(account: account),
            marks: PreferencesMarkStore(preferences: preferences),
            account: account
        )
    }

    /// Process-wide cache of opened native vault handles keyed by slotID.
    /// Rust `OwnedDirectory` holds an exclusive directory `flock` per open `Vault` handle, so
    /// reusing one handle per slot avoids `EWOULDBLOCK` when switching back to an earlier vault.
    private static var liveClients: [String: (paths: VaultStoragePaths, client: RealVaultClient)] = [:]

    private static func acquireLiveClient(for slotID: String) async throws -> (paths: VaultStoragePaths, client: RealVaultClient) {
        if let cached = liveClients[slotID] {
            if await cached.client.state() == .unlocked {
                try? await cached.client.lock()
            }
            return cached
        }
        let paths = try await VaultStoragePaths.prepareInstance(slotID)
        let client = try await RealVaultClient.open(paths: paths)
        liveClients[slotID] = (paths, client)
        return (paths, client)
    }

    private static func evictLiveClient(for slotID: String) {
        liveClients.removeValue(forKey: slotID)
    }

    func prepareForReplacement() {
        autoLock.stop()
        for observer in clockObservers {
            NotificationCenter.default.removeObserver(observer)
        }
        clockObservers.removeAll()
        privacy.detach()
    }

    static func live(instanceID explicitSlotID: String? = nil, existingPreferences: AppPreferences? = nil) async throws -> AppContainer {
        let preferences = existingPreferences ?? AppPreferences()
        if existingPreferences == nil {
            preferences.purgeUnexpectedKeys()  // SHOULD-8: enforce the allow-list at launch.
        }
        let slotID = explicitSlotID ?? preferences.activeInstanceId
        let sessionStore = makeSessionStore(for: slotID, preferences: preferences)
        var keyAbsent = false
        if preferences.pendingErase {
            // Don't wait for staging to become available to revoke the saved key. The
            // model repeats deletion and verifies *all* receipts before clearing intent.
            let receipt = await Task.detached { sessionStore.eraseAndMarkLocked() }.value
            keyAbsent = receipt.keyAbsent
        }
        do {
            let (paths, client) = try await acquireLiveClient(for: slotID)
            let container = AppContainer(
                client: client,
                preferences: preferences,
                sessionStore: sessionStore,
                paths: paths,
                instanceID: slotID
            )
            await container.vault.setup()
            return container
        } catch {
            let pending = preferences.pendingErase
            throw LaunchFailure(state: .init(pendingErase: pending, verifiedObstruction: VaultStoragePaths.isVerifiedLayoutObstruction(error),
                                             pendingKeyDeletion: pending ? !keyAbsent : true))
        }
    }

    // MARK: - Multi-Host Instance Switching & Password Auto-Routing

    func switchToInstance(_ targetSlotID: String) async {
        guard VaultInstanceSlot.isValidSlotID(targetSlotID),
              preferences.vaultInstances.contains(where: { $0.id == targetSlotID }) else { return }
        if targetSlotID == instanceID && vault.screen != .unlocked { return }
        if vault.screen == .unlocked {
            vault.lock()
            await vault.waitForClose()
            guard !vault.closeUnconfirmed else { return }
        }
        autoLock.stop()
        preferences.activeInstanceId = targetSlotID
        do {
            let next = try await Self.live(instanceID: targetSlotID, existingPreferences: preferences)
            prepareForReplacement()
            next.onReplaceContainer = onReplaceContainer
            Self.inFlight = Task { next }
            onReplaceContainer?(next)
        } catch {
            autoLock.start()
            vault.showError(VaultMessage.key(for: error))
        }
    }

    func beginAddHostInstance(alias: String? = nil) async {
        guard preferences.vaultInstances.count < VaultInstanceSlot.maxSlots else {
            vault.showError(SsyncClientError.invalidArgument.localizationKey)
            return
        }
        if vault.screen == .unlocked {
            vault.lock()
            await vault.waitForClose()
            guard !vault.closeUnconfirmed else { return }
        }
        let newSlot = preferences.createHostInstanceSlot(alias: alias)
        await switchToInstance(newSlot.id)
    }

    func cancelUnconfiguredHostInstance() async {
        guard vault.screen == .setup, preferences.vaultInstances.count > 1 else { return }
        let removedID = instanceID
        _ = Self.makeSessionStore(for: removedID, preferences: preferences).eraseAndMarkLocked()
        preferences.removeHostInstance(id: removedID)
        await switchToInstance(preferences.activeInstanceId)
        Self.evictLiveClient(for: removedID)
        await VaultStoragePaths.removeInstanceDirectories(removedID)
    }

    func forgetActiveHostInstance() async {
        let removedID = instanceID
        let hadMultiple = preferences.vaultInstances.count > 1
        await vault.resetVault()
        guard !vault.eraseIncomplete, vault.screen == .setup else { return }
        if hadMultiple {
            preferences.removeHostInstance(id: removedID)
            await switchToInstance(preferences.activeInstanceId)
            Self.evictLiveClient(for: removedID)
            await VaultStoragePaths.removeInstanceDirectories(removedID)
        }
    }

    func unlockAutoRouting(secret: String, useRecoveryKey: Bool, explicitSlotID: String? = nil) async -> Bool {
        // Detach from LockedView's cancellable `submission` task so wiping/replacing the current
        // container during cross-host routing cannot cancel the probe or unlock mid-flight.
        await Task { @MainActor in
            if let explicitSlotID, explicitSlotID != "auto", explicitSlotID != instanceID,
               preferences.vaultInstances.contains(where: { $0.id == explicitSlotID }) {
                await switchToInstance(explicitSlotID)
                if let replaced = try? await Self.inFlight?.value, replaced !== self {
                    return useRecoveryKey
                        ? await replaced.vault.unlockWithRecoveryKey(secret)
                        : await replaced.vault.unlockWithPassword(secret)
                }
            }

            let allowAuto = preferences.stealthLockScreen || explicitSlotID == nil || explicitSlotID == "auto"
            let canAutoProbe = allowAuto && preferences.vaultInstances.count > 1 && client is RealVaultClient

            let primaryOK = useRecoveryKey
                ? await vault.unlockWithRecoveryKey(secret, suppressWrongPasswordWipe: canAutoProbe)
                : await vault.unlockWithPassword(secret, suppressWrongPasswordWipe: canAutoProbe)
            if primaryOK { return true }

            guard canAutoProbe else {
                return false
            }
            // If primary failed with a non-wrongPassword error (e.g. rateLimited), it was already reported.
            if vault.currentError != nil {
                return false
            }

            var candidateError: SsyncClientError?
            let candidates = preferences.vaultInstances.map(\.id).filter { $0 != instanceID }
            for candID in candidates {
                do {
                    let (candPaths, candClient) = try await Self.acquireLiveClient(for: candID)
                    if await candClient.state() == .unlocked {
                        try? await candClient.lock()
                    }
                    guard await candClient.state() == .locked else { continue }
                    if useRecoveryKey {
                        try await candClient.unlockWithRecoveryKey(recoveryKey: secret)
                    } else {
                        try await candClient.unlockWithPassword(password: secret)
                    }
                    try? await candClient.lock()
                    vault.dismissError()
                    prepareForReplacement()
                    preferences.activeInstanceId = candID
                    let nextSessionStore = Self.makeSessionStore(for: candID, preferences: preferences)
                    let next = AppContainer(
                        client: candClient,
                        preferences: preferences,
                        sessionStore: nextSessionStore,
                        paths: candPaths,
                        instanceID: candID
                    )
                    next.onReplaceContainer = onReplaceContainer
                    await next.vault.setup()
                    let unlocked = useRecoveryKey
                        ? await next.vault.unlockWithRecoveryKey(secret)
                        : await next.vault.unlockWithPassword(secret)
                    Self.inFlight = Task { next }
                    onReplaceContainer?(next)
                    return unlocked
                } catch let typed as SsyncClientError {
                    switch typed {
                    case .wrongPassword, .notConfigured:
                        continue
                    case .rateLimited:
                        candidateError = typed
                    case .network:
                        if case .rateLimited? = candidateError { break }
                        candidateError = typed
                    default:
                        if candidateError == nil { candidateError = typed }
                    }
                    continue
                } catch {
                    continue
                }
            }

            // None of the configured vault instances matched the entered secret.
            vault.lock()
            vault.showError((candidateError ?? .wrongPassword).message)
            return false
        }.value
    }

    #if DEBUG
    static func demo(_ state: VaultScreenDemoState, maintenance: Bool = false, readOnly: Bool = false) async throws -> AppContainer {
        let suiteName = "io.acaz.ssync.uiTestDemo"
        // Every demo launch starts from a clean preference domain, except a UI test's deliberate
        // relaunch (`-uiTestKeepPreferences`) that must observe what the previous launch stored.
        let keepPreferences = ProcessInfo.processInfo.arguments.contains("-uiTestKeepPreferences")
        if !keepPreferences { UserDefaults.standard.removePersistentDomain(forName: suiteName) }
        // A UI test's damaged stored schedule, written the way an out-of-process corruption would be.
        if ProcessInfo.processInfo.arguments.contains("-uiTestCorruptSchedule") {
            UserDefaults(suiteName: suiteName)?.set("0-360,bad", forKey: "transferPolicyWindows")
        }
        let preferences = AppPreferences(suiteName: suiteName)
        preferences.purgeUnexpectedKeys() // The launch audit of the live path.
        preferences.autoLockSeconds = 0  // keep demo screens stable
        preferences.lockOnBackground = false
        preferences.pendingErase = ProcessInfo.processInfo.arguments.contains("-uiTestPendingErase")
        let client = FakeVaultClient(seedSamples: true)
        client.storageFeaturesResult = nil
        client.lastScrubMs = nil
        if maintenance || readOnly { seedMaintenance(client) }
        // Demo/test launches must never sweep live share staging or access the live Keychain.
        let support = try FileManager.default.url(for: .applicationSupportDirectory, in: .userDomainMask, appropriateFor: nil, create: true)
        var root = "UITestDemo"
        if isTestHosted, let run = ProcessInfo.processInfo.environment["SSYNC_ITEST_RUN"], UUID(uuidString: run) != nil {
            root = "ssync-itests-\(run)/UITestDemo"
        }
        let paths = try VaultStoragePaths(applicationSupport: support.appendingPathComponent(root),
                                          temporary: FileManager.default.temporaryDirectory.appendingPathComponent(root))
        let container = AppContainer(
            client: client, preferences: preferences,
            sessionStore: nil,
            paths: paths
        )
        if state != .setup {
            _ = try? await client.createVault(
                url: "https://demo.ssync.test", token: "demo-token", deviceName: "Demo", password: demoPassword
            )
            // Match a cold launch: setup must never adopt a pre-unlocked native handle.
            try await client.lock()
        } else {
            client.joinablePasswordValue = demoPassword
        }
        if readOnly {
            client.isReadOnlyToken = true
            let onOpen = container.vault.onOpen
            container.vault.onOpen = { [weak vault = container.vault] in
                onOpen?()
                vault?.markReadOnlySession()
            }
        }
        // Cold setup automatically attempts the pending erase. Fail only that first
        // cleanup receipt, so the user must explicitly retry on the incomplete route.
        if preferences.pendingErase {
            container.vault.registerCleanupParticipant(id: "interrupted-test-erase") { false }
        }
        await container.vault.setup()
        if preferences.pendingErase {
            container.vault.registerCleanupParticipant(id: "interrupted-test-erase") { true }
        }
        if state == .unlocked && !preferences.pendingErase {
            _ = await container.vault.unlockWithPassword(demoPassword)
        }
        return container
    }

    private static func seedMaintenance(_ client: FakeVaultClient) {
        let now = UInt64(Date.now.timeIntervalSince1970)
        func id(_ digit: Character) -> String { String(repeating: digit, count: 64) }
        let plan = String(id("a").prefix(32)), manifest = id("b")
        let entries = [VaultManagedSweepEntry(id: id("c"), generation: 2, state: "released", length: 2_000_000),
                       VaultManagedSweepEntry(id: id("d"), generation: 1, state: "released", length: 1_000_000)]
        client.storageFeaturesResult = .init(checkpoint: true, maxCheckpointBytes: 16 << 20, gc: .sweep)
        client.diskFreeBytes = 1 << 30; client.diskWarning = true
        client.lastScrubMs = Int64(now - 3600) * 1000; client.scrubCorruptCount = 2
        client.publishCheckpointResult = .published(seq: 42, etag: id("e"))
        client.gcLivePreviewResult = .init(liveIds: 12, cursor: 42)
        let status = VaultGcStatus(plan: plan, state: "report", head: 42, epoch: 1, markedIds: 12,
                                   sweepable: false, reason: "legacy_v1", notBefore: now + 3600, expiresAt: now + 86400, manifestDigest: id("f"))
        client.gcDeclareResult = .done(.init(plan: plan, state: "report", head: 42, declaredIds: 12, pages: 1, digest: id("e"), status: status,
                                            candidates: [.init(id: id("c"), bytes: 2_000_000)], candidateCount: 3,
                                            candidateBytes: 4_000_000, candidatesTruncated: true))
        client.managedSweepPreviewResult = .done(.init(manifest: manifest, sealedAt: now, entries: entries))
        client.managedSweepPendingList = [.init(manifest: id("1"), requestId: id("2"), createdS: Int64(now - 1800))]
        client.managedSweepConfirmResult = .done(.init(manifest: manifest, request: id("3"), reclaimedAt: now,
            entries: entries.map { .init(id: $0.id, target: "staging", length: $0.length, generation: $0.generation) }))
    }
    #endif
}

#if DEBUG
private enum PhotoKitTest {
    static func prepare(seed: Bool) async throws {
        let fm = FileManager.default
        let support = try fm.url(for: .applicationSupportDirectory, in: .userDomainMask, appropriateFor: nil, create: true)
        let journal = support.appendingPathComponent("UITestPhotoIDs.json")
        guard seed || fm.fileExists(atPath: journal.path) else { return }
        let library = PHPhotoLibrary.shared()
        guard await PHPhotoLibrary.requestAuthorization(for: .readWrite) == .authorized else { throw SsyncClientError.io }
        if fm.fileExists(atPath: journal.path) {
            let ids = try JSONDecoder().decode([String].self, from: Data(contentsOf: journal))
            let owned = PHAsset.fetchAssets(withLocalIdentifiers: ids, options: nil)
            if owned.count > 0 {
                try await library.performChanges { PHAssetChangeRequest.deleteAssets(owned) }
            }
            // This receipt covers the active library. PhotoKit (not the app) owns
            // Recently Deleted retention; never empty that album to make a test pass.
            guard PHAsset.fetchAssets(withLocalIdentifiers: ids, options: nil).count == 0 else { throw SsyncClientError.io }
            try fm.removeItem(at: journal)
        }
        guard seed else { return }
        let folder = fm.temporaryDirectory.appendingPathComponent("UITestPhotoInputs")
        let photo = folder.appendingPathComponent("AuditPhoto.jpg"), video = folder.appendingPathComponent("AuditVideo.mp4")
        guard [photo, video].allSatisfy({ fm.isReadableFile(atPath: $0.path) }) else { throw SsyncClientError.io }
        try await library.performChanges {
            let ids = [PHAssetChangeRequest.creationRequestForAssetFromImage(atFileURL: photo),
                       PHAssetChangeRequest.creationRequestForAssetFromVideo(atFileURL: video)].map { item in
                guard let request = item else { fatalError("Invalid UI-test media resource") }
                // Distinctive capture year lets the picker select these assets, not the user's latest media.
                request.creationDate = Date(timeIntervalSince1970: 4_007_836_800) // 2097
                return request.placeholderForCreatedAsset!.localIdentifier
            }
            // Journal before returning the transaction to PhotoKit. Abort this DEBUG process
            // rather than commit an untracked creation if the atomic write fails.
            do { try JSONEncoder().encode(ids).write(to: journal, options: .atomic) }
            catch { fatalError("Cannot journal UI-test photo identifiers") }
        }
    }
}
#endif
