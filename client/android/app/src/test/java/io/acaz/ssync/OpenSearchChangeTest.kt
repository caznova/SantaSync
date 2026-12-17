package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test

class OpenSearchChangeTest {
    @Test fun committedPageInAnInterruptedSyncInvalidatesAnOpenEmptySearch() = runTest {
        val base = fake()
        val match = base.child(ROOT_ID, "readme.txt")
        var visible = false
        val index = ObservedIndex(object : SsyncVault by base {
            override fun search(query: String, offset: UInt, limit: UInt) = if (visible) listOf(match) else emptyList()
            override fun sync_now(): SyncResult {
                visible = true
                throw SsyncError.Network("next page unavailable")
            }
        })
        val vm = SearchViewModel(index, StandardTestDispatcher(testScheduler), backgroundScope)
        vm.setQuery(match.name)
        assertEquals(emptyList<Node>(), vm.ui.value.results)
        assertThrows(SsyncError.Network::class.java) { index.sync_now() }
        testScheduler.runCurrent()
        assertEquals("still showing an empty query after a sync committed a match", listOf(match), vm.ui.value.results)
    }
}
