package io.acaz.ssync

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

const val PAGE_SIZE = 200

/** Base for view models: every vault call goes through [vaultCall], which runs on the IO dispatcher. */
abstract class VaultViewModel(protected val io: CoroutineDispatcher, scope: CoroutineScope?) : ViewModel() {
    private val explicitScope = scope
    protected val uiScope: CoroutineScope get() = explicitScope ?: viewModelScope
    protected val mutex = Mutex()

    protected suspend fun <T> vaultCall(block: () -> T): T = withContext(io) { block() }

    fun launch(block: suspend () -> Unit): Job = uiScope.launch { block() }
}

/** An error shown to the user. [locked] means the session ended and the unlock screen must come back. */
fun SsyncError.isLocked() = this is SsyncError.Locked || this is SsyncError.NotConfigured

data class BrowserUi(
    val folder: Node? = null,
    val crumbs: List<Node> = emptyList(),
    val items: List<Node> = emptyList(),
    val offset: Int = 0,
    val rejected: ULong = 0u,
    val total: Long = 0,
    val sort: SortKey = SortKey.Name,
    val descending: Boolean = false,
    val grid: Boolean = false,
    val loading: Boolean = false,
    val syncing: Boolean = false,
    val error: SsyncError? = null,
) {
    val endReached: Boolean get() = offset + items.size.toLong() >= total
}

/** Paged folder listing. Pages are fetched by `list_children(offset, limit)`; the whole folder is never loaded at once. */
class BrowserViewModel(
    private val vault: SsyncVault,
    val folderId: String = ROOT_ID,
    io: CoroutineDispatcher = Dispatchers.IO,
    scope: CoroutineScope? = null,
    private val pageSize: Int = PAGE_SIZE,
    private val syncNow: () -> SyncResult = vault::sync_now,
) : VaultViewModel(io, scope) {
    private val _ui = MutableStateFlow(BrowserUi())
    val ui: StateFlow<BrowserUi> = _ui

    /** The composition owns this collection; returning to the screen reads the current page too. */
    suspend fun observePages() {
        val index = vault as? ObservedIndex ?: return load()
        index.invalidations.collect { load(clearError = false) }
    }

    suspend fun load(clearError: Boolean = true) = mutex.withLock {
        _ui.update { it.copy(loading = true, error = if (clearError) null else it.error) }
        try {
            val folder = if (folderId == ROOT_ID) null else vaultCall { vault.get_node(folderId) }
            val crumbs = vaultCall {
                buildList {
                    var id = folder?.parent_id ?: ROOT_ID
                    while (id != ROOT_ID && size < 8) {
                        val ancestor = vault.get_node(id)
                        add(ancestor)
                        id = ancestor.parent_id
                    }
                }.asReversed()
            }
            val s = _ui.value
            val total = vaultCall { vault.child_count(folderId) }.toLong()
            val offset = minOf(s.offset.toLong(), (total - 1).coerceAtLeast(0)).toInt()
            val first = rows(s, offset, pageSize)
            _ui.update { it.copy(folder = folder, crumbs = crumbs, items = first, offset = offset, total = total, loading = false,
                error = it.error.takeUnless { error -> error is SsyncError.NotFound }) }
        } catch (e: SsyncError) {
            pageFailure(e)
        }
    }

    private suspend fun pageFailure(e: SsyncError) {
        val error = e.forPage()
        _ui.update { page ->
            if (e is SsyncError.NotFound) page.copy(folder = null, crumbs = emptyList(), items = emptyList(),
                offset = 0, total = 0, loading = false, error = error)
            else page.copy(loading = false, error = error)
        }
    }

    private suspend fun rows(s: BrowserUi, offset: Int, limit: Int) = vaultCall {
        vault.list_children(folderId, s.sort, s.descending, offset.toUInt(), limit.toUInt())
    }

    suspend fun loadMore() = around(ui.value.offset + ui.value.items.size)

    suspend fun around(index: Int) = mutex.withLock {
        val s = _ui.value
        if (index < 0 || index >= s.total || index in s.offset until s.offset + s.items.size - 16 ||
            (s.endReached && index >= s.offset)) return@withLock
        val start = (index / pageSize * pageSize - 16).coerceAtLeast(0)
        try {
            val page = rows(s, start, pageSize + 32)
            _ui.update { it.copy(offset = start, items = page, total = if (page.size < pageSize + 32) start + page.size.toLong() else s.total) }
        } catch (e: SsyncError) { pageFailure(e) }
    }

    suspend fun setSort(key: SortKey, descending: Boolean) {
        _ui.update { it.copy(sort = key, descending = descending, items = emptyList(), total = 0, offset = 0) }
        load()
    }

    fun toggleGrid() = _ui.update { it.copy(grid = !it.grid) }

    fun clearError() = _ui.update { it.copy(error = null) }

    /** The index may be newer than this window even when this particular sync is a no-op. */
    suspend fun sync() {
        _ui.update { it.copy(syncing = true, error = null) }
        try {
            val r = vaultCall { syncNow() }
            load()
            _ui.update { it.copy(rejected = r.rejected_records) }
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
        }
        _ui.update { it.copy(syncing = false) }
    }

    /**
     * Pin or unpin. Returns the new state, or null when nothing was done (a file under a pinned folder is pinned by
     * its ancestor and cannot be unpinned on its own).
     */
    suspend fun togglePin(node: Node, onPinned: () -> Unit = {}): Boolean? = mutex.withLock {
        val pin = when (node.pin) {
            PinState.None -> true
            PinState.Pinned -> false
            PinState.Inherited -> return@withLock null
        }
        try {
            vaultCall {
                vault.set_pinned(node.id, pin)
                if (pin) onPinned() // don't wait for a successful redisplay of this row
            }
            val fresh = vaultCall { vault.get_node(node.id) }
            _ui.update { s -> s.copy(items = s.items.map { if (it.id == node.id) fresh else it }) }
            pin
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
            null
        }
    }
}

data class SearchUi(
    val query: String = "",
    val results: List<Node> = emptyList(),
    val offset: Int = 0,
    val discovered: Int = 0,
    val relocations: Int = 0,
    val loading: Boolean = false,
    val endReached: Boolean = true,
    val error: SsyncError? = null,
)

/** Searches names only; the vault does the matching (CLIENT_API.md `search`). */
class SearchViewModel(
    private val vault: SsyncVault,
    io: CoroutineDispatcher = Dispatchers.IO,
    scope: CoroutineScope? = null,
    private val pageSize: Int = PAGE_SIZE,
) : VaultViewModel(io, scope) {
    private val _ui = MutableStateFlow(SearchUi())
    val ui: StateFlow<SearchUi> = _ui

    private var generation = 0L

    init {
        // Search has no count API. Invalidate the old bounds as well as the rows:
        // an empty query has no scroll event that could otherwise discover a new match.
        (vault as? ObservedIndex)?.let { index ->
            var seen = index.invalidations.value
            launch {
                index.invalidations.collect { revision ->
                    if (revision != seen) {
                        seen = revision
                        val s = ui.value
                        if (s.query.isNotBlank()) {
                            _ui.value = SearchUi(query = s.query, loading = true, relocations = s.relocations + 1)
                            page(s.query, 0, ++generation)
                        }
                    }
                }
            }
        }
    }

    suspend fun setQuery(q: String) {
        val token = ++generation
        _ui.value = SearchUi(query = q, loading = q.isNotBlank())
        if (q.isBlank()) return
        kotlinx.coroutines.delay(250)
        if (generation == token) page(q, 0, token)
    }

    private suspend fun page(q: String, requested: Int, token: Long) {
        suspend fun read(offset: Int) = vaultCall { vault.search(q, offset.toUInt(), pageSize.toUInt()) }
        try {
            var start = requested
            var r = read(start)
            var eof = r.size < pageSize
            var relocated = false
            if (r.isEmpty() && start > 0 && generation == token) {
                // Empty at a nonzero offset isn't an empty query. Distinguish the normal
                // end sentinel after a full page from a viewport far beyond the new EOF.
                start -= pageSize
                r = read(start)
                if (r.isEmpty() && start > 0 && generation == token) {
                    start = 0
                    r = read(start)
                    eof = r.size < pageSize
                    relocated = true
                }
            }
            if (generation != token) return
            _ui.update { s ->
                val end = start + r.size
                val (offset, rows) = when {
                    start == s.offset + s.results.size -> {
                        val window = (s.results + r).takeLast(3 * pageSize)
                        end - window.size to window
                    }
                    !eof && !relocated && end == s.offset -> start to (r + s.results).take(3 * pageSize)
                    else -> start to r
                }
                // Pages can straddle a sync. If they overlap by identity keep only
                // the fresh contiguous slice, preserving its real absolute offset.
                val overlap = rows.distinctBy { it.id }.size != rows.size
                s.copy(offset = if (overlap) start else offset, results = if (overlap) r else rows,
                    discovered = if (eof || relocated) end else maxOf(s.discovered, end), loading = false,
                    endReached = eof || (!relocated && s.endReached && s.discovered > end),
                    relocations = s.relocations + if (relocated) 1 else 0)
            }
        } catch (e: SsyncError) { if (generation == token) _ui.update { it.copy(loading = false, endReached = true, error = e) } }
    }
    suspend fun loadMore() = around(ui.value.offset + ui.value.results.size)
    suspend fun around(index: Int) {
        val s = ui.value
        if (s.loading || s.query.isBlank() || index in s.offset until s.offset + s.results.size ||
            (s.endReached && index >= s.discovered)) return
        page(s.query, index.coerceAtLeast(0) / pageSize * pageSize, ++generation)
    }
}

data class ViewerUi(val items: List<Node> = emptyList(), val start: Int = 0, val error: SsyncError? = null, val loaded: Boolean = false, val settling: Boolean = false)

/** Media siblings of a file, in the order the browser showed them. */
class ViewerViewModel(
    private val vault: SsyncVault,
    private val nodeId: String,
    private val sort: SortKey = SortKey.Name,
    private val descending: Boolean = false,
    io: CoroutineDispatcher = Dispatchers.IO,
    scope: CoroutineScope? = null,
    private val viewable: (Node) -> Boolean = { it.isImage() || it.isVideo() },
) : VaultViewModel(io, scope) {
    private var positions = emptyMap<String, Int>()
    private var parent = ROOT_ID
    private var completedAnchor: String? = null
    private val _ui = MutableStateFlow(ViewerUi())
    val ui: StateFlow<ViewerUi> = _ui

    suspend fun load(index: Int = 0, selected: String = nodeId) = mutex.withLock {
        try {
            completedAnchor = null
            val hint = positions[selected] ?: index
            positions = emptyMap()
            val node = vaultCall { vault.get_node(selected) }
            if (!viewable(node)) throw SsyncError.NotFound()
            parent = node.parent_id
            _ui.value = ViewerUi(listOf(node), loaded = true, settling = true)
            window(node.id, hint)
        } catch (e: SsyncError) { _ui.value = ViewerUi(error = e, loaded = true) }
    }

    suspend fun near(id: String) = mutex.withLock {
        if (id == completedAnchor || ui.value.error != null) return@withLock
        val index = positions[id] ?: return@withLock
        val local = ui.value.items.indexOfFirst { it.id == id }
        if (local != 0 && local != ui.value.items.lastIndex) return@withLock
        try { window(id, index) } catch (e: SsyncError) { _ui.value = ViewerUi(error = e, loaded = true) }
    }

    private suspend fun window(id: String, index: Int) {
        _ui.update { it.copy(settling = true) }
        try { findNeighbours(id, index) }
        finally { _ui.update { it.copy(settling = false) } }
    }

    private suspend fun findNeighbours(id: String, index: Int) {
        completedAnchor = null
        val anchor = ui.value.items.first { it.id == id }
        var previous: Candidate? = null
        repeat(3) {
            val found = try { scanWindow(id, index) } catch (_: SsyncError.Cancelled) { null }
            if (found != null && (found.singlePage || previous?.agrees(found, sort) == true)) {
                positions = found.media.associate { (pos, n) -> n.id to pos }
                val items = found.media.map { it.second }
                _ui.value = ViewerUi(items, items.indexOfFirst { it.id == id }, loaded = true)
                completedAnchor = id
                return
            }
            previous = found
        }
        // A continuously changing folder must not spin or silently cache a false EOF.
        positions = emptyMap()
        _ui.value = ViewerUi(listOf(anchor), error = SsyncError.Cancelled(), loaded = true)
    }

    private data class Candidate(val media: List<Pair<Int, Node>>, val singlePage: Boolean) {
        fun agrees(other: Candidate, sort: SortKey) = media.size == other.media.size && media.indices.all { i ->
            val (index, n) = media[i]
            val (otherIndex, otherNode) = other.media[i]
            index == otherIndex && n.sameListingRow(otherNode, sort)
        }
    }

    /** Don't publish a splice as a complete window. Even an identical overlap can hide
     * a photo moved into a range already passed. Confirm multi-page results from the anchor. */
    private suspend fun scanWindow(id: String, index: Int): Candidate? {
        val observed = vault as? ObservedIndex
        val revision = observed?.stableRevision()
        var reads = 0
        fun stable() = observed == null || revision != null && revision == observed.stableRevision()
        suspend fun page(start: Int, limit: Int = PAGE_SIZE): List<Node> {
            if (++reads > 1 && !stable()) throw SsyncError.Cancelled()
            return vaultCall { vault.list_children(parent, sort, descending, start.toUInt(), limit.toUInt()) }
        }
        var left = (index - PAGE_SIZE / 2).coerceAtLeast(0)
        var rows = page(left)
        // A sync may have moved the tapped row. Locate its actual position, one page at a time.
        if (rows.none { it.id == id }) {
            left = 0
            rows = page(left)
            while (rows.none { it.id == id }) {
                if (rows.size < PAGE_SIZE) throw SsyncError.NotFound()
                val boundary = rows.last()
                left += rows.lastIndex
                rows = page(left)
                if (!boundary.sameListingRow(rows.firstOrNull(), sort)) return null
            }
        }
        val media = rows.mapIndexedNotNull { i, n -> if (viewable(n)) left + i to n else null }.toMutableList()
        if (media.none { it.second.id == id }) throw SsyncError.NotFound()
        val ids = media.mapTo(mutableSetOf()) { it.second.id }
        // Only the anchor is exposed while these independent reads are unsettled.
        if (media.first().second.id == id) {
            var end = left
            var boundary = rows.first()
            while (end > 0) {
                val start = (end - PAGE_SIZE + 1).coerceAtLeast(0)
                val prior = page(start, end - start + 1)
                if (!boundary.sameListingRow(prior.getOrNull(end - start), sort)) return null
                val i = prior.indexOfLast { viewable(it) && it.id !in ids }
                if (i >= 0) { media.add(0, start + i to prior[i]); ids.add(prior[i].id); break }
                end = start
                boundary = prior.first()
            }
        }
        if (rows.size == PAGE_SIZE && media.lastOrNull()?.second?.id == id) {
            var start = left + rows.lastIndex
            var boundary = rows.last()
            while (true) {
                val next = page(start)
                if (!boundary.sameListingRow(next.firstOrNull(), sort)) return null
                val i = next.indexOfFirst { viewable(it) && it.id !in ids }
                if (i >= 0) { media.add(start + i to next[i]); break }
                if (next.size < PAGE_SIZE) break
                start += next.lastIndex
                boundary = next.last()
            }
        }
        if (reads > 1 && !stable()) return null
        return Candidate(media, reads == 1)
    }
}

private fun Node.sameListingRow(other: Node?, sort: SortKey) = other != null &&
    id == other.id && kind == other.kind && display_name == other.display_name && mime == other.mime && when (sort) {
        SortKey.Name -> name == other.name
        SortKey.Mtime -> mtime_ms == other.mtime_ms
        SortKey.Size -> size == other.size
        SortKey.TakenAt -> taken_at_ms == other.taken_at_ms && mtime_ms == other.mtime_ms
    }

private val IMAGE_EXTENSIONS = setOf(
    "jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "avif", "bmp", "tif", "tiff", "dng", "ico",
)
private val VIDEO_EXTENSIONS = setOf(
    "mp4", "mov", "m4v", "mkv", "webm", "avi", "3gp", "mpeg", "mpg",
)
private val AUDIO_EXTENSIONS = setOf(
    "mp3", "m4a", "aac", "wav", "flac", "ogg", "oga", "opus", "aiff",
)
private val TEXT_EXTENSIONS = setOf(
    "txt", "md", "markdown", "log", "csv", "tsv", "json", "xml", "yaml", "yml", "ini", "conf",
    "kt", "rs", "swift", "py", "js", "ts", "html", "css", "sh", "toml", "c", "h", "cpp", "java", "sql",
)

fun Node.fileExtension(): String {
    if (kind != NodeKind.File) return ""
    val candidate = display_name.ifEmpty { name }
    val dot = candidate.lastIndexOf('.')
    return if (dot > 0 && dot < candidate.length - 1) candidate.substring(dot + 1).lowercase() else ""
}

private fun Node.hasGenericMime(): Boolean =
    mime.isBlank() || mime.equals("application/octet-stream", ignoreCase = true)

fun Node.isImage() = kind == NodeKind.File && (
    mime.startsWith("image/", ignoreCase = true) || (hasGenericMime() && fileExtension() in IMAGE_EXTENSIONS)
)
fun Node.isVideo() = kind == NodeKind.File && (
    mime.startsWith("video/", ignoreCase = true) || (hasGenericMime() && fileExtension() in VIDEO_EXTENSIONS)
)
fun Node.isAudio() = kind == NodeKind.File && (
    mime.startsWith("audio/", ignoreCase = true) || (hasGenericMime() && fileExtension() in AUDIO_EXTENSIONS)
)
fun Node.isPdf() = kind == NodeKind.File && (
    mime.equals("application/pdf", ignoreCase = true) || (hasGenericMime() && fileExtension() == "pdf")
)
fun Node.isText() = kind == NodeKind.File && (
    mime.startsWith("text/", ignoreCase = true) || (hasGenericMime() && fileExtension() in TEXT_EXTENSIONS)
)
/** Everything the lightbox pager can show: image, video, audio, PDF and bounded text. */
fun Node.isViewable() = kind == NodeKind.File && (isImage() || isVideo() || isAudio() || isPdf() || isText())

fun Node.inferredMimeType(): String? {
    if (mime.isNotBlank() && !mime.equals("application/octet-stream", ignoreCase = true)) return mime
    return when (fileExtension()) {
        "mp4", "m4v" -> "video/mp4"
        "mov" -> "video/quicktime"
        "mkv" -> "video/x-matroska"
        "webm" -> "video/webm"
        "3gp" -> "video/3gpp"
        "avi" -> "video/x-msvideo"
        "mp3" -> "audio/mpeg"
        "m4a" -> "audio/mp4"
        "aac" -> "audio/aac"
        "wav" -> "audio/wav"
        "flac" -> "audio/flac"
        "ogg", "oga" -> "audio/ogg"
        "opus" -> "audio/opus"
        "heic" -> "image/heic"
        "heif" -> "image/heif"
        "avif" -> "image/avif"
        else -> null
    }
}

/** Client-side mirror of `ssync_format::normalize_name`: NFC, trimmed, no separators or dot names.
 * Returns null when the name can never be valid; the core still makes the final decision. */
fun normalizeName(raw: String): String? {
    val n = java.text.Normalizer.normalize(raw.trim(), java.text.Normalizer.Form.NFC)
    if (n.isEmpty() || n == "." || n == ".." || n.length > 255) return null
    if (n.any { it == '/' || it == '\\' || it == '\u0000' || it.isISOControl() }) return null
    return n
}

/** Client-side mirror of the core's pairing-link parser: `ssync://pair?u=<server url>&c=<one-time code>`.
 * Returns null when the text can never be a pairing link; the core makes the final decision. */
fun parsePairingUri(raw: String): Pair<String, String>? {
    val text = raw.trim()
    if (!text.startsWith("ssync://pair?")) return null
    val params = text.substringAfter('?').split('&').mapNotNull { part ->
        val eq = part.indexOf('=')
        if (eq <= 0) null else part.substring(0, eq) to percentDecode(part.substring(eq + 1))
    }.toMap()
    val url = params["u"]?.takeIf { it.startsWith("https://") || it.startsWith("http:") } ?: return null
    return url to (params["c"]?.takeIf { it.isNotBlank() } ?: return null)
}

/** Strict percent-decoding: a literal '+' stays '+' (URLDecoder alone would turn it into a space). */
private fun percentDecode(s: String): String =
    runCatching { java.net.URLDecoder.decode(s.replace("+", "%2B"), "UTF-8") }.getOrDefault("")

/** `true` for the devices the user may revoke: never this device, whatever the server says. */
fun RegisteredDevice.canRevoke(): Boolean = revocable && !is_current

data class OfflineUi(val pins: List<PinInfo> = emptyList(), val offset: Int = 0, val count: Int = 0,
                     val paused: Boolean = false, val error: SsyncError? = null)

class OfflineViewModel(
    private val vault: SsyncVault,
    private val settings: AppSettings,
    io: CoroutineDispatcher = Dispatchers.IO,
    scope: CoroutineScope? = null,
) : VaultViewModel(io, scope) {
    private val _ui = MutableStateFlow(OfflineUi())
    val ui: StateFlow<OfflineUi> = _ui

    suspend fun load() = mutex.withLock { page(_ui.value.offset) }

    suspend fun around(first: Int, last: Int) = mutex.withLock {
        val s = _ui.value
        if (first < s.offset || last >= s.offset + s.pins.size && last < s.count) {
            // Leave room to scroll in either direction without re-reading a page per row.
            val spare = (PAGE_SIZE - (last - first + 1)).coerceAtLeast(0)
            page((first - spare / 2).coerceAtLeast(0))
        }
    }

    private suspend fun page(index: Int) {
        try {
            val count = vaultCall { vault.pin_count().coerceAtMost(Int.MAX_VALUE.toULong()).toInt() }
            val start = index.coerceIn(0, (count - PAGE_SIZE).coerceAtLeast(0))
            val pins = vaultCall { vault.list_pins(start.toUInt(), PAGE_SIZE.toUInt()) }
            _ui.value = OfflineUi(pins, start, count, settings.pausedForSpace)
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
        }
    }

    /** Unpinning only removes the pin; cached blobs stay until evicted. */
    suspend fun unpin(id: String) {
        try {
            vaultCall { vault.set_pinned(id, false) }
            load()
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
        }
    }
}

data class StorageUi(
    val stats: StorageStats? = null,
    val freeBytes: Long? = null,
    val minFreeBytes: Long = DEFAULT_MIN_FREE,
    val freedByClear: Long? = null,
    val paused: Boolean = false,
    val error: SsyncError? = null,
    val features: StorageFeatures? = null,
    val checkpointSeq: Long? = null,
    val checkpointNote: Int? = null,
    /** Session-scoped consent to trust the checkpoint publisher (default off). */
    val checkpointTrusted: Boolean = false,
    val gcPreview: GcLivePreview? = null,
    val gcReport: GcReport? = null,
    val gcNote: Int? = null,
    /** The sealed preview this screen currently holds; null when nothing is sealed or it settled. */
    val managed: ManagedPreview? = null,
    /** The last reclaim outcome; a receipt is shown, a typed refusal is explained. */
    val sweepOutcome: ManagedSweepOutcome? = null,
    val sweepNote: Int? = null,
    /** The journaled sweep identities; a non-empty list means a reclaim will resume. */
    val sweepPending: List<ManagedSweepPending> = emptyList(),
    /** A reclaim is in flight: every control on the card is disabled until it settles. */
    val managedSweeping: Boolean = false,
    /** The vault's persisted writer controls; null until read from the unlocked core. */
    val writer: WriterSettings? = null,
    /** The vault's persisted max version history limit (1..50, default 5); null until read from the unlocked core. */
    val versionHistoryLimit: UInt? = null,
    /** Current number of items inside Trash; null until read from the unlocked core. */
    val trashCount: ULong? = null,
)

class StorageViewModel(
    private val vault: SsyncVault,
    private val settings: AppSettings,
    private val freeSpace: () -> Long,
    io: CoroutineDispatcher = Dispatchers.IO,
    scope: CoroutineScope? = null,
    private val changeReserve: (Long) -> Unit = { settings.applyReserve(vault, it) },
) : VaultViewModel(io, scope) {
    private val _ui = MutableStateFlow(StorageUi())
    val ui: StateFlow<StorageUi> = _ui

    suspend fun load() = mutex.withLock {
        try {
            val s = vaultCall { vault.storage_stats() }
            val free = vaultCall { sampleFreeBytes(freeSpace) }
            val features = vaultCall { vault.storageFeatures() }
            val trusted = vaultCall { vault.checkpointTrust() }
            // Reading the journal costs nothing and seals nothing: only an explicit seal looks.
            val pending = vaultCall { vault.listSweepPending() }
            val writer = vaultCall { vault.writerOptions() }
            val versionLimit = vaultCall { vault.versionHistoryLimit() }
            val trashCount = vaultCall { vault.trashCount() }
            _ui.update {
                it.copy(
                    stats = s, freeBytes = free, minFreeBytes = settings.minFreeBytes,
                    paused = settings.pausedForSpace, error = null, features = features,
                    checkpointTrusted = trusted, sweepPending = pending, writer = writer,
                    versionHistoryLimit = versionLimit, trashCount = trashCount,
                )
            }
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
        }
    }

    suspend fun clearCache() {
        try {
            val freed = vaultCall { vault.clear_cache() }.toLong()
            _ui.update { it.copy(freedByClear = freed) }
            load()
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error, freedByClear = null) }
        }
    }

    suspend fun setMinFree(bytes: Long) {
        try {
            vaultCall { changeReserve(bytes) }
            load()
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
        }
    }

    /**
     * Persist the vault's writer controls in the core (encrypted store), then show what the core
     * reports back. Nothing is cached in Android preferences: the row belongs to the vault and a
     * Forget erases it with the store. A failure keeps the previously displayed value.
     */
    suspend fun setWriterOptions(options: WriterSettings) {
        try {
            val saved = vaultCall { vault.setWriterOptions(options); vault.writerOptions() }
            _ui.update { it.copy(writer = saved) }
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
        }
    }

    /**
     * Persist the vault's max version history display limit (1..50, default 5) inside SQLCipher
     * `store.db` (never in Android SharedPreferences).
     */
    suspend fun setVersionHistoryLimit(limit: UInt) {
        try {
            val saved = vaultCall { vault.setVersionHistoryLimit(limit); vault.versionHistoryLimit() }
            _ui.update { it.copy(versionHistoryLimit = saved) }
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
        }
    }

    /** Opt this session into trusting the checkpoint publisher (bootstrap). Resets on lock. */
    suspend fun setCheckpointTrust(allow: Boolean) {
        try {
            vaultCall { vault.setCheckpointTrust(allow) }
            _ui.update { it.copy(checkpointTrusted = allow) }
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
        }
    }

    /** Publish the encrypted checkpoint at the verified head; the result is a hint, nothing more. */
    suspend fun publishCheckpoint() {
        try {
            when (val o = vaultCall { vault.publishCheckpoint() }) {
                is PublishOutcome.Published -> _ui.update { it.copy(checkpointSeq = o.seq, checkpointNote = null) }
                is PublishOutcome.Superseded -> _ui.update { it.copy(checkpointSeq = o.seq, checkpointNote = R.string.storage_checkpoint_superseded) }
                PublishOutcome.Empty -> _ui.update { it.copy(checkpointNote = R.string.storage_checkpoint_empty) }
                PublishOutcome.NotCurrent -> _ui.update { it.copy(checkpointNote = R.string.storage_checkpoint_not_current) }
                PublishOutcome.Unverified -> _ui.update { it.copy(checkpointNote = R.string.storage_checkpoint_unverified) }
                PublishOutcome.Diverged -> _ui.update { it.copy(checkpointNote = R.string.storage_checkpoint_diverged) }
                PublishOutcome.TooLarge -> _ui.update { it.copy(checkpointNote = R.string.storage_checkpoint_too_large) }
                PublishOutcome.Unresolved -> _ui.update { it.copy(checkpointNote = R.string.storage_checkpoint_unresolved) }
                PublishOutcome.Unsupported -> _ui.update { it.copy(checkpointNote = R.string.storage_checkpoint_unsupported) }
            }
            load()
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
        }
    }

    /** Local-only preview of the files a declaration would cover. */
    suspend fun gcPreview() {
        try {
            val p = vaultCall { vault.gcLivePreview() }
            _ui.update { it.copy(gcPreview = p, gcReport = null, gcNote = null) }
            load()
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
        }
    }

    /** The confirmed declaration. Runs only after the explicit consent dialog. */
    suspend fun gcDeclare() {
        try {
            when (val i = vaultCall { vault.gcDeclare() }) {
                is GcInspection.Done -> _ui.update { it.copy(gcReport = i.report, gcNote = null) }
                GcInspection.NotCurrent -> _ui.update { it.copy(gcReport = null, gcNote = R.string.storage_gc_not_current) }
                GcInspection.Unsupported -> _ui.update { it.copy(gcReport = null, gcNote = R.string.storage_gc_unsupported) }
            }
            load()
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
        }
    }

    /** Seal the current eligible set and show the bytes a reclaim would cover. Look-only. */
    suspend fun sealSweep() {
        try {
            val p = vaultCall { vault.managedPreview() }
            _ui.update { it.copy(managed = p, sweepOutcome = null, sweepNote = null) }
            load()
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
        }
    }

    /**
     * The confirmed reclaim of the sealed manifest. This is the one action on the card that
     * reclaims server storage, so a second tap inside the window a slow reclaim leaves open must
     * not become a second confirmation: the guard is taken before the first suspension and only
     * released once the call has settled.
     */
    suspend fun sweepConfirm() {
        val sealed = (_ui.value.managed as? ManagedPreview.Done)?.manifest ?: return
        if (!beginSweep()) return
        try {
            val outcome = vaultCall { vault.sweepConfirm(sealed.manifest) }
            // A definite answer settles the seal; a refusal that changes nothing keeps it.
            if (outcome == ManagedSweepOutcome.GracePending) {
                _ui.update { it.copy(sweepOutcome = outcome, sweepNote = R.string.storage_sweep_grace) }
            } else {
                _ui.update {
                    it.copy(
                        managed = null, sweepOutcome = outcome,
                        sweepNote = when (outcome) {
                            ManagedSweepOutcome.Unsupported -> R.string.storage_sweep_unsupported
                            ManagedSweepOutcome.Absent -> R.string.storage_sweep_absent
                            ManagedSweepOutcome.Retired -> R.string.storage_sweep_retired
                            ManagedSweepOutcome.Executed -> R.string.storage_sweep_executed
                            else -> null
                        },
                    )
                }
            }
            load()
        } catch (e: SsyncError) {
            // The journaled identity survives a lost reply, so the seal stays for a retry.
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
        } finally {
            endSweep()
        }
    }

    /** Local-only: forget the sealed look (or its journaled identity) without sending anything. */
    suspend fun sweepCancel() {
        val sealed = (_ui.value.managed as? ManagedPreview.Done)?.manifest?.manifest
            ?: _ui.value.sweepPending.firstOrNull()?.manifest
        if (sealed == null) {
            _ui.update { it.copy(sweepNote = R.string.storage_sweep_nothing_pending) }
            return
        }
        try {
            vaultCall { vault.sweepCancel(sealed) }
            _ui.update { it.copy(managed = null, sweepOutcome = null, sweepNote = null) }
            load()
        } catch (_: SsyncError.NotFound) {
            // Nothing was journaled for this seal: the preview simply expires unused.
            _ui.update { it.copy(managed = null, sweepOutcome = null, sweepNote = R.string.storage_sweep_nothing_pending) }
        } catch (e: SsyncError) {
            val error = e.forPage()
            _ui.update { it.copy(error = error) }
        }
    }

    private val sweepGate = Any()

    /** Take the in-flight guard; false when a reclaim is already running. */
    private fun beginSweep(): Boolean = synchronized(sweepGate) {
        if (_ui.value.managedSweeping) return false
        _ui.update { it.copy(managedSweeping = true) }
        true
    }

    private fun endSweep(): Unit = synchronized(sweepGate) { _ui.update { it.copy(managedSweeping = false) } }
}

/** Pairing links live 10 minutes: long enough to scan, short enough to expire unused. */
const val PAIRING_TTL_SECONDS = 600u

data class DevicesUi(
    val devices: List<RegisteredDevice>? = null,
    /** A live pairing QR; shown until dismissed or the window locks. */
    val pairing: QrCodeData? = null,
    val busy: Boolean = false,
    val error: SsyncError? = null,
)

class DevicesViewModel(
    private val vault: SsyncVault,
    io: CoroutineDispatcher = Dispatchers.IO,
    scope: CoroutineScope? = null,
) : VaultViewModel(io, scope) {
    private val _ui = MutableStateFlow(DevicesUi())
    val ui: StateFlow<DevicesUi> = _ui

    suspend fun load() {
        try { _ui.update { it.copy(devices = vaultCall { vault.listDevices() }, error = null) } }
        catch (e: SsyncError) { _ui.update { it.copy(error = e.forPage()) } }
    }

    /** The list is read back from the server: the row disappears only once the server agrees. */
    suspend fun revoke(deviceId: String) {
        try { _ui.update { it.copy(devices = vaultCall { vault.revokeDevice(deviceId); vault.listDevices() }, error = null) } }
        catch (e: SsyncError) { _ui.update { it.copy(error = e.forPage()) } }
    }

    suspend fun createPairing(nameHint: String? = null, role: String = "rw") {
        _ui.update { it.copy(busy = true) }
        try {
            val qr = vaultCall { vault.createDevicePairing(nameHint, role, PAIRING_TTL_SECONDS) }
            _ui.update { it.copy(pairing = qr, busy = false, error = null) }
        } catch (e: SsyncError) { _ui.update { it.copy(busy = false, error = e.forPage()) } }
    }

    /** Dropping the dialog forgets the code; the server expires it on its own. */
    fun dismissPairing() = _ui.update { it.copy(pairing = null) }
}

// -- Data layer additions (default parameters keep existing constructors source-compatible) --

/** How an upload resolves a name collision, mirroring the core's conflict policy. */
enum class ConflictPolicy { Skip, Overwrite, KeepBoth }

/** Credential for a password change: the current password or the recovery key. */
sealed class PasswordChangeAuth {
    data class CurrentPassword(val old: String) : PasswordChangeAuth()
    data class RecoveryKey(val key: String) : PasswordChangeAuth()
}

/** A queued/local upload candidate; `local_id` ties the result back to the queue row. */
data class UploadCandidate(
    val local_id: String = "",
    val relative_path: String,
    val size: ULong = 0uL,
    val mtime_ms: Long = 0L,
    val is_dir: Boolean = false,
)

/** A name collision (or kind mismatch) between an upload candidate and the remote index. */
data class UploadConflict(
    val local_id: String = "",
    val relative_path: String,
    val local_size: ULong = 0uL,
    val local_mtime_ms: Long = 0L,
    val conflict_kind: String = "same_name",
    val likely_identical: Boolean = false,
    val existing: Node,
)

/** Result of a single streamed upload. */
data class UploadOutcome(
    val status: String = "uploaded",
    val node: Node,
)

/** Streaming byte source for uploads: offsets read straight from the content URI by the caller. */
interface UploadByteSource {
    fun len(): ULong
    fun read(offset: ULong, len: UInt): ByteArray
}

/** Cancellation probe handed to the core per transfer. */
fun interface UploadCancel {
    fun is_cancelled(): Boolean
}

/** Progress callback for streamed transfers. */
fun interface TransferListener {
    fun on_progress(bytes_done: ULong, total_bytes: ULong)
}

/** Server-side stats snapshot; all extra fields default so fakes can omit them. */
data class ServerStats(
    val protocol: UInt,
    val server_version: String,
    val vault_initialized: Boolean,
    val blob_count: ULong = 0uL,
    val blob_bytes: ULong = 0uL,
    val log_head: ULong = 0uL,
    val log_bytes: ULong = 0uL,
    val disk_free_bytes: ULong? = null,
    val disk_total_bytes: ULong? = null,
    val disk_warning: Boolean? = null,
    val last_scrub_ms: Long? = null,
    val scrub_corrupt_count: ULong? = null,
    /** Server-enforced vault quota; null on a server without quotas. */
    val quota_bytes: ULong? = null,
    val used_bytes: ULong? = null,
)

/** Upload/download caps; 0uL means unlimited. */
data class TransferLimits(
    val max_upload_bps: ULong = 0uL,
    val max_download_bps: ULong = 0uL,
)
