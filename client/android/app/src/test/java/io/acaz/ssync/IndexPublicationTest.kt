package io.acaz.ssync

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test

class IndexPublicationTest {
    @OptIn(ExperimentalCoroutinesApi::class)
    @Test fun passiveBrowsersReloadTheirBoundedPageAfterAnotherCallSyncs() = runTest {
        val base = fake()
        val row = base.child(ROOT_ID, "readme.txt")
        var visible = false
        val core = object : SsyncVault by base {
            override fun sync_now() = SyncResult(1u, 0u, 0u, false)
            override fun child_count(parent_id: String) = if (visible) 1uL else 0uL
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt) =
                if (visible && offset == 0u) listOf(row) else emptyList()
        }
        val index = ObservedIndex(core)
        val windows = List(2) { BrowserViewModel(index, io = StandardTestDispatcher(testScheduler)) }
        windows.forEach { backgroundScope.launch { it.observePages() } }
        runCurrent()
        assertTrue(windows.all { it.ui.value.items.isEmpty() })
        visible = true // an already-applied page; this sync does not report it as changed
        index.sync_now()
        runCurrent()
        windows.forEach { assertEquals(listOf(row), it.ui.value.items) }
    }

    @Test fun noChangeSyncSignalsEveryObserverButOldInstallationCannotSignal() {
        val owner = Installation()
        var forget = false
        val core = object : SsyncVault by fake() {
            override fun sync_now(): SyncResult {
                if (forget) owner.retire()
                return SyncResult(0u, 0u, 0u, false)
            }
        }
        val index = ObservedIndex(core, owner)
        val before = index.invalidations.value
        index.sync_now()
        assertNotEquals(before, index.invalidations.value)
        val refreshed = index.invalidations.value
        forget = true
        index.sync_now()
        assertEquals(refreshed, index.invalidations.value)
    }
}
