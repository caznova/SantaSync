package io.acaz.ssync

import org.junit.Assert.*
import org.junit.Test

class DownloadAdmissionTest {
    @Test fun refusedMissEvictsOnceThenRetriesTheSameCall() {
        val base = fake()
        val image = base.child(base.child(ROOT_ID, "ภาพถ่าย").id, "TOP_0001.jpg")
        var evictions = 0
        var misses = 0
        var full = true
        base.failure = { if (full && (it == "thumbnail" || it == "read_file")) { misses++; SsyncError.NoSpace() } else null }
        val vault = object : SsyncVault by base {
            override fun evict_cache(bytes_to_free: ULong): ULong { evictions++; return 0uL }
        }
        val settings = MemorySettings(minFreeBytes = MIB)
        val guarded = DownloadGuard(vault, settings)
        assertThrows(SsyncError.NoSpace::class.java) { guarded.thumbnail(image.id) }
        guarded.open_file(image.id).use { r ->
            assertThrows(SsyncError.NoSpace::class.java) { r.read(0u, 10u) }
            assertThrows(SsyncError.NoSpace::class.java) { r.read_next(10u) }
        }
        assertEquals(3, evictions)
        assertEquals(6, misses)
        assertTrue(settings.pausedForSpace)
        assertEquals(LocalState.None, base.get_node(image.id).local)
        // A complete local file is still readable.
        full = false
        base.read_file(image.id, 0u, image.size.toUInt())
        guarded.open_file(image.id).use { assertEquals(1, it.read_next(1u).size) }
    }

    @Test fun overtakenRetriesButOrdinaryFailuresDoNot() {
        var calls = 0
        var retries = 0
        val value = retryOvertaken(onRetry = { retries++ }) {
            if (++calls <= 2) throw SsyncError.Cancelled()
            42
        }
        assertEquals(42, value); assertEquals(2, retries)
        assertThrows(SsyncError.Corrupt::class.java) {
            retryOvertaken(onRetry = { fail("integrity failure was retried") }) { throw SsyncError.Corrupt("invalid") }
        }
    }
}
