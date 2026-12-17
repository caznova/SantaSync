package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ViewerSnapshotReviewTest {
    @Test fun newSiblingDuringPageScanDoesNotDuplicateAPagerKey() = runTest {
        val base = fake()
        val media = base.child(base.child(ROOT_ID, "วิดีโอ").id, "motion.mp4")
        fun row(i: Int) = media.copy(id = "%032x".format(i + 1), mime = if (i >= PAGE_SIZE - 1) "video/mp4" else "text/plain")
        val selected = row(PAGE_SIZE - 1)
        val v = object : SsyncVault by base {
            override fun get_node(id: String) = selected
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt): List<Node> {
                // The selected row was the last of page one. A sync inserts one preceding it before page two.
                val first = if (offset == 0u) 0 else offset.toInt() - 1
                return (first until minOf(PAGE_SIZE + 1, first + limit.toInt())).map(::row)
            }
        }
        val vm = ViewerViewModel(v, selected.id, io = StandardTestDispatcher(testScheduler))
        // A stale browser index is explicitly supported; the initial slice starts at zero.
        vm.load(0)
        val ids = vm.ui.value.items.map { it.id }
        assertEquals("duplicate stable keys in HorizontalPager", ids.distinct(), ids)
    }

    @Test fun selectedFileNoLongerMediaNeverPublishesAnInvalidInitialPage() = runTest {
        val base = fake()
        val media = base.child(base.child(ROOT_ID, "วิดีโอ").id, "motion.mp4")
        val document = media.copy(mime = "text/plain")
        val v = object : SsyncVault by base {
            override fun get_node(id: String) = media
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt) =
                listOf(document, media.copy(id = "000000000000000000000000000000ff"))
        }
        val vm = ViewerViewModel(v, media.id, io = StandardTestDispatcher(testScheduler))
        vm.load(0)
        val ui = vm.ui.value
        assertTrue("pager initialPage=${ui.start}, items=${ui.items.size}", ui.items.isEmpty() || ui.start in ui.items.indices)
    }
}
