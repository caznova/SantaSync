package io.acaz.ssync

/**
 * Range arithmetic of the video data source, free of Android so that it can be tested on the JVM.
 *
 * A cursor serves bytes `[position, position + length)` of a file of [size] bytes. Reads are fetched from the vault
 * in blocks of at most [block] bytes (fetch(offset, len) may return fewer bytes only at end of file), and only the
 * blocks the player actually asks for are fetched: a seek opens a new cursor at the new position.
 */
class RangeCursor(
    val size: Long,
    position: Long,
    length: Long,
    private val block: Int = DEFAULT_BLOCK,
    private val fetch: (offset: Long, len: Int) -> ByteArray,
) {
    companion object {
        const val DEFAULT_BLOCK = 512 * 1024
        const val UNSET = -1L
        const val END = -1
    }

    init {
        require(position in 0..size) { "position out of range" }
        require(length == UNSET || length >= 0) { "bad length" }
    }

    /** Bytes still to deliver. */
    var remaining: Long = if (length == UNSET) size - position else minOf(length, size - position)
        private set
    var position: Long = position
        private set

    private var buf = ByteArray(0)
    private var bufPos = 0

    /** Fills [out] from [off]; returns the byte count, 0 only when [len] is 0, or [END] at the end of the range. */
    fun read(out: ByteArray, off: Int, len: Int): Int {
        if (len == 0) return 0
        if (remaining == 0L) return END
        if (bufPos >= buf.size) {
            val want = minOf(block.toLong(), remaining).toInt()
            val got = fetch(position, want)
            if (got.isEmpty()) throw java.io.EOFException("vault returned no bytes at $position of $size")
            buf = if (got.size > want) got.copyOf(want) else got
            bufPos = 0
        }
        val n = minOf(len.toLong(), (buf.size - bufPos).toLong(), remaining).toInt()
        System.arraycopy(buf, bufPos, out, off, n)
        bufPos += n
        position += n
        remaining -= n
        return n
    }
}
