package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Test

class SearchSnapshotTest {
    @Test fun overlappingReadsNeverPublishARepeatedSearchResult() = runTest {
        val base = fake(); val row = base.child(ROOT_ID, "readme.txt")
        val v = object : SsyncVault by base {
            override fun search(query: String, offset: UInt, limit: UInt) =
                (if (offset == 0u) listOf("a", "b", "c") else listOf("c", "d")).map { row.copy(id = it) }
        }
        val vm = SearchViewModel(v, StandardTestDispatcher(testScheduler), pageSize = 3)
        vm.setQuery("file"); vm.loadMore()
        val ids = vm.ui.value.results.map { it.id }
        assertEquals(ids.distinct(), ids)
    }
}
