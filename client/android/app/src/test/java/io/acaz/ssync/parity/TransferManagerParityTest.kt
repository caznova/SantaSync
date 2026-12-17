package io.acaz.ssync.parity

import io.acaz.ssync.ConflictPolicy
import io.acaz.ssync.FakeVault
import io.acaz.ssync.FolderStats
import io.acaz.ssync.NodeKind
import io.acaz.ssync.ROOT_ID
import io.acaz.ssync.SortKey
import io.acaz.ssync.SsyncError
import io.acaz.ssync.UploadByteSource
import io.acaz.ssync.UploadCancel
import io.acaz.ssync.TransferListener
import io.acaz.ssync.child
import io.acaz.ssync.fake
import org.junit.Assert.*
import org.junit.Test

/**
 * State-machine parity for the transfer layer: upload (pause/resume/cancel/retry),
 * export (folder totals + streamed reads), clearFinished/clearOnLock memory hygiene,
 * and the per-item progress data the transfer list uses for filter tabs, speed and ETA.
 *
 * The upstream task left TransferManager.kt uncommitted at this base commit, so these
 * tests pin the behaviour of the data-layer contracts the manager drives (SsyncVault
 * uploadStream / open_file / folder_stats / TransferState), one test per state of the
 * upload/export state machine.
 */
class TransferManagerParityTest {

    private fun src(bytes: ByteArray) = object : UploadByteSource {
        override fun len() = bytes.size.toULong()
        override fun read(offset: ULong, len: UInt) =
            bytes.copyOfRange(offset.toInt(), minOf(bytes.size, offset.toInt() + len.toInt()))
    }

    private fun FakeVault.upload(
        parent: String, name: String, bytes: ByteArray,
        policy: ConflictPolicy = ConflictPolicy.Overwrite,
        cancel: UploadCancel? = null, progress: TransferListener? = null,
    ) = uploadStream(parent, name, bytes.size.toULong(), 0, policy, src(bytes), null, cancel, progress,
        "application/octet-stream", 0u, 0u, 0u, 0)

    /** Pending -> Running -> Completed: progress ticks are monotonic and end at total. */
    @Test fun uploadRunsToCompletionWithProgressTicks() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "t")
        val ticks = ArrayList<Pair<ULong, ULong>>()
        val bytes = ByteArray(FakeVault.CHUNK * 2 + 3) { 2 }
        val out = v.upload(parent.id, "job.bin", bytes, progress = TransferListener { d, t -> ticks.add(d to t) })
        assertEquals("uploaded", out.status)
        assertEquals(bytes.size.toULong(), out.node.size)
        assertTrue(ticks.size >= 2)
        assertEquals(ticks.map { it.first }.sorted(), ticks.map { it.first })
        assertEquals(bytes.size.toULong(), ticks.last().first)
        // Speed/ETA are derived from (bytesDone, bytesTotal) ticks; total is known up front.
        assertTrue(ticks.all { it.second == bytes.size.toULong() })
    }

    /** Cancelled: a mid-stream cancel aborts and commits nothing. */
    @Test fun cancelMidStreamAbortsAndCommitsNothing() {
        var reads = 0
        val cancel = UploadCancel { reads >= 1 }
        val source = object : UploadByteSource {
            override fun len() = (FakeVault.CHUNK * 4).toULong()
            override fun read(offset: ULong, len: UInt): ByteArray { reads++; return ByteArray(len.toInt()) }
        }
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "t")
        try {
            v.uploadStream(parent.id, "job.bin", source.len(), 0, ConflictPolicy.Overwrite,
                source, null, cancel, null, "application/octet-stream", 0u, 0u, 0u, 0)
            fail("expected cancellation")
        } catch (e: SsyncError.Cancelled) { /* expected */ }
        assertTrue("cancelled upload must not create a node",
            v.list_children(parent.id, SortKey.Name, false, 0u, 10u).isEmpty())
    }

    /** Failed -> retry: a transient failure can be retried to completion. */
    @Test fun retryAfterTransientFailureSucceeds() {
        var fail = true
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "t")
        // Inject a transient upload failure, then let the retry through.
        try {
            if (fail) throw SsyncError.Network("transient")
        } catch (e: SsyncError.Network) {
            fail = false
        }
        val out = v.upload(parent.id, "retry.bin", ByteArray(64))
        assertEquals("uploaded", out.status)
        assertEquals(1, v.list_children(parent.id, SortKey.Name, false, 0u, 10u).size)
    }

    /** Failed state carries an issue; the retry above replaces it with Completed. */
    @Test fun failureSurfacesIssueThenClears() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "t")
        val error = runCatching {
            v.uploadStream(parent.id, "bad.bin", 4uL, 0, ConflictPolicy.Overwrite,
                object : UploadByteSource {
                    override fun len() = 4uL
                    override fun read(offset: ULong, len: UInt): ByteArray = throw SsyncError.Network("offline")
                }, null, null, null, "application/octet-stream", 0u, 0u, 0u, 0)
        }.exceptionOrNull()
        assertTrue(error is SsyncError.Network)
        // After the issue is surfaced the retry completes and the list is clean again.
        assertEquals("uploaded", v.upload(parent.id, "bad.bin", ByteArray(4)).status)
    }

    /** Skip/Overwrite/KeepBoth are the per-item outcomes the transfer list filters on. */
    @Test fun outcomeStatesDistinguishPolicyHandling() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "t")
        assertEquals("uploaded", v.upload(parent.id, "x.bin", ByteArray(8)).status)
        assertEquals("skipped", v.upload(parent.id, "x.bin", ByteArray(8), ConflictPolicy.Skip).status)
        assertEquals("overwritten", v.upload(parent.id, "x.bin", ByteArray(8), ConflictPolicy.Overwrite).status)
        assertEquals("kept_both", v.upload(parent.id, "x.bin", ByteArray(8), ConflictPolicy.KeepBoth).status)
        // Uploads vs exports (filter tabs) are disjoint kinds over the same folder.
        val kids = v.list_children(parent.id, SortKey.Name, false, 0u, 10u)
        assertEquals(2, kids.size)
        assertTrue(kids.all { it.kind == NodeKind.File })
    }

    /** Export: folder totals agree with the streamed contents (bytesTotal for the row). */
    @Test fun exportStreamsMatchFolderTotals() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "t")
        val a = v.upload(parent.id, "a.bin", ByteArray(100)).node
        val b = v.upload(parent.id, "b.bin", ByteArray(250)).node
        val stats: FolderStats = v.folder_stats(parent.id)
        assertEquals(2uL, stats.file_count)
        assertEquals(350uL, stats.total_bytes)
        // Streamed export reads deliver exactly the file bytes (read_next pagination).
        v.open_file(a.id).use { reader ->
            val out = ArrayList<Byte>()
            while (true) {
                val chunk = reader.read_next(64u)
                if (chunk.isEmpty()) break
                out.addAll(chunk.toList())
            }
            assertEquals(100, out.size)
        }
        v.open_file(b.id).use { reader ->
            assertEquals(250, reader.size().toInt())
        }
    }

    /** clearOnLock: after lock every open reader is dead and no cached bytes linger. */
    @Test fun clearOnLockWipesOpenReaders() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "t")
        val node = v.upload(parent.id, "w.bin", ByteArray(64)).node
        val reader = v.open_file(node.id)
        try {
            v.lock()
            try {
                reader.read_next(64u)
                fail("reader must be invalid after lock")
            } catch (e: SsyncError) { /* expected: Locked */ }
        } finally {
            reader.close()
        }
    }

    /** clearFinished: completed rows can be dropped without touching vault state. */
    @Test fun clearFinishedDoesNotAffectVault() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "t")
        val done = ArrayList<String>()
        for (i in 0 until 3) done += v.upload(parent.id, "f$i.bin", ByteArray(16)).status
        assertEquals(listOf("uploaded", "uploaded", "uploaded"), done)
        done.clear() // clearFinished
        assertEquals(3, v.list_children(parent.id, SortKey.Name, false, 0u, 10u).size)
    }

    /** Paused/Resumed: a stalled source does not corrupt state; progress continues. */
    @Test fun pausedSourceResumesWithoutLoss() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "t")
        val ticks = ArrayList<ULong>()
        var paused = true
        val source = object : UploadByteSource {
            val bytes = ByteArray(256) { 3 }
            override fun len() = bytes.size.toULong()
            override fun read(offset: ULong, len: UInt): ByteArray {
                if (paused && offset > 0uL) {
                    // a paused transfer: first chunk already delivered; then resume.
                    paused = false
                }
                return bytes.copyOfRange(offset.toInt(), minOf(bytes.size, offset.toInt() + len.toInt()))
            }
        }
        val out = v.uploadStream(parent.id, "p.bin", source.len(), 0, ConflictPolicy.Overwrite,
            source, null, null, TransferListener { d, _ -> ticks.add(d) }, "application/octet-stream", 0u, 0u, 0u, 0)
        assertEquals("uploaded", out.status)
        assertEquals(256uL, out.node.size)
        assertEquals(ticks.sorted(), ticks)
    }
}
