package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Test

class SessionWindowReviewTest {
    @Test fun allActivityRootsFollowTheProcessSession() = runTest {
        val gate = SessionGate(fake(), MemorySessionKeyStore())
        val d = StandardTestDispatcher(testScheduler)
        val first = AppViewModel(gate, d)
        val second = AppViewModel(gate, d)
        first.refresh()
        second.refresh()
        assertEquals(VaultState.Unlocked, first.state.value)
        second.lock()
        testScheduler.runCurrent()
        assertEquals(VaultState.Locked, second.state.value)
        assertEquals("an existing activity must not retain its unlocked UI", VaultState.Locked, first.state.value)
    }

    @Test fun alreadyLocalSnapshotRangeDoesNotRequireACurrentListingRow() {
        val base = fake()
        val file = base.search("readme.txt", 0u, 1u).single()
        val content = base.read_file(file.id, 0u, file.size.toUInt())
        var visible = true
        val core = object : SsyncVault by base {
            override fun get_node(id: String): Node {
                if (!visible && id == file.id) throw SsyncError.NotFound()
                return base.get_node(id)
            }
        }
        val prefs = MemorySettings(minFreeBytes = GIB)
        val guarded = DownloadGuard(core, prefs)
        guarded.open_file(file.id).use { reader ->
            VerifiedInput(reader).finish()
            visible = false // Sync removed the listing row; the versioned reader is still valid.
            assertArrayEquals(content, reader.read(0u, file.size.toUInt()))
        }
    }
}
