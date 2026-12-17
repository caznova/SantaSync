package io.acaz.ssync

import org.junit.Assert.*
import org.junit.Test
import java.io.EOFException

class RangeCursorTest {
    private val data = ByteArray(1000) { (it % 251).toByte() }
    private val calls = ArrayList<Pair<Long, Int>>()
    private val fetch = { off: Long, len: Int ->
        calls += off to len
        val end = minOf(data.size.toLong(), off + len).toInt()
        if (off >= data.size) ByteArray(0) else data.copyOfRange(off.toInt(), end)
    }

    private fun drain(c: RangeCursor, chunk: Int = 64): ByteArray {
        val out = java.io.ByteArrayOutputStream()
        val b = ByteArray(chunk)
        while (true) {
            val n = c.read(b, 0, b.size)
            if (n == RangeCursor.END) break
            out.write(b, 0, n)
        }
        return out.toByteArray()
    }

    @Test fun wholeFileInBlocks() {
        val c = RangeCursor(1000, 0, RangeCursor.UNSET, 300, fetch)
        assertEquals(1000L, c.remaining)
        assertArrayEquals(data, drain(c))
        assertEquals(listOf(0L to 300, 300L to 300, 600L to 300, 900L to 100), calls)
    }

    @Test fun seekFetchesOnlyWhatIsAskedFor() {
        val c = RangeCursor(1000, 640, RangeCursor.UNSET, 128, fetch)
        assertEquals(360L, c.remaining)
        val b = ByteArray(10)
        assertEquals(10, c.read(b, 0, 10))
        assertArrayEquals(data.copyOfRange(640, 650), b)
        assertEquals(listOf(640L to 128), calls)
        assertEquals(650L, c.position)
    }

    @Test fun boundedLengthStopsExactly() {
        val c = RangeCursor(1000, 100, 50, 4096, fetch)
        assertEquals(50L, c.remaining)
        assertArrayEquals(data.copyOfRange(100, 150), drain(c, 7))
        assertEquals(listOf(100L to 50), calls)
    }

    @Test fun lengthPastEndIsClamped() {
        val c = RangeCursor(1000, 900, 5000, 4096, fetch)
        assertEquals(100L, c.remaining)
        assertArrayEquals(data.copyOfRange(900, 1000), drain(c))
    }

    @Test fun positionAtEndYieldsNothing() {
        val c = RangeCursor(1000, 1000, RangeCursor.UNSET, 4096, fetch)
        assertEquals(0L, c.remaining)
        assertEquals(RangeCursor.END, c.read(ByteArray(8), 0, 8))
        assertTrue(calls.isEmpty())
    }

    @Test fun emptyFile() {
        val c = RangeCursor(0, 0, RangeCursor.UNSET, 4096, fetch)
        assertEquals(RangeCursor.END, c.read(ByteArray(8), 0, 8))
    }

    @Test fun zeroLengthReadReturnsZero() {
        val c = RangeCursor(1000, 0, RangeCursor.UNSET, 4096, fetch)
        assertEquals(0, c.read(ByteArray(8), 0, 0))
        assertTrue(calls.isEmpty())
    }

    @Test fun positionPastEndIsRejected() {
        assertThrows(IllegalArgumentException::class.java) { RangeCursor(1000, 1001, RangeCursor.UNSET, 64, fetch) }
        assertThrows(IllegalArgumentException::class.java) { RangeCursor(1000, -1, RangeCursor.UNSET, 64, fetch) }
    }

    @Test fun vaultReturningNothingBeforeEndIsAnError() {
        val c = RangeCursor(1000, 0, RangeCursor.UNSET, 64) { _, _ -> ByteArray(0) }
        assertThrows(EOFException::class.java) { c.read(ByteArray(8), 0, 8) }
    }

    @Test fun smallReadsDoNotRefetch() {
        val c = RangeCursor(1000, 0, RangeCursor.UNSET, 512, fetch)
        drain(c, 1)
        assertEquals(2, calls.size)
    }

    @Test fun overlongFetchResultIsTrimmed() {
        val c = RangeCursor(10, 0, RangeCursor.UNSET, 4) { _, _ -> ByteArray(100) { 7 } }
        assertEquals(10, drain(c, 3).size)
    }

    @Test fun readsFromFakeVaultMatchExactly() {
        val v = fake()
        val mp4 = v.child(v.child(ROOT_ID, "วิดีโอ").id, "motion.mp4")
        val c = RangeCursor(mp4.size.toLong(), 1000, RangeCursor.UNSET, 4096) { o, l -> v.read_file(mp4.id, o.toULong(), l.toUInt()) }
        val all = v.read_file(mp4.id, 0u, mp4.size.toInt().toUInt())
        assertArrayEquals(all.copyOfRange(1000, all.size), drain(c, 1000))
        assertEquals(LocalState.Full, v.get_node(mp4.id).local)
    }
}
