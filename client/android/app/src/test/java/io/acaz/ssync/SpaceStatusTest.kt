package io.acaz.ssync

import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Test

class SpaceStatusTest {
    @Test fun optionalSpaceEstimateCannotPreventTheRequiredRetry() {
        val base = fake(); var attempts = 0; var evictions = 0
        val v = object : SsyncVault by base {
            override fun read_file(id: String, offset: ULong, len: UInt): ByteArray {
                if (++attempts == 1) throw SsyncError.NoSpace()
                return byteArrayOf(1)
            }
            override fun evict_cache(bytes_to_free: ULong): ULong { evictions++; return bytes_to_free }
        }
        val guarded = DownloadGuard(v, MemorySettings()) { throw IllegalArgumentException("statfs unavailable") }
        assertArrayEquals(byteArrayOf(1), guarded.read_file("file", 0u, 1u))
        assertEquals(1, evictions)
    }

    @Test fun changingReserveClearsOldRefusal() = runBlocking {
        val settings = MemorySettings(pausedForSpace = true)
        val model = StorageViewModel(fake(), settings, { GIB })
        model.setMinFree(GIB / 2)
        assertFalse(model.ui.value.paused)
    }

    @Test fun inventoryDoesNotClearOldRefusal() {
        val core = fake()
        val settings = MemorySettings(pausedForSpace = true)
        DownloadGuard(core, settings).pin_download_step(0u)
        assertTrue(settings.pausedForSpace)
    }

    @Test fun readWhichCanProceedClearsOldRefusal() {
        val core = fake(); val doc = core.child(ROOT_ID, "readme.txt")
        val settings = MemorySettings(pausedForSpace = true)
        DownloadGuard(core, settings).read_file(doc.id, 0u, 1u)
        assertFalse(settings.pausedForSpace)
    }
}
