package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test

class BreadcrumbWindowTest {
    @Test fun deepFolderNeverRequestsUnboundedAncestors() = runTest {
        val base = fake()
        val dir = base.child(ROOT_ID, FakeVault.BIG_FOLDER)
        val v = object : SsyncVault by base {
            override fun get_node(id: String) = dir.copy(id = id, parent_id = (id.toInt() - 1).toString())
            override fun ancestors(id: String): List<Node> = error("unbounded ancestor call")
            override fun child_count(parent_id: String) = 0uL
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt) = emptyList<Node>()
        }
        val model = BrowserViewModel(v, "10000", StandardTestDispatcher(testScheduler))
        model.load()
        assertEquals("9999", model.ui.value.crumbs.last().id)
        assertTrue(model.ui.value.crumbs.size <= 8)
    }
}
