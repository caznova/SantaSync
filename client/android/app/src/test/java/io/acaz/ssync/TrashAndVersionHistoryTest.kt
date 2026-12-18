package io.acaz.ssync

import java.io.ByteArrayOutputStream
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class TrashAndVersionHistoryTest {
    private fun uploadText(vault: SsyncVault, parentId: String, name: String, content: String): Node {
        val bytes = content.toByteArray(Charsets.UTF_8)
        val source = object : UploadByteSource {
            override fun len(): ULong = bytes.size.toULong()
            override fun read(offset: ULong, len: UInt): ByteArray {
                val start = offset.toInt().coerceAtMost(bytes.size)
                val end = (start + len.toInt()).coerceAtMost(bytes.size)
                return bytes.copyOfRange(start, end)
            }
        }
        return vault.uploadStream(
            parent_id = parentId,
            relative_path = name,
            size = bytes.size.toULong(),
            mtime_ms = 1_700_100_000_000L,
            policy = ConflictPolicy.Overwrite,
            source = source,
            mime = "text/plain",
        ).node
    }

    @Test
    fun versionHistoryLimitDefaultsToFiveAndPersistsInVault() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = fake()
        val storageVm = StorageViewModel(v, MemorySettings(), { 0L }, d, CoroutineScope(d))
        assertNull(storageVm.ui.value.versionHistoryLimit)

        storageVm.load()
        assertEquals(DEFAULT_VERSION_HISTORY_LIMIT, storageVm.ui.value.versionHistoryLimit)
        assertEquals(5u, v.versionHistoryLimit())

        storageVm.setVersionHistoryLimit(12u)
        assertEquals(12u, storageVm.ui.value.versionHistoryLimit)
        assertEquals(12u, v.versionHistoryLimit())

        assertThrows(SsyncError.InvalidArgument::class.java) { v.setVersionHistoryLimit(0u) }
        assertThrows(SsyncError.InvalidArgument::class.java) { v.setVersionHistoryLimit(51u) }

        // Survives lock/unlock, cleared on Forget/reset.
        v.lock()
        assertThrows(SsyncError.Locked::class.java) { v.versionHistoryLimit() }
        v.unlock_with_password(FakeVault.PASSWORD)
        assertEquals(12u, v.versionHistoryLimit())

        v.reset()
        v.configure("http://x", FakeVault.SERVER_TOKEN, "t")
        v.unlock_with_password(FakeVault.PASSWORD)
        assertEquals(DEFAULT_VERSION_HISTORY_LIMIT, v.versionHistoryLimit())
    }

    @Test
    fun trashSoftDeleteHidesFromLiveBrowseAndRestoresWithCollisionSafety() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = fake()
        val docs = v.child(ROOT_ID, "เอกสาร")
        val file = uploadText(v, docs.id, "draft.txt", "first-draft")

        val trashVm = TrashViewModel(v, d, CoroutineScope(d))
        assertEquals(1uL, v.trashNodes(listOf(file.id)))
        assertThrows(SsyncError.NotFound::class.java) { v.get_node(file.id) }
        assertTrue(v.search("draft.txt", 0u, 20u).isEmpty())

        trashVm.load()
        assertEquals(1L, trashVm.ui.value.trashCount)
        val trashed = trashVm.ui.value.trashItems.single()
        assertEquals(file.id, trashed.node.id)
        assertEquals("/เอกสาร", trashed.originalParentPath)

        // Create a conflicting live file with the same name before restoring from Trash.
        uploadText(v, docs.id, "draft.txt", "replacement")
        val restored = trashVm.restoreFromTrash(listOf(file.id)).single()
        assertEquals(file.id, restored.id)
        assertTrue(restored.display_name.startsWith("draft (restored"))
        assertEquals(0L, trashVm.ui.value.trashCount)
        assertEquals("first-draft", String(v.read_file(restored.id, 0uL, 1024u), Charsets.UTF_8))
    }

    @Test
    fun emptyTrashPreservesDeletedHistoryCapsVersionsAtXAndRestoresBackToLiveHead() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = fake()
        val folder = v.createFolder(ROOT_ID, "project-alpha")

        var latest = uploadText(v, folder.id, "spec.md", "rev-1")
        for (rev in 2..7) {
            latest = uploadText(v, folder.id, "spec.md", "rev-$rev")
        }

        // Default limit X = 5 caps returned versions to 5 newest (rev-7 .. rev-3).
        val liveVersions = v.listNodeVersions(latest.id)
        assertEquals(5, liveVersions.size)
        assertTrue(liveVersions.first().isCurrentHead)
        assertEquals(NodeLifecycle.Live, liveVersions.first().lifecycle)

        // Move parent folder to Trash, then Empty Trash!
        v.trashNodes(listOf(folder.id))
        val trashVm = TrashViewModel(v, d, CoroutineScope(d))
        trashVm.load()
        assertEquals(1L, trashVm.ui.value.trashCount)

        val purgedCount = trashVm.emptyAllTrash()
        assertTrue(purgedCount >= 2uL)
        assertEquals(0L, trashVm.ui.value.trashCount)
        assertTrue(trashVm.ui.value.deletedCount >= 2L)

        // Filter deleted history for the emptied file.
        trashVm.setDeletedQuery("spec.md")
        val deletedSpec = trashVm.ui.value.deletedItems.single()
        assertEquals(latest.id, deletedSpec.id)
        assertEquals("/project-alpha", deletedSpec.originalParentPath)

        // Raise limit X to 10 so rev-1 is visible, inspect via VersionHistoryViewModel, and restore rev-1 as Head.
        v.setVersionHistoryLimit(10u)
        val historyVm = VersionHistoryViewModel(
            v,
            VersionSubject.fromDeletedNode(deletedSpec),
            d,
            CoroutineScope(d),
        )
        historyVm.load()
        assertEquals(7, historyVm.ui.value.versions.size)
        assertTrue(historyVm.ui.value.versions.none { it.isCurrentHead })
        assertTrue(historyVm.ui.value.versions.all { it.lifecycle == NodeLifecycle.Purged })

        val oldest = historyVm.ui.value.versions.last()
        historyVm.selectVersion(oldest.versionSeq)
        val preview = historyVm.ui.value.preview as? VersionPreviewState.Text
        assertNotNull(preview)
        assertEquals("rev-1", preview!!.content)

        // Stream export of historical version works without temp files.
        val out = ByteArrayOutputStream()
        historyVm.exportVersionToStream(oldest.versionSeq, out)
        assertArrayEquals("rev-1".toByteArray(Charsets.UTF_8), out.toByteArray())

        // Restore rev-1 back to live Head; purged parent folder `project-alpha` is revived automatically!
        val revived = historyVm.restoreToHead(oldest.versionSeq)
        assertNotNull(revived)
        assertEquals(latest.id, revived!!.id)
        assertEquals(folder.id, revived.parent_id)
        assertEquals("project-alpha", v.get_node(folder.id).display_name)
        assertEquals("rev-1", String(v.read_file(revived.id, 0uL, 1024u), Charsets.UTF_8))

        assertTrue(historyVm.ui.value.versions.first().isCurrentHead)
        assertEquals(NodeLifecycle.Live, historyVm.ui.value.versions.first().lifecycle)

        // Verify synchronous RAM wipe on lock / wipe().
        v.lock()
        historyVm.load()
        assertTrue(historyVm.ui.value.versions.isEmpty())
        assertEquals(VersionPreviewState.None, historyVm.ui.value.preview)
        assertNull(historyVm.ui.value.restoredNode)

        trashVm.load()
        assertTrue(trashVm.ui.value.trashItems.isEmpty())
        assertTrue(trashVm.ui.value.deletedItems.isEmpty())
        assertEquals("", trashVm.ui.value.deletedQuery)
    }
}
