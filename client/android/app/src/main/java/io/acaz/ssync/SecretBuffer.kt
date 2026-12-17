@file:OptIn(ExperimentalUnsignedTypes::class)

package io.acaz.ssync

/**
 * Scalar-word transport contract of the native `NativeSecret` FFI object
 * (`android/native`, parity with `ios/native`): transfer up to eight bytes per
 * little-endian word and use the byte length for the tail. Wiping a handle
 * retires it for good: every later call reports [SsyncError.Locked].
 */
internal interface NativeSecretHandle {
    fun pushWord(word: ULong, byteCount: UByte)
    fun byteLen(): UInt
    fun readWord(offset: UInt): ULong
    fun wipe()
}

/**
 * Retires a native handle exactly once: wipes it, then releases it. The
 * release runs even when the wipe throws, so a failed wipe never strands the
 * native allocation (whose drop zeroes it).
 */
internal abstract class ReleasingSecretHandle : NativeSecretHandle {
    private var retired = false

    protected abstract fun wipeNative()
    protected abstract fun release()

    @Synchronized
    final override fun wipe() {
        // Idempotent: a handoff may wipe from both the taking and the owning scope.
        if (retired) return
        retired = true
        try {
            wipeNative()
        } finally {
            release()
        }
    }
}

/**
 * A single owned allocation of secret bytes (JVM mirror of the iOS
 * `SecretBytes`), zeroed on [wipe] and on the last release. Only the
 * synchronous transport boundary borrows a temporary copy. Zeroing is best
 * effort on the JVM: it erases this class's own allocation, not copies
 * retained by the caller or the runtime.
 */
internal class SecretBytes internal constructor(private var owned: ByteArray?) : AutoCloseable {
    private val lock = Any()

    companion object {
        fun copying(source: ByteArray): SecretBytes = SecretBytes(source.copyOf())

        /** Takes a fresh copy of [source], then zeroes [source] itself. */
        fun consuming(source: ByteArray): SecretBytes {
            val owner = copying(source)
            source.fill(0)
            return owner
        }

        /**
         * Strict UTF-8 into one exactly sized allocation. Like the UniFFI string
         * lowering it replaces, malformed UTF-16 (a lone surrogate) is rejected
         * with [java.nio.charset.MalformedInputException] rather than replaced.
         */
        fun utf8(value: String): SecretBytes {
            var size = 0L
            var i = 0
            while (i < value.length) {
                val c = value[i]
                size += when {
                    c.code < 0x80 -> 1
                    c.code < 0x800 -> 2
                    !c.isSurrogate() -> 3
                    c.isHighSurrogate() && i + 1 < value.length && value[i + 1].isLowSurrogate() -> { i++; 4 }
                    else -> throw java.nio.charset.MalformedInputException(1)
                }
                i++
            }
            if (size > Int.MAX_VALUE) throw SsyncError.InvalidArgument("secret too large")
            val out = ByteArray(size.toInt())
            var at = 0
            i = 0
            while (i < value.length) {
                var cp = value[i].code
                if (value[i].isHighSurrogate()) cp = Character.toCodePoint(value[i], value[++i])
                when {
                    cp < 0x80 -> out[at++] = cp.toByte()
                    cp < 0x800 -> {
                        out[at++] = (0xC0 or (cp shr 6)).toByte()
                        out[at++] = (0x80 or (cp and 0x3F)).toByte()
                    }
                    cp < 0x10000 -> {
                        out[at++] = (0xE0 or (cp shr 12)).toByte()
                        out[at++] = (0x80 or ((cp shr 6) and 0x3F)).toByte()
                        out[at++] = (0x80 or (cp and 0x3F)).toByte()
                    }
                    else -> {
                        out[at++] = (0xF0 or (cp shr 18)).toByte()
                        out[at++] = (0x80 or ((cp shr 12) and 0x3F)).toByte()
                        out[at++] = (0x80 or ((cp shr 6) and 0x3F)).toByte()
                        out[at++] = (0x80 or (cp and 0x3F)).toByte()
                    }
                }
                i++
            }
            return SecretBytes(out)
        }

        /**
         * Reads the words of [source]; wipes [source] on every path out, and
         * zeroes any partially filled destination if a read or the wipe fails.
         */
        fun taking(source: NativeSecretHandle, allocate: (Int) -> ByteArray = { ByteArray(it) }): SecretBytes {
            var out: ByteArray? = null
            try {
                val length = source.byteLen()
                if (length > Int.MAX_VALUE.toUInt()) throw SsyncError.InvalidArgument("secret too large")
                val n = length.toInt()
                val bytes = allocate(n).also { out = it }
                var i = 0
                while (i < n) {
                    val word = source.readWord(i.toUInt())
                    for (j in 0 until minOf(8, n - i)) {
                        bytes[i + j] = ((word shr (8 * j)) and 0xFFuL).toByte()
                    }
                    i += 8
                }
            } catch (t: Throwable) {
                out?.fill(0)
                try {
                    source.wipe()
                } catch (w: Throwable) {
                    t.addSuppressed(w)
                }
                throw t
            }
            val bytes = out!!
            try {
                source.wipe()
            } catch (t: Throwable) {
                bytes.fill(0)
                throw t
            }
            return SecretBytes(bytes)
        }
    }

    val count: Int
        get() = synchronized(lock) { owned?.size ?: 0 }

    fun wipe() {
        synchronized(lock) {
            owned?.fill(0)
            owned = null
        }
    }

    override fun close() = wipe()

    /** An owned copy for a caller that cannot take words; the caller owns its zeroing. */
    fun copy(): ByteArray = withOwned { it.copyOf() }

    /** The decoded value while live, or null once wiped. */
    fun displayString(): String? = synchronized(lock) { owned?.let { String(it, Charsets.UTF_8) } }

    /**
     * Runs [body] with the four little-endian words of a 32-byte session key,
     * zeroing the word array on every path out.
     */
    fun <T> withSessionWords(body: (ULongArray) -> T): T {
        val words = withOwned {
            if (it.size != 32) throw SsyncError.InvalidArgument("session key length")
            ULongArray(4) { w ->
                var word = 0uL
                for (j in 0 until 8) word = word or ((it[w * 8 + j].toULong() and 0xFFuL) shl (8 * j))
                word
            }
        }
        try {
            return body(words)
        } finally {
            words.fill(0uL)
        }
    }

    /**
     * Session-key transport: a 32-byte key crosses as four words; any other
     * length crosses whole through [handle], so the core (not this class)
     * reports the length error after its own NotConfigured/Locked precedence.
     */
    fun <H : NativeSecretHandle, T> withSessionKey(handle: () -> H, words: (ULongArray) -> T, other: (H) -> T): T =
        if (count == 32) withSessionWords(words) else withNative(handle(), other)

    /** Pushes the words into [handle], runs [body], and wipes [handle] on every path out. */
    fun <H : NativeSecretHandle, T> withNative(handle: H, body: (H) -> T): T {
        try {
            withOwned {
                var i = 0
                while (i < it.size) {
                    val count = minOf(8, it.size - i)
                    var word = 0uL
                    for (j in 0 until count) word = word or ((it[i + j].toULong() and 0xFFuL) shl (8 * j))
                    handle.pushWord(word, count.toUByte())
                    i += 8
                }
            }
            return body(handle)
        } finally {
            handle.wipe()
        }
    }

    private inline fun <T> withOwned(block: (ByteArray) -> T): T = synchronized(lock) {
        block(owned ?: throw SsyncError.Locked())
    }
}
