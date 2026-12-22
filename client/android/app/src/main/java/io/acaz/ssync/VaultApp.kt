package io.acaz.ssync

import android.app.Application
import android.os.StatFs
import coil3.ImageLoader
import coil3.PlatformContext
import coil3.SingletonImageLoader
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.flow.update

class VaultApp : Application(), SingletonImageLoader.Factory, androidx.work.Configuration.Provider {
    internal val browserFocus = BrowserFocus()
    @androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
    override fun onCreate() {
        super.onCreate()
        // Renderer failures include Format.label; parsers may log dialogue verbatim.
        androidx.media3.common.util.Log.setLogLevel(androidx.media3.common.util.Log.LOG_LEVEL_OFF)
        // A cold worker process must still see the network change under a Wi-Fi/LAN-only policy.
        network.start()
        // The system lifts a spent dataSync foreground limit once the app is next on top (API 35+).
        var started = 0
        registerActivityLifecycleCallbacks(object : Application.ActivityLifecycleCallbacks {
            override fun onActivityStarted(activity: android.app.Activity) { if (started++ == 0) dataSyncLimit.onAppForeground() }
            override fun onActivityStopped(activity: android.app.Activity) { if (--started == 0) dataSyncLimit.onAppBackground() }
            override fun onActivityCreated(activity: android.app.Activity, savedInstanceState: android.os.Bundle?) = Unit
            override fun onActivityResumed(activity: android.app.Activity) = Unit
            override fun onActivityPaused(activity: android.app.Activity) = Unit
            override fun onActivitySaveInstanceState(activity: android.app.Activity, outState: android.os.Bundle) = Unit
            override fun onActivityDestroyed(activity: android.app.Activity) = Unit
        })
    }

    /** Process-wide network class tracking (CLIENT_API §7.2): every change re-decides the gate. */
    private val network by lazy { NetworkClassMonitor(this, { currentNetworkClass(this) }) { transferManager.onNetworkChanged() } }

    private class SlotLazy<T>(
        private val onReset: ((T) -> Unit)? = null,
        private val init: () -> T,
    ) : Lazy<T> {
        @Volatile private var inner: Lazy<T> = lazy(init)
        override val value: T get() = inner.value
        override fun isInitialized(): Boolean = inner.isInitialized()
        fun reset() {
            val previous = inner
            inner = lazy(init)
            if (previous.isInitialized()) runCatching { onReset?.invoke(previous.value) }
        }
    }
    private val slotBindings = mutableListOf<SlotLazy<*>>()
    private fun <T> slotLazy(onReset: ((T) -> Unit)? = null, init: () -> T): Lazy<T> =
        SlotLazy(onReset, init).also { slotBindings += it }
    private val slotLock = Any()
    @Volatile private var slotOverride: String? = null
    /** Non-null only when Stealth Mode is OFF and the user picked an explicit host chip on the Lock Screen. */
    @Volatile internal var lockScreenExplicitSlotId: String? = null
    internal val currentSlotId: String
        get() = slotOverride ?: settings.activeInstanceId

    internal fun slotDataDir(slotId: String): java.io.File =
        if (slotId == HostInstanceSlot.DEFAULT_ID) filesDir.resolve("vault")
        else filesDir.resolve("vault-instances").resolve(slotId)

    internal fun slotCacheDir(slotId: String): java.io.File =
        if (slotId == HostInstanceSlot.DEFAULT_ID) noBackupFilesDir.resolve("vault-cache")
        else noBackupFilesDir.resolve("vault-cache-instances").resolve(slotId)

    internal fun slotSourceStoreFile(slotId: String): java.io.File =
        if (slotId == HostInstanceSlot.DEFAULT_ID) noBackupFilesDir.resolve("transfer-sources.bin")
        else noBackupFilesDir.resolve("transfer-sources-$slotId.bin")

    internal fun slotExportStoreDir(slotId: String): java.io.File =
        if (slotId == HostInstanceSlot.DEFAULT_ID) noBackupFilesDir.resolve("export-staging")
        else noBackupFilesDir.resolve("export-staging-$slotId")

    internal fun slotForgetDir(slotId: String): java.io.File =
        if (slotId == HostInstanceSlot.DEFAULT_ID) noBackupFilesDir
        else noBackupFilesDir.resolve("forget-$slotId").apply { mkdirs() }

    /** Internal upload facade. The manager fences the entire synchronous operation with its captured owner. */
    @Volatile private var transferOwner = Installation()
    internal val transferVault: SsyncVault by slotLazy {
        val owner = transferOwner
        val slotCore = core
        ScopedVault(lazy { DownloadGuard(slotCore, settings, owner, ::freeSpace) { currentNetworkClass(this) } }, owner)
    }
    internal val uploadRetryGate by lazy { UploadRetryGate.open(this) }
    // Request-budget refusals affect reads too; never merge them into upload admission.
    internal val rateLimitGate by lazy { UploadRetryGate.open(this, "rate-limit") }
    val transferManager: TransferManager by slotLazy(onReset = { it.closeScope() }) {
        val slot = currentSlotId
        TransferManager(
            this,
            sourceStoreFile = slotSourceStoreFile(slot),
            exportStoreDirectory = slotExportStoreDir(slot),
        )
    }
    internal val dataSyncLimit: DataSyncLimit by lazy { DataSyncLimit.open(this) }
    val autoLock: AutoLockMonitor by lazy { AutoLockMonitor(this) }
    val biometricStore: BiometricSessionStore by slotLazy { BiometricSessionStore(this, currentSlotId) }

    /** Content URIs received through ACTION_SEND(_MULTIPLE). RAM only; they wait for an unlocked window. */
    /** One-time recovery key after Create New Vault, shown until the user confirms it was saved. */
    val recoveryKey = kotlinx.coroutines.flow.MutableStateFlow<String?>(null)
    private val shareBuffer = PendingShareBox<android.net.Uri>()
    val pendingShares: kotlinx.coroutines.flow.StateFlow<List<android.net.Uri>> get() = shareBuffer.items

    internal fun enqueueSharedUris(uris: List<android.net.Uri>) = shareBuffer.enqueue(uris)
    internal fun markPendingSharesSeenUnlocked() = shareBuffer.markSeenUnlocked()
    internal fun clearPendingShares() = shareBuffer.clear()

    /** A pairing link from a QR scan or `ssync://pair` deep link. RAM only, never claimed without the user. */
    private val pairingLink = kotlinx.coroutines.flow.MutableStateFlow<String?>(null)
    val pendingPairingUri: kotlinx.coroutines.flow.StateFlow<String?> get() = pairingLink
    internal fun enqueuePairingUri(uri: String) { pairingLink.value = uri.trim() }
    internal fun clearPendingPairingUri() { pairingLink.value = null }

    /** A delayed read uses the owner it was issued to, including reads dispatched by Coil or Media3. */
    private val calls = CallFence()
    internal val documentStreams = SafStreams()

    internal fun notifyDocuments() {
        runCatching { contentResolver.notifyChange(SsyncDocumentsProvider.rootsUri(this), null, 0) }
    }

    private fun retireWindow() {
        installation.retire()
        documentStreams.revokeAll()
    }
    // Each window gets a distinct owner even when it uses the same underlying vault.
    internal inner class Readers(private val customVault: SsyncVault? = null) : WindowReaders {
        override val owner = Installation(calls)
        override val index by lazy { ObservedIndex(customVault ?: guard(owner), owner) }
        override val tickets by lazy { shareTickets(index, owner) }
        override fun browser(folder: String) = BrowserViewModel(index, folder, syncNow = { sync(owner) })
        override fun refresh(browser: BrowserViewModel) = command(owner, WindowAction.Refresh) { browser.sync() }
    }
    // Publish epoch and readers together. A slow UI collector must not pair an old epoch
    // with readers obtained by a separate lookup after a second transition.
    private val activeWindow = kotlinx.coroutines.flow.MutableStateFlow(Window(0, Readers()))
    internal val windows: kotlinx.coroutines.flow.StateFlow<Window> get() = activeWindow
    internal val readers get() = activeWindow.value.readers
    internal val installation get() = readers.owner

    // WorkManager's platform handler has no WorkSpec id. It is called synchronously
    // inside the scheduling transaction. Forget drains/cancels both unique queues
    // before a new unlock can claim them; an individual Operation keeps its own owner.
    @Volatile private var schedulerOwner: Installation? = installation

    override val workManagerConfiguration by lazy {
        androidx.work.Configuration.Builder()
            .setInitializationExceptionHandler { schedulerOwner?.let(::schedulerFailed) }
            .setSchedulingExceptionHandler { schedulerOwner?.let(::schedulerFailed) }
            .build()
    }
    internal val schedulerUnavailable = kotlinx.coroutines.flow.MutableStateFlow(false)
    internal fun schedulerFailed(admitted: Installation) = admitted.publish {
        schedulerUnavailable.value = true
        transfers.issue.value = TransferIssue(R.string.scheduler_unavailable)
    }

    internal val forgetJournal: ForgetJournal by slotLazy { ForgetJournal(slotForgetDir(currentSlotId)) }

    private fun clearEphemeralSecrets(clearAllShares: Boolean = false) {
        transferManager.clearOnLock()
        shareBuffer.onLock(clearAll = clearAllShares)
        recoveryKey.value = null
        runCatching {
            android.os.Handler(android.os.Looper.getMainLooper()).post {
                runCatching {
                    getSystemService(android.content.ClipboardManager::class.java)?.let { clearClipboardIf(it, RECOVERY_CLIP_LABEL) }
                }
            }
        }
    }

    private fun clearInstallation() {
        schedulerOwner = null
        var drained = false
        try {
            transfers.issue.value = null
            settings.pausedForSpace = false
            clearEphemeralSecrets(clearAllShares = true)
            pairingLink.value = null
            settings.biometricEnabled = false
            biometricStore.clear()
            try {
                Jobs.cancelTransfers(this)
                uploadRetryGate.clear()
                rateLimitGate.clear()
                drained = true
            } finally {
                // Do not leave SAF access behind even if WorkManager cleanup failed.
                try { shareInbox.clear() } finally { transferManager.forgetSources() }
                val policy = settings.transferPolicy.value
                if (policy.paused) settings.saveTransferPolicy(policy.copy(paused = false))
            }
        } finally { schedulerUnavailable.value = !drained }
    }

    /** The only place that obtains a vault; which implementation it is lives in [VaultFactory]. */
    // Only SessionGate's cleanup-only path may unlock while confirmed Forget is pending.
    private val cleanupVault: SsyncVault by slotLazy(
        onReset = { v -> runCatching { v.lock() }; runCatching { (v as? AutoCloseable)?.close() } },
    ) {
        val slot = currentSlotId
        val dataDir = slotDataDir(slot).apply { mkdirs() }
        val cacheDir = slotCacheDir(slot).apply { mkdirs() }
        SsyncVault.open(dataDir.absolutePath, cacheDir.absolutePath)
    }
    private val core: SsyncVault by slotLazy {
        val v = cleanupVault
        val journal = forgetJournal
        // A live cleanup can fail, too. Never let the pending plan target a new vault.
        object : SsyncVault by v {
            private fun ready() { if (journal.pending()) throw SsyncError.Io("Forget cleanup is pending") }
            override fun configure(url: String, token: String, device_name: String) { ready(); v.configure(url, token, device_name) }
            override fun unlock_with_session_key(key: ByteArray) { ready(); v.unlock_with_session_key(key) }
            override fun unlock_with_password(password: String) { ready(); v.unlock_with_password(password) }
            override fun unlock_with_recovery_key(recovery_key: String) { ready(); v.unlock_with_recovery_key(recovery_key) }
            override fun joinWithPairingUri(pairingUri: String, deviceName: String): ClaimedDeviceCredentials {
                ready(); return v.joinWithPairingUri(pairingUri, deviceName)
            }
        }
    }
    private fun guard(owner: Installation) =
        ScopedVault(lazy { DownloadGuard(core, settings, owner, ::freeSpace) { currentNetworkClass(this) } }, owner)
    val vault: SsyncVault get() = readers.index

    internal fun safState(): VaultState = synchronized(slotLock) {
        when {
            !installation.current || autoLock.locking.value || forgetJournal.pending() -> VaultState.Locked
            else -> core.state().let {
                if (it == VaultState.Unlocked && gate.state.value != VaultState.Unlocked) VaultState.Locked else it
            }
        }
    }

    internal fun safSession(): SafSession = synchronized(slotLock) {
        val activeGate = gate
        val window = readers
        if (safState() != VaultState.Unlocked) throw SsyncError.Locked()
        SafSession(window.index, window.owner) {
            activeGate.state.value == VaultState.Unlocked && !autoLock.locking.value
        }
    }
    internal fun deviceVault(owner: Installation): SsyncVault = guard(owner)

    internal fun pinRunner(admitted: Installation) = PinDownloadRunner(
        guard(admitted), settings, installation = admitted,
    )
    internal val shareInbox by lazy { ShareInbox(this) }
    internal val tickets get() = readers.tickets
    private fun shareTickets(vault: SsyncVault, owner: Installation): ShareTickets = ShareTickets(vault, android.os.SystemClock::elapsedRealtime, { message ->
        owner.publish {
            shareInbox.record(message)
            Jobs.notifyIssue(this, TransferIssue(message), message)
        }
    }) { id ->
        try { revokeUriPermission(VaultProvider.uri(this, id), android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION) }
        catch (_: SecurityException) { /* local capability is already invalid */ }
    }
    val settings: AppSettings by lazy { PrefsSettings(this) }
    val gate: SessionGate by slotLazy {
        val slot = currentSlotId
        val slotCore = core
        val slotCleanup = cleanupVault
        val slotJournal = forgetJournal
        // The process-wide gate uses the reserve-aware unlock path, not any window's readers.
        SessionGate(ScopedVault(lazy { DownloadGuard(slotCore, settings, networkClass = { currentNetworkClass(this) }) }, Installation()), KeystoreSessionKeyStore(this, slot),
            retire = ::retireWindow, drain = calls::awaitDrain,
            onStateChanged = ::notifyDocuments,
            renew = { activeWindow.value = Window(activeWindow.value.epoch + 1, Readers()) },
            onLock = { tickets.clear(); transfers.issue.value = null; clearEphemeralSecrets() },
            onUnlock = {
                lockScreenExplicitSlotId = null
                if (!schedulerUnavailable.value) schedulerOwner = installation
                // Blocking IO (key derivation, source store, grant reclamation): never under the gate's monitor.
                transferManager.onUnlockedAsync(installation)
            },
            passwordOnly = { transfers.issue.value = TransferIssue(R.string.session_not_saved) },
            beforeReset = { abandonUnresolved ->
                val activeGate = this@VaultApp.gate
                transferManager.quiesceWritersForForget()
                calls.awaitDrain()
                transferManager.awaitWritersForForget()
                if (abandonUnresolved) transferManager.abandonUnresolvedExportsForForget { activeGate.forgetSessionKey() }
                else transferManager.cleanupPendingExportsForForget { activeGate.forgetSessionKey() }
            },
            onReset = ::clearInstallation, resetFinished = { slotJournal.finish() },
            cleanupVault = slotCleanup,
            pendingForget = {
                if (!slotJournal.pending()) null else {
                    val approved = slotJournal.approved()
                    val cleanup: () -> Unit = { cancelListed(this) { it.fingerprint() in approved } }
                    cleanup
                }
            })
    }

    private fun rebindSlotLocked(targetSlotId: String) {
        check(HostInstanceSlot.isValidSlotId(targetSlotId)) { "Invalid slot id" }
        retireWindow()
        transferOwner.retire()
        calls.awaitDrain()
        runCatching { Jobs.cancelTransfers(this) }
        schedulerOwner = null
        slotOverride = targetSlotId
        settings.activeInstanceId = targetSlotId
        transferOwner = Installation()
        slotBindings.forEach { it.reset() }
        clearEphemeralSecrets()
        transfers.issue.value = null
        activeWindow.value = Window(activeWindow.value.epoch + 1, Readers())
        notifyDocuments()
    }

    internal fun switchHostInstance(targetSlotId: String): Unit = synchronized(slotLock) {
        if (!HostInstanceSlot.isValidSlotId(targetSlotId)) return
        if (settings.hostInstances.value.none { it.id == targetSlotId }) return
        if (gate.state.value == VaultState.Unlocked) {
            gate.lock()
        }
        if (currentSlotId == targetSlotId) return
        rebindSlotLocked(targetSlotId)
    }

    internal fun beginAddHostInstance(alias: String? = null): HostInstanceSlot = synchronized(slotLock) {
        val created = settings.createHostInstance(alias)
        if (gate.state.value == VaultState.Unlocked) {
            gate.lock()
        }
        rebindSlotLocked(created.id)
        created
    }

    internal fun cancelUnconfiguredHostInstance(): Unit = synchronized(slotLock) {
        val all = settings.hostInstances.value
        if (all.size <= 1) return
        val removingId = currentSlotId
        if (runCatching { cleanupVault.state() }.getOrNull() != VaultState.NotConfigured) return
        val fallbackId = all.firstOrNull { it.id != removingId }?.id ?: HostInstanceSlot.DEFAULT_ID
        rebindSlotLocked(fallbackId)
        settings.removeHostInstance(removingId)
        if (removingId != HostInstanceSlot.DEFAULT_ID) {
            runCatching { slotDataDir(removingId).deleteRecursively() }
            runCatching { slotCacheDir(removingId).deleteRecursively() }
            runCatching { slotForgetDir(removingId).deleteRecursively() }
            runCatching { slotSourceStoreFile(removingId).delete() }
            runCatching { slotExportStoreDir(removingId).deleteRecursively() }
        }
    }

    internal fun lockAndRequirePassword(window: Long = gate.epoch.value) = synchronized(slotLock) {
        settings.biometricEnabled = false
        biometricStore.clear()
        gate.fromWindow(window) { gate.lock() }
    }

    internal fun unlockAutoRouting(
        secret: String,
        recovery: Boolean,
        autoRoute: Boolean = true,
        window: Long = gate.epoch.value,
    ): Boolean = synchronized(slotLock) {
        try {
            return gate.unlock(secret, recovery, window)
        } catch (firstErr: SsyncError) {
            val probeOthers = autoRoute &&
                (firstErr is SsyncError.WrongPassword || firstErr is SsyncError.NotConfigured)
            if (!probeOthers) throw firstErr

            val activeId = currentSlotId
            val candidates = settings.hostInstances.value.filter { it.id != activeId }
            for (candidate in candidates) {
                val dataDir = slotDataDir(candidate.id)
                if (!dataDir.exists()) continue
                val cacheDir = slotCacheDir(candidate.id).apply { mkdirs() }
                if (ForgetJournal(slotForgetDir(candidate.id)).pending()) continue
                val probe = try {
                    SsyncVault.open(dataDir.absolutePath, cacheDir.absolutePath)
                } catch (_: SsyncError) {
                    continue
                }
                val matched = try {
                    if (probe.state() == VaultState.NotConfigured) {
                        false
                    } else {
                        if (recovery) probe.unlock_with_recovery_key(secret)
                        else probe.unlock_with_password(secret)
                        true
                    }
                } catch (_: SsyncError.WrongPassword) {
                    false
                } catch (_: SsyncError.NotConfigured) {
                    false
                } finally {
                    runCatching { probe.lock() }
                    runCatching { (probe as? AutoCloseable)?.close() }
                }
                if (matched) {
                    rebindSlotLocked(candidate.id)
                    val targetGate = gate
                    return targetGate.unlock(secret, recovery, targetGate.epoch.value)
                }
            }
            throw firstErr
        }
    }

    /** Submit from a UI callback, before its window has a chance to disappear. Blocking
     * calls inside a command still dispatch to IO; navigation/collectors never belong here. */
    internal fun command(owner: Installation, action: WindowAction, block: suspend () -> Unit) =
        gate.commands.launch(Dispatchers.Main.immediate + CommandFeedback(owner, action)) {
            if (!owner.current) return@launch
            // A retry replaces feedback for this control, not another window's independent call.
            owner.commandNotices.update { notices -> notices.filterNot { it.action == action }.toSet() }
            try { block() } catch (e: SsyncError) { publishCommandMessage(e.messageId()) }
        }

    val transfers = TransferState()

    /** The last process may have committed the index and died before handing pins to WM.
     * Consult the durable queue even if the upcoming network call fails or changes nothing. */
    internal fun syncOnStart(admitted: Installation): SyncResult {
        val active = readers
        if (active.owner !== admitted) throw SsyncError.Cancelled()
        try {
            if (!active.index.pin_download_step(0u).done) admitted.publish { Jobs.enqueuePins(this, settings) }
        } catch (e: SsyncError) {
            if (e.isLocked() || e is SsyncError.Cancelled || e is SsyncError.RateLimited) throw e
            // A rate refusal must reach the worker before it issues another request.
            // The blob catalogue may be unusable while the authenticated index is fine.
            admitted.publish { Jobs.report(this, TransferIssue(e.messageId())) }
        }
        return sync(admitted)
    }

    internal fun sync(admitted: Installation): SyncResult {
        val active = readers
        if (active.owner !== admitted) throw SsyncError.Cancelled()
        val result = active.index.sync_now()
        admitted.publish {
            transfers.synced(result)
            if (result.changed) Jobs.enqueuePins(this, settings)
        }
        return result
    }

    fun freeSpace(): Long = StatFs(filesDir.absolutePath).availableBytes

    override fun newImageLoader(context: PlatformContext): ImageLoader =
        ImageLoader.Builder(context).logger(null).memoryCache(null).diskCache(null).components {
            // Keep only visible decoded images (no in-flight decode can refill a cache after Lock).
            add(coil3.decode.BitmapFactoryDecoder.Factory())
            add(VaultImageKeyer())
            add(VaultImageFetcher.Factory())
        }.build()
}

internal class PendingShareBox<T> {
    private val state = kotlinx.coroutines.flow.MutableStateFlow<List<T>>(emptyList())
    val items: kotlinx.coroutines.flow.StateFlow<List<T>> get() = state
    @Volatile private var seenUnlocked: Boolean = false

    fun enqueue(incoming: List<T>) {
        if (incoming.isEmpty()) return
        seenUnlocked = false
        state.update { (it + incoming).distinct() }
    }

    fun markSeenUnlocked() {
        if (state.value.isNotEmpty()) seenUnlocked = true
    }

    fun onLock(clearAll: Boolean = false) {
        if (clearAll || seenUnlocked) clear()
    }

    fun clear() {
        seenUnlocked = false
        state.value = emptyList()
    }
}
