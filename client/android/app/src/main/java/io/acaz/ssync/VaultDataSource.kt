package io.acaz.ssync

import android.net.Uri
import androidx.media3.common.C
import androidx.media3.common.PlaybackException
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.BaseDataSource
import androidx.media3.datasource.DataSource
import androidx.media3.datasource.DataSourceException
import androidx.media3.datasource.DataSpec
import java.io.IOException

const val VAULT_SCHEME = "ssync"

// Media3 prints the exception chain to logcat. Never hand it native diagnostic strings.
internal class MediaReadFailure(val messageId: Int) : IOException("Vault read failed")

fun vaultUri(id: String): Uri = Uri.Builder().scheme(VAULT_SCHEME).authority(id).build()

/** Media3 data source that serves a vault file through `read_file(id, offset, len)`; seeks open at a new offset. */
@UnstableApi
class VaultDataSource(private val reader: () -> FileReader) : BaseDataSource(/* isNetwork = */ true) {
    private var uri: Uri? = null
    private var cursor: RangeCursor? = null
    private var opened = false

    override fun open(dataSpec: DataSpec): Long {
        val id = dataSpec.uri.authority ?: throw IOException("Missing node id")
        uri = dataSpec.uri
        transferInitializing(dataSpec)
        try {
            val snapshot = reader()
            val size = snapshot.size().toLong()
            if (dataSpec.position > size) {
                throw DataSourceException(PlaybackException.ERROR_CODE_IO_READ_POSITION_OUT_OF_RANGE)
            }
            val c = RangeCursor(size, dataSpec.position, dataSpec.length) { off, len ->
                try {
                    snapshot.read(off.toULong(), len.toUInt())
                } catch (e: SsyncError) {
                    throw MediaReadFailure(if (e is SsyncError.Network) R.string.offline_unavailable else e.messageId())
                }
            }
            cursor = c
            opened = true
            transferStarted(dataSpec)
            return c.remaining
        } catch (e: SsyncError) {
            throw MediaReadFailure(if (e is SsyncError.Network) R.string.offline_unavailable else e.messageId())
        }
    }

    override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
        val c = cursor ?: throw IOException("not open")
        val n = c.read(buffer, offset, length)
        if (n == RangeCursor.END) return C.RESULT_END_OF_INPUT
        if (n > 0) bytesTransferred(n)
        return n
    }

    override fun getUri(): Uri? = uri

    override fun close() {
        cursor = null
        uri = null
        if (opened) {
            opened = false
            transferEnded()
        }
    }

    class Factory(
        private val vault: SsyncVault,
        private val id: String,
        private val mimeType: String? = null,
    ) : DataSource.Factory, AutoCloseable {
        private var snapshot: FileReader? = null
        private var closed = false
        @Synchronized private fun get(): FileReader {
            if (closed) throw SsyncError.Cancelled()
            return snapshot ?: vault.open_file(id).also { snapshot = it }
        }
        internal fun version() = get().version
        fun mediaSource(): androidx.media3.exoplayer.source.ProgressiveMediaSource {
            val extractors = androidx.media3.extractor.DefaultExtractorsFactory()
                .setConstantBitrateSeekingEnabled(true)
            val item = androidx.media3.common.MediaItem.Builder()
                .setUri(vaultUri(id))
                .apply {
                    if (!mimeType.isNullOrBlank() && !mimeType.equals("application/octet-stream", ignoreCase = true)) {
                        setMimeType(mimeType)
                    }
                }
                .build()
            return androidx.media3.exoplayer.source.ProgressiveMediaSource.Factory(this, extractors)
                // The guarded reader already did all admission recovery. Never replay a
                // failed read behind the viewer's back (delay, not just retry count, is decisive).
                .setLoadErrorHandlingPolicy(object : androidx.media3.exoplayer.upstream.DefaultLoadErrorHandlingPolicy() {
                    override fun getRetryDelayMsFor(info: androidx.media3.exoplayer.upstream.LoadErrorHandlingPolicy.LoadErrorInfo) = C.TIME_UNSET
                })
                .createMediaSource(item)
        }
        override fun createDataSource(): DataSource = VaultDataSource(::get)
        @Synchronized override fun close() { closed = true; snapshot?.close(); snapshot = null }
    }
}
