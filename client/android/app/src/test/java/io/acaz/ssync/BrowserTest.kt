package io.acaz.ssync

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
class BrowserTest {
    private fun vm(v: SsyncVault, id: String, d: kotlinx.coroutines.test.TestDispatcher, page: Int = 200) =
        BrowserViewModel(v, id, d, kotlinx.coroutines.CoroutineScope(d), page)

    @Test
    fun bigFolderIsPagedNotLoadedAtOnce() = runTest {
        val v = fake()
        val big = v.child(ROOT_ID, FakeVault.BIG_FOLDER)
        val m = vm(v, big.id, StandardTestDispatcher(testScheduler))
        m.load()
        assertEquals(5000L, m.ui.value.total)
        assertEquals(200, m.ui.value.items.size)
        assertFalse(m.ui.value.endReached)
        val seen = mutableSetOf<String>()
        while (true) {
            val s = m.ui.value
            assertTrue(s.items.size <= PAGE_SIZE + 32)
            seen.addAll(s.items.map { it.id })
            if (s.endReached) break
            m.loadMore()
        }
        assertEquals(5000, seen.size)
        val end = m.ui.value
        m.loadMore()
        assertEquals(end, m.ui.value)
    }

    @Test
    fun foldersComeFirstAndSortFlips() = runTest {
        val v = fake()
        val m = vm(v, ROOT_ID, StandardTestDispatcher(testScheduler))
        m.load()
        val kinds = m.ui.value.items.map { it.kind }
        assertEquals(kinds.sortedBy { it == NodeKind.File }, kinds)
        m.setSort(SortKey.Name, true)
        val names = m.ui.value.items.filter { it.kind == NodeKind.Dir }.map { it.display_name }
        assertEquals(names.sortedDescending(), names)
        assertTrue(m.ui.value.descending)
    }

    @Test
    fun sortBySizeAndDateTakenInsideFolder() = runTest {
        val v = fake()
        val big = v.child(ROOT_ID, FakeVault.BIG_FOLDER)
        val m = vm(v, big.id, StandardTestDispatcher(testScheduler))
        m.load()
        m.setSort(SortKey.Size, true)
        val sizes = m.ui.value.items.map { it.size }
        assertEquals(sizes.sortedDescending(), sizes)
        m.setSort(SortKey.TakenAt, false)
        val t = m.ui.value.items.map { it.taken_at_ms }
        assertEquals(t.sorted(), t)
        assertEquals(SortKey.TakenAt, m.ui.value.sort)
        assertEquals(200, m.ui.value.items.size)
    }

    @Test
    fun breadcrumbAndNestedFolderWithThaiNames() = runTest {
        val v = fake()
        val pics = v.child(ROOT_ID, "ภาพถ่าย")
        val y = v.child(pics.id, "2024")
        val deep = v.child(y.id, "เชียงใหม่ ดอยอินทนนท์")
        val m = vm(v, deep.id, StandardTestDispatcher(testScheduler))
        m.load()
        assertEquals(listOf("ภาพถ่าย", "2024"), m.ui.value.crumbs.map { it.display_name })
        assertEquals(12, m.ui.value.items.size)
    }

    @Test
    fun pinStateToggleAndInherited() = runTest {
        val v = fake()
        val pics = v.child(ROOT_ID, "ภาพถ่าย")
        val m = vm(v, ROOT_ID, StandardTestDispatcher(testScheduler))
        m.load()
        val node = m.ui.value.items.first { it.id == pics.id }
        assertEquals(PinState.None, node.pin)
        assertEquals(true, m.togglePin(node))
        assertEquals(PinState.Pinned, m.ui.value.items.first { it.id == pics.id }.pin)
        assertEquals(false, m.togglePin(m.ui.value.items.first { it.id == pics.id }))
        assertEquals(PinState.None, m.ui.value.items.first { it.id == pics.id }.pin)
        // a file inside a pinned folder is Inherited and cannot be toggled on its own
        v.set_pinned(pics.id, true)
        val inner = vm(v, pics.id, StandardTestDispatcher(testScheduler))
        inner.load()
        val f = inner.ui.value.items.first { it.kind == NodeKind.File }
        assertEquals(PinState.Inherited, f.pin)
        assertNull(inner.togglePin(f))
        assertEquals(PinState.Pinned, v.get_node(pics.id).pin)
    }

    @Test
    fun errorIsSurfacedAndLockedDetected() = runTest {
        var fail: SsyncError? = SsyncError.Network("down")
        val v = fake { if (it == "list_children") fail else null }
        val m = vm(v, ROOT_ID, StandardTestDispatcher(testScheduler))
        m.load()
        assertTrue(m.ui.value.error is SsyncError.Network)
        fail = null
        m.load()
        assertNull(m.ui.value.error)
        assertTrue(m.ui.value.items.isNotEmpty())
        fail = SsyncError.Locked()
        m.load()
        assertTrue(m.ui.value.error!!.isLocked())
    }

    @Test
    fun syncReloadsOnlyWhenChanged() = runTest {
        val v = fake()
        val m = vm(v, ROOT_ID, StandardTestDispatcher(testScheduler))
        m.load()
        m.sync()
        assertFalse(m.ui.value.syncing)
        assertNull(m.ui.value.error)
        val f = fake { if (it == "sync_now") SsyncError.Unauthorized() else null }
        val m2 = vm(f, ROOT_ID, StandardTestDispatcher(testScheduler))
        m2.sync()
        assertTrue(m2.ui.value.error is SsyncError.Unauthorized)
    }
}

@OptIn(ExperimentalCoroutinesApi::class)
class SearchTest {
    @Test
    fun thaiAndEnglishNameSearchWithPaging() = runTest {
        val v = fake()
        val d = StandardTestDispatcher(testScheduler)
        val m = SearchViewModel(v, d, kotlinx.coroutines.CoroutineScope(d), 50)
        m.setQuery("เชียงใหม่")
        assertTrue(m.ui.value.results.any { it.display_name.startsWith("เชียงใหม่") })
        m.setQuery("img_00")
        assertEquals(50, m.ui.value.results.size)
        assertFalse(m.ui.value.endReached)
        while (!m.ui.value.endReached) m.loadMore()
        assertEquals(m.ui.value.results.size, m.ui.value.results.map { it.id }.toSet().size)
        assertTrue(m.ui.value.results.size > 100)
        m.setQuery("2024 ภาพ")
        assertTrue(m.ui.value.results.isEmpty())
        m.setQuery("   ")
        assertTrue(m.ui.value.results.isEmpty())
    }

    @Test
    fun searchNeverMatchesFileContents() = runTest {
        val v = fake()
        val d = StandardTestDispatcher(testScheduler)
        val m = SearchViewModel(v, d, kotlinx.coroutines.CoroutineScope(d))
        m.setQuery("read only") // text inside readme.txt; the name is readme.txt
        assertTrue(m.ui.value.results.isEmpty())
        m.setQuery("readme")
        assertEquals(1, m.ui.value.results.size)
    }
}
