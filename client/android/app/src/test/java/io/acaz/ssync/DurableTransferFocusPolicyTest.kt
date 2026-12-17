package io.acaz.ssync

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit.SECONDS
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import java.io.File

/** Drives the C4/C5 seam — focus, transfer policy, and the durable transfer queue — through
 * the fake vault with the same [SsyncVault] surface the real UniFFI binding exposes. */
class DurableTransferFocusPolicyTest {
    private fun FakeVault.folder(name: String): String = createFolder(ROOT_ID, name).id

    private fun job(id: ULong, jobs: List<TransferJobInfo>) = jobs.first { it.id == id }

    @Test fun focusTracksNavigationAndClearsOnLeave() {
        val v = fake()
        assertNull(v.activeFolder())
        val a = v.folder("a")
        val b = v.folder("b")
        v.setActiveFolder(a)
        assertEquals(a, v.activeFolder())
        v.setActiveFolder(b)
        assertEquals(b, v.activeFolder())
        v.setActiveFolder(null)
        assertNull(v.activeFolder())
    }

    @Test fun policyBlockReflectsPauseAndNetworkClass() {
        val v = fake()
        assertNull(v.transferPolicyBlock())
        // Paused wins over every network class.
        v.setTransferPolicy(TransferPolicyConfig(paused = true))
        v.setNetworkClass(NetworkClassification.Wifi)
        assertEquals(PolicyBlockReason.Paused, v.transferPolicyBlock())
        // Wi-Fi/LAN-only blocks metered and unknown networks but never Wi-Fi or LAN.
        v.setTransferPolicy(TransferPolicyConfig(wifiLanOnly = true))
        assertNull(v.transferPolicyBlock()) // still on Wi-Fi from the pause step above
        v.setNetworkClass(NetworkClassification.Cellular)
        assertEquals(PolicyBlockReason.Network, v.transferPolicyBlock())
        v.setNetworkClass(NetworkClassification.Unknown)
        assertEquals(PolicyBlockReason.Network, v.transferPolicyBlock())
        v.setNetworkClass(NetworkClassification.Lan)
        assertNull(v.transferPolicyBlock())
        v.setNetworkClass(NetworkClassification.Wifi)
        assertNull(v.transferPolicyBlock())
        // Time windows alone do not block: scheduling is informational until the core owns it.
        v.setTransferPolicy(TransferPolicyConfig(windows = listOf(TimeWindowConfig(0u, 1440u))))
        assertNull(v.transferPolicyBlock())
    }

    @Test fun durableEnqueueDeduplicatesActiveJobsAndListsNewestFirst() {
        val v = fake()
        val parent = v.folder("q")
        val first = v.transferEnqueue(parent, "a.bin", 3uL, 0L)
        val duplicate = v.transferEnqueue(parent, "a.bin", 3uL, 0L)
        assertEquals(first, duplicate)
        val second = v.transferEnqueue(parent, "b.bin", 4uL, 0L)
        assertNotEquals(first, second)
        val listed = v.transferList(0u, 10u)
        assertEquals(listOf("b.bin", "a.bin"), listed.map { it.name })
        assertEquals(listOf(TransferJobState.Queued, TransferJobState.Queued), listed.map { it.state })
        // Paging reads the same durable list without mutating it.
        assertEquals(listOf("b.bin"), v.transferList(0u, 1u).map { it.name })
        assertEquals(listOf("a.bin"), v.transferList(1u, 1u).map { it.name })
        assertEquals(emptyList<TransferJobInfo>(), v.transferList(5u, 10u))
    }

    @Test fun durableRunQueueDrainsQueuedJobsThroughTheVault() {
        val v = fake()
        val parent = v.folder("q")
        val bytesA = ByteArray(64) { 1 }
        val bytesB = ByteArray(64) { 2 }
        val a = v.transferEnqueue(parent, "a.bin", bytesA.size.toULong(), 0L)
        val b = v.transferEnqueue(parent, "b.bin", bytesB.size.toULong(), 0L)
        val sources = mapOf(a to bytesA, b to bytesB)
        val ticks = ArrayList<Pair<ULong, ULong>>()
        val done = v.transferRunQueue(
            16u,
            open_source = { id ->
                val bytes = sources.getValue(id)
                object : UploadByteSource {
                    override fun len() = bytes.size.toULong()
                    override fun read(offset: ULong, len: UInt) =
                        bytes.copyOfRange(offset.toInt(), minOf(bytes.size.toLong(), offset.toLong() + len.toLong()).toInt())
                }
            },
            progress = TransferListener { d, t -> ticks.add(d to t) },
        )
        assertEquals(2u, done)
        val listed = v.transferList(0u, 10u)
        assertEquals(listOf(TransferJobState.Done, TransferJobState.Done), listed.map { it.state })
        assertEquals(listed.map { it.size }, listed.map { it.bytesDone })
        assertTrue(listed.all { it.nodeId.isNotEmpty() })
        assertTrue(ticks.isNotEmpty())
        // A second drain finds nothing left to do.
        assertEquals(0u, v.transferRunQueue(16u, open_source = { error("no queued job") }))
    }

    @Test fun durableCancelResumeRemoveFollowJobStates() {
        val v = fake()
        val parent = v.folder("q")
        val a = v.transferEnqueue(parent, "a.bin", 8uL, 0L)
        val b = v.transferEnqueue(parent, "b.bin", 8uL, 0L)
        v.transferCancel(a)
        assertEquals(TransferJobState.Cancelled, job(a, v.transferList(0u, 10u)).state)
        // Cancelling a queued job twice stays cancelled; resuming requeues and clears the error.
        v.transferCancel(a)
        assertEquals(TransferJobState.Cancelled, job(a, v.transferList(0u, 10u)).state)
        v.transferResume(a)
        assertEquals(TransferJobState.Queued, job(a, v.transferList(0u, 10u)).state)
        assertNull(job(a, v.transferList(0u, 10u)).error)
        // Resume only revives failed/cancelled jobs, never done ones.
        v.transferCancel(a)
        // Only the queued job drains: `a` was cancelled again, `b` is queued.
        val drained = v.transferRunQueue(16u, open_source = { ByteArray(8).let { bytes ->
            object : UploadByteSource {
                override fun len() = 8uL
                override fun read(offset: ULong, len: UInt) = bytes.copyOfRange(0, len.toInt())
            }
        } })
        assertEquals(1u, drained)
        assertEquals(TransferJobState.Done, job(b, v.transferList(0u, 10u)).state)
        v.transferResume(b)
        assertEquals(TransferJobState.Done, job(b, v.transferList(0u, 10u)).state)
        // A cancelled job resumes back into the queue after the drain.
        v.transferResume(a)
        assertEquals(TransferJobState.Queued, job(a, v.transferList(0u, 10u)).state)
        // Remove drops the row from the durable list.
        v.transferRemove(b)
        assertNull(v.transferList(0u, 10u).firstOrNull { it.id == b })
        assertEquals(1, v.transferList(0u, 10u).size)
    }

    @Test fun leasedFocusRejectsStaleWindowsAndDrainsOnlyCurrentThumbnailDemand() {
        val v = fake()
        val photos = v.child(ROOT_ID, "ภาพถ่าย")
        val image = v.list_children(photos.id, SortKey.Name, false, 0u, 50u).first { it.has_thumb }
        val ownerA = v.beginFocus()
        val ownerB = v.beginFocus()
        assertNotEquals(ownerA, ownerB)
        assertTrue(!v.replaceFocus(ownerA, 1u, photos.id, listOf(image.id)))
        assertTrue(v.replaceFocus(ownerB, 1u, photos.id, listOf(image.id, image.id)))
        assertTrue(!v.replaceFocus(ownerB, 1u, null, emptyList()))
        val result = v.thumbnailStep(ownerB).single()
        assertEquals(image.id, result.id)
        assertEquals(1uL, result.revision)
        assertTrue(result.bytes!!.isNotEmpty())
        assertTrue(v.replaceFocus(ownerB, 2u, ROOT_ID, emptyList()))
        assertTrue(v.releaseFocus(ownerB))
        assertTrue(!v.replaceFocus(ownerB, 3u, photos.id, listOf(image.id)))
        assertThrows(SsyncError.Cancelled::class.java) { v.thumbnailStep(ownerB) }
    }

    @Test fun focusLeaseReleaseSurvivesCancellation() = runTest {
        val v = fake()
        val entered = CompletableDeferred<String>()
        val task = async {
            withFocusLease(v) { owner ->
                entered.complete(owner)
                kotlinx.coroutines.awaitCancellation()
            }
        }
        val owner = entered.await()
        task.cancelAndJoin()
        assertTrue(!v.replaceFocus(owner, 1u, null, emptyList()))
        assertThrows(SsyncError.Cancelled::class.java) { v.thumbnailStep(owner) }
    }

    @Test fun pinPriorityTracksOnlyTheCurrentBrowserLease() = runTest {
        val v = fake()
        val folder = v.child(ROOT_ID, "ภาพถ่าย").id
        val focus = BrowserFocus()
        withFocusLease(v, focus) { a ->
            assertTrue(v.replaceFocus(a, 1u, folder, emptyList()))
            focus.accepted(a, folder)
            assertEquals(BrowserFocus.Selection(a, folder), focus.selection.value)
            withFocusLease(v, focus) { b ->
                assertEquals(BrowserFocus.Selection(b), focus.selection.value)
                assertTrue(v.replaceFocus(b, 1u, ROOT_ID, emptyList()))
                focus.accepted(b, ROOT_ID)
                focus.accepted(a, folder)
                focus.clear(a)
                assertEquals(BrowserFocus.Selection(b, ROOT_ID), focus.selection.value)
            }
            assertNull(focus.selection.value)
        }
    }

    @Test fun thumbnailPumpSwitchesDuringFlightAndDrainsDemotedWorkAfterForeground() = runTest {
        val core = fake()
        val a = core.folder("Thumbnails A")
        val b = core.folder("Thumbnails B")
        fun files(folder: String, count: Int, bytes: Int) = List(count) { index ->
            val payload = byteArrayOf(index.toByte())
            core.uploadStream(folder, "$index.jpg", 1u, 0, source = object : UploadByteSource {
                override fun len() = 1uL
                override fun read(offset: ULong, len: UInt) = payload.copyOf()
            }, thumb_jpeg = ByteArray(bytes) { (index + 1).toByte() }).node.id
        }
        val old = files(a, 9, 128)
        val new = files(b, 1, 1024 * 1024)
        val entered = CompletableDeferred<Unit>()
        val resume = CountDownLatch(1)
        val drained = CompletableDeferred<Unit>()
        val windows = mutableListOf<List<String>>()
        val stale = mutableListOf<ByteArray>()
        val vault = object : SsyncVault by core {
            override fun thumbnailStepBudgeted(owner: String, maxBytes: ULong): List<FocusedThumbnail> =
                core.thumbnailStepBudgeted(owner, maxBytes).also { results ->
                    windows += results.map { it.id }
                    if (windows.size == 1) {
                        stale += results.mapNotNull { it.bytes }
                        entered.complete(Unit)
                        check(resume.await(10, SECONDS))
                    }
                    if (results.isEmpty()) drained.complete(Unit)
                }
        }
        val focus = BrowserFocus()
        val demand = MutableStateFlow<ThumbnailDemand?>(ThumbnailDemand(a, ThumbnailViewport(old)))
        val driver = async { withFocusLease(vault, focus) { runThumbnailDemand(vault, focus, it, demand) } }
        try {
            entered.await()
            val owner = focus.selection.value?.owner
            demand.value = ThumbnailDemand(b, ThumbnailViewport(new))
            focus.selection.first { it?.folder == b }
            assertEquals(owner, focus.selection.value?.owner)
            val pending = async { FocusedThumbnailStore.consumeFocused(vault, new.single()) { it.size } }
            resume.countDown()
            assertEquals(1024 * 1024, pending.await())
            drained.await()
            // Four files until the first window confirms the batch route; then the demoted five fit one budget.
            assertEquals(listOf(old.take(4), new, old.drop(4), emptyList()), windows)
            assertTrue(stale.all { bytes -> bytes.all { it == 0.toByte() } })
        } finally {
            resume.countDown()
            driver.cancelAndJoin()
        }
    }

    @Test fun thumbnailFairnessDebtSurvivesViewportReplacements() {
        val v = fake()
        val photoFolder = v.child(ROOT_ID, "ภาพถ่าย")
        val photos = v.list_children(photoFolder.id, SortKey.Name, false, 0u, 50u).filter { it.has_thumb }.map { it.id }
        val owner = v.beginFocus()
        val background = photos.first()
        assertTrue(v.replaceFocus(owner, 1u, photoFolder.id, listOf(background)))
        for (revision in 2uL..4uL) {
            assertTrue(v.replaceFocus(owner, revision, photoFolder.id, photos.drop(1)))
            assertEquals(photos.drop(1).take(4), v.thumbnailStep(owner).map { it.id })
        }
        assertTrue(v.replaceFocus(owner, 5u, photoFolder.id, photos.drop(1)))
        assertEquals(listOf(background), v.thumbnailStep(owner).map { it.id })
        assertEquals(photos.drop(1).take(4), v.thumbnailStep(owner).map { it.id })
        v.releaseFocus(owner)
    }

    @Test fun focusedThumbnailBytesAreConsumedByCoilBridgeAndZeroed() = runTest {
        val v = fake()
        val photoFolder = v.child(ROOT_ID, "ภาพถ่าย")
        val image = v.list_children(photoFolder.id, SortKey.Name, false, 0u, 50u).first { it.has_thumb }
        val owner = v.beginFocus()
        FocusedThumbnailStore.beginLease(v, owner)
        val payload = byteArrayOf(1, 2, 3, 4)
        assertTrue(FocusedThumbnailStore.beginRevision(v, owner, 1u, listOf(image.id)))
        val consume = async { FocusedThumbnailStore.consumeFocused(v, image.id) { it.copyOf() } }
        runCurrent() // Coil started before the focus batch finished; it must wait, not bypass priority.
        assertTrue(!consume.isCompleted)
        FocusedThumbnailStore.offer(v, owner, FocusedThumbnail(image.id, 1u, payload, false))
        val consumed = consume.await()
        assertTrue(consumed!!.contentEquals(byteArrayOf(1, 2, 3, 4)))
        assertTrue(payload.all { it == 0.toByte() })
        assertNull(FocusedThumbnailStore.consumeFocused(v, image.id) { it.copyOf() })
        FocusedThumbnailStore.clear(v, owner)
        v.releaseFocus(owner)
    }

    @Test fun staleFocusedBytesAreZeroedOnRevisionChange() {
        val v = fake()
        val owner = v.beginFocus()
        FocusedThumbnailStore.beginLease(v, owner)
        val stale = byteArrayOf(9, 8, 7)
        assertTrue(FocusedThumbnailStore.beginRevision(v, owner, 1u, listOf("old")))
        FocusedThumbnailStore.offer(v, owner, FocusedThumbnail("old", 1u, stale, false))
        assertTrue(FocusedThumbnailStore.beginRevision(v, owner, 2u, listOf("new")))
        assertTrue(stale.all { it == 0.toByte() })
        val rejected = byteArrayOf(6, 5)
        FocusedThumbnailStore.offer(v, owner, FocusedThumbnail("old", 1u, rejected, false))
        assertTrue(rejected.all { it == 0.toByte() })
        FocusedThumbnailStore.clear(v, owner)
        v.releaseFocus(owner)
    }

    @Test fun durableExportQueueWritesFileAndTreeAndTracksFailures() {
        val v = fake()
        val out = tmp()
        val file = v.child(ROOT_ID, "readme.txt")
        val fileJob = v.exportEnqueueFile(file.id, out.absolutePath, "copy.txt")
        val folder = v.child(ROOT_ID, "เอกสาร")
        val treeJob = v.exportEnqueueTree(folder.id, out.absolutePath, "docs-copy")
        assertEquals(listOf(treeJob, fileJob), v.exportList(0u, 10u).map { it.id })
        assertEquals(2u, v.exportRunQueue(2u))
        assertEquals(TransferJobState.Done, v.exportList(0u, 10u).first { it.id == fileJob }.state)
        assertEquals("read only\n", File(out, "copy.txt").readText())
        assertTrue(File(out, "docs-copy").isDirectory)
        assertEquals(TransferJobState.Done, v.exportList(0u, 10u).first { it.id == treeJob }.state)

        val conflict = v.exportEnqueueFile(file.id, out.absolutePath, "copy.txt")
        assertEquals(0u, v.exportRunQueue(1u))
        assertEquals(TransferJobState.Failed, v.exportList(0u, 10u).first { it.id == conflict }.state)
        v.exportResume(conflict)
        assertEquals(TransferJobState.Queued, v.exportList(0u, 10u).first { it.id == conflict }.state)
        v.exportRemove(conflict)
        assertTrue(v.exportList(0u, 10u).none { it.id == conflict })
    }

    @Test fun lockedVaultRejectsFocusPolicyAndQueueOperations() {
        val v = fake()
        v.lock()
        assertThrows(SsyncError.Locked::class.java) { v.setActiveFolder(null) }
        assertThrows(SsyncError.Locked::class.java) { v.activeFolder() }
        assertThrows(SsyncError.Locked::class.java) { v.setTransferPolicy(TransferPolicyConfig()) }
        assertThrows(SsyncError.Locked::class.java) { v.setNetworkClass(NetworkClassification.Wifi) }
        assertThrows(SsyncError.Locked::class.java) { v.transferPolicyBlock() }
        assertThrows(SsyncError.Locked::class.java) { v.transferEnqueue("p", "a.bin", 1uL, 0L) }
        assertThrows(SsyncError.Locked::class.java) { v.transferList(0u, 10u) }
        assertThrows(SsyncError.Locked::class.java) { v.transferCancel(1uL) }
        assertThrows(SsyncError.Locked::class.java) { v.transferResume(1uL) }
        assertThrows(SsyncError.Locked::class.java) { v.transferRemove(1uL) }
        assertThrows(SsyncError.Locked::class.java) { v.transferRunQueue(1u, open_source = { error("unreachable") }) }
        assertThrows(SsyncError.Locked::class.java) { v.beginFocus() }
        assertThrows(SsyncError.Locked::class.java) { v.exportList(0u, 10u) }
    }
}
