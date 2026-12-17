package io.acaz.ssync

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.assertThrows
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.security.MessageDigest

class DurableExportStoreTest {
    @get:Rule
    val tmp = TemporaryFolder()

    private fun sessionKey(byte: Byte = 0x42): ByteArray = ByteArray(32) { byte }

    @Test
    fun `persists export records and published node digests across lock and unlock`() {
        val dir = tmp.newFolder("export-staging")
        val store = DurableExportStore(dir)
        val key = sessionKey()
        store.unlock(key)

        val record = DurableExportStore.ExportRecord(
            jobId = "exp-1",
            isTree = true,
            destUri = "content://com.android.externalstorage.documents/tree/primary%3ADocs",
            nodes = listOf(
                DurableExportStore.NodeRef("n1", "a.txt", "text/plain", isDir = false, size = 10L),
                DurableExportStore.NodeRef("n2", "b.txt", "text/plain", isDir = false, size = 20L),
            ),
            totalBytes = 30L,
            grantPersisted = true,
        )
        store.put(record)
        val digest = MessageDigest.getInstance("SHA-256").digest("hello".toByteArray())
        val pub = DurableExportStore.PublishedNode("content://example/a.txt", 5L, digest)
        store.markNodePublished("exp-1", "n1", pub)
        store.lock()
        assertFalse(store.unlocked)

        // Simulate process death & reopen with a fresh store instance.
        val reopened = DurableExportStore(dir)
        reopened.unlock(key)
        assertTrue(reopened.unlocked)
        val loaded = reopened.get("exp-1")!!
        assertEquals("exp-1", loaded.jobId)
        assertEquals(pub, loaded.publishedNodes["n1"])
        assertEquals(2, loaded.nodes.size)
        assertTrue(loaded.grantPersisted)

        // Legacy staging directory must never exist.
        assertFalse(dir.resolve("stage").exists())
    }

    @Test
    fun `locked remove throws and does not orphan durable record`() {
        val dir = tmp.newFolder("export-locked-remove")
        val store = DurableExportStore(dir)
        val key = sessionKey()
        store.unlock(key)
        store.put(
            DurableExportStore.ExportRecord(
                jobId = "exp-lock",
                isTree = false,
                destUri = "content://example/file",
                nodes = listOf(DurableExportStore.NodeRef("n1", "f.bin", "application/octet-stream", false, 32L)),
            )
        )
        store.lock()

        var threw = false
        try {
            store.remove("exp-lock")
        } catch (_: SsyncError.Locked) {
            threw = true
        }
        assertTrue(threw)

        val reopened = DurableExportStore(dir)
        reopened.unlock(key)
        assertEquals("exp-lock", reopened.get("exp-lock")?.jobId)
    }

    @Test
    fun `relink updates destination uri and clearNodePublished forces re-export`() {
        val dir = tmp.newFolder("export-relink")
        val store = DurableExportStore(dir)
        val key = sessionKey()
        store.unlock(key)
        store.put(
            DurableExportStore.ExportRecord(
                jobId = "exp-relink",
                isTree = false,
                destUri = "content://old/uri",
                nodes = listOf(DurableExportStore.NodeRef("n1", "f.bin", "application/octet-stream", false, 10L)),
                grantPersisted = false,
            )
        )
        val pub = DurableExportStore.PublishedNode("content://old/uri", 10L, ByteArray(32) { 1 })
        store.markNodePublished("exp-relink", "n1", pub)
        store.clearNodePublished("exp-relink", "n1")
        store.updateDestUri("exp-relink", "content://new/uri", grantPersisted = true)

        val reopened = DurableExportStore(dir)
        reopened.unlock(key)
        val loaded = reopened.get("exp-relink")!!
        assertEquals("content://new/uri", loaded.destUri)
        assertTrue(loaded.grantPersisted)
        assertTrue(loaded.publishedNodes.isEmpty())
    }

    @Test
    fun `wipe on forget removes all records and generation files`() {
        val dir = tmp.newFolder("export-staging-forget")
        val store = DurableExportStore(dir)
        store.unlock(sessionKey())
        store.put(
            DurableExportStore.ExportRecord(
                jobId = "exp-forget",
                isTree = false,
                destUri = "content://example/secret",
                nodes = listOf(DurableExportStore.NodeRef("n1", "secret.txt", "text/plain", false, 5L)),
            )
        )

        store.wipe()
        assertFalse(store.unlocked)
        assertFalse(dir.exists())

        // Re-unlocking after wipe starts clean.
        store.unlock(sessionKey())
        assertTrue(store.all().isEmpty())
        assertNull(store.get("exp-forget"))
    }

    @Test
    fun `relink clears publications but preserves pending uri ownership`() {
        val dir = tmp.newFolder("export-relink")
        val store = DurableExportStore(dir)
        val key = sessionKey()
        store.unlock(key)
        store.put(
            DurableExportStore.ExportRecord(
                jobId = "exp-relink",
                isTree = true,
                destUri = "content://old/tree",
                nodes = listOf(DurableExportStore.NodeRef("n1", "a.txt", "text/plain", false, 3L)),
            )
        )
        store.addPendingOwnedUri("exp-relink", "content://old/tree/partial")
        store.markNodePublished(
            "exp-relink",
            "n1",
            DurableExportStore.PublishedNode("content://old/tree/a.txt", 3L, byteArrayOf(1, 2, 3)),
        )
        assertEquals(1, store.get("exp-relink")?.publishedNodes?.size)

        store.updateDestUri("exp-relink", "content://new/tree", grantPersisted = true)
        val updated = store.get("exp-relink")!!
        assertEquals("content://new/tree", updated.destUri)
        assertTrue(updated.publishedNodes.isEmpty())
        assertEquals(mapOf("content://old/tree/partial" to "content://old/tree"), updated.pendingOwnedUris)
    }

    @Test
    fun `pendingOwnedUris persists across lock and clears on markNodePublished`() {
        val dir = tmp.newFolder("export-pending-owned")
        val key = sessionKey()
        val store1 = DurableExportStore(dir)
        store1.unlock(key)
        store1.put(
            DurableExportStore.ExportRecord(
                jobId = "exp-own",
                isTree = true,
                destUri = "content://tree/root",
                nodes = listOf(DurableExportStore.NodeRef("n1", "photo.jpg", "image/jpeg", false, 10L)),
            )
        )
        store1.addPendingOwnedUri("exp-own", "content://tree/root/photo.jpg")
        store1.lock()

        val store2 = DurableExportStore(dir)
        store2.unlock(key)
        assertEquals(mapOf("content://tree/root/photo.jpg" to "content://tree/root"), store2.get("exp-own")?.pendingOwnedUris)

        store2.markNodePublished(
            "exp-own",
            "n1",
            DurableExportStore.PublishedNode("content://tree/root/photo.jpg", 10L, byteArrayOf(9, 8, 7)),
        )
        assertTrue(store2.get("exp-own")?.pendingOwnedUris?.isEmpty() == true)
        assertEquals(1, store2.get("exp-own")?.publishedNodes?.size)
    }

    @Test
    fun `failed deletion retains cleanup journal across restart and retry`() {
        val dir = tmp.newFolder("export-delete-retry")
        val key = sessionKey()
        val store = DurableExportStore(dir)
        store.unlock(key)
        store.put(
            DurableExportStore.ExportRecord(
                jobId = "exp-cleanup",
                isTree = true,
                destUri = "content://tree/root",
                nodes = listOf(DurableExportStore.NodeRef("n1", "partial", "text/plain", false, 4L)),
            )
        )
        store.addPendingOwnedUri("exp-cleanup", "content://tree/root/partial")
        store.remove("exp-cleanup")
        assertTrue(store.get("exp-cleanup")!!.cleanupOnly)
        store.cleanupPendingOwnedUris("exp-cleanup", "content://tree/root") { false }
        store.lock()

        val reopened = DurableExportStore(dir)
        reopened.unlock(key)
        assertEquals("content://tree/root", reopened.get("exp-cleanup")!!.pendingOwnedUris["content://tree/root/partial"])
        reopened.cleanupPendingOwnedUris("exp-cleanup", "content://other/root") { error("wrong tree must not attempt deletion") }
        assertTrue(reopened.get("exp-cleanup")!!.pendingOwnedUris.isNotEmpty())
        reopened.cleanupPendingOwnedUris("exp-cleanup", "content://tree/root") { true }
        assertNull(reopened.get("exp-cleanup"))
    }

    @Test
    fun `relinked destination cannot clean old owned uri or lose it on restart`() {
        val dir = tmp.newFolder("export-relink-owned")
        val key = sessionKey()
        val store = DurableExportStore(dir)
        store.unlock(key)
        store.put(
            DurableExportStore.ExportRecord(
                jobId = "exp-relink-owned",
                isTree = true,
                destUri = "content://old/tree",
                nodes = listOf(DurableExportStore.NodeRef("n1", "file", "text/plain", false, 4L)),
            )
        )
        store.reserveSafCreation("exp-relink-owned", "n1")
        store.recordSafCreated("exp-relink-owned", "n1", "content://old/tree/partial")
        store.updateDestUri("exp-relink-owned", "content://new/tree", grantPersisted = true)
        var attemptedDelete = false
        store.cleanupPendingOwnedUris("exp-relink-owned", "content://new/tree") {
            attemptedDelete = true
            true
        }
        assertFalse(attemptedDelete)
        store.lock()

        val reopened = DurableExportStore(dir)
        reopened.unlock(key)
        val record = reopened.get("exp-relink-owned")!!
        assertEquals("content://new/tree", record.destUri)
        assertEquals("content://old/tree", record.pendingOwnedUris["content://old/tree/partial"])
        reopened.reserveSafCreation("exp-relink-owned", "n1")
        reopened.recordSafCreated("exp-relink-owned", "n1", "content://new/tree/replacement")
        reopened.cleanupPendingOwnedUris("exp-relink-owned", "content://old/tree") { it == "content://old/tree/partial" }
        val current = reopened.get("exp-relink-owned")!!
        assertEquals(mapOf("content://new/tree/replacement" to "content://new/tree"), current.pendingOwnedUris)
        assertEquals(mapOf("n1" to "\u0000content://new/tree/replacement"), current.reservedSafNodes)
    }

    @Test
    fun `receipt byte limit accepts exact boundary and rejected growth preserves prior state`() {
        val dir = tmp.newFolder("export-byte-boundary")
        val key = sessionKey()
        val store = DurableExportStore(dir)
        store.unlock(key)
        val longName = "x".repeat(65_535)
        val baseNodes = List(256) { index ->
            DurableExportStore.NodeRef("n$index", longName, "t", false, 0L)
        }
        val job = "boundary"
        fun candidate(tail: Int) = DurableExportStore.ExportRecord(
            job, true, "tree", baseNodes.dropLast(1) + baseNodes.last().copy(displayName = "x".repeat(tail)),
        )
        var low = 0
        var high = 65_535
        var exact: DurableExportStore.ExportRecord? = null
        while (low <= high) {
            val mid = (low + high) ushr 1
            try {
                store.put(candidate(mid))
                val actual = dir.listFiles()!!.single { it.extension == "exp" }.length()
                if (actual == DurableExportStore.MAX_RECORD_BYTES) {
                    exact = candidate(mid)
                    break
                }
                if (actual < DurableExportStore.MAX_RECORD_BYTES) low = mid + 1 else high = mid - 1
            } catch (_: SsyncError.Io) {
                high = mid - 1
            }
        }
        val boundary = exact ?: error("could not construct exact receipt boundary")
        val file = dir.listFiles()!!.single { it.extension == "exp" }
        val valid = file.readBytes()
        assertEquals(DurableExportStore.MAX_RECORD_BYTES, valid.size.toLong())
        assertThrows(SsyncError.Io::class.java) { store.put(boundary.copy(nodes = boundary.nodes.dropLast(1) + boundary.nodes.last().copy(displayName = boundary.nodes.last().displayName + "x"))) }
        assertArrayEquals(valid, file.readBytes())
        store.lock()
        val reopened = DurableExportStore(dir)
        reopened.unlock(key, strict = true)
        assertEquals(256, reopened.get(job)!!.nodes.size)
    }

    @Test
    fun `node count limit is inclusive and rejection keeps prior receipt`() {
        val dir = tmp.newFolder("export-node-boundary")
        val key = sessionKey()
        val store = DurableExportStore(dir)
        store.unlock(key)
        val nodes = List(DurableExportStore.MAX_NODES) { index ->
            DurableExportStore.NodeRef("n$index", "f", "t", false, 0L)
        }
        val record = DurableExportStore.ExportRecord("count", true, "tree", nodes)
        store.put(record)
        val file = dir.listFiles()!!.single { it.extension == "exp" }
        val valid = file.readBytes()
        assertThrows(SsyncError.Io::class.java) {
            store.put(record.copy(nodes = nodes + DurableExportStore.NodeRef("overflow", "f", "t", false, 0L)))
        }
        assertArrayEquals(valid, file.readBytes())
        store.lock()
        val reopened = DurableExportStore(dir)
        reopened.unlock(key, strict = true)
        assertEquals(DurableExportStore.MAX_NODES, reopened.get("count")!!.nodes.size)
    }

    @Test
    fun `publication count limit is inclusive and next publication preserves prior state`() {
        val dir = tmp.newFolder("export-publication-boundary")
        val key = sessionKey()
        val store = DurableExportStore(dir)
        store.unlock(key)
        val publications = (0 until DurableExportStore.MAX_NODES).associate { index ->
            "n$index" to DurableExportStore.PublishedNode("content://d/$index", 0L, ByteArray(0))
        }
        val record = DurableExportStore.ExportRecord("pubs", true, "tree", emptyList(), publishedNodes = publications)
        store.put(record)
        val file = dir.listFiles()!!.single { it.extension == "exp" }
        val valid = file.readBytes()
        assertThrows(SsyncError.Io::class.java) {
            store.markNodePublished("pubs", "overflow", DurableExportStore.PublishedNode("content://d/overflow", 0L, ByteArray(0)))
        }
        assertArrayEquals(valid, file.readBytes())
        store.lock()
        val reopened = DurableExportStore(dir)
        reopened.unlock(key, strict = true)
        assertEquals(DurableExportStore.MAX_NODES, reopened.get("pubs")!!.publishedNodes.size)
    }

    @Test
    fun `pending partial at count boundary blocks creation and survives cold lock reopen`() {
        val dir = tmp.newFolder("export-pending-boundary")
        val key = sessionKey()
        val store = DurableExportStore(dir)
        store.unlock(key)
        val pending = (0 until DurableExportStore.MAX_NODES).associate { index ->
            "p$index" to "t"
        }
        store.put(DurableExportStore.ExportRecord("partials", true, "tree", emptyList(), pendingOwnedUris = pending))
        val file = dir.listFiles()!!.single { it.extension == "exp" }
        val valid = file.readBytes()
        assertThrows(SsyncError.Io::class.java) { store.reserveSafCreation("partials", "next-node") }
        assertArrayEquals(valid, file.readBytes())
        store.lock()
        val cold = DurableExportStore(dir)
        assertTrue(cold.hasReceipts())
        cold.unlock(key, strict = true)
        assertEquals(DurableExportStore.MAX_NODES, cold.get("partials")!!.pendingOwnedUris.size)
        assertTrue(cold.get("partials")!!.pendingOwnedUris.containsKey("p99999"))
        cold.lock()
    }

    @Test
    fun `precreation reservation survives process death as uncertain ownership and blocks creation`() {
        val dir = tmp.newFolder("export-reservation-crash")
        val key = sessionKey()
        val store = DurableExportStore(dir)
        store.unlock(key)
        store.put(DurableExportStore.ExportRecord(
            "reserved", true, "tree", listOf(DurableExportStore.NodeRef("n", "file", "text/plain", false, 1)),
        ))
        store.reserveSafCreation("reserved", "n")
        store.lock()

        val cold = DurableExportStore(dir)
        cold.unlock(key, strict = true)
        assertTrue(cold.hasUncertainOwnership("reserved"))
        assertThrows(SsyncError.Io::class.java) { cold.reserveSafCreation("reserved", "n") }
        assertEquals("tree", cold.get("reserved")!!.reservedSafNodes["n"])
        cold.updateDestUri("reserved", "replacement", grantPersisted = true)
        assertThrows(SsyncError.Io::class.java) { cold.reserveSafCreation("reserved", "n") }
        assertEquals("tree", cold.get("reserved")!!.reservedSafNodes["n"])
        cold.lock()
        val forgotten = DurableExportStore(dir)
        assertThrows(SsyncError.Io::class.java) { forgotten.unlock(ByteArray(32) { 9 }, strict = true) }
        assertTrue(forgotten.hasReceipts())
    }

    @Test
    fun `cold locked Forget preserves partial ownership on oversized corrupt receipt`() {
        val dir = tmp.newFolder("export-cold-oversize")
        val key = sessionKey()
        val store = DurableExportStore(dir)
        store.unlock(key)
        store.put(DurableExportStore.ExportRecord(
            "partial", true, "tree", emptyList(), pendingOwnedUris = mapOf("content://owned/partial" to "tree"),
        ))
        store.lock()
        val file = dir.listFiles()!!.single { it.extension == "exp" }
        val oversized = file.readBytes() + ByteArray(1)
        file.writeBytes(oversized)
        val cold = DurableExportStore(dir)
        assertTrue(cold.hasReceipts())
        assertThrows(SsyncError.Io::class.java) { cold.unlock(key, strict = true) }
        assertFalse(cold.unlocked)
        assertArrayEquals(oversized, file.readBytes())
        assertTrue(file.exists())
    }

    @Test
    fun `cleanup never removes uri when deletion is not confirmed`() {
        val store = DurableExportStore(tmp.newFolder("export-delete-confirm"))
        store.unlock(sessionKey())
        store.put(
            DurableExportStore.ExportRecord(
                jobId = "exp-still-owned",
                isTree = true,
                destUri = "content://tree/root",
                nodes = listOf(DurableExportStore.NodeRef("n1", "partial", "text/plain", false, 4L)),
            )
        )
        store.addPendingOwnedUri("exp-still-owned", "content://tree/root/partial")
        store.cleanupPendingOwnedUris("exp-still-owned", "content://tree/root") { false }
        assertEquals(1, store.get("exp-still-owned")!!.pendingOwnedUris.size)
    }
}
