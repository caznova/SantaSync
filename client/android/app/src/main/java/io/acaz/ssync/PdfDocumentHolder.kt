package io.acaz.ssync

import android.content.Context
import android.graphics.pdf.PdfRenderer
import android.os.Handler
import android.os.ParcelFileDescriptor
import android.os.ProxyFileDescriptorCallback
import android.os.storage.StorageManager
import java.io.Closeable

/**
 * Read-window arithmetic for the proxy file, pure Kotlin so the JVM tests can pin the
 * edge cases: never negative, never past EOF, and a zero return at/after the end only.
 */
internal class ProxyCursor(val size: Long) {
    init {
        require(size >= 0L) { "negative size" }
    }

    /** How many bytes may be copied at [offset] into a buffer of [len] bytes; 0 at EOF. */
    fun available(offset: Long, len: Int): Int {
        if (len <= 0 || offset < 0L || offset >= size) return 0
        return minOf(len.toLong(), size - offset).toInt()
    }
}

/**
 * Serves a `FileReader` (RAM-backed, decrypted on demand) as a seekable file descriptor
 * via [StorageManager.openProxyFileDescriptor]. No plaintext temp file is ever written:
 * reads go straight from the vault's `FileReader.read(offset, len)` into the caller.
 */
internal class VaultProxyCallback(
    size: Long,
    private val fetch: (offset: Long, len: Int) -> ByteArray,
) : ProxyFileDescriptorCallback() {
    private val cursor = ProxyCursor(size)

    override fun onGetSize(): Long = cursor.size

    override fun onRead(offset: Long, size: Int, data: ByteArray): Int {
        val want = minOf(cursor.available(offset, size), data.size)
        if (want == 0) return 0
        val got = try { fetch(offset, want) } catch (_: Exception) {
            throw android.system.ErrnoException("read", android.system.OsConstants.EIO)
        }
        val n = minOf(want, got.size)
        System.arraycopy(got, 0, data, 0, n)
        got.fill(0)
        return n
    }

    override fun onWrite(offset: Long, size: Int, data: ByteArray): Int =
        throw android.system.ErrnoException("write", android.system.OsConstants.EBADF)

    override fun onFsync() = Unit

    override fun onRelease() = Unit
}

/**
 * A `PdfRenderer` over a RAM-backed proxy descriptor ([VaultProxyCallback]) for
 * `vault.open_file(id)`. Closeable: closing releases the renderer, the descriptor and
 * the underlying `FileReader`, and nothing decrypted survives on disk.
 */
class PdfDocumentHolder(
    context: Context,
    private val reader: FileReader,
) : Closeable {
    // Proxy reads block on vault I/O: serve them on a private thread, never the main looper.
    private val thread = android.os.HandlerThread("pdf-proxy").apply { start() }
    private val handler = Handler(thread.looper)
    private val callback = VaultProxyCallback(reader.size().toLong()) { offset, len ->
        reader.read(offset.toULong(), len.toUInt())
    }

    private val descriptor: ParcelFileDescriptor = context.getSystemService(StorageManager::class.java)
        .openProxyFileDescriptor(ParcelFileDescriptor.MODE_READ_ONLY, callback, handler)

    private var closed = false

    /** The wrapped renderer; pages must be closed before this holder is closed. */
    val renderer: PdfRenderer = try {
        PdfRenderer(descriptor)
    } catch (e: Exception) {
        runCatching { descriptor.close() }
        runCatching { reader.close() }
        thread.quitSafely()
        throw SsyncError.Io("Not a readable PDF: ${e.javaClass.simpleName}")
    }

    val pageCount: Int get() = renderer.pageCount

    fun openPage(index: Int): PdfRenderer.Page = renderer.openPage(index)

    override fun close() {
        if (closed) return
        closed = true
        try { renderer.close() } catch (_: Exception) { /* already released */ }
        try { descriptor.close() } catch (_: Exception) { /* already released */ }
        try { reader.close() } catch (_: Exception) { /* already released */ }
        thread.quitSafely()
    }
}
