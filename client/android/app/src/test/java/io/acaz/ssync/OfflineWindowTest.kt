package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test

class OfflineWindowTest {
    @Test fun individualPinsHaveABoundedBackingWindow() = runTest {
        val v = fake()
        val folder = v.child(ROOT_ID, FakeVault.BIG_FOLDER)
        val nodes = v.list_children(folder.id, SortKey.Name, false, 0u, 1000u)
        for (n in nodes) v.set_pinned(n.id, true)
        val model = OfflineViewModel(v, MemorySettings(), StandardTestDispatcher(testScheduler))
        model.load()
        assertTrue("all pins were marshalled", model.ui.value.pins.size <= PAGE_SIZE + 32)
        assertEquals(nodes.first().id, model.ui.value.pins.first().node.id)
        assertEquals(nodes.size, model.ui.value.count)
        model.around(999, 999)
        assertEquals(nodes.last().id, model.ui.value.pins[999 - model.ui.value.offset].node.id)
        model.around(0, 4)
        assertEquals(0, model.ui.value.offset)
    }
}
