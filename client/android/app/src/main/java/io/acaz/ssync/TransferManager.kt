package io.acaz.ssync

import android.content.ContentResolver
import android.content.Context
import android.content.Intent
import android.content.UriPermission
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.ImageDecoder
import android.media.MediaMetadataRetriever
import android.net.Uri
import android.os.SystemClock
import android.provider.DocumentsContract
import android.provider.MediaStore
import android.provider.OpenableColumns
import androidx.core.content.ContextCompat
import androidx.documentfile.provider.DocumentFile
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileNotFoundException
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean

enum class TransferKind { Upload, Export }
enum class TransferStatus { Pending, Running, Paused, Completed, Failed, Cancelled }
enum class TransferFilter { All, Active, Uploads, Downloads, Issues }

/** How a batch of uploads resolves a name collision found by `checkUploadConflicts`. */
enum class ConflictChoice { Skip, Overwrite, KeepBoth, Cancel }

/**
 * One row of the transfers list. [displayName] is process-local RAM state, never a notification.
 * A durable upload row carries its [jobId]; `null` is a process-local export.
 */
data class TransferItem(
    val id: String,
    val kind: TransferKind,
    val displayName: String,
    val bytesDone: Long = 0L,
    val bytesTotal: Long = 0L,
    val status: TransferStatus = TransferStatus.Pending,
    val speedBps: Long = 0L,
    val etaSeconds: Long = 0L,
    /** `R.string.*` of what went wrong; no exception text, names or paths. */
    val issue: Int? = null,
    val jobId: ULong? = null,
    /** The source could not be reopened after a restart or a lost grant; pick it again. */
    val relink: Boolean = false,
    /** The source was shared by another app and cannot be reopened after this process ends. */
    val transient: Boolean = false,
) {
    val active: Boolean
        get() = status == TransferStatus.Pending || status == TransferStatus.Running || status == TransferStatus.Paused
    val terminal: Boolean get() = !active
    val progress: Int get() = percent(bytesDone, bytesTotal)
}

internal fun List<TransferItem>.forFilter(filter: TransferFilter): List<TransferItem> = when (filter) {
    TransferFilter.All -> this
    TransferFilter.Active -> filter { it.active }
    TransferFilter.Uploads -> filter { it.kind == TransferKind.Upload }
    TransferFilter.Downloads -> filter { it.kind == TransferKind.Export }
    TransferFilter.Issues -> filter { it.issue != null || it.status == TransferStatus.Failed }
}

/** What held an export in [awaitExportResume]; [Limit] is the system's dataSync time limit (API 35+). */
internal enum class ExportWait { Policy, Limit }

/** Row change while an export waits: only the status moves, never the progress or the outcome. */
internal fun TransferItem.waitingExport(waiting: Boolean): TransferItem = when {
    waiting && status == TransferStatus.Running -> copy(status = TransferStatus.Paused)
    !waiting && status == TransferStatus.Paused -> copy(status = TransferStatus.Running)
    else -> this
}

/**
 * Wait for everything that holds an export. The user's transfer policy and the system's dataSync
 * limit are independent: lifting one never lifts the other, and both keep the row with its
 * progress. A cancelled export stops waiting at once and is never shown running again. Returns
 * the holds that ended while the export was here, in no particular order.
 */
internal suspend fun awaitExportResume(
    paused: () -> Boolean,
    spent: () -> Boolean,
    cancelled: () -> Boolean,
    onWaiting: (Boolean) -> Unit,
    pollMs: Long,
): Set<ExportWait> {
    val waits = mutableSetOf<ExportWait>()
    while (true) {
        if (cancelled()) return waits
        val policy = paused()
        val limit = spent()
        if (!policy && !limit) break
        if (policy) waits += ExportWait.Policy
        if (limit) waits += ExportWait.Limit
        onWaiting(true)
        delay(pollMs)
    }
    if (waits.isNotEmpty()) onWaiting(false)
    return waits
}

/** RAM-only upload thumbnails: a bounded JPEG (<= 64 KiB) built in memory and never written down. */
internal object RamThumbs {
    const val MAX_JPEG = 64 * 1024
    private const val MAX_DIM = 256
    private val IMAGE_EXTS = setOf("jpg", "jpeg", "png", "webp", "heic", "heif", "avif", "gif", "bmp", "tif", "tiff", "dng")
    private val VIDEO_EXTS = setOf("mp4", "mov", "m4v", "webm", "mkv", "avi", "3gp")

    fun forUpload(context: Context, uri: Uri, mime: String, fileName: String = ""): ByteArray? = try {
        val lowerMime = mime.lowercase()
        val ext = fileName.substringAfterLast('.', "").lowercase()
        when {
            lowerMime.startsWith("image/") || ext in IMAGE_EXTS -> image(context, uri)
            lowerMime.startsWith("video/") || ext in VIDEO_EXTS -> video(context, uri)
            else -> null
        }
    } catch (_: Throwable) {
        null // a thumbnail is optional and never fails the upload
    }

    private fun image(context: Context, uri: Uri): ByteArray? {
        val localFile = if (uri.scheme == ContentResolver.SCHEME_FILE) runCatching { localRegularFile(uri, context) }.getOrNull() else null
        val resolver = context.contentResolver
        val viaImageDecoder = runCatching {
            val source = if (localFile != null) ImageDecoder.createSource(localFile) else ImageDecoder.createSource(resolver, uri)
            ImageDecoder.decodeBitmap(source) { decoder, info, _ ->
                val w = info.size.width
                val h = info.size.height
                if (w <= 0 || h <= 0) throw IllegalArgumentException("empty bounds")
                val maxSide = maxOf(w, h)
                if (maxSide > MAX_DIM) {
                    val targetW = ((w.toLong() * MAX_DIM) / maxSide).toInt().coerceAtLeast(1)
                    val targetH = ((h.toLong() * MAX_DIM) / maxSide).toInt().coerceAtLeast(1)
                    decoder.setTargetSize(targetW, targetH)
                }
                decoder.memorySizePolicy = ImageDecoder.MEMORY_POLICY_LOW_RAM
                decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
                decoder.setOnPartialImageListener { true }
            }
        }.getOrNull()
        if (viaImageDecoder != null) {
            return try {
                compress(viaImageDecoder)
            } finally {
                viaImageDecoder.recycle()
            }
        }
        fun openStream() = if (localFile != null) localFile.inputStream() else resolver.openInputStream(uri)
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        openStream()?.use { BitmapFactory.decodeStream(it, null, bounds) } ?: return null
        if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return null
        var sample = 1
        while (maxOf(bounds.outWidth, bounds.outHeight) / (sample * 2) >= MAX_DIM) sample *= 2
        val opts = BitmapFactory.Options().apply { inSampleSize = sample }
        val decoded = openStream()?.use { BitmapFactory.decodeStream(it, null, opts) } ?: return null
        return try {
            compress(decoded)
        } finally {
            decoded.recycle()
        }
    }

    private fun video(context: Context, uri: Uri): ByteArray? = MediaMetadataRetriever().use { mmr ->
        if (uri.scheme == ContentResolver.SCHEME_FILE) {
            mmr.setDataSource(localRegularFile(uri, context).absolutePath)
        } else {
            mmr.setDataSource(context, uri)
        }
        val frame = mmr.getScaledFrameAtTime(0, MediaMetadataRetriever.OPTION_CLOSEST_SYNC, MAX_DIM, MAX_DIM)
            ?: return null
        try {
            compress(frame)
        } finally {
            frame.recycle()
        }
    }

    private fun compress(source: Bitmap): ByteArray? {
        val scaled = scale(source)
        try {
            for (quality in listOf(80, 65, 50, 35, 20)) {
                val out = ByteArrayOutputStream()
                scaled.compress(Bitmap.CompressFormat.JPEG, quality, out)
                if (out.size() <= MAX_JPEG) return out.toByteArray()
            }
            return null
        } finally {
            if (scaled !== source) scaled.recycle()
        }
    }

    private fun scale(source: Bitmap): Bitmap {
        val maxDim = maxOf(source.width, source.height)
        if (maxDim <= MAX_DIM) return source
        val s = MAX_DIM.toFloat() / maxDim
        return Bitmap.createScaledBitmap(
            source,
            (source.width * s).toInt().coerceAtLeast(1),
            (source.height * s).toInt().coerceAtLeast(1),
            true,
        )
    }
}

/**
 * Uploads and exports.
 *
 * **Uploads are durable** (CLIENT_API §7.1): the pre-upload `checkUploadConflicts` pass with the
 * Skip/Overwrite/KeepBoth/Cancel policy is followed by `transferEnqueue`, so the job, its
 * per-chunk journal and its progress live in the encrypted store and survive lock, process death
 * and reboot. The host's half of each job — the SAF `Uri` that re-opens the source — is kept in
 * [TransferSourceStore], encrypted under a key derived from the session key and bound to the
 * job's node id. Sources are read through [SafByteSource] (positional, bounded), never buffered
 * whole. A source that cannot be reopened fails only its job with a relink requirement; the
 * journal stays, and a relink resumes it.
 *
 * The queue is drained by [DurableQueue]: from the foreground through WorkManager's
 * [TransferWorker] (generic notification) so it also completes while backgrounded.
 * Nothing user-visible is put into a work request; no file name, path or byte count of a
 * specific transfer reaches the notification shade.
 *
 * **Exports are process-local RAM state** (CLIENT_API §3 `read_next` into an
 * `ACTION_CREATE_DOCUMENT` target or a picked tree), with transient destination grants. The
 * core paces network misses; verified local reads are not subject to the network policy.
 */
class TransferManager internal constructor(
    private val app: VaultApp,
    private val exportVault: (Installation) -> SsyncVault = { owner -> app.deviceVault(owner) },
    private val exportSessionKey: () -> ByteArray = { app.transferVault.export_session_key() },
    private val reconcileUploadGrants: (() -> Unit)? = null,
    private val sourceStoreFile: File = app.noBackupFilesDir.resolve(SOURCE_FILE),
    private val exportStoreDirectory: File = app.noBackupFilesDir.resolve("export-staging"),
) {
    private val scopeJob = SupervisorJob()
    private val scope = CoroutineScope(scopeJob + Dispatchers.IO)
    internal fun closeScope() { runCatching { clearOnLock() }; scopeJob.cancel() }

    /** One export at a time keeps bandwidth and memory predictable; FIFO in enqueue order. */
    private val worker = Dispatchers.IO.limitedParallelism(1)
    private val entries = ConcurrentHashMap<String, Entry>()
    private val batchJobs = ConcurrentHashMap.newKeySet<Job>()
    private val _items = MutableStateFlow<List<TransferItem>>(emptyList())

    /** RAM exports only (the foreground service watches these). */
    val items: StateFlow<List<TransferItem>> = _items.asStateFlow()
    val filter = MutableStateFlow(TransferFilter.All)

    // -- durable queue --
    internal val sources = TransferSourceStore(sourceStoreFile)
    internal val exportStore = DurableExportStore(exportStoreDirectory)
    /** Creations whose outcome is unknown and currently blocks the confirmed Forget; null when none is
     * named. Set only by the fail-closed export half of a refused Forget; never while it is wiped. */
    private val _unresolvedForForget = MutableStateFlow<List<UncertainCreation>?>(null)
    internal val unresolvedForForget: StateFlow<List<UncertainCreation>?> = _unresolvedForForget.asStateFlow()
    private val _jobs = MutableStateFlow<List<TransferJobInfo>>(emptyList())
    /** Every durable job, newest first (pages through the core's 1,000-row limit). */
    val jobs: StateFlow<List<TransferJobInfo>> = _jobs.asStateFlow()
    private val transientJobs: MutableSet<ULong> = ConcurrentHashMap.newKeySet()
    /** Ingestion gates: closed by [cancelPending] so no staged tail is admitted afterwards. */
    private val admissions = ConcurrentHashMap.newKeySet<StagedAdmission<UploadFile>>()
    private val _admitting = MutableStateFlow(false)
    /** True while a staged admission is still open, so its tail can be stopped before any row shows. */
    val admitting: StateFlow<Boolean> = _admitting.asStateFlow()
    private val drainMutex = Mutex()
    @Volatile private var drainCancel: AtomicBoolean? = null
    @Volatile private var initializedOwner: Installation? = null
    private val _queueIssue = MutableStateFlow<Int?>(null)
    internal val queueIssue = _queueIssue.asStateFlow()
    private val _drainSpeed = MutableStateFlow(0L)
    private val drainMeter = Meter(_drainSpeed)

    val rows: StateFlow<List<TransferItem>> =
        combine(_items, _jobs) { ram, jobs -> ram + jobs.map { it.row(it.needsRelink(), it.id in transientJobs) } }
            .stateIn(scope, SharingStarted.Eagerly, emptyList())
    val shown: StateFlow<List<TransferItem>> =
        combine(rows, filter) { list, f -> list.forFilter(f) }
            .stateIn(scope, SharingStarted.Eagerly, emptyList())
    val activeCount: StateFlow<Int> =
        rows.map { list -> list.count { it.active } }.stateIn(scope, SharingStarted.Eagerly, 0)
    val overallProgress: StateFlow<Int> =
        rows.map { list -> list.filter { it.active }.let { active -> percent(active.sumOf { it.bytesDone }, active.sumOf { it.bytesTotal }) } }
            .stateIn(scope, SharingStarted.Eagerly, 0)
    private val _queuedCount = MutableStateFlow(0)
    /** Durable uploads that still have to run (queued or running). */
    val queuedCount: StateFlow<Int> = _queuedCount.asStateFlow()

    @Volatile private var paused = false
    private val _policyBlock = MutableStateFlow<PolicyBlockReason?>(null)
    val policyBlock: StateFlow<PolicyBlockReason?> = _policyBlock.asStateFlow()

    private val queue = DurableQueue(
        vault = app.transferVault,
        resolve = ::resolveSource,
        classify = { app.transferVault.setNetworkClass(currentNetworkClass(app)) },
    )
    private val limit: DataSyncLimit get() = app.dataSyncLimit

    // -- unlock / lock / forget --

    /** Initialize once per unlocked owner, off SessionGate's monitor. */
    internal fun onUnlockedAsync(owner: Installation) {
        scope.launch {
            try {
                drainMutex.withLock { owner.call { initialize(owner) } }
                requestDrain(owner)
                reopenPendingExports(owner)
            } catch (e: Exception) { reportFailure(owner, e) }
        }
    }

    // The source grant table and the native queue are reconciled under the same mutex as enqueue.
    private fun initialize(owner: Installation) {
        if (initializedOwner === owner) return
        val key = exportSessionKey()
        try {
            owner.publish {
                try {
                    sources.unlock(key)
                } catch (_: SsyncError.Io) {
                    runCatching { sources.wipe() }
                    sources.unlock(key)
                }
                // Keep export receipts fail-closed on disk if damaged, without bricking uploads or queue edits.
                runCatching { exportStore.unlock(key) }
            }
        } finally {
            key.fill(0)
        }
        if (!owner.current) throw SsyncError.Cancelled()
        reconcileUploadGrants?.invoke() ?: reclaimOrphanGrants()
        owner.publish {
            paused = app.settings.transferPolicy.value.paused
            _pausedFlow.value = paused
            initializedOwner = owner
        }
    }

    private fun ensureExportStoreUnlocked(owner: Installation) {
        if (exportStore.unlocked) return
        val key = exportSessionKey()
        try {
            owner.publish { exportStore.unlock(key) }
        } finally {
            key.fill(0)
        }
    }

    /** Lock: cancel the running drain, drop every name and key from RAM, stop the service. */
    fun clearOnLock() {
        paused = false
        initializedOwner = null
        _pausedFlow.value = false
        drainCancel?.set(true)
        batchJobs.toList().forEach { it.cancel() }
        entries.values.forEach { entry ->
            entry.locked.set(true)
            entry.job?.cancel()
        }
        entries.clear()
        _items.value = emptyList()
        _jobs.value = emptyList()
        _queuedCount.value = 0
        _queueIssue.value = null
        transientJobs.clear()
        sources.lock()
        exportStore.lock()
        _policyBlock.value = null
        // TransferForegroundService observes the now-empty rows and stops itself.
    }

    /** Quiesce active transfer writers before Forget cleanup without locking exportStore. */
    internal fun quiesceWritersForForget() {
        drainCancel?.set(true)
        batchJobs.toList().forEach { it.cancel() }
        entries.values.forEach { entry ->
            entry.locked.set(true)
            entry.job?.cancel()
        }
    }

    /** After retirement and CallFence drain, also join receipt writers outside native calls. */
    internal fun awaitWritersForForget() = kotlinx.coroutines.runBlocking {
        (batchJobs.toList() + entries.values.mapNotNull { it.job }).forEach { it.join() }
        drainMutex.withLock { /* any admitted initialization/enqueue has finished */ }
    }

    /** A fresh process must authenticate durable ownership, not confuse locked RAM with no work.
     * This path never initializes the upload queue, reclaims grants or resumes publications. */
    internal fun cleanupPendingExportsForForget(sessionKey: () -> ByteArray) =
        finishExportsForForget(sessionKey, abandonUncertain = false)

    /** Retry of a confirmed Forget that names and abandons its unresolved creations
     * ([unresolvedForForget]). Local only: the provider is asked nothing about them; see
     * [ForgetExportCleanup]. Fail-closed for everything the installation does know. */
    internal fun abandonUnresolvedExportsForForget(sessionKey: () -> ByteArray) =
        finishExportsForForget(sessionKey, abandonUncertain = true)

    private fun finishExportsForForget(sessionKey: () -> ByteArray, abandonUncertain: Boolean) {
        val opened = !exportStore.unlocked
        try {
            if (opened) {
                if (!exportStore.hasReceipts()) { _unresolvedForForget.value = null; return }
                // Without a key (an explicit Lock erased it) nothing sealed can have changed, so the
                // names learned by an earlier authenticated attempt stay offered.
                val key = sessionKey()
                try { exportStore.unlock(key, strict = true) } finally { key.fill(0) }
            }
            _unresolvedForForget.value = null
            ForgetExportCleanup.finish(exportStore, abandonUncertain) { uri, tree ->
                val treeUri = Uri.parse(tree)
                hasExportGrant(treeUri) && deleteOwnedSafUri(Uri.parse(uri), treeUri)
            }
            // Cleanup is now confirmed. Remove receipts before erasing the vault key so a death
            // between vault.reset and onReset cannot strand sealed, already-clean receipts.
            exportStore.wipe()
        } catch (e: SsyncError) {
            if (e.isUnresolvedExport()) _unresolvedForForget.value = ForgetExportCleanup.uncertain(exportStore)
            throw e
        } finally { if (opened) exportStore.lock() }
    }

    /** Regrant only a tree named by authenticated outstanding ownership; never relink or export. */
    internal fun regrantForForget(tree: Uri, sessionKey: () -> ByteArray) {
        val key = sessionKey()
        try {
            exportStore.unlock(key, strict = true)
            if (exportStore.all().none { tree.toString() in it.pendingOwnedUris.values }) {
                throw SsyncError.Io("Choose the original export folder")
            }
            if (!persistExportGrant(tree)) throw SsyncError.Io("Could not restore folder access")
        } finally { key.fill(0); exportStore.lock() }
    }

    /** Forget: wipe the source store and release every persisted URI grant. Blocking; throws on failure. */
    internal fun forgetSources() {
        _unresolvedForForget.value = null
        // The session key was retired before Forget reaches here, so the sealed URI lists are no
        // longer readable. Release all persisted upload/relink and export grants, then wipe both stores.
        val resolver = app.contentResolver
        for (p in resolver.persistedUriPermissions) runCatching { releaseGrant(p, retainRead = false) }
        sources.wipe()
        exportStore.wipe()
        if (resolver.persistedUriPermissions.isNotEmpty()) throw SsyncError.Io("Could not release transfer sources")
        transientJobs.clear()
        _jobs.value = emptyList()
    }

    /**
     * Prunes dead durable records and orphaned picker grants after a crash. This app persists URI
     * grants in TransferManager for uploads/relinks and durable exports; shares are transient, so
     * every persisted grant absent from live sealed source or export records belongs to a finished
     * or killed transfer. Do not apply this policy to any other app subsystem without adding ownership.
     */
    private fun reclaimOrphanGrants(jobs: List<TransferJobInfo> = queue.jobs()) {
        val live = jobs.filter { it.state != TransferJobState.Done }.associate { it.id to it.nodeId }
        for (record in sources.all()) if (live[record.jobId] != record.nodeId) {
            sources.remove(record.jobId)
            transientJobs -= record.jobId
        }
        releaseUnreferencedGrants()
    }

    private fun releaseUnreferencedGrants() {
        if (!sources.unlocked) return
        if (!exportStore.unlocked && runCatching { exportStore.hasReceipts() }.getOrDefault(true)) return
        if (otherSlotHasDurableRecords()) return
        val exportRecords = if (exportStore.unlocked) exportStore.all() else emptyList()
        val pendingCleanupTrees = exportRecords.flatMap { it.pendingOwnedUris.values }.toSet()
        val referencedRead = sources.all().map { it.tree ?: it.uri }.toSet() +
            exportRecords.map { it.destUri }.toSet() + pendingCleanupTrees
        val referencedWrite = exportRecords.map { it.destUri }.toSet() + pendingCleanupTrees
        for (permission in app.contentResolver.persistedUriPermissions) {
            runCatching {
                val uri = permission.uri.toString()
                releaseGrant(permission, retainRead = uri in referencedRead, retainWrite = uri in referencedWrite)
            }
        }
    }

    private fun otherSlotHasDurableRecords(): Boolean = runCatching {
        val slots = app.settings.hostInstances.value
        if (slots.size <= 1) return false
        val active = app.currentSlotId
        slots.any { slot ->
            slot.id != active && (
                app.slotSourceStoreFile(slot.id).listFiles()?.any { it.name != "generation" } == true ||
                    app.slotExportStoreDir(slot.id).listFiles()?.any { it.name != "generation" } == true
                )
        }
    }.getOrDefault(false)

    private fun persistGrant(uri: Uri): Boolean = try {
        app.contentResolver.takePersistableUriPermission(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION)
        true
    } catch (_: SecurityException) {
        false // a share or a provider without persistable grants: usable until this process ends
    }

    private fun hasExportGrant(uri: Uri): Boolean =
        app.contentResolver.persistedUriPermissions.any {
            it.uri == uri && it.isReadPermission && it.isWritePermission
        }

    private fun isValidExportDestination(uri: Uri, tree: Boolean): Boolean = try {
        val doc = if (tree) DocumentFile.fromTreeUri(app, uri) else DocumentFile.fromSingleUri(app, uri)
        doc != null && doc.exists() && (if (tree) doc.isDirectory else doc.isFile)
    } catch (_: Exception) {
        false
    }

    private fun persistExportGrant(uri: Uri): Boolean = try {
        app.contentResolver.takePersistableUriPermission(
            uri,
            Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION,
        )
        true
    } catch (_: SecurityException) {
        false
    }

    private fun releaseGrant(permission: UriPermission, retainRead: Boolean, retainWrite: Boolean = false) {
        val resolver = app.contentResolver
        val releaseRead = permission.isReadPermission && !retainRead
        val releaseWrite = permission.isWritePermission && !retainWrite
        val flags = (if (releaseRead) Intent.FLAG_GRANT_READ_URI_PERMISSION else 0) or
            (if (releaseWrite) Intent.FLAG_GRANT_WRITE_URI_PERMISSION else 0)
        if (flags == 0) return
        try { resolver.releasePersistableUriPermission(permission.uri, flags) }
        catch (_: SecurityException) {
            if (resolver.persistedUriPermissions.any {
                    it.uri == permission.uri && ((releaseRead && it.isReadPermission) || (releaseWrite && it.isWritePermission))
                }) throw SsyncError.Io("Could not release transfer source")
        }
    }

    // -- enqueue (durable) --

    data class UploadFile(
        val uri: Uri,
        val relativePath: String,
        val size: ULong,
        val mime: String,
        val lastModified: Long?,
    )

    /** A pre-checked batch belongs to the unlocked window that opened its picker. */
    class UploadPlan internal constructor(
        internal val owner: Installation,
        val parentId: String,
        /** The first admission window only; the staged tail is never materialized before it is admitted. */
        val files: List<UploadFile>,
        /** Conflicts inside [files]; the staged tail is conflict-checked at its own admission. */
        val conflicts: List<UploadConflict>,
        /** True when entries beyond [files] await admission as a staged tail. */
        val staged: Boolean,
        internal val sourceTree: Uri?,
        /** The unenumerated tail; for a tree it is the traversal and may hold the open provider cursor. */
        internal val tail: Iterator<UploadFile>?,
        internal val windowConflicts: Map<String, UploadConflict>,
    ) {
        @Volatile private var tailClosed = false
        /** True once [startPlan] handed the tail to a running admission. */
        @Volatile internal var started = false
            private set

        /** The admission owns the tail from here; only its completion releases it. */
        internal fun markStarted() {
            started = true
        }

        /** Drops an unadmitted tail and its open provider cursor. No-op once [startPlan] owns it. */
        internal fun abandon() {
            if (!started) releaseTail()
        }

        /** Releases the tail for good; idempotent and safe from any thread. */
        internal fun releaseTail() {
            if (tailClosed) return
            tailClosed = true
            (tail as? AutoCloseable)?.close()
        }
    }

    /** Describe and check conflicts for the first window (blocking; call on IO). Nothing starts
     * until [startPlan]; a staged tail is described and checked only when its stage is admitted. */
    internal fun planUploads(owner: Installation, parentId: String, uris: List<Uri>) = owner.call {
        plan(owner, parentId, uris.asSequence().map(::describe))
    }

    /** Direct local files and/or folders picked through the in-app storage browser. */
    internal fun planUploadLocalPaths(owner: Installation, parentId: String, paths: List<File>) = owner.call {
        val walk = LocalPathsWalk(paths, cancelled = { !owner.current })
        try {
            plan(owner, parentId, walk)
        } catch (e: Exception) {
            walk.close()
            throw e
        }
    }

    /** Combined MediaStore URIs + direct local files/folders picked across both tabs in DeviceStoragePicker. */
    internal fun planUploadMixed(owner: Installation, parentId: String, uris: List<Uri>, paths: List<File>) = owner.call {
        val walk = LocalPathsWalk(paths, cancelled = { !owner.current })
        val combined = object : Sequence<UploadFile>, Iterator<UploadFile>, AutoCloseable {
            private val uriIter = uris.iterator()
            override fun iterator(): Iterator<UploadFile> = this
            override fun hasNext(): Boolean = uriIter.hasNext() || walk.hasNext()
            override fun next(): UploadFile =
                if (uriIter.hasNext()) describe(uriIter.next()) else walk.next()
            override fun close() = walk.close()
        }
        try {
            plan(owner, parentId, combined)
        } catch (e: Exception) {
            combined.close()
            throw e
        }
    }

    /**
     * Enumerates the picked tree through the bounded [SourceTreeWalk]: one projected child cursor
     * per directory, streamed lazily into the staged admission, never offset-paginated. The walk
     * is closed when planning fails; once started, the admission releases the tail at completion.
     */
    internal fun planUploadTree(owner: Installation, parentId: String, tree: Uri) = owner.call {
        val treeId = runCatching { DocumentsContract.getTreeDocumentId(tree) }.getOrNull()
            ?: throw SsyncError.Io(RELINK_REQUIRED)
        val rootName = queryName(DocumentsContract.buildDocumentUriUsingTree(tree, treeId)) ?: ""
        val walk: SourceTreeWalk<UploadFile> = SourceTreeWalk(
            source = SafChildSource(app.contentResolver, tree),
            rootDocumentId = treeId,
            rootName = rootName,
            cancelled = { !owner.current },
            describe = { entry, relativePath -> treeFile(tree, entry, relativePath) },
        )
        try {
            plan(owner, parentId, walk, tree)
        } catch (e: Exception) {
            walk.close()
            throw e
        }
    }

    /** One tree row to an upload source; a provider reporting no size keeps the open fallback. */
    private fun treeFile(tree: Uri, entry: SourceEntry, relativePath: String): UploadFile {
        val uri = DocumentsContract.buildDocumentUriUsingTree(tree, entry.documentId)
        return UploadFile(uri, relativePath, entry.size ?: querySize(uri), entry.mime, entry.lastModified)
    }

    private fun plan(owner: Installation, parentId: String, enumerated: Sequence<UploadFile>, tree: Uri? = null): UploadPlan {
        val rest = enumerated.iterator()
        val files = ArrayList<UploadFile>(ADMISSION_WINDOW)
        while (files.size < ADMISSION_WINDOW && rest.hasNext()) files.add(rest.next())
        val staged = rest.hasNext()
        val conflicts = if (files.isEmpty()) emptyList() else app.transferVault.checkUploadConflicts(parentId, files.mapIndexed { i, f ->
            UploadCandidate(local_id = i.toString(), relative_path = f.relativePath, size = f.size, mtime_ms = f.lastModified ?: 0L)
        })
        return UploadPlan(owner, parentId, files, conflicts, staged, tree, if (staged) rest else null, conflicts.associateBy { it.local_id })
    }

    /**
     * Admits the plan in bounded stages: each stage is conflict-checked and every enqueued row is
     * associated with its source before a worker can open it. A staged tail is described and
     * admitted only when its stage runs; [cancelPending] drops it unenumerated. [choices] keys are
     * the reviewed `local_id`s; [fallback] decides tail conflicts the review never showed
     * (null keeps the review's pre-filled defaults).
     */
    fun startPlan(plan: UploadPlan, choices: Map<String, ConflictChoice>, fallback: ConflictChoice? = null): Job {
        val owner = plan.owner
        plan.markStarted()
        val admission = StagedAdmission(
            window = ADMISSION_WINDOW,
            items = plan.files.asSequence() + (plan.tail?.asSequence() ?: emptySequence()),
            describe = { file -> UploadCandidate(relative_path = file.relativePath, size = file.size, mtime_ms = file.lastModified ?: 0L) },
            check = { candidates ->
                val windowEnd = plan.files.size
                val (reviewed, unreviewed) = candidates.partition { it.local_id.toInt() < windowEnd }
                reviewed.mapNotNull { plan.windowConflicts[it.local_id] } +
                    if (unreviewed.isEmpty()) emptyList() else app.transferVault.checkUploadConflicts(plan.parentId, unreviewed)
            },
            decide = { conflict -> choices[conflict.local_id] ?: stagedChoice(conflict, fallback) },
            admit = { file, policy ->
                try { enqueueDurable(owner, plan.parentId, file, policy, plan.sourceTree); true }
                catch (e: Exception) { reportFailure(owner, e); false }
            },
        )
        admissions += admission
        _admitting.value = true
        val batch = scope.launch {
            try {
                while (true) {
                    val stage = drainMutex.withLock {
                        owner.call {
                            initialize(owner)
                            val result = admission.stage()
                            if (result.finished && owner.current) releaseUnreferencedGrants()
                            result
                        }
                    }
                    if (stage.finished) break
                }
            } catch (e: CancellationException) {
                admission.cancel()
                throw e
            } catch (e: Exception) {
                admission.cancel()
                reportFailure(owner, e)
            }
            requestDrain(owner, wakeNow = true)
            drainImmediateIfNeeded(owner)
        }
        batchJobs += batch
        batch.invokeOnCompletion {
            plan.releaseTail()
            batchJobs -= batch
            admissions -= admission
            _admitting.value = admissions.isNotEmpty()
        }
        return batch
    }

    private fun reportFailure(owner: Installation, e: Exception) {
        if (e is CancellationException) throw e
        if (e is SsyncError && (e.isLocked() || e is SsyncError.Cancelled)) return
        val msg = when {
            e.message == SOURCE_CHANGED -> R.string.transfer_source_changed
            e is SsyncError -> e.messageId()
            else -> R.string.err_io
        }
        owner.publish { _queueIssue.value = msg }
    }

    private fun enqueueDurable(owner: Installation, parentId: String, file: UploadFile, policy: ConflictPolicy, tree: Uri?) {
        val dir = ensureFolders(owner, parentId, file.relativePath.substringBeforeLast('/', ""))
        val name = file.relativePath.substringAfterLast('/')
        val thumb = RamThumbs.forUpload(app, file.uri, file.mime, name)
        val previous = app.transferVault.transferList(0u, 1u).firstOrNull()?.id
        val id = try {
            if (!owner.current) throw SsyncError.Cancelled()
            app.transferVault.transferEnqueue(
                parent_id = dir, relative_path = name, size = file.size, mtime_ms = file.lastModified ?: 0L,
                policy = policy, thumb_jpeg = thumb, mime = file.mime,
            )
        } finally { thumb?.fill(0) }
        if (previous != null && id <= previous) {
            // Core may return an existing job for identical destination metadata. Never silently
            // switch its source (which may already have acknowledged chunks) to another URI.
            if (sources.all().none { it.jobId == id && it.uri == file.uri.toString() && it.tree == tree?.toString() }) {
                throw SsyncError.Conflict("Another source is already queued for this upload")
            }
            return
        }
        try {
            val job = app.transferVault.transferList(0u, 1u).singleOrNull { it.id == id }
                ?: throw SsyncError.Io("Could not associate the upload source")
            val grant = tree ?: file.uri
            val persisted = hasDurableSourceAccess(grant, tryPersistGrant = true)
            val record = TransferSourceStore.Record(id, job.nodeId, file.uri.toString(), tree?.toString(), file.lastModified)
            owner.publish {
                sources.put(record, persisted)
                if (!persisted) transientJobs += id
            }
        } catch (e: Exception) {
            runCatching { app.transferVault.transferRemove(id) }
            throw e
        }
    }

    private fun isDirectFileUri(uri: Uri) = uri.scheme == ContentResolver.SCHEME_FILE

    private fun isMediaStoreUri(uri: Uri) =
        uri.scheme == ContentResolver.SCHEME_CONTENT && uri.authority == MediaStore.AUTHORITY

    private fun hasReadGrant(uri: Uri) = app.contentResolver.persistedUriPermissions.any { it.uri == uri && it.isReadPermission }

    private fun hasDurableSourceAccess(target: Uri, tryPersistGrant: Boolean): Boolean =
        isSourceDurableAcrossRestarts(
            isDirectFile = isDirectFileUri(target),
            isMediaStore = isMediaStoreUri(target),
            hasDirectStorage = { hasDirectStoragePermission(app) },
            hasReadGrant = { hasReadGrant(target) },
            tryPersistGrant = { tryPersistGrant && persistGrant(target) },
            hasMediaPermission = { hasMediaReadPermission(app) },
        )

    private fun ensureFolders(owner: Installation, parentId: String, path: String): String {
        var dir = parentId
        for (segment in path.split('/').filter { it.isNotEmpty() && it != "." }) {
            if (!owner.current) throw SsyncError.Cancelled()
            val existing = app.transferVault.lookupExactChildren(dir, segment)
            val folder = existing.firstOrNull { it.kind == NodeKind.Dir }
                ?: existing.firstOrNull()?.let { throw SsyncError.Conflict("file and directory names collide") }
                ?: app.transferVault.createFolder(dir, segment)
            dir = folder.id
        }
        return dir
    }

    // -- drain --

    internal fun requestDrain(owner: Installation = app.installation, wakeNow: Boolean = false) {
        val jobs = refresh(owner) ?: return
        if (jobs.none { it.state == TransferJobState.Queued || it.state == TransferJobState.Running }) return
        owner.publish {
            when (_policyBlock.value) {
                PolicyBlockReason.Paused -> Unit
                PolicyBlockReason.Schedule -> scheduleWindow(owner)
                else -> Jobs.enqueueUploads(app, owner, wakeNow && _policyBlock.value == null) // NetworkType.CONNECTED and core reclassification at admission
            }
        }
    }

    /**
     * Drains transient (non-persistable Share / GET_CONTENT) uploads immediately in-process while
     * the receiving Activity's temporary URI grant is active, and acts as an in-app fallback if
     * WorkManager is unavailable in an isolated profile such as Samsung Secure Folder.
     */
    private suspend fun drainImmediateIfNeeded(owner: Installation) {
        if (!owner.current) return
        if (transientJobs.isEmpty() && !app.schedulerUnavailable.value) return
        if (_policyBlock.value != null) return
        if (app.uploadRetryGate.remainingMillis() > 0L || app.rateLimitGate.remainingMillis() > 0L) return
        when (val outcome = backgroundDrain(owner, isStopped = { false })) {
            DrainOutcome.Ran, DrainOutcome.Cancelled -> Unit
            is DrainOutcome.Blocked -> if (outcome.reason == PolicyBlockReason.Schedule) scheduleWindow(owner)
            is DrainOutcome.Failed -> {
                owner.publish { recordWorkerRefusal(outcome.error, app.rateLimitGate, app.uploadRetryGate) }
                if (!retryWorker(outcome.error, 0) || app.schedulerUnavailable.value) {
                    reportDrainError(owner, outcome.error)
                } else {
                    requestDrain(owner, wakeNow = false)
                }
            }
        }
    }

    internal fun onPolicyChanged(owner: Installation = app.installation) {
        requestDrain(owner, wakeNow = true)
        reconcilePolicyPins(owner)
    }

    private fun reconcilePolicyPins(owner: Installation) {
        try {
            owner.call {
                val block = app.transferVault.transferPolicyBlock()
                if ((block == null || block == PolicyBlockReason.Schedule) && !app.transferVault.pin_download_step(0u).done) {
                    if (block == null) Jobs.wakePolicyPins(app, owner) else scheduleWindow(owner)
                }
            }
        } catch (e: Exception) { reportFailure(owner, e) }
    }

    internal fun onNetworkChanged() {
        val owner = app.installation
        scope.launch {
            try {
                owner.call { app.transferVault.setNetworkClass(currentNetworkClass(app)) }
                requestDrain(owner, wakeNow = true)
                if (app.settings.transferPolicy.value.wifiLanOnly) reconcilePolicyPins(owner)
            } catch (e: Exception) { reportFailure(owner, e) }
        }
    }

    internal fun scheduleWindow(owner: Installation) {
        val delay = nextWindowStartMs(app.settings.transferPolicy.value, System.currentTimeMillis())
        owner.publish { Jobs.enqueueUploadWake(app, owner, delay.coerceAtLeast(1_000L)) }
    }

    internal suspend fun backgroundDrain(
        owner: Installation,
        isStopped: () -> Boolean,
        onProgress: (Int, Int) -> Unit = { _, _ -> },
    ): DrainOutcome = drainMutex.withLock {
        if (!owner.current || isStopped()) return@withLock DrainOutcome.Cancelled
        val token = AtomicBoolean(false)
        drainCancel = token
        drainMeter.reset()
        try {
            owner.call {
                initialize(owner)
                var lastRefresh = 0L
                try {
                    queue.drain(cancel = { !owner.current || token.get() || isStopped() }, onProgress = { done, _ ->
                        owner.publish { drainMeter.tick(done.toLong()) }
                        val now = SystemClock.elapsedRealtime()
                        if (now - lastRefresh >= REFRESH_MS) {
                            lastRefresh = now
                            val active = refresh(owner).orEmpty().filter { it.state == TransferJobState.Queued || it.state == TransferJobState.Running }
                            owner.publish { onProgress(active.size, percent(active.sumOf { it.bytesDone.toLong() }, active.sumOf { it.size.toLong() })) }
                        }
                    }).let { outcome ->
                        // An overtaken native request is retryable; a caller/owner stop is not.
                        if (outcome == DrainOutcome.Cancelled && owner.current && !token.get() && !isStopped())
                            DrainOutcome.Failed(SsyncError.Cancelled()) else outcome
                    }
                } finally {
                    refresh(owner)?.let { if (owner.current) reclaimOrphanGrants(it) }
                }
            }
        } catch (e: SsyncError.Cancelled) { DrainOutcome.Cancelled }
        catch (e: SsyncError) { DrainOutcome.Failed(e) }
        catch (_: Exception) { DrainOutcome.Failed(SsyncError.Io("Could not drain uploads")) }
        finally {
            drainCancel = null
            drainMeter.reset()
        }
    }

    private fun TransferJobInfo.row(relink: Boolean, transient: Boolean): TransferItem = TransferItem(
        id = JOB_PREFIX + id,
        kind = TransferKind.Upload,
        displayName = name,
        bytesDone = bytesDone.toLong(),
        bytesTotal = size.toLong(),
        status = when (state) {
            TransferJobState.Queued -> TransferStatus.Pending
            TransferJobState.Running -> TransferStatus.Running
            TransferJobState.Done -> TransferStatus.Completed
            TransferJobState.Failed -> TransferStatus.Failed
            TransferJobState.Cancelled -> TransferStatus.Cancelled
        },
        issue = issueRes(),
        jobId = id,
        relink = relink,
        transient = transient && state == TransferJobState.Queued,
    )

    private fun resolveSource(job: TransferJobInfo): UploadByteSource? {
        val record = sources.resolve(job.id, job.nodeId) ?: return null
        val uri = Uri.parse(record.uri)
        val tree = record.tree?.let(Uri::parse)
        val target = tree ?: uri
        val readable = hasDurableSourceAccess(target, tryPersistGrant = false)
        if (job.id !in transientJobs && !readable) return null
        val source = try {
            SafByteSource.open(app.contentResolver, uri, job.size) {
                // Core calls len again after reading. Reject a changed snapshot before it can be published.
                if (record.lastModified != null && queryModified(uri) != record.lastModified) {
                    throw SsyncError.Io(SOURCE_CHANGED)
                }
            }
        } catch (_: SecurityException) {
            return null
        } catch (_: FileNotFoundException) {
            return null
        } catch (_: Exception) {
            throw SsyncError.Io(RELINK_REQUIRED)
        }
        return try {
            if (source.len() != job.size) throw SsyncError.Io(SOURCE_CHANGED)
            source
        } catch (e: Exception) {
            source.close()
            throw e
        }
    }

    // -- queue controls --

    fun setFilter(value: TransferFilter) {
        filter.value = value
    }

    internal fun pause(owner: Installation) = setPaused(owner, true)
    internal fun resume(owner: Installation) = setPaused(owner, false)

    private fun setPaused(owner: Installation, value: Boolean) {
        scope.launch {
            try {
                app.settings.editTransferPolicy(owner, app.transferVault::setTransferPolicy) { it.copy(paused = value) }
                owner.publish {
                    paused = value
                    _pausedFlow.value = value
                }
                onPolicyChanged(owner)
            } catch (e: Exception) { reportFailure(owner, e) }
        }
    }

    internal fun cancelItem(id: String, owner: Installation) {
        if (!owner.current) return
        val jobId = durableId(id)
        if (jobId != null) {
            drainCancel?.set(true)
            editQueue(owner, requireInit = false) { app.transferVault.transferCancel(jobId) }
        } else entries[id]?.let(::cancelEntry)
    }

    internal fun retryItem(id: String, owner: Installation) {
        if (!owner.current) return
        val jobId = durableId(id) ?: return retryExport(id)
        editQueue(owner) { app.transferVault.transferResume(jobId) }
    }

    /** Relink only an existing failed job to the same snapshot length. Keep the old grant on failure. */
    internal fun relink(id: String, uri: Uri, owner: Installation = app.installation) {
        val jobId = durableId(id) ?: return
        editQueue(owner) {
            val job = queue.jobs().firstOrNull { it.id == jobId && it.needsRelink() } ?: throw SsyncError.NotFound()
            val file = describe(uri)
            if (file.size != job.size) throw SsyncError.InvalidArgument(SOURCE_CHANGED)
            val old = sources.resolve(job.id, job.nodeId)
            if (old?.lastModified != null && file.lastModified != old.lastModified) throw SsyncError.InvalidArgument(SOURCE_CHANGED)
            val persisted = hasDurableSourceAccess(uri, tryPersistGrant = true)
            try {
                owner.publish {
                    sources.put(TransferSourceStore.Record(jobId, job.nodeId, uri.toString(), null, file.lastModified), persisted)
                    if (persisted) transientJobs -= jobId else transientJobs += jobId
                }
                app.transferVault.transferResume(jobId)
            } finally {
                if (owner.current) releaseUnreferencedGrants()
            }
        }
    }

    internal fun removeItem(id: String, owner: Installation) {
        if (!owner.current) return
        val jobId = durableId(id)
        if (jobId == null) {
            if (_items.value.any { it.id == id && it.terminal }) {
                entries.remove(id)
                _items.update { list -> list.filterNot { it.id == id } }
                if (exportStore.unlocked) {
                    cleanupPendingOwnedUris(id)
                    exportStore.remove(id)
                    runCatching { releaseUnreferencedGrants() }
                }
            }
        } else editQueue(owner, requireInit = false) {
            try {
                app.transferVault.transferRemove(jobId)
            } catch (_: SsyncError.NotFound) {
                // Already removed from core SQLite; refresh UI below.
            }
            if (sources.unlocked) runCatching { sources.remove(jobId) }
            transientJobs -= jobId
        }
    }

    internal fun cancelAll(owner: Installation) {
        if (!owner.current) return
        drainCancel?.set(true)
        editQueue(owner, requireInit = false) {
            for (job in queue.jobs()) if (job.state == TransferJobState.Queued || job.state == TransferJobState.Running) {
                app.transferVault.transferCancel(job.id)
            }
        }
        entries.values.filter { entry -> _items.value.any { it.id == entry.id && it.active } }.forEach(::cancelEntry)
    }

    /**
     * Pending-only stop: the queue control distinct from [cancelAll]. Closes every admission gate
     * so no staged folder tail is admitted afterwards, stops durable jobs that have not started
     * and export rows that have not begun, and lets running transfers finish on their own. Active
     * and completed rows are retained; every stopped row stays visible as [TransferStatus.Cancelled]
     * with its journal, source and grant intact for a later retry.
     */
    internal fun cancelPending(owner: Installation) {
        if (!owner.current) return
        for (admission in admissions) admission.cancel()
        entries.values.filter { entry -> _items.value.any { it.id == entry.id && it.status == TransferStatus.Pending } }
            .forEach(::cancelEntry)
        editQueue(owner, requireInit = false) { cancelPendingJobs(app.transferVault, queue.jobs()) }
    }

    internal fun clearFinished(owner: Installation) {
        if (!owner.current) return
        editQueue(owner, requireInit = false) {
            for (job in queue.jobs()) if (job.state != TransferJobState.Queued && job.state != TransferJobState.Running) {
                app.transferVault.transferRemove(job.id)
                if (sources.unlocked) runCatching { sources.remove(job.id) }
                transientJobs -= job.id
            }
        }
        val done = _items.value.filterNot { it.active }.map { it.id }.toSet()
        done.forEach { id ->
            entries.remove(id)
            if (durableId(id) == null && exportStore.unlocked) {
                cleanupPendingOwnedUris(id)
                exportStore.remove(id)
            }
        }
        if (exportStore.unlocked) runCatching { releaseUnreferencedGrants() }
        _items.update { list -> list.filterNot { it.id in done } }
    }

    private fun editQueue(owner: Installation, requireInit: Boolean = true, change: () -> Unit) {
        scope.launch {
            try {
                drainMutex.withLock {
                    owner.call {
                        if (requireInit) initialize(owner) else runCatching { initialize(owner) }
                        change()
                        owner.publish { _queueIssue.value = null }
                        if (owner.current && sources.unlocked) runCatching { reclaimOrphanGrants() }
                    }
                }
            } catch (e: Exception) { reportFailure(owner, e) }
            requestDrain(owner)
            drainImmediateIfNeeded(owner)
        }
    }

    internal fun reportDrainError(owner: Installation, e: SsyncError) {
        if (e is SsyncError.Cancelled) owner.publish { _queueIssue.value = R.string.err_cancelled }
        else reportFailure(owner, e)
    }

    internal fun retryDrain(owner: Installation) {
        owner.publish { _queueIssue.value = null }
        scope.launch { requestDrain(owner, wakeNow = true) }
    }

    /** Publish only under the same owner that fetched the names and policy state. */
    private fun refresh(owner: Installation): List<TransferJobInfo>? = try {
        owner.call {
            val jobs = queue.jobs()
            val block = app.transferVault.transferPolicyBlock()
            owner.publish {
                _jobs.value = jobs
                _queuedCount.value = jobs.count { it.state == TransferJobState.Queued || it.state == TransferJobState.Running }
                _policyBlock.value = block
            }
            jobs
        }
    } catch (e: Exception) { reportFailure(owner, e); null }

    internal fun refreshDurableQueue(owner: Installation = app.installation) {
        scope.launch { refresh(owner) }
    }

    private fun durableId(id: String): ULong? = id.removePrefix(JOB_PREFIX).toULongOrNull()?.takeIf { id.startsWith(JOB_PREFIX) }

    private fun retryExport(id: String) {
        val entry = entries[id] ?: return
        val status = _items.value.firstOrNull { it.id == id }?.status ?: return
        if (status != TransferStatus.Failed && status != TransferStatus.Cancelled) return
        entry.cancel.set(false)
        updateItem(id) { it.copy(status = TransferStatus.Pending, bytesDone = 0, speedBps = 0, etaSeconds = 0, issue = null) }
        dispatch(entry)
    }

    /** Seeds RAM-only rows without starting the foreground service (for isolated UI tests). */
    internal fun seed(vararg seeded: TransferItem) {
        for (item in seeded) entries[item.id] = Entry(item.id, Spec.ExportTree(emptyList(), Uri.EMPTY), app.installation)
        _items.update { it + seeded }
    }

    /** Overall throughput of running rows (exports and the running drain), bytes per second. */
    val speedBps: StateFlow<Long> =
        combine(_items, _drainSpeed) { list, drain -> list.filter { it.status == TransferStatus.Running }.sumOf { it.speedBps } + drain }
            .stateIn(scope, SharingStarted.Eagerly, 0L)

    val isPaused: Boolean get() = paused
    private val _pausedFlow = MutableStateFlow(false)
    val pausedFlow: StateFlow<Boolean> = _pausedFlow.asStateFlow()

    // -- exports (durable bounded staging + verified SAF publication) --

    /** Single-file export to an `ACTION_CREATE_DOCUMENT` result. */
    internal fun enqueueExportFile(node: Node, dest: Uri, owner: Installation = app.installation) {
        editQueue(owner) {
            ensureExportStoreUnlocked(owner)
            val jobId = "exp-${java.util.UUID.randomUUID()}"
            val grantPersisted = persistExportGrant(dest)
            exportStore.put(
                DurableExportStore.ExportRecord(
                    jobId = jobId,
                    isTree = false,
                    destUri = dest.toString(),
                    nodes = listOf(node.toExportRef()),
                    totalBytes = node.size.toLong(),
                    grantPersisted = grantPersisted,
                )
            )
            start(Entry(jobId, Spec.ExportFile(node, dest), owner), node.display_name, TransferKind.Export, node.size.toLong())
        }
    }

    /** Recursive folder/multi export into an `ACTION_OPEN_DOCUMENT_TREE` result. */
    internal fun enqueueExportTree(nodes: List<Node>, tree: Uri, owner: Installation = app.installation) {
        if (nodes.isEmpty()) return
        editQueue(owner) {
            ensureExportStoreUnlocked(owner)
            val jobId = "exp-${java.util.UUID.randomUUID()}"
            val grantPersisted = persistExportGrant(tree)
            exportStore.put(
                DurableExportStore.ExportRecord(
                    jobId = jobId,
                    isTree = true,
                    destUri = tree.toString(),
                    nodes = nodes.map { it.toExportRef() },
                    totalBytes = 0L,
                    grantPersisted = grantPersisted,
                )
            )
            start(Entry(jobId, Spec.ExportTree(nodes, tree), owner), nodes.first().display_name, TransferKind.Export, 0L)
        }
    }

    internal fun isTreeExport(jobId: String): Boolean =
        exportStore.unlocked && exportStore.get(jobId)?.isTree == true

    /** Relink a pending export whose SAF URI grant was missing or revoked. */
    internal fun relinkExport(jobId: String, newDest: Uri, owner: Installation = app.installation) {
        if (!owner.current || !exportStore.unlocked) return
        val record = exportStore.get(jobId) ?: return
        // Keep the prior encrypted journal and ownership receipts intact unless the replacement
        // destination has a durable grant and is the same SAF destination kind.
        if (!isValidExportDestination(newDest, record.isTree)) return
        if (!persistExportGrant(newDest) || !hasExportGrant(newDest)) return
        exportStore.updateDestUri(jobId, newDest.toString(), grantPersisted = true)
        val nodes = record.nodes.map { it.toNode() }
        if (nodes.isEmpty()) return
        val spec = if (record.isTree) Spec.ExportTree(nodes, newDest) else Spec.ExportFile(nodes.first(), newDest)
        val entry = Entry(jobId, spec, owner)
        owner.publish {
            entries[jobId]?.job?.cancel()
            entries[jobId] = entry
            _items.update { list ->
                val updated = TransferItem(jobId, TransferKind.Export, nodes.first().display_name, bytesTotal = record.totalBytes)
                if (list.any { it.id == jobId }) list.map { if (it.id == jobId) updated else it } else list + updated
            }
            startService()
            dispatch(entry)
        }
    }

    private fun reopenPendingExports(owner: Installation) {
        if (!owner.current || !exportStore.unlocked) return
        for (record in exportStore.all()) {
            for (tree in record.pendingOwnedUris.values.toSet()) {
                val treeUri = Uri.parse(tree)
                if (hasExportGrant(treeUri)) cleanupPendingOwnedUris(record.jobId, treeUri)
            }
            if (record.cleanupOnly) continue
            if (entries.containsKey(record.jobId)) continue
            val uri = Uri.parse(record.destUri)
            val nodes = record.nodes.map { it.toNode() }
            if (nodes.isEmpty()) {
                exportStore.remove(record.jobId)
                continue
            }
            val spec = if (record.isTree) Spec.ExportTree(nodes, uri) else Spec.ExportFile(nodes.first(), uri)
            if (!record.grantPersisted || !hasExportGrant(uri) || !isValidExportDestination(uri, record.isTree)) {
                val entry = Entry(record.jobId, spec, owner)
                owner.publish {
                    entries[record.jobId] = entry
                    _items.update {
                        it + TransferItem(
                            record.jobId,
                            TransferKind.Export,
                            nodes.first().display_name,
                            status = TransferStatus.Failed,
                            bytesTotal = record.totalBytes,
                            issue = R.string.err_io,
                            relink = true,
                        )
                    }
                }
                continue
            }
            start(Entry(record.jobId, spec, owner), nodes.first().display_name, TransferKind.Export, record.totalBytes)
        }
    }

    private fun Node.toExportRef() = DurableExportStore.NodeRef(
        id = id,
        displayName = display_name,
        mime = mime,
        isDir = kind == NodeKind.Dir,
        size = size.toLong(),
    )

    private fun DurableExportStore.NodeRef.toNode() = Node(
        id = id,
        parent_id = "",
        name = displayName,
        display_name = displayName,
        kind = if (isDir) NodeKind.Dir else NodeKind.File,
        size = size.toULong(),
        mtime_ms = 0L,
        mime = mime,
        width = 0u,
        height = 0u,
        duration_ms = 0uL,
        taken_at_ms = 0L,
        has_thumb = false,
        pin = PinState.None,
        local = LocalState.None,
    )

    private class Entry(val id: String, val spec: Spec, val owner: Installation) {
        val cancel = AtomicBoolean(false)
        val locked = AtomicBoolean(false)
        @Volatile var job: Job? = null
        // Speed metering state, touched only from the single transfer worker.
        var meterAt = SystemClock.elapsedRealtime()
        var meterBytes = 0L
        var speedBps = 0L
    }

    private sealed class Spec {
        data class ExportFile(val node: Node, val dest: Uri) : Spec()
        data class ExportTree(val nodes: List<Node>, val tree: Uri) : Spec()
    }

    private var nextId = 0L
    private fun newId(): String = synchronized(this) { "t${nextId++}" }

    private fun start(entry: Entry, displayName: String, kind: TransferKind, total: Long) {
        entry.owner.publish {
            entries[entry.id] = entry
            _items.update { it + TransferItem(entry.id, kind, displayName, bytesTotal = total) }
            startService()
            dispatch(entry)
        }
    }

    private fun dispatch(entry: Entry) {
        entry.job = scope.launch(worker) { runEntry(entry) }
    }

    private suspend fun runEntry(entry: Entry) {
        if (entry.cancel.get() || entry.locked.get() || !entry.owner.current) return
        try {
            updateItem(entry.id) { it.copy(status = TransferStatus.Running, issue = null) }
            when (val spec = entry.spec) {
                is Spec.ExportFile -> runExportFile(entry, spec)
                is Spec.ExportTree -> runExportTree(entry, spec)
            }
            updateItem(entry.id) { it.copy(status = TransferStatus.Completed, speedBps = 0, etaSeconds = 0) }
            if (exportStore.unlocked) {
                cleanupPendingOwnedUris(entry.id, (entry.spec as? Spec.ExportTree)?.tree)
                exportStore.finish(entry.id)
                runCatching { releaseUnreferencedGrants() }
            }
        } catch (e: CancellationException) {
            if (entry.locked.get() || !entry.owner.current) throw e
            updateItem(entry.id) { it.copy(status = TransferStatus.Cancelled, speedBps = 0, etaSeconds = 0) }
            if (exportStore.unlocked && entry.cancel.get()) {
                cleanupPendingOwnedUris(entry.id, (entry.spec as? Spec.ExportTree)?.tree)
                exportStore.finish(entry.id)
                runCatching { releaseUnreferencedGrants() }
            }
            throw e
        } catch (e: SsyncError) {
            val cancelled = entry.cancel.get() || (e is SsyncError.Cancelled && !entry.locked.get() && entry.owner.current)
            val needsRelink = !cancelled && !hasDestinationGrant(entry)
            if (cancelled && exportStore.unlocked) {
                cleanupPendingOwnedUris(entry.id, (entry.spec as? Spec.ExportTree)?.tree)
                exportStore.finish(entry.id)
                runCatching { releaseUnreferencedGrants() }
            }
            updateItem(entry.id) {
                it.copy(
                    status = if (cancelled) TransferStatus.Cancelled else TransferStatus.Failed,
                    issue = if (cancelled) null else e.messageId(),
                    relink = needsRelink,
                    speedBps = 0,
                    etaSeconds = 0,
                )
            }
        } catch (e: Exception) {
            val issue = if (isNoSpaceError(e)) R.string.err_no_space else R.string.err_io
            val needsRelink = !hasDestinationGrant(entry)
            updateItem(entry.id) { it.copy(status = TransferStatus.Failed, issue = issue, relink = needsRelink, speedBps = 0, etaSeconds = 0) }
        }
    }

    private suspend fun runExportFile(entry: Entry, spec: Spec.ExportFile) {
        checkLive(entry)
        val done = java.util.concurrent.atomic.AtomicLong(0)
        val total = spec.node.size.toLong()
        updateItem(entry.id) { it.copy(bytesTotal = total) }
        exportFile(entry, spec.node, spec.dest, done, total)
    }

    private suspend fun runExportTree(entry: Entry, spec: Spec.ExportTree) {
        checkLive(entry)
        cleanupPendingOwnedUris(entry.id)
        val root = DocumentFile.fromTreeUri(app, spec.tree) ?: throw SsyncError.Io("Could not open the destination")
        val done = java.util.concurrent.atomic.AtomicLong(0)
        val total = spec.nodes.sumOf { node ->
            if (node.kind == NodeKind.File) node.size.toLong()
            else runCatching { exportVault(entry.owner).folder_stats(node.id).total_bytes.toLong() }.getOrDefault(0L)
        }
        updateItem(entry.id) { it.copy(bytesTotal = total) }
        for (node in spec.nodes) exportNode(entry, node, root, done, total)
    }

    private fun publishedChildDirectory(parent: DocumentFile, publishedUri: String): DocumentFile? {
        val wanted = runCatching { DocumentsContract.getDocumentId(Uri.parse(publishedUri)) }.getOrNull() ?: return null
        return parent.listFiles().firstOrNull { child ->
            child.isDirectory && runCatching { DocumentsContract.getDocumentId(child.uri) }.getOrNull() == wanted
        }
    }

    internal fun uniqueChildName(destDir: DocumentFile, desiredName: String): String {
        if (destDir.findFile(desiredName) == null) return desiredName
        val dot = desiredName.lastIndexOf('.')
        val (stem, ext) = if (dot > 0) desiredName.substring(0, dot) to desiredName.substring(dot) else desiredName to ""
        var idx = 1
        while (true) {
            val candidate = "$stem ($idx)$ext"
            if (destDir.findFile(candidate) == null) return candidate
            idx++
        }
    }

    private suspend fun exportNode(
        entry: Entry,
        node: Node,
        destDir: DocumentFile,
        done: java.util.concurrent.atomic.AtomicLong,
        total: Long,
    ) {
        checkLive(entry)
        if (node.kind == NodeKind.File) {
            val existingPub = if (exportStore.unlocked) exportStore.get(entry.id)?.publishedNodes?.get(node.id) else null
            if (existingPub != null) {
                val verified = runCatching {
                    verifySafPublication(entry, Uri.parse(existingPub.destUri), existingPub.sizeBytes, existingPub.sha256)
                }.isSuccess
                if (verified) {
                    val now = done.addAndGet(existingPub.sizeBytes)
                    progress(entry, now, total)
                    return
                }
                if (exportStore.unlocked) exportStore.clearNodePublished(entry.id, node.id)
            }
            exportStore.reserveSafCreation(entry.id, node.id)
            val doc = entry.owner.call {
                val safeName = uniqueChildName(destDir, node.display_name)
                destDir.createFile(node.mime.ifEmpty { "application/octet-stream" }, safeName)
            } ?: throw SsyncError.Io("Could not create the destination file")
            exportStore.recordSafCreated(entry.id, node.id, doc.uri.toString())
            exportFile(entry, node, doc.uri, done, total, ownedSafUri = true)
            return
        }
        val existingDir = if (exportStore.unlocked) exportStore.get(entry.id)?.publishedNodes?.get(node.id) else null
        // documentfile 1.0.0's fromTreeUri() ignores the document segment and would return the picked
        // tree root for a published subfolder. Resolve the published folder as a directory child of
        // this parent instead, so resumed children land in it and never beside it.
        val existingDocDir = existingDir?.let { published -> entry.owner.call { publishedChildDirectory(destDir, published.destUri) } }
        if (existingDocDir == null) exportStore.reserveSafCreation(entry.id, node.id)
        val dir = existingDocDir ?: entry.owner.call {
            val safeName = uniqueChildName(destDir, node.display_name)
            destDir.createDirectory(safeName)
        } ?: throw SsyncError.Io("Could not create the destination folder")
        if (existingDocDir == null) {
            exportStore.recordSafCreated(entry.id, node.id, dir.uri.toString())
            exportStore.markNodePublished(
                entry.id,
                node.id,
                DurableExportStore.PublishedNode(dir.uri.toString(), 0L, ByteArray(0)),
            )
        }
        var offset = 0
        while (true) {
            checkLive(entry)
            val page = exportVault(entry.owner).list_children(node.id, SortKey.Name, false, offset.toUInt(), PAGE_SIZE.toUInt())
            if (page.isEmpty()) break
            for (child in page) exportNode(entry, child, dir, done, total)
            offset += page.size
            if (page.size < PAGE_SIZE) break
        }
    }

    private suspend fun exportFile(
        entry: Entry,
        node: Node,
        dest: Uri,
        done: java.util.concurrent.atomic.AtomicLong,
        total: Long,
        ownedSafUri: Boolean = false,
    ) {
        checkLive(entry)
        val existingPub = if (exportStore.unlocked) exportStore.get(entry.id)?.publishedNodes?.get(node.id) else null
        if (existingPub != null) {
            val verified = runCatching {
                verifySafPublication(entry, Uri.parse(existingPub.destUri), existingPub.sizeBytes, existingPub.sha256)
            }.isSuccess
            if (verified) {
                val now = done.addAndGet(existingPub.sizeBytes)
                progress(entry, now, total)
                return
            }
            if (exportStore.unlocked) exportStore.clearNodePublished(entry.id, node.id)
        }

        try {
            // Stream directly from the authenticated, version-pinned Core reader to the SAF destination
            // without staging decrypted bytes in app-private storage.
            val out = entry.owner.call { app.contentResolver.openOutputStream(dest, "wt") ?: app.contentResolver.openOutputStream(dest) }
                ?: throw SsyncError.Io("Could not open the destination")
            val digest = java.security.MessageDigest.getInstance("SHA-256")
            var streamedBytes = 0L
            out.use { stream ->
                exportVault(entry.owner).open_file(node.id).use { reader ->
                    while (true) {
                        checkLive(entry)
                        val chunk = reader.read_next(CHUNK.toUInt())
                        if (chunk.isEmpty()) break
                        try {
                            checkLive(entry)
                            digest.update(chunk)
                            entry.owner.call { stream.write(chunk) }
                            streamedBytes += chunk.size
                            val now = done.addAndGet(chunk.size.toLong())
                            progress(entry, now, total)
                        } finally {
                            chunk.fill(0)
                        }
                    }
                }
                entry.owner.call { stream.flush() }
            }

            val expectedSha256 = digest.digest()
            verifySafPublication(entry, dest, streamedBytes, expectedSha256)
            if (exportStore.unlocked) {
                exportStore.markNodePublished(
                    entry.id,
                    node.id,
                    DurableExportStore.PublishedNode(dest.toString(), streamedBytes, expectedSha256),
                )
            }
        } catch (t: Throwable) {
            if (ownedSafUri && exportStore.unlocked) {
                cleanupPendingOwnedUris(entry.id, (entry.spec as? Spec.ExportTree)?.tree)
            }
            throw t
        }
    }

    private suspend fun verifySafPublication(entry: Entry, dest: Uri, expectedBytes: Long, expectedSha256: ByteArray) {
        val inp = entry.owner.call { app.contentResolver.openInputStream(dest) }
            ?: throw SsyncError.Io("Could not verify exported file")
        val buf = ByteArray(CHUNK)
        val digest = java.security.MessageDigest.getInstance("SHA-256")
        var actual = 0L
        try {
            inp.use { stream ->
                while (true) {
                    checkLive(entry)
                    val n = stream.read(buf)
                    if (n <= 0) break
                    digest.update(buf, 0, n)
                    actual += n
                }
            }
        } finally {
            buf.fill(0)
        }
        val actualSha256 = digest.digest()
        if (actual != expectedBytes || !java.security.MessageDigest.isEqual(actualSha256, expectedSha256)) {
            throw SsyncError.Io("Export verification failed: expected $expectedBytes bytes with matching digest, got $actual bytes")
        }
    }

    private fun hasDestinationGrant(entry: Entry): Boolean {
        val uri = when (val spec = entry.spec) {
            is Spec.ExportFile -> spec.dest
            is Spec.ExportTree -> spec.tree
        }
        val isTree = entry.spec is Spec.ExportTree
        return hasExportGrant(uri) && isValidExportDestination(uri, isTree)
    }

    internal fun cleanupPendingOwnedUris(jobId: String, tree: Uri? = null) {
        if (!exportStore.unlocked) return
        val record = exportStore.get(jobId) ?: return
        val roots = (record.pendingOwnedUris.values.toSet() + listOfNotNull(tree?.toString()))
        for (root in roots) {
            val rootUri = Uri.parse(root)
            if (!hasExportGrant(rootUri)) continue
            exportStore.cleanupPendingOwnedUris(jobId, root) { rawUri ->
                deleteOwnedSafUri(Uri.parse(rawUri), rootUri)
            }
        }
    }

    /** Refuse cleanup unless the URI is a document below the exact tree that created it. */
    internal fun deleteOwnedSafUri(uri: Uri, tree: Uri): Boolean {
        return try {
            if (uri.authority != tree.authority || uri.scheme != tree.scheme) return false
            val treeId = DocumentsContract.getTreeDocumentId(tree)
            val path = uri.pathSegments
            val documentId = runCatching { DocumentsContract.getDocumentId(uri) }.getOrNull() ?: return false
            // A lost delete reply leaves a URI whose document no longer exists. API 36's
            // DocumentsProvider.isChildDocument enforces ancestry by querying the missing child
            // and throws before returning false. Only for the exact tree/document URI shape do we
            // fall back to enumerating the exact persisted tree grant; a present row is NOT proof
            // of ancestry and therefore remains protected. Errors/null cursors stay unknown.
            val encodedTreePath = path.size == 4 && path[0] == "tree" && path[1] == treeId &&
                path[2] == "document" && path[3] == documentId
            if (!encodedTreePath) return false
            val root = DocumentsContract.buildDocumentUriUsingTree(tree, treeId)
            val child = runCatching { DocumentsContract.isChildDocument(app.contentResolver, root, uri) }.getOrDefault(false)
            if (!child) return confirmOwnedDocumentAbsent(tree, treeId, documentId)
            val cursor = app.contentResolver.query(
                uri,
                arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID),
                null,
                null,
                null,
            ) ?: return false // null cursor is an unknown outcome, not authoritative absence
            val exists = cursor.use { it.moveToFirst() }
            if (!exists) return true // provider answered with 0 rows: authoritative absence
            DocumentsContract.deleteDocument(app.contentResolver, uri)
        } catch (_: Exception) {
            false
        }
    }

    /** null means that the provider could not authoritatively enumerate the exact granted tree. */
    private fun confirmOwnedDocumentAbsent(tree: Uri, treeId: String, targetId: String): Boolean {
        val pending = ArrayDeque<String>()
        val visited = HashSet<String>()
        pending.add(treeId)
        var examined = 0
        var documentsSeen = 0
        while (pending.isNotEmpty()) {
            val parentId = pending.removeFirst()
            if (!visited.add(parentId)) continue
            // Bound traversal so an inconsistent or malicious provider cannot consume unbounded work.
            if (++examined > MAX_ABSENCE_SCAN_DIRECTORIES) return false
            val childrenUri = DocumentsContract.buildChildDocumentsUriUsingTree(tree, parentId)
            val cursor = app.contentResolver.query(
                childrenUri,
                arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID, DocumentsContract.Document.COLUMN_MIME_TYPE),
                null,
                null,
                null,
            ) ?: return false
            try {
                val idColumn = cursor.getColumnIndex(DocumentsContract.Document.COLUMN_DOCUMENT_ID)
                val mimeColumn = cursor.getColumnIndex(DocumentsContract.Document.COLUMN_MIME_TYPE)
                if (idColumn < 0 || mimeColumn < 0) return false
                while (cursor.moveToNext()) {
                    if (++documentsSeen > MAX_ABSENCE_SCAN_DOCUMENTS) return false
                    val childId = cursor.getString(idColumn) ?: return false
                    if (childId == targetId) return false
                    if (cursor.getString(mimeColumn) == DocumentsContract.Document.MIME_TYPE_DIR) pending.addLast(childId)
                }
            } catch (_: Exception) {
                return false
            } finally {
                cursor.close()
            }
        }
        return true
    }

    private fun isNoSpaceError(t: Throwable): Boolean {
        var cur: Throwable? = t
        while (cur != null) {
            if (cur is android.system.ErrnoException && cur.errno == android.system.OsConstants.ENOSPC) return true
            val msg = cur.message
            if (msg != null && (msg.contains("ENOSPC", ignoreCase = true) || msg.contains("No space left", ignoreCase = true))) {
                return true
            }
            cur = cur.cause
        }
        return false
    }

    // -- helpers --

    private suspend fun checkLive(entry: Entry) {
        if (entry.cancel.get() || !entry.owner.current) throw SsyncError.Cancelled()
        awaitResume(entry)
        if (entry.cancel.get() || !entry.owner.current) throw SsyncError.Cancelled()
    }

    private suspend fun awaitResume(entry: Entry) {
        val waits = awaitExportResume({ paused }, { limit.spent() }, { entry.cancel.get() }, { waiting ->
            updateItem(entry.id) { it.waitingExport(waiting) }
        }, RESUME_POLL_MS)
        // Its foreground service stopped at the timeout; ask again now that the system takes it.
        if (!entry.cancel.get() && ExportWait.Limit in waits) startService()
    }

    private fun progress(entry: Entry, done: Long, total: Long) {
        val now = SystemClock.elapsedRealtime()
        val elapsed = now - entry.meterAt
        if (elapsed >= METER_MS) {
            val instant = (done - entry.meterBytes) * 1000 / elapsed
            entry.speedBps = if (entry.speedBps == 0L) instant else (entry.speedBps * 3 + instant) / 4
            entry.meterAt = now
            entry.meterBytes = done
        }
        val speed = entry.speedBps
        val eta = if (speed > 0L && total > done) (total - done) / speed else 0L
        updateItem(entry.id) { it.copy(bytesDone = done, bytesTotal = total.coerceAtLeast(done), speedBps = speed, etaSeconds = eta) }
    }

    private fun updateItem(id: String, transform: (TransferItem) -> TransferItem) {
        _items.update { list -> list.map { if (it.id == id) transform(it) else it } }
    }

    private fun cancelEntry(entry: Entry) {
        entry.cancel.set(true)
        entry.job?.cancel()
        if (exportStore.unlocked) {
            cleanupPendingOwnedUris(entry.id)
            exportStore.remove(entry.id)
            runCatching { releaseUnreferencedGrants() }
        }
        updateItem(entry.id) { if (it.active) it.copy(status = TransferStatus.Cancelled, speedBps = 0, etaSeconds = 0) else it }
    }

    /**
     * Start only. Never stopService() from here: a fast failure can run before the main thread
     * delivers onStartCommand, and stopping a service Android still expects to call
     * startForeground() crashes the app. The service stops itself when no row is active.
     *
     * After a dataSync timeout (API 35+) the system refuses the service until the app is next on
     * top, and crashes a promoting start that cannot promote. The rows then wait in
     * [awaitResume] instead of running without their foreground service.
     */
    private fun startService() {
        val intent = Intent(app, TransferForegroundService::class.java)
        when (limit.serviceStart()) {
            DataSyncLimit.ServiceStart.None -> Unit
            // The limit just lifted while the app is on top. A plain start is refused harmlessly
            // if the system does not agree yet; the service then records the timeout again.
            DataSyncLimit.ServiceStart.Plain -> runCatching { app.startService(intent) }
            DataSyncLimit.ServiceStart.Promoting -> runCatching { ContextCompat.startForegroundService(app, intent) }
        }
    }

    private fun describe(uri: Uri): UploadFile {
        if (isDirectFileUri(uri)) {
            val file = localRegularFile(uri, app)
            return describeLocalRegularFile(file, file.name)
        }
        val mime = runCatching { app.contentResolver.getType(uri) }.getOrNull()?.takeIf { it.isNotBlank() } ?: "application/octet-stream"
        val size = querySize(uri)
        val name = queryName(uri) ?: fallbackSharedName(uri, mime, verifiedOpenable = true) ?: throw SsyncError.Io(RELINK_REQUIRED)
        val mtime = queryModified(uri)
        return UploadFile(uri, name, size, mime, mtime)
    }

    private fun queryName(uri: Uri): String? = try {
        app.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
            if (c.moveToFirst() && !c.isNull(0)) {
                c.getString(0)?.substringAfterLast('/')?.trim()?.takeIf { it.isNotBlank() && it != "." && it != ".." }
            } else null
        }
    } catch (_: Exception) {
        null
    }

    private fun fallbackSharedName(uri: Uri, mime: String, verifiedOpenable: Boolean = false): String? {
        val openable = verifiedOpenable || runCatching {
            app.contentResolver.openAssetFileDescriptor(uri, "r")?.use { true }
                ?: app.contentResolver.openInputStream(uri)?.use { true }
                ?: false
        }.getOrDefault(false)
        if (!openable) return null
        val rawSegment = uri.lastPathSegment?.substringAfterLast(':')?.substringAfterLast('/')?.trim().orEmpty()
        val ext = extensionForMime(mime)
        if (rawSegment.isNotBlank() && !rawSegment.contains('/') && rawSegment != "." && rawSegment != "..") {
            val numericOnly = rawSegment.all { it.isDigit() }
            if (!numericOnly) {
                return if (rawSegment.contains('.') || ext == null) rawSegment else "$rawSegment.$ext"
            }
            return if (ext != null) "shared-$rawSegment.$ext" else "shared-$rawSegment"
        }
        val stamp = System.currentTimeMillis()
        return if (ext != null) "shared-$stamp.$ext" else "shared-$stamp"
    }

    private fun queryModified(uri: Uri): Long? = try {
        when {
            isDirectFileUri(uri) -> localRegularFile(uri, app).lastModified().takeIf { it > 0 }
            isMediaStoreUri(uri) -> queryMediaStoreModified(uri)
            else -> app.contentResolver.query(uri, arrayOf(DocumentsContract.Document.COLUMN_LAST_MODIFIED), null, null, null)?.use { c ->
                if (c.moveToFirst() && !c.isNull(0)) c.getLong(0).takeIf { it > 0 } else null
            }
        }
    } catch (_: Exception) {
        null
    }

    private fun queryMediaStoreModified(uri: Uri): Long? {
        val fromTakenAndMod = runCatching {
            app.contentResolver.query(
                uri,
                arrayOf(MediaStore.MediaColumns.DATE_TAKEN, MediaStore.MediaColumns.DATE_MODIFIED),
                null,
                null,
                null,
            )?.use { c ->
                if (!c.moveToFirst()) return@use null
                val takenCol = c.getColumnIndex(MediaStore.MediaColumns.DATE_TAKEN)
                val modCol = c.getColumnIndex(MediaStore.MediaColumns.DATE_MODIFIED)
                val takenMs = if (takenCol >= 0 && !c.isNull(takenCol)) c.getLong(takenCol) else null
                val modSec = if (modCol >= 0 && !c.isNull(modCol)) c.getLong(modCol) else null
                resolveMediaStoreTimestampMs(takenMs, modSec)
            }
        }.getOrNull()
        if (fromTakenAndMod != null) return fromTakenAndMod

        val fromModOnly = runCatching {
            app.contentResolver.query(uri, arrayOf(MediaStore.MediaColumns.DATE_MODIFIED), null, null, null)?.use { c ->
                if (c.moveToFirst() && !c.isNull(0)) resolveMediaStoreTimestampMs(null, c.getLong(0)) else null
            }
        }.getOrNull()
        if (fromModOnly != null) return fromModOnly

        return runCatching {
            app.contentResolver.query(uri, arrayOf(DocumentsContract.Document.COLUMN_LAST_MODIFIED), null, null, null)?.use { c ->
                if (c.moveToFirst() && !c.isNull(0)) c.getLong(0).takeIf { it > 0 } else null
            }
        }.getOrNull()
    }

    private fun querySize(uri: Uri): ULong {
        if (isDirectFileUri(uri)) {
            return localRegularFile(uri, app).length().coerceAtLeast(0L).toULong()
        }
        val fromQuery = try {
            app.contentResolver.query(uri, arrayOf(OpenableColumns.SIZE), null, null, null)?.use { c ->
                if (c.moveToFirst() && !c.isNull(0)) c.getLong(0) else null
            }
        } catch (_: Exception) {
            null
        }
        if (fromQuery != null && fromQuery >= 0) return fromQuery.toULong()
        val fromDescriptor = runCatching {
            app.contentResolver.openAssetFileDescriptor(uri, "r")?.use { afd ->
                afd.length.takeIf { it >= 0 }
                    ?: afd.parcelFileDescriptor.statSize.takeIf { it >= 0 }
                    ?: runCatching {
                        val st = android.system.Os.fstat(afd.parcelFileDescriptor.fileDescriptor)
                        statRegularFileSize(st.st_mode, st.st_size)
                    }.getOrNull()
            }
        }.getOrNull()
        if (fromDescriptor != null) return fromDescriptor.toULong()
        return measureReopenableStream { app.contentResolver.openInputStream(uri) }
    }

    /** Smoothed acknowledged-bytes rate of the running drain, published to [speedBps]. */
    private class Meter(private val out: MutableStateFlow<Long>) {
        private var at = 0L
        private var bytes = 0L
        private var speed = 0L
        fun reset() { at = SystemClock.elapsedRealtime(); bytes = 0; speed = 0; out.value = 0L }
        fun tick(done: Long) {
            val now = SystemClock.elapsedRealtime()
            val elapsed = now - at
            if (elapsed >= METER_MS) {
                val instant = ((done - bytes).coerceAtLeast(0L)) * 1000 / elapsed
                speed = if (speed == 0L) instant else (speed * 3 + instant) / 4
                at = now
                bytes = done
                out.value = speed
            }
        }
    }

    private companion object {
        const val CHUNK = 256 * 1024
        const val PAGE_SIZE = 200
        private const val MAX_ABSENCE_SCAN_DIRECTORIES = 100_000
        private const val MAX_ABSENCE_SCAN_DOCUMENTS = 1_000_000
        const val METER_MS = 500L
        const val REFRESH_MS = 400L
        const val RESUME_POLL_MS = 150L
        const val SOURCE_FILE = "transfer-sources"
        const val JOB_PREFIX = "j"
        /** Entries whose metadata is resident and reviewed at once; the rest is a staged tail. */
        const val ADMISSION_WINDOW = 256
    }
}

internal inline fun isSourceDurableAcrossRestarts(
    isDirectFile: Boolean,
    isMediaStore: Boolean,
    hasDirectStorage: () -> Boolean,
    hasReadGrant: () -> Boolean,
    tryPersistGrant: () -> Boolean,
    hasMediaPermission: () -> Boolean,
): Boolean = when {
    isDirectFile -> hasDirectStorage()
    isMediaStore -> hasReadGrant() || tryPersistGrant() || hasMediaPermission()
    else -> hasReadGrant() || tryPersistGrant()
}

internal fun resolveMediaStoreTimestampMs(dateTakenMs: Long?, dateModifiedSeconds: Long?): Long? =
    dateTakenMs?.takeIf { it > 0L } ?: dateModifiedSeconds?.takeIf { it > 0L }?.times(1000L)
