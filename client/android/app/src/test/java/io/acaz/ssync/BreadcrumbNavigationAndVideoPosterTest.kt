package io.acaz.ssync

import coil3.fetch.SourceFetchResult
import coil3.request.Options
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class BreadcrumbNavigationAndVideoPosterTest {
    private sealed interface Entry {
        data class Browser(val folderId: String) : Entry
        data object Search : Entry
    }

    private class FakeStack(initial: List<Entry>) : BreadcrumbStackNavigator {
        val entries = initial.toMutableList()

        override fun currentBrowserFolderId(): String? = (entries.lastOrNull() as? Entry.Browser)?.folderId
        override fun previousBrowserFolderId(): String? =
            (entries.getOrNull(entries.lastIndex - 1) as? Entry.Browser)?.folderId
        override fun hasPreviousEntry(): Boolean = entries.size > 1
        override fun pop(): Boolean {
            if (entries.size <= 1) return false
            entries.removeAt(entries.lastIndex)
            return true
        }
        override fun replaceToHome() {
            entries.clear()
            entries += Entry.Browser(ROOT_ID)
        }
        override fun pushFolder(folderId: String) {
            if (currentBrowserFolderId() != folderId) {
                entries += Entry.Browser(folderId)
            }
        }
    }

    @Test
    fun homeBreadcrumbPopsAllNestedFoldersInSingleTap() {
        val stack = FakeStack(
            listOf(
                Entry.Browser(ROOT_ID),
                Entry.Browser("folder_a"),
                Entry.Browser("folder_b"),
                Entry.Browser("folder_c"),
            ),
        )
        stack.navigateToBreadcrumb(ROOT_ID)
        assertEquals(listOf(Entry.Browser(ROOT_ID)), stack.entries)
    }

    @Test
    fun homeBreadcrumbPopsThroughSearchRouteBackToRoot() {
        val stack = FakeStack(
            listOf(
                Entry.Browser(ROOT_ID),
                Entry.Search,
                Entry.Browser("deep_folder"),
            ),
        )
        stack.navigateToBreadcrumb(ROOT_ID)
        assertEquals(listOf(Entry.Browser(ROOT_ID)), stack.entries)
    }

    @Test
    fun ancestorBreadcrumbPopsToExistingAncestorOrReplacesDirectJump() {
        val pushed = FakeStack(
            listOf(
                Entry.Browser(ROOT_ID),
                Entry.Browser("folder_a"),
                Entry.Browser("folder_b"),
                Entry.Browser("folder_c"),
            ),
        )
        pushed.navigateToBreadcrumb("folder_a")
        assertEquals(
            listOf(Entry.Browser(ROOT_ID), Entry.Browser("folder_a")),
            pushed.entries,
        )

        val jumped = FakeStack(
            listOf(
                Entry.Browser(ROOT_ID),
                Entry.Browser("folder_c"),
            ),
        )
        jumped.navigateToBreadcrumb("folder_a")
        assertEquals(
            listOf(Entry.Browser(ROOT_ID), Entry.Browser("folder_a")),
            jumped.entries,
        )
    }

    @Test
    fun vaultImageKeyerDistinguishesVideoPosterAndPrefersSealedThumbWhenPresent() = runTest {
        val v = fake()
        val mp4 = v.child(v.child(ROOT_ID, "วิดีโอ").id, "motion.mp4")
        val keyer = VaultImageKeyer()
        val opts = Options(android.content.ContextWrapper(null))
        val kRegular = keyer.key(WindowImage(v, VaultImage(mp4.id, isVideo = false)), opts)
        val kVideo = keyer.key(WindowImage(v, VaultImage(mp4.id, isVideo = true)), opts)
        assertNotEquals(kRegular, kVideo)

        val res = VaultImageFetcher(v, VaultImage(mp4.id, isVideo = true)).fetch()
        assertTrue("Expected sealed thumbnail fast-path SourceFetchResult, got $res", res is SourceFetchResult)
    }
}
