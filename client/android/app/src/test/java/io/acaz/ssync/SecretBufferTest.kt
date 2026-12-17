@file:OptIn(ExperimentalUnsignedTypes::class)

package io.acaz.ssync

import org.junit.Assert.*
import org.junit.Test

class SecretBufferTest {
    /** In-memory stand-in for the `NativeSecret` FFI contract (`android/native`): words are
     *  little-endian, wiping retires the handle, and reads after wipe report [SsyncError.Locked]. */
    private class FakeSecret(initial: ByteArray = ByteArray(0)) : NativeSecretHandle {
        private var bytes: ByteArray? = initial.copyOf()
        var wipes = 0
            private set
        var failReads = false
        var failReadsAfter = Int.MAX_VALUE
        var failWipe = false
        private var reads = 0
        val pushed = ArrayList<Pair<ULong, UByte>>()

        override fun pushWord(word: ULong, byteCount: UByte) {
            val live = bytes ?: throw SsyncError.Locked()
            val n = byteCount.toInt()
            if (n !in 1..8 || live.size.toLong() + n > Int.MAX_VALUE) throw SsyncError.InvalidArgument("invalid secret append")
            bytes = live + ByteArray(n) { j -> ((word shr (8 * j)) and 0xFFuL).toByte() }
            pushed += word to byteCount
        }

        override fun byteLen(): UInt = (bytes ?: throw SsyncError.Locked()).size.toUInt()

        override fun readWord(offset: UInt): ULong {
            if (failReads || reads++ >= failReadsAfter) throw SsyncError.Io("fixture read failure")
            val live = bytes ?: throw SsyncError.Locked()
            val at = offset.toInt()
            if (at >= live.size) throw SsyncError.InvalidArgument("invalid secret offset")
            var word = 0uL
            for (j in 0 until minOf(8, live.size - at)) word = word or ((live[at + j].toULong() and 0xFFuL) shl (8 * j))
            return word
        }

        override fun wipe() {
            bytes = null
            wipes++
            if (failWipe) throw SsyncError.Io("fixture wipe failure")
        }
    }

    @Test fun scalarTransportRoundTripsDisposableBytes() {
        for (len in intArrayOf(0, 1, 7, 8, 9, 32, 43)) {
            val bytes = ByteArray(len) { (0xff - it).toByte() }
            val handle = FakeSecret()
            SecretBytes.copying(bytes).withNative(handle) { }
            assertEquals(1, handle.wipes)
            val wire = FakeSecret()
            handle.pushed.forEach { (word, count) -> wire.pushWord(word, count) }
            val back = SecretBytes.taking(wire)
            assertArrayEquals(bytes, back.copy())
            assertEquals(1, wire.wipes)
            back.wipe()
        }
    }

    @Test fun nativeWordHandoffWipesHandlesOnSuccessAndError() {
        for (size in intArrayOf(1, 7, 8, 9, 32)) {
            val bytes = ByteArray(size) { it.toByte() }
            val owner = SecretBytes.copying(bytes)
            var retained: FakeSecret? = null
            owner.withNative(FakeSecret()) { native ->
                retained = native
                val copy = SecretBytes.taking(native)
                assertArrayEquals(bytes, copy.copy())
                copy.wipe()
                assertThrows(SsyncError.Locked::class.java) { native.byteLen() }
            }
            assertThrows(SsyncError.Io::class.java) {
                owner.withNative(FakeSecret().also { retained = it }) { throw SsyncError.Io("handoff failed") }
            }
            assertThrows(SsyncError.Locked::class.java) { retained!!.byteLen() }
        }
    }

    @Test fun takingWipesTheSourceHandleOnSuccessAndError() {
        val source = FakeSecret(byteArrayOf(1, 2, 3))
        val owner = SecretBytes.taking(source)
        assertArrayEquals(byteArrayOf(1, 2, 3), owner.copy())
        assertEquals(1, source.wipes)
        owner.wipe()
        val failing = FakeSecret(byteArrayOf(7)).also { it.failReads = true }
        assertThrows(SsyncError.Io::class.java) { SecretBytes.taking(failing) }
        assertEquals(1, failing.wipes)
    }

    @Test fun wordCountsStayWithinTheScalarContract() {
        for (len in intArrayOf(1, 8, 9, 17, 64)) {
            val handle = FakeSecret()
            SecretBytes.copying(ByteArray(len) { it.toByte() }).withNative(handle) { }
            assertTrue(handle.pushed.all { it.second.toInt() in 1..8 })
            assertEquals(len, handle.pushed.sumOf { it.second.toInt() })
        }
        val empty = FakeSecret()
        SecretBytes.copying(ByteArray(0)).withNative(empty) { }
        assertTrue(empty.pushed.isEmpty())
    }

    @Test fun closeZeroesTheOwnedAllocation() {
        val backing = ByteArray(24) { it.toByte() }
        val owner = SecretBytes(backing)
        assertEquals(24, owner.count)
        owner.use { assertEquals("", it.displayString()?.take(0) ?: "!") }
        assertArrayEquals(ByteArray(24), backing)
        assertEquals(0, owner.count)
        assertNull(owner.displayString())
        assertThrows(SsyncError.Locked::class.java) { owner.copy() }
    }

    @Test fun consumingZeroesTheSourceCopy() {
        val expected = ByteArray(16) { (0xff - it).toByte() }
        val source = expected.copyOf()
        val owner = SecretBytes.consuming(source)
        assertArrayEquals(ByteArray(16), source)
        assertArrayEquals(expected, owner.copy())
        owner.wipe()
    }

    @Test fun sessionWordsAreLittleEndianQuadWords() {
        val bytes = ByteArray(32) { it.toByte() }
        val words = SecretBytes.copying(bytes).use { s -> s.withSessionWords { it.copyOf() } }
        assertEquals(4, words.size)
        for (w in 0 until 4) {
            var expected = 0uL
            for (j in 0 until 8) expected = expected or ((bytes[w * 8 + j].toULong() and 0xFFuL) shl (8 * j))
            assertEquals(expected, words[w])
        }
        for (bad in intArrayOf(0, 31, 33)) {
            assertThrows(SsyncError.InvalidArgument::class.java) {
                SecretBytes.copying(ByteArray(bad)).use { s -> s.withSessionWords { } }
            }
        }
        val wiped = SecretBytes.copying(ByteArray(32))
        wiped.wipe()
        assertThrows(SsyncError.Locked::class.java) { wiped.withSessionWords { } }
    }

    @Test fun displayStringMatchesUtf8UntilWiped() {
        val owner = SecretBytes.utf8("disposable-fixture-secret")
        assertEquals("disposable-fixture-secret", owner.displayString())
        owner.wipe()
        assertNull(owner.displayString())
    }

    // -- Regressions: Android parity with the former UniFFI string/byte transport --

    private fun reportingEncoderRejects(value: String): Boolean = try {
        Charsets.UTF_8.newEncoder().onMalformedInput(java.nio.charset.CodingErrorAction.REPORT)
            .encode(java.nio.CharBuffer.wrap(value))
        false
    } catch (_: java.nio.charset.CharacterCodingException) {
        true
    }

    @Test fun utf8RejectsMalformedUtf16LikeTheUniffiLowering() {
        for (bad in listOf("\uD800", "a\uDC00b", "fixture\uD83D", "\uDE00\uD83D", "x\uD83D\uD83Dy")) {
            assertTrue(reportingEncoderRejects(bad))
            assertThrows(java.nio.charset.MalformedInputException::class.java) { SecretBytes.utf8(bad) }
        }
        for (good in listOf("", "fixture", "\u00e9\u07ff\u0800\uffff", "\uD83D\uDE00 x \uDBFF\uDFFF", "\u0000\u007f\u0080")) {
            assertFalse(reportingEncoderRejects(good))
            SecretBytes.utf8(good).use { assertArrayEquals(good.toByteArray(Charsets.UTF_8), it.copy()) }
        }
    }

    @Test fun utf8KeepsSecretsBeyond64KiB() {
        val big = buildString { repeat(70_000) { append("a\u00e9\u20ac\uD83D\uDE00"[it % 5]) } }
        val expected = big.toByteArray(Charsets.UTF_8)
        assertTrue(expected.size > 65_536)
        SecretBytes.utf8(big).use { owner ->
            assertEquals(expected.size, owner.count)
            val handle = FakeSecret()
            owner.withNative(handle) { }
            val wire = FakeSecret()
            handle.pushed.forEach { (word, count) -> wire.pushWord(word, count) }
            SecretBytes.taking(wire).use { assertArrayEquals(expected, it.copy()) }
        }
    }

    @Test fun sessionKeyOfAnyOtherLengthReachesTheCoreForItsErrorPrecedence() {
        // Stand-in core: an unconfigured vault reports NotConfigured before any length check.
        for (len in intArrayOf(0, 1, 31, 33, 64)) {
            val key = ByteArray(len) { (it + 1).toByte() }
            var handle: FakeSecret? = null
            val err = assertThrows(SsyncError.NotConfigured::class.java) {
                SecretBytes.copying(key).use { k ->
                    k.withSessionKey(
                        handle = { FakeSecret().also { handle = it } },
                        words = { fail("words path for $len bytes") },
                        other = { s ->
                            val seen = ByteArray(s.byteLen().toInt())
                            for (i in seen.indices) seen[i] = (s.readWord(i.toUInt()) and 0xFFuL).toByte()
                            assertArrayEquals(key, seen)
                            throw SsyncError.NotConfigured()
                        },
                    )
                }
            }
            assertNotNull(err)
            assertEquals(1, handle!!.wipes)
        }
        var seen: ULongArray? = null
        SecretBytes.copying(ByteArray(32) { 1 }).use { k ->
            k.withSessionKey({ FakeSecret() }, { w -> seen = w; assertEquals(0x0101010101010101uL, w[3]) }, { fail("handle path") })
        }
        assertTrue(seen!!.all { it == 0uL })
    }

    @Test fun sessionWordsAreZeroedOnSuccessAndError() {
        var kept: ULongArray? = null
        SecretBytes.copying(ByteArray(32) { 0x5a }).use { k -> k.withSessionWords { kept = it } }
        assertTrue(kept!!.all { it == 0uL })
        kept = null
        assertThrows(SsyncError.Io::class.java) {
            SecretBytes.copying(ByteArray(32) { 0x5a }).use { k ->
                k.withSessionWords { kept = it; throw SsyncError.Io("fixture unlock failure") }
            }
        }
        assertTrue(kept!!.all { it == 0uL })
    }

    @Test fun takingZeroesAPartialDestinationOnEveryFailure() {
        val source = FakeSecret(ByteArray(20) { 0x77 }).also { it.failReadsAfter = 2 }
        var dest: ByteArray? = null
        assertThrows(SsyncError.Io::class.java) { SecretBytes.taking(source) { ByteArray(it).also { a -> dest = a } } }
        assertArrayEquals(ByteArray(20), dest)
        assertEquals(1, source.wipes)

        val wipeFails = FakeSecret(ByteArray(12) { 0x66 }).also { it.failWipe = true }
        dest = null
        assertThrows(SsyncError.Io::class.java) { SecretBytes.taking(wipeFails) { ByteArray(it).also { a -> dest = a } } }
        assertArrayEquals(ByteArray(12), dest)
        assertEquals(1, wipeFails.wipes)

        val both = FakeSecret(ByteArray(9) { 0x55 }).also { it.failReadsAfter = 1; it.failWipe = true }
        dest = null
        val err = assertThrows(SsyncError.Io::class.java) { SecretBytes.taking(both) { ByteArray(it).also { a -> dest = a } } }
        assertEquals("fixture read failure", err.message)
        assertEquals(1, err.suppressed.size)
        assertArrayEquals(ByteArray(9), dest)
    }

    private class ReleaseProbe(private val failWipe: Boolean) : ReleasingSecretHandle() {
        var wipes = 0
        var releases = 0
        override fun pushWord(word: ULong, byteCount: UByte) = Unit
        override fun byteLen(): UInt = 0u
        override fun readWord(offset: UInt): ULong = 0uL
        override fun wipeNative() {
            wipes++
            if (failWipe) throw IllegalStateException("fixture native wipe failure")
        }
        override fun release() { releases++ }
    }

    @Test fun releasingHandleClosesEvenWhenWipeFails() {
        val failing = ReleaseProbe(failWipe = true)
        assertThrows(IllegalStateException::class.java) { failing.wipe() }
        assertEquals(1, failing.wipes)
        assertEquals(1, failing.releases)
        failing.wipe()
        assertEquals(1, failing.releases)

        val ok = ReleaseProbe(failWipe = false)
        ok.wipe(); ok.wipe()
        assertEquals(1, ok.wipes)
        assertEquals(1, ok.releases)

        val owner = SecretBytes.copying(byteArrayOf(1))
        val handed = ReleaseProbe(failWipe = true)
        assertThrows(IllegalStateException::class.java) { owner.withNative(handed) { } }
        assertEquals(1, handed.releases)
        owner.wipe()
    }
}
