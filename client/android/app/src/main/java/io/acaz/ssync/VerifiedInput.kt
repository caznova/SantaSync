package io.acaz.ssync

import java.io.InputStream

/** One sequential native cursor. EOF (even for an empty file) must pass the core's digest check. */
internal class VerifiedInput(
    private val reader: FileReader,
    private val beforeRead: () -> Unit = {},
) : InputStream() {
    private var remaining = reader.size()
    private var block = ByteArray(0)
    private var pos = 0
    private var eof = false
    // Some platform codecs turn stream exceptions into a partial bitmap. Latch the failure.
    private var failure: Exception? = null

    private fun fill(): Boolean {
        failure?.let { throw it }
        if (pos < block.size) return true
        if (eof) return false
        try {
            beforeRead()
            val n = minOf(remaining, 256uL * 1024uL).toInt()
            block = reader.read_next(n.coerceAtLeast(1).toUInt())
            if (block.size != n) throw SsyncError.Corrupt("Incomplete file. Check the server copy.")
            pos = 0
            remaining -= n.toULong()
            eof = n == 0
            return !eof
        } catch (e: Exception) { failure = e; throw e }
    }

    override fun read(): Int = if (fill()) block[pos++].toInt() and 255 else -1
    override fun read(b: ByteArray, off: Int, len: Int): Int {
        if (len == 0) return 0
        if (!fill()) return -1
        val n = minOf(len, block.size - pos)
        block.copyInto(b, off, pos, pos + n); pos += n
        return n
    }
    fun finish() { while (fill()) pos = block.size }
}
