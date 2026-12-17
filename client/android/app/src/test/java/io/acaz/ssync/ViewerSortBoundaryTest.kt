package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ViewerSortBoundaryTest {
    @Test fun sameBoundaryIdWithDifferentSortValueRequiresRetry() = runTest {
        val base = fake()
        val template = base.child(ROOT_ID, "readme.txt")
        val rows = (0..PAGE_SIZE).map { i -> template.copy(id = i.toString(), size = (i * 2).toULong(),
            mime = if (i == 0 || i == PAGE_SIZE) "image/jpeg" else "text/plain") }
        val vault = object : SsyncVault by base {
            override fun get_node(id: String) = rows.first()
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt): List<Node> {
                val page = rows.drop(offset.toInt()).take(limit.toInt())
                return if (offset == 0u) page else page.mapIndexed { i, n -> if (i == 0) n.copy(size = n.size + 1u) else n }
            }
        }
        val vm = ViewerViewModel(vault, rows.first().id, SortKey.Size, io = StandardTestDispatcher(testScheduler))
        vm.load()
        assertTrue("same ID isn't the same sorted boundary", vm.ui.value.error is SsyncError.Cancelled)
        assertEquals(rows.first().id, vm.ui.value.items[vm.ui.value.start].id)
    }
}
