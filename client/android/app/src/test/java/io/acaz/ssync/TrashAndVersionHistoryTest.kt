package io.acaz.ssync

import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.ImageBitmapConfig
import androidx.compose.ui.graphics.colorspace.ColorSpace
import androidx.compose.ui.graphics.colorspace.ColorSpaces
import java.io.ByteArrayOutputStream
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.withContext
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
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

    @Test
    fun trashViewModelPaginatesBeyondPageSizeUpdatesFilteredCountsAndDebouncesQueryOutsideMutex() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val base = fake()
        val folder = base.createFolder(ROOT_ID, "bulk-trash")

        val createdIds = (1..7).map { idx ->
            uploadText(base, folder.id, "trash-item-$idx.txt", "body-$idx").id
        }
        val deletedIds = (1..7).map { idx ->
            uploadText(base, folder.id, if (idx <= 5) "match-$idx.log" else "other-$idx.bin", "del-$idx").id
        }
        base.trashNodes(createdIds)
        base.deleteNodes(deletedIds)

        var listTrashCalls = 0
        var trashCountCalls = 0
        var limitCalls = 0
        var listDeletedCalls = 0
        val countingVault = object : SsyncVault by base {
            override fun listTrash(offset: UInt, limit: UInt): List<TrashItem> {
                listTrashCalls++
                return base.listTrash(offset, limit)
            }
            override fun trashCount(): ULong {
                trashCountCalls++
                return base.trashCount()
            }
            override fun versionHistoryLimit(): UInt {
                limitCalls++
                return base.versionHistoryLimit()
            }
            override fun listDeletedNodes(parent_id: String?, query: String?, offset: UInt, limit: UInt): List<DeletedNode> {
                listDeletedCalls++
                return base.listDeletedNodes(parent_id, query, offset, limit)
            }
        }

        val vm = TrashViewModel(countingVault, d, CoroutineScope(d), pageSize = 3, searchDebounceMs = 200L)
        vm.load()
        assertEquals(3, vm.ui.value.trashItems.size)
        assertEquals(7L, vm.ui.value.trashCount)
        assertTrue(vm.ui.value.hasMoreTrash)
        assertEquals(3, vm.ui.value.deletedItems.size)
        assertTrue(vm.ui.value.deletedCount >= 7L)
        assertTrue(vm.ui.value.hasMoreDeleted)

        // Paginate Trash across all 3 pages (3 + 3 + 1 = 7).
        vm.loadMoreTrash()
        assertEquals(6, vm.ui.value.trashItems.size)
        assertTrue(vm.ui.value.hasMoreTrash)
        vm.loadMoreTrash()
        assertEquals(7, vm.ui.value.trashItems.size)
        assertFalse(vm.ui.value.hasMoreTrash)

        val trashCallsBeforeTyping = listTrashCalls
        val countCallsBeforeTyping = trashCountCalls
        val limitCallsBeforeTyping = limitCalls
        val deletedCallsBeforeTyping = listDeletedCalls

        // Typing updates ui.deletedQuery synchronously before coroutine dispatch, and rapid typing debounces into 1 call.
        vm.onDeletedQueryChanged("m")
        assertEquals("m", vm.ui.value.deletedQuery)
        advanceTimeBy(50)
        vm.onDeletedQueryChanged("ma")
        assertEquals("ma", vm.ui.value.deletedQuery)
        advanceTimeBy(50)
        vm.onDeletedQueryChanged("match-")
        assertEquals("match-", vm.ui.value.deletedQuery)

        // Before 200ms debounce expires, zero listDeletedNodes calls were issued.
        assertEquals(deletedCallsBeforeTyping, listDeletedCalls)
        advanceTimeBy(210)
        advanceUntilIdle()

        // Exactly 1 listDeletedNodes call ran; listTrash / trashCount / versionHistoryLimit were NOT re-queried!
        assertEquals(deletedCallsBeforeTyping + 1, listDeletedCalls)
        assertEquals(trashCallsBeforeTyping, listTrashCalls)
        assertEquals(countCallsBeforeTyping, trashCountCalls)
        assertEquals(limitCallsBeforeTyping, limitCalls)

        assertEquals(3, vm.ui.value.deletedItems.size)
        assertTrue(vm.ui.value.hasMoreDeleted)

        // Load second page of filtered deleted items (3 + 2 = 5 matching items -> exact filtered count 5).
        vm.loadMoreDeleted()
        assertEquals(5, vm.ui.value.deletedItems.size)
        assertFalse(vm.ui.value.hasMoreDeleted)
        assertEquals(5L, vm.ui.value.deletedCount)

        // Non-matching filter reports accurate 0 filtered count.
        vm.setDeletedQuery("no-such-deleted-file")
        assertTrue(vm.ui.value.deletedItems.isEmpty())
        assertEquals(0L, vm.ui.value.deletedCount)
        assertFalse(vm.ui.value.hasMoreDeleted)
    }

    @Test
    fun fakeVaultStorageStatsHandlesTrashedOrDeletedThumbNodesAndRestoreNodeVersionMatchesCore() {
        val v = fake()
        val dirA = v.createFolder(ROOT_ID, "dir-a")
        val dirB = v.createFolder(ROOT_ID, "dir-b")
        val thumbBytes = byteArrayOf(1, 2, 3, 4, 5, 6, 7, 8)
        val raw = "image-v1".toByteArray(Charsets.UTF_8)
        val src = object : UploadByteSource {
            override fun len(): ULong = raw.size.toULong()
            override fun read(offset: ULong, len: UInt): ByteArray {
                val s = offset.toInt().coerceAtMost(raw.size)
                val e = (s + len.toInt()).coerceAtMost(raw.size)
                return raw.copyOfRange(s, e)
            }
        }
        val img = v.uploadStream(
            parent_id = dirA.id,
            relative_path = "shot.jpg",
            size = raw.size.toULong(),
            mtime_ms = 1_700_000_000_000L,
            policy = ConflictPolicy.Overwrite,
            source = src,
            thumb_jpeg = thumbBytes,
            mime = "image/jpeg",
        ).node

        // Populate thumbsFetched, then trash, restore, overwrite with null thumb, and delete: storage_stats() never crashes!
        assertNotNull(v.thumbnail(img.id))
        assertTrue(v.storage_stats().thumb_bytes >= thumbBytes.size.toULong())

        v.trashNodes(listOf(img.id))
        assertEquals(0uL, v.storage_stats().thumb_bytes)
        v.restoreTrashNodes(listOf(img.id))

        assertNotNull(v.thumbnail(img.id))
        uploadText(v, dirA.id, "shot.jpg", "image-v2-without-thumb")
        assertEquals(0uL, v.storage_stats().thumb_bytes)

        // Restoring an older version of a LIVE node after rename + move preserves (cur_parent, cur_name)!
        v.renameNode(img.id, "renamed-shot.jpg")
        v.moveNodes(listOf(img.id), dirB.id)
        val oldestSeq = v.listNodeVersions(img.id).last().versionSeq
        val restoredLive = v.restoreNodeVersion(img.id, oldestSeq)
        assertEquals(dirB.id, restoredLive.parent_id)
        assertEquals("renamed-shot.jpg", restoredLive.display_name)
        assertEquals("image-v1", String(v.read_file(img.id, 0uL, 1024u), Charsets.UTF_8))

        // Trashing a directory with nested children and restoring via restoreNodeVersion preserves all children!
        val album = v.createFolder(ROOT_ID, "trip-album")
        val child1 = uploadText(v, album.id, "day1.txt", "hello-day1")
        val sub = v.createFolder(album.id, "raw")
        val child2 = uploadText(v, sub.id, "day2.txt", "hello-day2")
        val albumSeq = v.listNodeVersions(album.id).first().versionSeq

        v.trashNodes(listOf(album.id))
        assertThrows(SsyncError.NotFound::class.java) { v.get_node(child1.id) }
        v.restoreNodeVersion(album.id, albumSeq)

        assertEquals("hello-day1", String(v.read_file(child1.id, 0uL, 1024u), Charsets.UTF_8))
        assertEquals("hello-day2", String(v.read_file(child2.id, 0uL, 1024u), Charsets.UTF_8))

        // Deleting a node whose thumb was fetched also keeps storage_stats() crash-free.
        val img2 = v.uploadStream(
            parent_id = dirA.id,
            relative_path = "temp.jpg",
            size = raw.size.toULong(),
            mtime_ms = 1_700_000_000_000L,
            policy = ConflictPolicy.Overwrite,
            source = src,
            thumb_jpeg = thumbBytes,
            mime = "image/jpeg",
        ).node
        assertNotNull(v.thumbnail(img2.id))
        v.deleteNodes(listOf(img2.id))
        assertEquals(0uL, v.storage_stats().thumb_bytes)
    }

    @Test
    fun versionHistoryDistinguishesPreviewErrorsDecodesImagesSafelyExportsAndPreservesLockedErrors() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val base = fake()
        val txt = uploadText(base, ROOT_ID, "notes.txt", "important-text")
        val pic = uploadText(base, ROOT_ID, "cover.png", "fake-png-bytes")

        var failReadsOffline = true
        val offlineVault = object : SsyncVault by base {
            override fun readNodeVersionRange(id: String, version_seq: ULong, offset: ULong, len: UInt): ByteArray {
                if (failReadsOffline) throw SsyncError.Network("offline")
                return base.readNodeVersionRange(id, version_seq, offset, len)
            }
        }

        // 1. Offline error on a .txt version must produce VersionPreviewState.Error, NEVER VersionPreviewState.Binary!
        val txtVm = VersionHistoryViewModel(offlineVault, VersionSubject.fromNode(txt), d, CoroutineScope(d))
        txtVm.load()
        val errPreview = txtVm.ui.value.preview
        assertTrue("Expected Error preview state but got $errPreview", errPreview is VersionPreviewState.Error)
        assertTrue((errPreview as VersionPreviewState.Error).error is SsyncError.Network)

        // Once back online, re-selecting loads text preview, and cancelAndWipe + bindSubject cleanly reloads.
        failReadsOffline = false
        txtVm.selectVersion(txtVm.ui.value.versions.first().versionSeq)
        assertEquals("important-text", (txtVm.ui.value.preview as VersionPreviewState.Text).content)
        txtVm.cancelAndWipe()
        assertEquals("", txtVm.ui.value.subject.nodeId)
        txtVm.bindSubject(VersionSubject.fromNode(txt))
        txtVm.load()
        assertEquals("important-text", (txtVm.ui.value.preview as VersionPreviewState.Text).content)

        // 2. Image version decodes into VersionPreviewState.Image via bounded in-memory decoder.
        val stubBitmap = object : ImageBitmap {
            override val width: Int = 64
            override val height: Int = 64
            override val config: ImageBitmapConfig = ImageBitmapConfig.Argb8888
            override val hasAlpha: Boolean = true
            override val colorSpace: ColorSpace = ColorSpaces.Srgb
            override fun prepareToDraw() = Unit
            override fun readPixels(buffer: IntArray, startX: Int, startY: Int, width: Int, height: Int, bufferOffset: Int, stride: Int) = Unit
        }
        val imgVm = VersionHistoryViewModel(
            vault = offlineVault,
            initialSubject = VersionSubject.fromNode(pic),
            io = d,
            scope = CoroutineScope(d),
            imageDecoder = { bytes -> if (bytes.isNotEmpty()) stubBitmap else null },
        )
        imgVm.load()
        val imgPreview = imgVm.ui.value.preview
        assertTrue(imgPreview is VersionPreviewState.Image)
        assertEquals(64, (imgPreview as VersionPreviewState.Image).bitmap.width)

        // 3. SAF export uses "wt" mode, uses captured nodeId even after vm.wipe(), and deletes partial doc on failure.
        val txtSeq = base.listNodeVersions(txt.id).first().versionSeq
        txtVm.wipe() // Simulate sheet closing before SAF picker result callback completes!
        var usedWtMode = false
        var deletedPartial = false
        val exportedBytes = ByteArrayOutputStream()
        exportVersionToSafDocument(
            nodeId = txt.id,
            versionSeq = txtSeq,
            openWriteTruncate = {
                usedWtMode = true
                exportedBytes
            },
            openWriteFallback = { error("should not need fallback when wt succeeds") },
            deletePartialDocument = { deletedPartial = true },
            exportStream = txtVm::exportVersionToStream,
        )
        assertTrue(usedWtMode)
        assertFalse(deletedPartial)
        assertEquals("important-text", String(exportedBytes.toByteArray(), Charsets.UTF_8))

        // Failure mid-export or empty nodeId deletes the partial/0-byte SAF document before rethrowing!
        var cleanedOnEmptyId = false
        try {
            exportVersionToSafDocument(
                nodeId = "",
                versionSeq = txtSeq,
                openWriteTruncate = { ByteArrayOutputStream() },
                openWriteFallback = { null },
                deletePartialDocument = { cleanedOnEmptyId = true },
                exportStream = txtVm::exportVersionToStream,
            )
            error("expected InvalidArgument")
        } catch (_: SsyncError.InvalidArgument) {
            // expected
        }
        assertTrue(cleanedOnEmptyId)

        var cleanedOnStreamFailure = false
        try {
            exportVersionToSafDocument(
                nodeId = txt.id,
                versionSeq = txtSeq,
                openWriteTruncate = { null }, // verify fallback openOutputStream(uri) is also tried
                openWriteFallback = { ByteArrayOutputStream() },
                deletePartialDocument = { cleanedOnStreamFailure = true },
                exportStream = { _, _, _ -> throw SsyncError.Network("connection reset") },
            )
            error("expected Network error")
        } catch (_: SsyncError.Network) {
            // expected
        }
        assertTrue(cleanedOnStreamFailure)

        // 4. Locked errors inside CommandFeedback context are NEVER swallowed to null by forPage().
        base.lock()
        val owner = Installation()
        val trashVm = TrashViewModel(base, d, CoroutineScope(d))
        txtVm.bindSubject(VersionSubject.fromNode(txt))
        withContext(CommandFeedback(owner, WindowAction.Mutate)) {
            trashVm.emptyAllTrash()
            txtVm.restoreToHead(txtSeq)
        }
        runCurrent()
        assertTrue(trashVm.ui.value.error?.isLocked() == true)
        assertTrue(txtVm.ui.value.error?.isLocked() == true)
    }
}
