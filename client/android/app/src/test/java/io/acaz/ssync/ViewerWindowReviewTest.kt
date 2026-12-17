package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ViewerWindowReviewTest {
    @Test fun nextPhotoAfterNonMediaGapIsReachable() = runTest {
        val base = fake()
        val photo = base.search("TOP_0001", 0u, 1u).single()
        val a = photo.copy(parent_id = ROOT_ID, id = "a", display_name = "000.jpg")
        val b = photo.copy(parent_id = ROOT_ID, id = "b", display_name = "zzz.jpg")
        val end = PAGE_SIZE + 10
        val vault = object : SsyncVault by base {
            override fun get_node(id: String) = when (id) { a.id -> a; b.id -> b; else -> base.get_node(id) }
            override fun child_count(parent_id: String) = (end + 1).toULong()
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt): List<Node> {
                assertTrue("neighbour scan must stay paged", limit <= 2u * PAGE_SIZE.toUInt())
                return (offset.toInt() until minOf(end + 1, offset.toInt() + limit.toInt())).map { i ->
                    when (i) {
                        0 -> a
                        end -> b
                        else -> photo.copy(parent_id = ROOT_ID, id = "text$i", mime = "text/plain", display_name = "notes$i.txt")
                    }
                }
            }
        }
        val model = ViewerViewModel(vault, a.id, io = StandardTestDispatcher(testScheduler))
        model.load(0)
        model.near(a.id)
        val ui = model.ui.value
        assertEquals(a.id, ui.items[ui.start].id)
        assertTrue("the next photo is unreachable from the pager: ${ui.items.map { it.id }}", ui.items.any { it.id == b.id })
    }
}
