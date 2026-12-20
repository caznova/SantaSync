package io.acaz.ssync

import android.graphics.BitmapFactory
import android.provider.DocumentsContract
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.InsertDriveFile
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.DeleteForever
import androidx.compose.material.icons.rounded.DeleteOutline
import androidx.compose.material.icons.rounded.Download
import androidx.compose.material.icons.rounded.Folder
import androidx.compose.material.icons.rounded.History
import androidx.compose.material.icons.rounded.Remove
import androidx.compose.material.icons.rounded.Restore
import androidx.compose.material.icons.rounded.Search
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SuggestionChip
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.navigation.NavHostController
import java.io.OutputStream
import java.nio.ByteBuffer
import java.nio.charset.CodingErrorAction
import java.util.Collections
import java.util.Locale
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

enum class TrashTab { InTrash, DeletedHistory }

data class VersionSubject(
    val nodeId: String,
    val name: String,
    val kind: NodeKind,
    val lifecycle: NodeLifecycle = NodeLifecycle.Live,
) {
    companion object {
        fun fromNode(node: Node) = VersionSubject(node.id, node.display_name, node.kind, NodeLifecycle.Live)
        fun fromTrashItem(item: TrashItem) = VersionSubject(item.node.id, item.node.display_name, item.node.kind, NodeLifecycle.Trashed)
        fun fromDeletedNode(item: DeletedNode) = VersionSubject(item.id, item.name, item.kind, NodeLifecycle.Purged)
    }
}

val VERSION_LIMIT_PRESETS = listOf(1u, 3u, 5u, 10u, 20u, 50u)
private const val VERSION_PREVIEW_MAX_BYTES = 8192u
private const val VERSION_IMAGE_PREVIEW_MAX_BYTES = 16_777_216uL
private const val VERSION_IMAGE_PREVIEW_MAX_SIDE = 1024
private val VERSION_IMAGE_EXTS = setOf("jpg", "jpeg", "png", "webp", "gif", "bmp", "heic", "heif")

internal fun isVersionImageName(name: String): Boolean =
    name.substringAfterLast('.', "").lowercase(Locale.ROOT) in VERSION_IMAGE_EXTS

data class TrashUi(
    val tab: TrashTab = TrashTab.InTrash,
    val trashItems: List<TrashItem> = emptyList(),
    val trashCount: Long = 0,
    val hasMoreTrash: Boolean = false,
    val loadingMoreTrash: Boolean = false,
    val deletedItems: List<DeletedNode> = emptyList(),
    val deletedCount: Long = 0,
    val hasMoreDeleted: Boolean = false,
    val loadingMoreDeleted: Boolean = false,
    val deletedQuery: String = "",
    val versionHistoryLimit: UInt = DEFAULT_VERSION_HISTORY_LIMIT,
    val loading: Boolean = false,
    val working: Boolean = false,
    val error: SsyncError? = null,
)

class TrashViewModel(
    private val vault: SsyncVault,
    io: CoroutineDispatcher = Dispatchers.IO,
    scope: CoroutineScope? = null,
    private val pageSize: Int = PAGE_SIZE,
    private val searchDebounceMs: Long = 200L,
) : VaultViewModel(io, scope) {
    private val _ui = MutableStateFlow(TrashUi())
    val ui: StateFlow<TrashUi> = _ui
    private var unfilteredDeletedCount: Long = 0L
    private var initialLoaded: Boolean = false
    private var searchJob: Job? = null

    suspend fun observe() {
        val index = vault as? ObservedIndex ?: return load()
        index.invalidations.collect { load(clearError = false) }
    }

    suspend fun load(clearError: Boolean = true) = mutex.withLock {
        reloadLocked(clearError = clearError)
    }

    private suspend fun reloadLocked(clearError: Boolean = true) {
        _ui.update { it.copy(loading = true, error = if (clearError) null else it.error) }
        try {
            val fetchLimit = (pageSize + 1).toUInt()
            val limit = vaultCall { vault.versionHistoryLimit() }
            val tCount = vaultCall { vault.trashCount() }.coerceAtMost(Long.MAX_VALUE.toULong()).toLong()
            val rawTrash = vaultCall { vault.listTrash(0u, fetchLimit) }
            val hasMoreT = rawTrash.size > pageSize
            val tItems = if (hasMoreT) rawTrash.take(pageSize) else rawTrash
            val totalDeleted = vaultCall { vault.deletedNodeCount(null) }.coerceAtMost(Long.MAX_VALUE.toULong()).toLong()
            unfilteredDeletedCount = totalDeleted
            initialLoaded = true

            val latestRawQuery = _ui.value.deletedQuery
            val query = latestRawQuery.trim().ifEmpty { null }
            val rawDeleted = vaultCall { vault.listDeletedNodes(null, query, 0u, fetchLimit) }
            val hasMoreD = rawDeleted.size > pageSize
            val dItems = if (hasMoreD) rawDeleted.take(pageSize) else rawDeleted
            val dCount = if (query == null) totalDeleted else dItems.size.toLong()
            _ui.update {
                it.copy(
                    trashItems = tItems,
                    trashCount = if (!hasMoreT) tItems.size.toLong() else maxOf(tCount, tItems.size.toLong()),
                    hasMoreTrash = hasMoreT,
                    loadingMoreTrash = false,
                    deletedItems = dItems,
                    deletedCount = dCount,
                    hasMoreDeleted = hasMoreD,
                    loadingMoreDeleted = false,
                    versionHistoryLimit = limit,
                    loading = false,
                )
            }
        } catch (e: SsyncError) {
            handleErrorLocked(e)
        }
    }

    fun selectTab(tab: TrashTab) {
        _ui.update { it.copy(tab = tab) }
    }

    /**
     * Immediate synchronous state update for Compose TextField `onValueChange` (outside `mutex.withLock`),
     * followed by a debounced, cancellable query against `listDeletedNodes` only.
     */
    fun onDeletedQueryChanged(query: String) {
        _ui.update { it.copy(deletedQuery = query) }
        searchJob?.cancel()
        searchJob = uiScope.launch {
            if (query.isNotEmpty() && searchDebounceMs > 0L) {
                delay(searchDebounceMs)
            }
            applyDeletedQuery(query)
        }
    }

    suspend fun setDeletedQuery(query: String) {
        _ui.update { it.copy(deletedQuery = query) }
        searchJob?.cancel()
        searchJob = null
        applyDeletedQuery(query)
    }

    private suspend fun applyDeletedQuery(expectedQuery: String) {
        if (_ui.value.deletedQuery != expectedQuery) return
        mutex.withLock {
            if (_ui.value.deletedQuery != expectedQuery) return@withLock
            val trimmed = expectedQuery.trim().ifEmpty { null }
            _ui.update { it.copy(loading = true, error = null) }
            try {
                if (!initialLoaded && trimmed == null) {
                    unfilteredDeletedCount = vaultCall { vault.deletedNodeCount(null) }
                        .coerceAtMost(Long.MAX_VALUE.toULong())
                        .toLong()
                }
                val rawDeleted = vaultCall { vault.listDeletedNodes(null, trimmed, 0u, (pageSize + 1).toUInt()) }
                if (_ui.value.deletedQuery != expectedQuery) {
                    _ui.update { it.copy(loading = false) }
                    return@withLock
                }
                val hasMoreD = rawDeleted.size > pageSize
                val dItems = if (hasMoreD) rawDeleted.take(pageSize) else rawDeleted
                val dCount = if (trimmed == null) {
                    if (!hasMoreD) dItems.size.toLong() else maxOf(unfilteredDeletedCount, dItems.size.toLong())
                } else {
                    dItems.size.toLong()
                }
                _ui.update {
                    it.copy(
                        deletedItems = dItems,
                        deletedCount = dCount,
                        hasMoreDeleted = hasMoreD,
                        loadingMoreDeleted = false,
                        loading = false,
                    )
                }
            } catch (e: SsyncError) {
                handleErrorLocked(e)
            }
        }
    }

    suspend fun loadMoreTrash() {
        val current = _ui.value
        if (!current.hasMoreTrash || current.loadingMoreTrash || current.loading) return
        mutex.withLock {
            val s = _ui.value
            if (!s.hasMoreTrash || s.loading) return@withLock
            _ui.update { it.copy(loadingMoreTrash = true) }
            try {
                val raw = vaultCall { vault.listTrash(s.trashItems.size.toUInt(), (pageSize + 1).toUInt()) }
                val hasMore = raw.size > pageSize
                val page = if (hasMore) raw.take(pageSize) else raw
                val seen = s.trashItems.mapTo(HashSet()) { it.node.id }
                val merged = s.trashItems + page.filter { it.node.id !in seen }
                _ui.update {
                    it.copy(
                        trashItems = merged,
                        trashCount = if (!hasMore) merged.size.toLong() else maxOf(it.trashCount, merged.size.toLong()),
                        hasMoreTrash = hasMore,
                        loadingMoreTrash = false,
                    )
                }
            } catch (e: SsyncError) {
                _ui.update { it.copy(loadingMoreTrash = false) }
                handleErrorLocked(e)
            }
        }
    }

    suspend fun loadMoreDeleted() {
        val current = _ui.value
        if (!current.hasMoreDeleted || current.loadingMoreDeleted || current.loading) return
        mutex.withLock {
            val s = _ui.value
            if (!s.hasMoreDeleted || s.loading) return@withLock
            val expectedQuery = s.deletedQuery
            val trimmed = expectedQuery.trim().ifEmpty { null }
            _ui.update { it.copy(loadingMoreDeleted = true) }
            try {
                val raw = vaultCall {
                    vault.listDeletedNodes(null, trimmed, s.deletedItems.size.toUInt(), (pageSize + 1).toUInt())
                }
                if (_ui.value.deletedQuery != expectedQuery) {
                    _ui.update { it.copy(loadingMoreDeleted = false) }
                    return@withLock
                }
                val hasMore = raw.size > pageSize
                val page = if (hasMore) raw.take(pageSize) else raw
                val seen = s.deletedItems.mapTo(HashSet()) { it.id }
                val merged = s.deletedItems + page.filter { it.id !in seen }
                val nextCount = if (trimmed == null) {
                    if (!hasMore) merged.size.toLong() else maxOf(unfilteredDeletedCount, merged.size.toLong())
                } else {
                    merged.size.toLong()
                }
                _ui.update {
                    it.copy(
                        deletedItems = merged,
                        deletedCount = nextCount,
                        hasMoreDeleted = hasMore,
                        loadingMoreDeleted = false,
                    )
                }
            } catch (e: SsyncError) {
                _ui.update { it.copy(loadingMoreDeleted = false) }
                handleErrorLocked(e)
            }
        }
    }

    suspend fun restoreFromTrash(ids: List<String>): List<Node> = mutex.withLock {
        if (ids.isEmpty()) return@withLock emptyList()
        _ui.update { it.copy(working = true, error = null) }
        try {
            val restored = vaultCall { vault.restoreTrashNodes(ids) }
            reloadLocked(clearError = false)
            _ui.update { it.copy(working = false) }
            restored
        } catch (e: SsyncError) {
            handleErrorLocked(e)
            emptyList()
        }
    }

    suspend fun purgeFromTrash(ids: List<String>): ULong = mutex.withLock {
        if (ids.isEmpty()) return@withLock 0uL
        _ui.update { it.copy(working = true, error = null) }
        try {
            val count = vaultCall { vault.purgeTrashNodes(ids) }
            reloadLocked(clearError = false)
            _ui.update { it.copy(working = false) }
            count
        } catch (e: SsyncError) {
            handleErrorLocked(e)
            0uL
        }
    }

    suspend fun emptyAllTrash(): ULong = mutex.withLock {
        _ui.update { it.copy(working = true, error = null) }
        try {
            val count = vaultCall { vault.emptyTrash() }
            reloadLocked(clearError = false)
            _ui.update { it.copy(working = false) }
            count
        } catch (e: SsyncError) {
            handleErrorLocked(e)
            0uL
        }
    }

    fun clearError() {
        _ui.update { it.copy(error = null) }
    }

    /** Synchronously clears all decrypted filenames, paths, and counts from RAM. */
    fun wipe() {
        searchJob?.cancel()
        searchJob = null
        unfilteredDeletedCount = 0L
        initialLoaded = false
        _ui.value = TrashUi()
    }

    override fun onCleared() {
        wipe()
        super.onCleared()
    }

    private suspend fun handleErrorLocked(e: SsyncError) {
        if (e.isLocked()) {
            searchJob?.cancel()
            searchJob = null
            unfilteredDeletedCount = 0L
            initialLoaded = false
            _ui.value = TrashUi(error = e)
        } else {
            val error = e.forPage()
            _ui.update {
                it.copy(
                    loading = false,
                    loadingMoreTrash = false,
                    loadingMoreDeleted = false,
                    working = false,
                    error = error,
                )
            }
        }
    }
}

sealed class VersionPreviewState {
    data object None : VersionPreviewState()
    data object Folder : VersionPreviewState()
    data object Loading : VersionPreviewState()
    data class Text(val content: String, val truncated: Boolean) : VersionPreviewState()
    data class Image(val bitmap: ImageBitmap) : VersionPreviewState()
    data object Binary : VersionPreviewState()
    data class Error(val error: SsyncError) : VersionPreviewState()
}

data class VersionHistoryUi(
    val subject: VersionSubject,
    val versions: List<NodeVersion> = emptyList(),
    val selectedSeq: ULong? = null,
    val limit: UInt = DEFAULT_VERSION_HISTORY_LIMIT,
    val preview: VersionPreviewState = VersionPreviewState.None,
    val loading: Boolean = false,
    val restoring: Boolean = false,
    val restoredNode: Node? = null,
    val error: SsyncError? = null,
) {
    val selectedVersion: NodeVersion?
        get() = versions.firstOrNull { it.versionSeq == selectedSeq } ?: versions.firstOrNull()
}

class VersionHistoryViewModel(
    private val vault: SsyncVault,
    initialSubject: VersionSubject,
    io: CoroutineDispatcher = Dispatchers.IO,
    scope: CoroutineScope? = null,
    private val imageDecoder: (ByteArray) -> ImageBitmap? = ::decodeBoundedVersionImage,
) : VaultViewModel(io, scope) {
    private val _ui = MutableStateFlow(VersionHistoryUi(subject = initialSubject))
    val ui: StateFlow<VersionHistoryUi> = _ui
    private val trackedJobs: MutableSet<Job> = Collections.synchronizedSet(HashSet())

    fun launchTracked(block: suspend () -> Unit): Job = launch { block() }.also { job ->
        trackedJobs += job
        job.invokeOnCompletion { trackedJobs -= job }
    }

    fun bindSubject(subject: VersionSubject) {
        if (_ui.value.subject.nodeId != subject.nodeId) {
            _ui.value = VersionHistoryUi(subject = subject)
        }
    }

    fun cancelAndWipe() {
        val jobs = synchronized(trackedJobs) { trackedJobs.toList().also { trackedJobs.clear() } }
        jobs.forEach { it.cancel() }
        wipe()
    }

    suspend fun load(clearRestored: Boolean = false) = mutex.withLock {
        reloadLocked(clearRestored = clearRestored)
    }

    private suspend fun reloadLocked(clearRestored: Boolean = false) {
        val nodeId = _ui.value.subject.nodeId
        if (nodeId.isEmpty()) return
        _ui.update {
            it.copy(
                loading = true,
                error = null,
                restoredNode = if (clearRestored) null else it.restoredNode,
            )
        }
        try {
            val limit = vaultCall { vault.versionHistoryLimit() }
            val versions = vaultCall { vault.listNodeVersions(nodeId) }
            val previousSeq = _ui.value.selectedSeq
            val chosen = versions.firstOrNull { it.versionSeq == previousSeq } ?: versions.firstOrNull()
            val updatedLifecycle = chosen?.lifecycle ?: _ui.value.subject.lifecycle
            val updatedName = chosen?.name ?: _ui.value.subject.name
            _ui.update {
                it.copy(
                    subject = it.subject.copy(name = updatedName, lifecycle = updatedLifecycle),
                    versions = versions,
                    selectedSeq = chosen?.versionSeq,
                    limit = limit,
                    loading = false,
                )
            }
            if (chosen != null) {
                loadPreviewLocked(chosen)
            } else {
                _ui.update { it.copy(preview = VersionPreviewState.None) }
            }
        } catch (e: SsyncError) {
            handleErrorLocked(e)
        }
    }

    suspend fun selectVersion(versionSeq: ULong) = mutex.withLock {
        val target = _ui.value.versions.firstOrNull { it.versionSeq == versionSeq } ?: return@withLock
        _ui.update { it.copy(selectedSeq = versionSeq) }
        loadPreviewLocked(target)
    }

    private suspend fun loadPreviewLocked(version: NodeVersion) {
        if (version.kind == NodeKind.Dir) {
            _ui.update { it.copy(preview = VersionPreviewState.Folder) }
            return
        }
        val isImage = isVersionImageName(version.name)
        if (version.size == 0uL) {
            _ui.update {
                it.copy(
                    preview = if (isImage) VersionPreviewState.Binary else VersionPreviewState.Text("", truncated = false),
                )
            }
            return
        }
        _ui.update { it.copy(preview = VersionPreviewState.Loading) }
        try {
            val preview = if (isImage) {
                loadImagePreviewLocked(version)
            } else {
                val bytes = vaultCall {
                    vault.readNodeVersionRange(version.nodeId, version.versionSeq, 0uL, VERSION_PREVIEW_MAX_BYTES)
                }
                try {
                    decodeSafeUtf8Preview(bytes, truncated = version.size > bytes.size.toULong())
                } finally {
                    bytes.fill(0)
                }
            }
            if (_ui.value.selectedSeq == version.versionSeq) {
                _ui.update { it.copy(preview = preview) }
            }
        } catch (e: SsyncError) {
            if (e.isLocked()) {
                handleErrorLocked(e)
            } else if (_ui.value.selectedSeq == version.versionSeq) {
                _ui.update { it.copy(preview = VersionPreviewState.Error(e.forPage() ?: e)) }
            }
        }
    }

    private suspend fun loadImagePreviewLocked(version: NodeVersion): VersionPreviewState {
        if (version.size <= VERSION_IMAGE_PREVIEW_MAX_BYTES) {
            val bytes = vaultCall {
                vault.readNodeVersionRange(version.nodeId, version.versionSeq, 0uL, version.size.toUInt())
            }
            val decoded = try {
                if (bytes.isNotEmpty()) imageDecoder(bytes) else null
            } finally {
                bytes.fill(0)
            }
            if (decoded != null) return VersionPreviewState.Image(decoded)
        }
        if (version.hasThumb) {
            val thumbBytes = vaultCall { vault.nodeVersionThumbnail(version.nodeId, version.versionSeq) }
            if (thumbBytes != null) {
                val decodedThumb = try {
                    if (thumbBytes.isNotEmpty()) imageDecoder(thumbBytes) else null
                } finally {
                    thumbBytes.fill(0)
                }
                if (decodedThumb != null) return VersionPreviewState.Image(decodedThumb)
            }
        }
        return VersionPreviewState.Binary
    }

    suspend fun restoreToHead(versionSeq: ULong? = _ui.value.selectedSeq): Node? = mutex.withLock {
        val seq = versionSeq ?: return@withLock null
        val nodeId = _ui.value.subject.nodeId
        if (nodeId.isEmpty()) return@withLock null
        _ui.update { it.copy(restoring = true, error = null) }
        try {
            val restored = vaultCall { vault.restoreNodeVersion(nodeId, seq) }
            _ui.update {
                it.copy(
                    restoring = false,
                    restoredNode = restored,
                    selectedSeq = null,
                    subject = it.subject.copy(name = restored.display_name, lifecycle = NodeLifecycle.Live),
                )
            }
            reloadLocked(clearRestored = false)
            restored
        } catch (e: SsyncError) {
            handleErrorLocked(e)
            null
        }
    }

    /** Streams a historical version directly into a SAF stream in RAM without writing temp files. */
    suspend fun exportVersionToStream(nodeId: String, versionSeq: ULong, out: OutputStream) = mutex.withLock {
        if (nodeId.isEmpty()) throw SsyncError.InvalidArgument("missing node id")
        vaultCall {
            vault.openNodeVersion(nodeId, versionSeq).use { reader ->
                while (true) {
                    val chunk = reader.read_next(65536u)
                    if (chunk.isEmpty()) break
                    try {
                        out.write(chunk)
                    } finally {
                        chunk.fill(0)
                    }
                }
                out.flush()
            }
        }
    }

    suspend fun exportVersionToStream(versionSeq: ULong, out: OutputStream) =
        exportVersionToStream(_ui.value.subject.nodeId, versionSeq, out)

    /** Synchronously clears decrypted revision metadata and in-memory preview text from RAM. */
    fun wipe() {
        _ui.value = VersionHistoryUi(
            subject = VersionSubject(nodeId = "", name = "", kind = NodeKind.File, lifecycle = NodeLifecycle.Live),
        )
    }

    override fun onCleared() {
        cancelAndWipe()
        super.onCleared()
    }

    private suspend fun handleErrorLocked(e: SsyncError) {
        if (e.isLocked()) {
            wipe()
            _ui.update { it.copy(error = e) }
        } else {
            val error = e.forPage()
            _ui.update { it.copy(loading = false, restoring = false, error = error) }
        }
    }
}

private fun decodeBoundedVersionImage(bytes: ByteArray): ImageBitmap? = runCatching {
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
    if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return null
    val sample = calculateThumbSampleSize(bounds.outWidth, bounds.outHeight, VERSION_IMAGE_PREVIEW_MAX_SIDE)
    val opts = BitmapFactory.Options().apply { inSampleSize = sample }
    BitmapFactory.decodeByteArray(bytes, 0, bytes.size, opts)?.asImageBitmap()
}.getOrNull()

internal suspend fun exportVersionToSafDocument(
    nodeId: String,
    versionSeq: ULong,
    openWriteTruncate: () -> OutputStream?,
    openWriteFallback: () -> OutputStream?,
    deletePartialDocument: () -> Unit,
    exportStream: suspend (String, ULong, OutputStream) -> Unit,
) {
    try {
        if (nodeId.isEmpty()) throw SsyncError.InvalidArgument("missing node id")
        val out = runCatching { openWriteTruncate() }.getOrNull()
            ?: openWriteFallback()
            ?: throw SsyncError.Io("Could not open destination document")
        out.use { stream -> exportStream(nodeId, versionSeq, stream) }
    } catch (t: Throwable) {
        runCatching { deletePartialDocument() }
        throw t
    }
}

internal fun decodeSafeUtf8Preview(bytes: ByteArray, truncated: Boolean): VersionPreviewState {
    if (bytes.any { it == 0.toByte() }) return VersionPreviewState.Binary
    val decoder = Charsets.UTF_8.newDecoder()
        .onMalformedInput(CodingErrorAction.REPORT)
        .onUnmappableCharacter(CodingErrorAction.REPORT)
    val text = try {
        decoder.decode(ByteBuffer.wrap(bytes)).toString()
    } catch (_: CharacterCodingException) {
        if (!truncated || bytes.size <= 4) return VersionPreviewState.Binary
        // A multi-byte UTF-8 sequence may have been cut right at the 8 KiB boundary.
        var trimmed: String? = null
        for (cut in 1..3) {
            val sub = try {
                Charsets.UTF_8.newDecoder()
                    .onMalformedInput(CodingErrorAction.REPORT)
                    .onUnmappableCharacter(CodingErrorAction.REPORT)
                    .decode(ByteBuffer.wrap(bytes, 0, bytes.size - cut))
                    .toString()
            } catch (_: CharacterCodingException) {
                null
            }
            if (sub != null) {
                trimmed = sub
                break
            }
        }
        trimmed ?: return VersionPreviewState.Binary
    }
    val disallowedControl = text.any { ch ->
        ch.isISOControl() && ch != '\n' && ch != '\r' && ch != '\t'
    }
    return if (disallowedControl) VersionPreviewState.Binary else VersionPreviewState.Text(text, truncated)
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun TrashScreen(app: VaultApp, appVm: AppViewModel, nav: NavHostController) {
    val readers = LocalWindow.current.readers
    val admitted = readers.owner
    val vm = vm { TrashViewModel(readers.index) }
    val ui by vm.ui.collectAsState()
    var confirmEmpty by remember { mutableStateOf(false) }
    var confirmPurge by remember { mutableStateOf<TrashItem?>(null) }
    var versionSubject by remember { mutableStateOf<VersionSubject?>(null) }
    val trashListState = rememberLazyListState()
    val deletedListState = rememberLazyListState()

    val trashNearBottom by remember {
        derivedStateOf {
            val info = trashListState.layoutInfo
            val lastVisible = info.visibleItemsInfo.lastOrNull()?.index ?: 0
            info.totalItemsCount > 0 && lastVisible >= info.totalItemsCount - 5
        }
    }
    val deletedNearBottom by remember {
        derivedStateOf {
            val info = deletedListState.layoutInfo
            val lastVisible = info.visibleItemsInfo.lastOrNull()?.index ?: 0
            info.totalItemsCount > 0 && lastVisible >= info.totalItemsCount - 5
        }
    }

    LaunchedEffect(vm) { vm.observe() }
    LaunchedEffect(ui.error) { ui.error?.let { appVm.onVaultError(it) } }
    LaunchedEffect(trashNearBottom, ui.hasMoreTrash, ui.loadingMoreTrash, ui.loading, ui.tab) {
        if (ui.tab == TrashTab.InTrash && trashNearBottom && ui.hasMoreTrash && !ui.loadingMoreTrash && !ui.loading) {
            vm.loadMoreTrash()
        }
    }
    LaunchedEffect(deletedNearBottom, ui.hasMoreDeleted, ui.loadingMoreDeleted, ui.loading, ui.tab) {
        if (ui.tab == TrashTab.DeletedHistory && deletedNearBottom && ui.hasMoreDeleted && !ui.loadingMoreDeleted && !ui.loading) {
            vm.loadMoreDeleted()
        }
    }
    DisposableEffect(vm) { onDispose { vm.wipe() } }

    if (confirmEmpty) {
        AlertDialog(
            onDismissRequest = { confirmEmpty = false },
            title = { Text(stringResource(R.string.trash_empty_confirm_title)) },
            text = { Text(stringResource(R.string.trash_empty_confirm_message, ui.trashCount.toInt())) },
            confirmButton = {
                TextButton(
                    onClick = {
                        confirmEmpty = false
                        app.command(admitted, WindowAction.Mutate) { vm.emptyAllTrash() }
                    },
                ) {
                    Text(stringResource(R.string.trash_empty_action), color = MaterialTheme.colorScheme.error)
                }
            },
            dismissButton = {
                TextButton(onClick = { confirmEmpty = false }) { Text(stringResource(R.string.cancel)) }
            },
        )
    }

    confirmPurge?.let { target ->
        AlertDialog(
            onDismissRequest = { confirmPurge = null },
            title = { Text(stringResource(R.string.trash_purge_confirm_title)) },
            text = { Text(stringResource(R.string.trash_purge_confirm_message, target.node.display_name)) },
            confirmButton = {
                TextButton(
                    onClick = {
                        confirmPurge = null
                        app.command(admitted, WindowAction.Mutate) { vm.purgeFromTrash(listOf(target.node.id)) }
                    },
                ) {
                    Text(stringResource(R.string.trash_purge), color = MaterialTheme.colorScheme.error)
                }
            },
            dismissButton = {
                TextButton(onClick = { confirmPurge = null }) { Text(stringResource(R.string.cancel)) }
            },
        )
    }

    versionSubject?.let { subject ->
        VersionHistorySheet(
            app = app,
            vault = readers.index,
            subject = subject,
            onDismiss = {
                versionSubject = null
                vm.launch { vm.load(clearError = false) }
            },
            onRestored = { vm.launch { vm.load(clearError = false) } },
            appVm = appVm,
        )
    }

    Scaffold(
        topBar = {
            TopAppBar(
                title = {
                    Text(
                        stringResource(R.string.trash_title),
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        style = MaterialTheme.typography.titleLarge,
                    )
                },
                navigationIcon = { BackButton { nav.popBackStack() } },
                actions = {
                    if (ui.tab == TrashTab.InTrash && ui.trashItems.isNotEmpty()) {
                        TextButton(
                            onClick = { confirmEmpty = true },
                            enabled = !ui.working,
                            modifier = Modifier.testTag("trash-empty-all"),
                        ) {
                            Text(
                                stringResource(R.string.trash_empty_action),
                                color = MaterialTheme.colorScheme.error,
                            )
                        }
                    }
                },
            )
        },
    ) { pad ->
        Column(Modifier.padding(pad).fillMaxSize()) {
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                FilterChip(
                    selected = ui.tab == TrashTab.InTrash,
                    onClick = { vm.selectTab(TrashTab.InTrash) },
                    label = { Text(stringResource(R.string.trash_tab_in_trash, ui.trashCount.toInt())) },
                    leadingIcon = {
                        Icon(Icons.Rounded.DeleteOutline, contentDescription = null, modifier = Modifier.size(18.dp))
                    },
                    modifier = Modifier.testTag("trash-tab-active"),
                )
                FilterChip(
                    selected = ui.tab == TrashTab.DeletedHistory,
                    onClick = { vm.selectTab(TrashTab.DeletedHistory) },
                    label = { Text(stringResource(R.string.trash_tab_deleted_history, ui.deletedCount.toInt())) },
                    leadingIcon = {
                        Icon(Icons.Rounded.History, contentDescription = null, modifier = Modifier.size(18.dp))
                    },
                    modifier = Modifier.testTag("trash-tab-deleted"),
                )
            }

            ui.error?.let { err ->
                ErrorLine(
                    err,
                    onRetry = { vm.clearError(); vm.launch { vm.load() } },
                    onDismiss = { vm.clearError() },
                )
            }

            when (ui.tab) {
                TrashTab.InTrash -> {
                    if (ui.trashItems.isEmpty() && !ui.loading) {
                        EmptyHistoryPlaceholder(
                            icon = Icons.Rounded.DeleteOutline,
                            text = stringResource(R.string.trash_empty_state),
                        )
                    } else {
                        LazyColumn(
                            Modifier.fillMaxSize(),
                            state = trashListState,
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            items(ui.trashItems, key = { it.node.id }) { item ->
                                TrashItemCard(
                                    item = item,
                                    working = ui.working,
                                    onRestore = {
                                        app.command(admitted, WindowAction.Mutate) {
                                            vm.restoreFromTrash(listOf(item.node.id))
                                        }
                                    },
                                    onVersions = { versionSubject = VersionSubject.fromTrashItem(item) },
                                    onPurge = { confirmPurge = item },
                                )
                            }
                            if (ui.hasMoreTrash) {
                                item(key = "trash-load-more") {
                                    Box(Modifier.fillMaxWidth().padding(vertical = 8.dp), contentAlignment = Alignment.Center) {
                                        if (ui.loadingMoreTrash) {
                                            CircularProgressIndicator(Modifier.size(22.dp), strokeWidth = 2.dp)
                                        } else {
                                            TextButton(onClick = { vm.launch { vm.loadMoreTrash() } }) {
                                                Text(stringResource(R.string.load_more))
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                TrashTab.DeletedHistory -> {
                    Column(Modifier.fillMaxSize()) {
                        OutlinedTextField(
                            value = ui.deletedQuery,
                            onValueChange = vm::onDeletedQueryChanged,
                            modifier = Modifier.fillMaxWidth().padding(horizontal = 14.dp, vertical = 4.dp),
                            singleLine = true,
                            shape = RoundedCornerShape(14.dp),
                            leadingIcon = { Icon(Icons.Rounded.Search, contentDescription = null) },
                            trailingIcon = {
                                if (ui.deletedQuery.isNotEmpty()) {
                                    IconButton(onClick = { vm.onDeletedQueryChanged("") }) {
                                        Icon(Icons.Rounded.Close, contentDescription = stringResource(R.string.clear))
                                    }
                                }
                            },
                            placeholder = { Text(stringResource(R.string.deleted_history_search_hint)) },
                        )
                        Text(
                            stringResource(R.string.deleted_history_note, ui.versionHistoryLimit.toInt()),
                            modifier = Modifier.padding(horizontal = 16.dp, vertical = 4.dp),
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        if (ui.deletedItems.isEmpty() && !ui.loading) {
                            EmptyHistoryPlaceholder(
                                icon = Icons.Rounded.History,
                                text = stringResource(R.string.deleted_history_empty),
                            )
                        } else {
                            LazyColumn(
                                Modifier.fillMaxSize(),
                                state = deletedListState,
                                contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                                verticalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                items(ui.deletedItems, key = { it.id }) { item ->
                                    DeletedNodeCard(
                                        item = item,
                                        maxLimit = ui.versionHistoryLimit,
                                        onVersions = { versionSubject = VersionSubject.fromDeletedNode(item) },
                                    )
                                }
                                if (ui.hasMoreDeleted) {
                                    item(key = "deleted-load-more") {
                                        Box(Modifier.fillMaxWidth().padding(vertical = 8.dp), contentAlignment = Alignment.Center) {
                                            if (ui.loadingMoreDeleted) {
                                                CircularProgressIndicator(Modifier.size(22.dp), strokeWidth = 2.dp)
                                            } else {
                                                TextButton(onClick = { vm.launch { vm.loadMoreDeleted() } }) {
                                                    Text(stringResource(R.string.load_more))
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun EmptyHistoryPlaceholder(icon: androidx.compose.ui.graphics.vector.ImageVector, text: String) {
    Box(Modifier.fillMaxSize().padding(32.dp), contentAlignment = Alignment.Center) {
        Column(horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Surface(
                shape = CircleShape,
                color = MaterialTheme.colorScheme.surfaceVariant,
                modifier = Modifier.size(68.dp),
            ) {
                Box(contentAlignment = Alignment.Center) {
                    Icon(icon, contentDescription = null, tint = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.size(32.dp))
                }
            }
            Text(text, style = MaterialTheme.typography.titleMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun TrashItemCard(
    item: TrashItem,
    working: Boolean,
    onRestore: () -> Unit,
    onVersions: () -> Unit,
    onPurge: () -> Unit,
) {
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                Icon(
                    if (item.node.kind == NodeKind.Dir) Icons.Rounded.Folder else Icons.AutoMirrored.Rounded.InsertDriveFile,
                    contentDescription = null,
                    tint = if (item.node.kind == NodeKind.Dir) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.size(28.dp),
                )
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(
                        item.node.display_name,
                        style = MaterialTheme.typography.bodyLarge.copy(fontWeight = FontWeight.SemiBold),
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        stringResource(R.string.trash_origin_path, item.originalParentPath.ifEmpty { "/" }),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    val meta = buildList {
                        if (item.node.kind == NodeKind.File) add(formatBytes(item.node.size.toLong()))
                        else add(stringResource(R.string.kind_folder))
                        val date = formatDate(item.trashedAtMs)
                        if (date.isNotEmpty()) add(stringResource(R.string.trash_moved_at, date))
                    }.joinToString(" · ")
                    Text(meta, style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Button(onClick = onRestore, enabled = !working) {
                    Icon(Icons.Rounded.Restore, contentDescription = null, modifier = Modifier.size(16.dp))
                    Spacer(Modifier.width(6.dp))
                    Text(stringResource(R.string.trash_restore))
                }
                OutlinedButton(onClick = onVersions, enabled = !working) {
                    Icon(Icons.Rounded.History, contentDescription = null, modifier = Modifier.size(16.dp))
                    Spacer(Modifier.width(6.dp))
                    Text(stringResource(R.string.version_history))
                }
                TextButton(onClick = onPurge, enabled = !working) {
                    Icon(
                        Icons.Rounded.DeleteForever,
                        contentDescription = null,
                        tint = MaterialTheme.colorScheme.error,
                        modifier = Modifier.size(16.dp),
                    )
                    Spacer(Modifier.width(4.dp))
                    Text(stringResource(R.string.trash_purge), color = MaterialTheme.colorScheme.error)
                }
            }
        }
    }
}

@Composable
private fun DeletedNodeCard(
    item: DeletedNode,
    maxLimit: UInt,
    onVersions: () -> Unit,
) {
    val shownCount = minOf(item.versionCount.coerceAtLeast(1u), maxLimit).toInt()
    Card(
        Modifier
            .fillMaxWidth()
            .clickable(onClick = onVersions),
    ) {
        Column(Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                Icon(
                    if (item.kind == NodeKind.Dir) Icons.Rounded.Folder else Icons.AutoMirrored.Rounded.InsertDriveFile,
                    contentDescription = null,
                    tint = if (item.kind == NodeKind.Dir) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.size(28.dp),
                )
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(
                        item.name,
                        style = MaterialTheme.typography.bodyLarge.copy(fontWeight = FontWeight.SemiBold),
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        stringResource(R.string.trash_origin_path, item.originalParentPath.ifEmpty { "/" }),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    val date = formatDate(item.deletedAtMs).ifEmpty { "#${item.deletedSeq}" }
                    val sizePart = if (item.kind == NodeKind.File) formatBytes(item.size.toLong()) + " · " else ""
                    Text(
                        sizePart + stringResource(R.string.deleted_history_meta, date, shownCount),
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
            Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.End) {
                Button(onClick = onVersions) {
                    Icon(Icons.Rounded.History, contentDescription = null, modifier = Modifier.size(16.dp))
                    Spacer(Modifier.width(6.dp))
                    Text(stringResource(R.string.version_restore_head))
                }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
fun VersionHistorySheet(
    app: VaultApp,
    vault: SsyncVault,
    subject: VersionSubject,
    onDismiss: () -> Unit,
    onRestored: (Node) -> Unit = {},
    appVm: AppViewModel? = null,
) {
    val admitted = LocalWindow.current.readers.owner
    val context = LocalContext.current
    val vm = vm(key = "version-history-${subject.nodeId}") { VersionHistoryViewModel(vault, subject) }
    val ui by vm.ui.collectAsState()
    var pendingExportVersion by remember { mutableStateOf<NodeVersion?>(null) }
    val capturedNodeId = subject.nodeId

    val exportDoc = rememberLauncherForActivityResult(ActivityResultContracts.CreateDocument("*/*")) { uri ->
        val target = pendingExportVersion
        pendingExportVersion = null
        if (uri != null && target != null) {
            val exportNodeId = target.nodeId.ifEmpty { capturedNodeId }
            app.command(admitted, WindowAction.Transfer) {
                try {
                    withContext(Dispatchers.IO) {
                        exportVersionToSafDocument(
                            nodeId = exportNodeId,
                            versionSeq = target.versionSeq,
                            openWriteTruncate = { context.contentResolver.openOutputStream(uri, "wt") },
                            openWriteFallback = { context.contentResolver.openOutputStream(uri) },
                            deletePartialDocument = { DocumentsContract.deleteDocument(context.contentResolver, uri) },
                            exportStream = vm::exportVersionToStream,
                        )
                    }
                } catch (e: SsyncError) {
                    if (e.isLocked()) appVm?.onVaultError(e)
                    throw e
                }
            }
        }
    }

    LaunchedEffect(vm, subject.nodeId) {
        vm.bindSubject(subject)
        vm.load()
    }
    LaunchedEffect(ui.error) { ui.error?.let { appVm?.onVaultError(it) } }
    DisposableEffect(vm) { onDispose { vm.cancelAndWipe() } }

    ModalBottomSheet(onDismissRequest = { vm.cancelAndWipe(); onDismiss() }) {
        Column(
            Modifier
                .fillMaxWidth()
                .padding(horizontal = 20.dp, vertical = 8.dp)
                .padding(bottom = 24.dp)
                .verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Row(
                Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Column(Modifier.weight(1f)) {
                    Text(
                        ui.subject.name.ifEmpty { subject.name },
                        style = MaterialTheme.typography.titleLarge,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        stringResource(R.string.version_history_subtitle, ui.limit.toInt()),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                LifecycleChip(ui.subject.lifecycle)
            }

            ui.restoredNode?.let { restored ->
                Surface(
                    shape = RoundedCornerShape(12.dp),
                    color = MaterialTheme.colorScheme.primaryContainer,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text(
                        stringResource(R.string.version_restored_banner, restored.display_name),
                        modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
                        color = MaterialTheme.colorScheme.onPrimaryContainer,
                        style = MaterialTheme.typography.bodyMedium,
                    )
                }
            }

            ui.error?.let { err ->
                ErrorLine(err, onRetry = { vm.launchTracked { vm.load() } })
            }

            if (ui.loading) {
                Box(Modifier.fillMaxWidth().padding(vertical = 24.dp), contentAlignment = Alignment.Center) {
                    CircularProgressIndicator()
                }
            } else if (ui.versions.isEmpty()) {
                Text(
                    stringResource(R.string.version_history_empty),
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            } else {
                HorizontalDivider()
                for (ver in ui.versions) {
                    val isSelected = ui.selectedVersion?.versionSeq == ver.versionSeq
                    Card(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clickable { vm.launchTracked { vm.selectVersion(ver.versionSeq) } },
                        colors = CardDefaults.cardColors(
                            containerColor = if (isSelected) {
                                MaterialTheme.colorScheme.secondaryContainer
                            } else {
                                MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.45f)
                            },
                        ),
                    ) {
                        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            Row(
                                Modifier.fillMaxWidth(),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.SpaceBetween,
                            ) {
                                Text(
                                    stringResource(R.string.version_seq_label, ver.versionSeq.toLong()) + " · " + ver.name,
                                    style = MaterialTheme.typography.titleSmall,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                    modifier = Modifier.weight(1f),
                                )
                                if (ver.isCurrentHead) {
                                    SuggestionChip(
                                        onClick = {},
                                        label = { Text(stringResource(R.string.version_current_head)) },
                                    )
                                }
                            }
                            val details = buildList {
                                if (ver.kind == NodeKind.File) add(formatBytes(ver.size.toLong()))
                                else add(stringResource(R.string.kind_folder))
                                val date = formatDate(ver.createdAtMs.takeIf { it > 0 } ?: ver.mtimeMs)
                                if (date.isNotEmpty()) add(date)
                                if (ver.deviceName.isNotBlank()) add(stringResource(R.string.version_device_by, ver.deviceName))
                            }.joinToString(" · ")
                            Text(details, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                            if (ver.parentPath.isNotBlank()) {
                                Text(
                                    stringResource(R.string.version_path_at, ver.parentPath),
                                    style = MaterialTheme.typography.labelSmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                    }
                }

                ui.selectedVersion?.let { selected ->
                    HorizontalDivider()
                    Text(stringResource(R.string.version_preview_label), style = MaterialTheme.typography.titleSmall)
                    when (val preview = ui.preview) {
                        VersionPreviewState.None -> Unit
                        VersionPreviewState.Loading -> {
                            Box(Modifier.fillMaxWidth().padding(12.dp), contentAlignment = Alignment.Center) {
                                CircularProgressIndicator(Modifier.size(22.dp), strokeWidth = 2.dp)
                            }
                        }
                        VersionPreviewState.Folder -> {
                            Text(
                                stringResource(R.string.version_preview_folder),
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        VersionPreviewState.Binary -> {
                            Text(
                                stringResource(R.string.version_preview_binary),
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        is VersionPreviewState.Image -> {
                            Surface(
                                shape = RoundedCornerShape(10.dp),
                                color = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.6f),
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Image(
                                    bitmap = preview.bitmap,
                                    contentDescription = selected.name,
                                    contentScale = ContentScale.Fit,
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .heightIn(min = 96.dp, max = 240.dp)
                                        .padding(8.dp)
                                        .clip(RoundedCornerShape(8.dp)),
                                )
                            }
                        }
                        is VersionPreviewState.Error -> {
                            ErrorLine(
                                preview.error,
                                onRetry = { vm.launchTracked { vm.selectVersion(selected.versionSeq) } },
                            )
                        }
                        is VersionPreviewState.Text -> {
                            Surface(
                                shape = RoundedCornerShape(10.dp),
                                color = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.6f),
                                modifier = Modifier.fillMaxWidth(),
                            ) {
                                Text(
                                    text = if (preview.truncated) preview.content + "\n…" else preview.content,
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .heightIn(min = 48.dp, max = 180.dp)
                                        .horizontalScroll(rememberScrollState())
                                        .verticalScroll(rememberScrollState())
                                        .padding(10.dp),
                                    fontFamily = FontFamily.Monospace,
                                    style = MaterialTheme.typography.bodySmall,
                                )
                            }
                        }
                    }

                    FlowRow(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        verticalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        val canRestore = !selected.isCurrentHead || selected.lifecycle != NodeLifecycle.Live
                        Button(
                            onClick = {
                                app.command(admitted, WindowAction.Mutate) {
                                    val restored = vm.restoreToHead(selected.versionSeq)
                                    if (restored != null) onRestored(restored)
                                }
                            },
                            enabled = canRestore && !ui.restoring,
                            modifier = Modifier.testTag("version-restore-head"),
                        ) {
                            Icon(Icons.Rounded.Restore, contentDescription = null, modifier = Modifier.size(18.dp))
                            Spacer(Modifier.width(6.dp))
                            Text(stringResource(R.string.version_restore_head))
                        }

                        if (selected.kind == NodeKind.File) {
                            OutlinedButton(
                                onClick = {
                                    pendingExportVersion = selected
                                    app.autoLock.launchExternalActivity {
                                        exportDoc.launch(selected.name)
                                    }
                                },
                                enabled = !ui.restoring,
                            ) {
                                Icon(Icons.Rounded.Download, contentDescription = null, modifier = Modifier.size(18.dp))
                                Spacer(Modifier.width(6.dp))
                                Text(stringResource(R.string.version_export_copy))
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun LifecycleChip(lifecycle: NodeLifecycle) {
    val label = when (lifecycle) {
        NodeLifecycle.Live -> R.string.version_lifecycle_live
        NodeLifecycle.Trashed -> R.string.version_lifecycle_trashed
        NodeLifecycle.Purged -> R.string.version_lifecycle_purged
    }
    SuggestionChip(onClick = {}, label = { Text(stringResource(label)) })
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun VersionHistorySettingsCard(
    app: VaultApp,
    readers: WindowReaders,
    vm: StorageViewModel,
    ui: StorageUi,
    nav: NavHostController,
) {
    var pending by remember(readers.owner) { mutableStateOf<Job?>(null) }
    LaunchedEffect(pending) {
        for (job in listOfNotNull(pending)) {
            job.join()
            pending = null
        }
    }
    val currentLimit = ui.versionHistoryLimit
    fun updateLimit(next: UInt) {
        val clamped = next.coerceIn(MIN_VERSION_HISTORY_LIMIT, MAX_VERSION_HISTORY_LIMIT)
        if (pending == null && currentLimit != null && clamped != currentLimit) {
            pending = app.command(readers.owner, WindowAction.Mutate) {
                vm.setVersionHistoryLimit(clamped)
            }
        }
    }

    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(stringResource(R.string.version_history_card), style = MaterialTheme.typography.titleMedium)
            Row(
                Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Text(
                    stringResource(R.string.version_limit_label, (currentLimit ?: DEFAULT_VERSION_HISTORY_LIMIT).toInt()),
                    style = MaterialTheme.typography.titleSmall,
                    modifier = Modifier.weight(1f),
                )
                Row(verticalAlignment = Alignment.CenterVertically) {
                    val decLabel = stringResource(R.string.version_limit_decrease)
                    IconButton(
                        onClick = { currentLimit?.let { if (it > MIN_VERSION_HISTORY_LIMIT) updateLimit(it - 1u) } },
                        enabled = currentLimit != null && currentLimit > MIN_VERSION_HISTORY_LIMIT && pending == null,
                        modifier = Modifier.testTag("version-limit-dec").semantics { contentDescription = decLabel },
                    ) {
                        Icon(Icons.Rounded.Remove, contentDescription = null)
                    }
                    val incLabel = stringResource(R.string.version_limit_increase)
                    IconButton(
                        onClick = { currentLimit?.let { if (it < MAX_VERSION_HISTORY_LIMIT) updateLimit(it + 1u) } },
                        enabled = currentLimit != null && currentLimit < MAX_VERSION_HISTORY_LIMIT && pending == null,
                        modifier = Modifier.testTag("version-limit-inc").semantics { contentDescription = incLabel },
                    ) {
                        Icon(Icons.Rounded.Add, contentDescription = null)
                    }
                }
            }
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                for (preset in VERSION_LIMIT_PRESETS) {
                    FilterChip(
                        selected = currentLimit == preset,
                        enabled = currentLimit != null && pending == null,
                        onClick = { updateLimit(preset) },
                        label = { Text("$preset") },
                        modifier = Modifier.testTag("version-limit-chip-$preset"),
                    )
                }
            }
            Text(stringResource(R.string.version_limit_note), style = MaterialTheme.typography.bodySmall)
            Spacer(Modifier.height(2.dp))
            OutlinedButton(
                onClick = { nav.navigate(Routes.TRASH) },
                modifier = Modifier.fillMaxWidth().testTag("storage-open-trash"),
            ) {
                Icon(Icons.Rounded.DeleteOutline, contentDescription = null, modifier = Modifier.size(18.dp))
                Spacer(Modifier.width(8.dp))
                Text(stringResource(R.string.storage_open_trash, (ui.trashCount ?: 0uL).toInt()))
            }
        }
    }
}
