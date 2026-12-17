package io.acaz.ssync

import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** Phase 3 policy seam on the host: UTC windows, the wake they schedule, and the durable queue's
 * behaviour across policy and source transitions (CLIENT_API §7.1, §7.2). */
class TransferWakeTest {
    private fun at(hour: Int, minute: Int = 0) = (hour * 60 + minute) * 60_000L // after the UTC epoch's midnight

    @Test fun windowsAreUtcMinutesAndWrapMidnight() {
        val wrap = TransferPolicyConfig(windows = listOf(TimeWindowConfig(1380u, 60u))) // 23:00–01:00
        assertEquals(0L, nextWindowStartMs(wrap, at(23, 30)))
        assertEquals(0L, nextWindowStartMs(wrap, at(0, 30)))
        assertEquals(0L, nextWindowStartMs(wrap, at(0, 0) - 1))
        assertEquals(13 * 3_600_000L, nextWindowStartMs(wrap, at(10)))
        assertEquals(22 * 3_600_000L, nextWindowStartMs(wrap, at(1, 0))) // just ended: next start is 23:00 today
        val day = TransferPolicyConfig(windows = listOf(TimeWindowConfig(540u, 1020u))) // 09:00–17:00
        assertEquals(0L, nextWindowStartMs(day, at(9)))
        assertEquals(0L, nextWindowStartMs(day, at(16, 59)))
        assertEquals(16 * 3_600_000L, nextWindowStartMs(day, at(17)))
        assertEquals(0L, nextWindowStartMs(TransferPolicyConfig(), at(3)))
        // Two windows: the nearer start wins.
        val two = TransferPolicyConfig(windows = listOf(TimeWindowConfig(600u, 700u), TimeWindowConfig(60u, 120u)))
        assertEquals(3 * 3_600_000L, nextWindowStartMs(two, at(22))) // 01:00 tomorrow, not 10:00
        assertEquals(0L, nextWindowStartMs(two, at(1, 30)))
    }

    @Test fun windowDraftsValidateLikeTheCore() {
        assertEquals(TimeWindowConfig(0u, 360u), WindowDraft().window())
        assertEquals(TimeWindowConfig(1380u, 60u), WindowDraft("23:00", "01:00").window())
        assertEquals(TimeWindowConfig(0u, 1440u), WindowDraft("0:00", "24:00").window())
        assertNull(WindowDraft("9:00", "9:00").window()) // empty
        assertNull(WindowDraft("25:00", "26:00").window())
        assertNull(WindowDraft("09:60", "10:00").window())
        assertNull(WindowDraft("", "10:00").window())
        assertEquals(540u.toUShort(), parseUtcClock(" 9:00"))
        assertEquals("09:05", utcClock(545u.toUShort()))
        assertTrue(windowProblem(1440u, 1440u))
        assertTrue(windowProblem(300u, 0u))
        assertFalse(windowProblem(0u, 1440u))
    }

    @Test fun drainIsBlockedUntilTheNetworkClassChangesThenRuns() = runBlocking {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "q").id
        val bytes = ByteArray(1000) { 7 }
        val id = v.transferEnqueue(parent, "a.bin", 1000uL, 0L)
        var classified: NetworkClassification? = null
        val queue = DurableQueue(v, resolve = { sourceOf(bytes) }, classify = { v.setNetworkClass(classified ?: NetworkClassification.Unknown) })
        // Wi‑Fi/LAN-only policy, cold worker: the core starts at Unknown and must refuse.
        v.setTransferPolicy(TransferPolicyConfig(wifiLanOnly = true))
        assertEquals(DrainOutcome.Blocked(PolicyBlockReason.Network), queue.drain({ false }))
        assertEquals(TransferJobState.Queued, v.transferList(0u, 10u).single().state)
        // The device reports cellular: still blocked, and the job keeps its place.
        classified = NetworkClassification.Cellular
        assertEquals(DrainOutcome.Blocked(PolicyBlockReason.Network), queue.drain({ false }))
        // Verified local reads are not transfers: the policy never touches them.
        assertEquals(VaultState.Unlocked, v.state())
        // Wi‑Fi arrives: the same drain runs the job.
        classified = NetworkClassification.Wifi
        assertEquals(DrainOutcome.Ran, queue.drain({ false }))
        assertEquals(TransferJobState.Done, v.transferList(0u, 10u).single().state)
        // Pause blocks even on Wi‑Fi; resume runs what is queued.
        val second = v.transferEnqueue(parent, "b.bin", 1000uL, 0L)
        v.setTransferPolicy(TransferPolicyConfig(paused = true))
        assertEquals(DrainOutcome.Blocked(PolicyBlockReason.Paused), queue.drain({ false }))
        v.setTransferPolicy(TransferPolicyConfig())
        assertEquals(DrainOutcome.Ran, queue.drain({ false }))
        assertEquals(TransferJobState.Done, job(v, second).state)
        assertEquals(DrainOutcome.Ran, queue.drain({ false })) // nothing left
    }

    @Test fun aLostSourceFailsOnlyItsJobAndAResumeAfterRelinkFinishesIt() = runBlocking {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "q").id
        val a = ByteArray(3000) { 1 }
        val b = ByteArray(3000) { 2 }
        val idA = v.transferEnqueue(parent, "a.bin", 3000uL, 0L)
        val idB = v.transferEnqueue(parent, "b.bin", 3000uL, 0L)
        val available = mutableSetOf(idB)
        val queue = DurableQueue(v, resolve = { job -> if (job.id in available) sourceOf(if (job.id == idA) a else b) else null })
        assertEquals(DrainOutcome.Ran, queue.drain({ false }))
        val failed = job(v, idA)
        assertEquals(TransferJobState.Failed, failed.state)
        assertTrue(failed.needsRelink())
        assertEquals(R.string.transfer_relink_needed, failed.issueRes())
        assertEquals(TransferJobState.Done, job(v, idB).state)
        // The user picks the file again: resume keeps the job id and node id (the store's binding).
        available += idA
        v.transferResume(idA)
        assertEquals(TransferJobState.Queued, job(v, idA).state)
        assertEquals(failed.nodeId, job(v, idA).nodeId)
        assertEquals(DrainOutcome.Ran, queue.drain({ false }))
        assertEquals(TransferJobState.Done, job(v, idA).state)
        assertEquals("a.bin", v.lookupExactChildren(parent, "a.bin").single().display_name)
    }

    @Test fun aCancelProbeStopsTheDrainAndLeavesTheJobQueued() = runBlocking {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "q").id
        val id = v.transferEnqueue(parent, "a.bin", 3000uL, 0L)
        val queue = DurableQueue(v, resolve = { sourceOf(ByteArray(3000)) })
        assertEquals(DrainOutcome.Cancelled, queue.drain({ true }))
        assertEquals(TransferJobState.Queued, job(v, id).state)
    }

    @Test fun aDrainClosesDescriptorsBeforeOpeningAnotherJob() {
        val v = fake()
        repeat(48) { v.transferEnqueue(ROOT_ID, "fd-$it.bin", 1uL, 0L) }
        var open = 0
        val queue = DurableQueue(v, resolve = {
            assertEquals(0, open++)
            object : UploadByteSource, AutoCloseable {
                override fun len() = 1uL
                override fun read(offset: ULong, len: UInt) = byteArrayOf(1)
                override fun close() { open-- }
            }
        }, maxJobs = 48u)
        assertEquals(DrainOutcome.Ran, queue.drain({ false }))
        assertEquals(0, open)
        assertTrue(v.transferList(0u, 100u).all { it.state == TransferJobState.Done })
    }

    @Test fun everyJobIsListedBeyondTheFirstPage() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "q").id
        for (i in 0 until 1500) v.transferEnqueue(parent, "f$i.bin", 1uL, 0L)
        assertEquals(1500, DurableQueue(v, resolve = { null }).jobs().size)
    }

    @Test fun coldWorkerAdmissionAppliesTheCurrentNetworkClassWithThePolicy() {
        val base = fake()
        val keys = MemorySessionKeyStore().apply { stored = base.export_session_key() }
        base.lock()
        val classes = mutableListOf<NetworkClassification>()
        val core = object : SsyncVault by base {
            override fun setNetworkClass(network: NetworkClassification) {
                classes += network
                base.setNetworkClass(network)
            }
        }
        val gate = SessionGate(DownloadGuard(core, MemorySettings(policy = TransferPolicyConfig(wifiLanOnly = true)), networkClass = { NetworkClassification.Wifi }), keys)
        assertTrue(gate.admitWorker(Installation()))
        assertEquals(listOf(NetworkClassification.Wifi), classes)
        // The restored session is decided on the real class, not on the core's cold default.
        assertNull(base.transferPolicyBlock())
        base.setNetworkClass(NetworkClassification.Cellular)
        assertEquals(PolicyBlockReason.Network, base.transferPolicyBlock())
        base.setNetworkClass(NetworkClassification.Lan)
        assertNull(base.transferPolicyBlock())
    }

    @Test fun errorMarkersMapToRowIssues() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "q").id
        val id = v.transferEnqueue(parent, "a.bin", 1uL, 0L)
        v.transferCancel(id)
        assertNull(job(v, id).issueRes())
        assertFalse(job(v, id).needsRelink())
        val f = job(v, id).copy(state = TransferJobState.Failed, error = "I/O: $RELINK_REQUIRED")
        assertTrue(f.needsRelink())
        assertEquals(R.string.transfer_relink_needed, f.issueRes())
        assertEquals(R.string.transfer_source_changed, f.copy(error = "invalid argument: upload source length changed").issueRes())
        assertEquals(R.string.err_conflict, f.copy(error = "conflict: name").issueRes())
        assertEquals(R.string.transfer_failed, f.copy(error = "protocol: boom").issueRes())
    }

    private fun job(v: FakeVault, id: ULong) = v.transferList(0u, 10u).first { it.id == id }

    private fun sourceOf(bytes: ByteArray): UploadByteSource = object : UploadByteSource {
        override fun len() = bytes.size.toULong()
        override fun read(offset: ULong, len: UInt): ByteArray {
            val from = offset.toLong().coerceIn(0, bytes.size.toLong()).toInt()
            val to = (offset.toLong() + len.toLong()).coerceIn(0, bytes.size.toLong()).toInt()
            return bytes.copyOfRange(from, to)
        }
    }
}
