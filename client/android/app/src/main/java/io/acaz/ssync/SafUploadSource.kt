package io.acaz.ssync

import java.io.EOFException
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.io.RandomAccessFile
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

internal class SafUploadSource(directory: File) : UploadByteSource, AutoCloseable {
    private val file = File.createTempFile("saf-", null, directory).let { path ->
        try {
            RandomAccessFile(path, "rw").also {
                if (!path.delete()) {
                    it.close()
                    throw IOException("Could not unlink upload spool")
                }
            }
        } finally {
            if (path.exists()) path.delete()
        }
    }
    private val key = ByteArray(32).also(SecureRandom()::nextBytes)
    private var length = 0L
    private var received = false
    private var closed = false

    // ponytail: the vault requires a length and repeatable ranges; drop the encrypted spool when it accepts unknown-length streams.
    fun receive(input: InputStream, check: () -> Unit, reserveAvailable: () -> Boolean) {
        synchronized(this) {
            check(!received && !closed)
            received = true
        }
        val block = ByteArray(BLOCK)
        try {
            while (true) {
                var n = 0
                while (n < block.size) {
                    check()
                    val count = input.read(block, n, block.size - n)
                    if (count < 0) break
                    n += count
                }
                check()
                if (n == 0) return
                if (!reserveAvailable()) throw SsyncError.NoSpace()
                append(block, n)
                block.fill(0)
                if (n < block.size) return
            }
        } finally {
            block.fill(0)
        }
    }

    @Synchronized private fun append(block: ByteArray, n: Int) {
        if (closed) throw IOException("Upload spool is closed")
        val index = length / BLOCK
        file.seek(index * STRIDE)
        file.write(cipher(Cipher.ENCRYPT_MODE, index).doFinal(block, 0, n))
        length += n
    }

    @Synchronized override fun len() = length.toULong()

    @Synchronized override fun read(offset: ULong, len: UInt): ByteArray {
        if (closed) throw IOException("Upload spool is closed")
        if (offset > length.toULong()) throw EOFException()
        var pos = offset.toLong()
        val out = ByteArray(minOf(len.toLong(), length - pos).toInt())
        try {
            var written = 0
            while (written < out.size) {
                val index = pos / BLOCK
                val start = (pos % BLOCK).toInt()
                val encrypted = ByteArray(minOf(BLOCK.toLong(), length - index * BLOCK).toInt() + TAG)
                file.seek(index * STRIDE)
                file.readFully(encrypted)
                val block = cipher(Cipher.DECRYPT_MODE, index).doFinal(encrypted)
                try {
                    val n = minOf(out.size - written, block.size - start)
                    block.copyInto(out, written, start, start + n)
                    written += n
                    pos += n
                } finally {
                    block.fill(0)
                }
            }
            return out
        } catch (e: Exception) {
            out.fill(0)
            throw e
        }
    }

    private fun cipher(mode: Int, index: Long): Cipher = Cipher.getInstance("AES/GCM/NoPadding").apply {
        val nonce = java.nio.ByteBuffer.allocate(12).putLong(index).array()
        init(mode, SecretKeySpec(key, "AES"), GCMParameterSpec(TAG * 8, nonce))
    }

    @Synchronized override fun close() {
        if (!closed) {
            closed = true
            key.fill(0)
            file.close()
        }
    }

    companion object {
        private const val BLOCK = 256 * 1024
        private const val TAG = 16
        private const val STRIDE = BLOCK + TAG
    }
}
