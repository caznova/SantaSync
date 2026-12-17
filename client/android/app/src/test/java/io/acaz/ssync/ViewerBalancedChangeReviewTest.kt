package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class ViewerBalancedChangeReviewTest {
    @Test fun nextPhotoMovedAcrossUnchangedBoundaryIsStillReachable() = runTest {
        val base = fake()
        val template = base.child(ROOT_ID, "readme.txt")
        val before = (0..PAGE_SIZE).map { index ->
            val name = "row-%03d".format(java.util.Locale.ROOT, index)
            template.copy(id = "%032x".format(index + 1), name = name, display_name = name,
                mime = if (index == 0 || index == PAGE_SIZE) "image/jpeg" else "text/plain")
        }
        val anchor = before.first()
        val successor = before.last()
        // One applied page removes document 100 and renames the next photo to take its place.
        // Row 199 still straddles both reads. The photo stays the successor in BOTH views.
        val newName = before[100].name
        val after = before.dropLast(1).toMutableList().apply {
            this[100] = successor.copy(name = newName, display_name = newName)
        }
        var first = true
        val vault = object : SsyncVault by base {
            override fun get_node(id: String) = anchor
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean,
                                       offset: UInt, limit: UInt): List<Node> {
                val rows = if (first) before else after
                first = false
                return rows.drop(offset.toInt()).take(limit.toInt())
            }
        }
        val vm = ViewerViewModel(vault, anchor.id, io = StandardTestDispatcher(testScheduler))
        vm.load()
        vm.near(anchor.id)
        assertNull(vm.ui.value.error)
        assertEquals(listOf(anchor.id, successor.id), vm.ui.value.items.map { it.id })
    }
}
