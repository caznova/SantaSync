package io.acaz.ssync

import android.Manifest
import android.app.AuthenticationRequiredException
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.AssetFileDescriptor
import android.database.Cursor
import android.database.CursorWindow
import android.database.MatrixCursor
import android.graphics.Point
import android.net.Uri
import android.os.Build
import android.os.CancellationSignal
import android.os.Handler
import android.os.HandlerThread
import android.os.OperationCanceledException
import android.os.ParcelFileDescriptor
import android.os.ProxyFileDescriptorCallback
import android.os.storage.StorageManager
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.DocumentsContract.Root
import android.provider.DocumentsProvider
import android.system.ErrnoException
import android.system.OsConstants
import java.io.FileNotFoundException
import java.io.IOException
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

private const val SAF_ROOT = "ssync-vault"
private const val SAF_TITLE = "sSync"
private const val TRASH_NAME = ".ssync-trash"
private fun nodeId(id: String) = if (id == "/") ROOT_ID else id

class SsyncDocumentsProvider : DocumentsProvider() {
    private val app get() = context!!.applicationContext as VaultApp
    private val authority get() = app.packageName + ".documents"
    private val handler by lazy { Handler(HandlerThread("ssync-saf-read").apply { start() }.looper) }
    // ponytail: bound pipe workers; add idle timeouts if abandoned writers become a problem.
    private val writers = ThreadPoolExecutor(4, 4, 30, TimeUnit.SECONDS, ArrayBlockingQueue(4))
        .apply { allowCoreThreadTimeOut(true) }

    override fun onCreate() = true

    override fun queryRoots(projection: Array<out String>?): Cursor {
        val state = runCatching { app.safState() }.getOrDefault(VaultState.Locked)
        val columns = projection ?: ROOT_COLUMNS
        return MatrixCursor(columns).apply {
            addRow(columns.map { safRootColumn(state, it) })
            setNotificationUri(app.contentResolver, rootsUri(app))
        }
    }

    override fun queryDocument(documentId: String, projection: Array<out String>?): Cursor = try {
        access(Cursor::close) { rows(projection, documentUri(nodeId(documentId)), listOf(node(documentId)), ::active) }
    } catch (e: SecurityException) {
        // ponytail: DocumentsUI needs a public root stub until it handles authentication on root lookup.
        if (e !is AuthenticationRequiredException || nodeId(documentId) != ROOT_ID ||
            app.checkCallingPermission(Manifest.permission.MANAGE_DOCUMENTS) !=
            PackageManager.PERMISSION_GRANTED) throw e
        rows(projection, documentUri(ROOT_ID)) { column ->
            when (column) {
                Document.COLUMN_DOCUMENT_ID -> ROOT_ID
                Document.COLUMN_DISPLAY_NAME -> SAF_TITLE
                Document.COLUMN_MIME_TYPE -> Document.MIME_TYPE_DIR
                Document.COLUMN_FLAGS -> 0
                else -> null
            }
        }
    }

    override fun queryChildDocuments(parentDocumentId: String, projection: Array<out String>?, sortOrder: String?): Cursor = access(Cursor::close) {
        rows(projection, childrenUri(nodeId(parentDocumentId)), children(parentDocumentId), ::active)
    }

    override fun querySearchDocuments(rootId: String, query: String?, projection: Array<out String>?): Cursor = access(Cursor::close) {
        if (rootId != SAF_ROOT) throw FileNotFoundException("Unknown sSync root")
        rows(projection, rootsUri(app), search(query.orEmpty()), ::active)
    }

    override fun isChildDocument(parentDocumentId: String, documentId: String): Boolean = access {
        isChild(parentDocumentId, documentId)
    }

    override fun findDocumentPath(parentDocumentId: String?, childDocumentId: String): DocumentsContract.Path = access {
        val path = path(childDocumentId)
        val parent = parentDocumentId ?: ROOT_ID
        val start = path.indexOf(nodeId(parent))
        if (start < 0) throw FileNotFoundException("Document is not in this tree")
        DocumentsContract.Path(if (parentDocumentId == null) SAF_ROOT else null, listOf(parent) + path.drop(start + 1))
    }

    override fun createDocument(parentDocumentId: String, mimeType: String, displayName: String): String = access {
        mutate { create(parentDocumentId, mimeType, displayName).also { changed(it.id, it.parent_id) }.id }
    }

    override fun deleteDocument(documentId: String): Unit = access {
        mutate { changed(nodeId(documentId), trash(documentId)) }
    }

    override fun renameDocument(documentId: String, displayName: String): String? = access {
        mutate { rename(documentId, displayName).also { changed(it.id, it.parent_id) }.id.takeIf { it != documentId } }
    }

    override fun moveDocument(sourceDocumentId: String, sourceParentDocumentId: String, targetParentDocumentId: String): String = access {
        mutate {
            move(sourceDocumentId, sourceParentDocumentId, targetParentDocumentId).also {
                changed(it.id, nodeId(sourceParentDocumentId), it.parent_id)
            }.id
        }
    }

    override fun openDocument(documentId: String, mode: String, signal: CancellationSignal?): ParcelFileDescriptor = access(::closeDescriptor) {
        signal?.throwIfCanceled()
        when (mode) {
            "r" -> proxy(openReader(documentId), signal)
            "w", "wt" -> writePipe(file(documentId), signal)
            else -> throw FileNotFoundException("Unsupported sSync open mode")
        }
    }

    override fun openDocumentThumbnail(documentId: String, sizeHint: Point, signal: CancellationSignal?): AssetFileDescriptor = access({ it.close() }) {
        signal?.throwIfCanceled()
        // ponytail: use the proxy until pipe readers can be revoked without draining queued plaintext.
        AssetFileDescriptor(proxy(openThumbnail(documentId), signal), 0, AssetFileDescriptor.UNKNOWN_LENGTH)
    }

    private val mutationLock = Any()
    private inline fun <T> mutate(block: () -> T): T = synchronized(mutationLock, block)

    private fun SafSession.proxy(reader: FileReader, signal: CancellationSignal?): ParcelFileDescriptor {
        val lease = app.documentStreams.track(this) { reader.close() }
        signal?.setOnCancelListener(lease::revoke)
        fun available() = lease.active() && signal?.isCanceled != true
        fun finish() {
            lease.revoke()
            signal?.setOnCancelListener(null)
        }
        val callback = object : ProxyFileDescriptorCallback() {
            private inline fun <T> active(block: () -> T): T {
                try {
                    if (!available()) throw SsyncError.Locked()
                    return block()
                } catch (e: Exception) {
                    val code = when {
                        signal?.isCanceled == true -> OsConstants.ECANCELED
                        !available() || e is SsyncError.Locked -> OsConstants.EACCES
                        e is IllegalArgumentException -> OsConstants.EINVAL
                        else -> OsConstants.EIO
                    }
                    throw ErrnoException("sSync proxy", code)
                }
            }

            override fun onGetSize() = active {
                reader.size().coerceAtMost(Long.MAX_VALUE.toULong()).toLong().also {
                    if (!available()) throw SsyncError.Locked()
                }
            }
            override fun onRead(offset: Long, size: Int, data: ByteArray) = active {
                readSafRange(reader, offset, size, data, ::available)
            }
            override fun onRelease() = finish()
        }
        try {
            if (!available()) {
                signal?.throwIfCanceled()
                throw SsyncError.Locked()
            }
            return app.getSystemService(StorageManager::class.java)!!.openProxyFileDescriptor(
                ParcelFileDescriptor.MODE_READ_ONLY, callback, handler,
            ).also {
                if (!available()) {
                    it.close()
                    signal?.throwIfCanceled()
                    throw SsyncError.Locked()
                }
            }
        } catch (e: Exception) {
            finish()
            throw e
        }
    }

    private fun SafSession.writePipe(target: Node, signal: CancellationSignal?): ParcelFileDescriptor {
        val (input, output) = ParcelFileDescriptor.createReliablePipe()
        fun closeInput(error: String?) = synchronized(input) {
            runCatching { if (error == null) input.close() else input.closeWithError(error) }
            Unit
        }
        val spool = AtomicReference<SafUploadSource>()
        val lease = app.documentStreams.track(this) {
            closeInput("sSync write cancelled or locked")
            spool.getAndSet(null)?.close()
        }
        signal?.setOnCancelListener(lease::revoke)
        fun available() = lease.active() && signal?.isCanceled != true
        try {
            writers.execute {
                try {
                    val ensureActive = { if (!available()) throw SsyncError.Cancelled() }
                    ensureActive()
                    SafUploadSource(app.cacheDir).use { source ->
                        spool.set(source)
                        ensureActive()
                        source.receive(ParcelFileDescriptor.AutoCloseInputStream(input), ensureActive) {
                            app.freeSpace() - app.settings.minFreeBytes >= 512 * 1024
                        }
                        ensureActive()
                        mutate {
                            ensureActive()
                            upload(target, source, UploadCancel { !available() })
                            changed(target.id, target.parent_id)
                        }
                    }
                } catch (_: Exception) {
                    closeInput("sSync write failed")
                } finally {
                    closeInput(null)
                    lease.revoke()
                    signal?.setOnCancelListener(null)
                }
            }
            if (!lease.active()) {
                output.closeWithError("sSync write unavailable")
                signal?.throwIfCanceled()
                throw SsyncError.Locked()
            }
            return output
        } catch (_: RejectedExecutionException) {
            lease.revoke()
            signal?.setOnCancelListener(null)
            output.close()
            throw FileNotFoundException("Too many sSync writes")
        }
    }

    private fun closeDescriptor(descriptor: ParcelFileDescriptor) = descriptor.closeWithError("sSync locked")

    private inline fun <T> access(discard: (T) -> Unit = {}, block: SafSession.() -> T): T {
        val session = try { app.safSession() } catch (e: SsyncError) { throw failure(e) }
        return try {
            session.check()
            session.block().also {
                if (!session.active()) {
                    runCatching { discard(it) }
                    throw SsyncError.Locked()
                }
            }
        } catch (e: SsyncError) {
            throw if (!session.active()) authentication() else failure(e)
        } catch (e: IOException) {
            if (!session.active()) throw authentication()
            throw if (e is FileNotFoundException) e else FileNotFoundException("sSync document unavailable")
        }
    }

    private fun failure(error: SsyncError): Exception = when (error) {
        is SsyncError.Locked, is SsyncError.NotConfigured -> authentication()
        is SsyncError.Cancelled -> OperationCanceledException()
        is SsyncError.Conflict -> FileNotFoundException("An sSync document with that name already exists")
        else -> FileNotFoundException("sSync document unavailable")
    }

    private fun authentication(): SecurityException {
        val denied = SecurityException("Unlock in sSync")
        val ctx = context ?: return denied
        if (Build.VERSION.SDK_INT < 29) return denied
        val action = PendingIntent.getActivity(ctx, 0, Intent(ctx, MainActivity::class.java).setAction(UNLOCK_ACTION), PendingIntent.FLAG_IMMUTABLE)
            ?: return denied
        return AuthenticationRequiredException(denied, action)
    }

    private fun documentUri(id: String) = DocumentsContract.buildDocumentUri(authority, id)
    private fun childrenUri(id: String) = DocumentsContract.buildChildDocumentsUri(authority, id)

    private fun changed(id: String, vararg parents: String) {
        val uris = listOf(documentUri(id)) + parents.distinct().flatMap { listOf(documentUri(it), childrenUri(it)) }
        uris.forEach { runCatching { app.contentResolver.notifyChange(it, null, 0) } }
    }

    private fun rows(projection: Array<out String>?, uri: Uri, row: (String) -> Any?): Cursor =
        documentCursor(projection, uri, 1) { columns -> addRow(columns.map(row)) }

    private fun rows(projection: Array<out String>?, uri: Uri, nodes: List<Node>, available: () -> Boolean): Cursor =
        documentCursor(projection, uri, nodes.size, available) { columns -> nodes.forEach { addRow(columns.map(it::safColumn)) } }

    private inline fun documentCursor(projection: Array<out String>?, uri: Uri, size: Int,
        noinline available: () -> Boolean = { true }, fill: MatrixCursor.(Array<out String>) -> Unit): Cursor {
        val columns = projection ?: DOCUMENT_COLUMNS
        return object : MatrixCursor(columns, size) {
            override fun fillWindow(position: Int, window: CursorWindow) {
                if (!available()) throw authentication()
                super.fillWindow(position, window)
                if (!available()) {
                    window.clear()
                    throw authentication()
                }
            }
        }.apply {
            fill(columns)
            setNotificationUris(app.contentResolver, listOf(uri, rootsUri(app)).distinct())
        }
    }

    companion object {
        internal const val UNLOCK_ACTION = "io.acaz.ssync.action.UNLOCK_DOCUMENTS"
        internal fun rootsUri(context: Context): Uri = DocumentsContract.buildRootsUri(context.packageName + ".documents")

        private val ROOT_COLUMNS = arrayOf(Root.COLUMN_ROOT_ID, Root.COLUMN_DOCUMENT_ID, Root.COLUMN_TITLE,
            Root.COLUMN_SUMMARY, Root.COLUMN_FLAGS, Root.COLUMN_ICON)
        private val DOCUMENT_COLUMNS = arrayOf(Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME,
            Document.COLUMN_MIME_TYPE, Document.COLUMN_LAST_MODIFIED, Document.COLUMN_SIZE, Document.COLUMN_FLAGS)
    }
}

internal fun safRootColumn(state: VaultState, column: String): Any? = when (column) {
    Root.COLUMN_ROOT_ID -> SAF_ROOT
    Root.COLUMN_DOCUMENT_ID -> ROOT_ID
    Root.COLUMN_TITLE -> SAF_TITLE
    Root.COLUMN_SUMMARY -> when (state) {
        VaultState.NotConfigured -> "Not configured"
        VaultState.Locked -> "Locked — unlock in sSync"
        VaultState.Unlocked -> null
    }
    Root.COLUMN_FLAGS -> Root.FLAG_SUPPORTS_CREATE or Root.FLAG_SUPPORTS_IS_CHILD or Root.FLAG_SUPPORTS_SEARCH
    Root.COLUMN_ICON -> R.mipmap.ic_launcher
    else -> null
}

internal fun Node.safColumn(column: String): Any? = when (column) {
    Document.COLUMN_DOCUMENT_ID -> id
    Document.COLUMN_DISPLAY_NAME -> if (id == ROOT_ID) SAF_TITLE else display_name
    Document.COLUMN_MIME_TYPE -> if (kind == NodeKind.Dir) Document.MIME_TYPE_DIR else VaultProvider.mimeOf(this)
    Document.COLUMN_LAST_MODIFIED -> mtime_ms
    Document.COLUMN_SIZE -> size.coerceAtMost(Long.MAX_VALUE.toULong()).toLong()
    Document.COLUMN_FLAGS -> {
        val mutate = Document.FLAG_SUPPORTS_DELETE or Document.FLAG_SUPPORTS_RENAME or Document.FLAG_SUPPORTS_MOVE
        when {
            id == ROOT_ID -> Document.FLAG_DIR_SUPPORTS_CREATE
            kind == NodeKind.Dir -> Document.FLAG_DIR_SUPPORTS_CREATE or mutate
            else -> Document.FLAG_SUPPORTS_WRITE or mutate or (if (has_thumb) Document.FLAG_SUPPORTS_THUMBNAIL else 0)
        }
    }
    else -> null
}

internal class SafSession(private val vault: SsyncVault, private val owner: Installation, private val unlocked: () -> Boolean) {
    fun active() = owner.current && unlocked()
    fun check() { if (!active()) throw SsyncError.Locked() }

    private fun Node.isTrashRoot() = parent_id == ROOT_ID && name == TRASH_NAME
    private fun ancestors(node: Node): List<Node> = vault.ancestors(node.id).also {
        if (node.isTrashRoot() || it.any { parent -> parent.isTrashRoot() }) throw SsyncError.NotFound()
    }

    fun node(id: String): Node {
        check()
        return vault.get_node(nodeId(id)).also { if (it.id != ROOT_ID) ancestors(it); check() }
    }

    private fun folder(id: String) = node(id).also { if (it.kind != NodeKind.Dir) throw SsyncError.NotFound() }
    fun file(id: String) = node(id).also { if (it.kind != NodeKind.File) throw SsyncError.NotFound() }
    private fun mutableNode(id: String) = node(id).also { if (it.id == ROOT_ID) throw SsyncError.NotFound() }

    fun children(id: String): List<Node> {
        val parent = folder(id).id
        return paged { offset -> vault.list_children(parent, SortKey.Name, false, offset, PAGE) }
            .filter { it.parent_id == parent && !it.isTrashRoot() }
    }

    fun search(query: String): List<Node> {
        check()
        if (query.isBlank()) return emptyList()
        return paged { offset -> vault.search(query, offset, PAGE) }.filter {
            it.id != ROOT_ID && try { ancestors(it); true } catch (_: SsyncError.NotFound) { false }
        }.also { check() }
    }

    private inline fun paged(page: (UInt) -> List<Node>): List<Node> = buildList {
        var offset = 0u
        do {
            check()
            val rows = page(offset)
            addAll(rows)
            offset += rows.size.toUInt()
        } while (rows.size.toUInt() == PAGE)
        check()
    }

    fun path(id: String): List<String> {
        check()
        val node = vault.get_node(nodeId(id))
        val path = if (node.id == ROOT_ID) listOf(ROOT_ID) else listOf(ROOT_ID) + ancestors(node).map(Node::id) + node.id
        check()
        return path
    }

    fun isChild(parent: String, child: String): Boolean = try {
        path(child).dropLast(1).contains(nodeId(parent))
    } catch (_: SsyncError.NotFound) { false }

    fun openReader(id: String): FileReader = admitReader(vault.open_file(file(id).id))

    private fun admitReader(reader: FileReader): FileReader {
        if (!active()) {
            reader.close()
            throw SsyncError.Locked()
        }
        return reader
    }

    fun openThumbnail(id: String): FileReader {
        val file = file(id)
        if (!file.has_thumb) throw SsyncError.NotFound()
        val bytes = vault.thumbnail(file.id)?.copyOf() ?: throw SsyncError.NotFound()
        return admitReader(object : FileReader {
            override fun size() = bytes.size.toULong()
            @Synchronized override fun read(offset: ULong, len: UInt): ByteArray {
                val start = offset.coerceAtMost(size()).toInt()
                return bytes.copyOfRange(start, minOf(size(), start.toULong() + len).toInt())
            }
            override fun read_next(len: UInt): ByteArray = throw UnsupportedOperationException()
            @Synchronized override fun close() = bytes.fill(0)
        })
    }

    fun create(parentId: String, mime: String, displayName: String): Node {
        val parent = folder(parentId).id
        val name = safeName(displayName, parent)
        val dot = name.lastIndexOf('.').takeIf { it > 0 && mime != Document.MIME_TYPE_DIR } ?: name.length
        val ext = name.substring(dot)
        for (i in 1..1000) {
            check()
            val suffix = if (i == 1) "" else " ($i)"
            var stem = name.substring(0, dot)
            var tail = ext
            while ((stem + suffix + tail).toByteArray().size > 255) {
                if (stem.isNotEmpty()) stem = stem.substring(0, stem.offsetByCodePoints(stem.length, -1))
                else tail = tail.substring(0, tail.offsetByCodePoints(tail.length, -1))
            }
            val candidate = stem + suffix + tail
            if (vault.lookupExactChildren(parent, candidate).isNotEmpty()) continue
            try {
                if (mime == Document.MIME_TYPE_DIR) return vault.createFolder(parent, candidate)
                val result = vault.uploadStream(parent, candidate, 0u, System.currentTimeMillis(), ConflictPolicy.Skip, EMPTY, mime = mime)
                if (result.status == "uploaded") return result.node
            } catch (e: SsyncError.Conflict) {
                if (vault.lookupExactChildren(parent, candidate).isEmpty()) throw e
            }
        }
        throw SsyncError.Conflict("No available name")
    }

    fun upload(target: Node, source: UploadByteSource, cancel: UploadCancel) {
        val current = file(target.id)
        if (current.parent_id != target.parent_id || current.name != target.name ||
            vault.lookupExactChildren(current.parent_id, current.name).singleOrNull()?.id != current.id) {
            throw SsyncError.Conflict("Write target changed")
        }
        val result = vault.uploadStream(current.parent_id, current.name, source.len(), System.currentTimeMillis(),
            ConflictPolicy.Overwrite, source, cancel = cancel, mime = current.mime)
        if (result.status != "overwritten" || result.node.id != current.id) throw SsyncError.Conflict("Write target changed")
    }

    fun rename(id: String, name: String): Node {
        val node = mutableNode(id)
        return vault.renameNode(node.id, safeName(name, node.parent_id))
    }

    fun move(id: String, sourceParent: String, targetParent: String): Node {
        val node = mutableNode(id)
        val target = folder(targetParent).id
        if (target == ROOT_ID && node.name == TRASH_NAME) throw SsyncError.InvalidArgument("Reserved document name")
        if (node.parent_id != nodeId(sourceParent) || !isChild(sourceParent, id) ||
            node.id == target || isChild(id, target)) throw SsyncError.NotFound()
        return vault.moveNodes(listOf(node.id), target).single()
    }

    fun trash(id: String): String {
        val node = mutableNode(id)
        if (vault.trashNodes(listOf(node.id)) != 1uL) throw SsyncError.NotFound()
        return node.parent_id
    }

    private fun safeName(raw: String, parent: String): String = normalizeName(raw)?.takeIf {
        it.toByteArray().size <= 255 && !(parent == ROOT_ID && it == TRASH_NAME)
    } ?: throw SsyncError.InvalidArgument("Invalid document name")

    companion object {
        private const val PAGE = 256u
        private val EMPTY = object : UploadByteSource {
            override fun len() = 0uL
            override fun read(offset: ULong, len: UInt) = ByteArray(0)
        }
    }
}

internal fun readSafRange(reader: FileReader, offset: Long, size: Int, data: ByteArray, active: () -> Boolean): Int {
    require(offset >= 0 && size in 0..data.size)
    if (!active()) throw SsyncError.Locked()
    if (size == 0) return 0
    val bytes = reader.read(offset.toULong(), size.toUInt())
    try {
        if (!active()) throw SsyncError.Locked()
        if (bytes.size > size) throw IOException("Invalid vault read length")
        bytes.copyInto(data)
        if (!active()) {
            data.fill(0, 0, bytes.size)
            throw SsyncError.Locked()
        }
        return bytes.size
    } finally {
        bytes.fill(0)
    }
}

internal class SafStreams {
    private val sessions = ConcurrentHashMap.newKeySet<Lease>()

    fun track(session: SafSession, release: () -> Unit): Lease = Lease(session, release).also {
        sessions.add(it)
        if (!it.active()) it.revoke()
    }

    fun revokeAll() = sessions.toList().forEach { it.revoke() }

    inner class Lease(private val session: SafSession, private val release: () -> Unit) {
        private val closed = AtomicBoolean(false)

        fun active() = !closed.get() && session.active()
        fun revoke() {
            if (closed.compareAndSet(false, true)) {
                sessions.remove(this)
                runCatching(release)
            }
        }
    }
}
