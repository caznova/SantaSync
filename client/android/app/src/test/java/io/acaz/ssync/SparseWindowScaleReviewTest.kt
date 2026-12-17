package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class SparseWindowScaleReviewTest {
    @Test fun settlingTheOpeningPhotoDoesNotRescanHalfAMillionNonmediaSiblings() = runTest {
        val base = fake()
        val document = base.child(ROOT_ID, "readme.txt")
        fun row(i: Int) = document.copy(id = i.toString(16).padStart(32, '0'),
            mime = if (i == 1) "image/jpeg" else "text/plain")
        var pages = 0
        val v = object : SsyncVault by base {
            override fun get_node(id: String) = row(1)
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt): List<Node> {
                assertTrue(limit <= PAGE_SIZE.toUInt())
                pages++
                val first = offset.toInt() + 1
                return (first until minOf(500_002, first + limit.toInt())).map(::row)
            }
        }
        val m = ViewerViewModel(v, row(1).id, io = StandardTestDispatcher(testScheduler))
        m.load(0)
        assertEquals(listOf(row(1).id), m.ui.value.items.map { it.id })
        val opening = pages
        // The pager's initial settledPage effect does this even when the user never swipes.
        m.near(row(1).id)
        assertEquals("second full scan without a navigation or sync", opening, pages)
    }

    @Test fun reverseScrollingIndividualPinsIsPagedRatherThanFetchingAPagePerRow() = runTest {
        val base = fake()
        val template = base.child(ROOT_ID, "readme.txt")
        val total = 100_000
        var calls = 0
        val v = object : SsyncVault by base {
            override fun pin_count() = total.toULong()
            override fun list_pins(offset: UInt, limit: UInt): List<PinInfo> {
                assertTrue(limit.toInt() <= PAGE_SIZE)
                calls++
                return (offset.toInt() until minOf(total, offset.toInt() + limit.toInt())).map {
                    PinInfo(template.copy(id = (it+1).toString(16).padStart(32, '0')), 1u, 10u, 1u, 10u)
                }
            }
        }
        val m = OfflineViewModel(v, MemorySettings(), StandardTestDispatcher(testScheduler))
        m.load(); m.around(total - 5, total - 1)
        assertEquals(total, m.ui.value.count)
        assertEquals(total.toString(16).padStart(32, '0'), m.ui.value.pins.last().node.id)
        val before = calls
        val initial = m.ui.value.offset
        for (first in initial - 1 downTo initial - PAGE_SIZE) {
            m.around(first, first + 4)
            val ui = m.ui.value
            assertEquals((first+1).toString(16).padStart(32, '0'), ui.pins[first-ui.offset].node.id)
            assertTrue(ui.pins.size <= PAGE_SIZE)
        }
        assertTrue("reverse scroll by one page issued ${calls-before} full list_pins calls", calls - before < PAGE_SIZE)
    }
}
