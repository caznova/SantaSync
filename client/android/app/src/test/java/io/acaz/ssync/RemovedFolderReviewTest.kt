package io.acaz.ssync

import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test

class RemovedFolderReviewTest {
    @OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)
    @Test fun openFolderDropsRowsWhenSyncRemovesItsAncestor() = runTest {
        val base = fake()
        val file = base.child(ROOT_ID, "readme.txt")
        val folder = file.copy(id = "f".repeat(32), name = "folder", kind = NodeKind.Dir)
        val row = file.copy(parent_id = folder.id)
        var visible = true
        val index = ObservedIndex(object : SsyncVault by base {
            override fun get_node(id: String): Node = if (visible && id == folder.id) folder else throw SsyncError.NotFound()
            override fun child_count(parent_id: String) = if (visible) 1uL else 0uL
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt) =
                if (visible && parent_id == folder.id && offset == 0u) listOf(row) else emptyList()
            override fun sync_now(): SyncResult {
                visible = false
                return SyncResult(2u, 1u, 0u, true)
            }
        })
        val model = BrowserViewModel(index, folder.id, StandardTestDispatcher(testScheduler))
        backgroundScope.launch { model.observePages() }
        runCurrent()
        assertEquals(listOf(row), model.ui.value.items)
        index.sync_now()
        runCurrent()
        assertTrue(model.ui.value.error is SsyncError.NotFound)
        assertTrue("synced window still offers a child of the removed folder", model.ui.value.items.isEmpty())
    }
}
