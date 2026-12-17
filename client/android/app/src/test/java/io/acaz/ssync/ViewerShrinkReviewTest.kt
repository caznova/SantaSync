package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Test

class ViewerShrinkReviewTest {
    @Test fun removingADocumentDoesNotStrandTheNextPhotoAcrossAPageBoundary() = runTest {
        val base = fake()
        val photo = base.child(base.child(ROOT_ID, "วิดีโอ").id, "motion.mp4")
        val before = (0..PAGE_SIZE).map { i -> photo.copy(id = "%032x".format(i + 1),
            mime = if (i >= PAGE_SIZE - 1) "image/jpeg" else "text/plain") }
        val anchor = before[PAGE_SIZE - 1]
        val successor = before.last()
        var listing = before
        val vault = object : SsyncVault by base {
            override fun get_node(id: String) = listing.single { it.id == id }
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt): List<Node> {
                val page = listing.drop(offset.toInt()).take(limit.toInt())
                // The sync commits after this read. Both photos survive, still adjacent in the same order.
                listing = before.drop(1)
                return page
            }
        }
        val viewer = ViewerViewModel(vault, anchor.id, io = StandardTestDispatcher(testScheduler))
        viewer.load()
        viewer.near(anchor.id)
        assertEquals(listOf(anchor.id, successor.id), viewer.ui.value.items.map { it.id })
    }
}
