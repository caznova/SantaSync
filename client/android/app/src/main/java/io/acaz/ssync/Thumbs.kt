package io.acaz.ssync

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.ImageDecoder
import android.media.MediaDataSource
import android.media.MediaMetadataRetriever
import android.os.Build
import java.nio.ByteBuffer
import coil3.ImageLoader
import coil3.asImage
import coil3.decode.DataSource
import coil3.decode.ImageSource
import coil3.fetch.FetchResult
import coil3.fetch.Fetcher
import coil3.fetch.ImageFetchResult
import coil3.fetch.SourceFetchResult
import coil3.key.Keyer
import coil3.request.Options
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext
import okio.Buffer
import okio.FileSystem
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit

private val fullDecoder = Semaphore(1)
private val videoPosterDecoder = Semaphore(2)

/** Maximum encrypted image payload streamed into RAM for in-app full-screen gallery decode (128 MiB). */
private const val GALLERY_ENCODED_LIMIT = 128L * 1024L * 1024L

/** Maximum output bitmap side (4096 px) so 48MP+ HEIC/JPEG camera photos decode smoothly without OOM. */
private const val MAX_DECODE_SIDE = 4096

/** Maximum on-the-fly video poster side (480 px) decoded in memory for unthumbed vault videos. */
private const val MAX_VIDEO_POSTER_SIDE = 480

/** Maximum on-the-fly fallback thumbnail side (320 px) & encoded limit (32 MiB) for unthumbed vault images. */
private const val MAX_FALLBACK_THUMB_SIDE = 320
private const val FALLBACK_IMAGE_ENCODED_LIMIT = 32L * 1024L * 1024L

internal fun zeroByteBuffer(buffer: ByteBuffer?) {
    if (buffer == null) return
    buffer.clear()
    val zeros = ByteArray(minOf(buffer.remaining(), 8192))
    while (buffer.hasRemaining()) {
        val chunk = minOf(buffer.remaining(), zeros.size)
        buffer.put(zeros, 0, chunk)
    }
    buffer.clear()
}

data class VaultImage(
    val id: String,
    val full: Boolean = false,
    val focused: Boolean = false,
    val isVideo: Boolean = false,
    val isImage: Boolean = false,
)

internal data class WindowImage(val vault: SsyncVault, val image: VaultImage)

internal class VaultImageKeyer : Keyer<WindowImage> {
    override fun key(data: WindowImage, options: Options) =
        "ssync:${data.image.id}:${data.image.full}:${data.image.focused}:${data.image.isVideo}:${data.image.isImage}"
}

class VaultImageFetcher(private val vault: SsyncVault, private val data: VaultImage) : Fetcher {
    override suspend fun fetch(): FetchResult? = withContext(Dispatchers.IO) {
        if (!data.full) {
            fun source(bytes: ByteArray) = ImageSource(Buffer().write(bytes), FileSystem.SYSTEM)
            val source = if (data.focused) {
                FocusedThumbnailStore.consumeFocused(vault, data.id, ::source)
            } else {
                vault.thumbnail(data.id)?.let { bytes ->
                    try { source(bytes) } finally { bytes.fill(0) }
                }
            }
            if (source != null) {
                return@withContext SourceFetchResult(source, "image/*", DataSource.DISK)
            }
            if (data.isVideo) {
                return@withContext fetchInMemoryVideoPoster()
            }
            if (data.isImage) {
                return@withContext fetchInMemoryImageThumb()
            }
            return@withContext null
        }
        fullDecoder.withPermit { vault.open_file(data.id).use { reader ->
            val size = reader.size()
            if (size == 0uL || size > GALLERY_ENCODED_LIMIT.toULong()) throw PreviewOnly()
            val bytes = ByteArray(size.toInt())
            var sampled = false
            try {
                val input = VerifiedInput(reader) { ensureActive() }
                java.io.DataInputStream(input).readFully(bytes)
                input.finish()
                var direct: ByteBuffer? = null
                val bitmap: Bitmap = try {
                    val source = if (Build.VERSION.SDK_INT >= 31) {
                        ImageDecoder.createSource(bytes)
                    } else {
                        ByteBuffer.allocateDirect(bytes.size).also { buf ->
                            direct = buf
                            buf.put(bytes)
                            buf.flip()
                        }.let(ImageDecoder::createSource)
                    }
                    ImageDecoder.decodeBitmap(source) { decoder, info, _ ->
                        val w = info.size.width
                        val h = info.size.height
                        if (w <= 0 || h <= 0) throw PreviewOnly()
                        val maxSide = maxOf(w, h)
                        if (maxSide > MAX_DECODE_SIDE) {
                            val targetW = ((w.toLong() * MAX_DECODE_SIDE) / maxSide).toInt().coerceAtLeast(1)
                            val targetH = ((h.toLong() * MAX_DECODE_SIDE) / maxSide).toInt().coerceAtLeast(1)
                            decoder.setTargetSize(targetW, targetH)
                            sampled = true
                        }
                        // Suppress auxiliary HDR gainmap extraction and tolerate trailing Motion Photo / XMP bytes.
                        decoder.memorySizePolicy = ImageDecoder.MEMORY_POLICY_LOW_RAM
                        decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
                        decoder.setOnPartialImageListener { true }
                    }
                } catch (e: Throwable) {
                    if (e is kotlinx.coroutines.CancellationException) throw e
                    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
                    BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
                    if (bounds.outWidth <= 0 || bounds.outHeight <= 0) throw PreviewOnly()
                    var sample = 1
                    while (maxOf(bounds.outWidth / sample, bounds.outHeight / sample) > MAX_DECODE_SIDE) {
                        sample *= 2
                    }
                    if (sample > 1) sampled = true
                    val decodeOpts = BitmapFactory.Options().apply {
                        inSampleSize = sample
                        inPreferredConfig = Bitmap.Config.ARGB_8888
                    }
                    BitmapFactory.decodeByteArray(bytes, 0, bytes.size, decodeOpts) ?: throw PreviewOnly()
                } finally {
                    zeroByteBuffer(direct)
                }
                ImageFetchResult(bitmap.asImage(), isSampled = sampled, dataSource = DataSource.DISK)
            } finally { bytes.fill(0) }
        } }
    }

    /**
     * Decodes a bounded `<= 320px` thumbnail in memory for existing vault `.jpg`/raster photos that
     * lack a pre-sealed thumbnail blob, with zero temporary files on disk.
     */
    private suspend fun fetchInMemoryImageThumb(): FetchResult? = videoPosterDecoder.withPermit {
        val callCtx = kotlin.coroutines.coroutineContext
        callCtx.ensureActive()
        vault.open_file(data.id).use { reader ->
            val size = reader.size()
            if (size == 0uL || size > FALLBACK_IMAGE_ENCODED_LIMIT.toULong()) return@use null
            val bytes = ByteArray(size.toInt())
            try {
                val input = VerifiedInput(reader) { callCtx.ensureActive() }
                java.io.DataInputStream(input).readFully(bytes)
                input.finish()
                var direct: ByteBuffer? = null
                val bitmap: Bitmap = try {
                    val source = if (Build.VERSION.SDK_INT >= 31) {
                        ImageDecoder.createSource(bytes)
                    } else {
                        ByteBuffer.allocateDirect(bytes.size).also { buf ->
                            direct = buf
                            buf.put(bytes)
                            buf.flip()
                        }.let(ImageDecoder::createSource)
                    }
                    ImageDecoder.decodeBitmap(source) { decoder, info, _ ->
                        val w = info.size.width
                        val h = info.size.height
                        if (w <= 0 || h <= 0) throw PreviewOnly()
                        val maxSide = maxOf(w, h)
                        if (maxSide > MAX_FALLBACK_THUMB_SIDE) {
                            val targetW = ((w.toLong() * MAX_FALLBACK_THUMB_SIDE) / maxSide).toInt().coerceAtLeast(1)
                            val targetH = ((h.toLong() * MAX_FALLBACK_THUMB_SIDE) / maxSide).toInt().coerceAtLeast(1)
                            decoder.setTargetSize(targetW, targetH)
                        }
                        decoder.memorySizePolicy = ImageDecoder.MEMORY_POLICY_LOW_RAM
                        decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
                        decoder.setOnPartialImageListener { true }
                    }
                } catch (e: Throwable) {
                    if (e is kotlinx.coroutines.CancellationException) throw e
                    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
                    BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
                    if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return@use null
                    var sample = 1
                    while (maxOf(bounds.outWidth / sample, bounds.outHeight / sample) > MAX_FALLBACK_THUMB_SIDE) {
                        sample *= 2
                    }
                    BitmapFactory.decodeByteArray(
                        bytes,
                        0,
                        bytes.size,
                        BitmapFactory.Options().apply {
                            inSampleSize = sample
                            inPreferredConfig = Bitmap.Config.ARGB_8888
                        },
                    ) ?: return@use null
                } finally {
                    zeroByteBuffer(direct)
                }
                ImageFetchResult(bitmap.asImage(), isSampled = true, dataSource = DataSource.DISK)
            } catch (e: Throwable) {
                if (e is kotlinx.coroutines.CancellationException) throw e
                null
            } finally {
                bytes.fill(0)
            }
        }
    }

    /**
     * Extracts a scaled first-frame poster for existing vault `.mp4` / `.mov` videos that lack a
     * pre-sealed thumbnail blob, streaming ranged chunks straight into `MediaMetadataRetriever` via
     * an in-memory `MediaDataSource` with zero temporary files on disk.
     */
    private suspend fun fetchInMemoryVideoPoster(): FetchResult? = videoPosterDecoder.withPermit {
        kotlin.coroutines.coroutineContext.ensureActive()
        vault.open_file(data.id).use { reader ->
            val totalSize = reader.size().toLong()
            if (totalSize <= 0L) return@use null
            val callCtx = kotlin.coroutines.coroutineContext
            val mediaSource = object : MediaDataSource() {
                override fun getSize(): Long = totalSize
                override fun readAt(position: Long, buffer: ByteArray, offset: Int, size: Int): Int {
                    callCtx.ensureActive()
                    if (size == 0) return 0
                    if (position < 0L || position >= totalSize) return -1
                    val toRead = minOf(size.toLong(), totalSize - position).toInt()
                    val chunk = reader.read(position.toULong(), toRead.toUInt())
                    if (chunk.isEmpty()) return -1
                    val copied = minOf(chunk.size, size)
                    System.arraycopy(chunk, 0, buffer, offset, copied)
                    chunk.fill(0)
                    return copied
                }
                override fun close() {}
            }
            val retriever = MediaMetadataRetriever()
            val bitmap = try {
                retriever.setDataSource(mediaSource)
                retriever.getScaledFrameAtTime(
                    0L,
                    MediaMetadataRetriever.OPTION_CLOSEST_SYNC,
                    MAX_VIDEO_POSTER_SIDE,
                    MAX_VIDEO_POSTER_SIDE,
                ) ?: retriever.getFrameAtTime(0L, MediaMetadataRetriever.OPTION_CLOSEST_SYNC)
            } catch (e: Throwable) {
                if (e is kotlinx.coroutines.CancellationException) throw e
                null
            } finally {
                runCatching { retriever.release() }
            } ?: return@use null
            ImageFetchResult(bitmap.asImage(), isSampled = true, dataSource = DataSource.DISK)
        }
    }

    internal class Factory : Fetcher.Factory<WindowImage> {
        override fun create(data: WindowImage, options: Options, imageLoader: ImageLoader): Fetcher = VaultImageFetcher(data.vault, data.image)
    }
}
