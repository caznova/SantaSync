package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Test

class SearchShrinkReviewTest {
    @Test fun scrollingBackAfterLargeRemovalDoesNotPublishAnEmptySearchWithThousandsOfRows() = runTest {
        val base = fake()
        val template = base.child(ROOT_ID, "readme.txt")
        var count = 50_000
        val vault = object : SsyncVault by base {
            override fun search(query: String, offset: UInt, limit: UInt): List<Node> {
                require(limit <= PAGE_SIZE.toUInt())
                return (offset.toInt() until minOf(count, offset.toInt() + limit.toInt())).map { i ->
                    template.copy(id = "%032x".format(i + 1), name = "leaf$i", display_name = "leaf$i")
                }
            }
        }
        val vm = SearchViewModel(vault, StandardTestDispatcher(testScheduler))
        vm.setQuery("leaf")
        for (index in PAGE_SIZE until count step PAGE_SIZE) vm.around(index)
        // The sentinel after the last real row now observes EOF. Then sync hides one
        // large matching subtree; one visible result from another folder remains.
        vm.around(count)
        count = 1
        vm.around(49_000)
        val ui = vm.ui.value
        assertEquals("confirmed shorter result should relocalize the viewport, not label a nonempty search empty",
            listOf("leaf0"), ui.results.map { it.name })
        assertEquals(1, ui.discovered)
    }
}
