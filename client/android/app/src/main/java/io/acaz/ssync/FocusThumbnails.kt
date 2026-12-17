package io.acaz.ssync

import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.navigation.NavBackStackEntry
import androidx.navigation.NavHostController
import androidx.navigation.compose.currentBackStackEntryAsState
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.withContext
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import java.util.WeakHashMap

/** Mirrors accepted browser focus for status UI; a superseded window cannot change the label. */
internal class BrowserFocus {
    data class Selection(val owner: String, val folder: String? = null)

    private val claims = Mutex()
    private val current = MutableStateFlow<Selection?>(null)
    val selection = current.asStateFlow()

    suspend fun begin(vault: SsyncVault): String = claims.withLock {
        vault.beginFocus().also {
            FocusedThumbnailStore.beginLease(vault, it)
            current.value = Selection(it)
        }
    }

    fun accepted(owner: String, folder: String?) {
        current.update { if (it?.owner == owner) Selection(owner, folder) else it }
    }

    fun clear(owner: String) {
        current.update { if (it?.owner == owner) null else it }
    }
}

/** Releases the native focus lease even when its owning Compose effect is cancelled. */
internal suspend fun withFocusLease(vault: SsyncVault, focus: BrowserFocus? = null, block: suspend (String) -> Unit) {
    var owner: String? = null
    try {
        try {
            withContext(NonCancellable + Dispatchers.IO) {
                owner = focus?.begin(vault) ?: vault.beginFocus().also { FocusedThumbnailStore.beginLease(vault, it) }
            }
        } catch (_: SsyncError) {
            return // A locked/revoked window has no focus lease to release.
        }
        block(checkNotNull(owner))
    } finally {
        owner?.let { acquired ->
            withContext(NonCancellable + Dispatchers.IO) {
                focus?.clear(acquired)
                FocusedThumbnailStore.clear(vault, acquired)
                runCatching { vault.releaseFocus(acquired) }
            }
        }
    }
}

internal data class ThumbnailViewport(val ids: List<String> = emptyList(), val invalidation: Long = 0)
internal data class ThumbnailDemand(val folder: String, val viewport: ThumbnailViewport = ThumbnailViewport())

internal class BrowserThumbnails(private val nav: NavHostController) {
    var owner by mutableStateOf<String?>(null)
    private var viewport by mutableStateOf<Pair<String, ThumbnailViewport>?>(null)

    fun update(entry: NavBackStackEntry, demand: ThumbnailViewport) {
        if (nav.currentBackStackEntry === entry) viewport = entry.id to demand
    }

    fun demand(entry: NavBackStackEntry, folder: String) = ThumbnailDemand(folder,
        viewport?.takeIf { it.first == entry.id }?.second ?: ThumbnailViewport())
}

@Composable
internal fun rememberBrowserThumbnails(app: VaultApp, nav: NavHostController): BrowserThumbnails {
    val vault = LocalWindow.current.readers.index
    val entry by nav.currentBackStackEntryAsState()
    val thumbnails = remember(vault, nav) { BrowserThumbnails(nav) }
    val inBrowser = entry?.destination?.route == Routes.BROWSER
    LaunchedEffect(thumbnails, inBrowser) {
        if (!inBrowser) return@LaunchedEffect
        try {
            withFocusLease(vault, app.browserFocus) { owner ->
                thumbnails.owner = owner
                runThumbnailDemand(vault, app.browserFocus, owner, snapshotFlow {
                    val current = entry?.takeIf { it.destination.route == Routes.BROWSER } ?: return@snapshotFlow null
                    thumbnails.demand(current, current.arguments?.getString("id") ?: ROOT_ID)
                })
            }
        } finally {
            thumbnails.owner = null
        }
    }
    return thumbnails
}

internal suspend fun runThumbnailDemand(vault: SsyncVault, focus: BrowserFocus, owner: String,
                                        demands: Flow<ThumbnailDemand?>): Unit = coroutineScope {
    val accepted = MutableStateFlow<ULong?>(null)
    launch {
        accepted.collectLatest { revision ->
            if (revision == null) return@collectLatest
            try {
                var contention = 0
                while (accepted.value == revision && focus.selection.value?.owner == owner) {
                    try {
                        if (!focusedThumbnailStep(vault, owner)) break
                        contention = 0
                    } catch (_: SsyncError.Cancelled) {
                        if (++contention == 50) break
                        delay(100)
                    }
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: SsyncError) {
            } finally {
                FocusedThumbnailStore.finishRevision(vault, owner, revision)
            }
        }
    }
    var revision = 0uL
    demands.collectLatest { demand ->
        if (demand == null || focus.selection.value?.owner != owner) return@collectLatest
        val next = ++revision
        accepted.value = null
        if (!FocusedThumbnailStore.beginRevision(vault, owner, next, demand.viewport.ids)) return@collectLatest
        withContext(NonCancellable + Dispatchers.IO) {
            val retained = try {
                vault.replaceFocus(owner, next, demand.folder, demand.viewport.ids)
            } catch (_: SsyncError) { false }
            if (retained) {
                focus.accepted(owner, demand.folder)
                accepted.value = next
            } else {
                focus.accepted(owner, null)
                FocusedThumbnailStore.finishRevision(vault, owner, next)
            }
        }
    }
}

/**
 * Bridges bytes prefetched for the currently visible browser window into the same Coil fetches
 * used by the UI. Ownership of an offered array moves here; it is zeroed on replacement,
 * invalidation, rejection, or after Coil has copied it into its source buffer. The final Okio
 * source buffer is Coil-owned and remains intact for decoding; it is never wiped prematurely.
 */
private suspend fun focusedThumbnailStep(vault: SsyncVault, owner: String): Boolean =
    withContext(NonCancellable + Dispatchers.IO) {
        // Size the window by what the focused store can still hold, so a dispatched reply is never
        // dropped for room. The core caps it at one batch request and stays at four files until the
        // server confirms the batch route.
        val results = vault.thumbnailStepBudgeted(owner, FocusedThumbnailStore.room(vault).toULong())
        results.forEach { FocusedThumbnailStore.offer(vault, owner, it) }
        results.isNotEmpty()
    }

internal object FocusedThumbnailStore {
    private const val MAX_STORED_BYTES = 16 * 1024 * 1024L
    private data class Lease(
        val owner: String,
        var revision: ULong,
        val bytes: MutableMap<String, ByteArray> = LinkedHashMap(),
        val unavailable: MutableSet<String> = HashSet(),
        val requested: Set<String> = emptySet(),
        var storedBytes: Long = 0L,
        val waiting: MutableMap<String, CompletableDeferred<Unit>> = HashMap(),
        val changed: CompletableDeferred<Unit> = CompletableDeferred(),
    )

    private val leases = WeakHashMap<SsyncVault, Lease>()
    private val leaseWaiters = WeakHashMap<SsyncVault, CompletableDeferred<Unit>>()
    private val closed = WeakHashMap<SsyncVault, Boolean>()

    /** Bytes the current lease can still accept; the full cap without a lease. */
    @Synchronized
    fun room(vault: SsyncVault): Long =
        (MAX_STORED_BYTES - (leases[vault]?.storedBytes ?: 0L)).coerceAtLeast(0L)

    @Synchronized
    fun beginLease(vault: SsyncVault, owner: String) {
        val previous = leases[vault]
        previous?.bytes?.values?.forEach { it.fill(0) }
        previous?.let { it.storedBytes = 0L }
        previous?.waiting?.values?.forEach { it.complete(Unit) }
        previous?.changed?.complete(Unit)
        leases[vault] = Lease(owner, 0uL)
        closed.remove(vault)
        leaseWaiters.remove(vault)?.complete(Unit)
    }

    @Synchronized
    fun beginRevision(vault: SsyncVault, owner: String, revision: ULong, requested: List<String>): Boolean {
        val previous = leases[vault] ?: return false
        if (previous.owner != owner || previous.revision >= revision) return false
        previous.bytes.values.forEach { it.fill(0) }
        previous.storedBytes = 0L
        previous.waiting.values.forEach { it.complete(Unit) }
        previous.changed.complete(Unit)
        leases[vault] = Lease(owner, revision, requested = requested.toSet())
        return true
    }

    @Synchronized
    fun offer(vault: SsyncVault, owner: String, result: FocusedThumbnail) {
        val lease = leases[vault]
        val bytes = result.bytes
        if (lease == null || lease.owner != owner || lease.revision != result.revision) {
            bytes?.fill(0)
            return
        }
        if (result.id !in lease.requested) {
            bytes?.fill(0)
            lease.waiting.remove(result.id)?.complete(Unit)
            return
        }
        if (result.failed || bytes == null) {
            bytes?.fill(0)
            lease.unavailable += result.id
        } else if (lease.storedBytes + bytes.size > MAX_STORED_BYTES) {
            bytes.fill(0)
            lease.unavailable += result.id
        } else {
            lease.bytes.put(result.id, bytes)?.let { old -> lease.storedBytes -= old.size; old.fill(0) }
            lease.storedBytes += bytes.size
        }
        lease.waiting.remove(result.id)?.complete(Unit)
    }

    @Synchronized
    fun finishRevision(vault: SsyncVault, owner: String, revision: ULong) {
        val lease = leases[vault] ?: return
        if (lease.owner != owner || lease.revision != revision) return
        (lease.requested - lease.bytes.keys - lease.unavailable).forEach { lease.unavailable += it }
        lease.waiting.values.forEach { it.complete(Unit) }
    }

    /** Wait for the active focus scheduler, then consume exactly once. No direct-fetch bypass. */
    suspend fun <T> consumeFocused(vault: SsyncVault, id: String, use: (ByteArray) -> T): T? {
        while (true) {
            val (bytes, wait) = synchronized(this) {
                val lease = leases[vault] ?: if (closed.containsKey(vault)) return null else
                    return@synchronized (null to leaseWaiters.getOrPut(vault) { CompletableDeferred() })
                if (lease.revision == 0uL) return@synchronized (null to lease.changed)
                if (id !in lease.requested) return@synchronized (null to lease.changed)
                lease.bytes.remove(id)?.let {
                    lease.storedBytes -= it.size
                    lease.unavailable += id // This prefetched result is a one-shot Coil source.
                    return@synchronized it to null
                }
                if (id in lease.unavailable) return null
                val deferred = lease.waiting.getOrPut(id) { CompletableDeferred() }
                null to deferred
            }
            if (bytes != null) return try { use(bytes) } finally { bytes.fill(0) }
            wait!!.await()
        }
    }

    @Synchronized
    fun clear(vault: SsyncVault, owner: String) {
        val lease = leases[vault] ?: return
        if (lease.owner == owner) {
            lease.bytes.values.forEach { it.fill(0) }
            lease.storedBytes = 0L
            lease.waiting.values.forEach { it.complete(Unit) }
            lease.changed.complete(Unit)
            leases.remove(vault)
            closed[vault] = true
            leaseWaiters.remove(vault)?.complete(Unit)
        }
    }
}
