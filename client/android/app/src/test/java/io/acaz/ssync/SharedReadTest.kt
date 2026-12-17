package io.acaz.ssync

import kotlinx.coroutines.CancellationException
import org.junit.Assert.*
import org.junit.Test

class SharedReadTest {
    @Test fun wipesTemporaryPlaintextOnSuccessShortReadAndRevocation() {
        for (mode in listOf("complete", "short", "revoked")) {
            val bytes = if (mode == "short") byteArrayOf(7) else byteArrayOf(7, 8)
            var now = 0L
            val reader = object : FileReader {
                override fun size() = 2uL
                override fun read_next(len: UInt) = error("unexpected sequential read")
                override fun close() = Unit
                override fun read(offset: ULong, len: UInt): ByteArray {
                    if (mode == "revoked") now = 1L
                    return bytes
                }
            }
            val ticket = ShareTickets.Ticket("test", "application/octet-stream", 2, 1, reader) { now }
            val dest = ByteArray(2)
            when (mode) {
                "complete" -> {
                    assertEquals(2, ticket.read(0, 2, dest))
                    assertArrayEquals(byteArrayOf(7, 8), dest)
                }
                "short" -> assertThrows(SsyncError.Corrupt::class.java) { ticket.read(0, 2, dest) }
                else -> assertThrows(SsyncError.Locked::class.java) { ticket.read(0, 2, dest) }
            }
            if (mode != "complete") assertArrayEquals(ByteArray(2), dest)
            assertArrayEquals(ByteArray(bytes.size), bytes)
        }
    }

    @Test fun reportOnlyWhileTicketStillActive() {
        var failing = false
        val v = fake { if (failing && it == "read_file") SsyncError.Network("private text") else null }
        val node = v.child(ROOT_ID, "readme.txt")
        val messages = mutableListOf<Int>()
        val shares = ShareTickets(v, { 0L }, { messages += it }, {})
        val id = shares.issue(node); failing = true
        assertThrows(java.io.IOException::class.java) { shares.read(id, 0, 1, ByteArray(1)) }.also { assertNull(it.cause) }
        assertEquals(listOf(R.string.err_network), messages)
        shares.clear()
        assertThrows(java.io.IOException::class.java) { shares.read(id, 0, 1, ByteArray(1)) }
        assertEquals(1, messages.size)
    }
    @Test fun closeUnissuedReaderOnCancellation() {
        val base = fake(); val node = base.search("pdf", 0u, 1u).single(); var closes = 0
        val v = object : SsyncVault by base {
            override fun open_file(id: String): FileReader {
                val r = base.open_file(id)
                return object : FileReader by r { override fun close() { closes++; r.close() } }
            }
        }
        val shares = ShareTickets(v, { 0L }, {})
        var blocks = 0
        assertThrows(CancellationException::class.java) { shares.issue(node) { if (++blocks == 2) throw CancellationException() } }
        assertEquals(1, closes)
    }
    @Test fun heldProxySlotsSurviveTicketRevocationUntilRelease() {
        val base = fake(); val n = base.child(ROOT_ID, "readme.txt"); val shares = ShareTickets(base, { 0L }, {})
        val first = shares.issue(n); val held = List(ShareTickets.MAX_OPENS) { shares.acquire(first)!! }
        shares.clear(); val next = shares.issue(n)
        assertNull(shares.acquire(next)); held.first().close(); held.first().close()
        assertNotNull(shares.acquire(next)); assertNull(shares.acquire(next))
        held.drop(1).forEach { it.close() }
    }
}
