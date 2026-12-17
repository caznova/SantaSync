package io.acaz.ssync

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.Handler
import android.os.HandlerThread
import android.os.ParcelFileDescriptor
import android.os.ProxyFileDescriptorCallback
import android.os.storage.StorageManager
import android.provider.OpenableColumns
import android.system.ErrnoException
import android.system.OsConstants
import java.io.FileNotFoundException

class VaultProvider : ContentProvider() {
    companion object {
        internal fun uri(context: Context, id: String): Uri = Uri.Builder().scheme("content")
            .authority(context.packageName + ".files").appendPath(id).build()
        fun intentFor(context: Context, node: Node, id: String, send: Boolean): Intent {
            val uri = uri(context, id)
            return (if (!send) Intent(Intent.ACTION_VIEW).setDataAndType(uri, mimeOf(node)) else
                Intent(Intent.ACTION_SEND).setType(mimeOf(node)).putExtra(Intent.EXTRA_STREAM, uri).apply {
                    clipData = android.content.ClipData.newRawUri(null, uri)
                }).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        fun mimeOf(node: Node) = node.mime.ifEmpty { "application/octet-stream" }
    }

    private val tickets get() = (context!!.applicationContext as VaultApp).tickets
    private val handler by lazy { Handler(HandlerThread("shared-file").apply { start() }.looper) }
    private fun lookup(uri: Uri) = uri.pathSegments.singleOrNull()?.let(tickets::lookup)
    override fun onCreate() = true
    override fun getType(uri: Uri): String? = lookup(uri)?.mime
    override fun query(uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?): Cursor? {
        val t = lookup(uri) ?: return null
        val cols = projection ?: arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
        return MatrixCursor(cols).apply { addRow(cols.map { when (it) {
            OpenableColumns.SIZE -> t.size; OpenableColumns.DISPLAY_NAME -> t.name; else -> null
        } }) }
    }
    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        val id = uri.pathSegments.singleOrNull() ?: throw FileNotFoundException("Share unavailable")
        if (mode != "r") throw FileNotFoundException("Share unavailable")
        val slot = tickets.acquire(id) ?: throw FileNotFoundException("Share unavailable")
        return try { context!!.getSystemService(StorageManager::class.java).openProxyFileDescriptor(
            ParcelFileDescriptor.MODE_READ_ONLY, object : ProxyFileDescriptorCallback() {
                private fun item() = lookup(uri) ?: throw ErrnoException("share expired", OsConstants.EACCES)
                override fun onGetSize() = item().size
                override fun onRead(offset: Long, size: Int, data: ByteArray): Int {
                    return try { tickets.read(id, offset, size, data) } catch (_: Exception) {
                        throw ErrnoException("share read", OsConstants.EIO)
                    }
                }
                override fun onRelease() = slot.close()
            }, handler) } catch (e: Throwable) { slot.close(); throw e }
    }
    override fun insert(uri: Uri, values: ContentValues?): Uri? = throw UnsupportedOperationException("read only")
    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = throw UnsupportedOperationException("read only")
    override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int = throw UnsupportedOperationException("read only")
}
