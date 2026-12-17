package io.acaz.ssync

import android.content.ContentResolver
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.system.Os
import android.system.OsConstants
import java.io.InputStream
import java.nio.ByteBuffer
import java.nio.channels.FileChannel

/**
 * Seekable, bounded byte access to one SAF document (CLIENT_API §3.1 `ByteSource`).
 *
 * - `read(offset, len)` is an absolute positional read: a regular file (every local provider)
 *   is served through a positioned `FileChannel`; a pipe-backed provider keeps one sequential
 *   stream, skips forward and reopens only on a backward seek. Nothing is ever read from byte 0
 *   for every chunk and no whole file is buffered.
 * - Lengths are `Long` end to end; `len` is capped at [MAX_READ] bytes per call, so a source of
 *   several GiB costs one bounded buffer per read and a `UInt`/`ULong` never narrows to `Int`.
 * - Closing releases the descriptor before the next job opens its source.
 */
internal class SafByteSource(
    private val input: PositionedInput,
    private val declaredLength: ULong,
    private val checkSnapshot: () -> Unit = {},
) : UploadByteSource, AutoCloseable {
    override fun len(): ULong {
        checkSnapshot()
        val size = input.size()
        return (if (size >= 0) size else declaredLength.toLong()).toULong()
    }

    override fun read(offset: ULong, len: UInt): ByteArray {
        if (offset > Long.MAX_VALUE.toULong()) return ByteArray(0)
        val pos = offset.toLong()
        val want = minOf(len.toLong(), MAX_READ.toLong(), (Long.MAX_VALUE - pos)).toInt()
        if (want == 0) return ByteArray(0)
        val buf = ByteArray(want)
        var got = 0
        while (got < want) {
            val n = input.readAt(pos + got, buf, got, want - got)
            if (n <= 0) break
            got += n
        }
        return if (got == want) buf else buf.copyOf(got)
    }

    override fun close() = input.close()

    companion object {
        /** One bounded chunk; leave room for the negotiated 16 MiB format. */
        const val MAX_READ = 16 * 1024 * 1024

        fun open(resolver: ContentResolver, uri: Uri, declaredLength: ULong, checkSnapshot: () -> Unit = {}): SafByteSource =
            SafByteSource(PositionedInputs.open(resolver, uri), declaredLength, checkSnapshot)
    }
}

/** One open source; the core consumes it serially. */
internal interface PositionedInput : AutoCloseable {
    fun size(): Long
    fun readAt(pos: Long, buf: ByteArray, off: Int, len: Int): Int
}

internal object PositionedInputs {
    fun open(resolver: ContentResolver, uri: Uri): PositionedInput {
        fun asset() = resolver.openAssetFileDescriptor(uri, "r") ?: throw SsyncError.Io(RELINK_REQUIRED)
        val fd = asset()
        try {
            val pfd = fd.parcelFileDescriptor
            val regular = try {
                val mode = Os.fstat(pfd.fileDescriptor).st_mode
                OsConstants.S_ISREG(mode) || OsConstants.S_ISBLK(mode)
            } catch (_: Exception) { false }
            val length = fd.declaredLength
            if (regular) {
                val channel = ParcelFileDescriptor.AutoCloseInputStream(pfd).channel
                return ChannelInput(channel, fd.startOffset, length)
            }
            return StreamInput(fd.createInputStream(), length) {
                val next = asset()
                try { next.createInputStream() }
                catch (e: Exception) { runCatching { next.close() }; throw e }
            }
        } catch (e: Exception) {
            runCatching { fd.close() }
            throw e
        }
    }

    /** Positioned reads within the provider's declared slice, not the backing file as a whole. */
    internal class ChannelInput(
        private val channel: FileChannel,
        private val start: Long = 0L,
        private val length: Long = -1L,
    ) : PositionedInput {
        override fun size(): Long {
            val available = (channel.size() - start).coerceAtLeast(0L)
            return if (length < 0) available else minOf(length, available)
        }

        override fun readAt(pos: Long, buf: ByteArray, off: Int, len: Int): Int {
            val remaining = size() - pos
            if (len == 0) return 0
            if (remaining <= 0) return -1
            return channel.read(ByteBuffer.wrap(buf, off, minOf(len.toLong(), remaining).toInt()), start + pos)
        }
        override fun close() = channel.close()
    }

    /**
     * Forward-only stream for pipe-backed providers. Offsets at or after the current position
     * skip ahead on the same stream; a backward offset reopens. The driver reads chunks in
     * increasing order, so a normal run opens exactly one stream.
     */
    internal class StreamInput(initial: InputStream, private val knownSize: Long, private val reopen: () -> InputStream) : PositionedInput {
        private var stream = initial
        private var closed = false
        private var position = 0L
        override fun size(): Long = knownSize
        override fun readAt(pos: Long, buf: ByteArray, off: Int, len: Int): Int {
            check(!closed)
            if (pos < position) {
                stream.close()
                stream = reopen()
                position = 0
            }
            val s = stream
            while (position < pos) {
                val skipped = s.skip(pos - position)
                if (skipped <= 0) {
                    val one = s.read()
                    if (one < 0) return -1
                    position++
                } else position += skipped
            }
            var got = 0
            while (got < len) {
                val n = s.read(buf, off + got, len - got)
                if (n < 0) break
                got += n
                position += n
            }
            return if (got == 0 && len > 0) -1 else got
        }
        override fun close() {
            if (!closed) {
                closed = true
                stream.close()
            }
        }
    }
}
