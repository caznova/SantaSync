package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Test

class ViewerBoundaryTest {
    @Test fun repeatedBoundaryChangesLeaveAnchorAndAnExplicitRetry() = runTest {
        val base = fake()
        val template = base.child(ROOT_ID, "readme.txt")
        val before = (0..PAGE_SIZE).map { i -> template.copy(id = i.toString(),
            mime = if (i >= PAGE_SIZE - 1) "image/jpeg" else "text/plain") }
        val anchor = before[PAGE_SIZE - 1]
        var stable = false
        var reads = 0
        val v = object : SsyncVault by base {
            override fun get_node(id: String) = anchor
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt): List<Node> {
                check(++reads < 30) { "unbounded restart" }
                // Alternate two legal views. A whole log page removed or restored the documents.
                val listing = if (!stable && reads % 2 == 0) before.takeLast(2) else before
                return listing.drop(offset.toInt()).take(limit.toInt())
            }
        }
        val vm = ViewerViewModel(v, anchor.id, io = StandardTestDispatcher(testScheduler))
        vm.load()
        val ui = vm.ui.value
        org.junit.Assert.assertTrue(ui.error is SsyncError.Cancelled)
        assertEquals(anchor.id, ui.items.getOrNull(ui.start)?.id)
        stable = true
        vm.load(selected = anchor.id)
        assertEquals(before.takeLast(2).map { it.id }, vm.ui.value.items.map { it.id })
    }

    @Test fun insertionWhileLookingBackDoesNotSkipPredecessor() = runTest {
        val base = fake()
        val template = base.child(ROOT_ID, "readme.txt")
        val before = (0..2 * PAGE_SIZE).map { i -> template.copy(id = i.toString(),
            mime = if (i in PAGE_SIZE - 1..PAGE_SIZE) "image/jpeg" else "text/plain") }
        val anchor = before[PAGE_SIZE]
        var listing = before
        val v = object : SsyncVault by base {
            override fun get_node(id: String) = anchor
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt): List<Node> {
                val rows = listing.drop(offset.toInt()).take(limit.toInt())
                listing = listOf(template) + before
                return rows
            }
        }
        val vm = ViewerViewModel(v, anchor.id, io = StandardTestDispatcher(testScheduler))
        vm.load(PAGE_SIZE + PAGE_SIZE / 2)
        assertEquals(listOf(before[PAGE_SIZE - 1].id, anchor.id), vm.ui.value.items.map { it.id })
        assertEquals(anchor.id, vm.ui.value.items[vm.ui.value.start].id)
    }
}
