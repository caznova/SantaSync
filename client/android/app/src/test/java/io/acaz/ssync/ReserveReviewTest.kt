package io.acaz.ssync

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Test

class ReserveReviewTest {
    @Test fun cachedPinnedThumbnailIsReadableAtReserve() {
        val core = fake()
        val photo = core.search("TOP_0001", 0u, 1u).single()
        core.set_pinned(photo.id, true)
        val thumb = core.thumbnail(photo.id)
        assertNotNull(thumb)
        core.set_space_reserve(Long.MAX_VALUE.toULong())
        val prefs = MemorySettings(minFreeBytes = GIB)
        val guarded = DownloadGuard(core, prefs)
        assertArrayEquals(thumb, guarded.thumbnail(photo.id))
    }

    @Test fun cachedRangeOfPartialFileIsReadableAtReserve() {
        val core = fake()
        val pdf = core.search("pdf", 0u, 1u).single()
        val firstBytes = core.read_file(pdf.id, 0u, 12u)
        assertEquals(LocalState.Partial, core.get_node(pdf.id).local)
        core.set_space_reserve(Long.MAX_VALUE.toULong())
        org.junit.Assert.assertThrows(SsyncError.NoSpace::class.java) { core.read_file(pdf.id, 65536u, 1u) }
        val prefs = MemorySettings(minFreeBytes = GIB)
        val guarded = DownloadGuard(core, prefs)
        guarded.open_file(pdf.id).use { assertArrayEquals(firstBytes, it.read(0u, 12u)) }
    }
}
