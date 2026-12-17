package io.acaz.ssync

import org.junit.Assert.*
import org.junit.Test

class PolicyTest {
    private fun filled(): Triple<FakeVault, Node, Node> {
        val v = fake()
        val docs = v.child(ROOT_ID, "เอกสาร")
        val pdf = v.child(docs.id, "รายงาน ประจำปี.pdf")
        val notes = v.child(docs.id, "notes.txt")
        return Triple(v, pdf, notes)
    }

    @Test
    fun enoughSpaceDoesNothing() {
        val (v, pdf, _) = filled()
        v.read_file(pdf.id, 0u, 1000u)
        val before = v.storage_stats().cache_bytes
        DownloadGuard(v, MemorySettings()).read_file(pdf.id, 0u, 100u)
        assertEquals(before, v.storage_stats().cache_bytes)
    }

    @Test
    fun lowSpaceEvictsCacheFirst() {
        val (v, pdf, _) = filled()
        v.read_file(pdf.id, 0u, 200_000u)
        val cache = v.storage_stats().cache_bytes.toLong()
        assertTrue(cache > 0)
        val settings = MemorySettings(minFreeBytes = 32 * GIB - cache)
        val guarded = DownloadGuard(v, settings)
        guarded.unlock_with_password(FakeVault.PASSWORD)
        val notes = v.search("notes.txt", 0u, 1u).single()
        assertEquals(1, guarded.read_file(notes.id, 0u, 1u).size)
        assertTrue(v.storage_stats().cache_bytes.toLong() < cache)
    }

    @Test
    fun stillShortPausesAndNeverUnpins() {
        val (v, pdf, notes) = filled()
        v.set_pinned(pdf.id, true)
        v.pin_download_step(10_000_000u)
        v.set_pinned(notes.id, true) // preflight only when there is a download left
        val pinnedBytes = v.storage_stats().pinned_bytes
        assertTrue(pinnedBytes > 0u)
        val settings = MemorySettings(minFreeBytes = 32 * GIB)
        v.set_space_reserve(settings.minFreeBytes.toULong())
        val runner = PinDownloadRunner(DownloadGuard(v, settings), settings)
        val out = runner.run()
        assertTrue(out is PinRunOutcome.Paused)
        assertTrue(settings.pausedForSpace)
        assertEquals(pinnedBytes, v.storage_stats().pinned_bytes)
        assertEquals(PinState.Pinned, v.get_node(pdf.id).pin)
        assertEquals(2, v.list_pins(0u, 1000u).size)
    }

    @Test
    fun evictNeverTouchesPinnedBlobs() {
        val (v, pdf, notes) = filled()
        v.set_pinned(pdf.id, true)
        v.pin_download_step(10_000_000u)
        v.read_file(notes.id, 0u, 100u)
        val pinned = v.storage_stats().pinned_bytes
        val freed = v.evict_cache(1_000_000_000u)
        assertTrue(freed > 0u)
        assertEquals(pinned, v.storage_stats().pinned_bytes)
        assertEquals(0UL, v.storage_stats().cache_bytes)
        assertEquals(0UL, v.clear_cache())
    }

    @Test
    fun pinDownloadLoopIsResumableAndFinishes() {
        val (v, pdf, _) = filled()
        v.set_pinned(pdf.id, true)
        val settings = MemorySettings(minFreeBytes = 0, pausedForSpace = true)
        val seen = ArrayList<PinProgress>()
        val runner = PinDownloadRunner(DownloadGuard(v, settings), settings, stepBytes = 70_000)
        var n = 0
        val stop = { n++ >= 1 } // interrupt after one step
        assertEquals(PinRunOutcome.Stopped, runner.run(stop) { seen += it })
        assertEquals(1, seen.size)
        assertFalse(seen[0].done)
        assertEquals(LocalState.Partial, v.get_node(pdf.id).local)
        assertEquals(PinRunOutcome.Done, runner.run(onProgress = { seen += it }))
        assertEquals(LocalState.Full, v.get_node(pdf.id).local)
        assertFalse(settings.pausedForSpace)
        assertEquals(200_000L, seen.sumOf { it.downloaded_bytes.toLong() })
        val info = v.list_pins(0u, 1000u).single()
        assertEquals(info.total_bytes, info.local_bytes)
        assertEquals(1UL, info.local_file_count)
    }

    @Test
    fun noSpaceFromVaultEvictsThenPausesWithoutUnpinning() {
        val (v, pdf, _) = filled()
        v.set_pinned(pdf.id, true)
        val bad = object : SsyncVault by v {
            override fun pin_download_step(max_bytes: ULong): PinProgress = throw SsyncError.NoSpace()
        }
        val settings = MemorySettings(minFreeBytes = 0)
        val out = PinDownloadRunner(DownloadGuard(bad, settings), settings).run()
        assertTrue(out is PinRunOutcome.Paused)
        assertEquals(PinState.Pinned, v.get_node(pdf.id).pin)
    }

    @Test
    fun rotateRecoveryKeyInvalidatesOldAndPreservesPassword() {
        val v = fake()
        assertThrows(SsyncError.WrongPassword::class.java) {
            v.rotateRecoveryKey(PasswordChangeAuth.CurrentPassword("wrong"))
        }
        val rk1 = v.rotateRecoveryKey(PasswordChangeAuth.CurrentPassword(FakeVault.PASSWORD))
        assertNotEquals(FakeVault.RECOVERY_KEY, rk1)
        val rk2 = v.rotateRecoveryKey(PasswordChangeAuth.RecoveryKey("  $rk1\n"))
        assertNotEquals(rk1, rk2)

        v.lock()
        assertThrows(SsyncError.WrongPassword::class.java) {
            v.unlock_with_recovery_key(FakeVault.RECOVERY_KEY)
        }
        assertThrows(SsyncError.WrongPassword::class.java) {
            v.unlock_with_recovery_key(rk1)
        }
        v.unlock_with_recovery_key(rk2)
        v.lock()
        v.unlock_with_password(FakeVault.PASSWORD)
    }
}
