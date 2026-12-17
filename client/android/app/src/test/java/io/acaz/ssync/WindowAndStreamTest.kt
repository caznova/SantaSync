package io.acaz.ssync

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test
import java.io.File

class WindowAndStreamTest {
    @Test fun halfMillionBothDirectionsAndImmediateViewer() = runTest {
        val d = StandardTestDispatcher(testScheduler); val scope = CoroutineScope(d)
        val base = fake(); val template = base.child(base.child(ROOT_ID, "ภาพถ่าย").id, "TOP_0001.jpg")
        val count = 500_000
        fun row(i: Int) = template.copy(id = i.toString(), name = "p$i.jpg", display_name = "p$i.jpg")
        fun page(offset: UInt, limit: UInt): List<Node> {
            assertTrue(limit.toInt() <= PAGE_SIZE + 32)
            return (offset.toInt() until minOf(count, offset.toInt() + limit.toInt())).map(::row)
        }
        val vault = object : SsyncVault by base {
            override fun get_node(id: String) = row(id.toInt())
            override fun child_count(parent_id: String) = count.toULong()
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt) = page(offset, limit)
            override fun search(query: String, offset: UInt, limit: UInt) = page(offset, limit)
        }
        val browser = BrowserViewModel(vault, ROOT_ID, d, scope); browser.load()
        val search = SearchViewModel(vault, d, scope); search.setQuery("p")
        suspend fun see(i: Int) {
            browser.around(i); search.around(i)
            with(browser.ui.value) { assertEquals(i.toString(), items[i - offset].id); assertTrue(items.size <= PAGE_SIZE + 32) }
            with(search.ui.value) { assertEquals(i.toString(), results[i - offset].id); assertTrue(results.size <= 3 * PAGE_SIZE) }
        }
        for (i in 0 until count step PAGE_SIZE) see(i)
        see(count - 1)
        for (i in count - 1 downTo 0 step PAGE_SIZE) see(i)
        see(0)
        for (i in listOf(0, count / 2, count - 1)) {
            val m = ViewerViewModel(vault, i.toString(), SortKey.Name, false, d, scope)
            m.load(i); val ui = m.ui.value
            assertEquals(i.toString(), ui.items[ui.start].id); assertTrue(ui.items.size <= PAGE_SIZE)
            assertTrue(ui.items.any { it.id == (if (i == 0) 1 else i - 1).toString() })
        }
    }

    @Test fun decoderThatStopsAtImageEndCannotHideBadTail() {
        val block = 256 * 1024
        val reader = object : FileReader {
            override fun size() = (2 * block).toULong()
            var reads = 0
            override fun read_next(len: UInt): ByteArray { if (++reads == 2) throw SsyncError.Corrupt("digest"); return ByteArray(block) }
            override fun read(offset: ULong, len: UInt): ByteArray = error("not sequential")
            override fun close() = Unit
        }
        val input = VerifiedInput(reader); assertEquals(0, input.read())
        assertThrows(SsyncError.Corrupt::class.java, input::finish)
        assertThrows(SsyncError.Corrupt::class.java, input::finish)
    }

    @Test fun shareSnapshotReopensAndExpiresWithoutRetargeting() {
        val dir = tmp()
        val base = FakeVault(tmp(), dir).apply { configure("http://x", FakeVault.SERVER_TOKEN, "test"); unlock_with_password(FakeVault.PASSWORD) }
        val node = base.child(ROOT_ID, "readme.txt"); var version = 3
        val bytes = 512 * 1024 + 7
        var closed = 0
        val vault = object : SsyncVault by base {
            override fun open_file(id: String): FileReader {
                val pinned = version.toByte(); var remaining = bytes
                return object : FileReader {
                    override fun size() = bytes.toULong()
                    override fun read_next(len: UInt) = ByteArray(minOf(remaining, len.toInt())) { pinned }.also { remaining -= it.size }
                    override fun read(offset: ULong, len: UInt): ByteArray {
                        assertEquals("issued before complete verified pass", 0, remaining)
                        return ByteArray(minOf(len.toLong(), bytes - offset.toLong()).toInt()) { pinned }
                    }
                    override fun close() { closed++ }
                }
            }
        }
        var time = 0L; val revoked = mutableSetOf<String>()
        val shares = ShareTickets(vault, { time }, { revoked += it })
        val first = shares.issue(node); version = 8; val second = shares.issue(node)
        assertNotEquals(first, second); assertNotEquals(node.id, first); assertNull(shares.lookup(node.id))
        val buf = ByteArray(9)
        for ((id, expected) in listOf(first to 3, second to 8, first to 3)) {
            val snapshot = shares.lookup(id)!!
            assertEquals(7, snapshot.read((bytes - 7).toLong(), buf.size, buf)); assertEquals(expected.toByte(), buf[6])
        }
        assertTrue(dir.listFiles()!!.isEmpty()); time += ShareTickets.TTL
        assertNull(shares.lookup(first)); assertTrue(first in revoked)
        shares.clear(); assertNull(shares.lookup(second)); assertTrue(second in revoked)
        assertEquals(2, closed)
    }
}
