package io.acaz.ssync

import android.content.ContentResolver
import android.database.Cursor
import android.net.Uri
import android.provider.DocumentsContract

/** The provider's own directory MIME (DocumentsContract.Document.MIME_TYPE_DIR); the walk classifies with it. */
internal const val SOURCE_MIME_TYPE_DIR = "vnd.android.document/directory"

/**
 * One child document exactly as a provider's child cursor reports it. Every field stays nullable:
 * the walk validates the row and fails on a malformed one instead of silently skipping it.
 */
internal data class ChildRow(
    val documentId: String?,
    val displayName: String?,
    val mime: String?,
    val size: ULong?,
    val lastModified: Long?,
)

/** A validated listing row: every field the traversal needs is present. */
internal data class SourceEntry(
    val documentId: String,
    val displayName: String,
    val mime: String,
    val isDirectory: Boolean,
    val size: ULong?,
    val lastModified: Long?,
)

/** One open child listing over a directory; on Android a projected DocumentsContract child cursor. */
internal interface ChildListing : AutoCloseable {
    /** The next row, or null when the directory is exhausted. Throws when the provider fails. */
    fun next(): ChildRow?
}

/**
 * Opens one listing per directory. null means the provider cannot authoritatively list the
 * document; the walk turns that into an error, never into an empty or shorter directory.
 */
internal interface ChildSource {
    fun listChildren(parentDocumentId: String): ChildListing?
}

/**
 * Bounded, cancellable traversal of one picked source folder, lazy to one row of lookahead.
 *
 * - One projected child listing per directory ([ChildSource.listChildren]) is streamed to
 *   exhaustion; the walk never paginates by offset, because providers are not required to honor
 *   `QUERY_ARG_OFFSET`/`QUERY_ARG_LIMIT` and silently drop or duplicate rows when they ignore them.
 * - At most one listing is open per depth level and each is closed the moment its directory is
 *   exhausted. [close] deterministically releases whatever is still open when the unenumerated
 *   tail is dropped, and the traversal is single-use from then on.
 * - [cancelled] is consulted before every row and directory; a provider failure (null listing,
 *   exception mid-listing, malformed row) surfaces as [SsyncError.Io] instead of a silently
 *   shorter directory.
 * - [bounds] cap directories, documents and nesting so an inconsistent or malicious provider
 *   cannot consume unbounded work or loop through a child id cycle. Tripping a bound fails the
 *   walk explicitly; nothing is dropped silently.
 *
 * Pure Kotlin over [ChildSource]; [SafChildSource] is the DocumentsContract adapter. Entries are
 * materialized through [describe] only as they are pulled (depth first, listing order).
 */
internal class SourceTreeWalk<T>(
    private val source: ChildSource,
    private val rootDocumentId: String,
    rootName: String?,
    private val bounds: Bounds = Bounds(),
    private val cancelled: () -> Boolean = { false },
    private val describe: (entry: SourceEntry, relativePath: String) -> T,
) : Sequence<T>, Iterator<T>, AutoCloseable {

    /** Work caps for one folder; raised only together with a measured ingestion target. */
    data class Bounds(
        val maxDirectories: Int = 100_000,
        val maxDocuments: Int = 1_000_000,
        val maxDepth: Int = 64,
    )

    private class Frame(val listing: ChildListing, val prefix: String)

    private val rootPrefix = rootName?.takeIf { it.isNotBlank() } ?: ""
    private val frames = ArrayDeque<Frame>()
    private var pending: T? = null
    private var started = false
    private var closed = false
    private var directories = 0
    private var documents = 0

    init {
        if (rootPrefix.contains('/')) throw SsyncError.Io("Source folder name is malformed")
    }

    /** Single use: every call returns this same traversal, which is consumed once. */
    override fun iterator(): Iterator<T> = this

    override fun hasNext(): Boolean {
        if (closed) throw IllegalStateException("source tree walk is closed")
        if (pending != null) return true
        pending = advance()
        return pending != null
    }

    override fun next(): T {
        if (!hasNext()) throw NoSuchElementException("source tree is exhausted")
        return pending.also { pending = null }!!
    }

    /** Releases every open listing; idempotent, and final: the walk is dead afterwards. */
    override fun close() {
        if (closed) return
        closed = true
        pending = null
        while (frames.isNotEmpty()) runCatching { popFrame() }
    }

    private fun advance(): T? {
        check(!closed) { "source tree walk is closed" }
        if (cancelled()) throw SsyncError.Cancelled()
        if (!started) {
            started = true
            open(rootDocumentId, rootPrefix)
        }
        while (true) {
            if (cancelled()) throw SsyncError.Cancelled()
            val frame = frames.lastOrNull() ?: return null
            val row = pull(frame.listing)
            if (row == null) {
                popFrame()
                continue
            }
            val entry = validate(row)
            val path = if (frame.prefix.isEmpty()) entry.displayName else frame.prefix + "/" + entry.displayName
            if (entry.isDirectory) {
                open(entry.documentId, path)
                continue
            }
            return describe(entry, path)
        }
    }

    private fun open(documentId: String, prefix: String) {
        if (frames.size >= bounds.maxDepth) {
            throw SsyncError.Io("Source folder nests deeper than ${bounds.maxDepth} levels")
        }
        if (++directories > bounds.maxDirectories) {
            throw SsyncError.Io("Source folder has more than ${bounds.maxDirectories} directories")
        }
        val listing = try {
            source.listChildren(documentId)
        } catch (e: SsyncError) {
            throw e
        } catch (e: Exception) {
            throw providerFailure(e)
        } ?: throw SsyncError.Io("Source folder cannot be listed")
        frames.addLast(Frame(listing, prefix))
    }

    private fun popFrame() {
        frames.removeLast().listing.close()
    }

    private fun pull(listing: ChildListing): ChildRow? = try {
        listing.next()
    } catch (e: SsyncError) {
        throw e
    } catch (e: Exception) {
        throw providerFailure(e)
    }

    private fun validate(row: ChildRow): SourceEntry {
        val id = row.documentId
        val name = row.displayName
        val mime = row.mime
        // A row that cannot be named, addressed or classified is refused, never skipped.
        if (id.isNullOrBlank() || name.isNullOrBlank() || name.contains('/') || mime == null) {
            throw SsyncError.Io("Source folder entry is malformed")
        }
        if (++documents > bounds.maxDocuments) {
            throw SsyncError.Io("Source folder holds more than ${bounds.maxDocuments} documents")
        }
        return SourceEntry(id, name, mime, mime == SOURCE_MIME_TYPE_DIR, row.size, row.lastModified?.takeIf { it > 0 })
    }

    private fun providerFailure(e: Exception) = SsyncError.Io("Source folder listing failed").apply { initCause(e) }
}

/**
 * The Android listing behind one picked tree: one projected DocumentsContract child cursor per
 * directory, answering document id, display name, MIME, size and last-modified in the same query.
 * Size and last-modified may legitimately be absent (null rows / missing columns) and the walk
 * falls back per entry; a provider that cannot answer the id/name/mime projection or fails to
 * open the cursor cannot authoritatively list, so it returns null and the walk fails closed.
 */
internal class SafChildSource(private val resolver: ContentResolver, private val tree: Uri) : ChildSource {
    override fun listChildren(parentDocumentId: String): ChildListing? {
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, parentDocumentId)
        return try {
            val cursor = resolver.query(children, PROJECTION, null, null, null) ?: return null
            val id = cursor.getColumnIndex(DocumentsContract.Document.COLUMN_DOCUMENT_ID)
            val name = cursor.getColumnIndex(DocumentsContract.Document.COLUMN_DISPLAY_NAME)
            val mime = cursor.getColumnIndex(DocumentsContract.Document.COLUMN_MIME_TYPE)
            if (id < 0 || name < 0 || mime < 0) {
                cursor.close()
                null
            } else {
                SafChildListing(
                    cursor, id, name, mime,
                    cursor.getColumnIndex(DocumentsContract.Document.COLUMN_SIZE),
                    cursor.getColumnIndex(DocumentsContract.Document.COLUMN_LAST_MODIFIED),
                )
            }
        } catch (_: Exception) {
            null
        }
    }

    private companion object {
        val PROJECTION = arrayOf(
            DocumentsContract.Document.COLUMN_DOCUMENT_ID,
            DocumentsContract.Document.COLUMN_DISPLAY_NAME,
            DocumentsContract.Document.COLUMN_MIME_TYPE,
            DocumentsContract.Document.COLUMN_SIZE,
            DocumentsContract.Document.COLUMN_LAST_MODIFIED,
        )
    }
}

internal class SafChildListing(
    private val cursor: Cursor,
    private val id: Int,
    private val name: Int,
    private val mime: Int,
    private val size: Int,
    private val modified: Int,
) : ChildListing {
    private var open = true

    override fun next(): ChildRow? {
        if (!cursor.moveToNext()) return null
        return ChildRow(
            documentId = if (!cursor.isNull(id)) cursor.getString(id) else null,
            displayName = if (!cursor.isNull(name)) cursor.getString(name) else null,
            mime = if (!cursor.isNull(mime)) cursor.getString(mime) else null,
            size = if (size >= 0 && !cursor.isNull(size)) cursor.getLong(size).takeIf { it >= 0 }?.toULong() else null,
            lastModified = if (modified >= 0 && !cursor.isNull(modified)) cursor.getLong(modified) else null,
        )
    }

    override fun close() {
        if (!open) return
        open = false
        cursor.close()
    }
}
