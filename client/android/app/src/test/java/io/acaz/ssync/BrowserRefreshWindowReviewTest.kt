package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test

class BrowserRefreshWindowReviewTest {
    @Test fun refreshingAnAlreadyOpenSecondWindowShowsRowsAppliedByTheFirst() = runTest {
        val base = fake()
        val row = base.child(ROOT_ID, "readme.txt")
        var applied = false
        val core = object : SsyncVault by base {
            override fun child_count(parent_id: String) = if (applied) 1uL else 0uL
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt) =
                if (applied && offset == 0u && limit > 0u) listOf(row) else emptyList()
            override fun sync_now(): SyncResult {
                val changed = !applied
                applied = true
                return SyncResult(1u, if (changed) 1u else 0u, 0u, changed)
            }
        }
        val vault = ObservedIndex(core)
        val d = StandardTestDispatcher(testScheduler)
        val a = BrowserViewModel(vault, io = d)
        val b = BrowserViewModel(vault, io = d)
        a.load(); b.load()
        a.sync()
        assertEquals(listOf(row), a.ui.value.items)
        assertEquals(1uL, vault.child_count(ROOT_ID))
        b.sync() // second pull-to-refresh; this sync itself has no new log records
        assertEquals("pulling in the second window still shows an empty folder", listOf(row), b.ui.value.items)
    }
}
