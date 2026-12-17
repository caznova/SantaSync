package io.acaz.ssync

import java.util.Collections
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Atomicity of [StagedAdmission] against a concurrent [StagedAdmission.cancel]: the gate is
 * claimed per entry immediately before the durable enqueue, so a cancel that lands anywhere
 * between the vault check and the enqueue drops the entry. Enqueue failures are never counted as
 * admitted rows, and cancel never waits on an enqueue in flight.
 */
class StagedAdmissionAtomicityTest {

    private fun names(count: Int) = (0 until count).map { "file%03d.bin".format(it) }

    private fun candidate(name: String) = UploadCandidate(relative_path = name, size = 1uL, mtime_ms = 0L)

    private fun conflict(localId: String) = UploadConflict(
        local_id = localId,
        relative_path = "x",
        conflict_kind = "same_name",
        likely_identical = false,
        existing = Node("", "", "x", "x", NodeKind.File, 0uL, 0L, "", 0u, 0u, 0uL, 0L, false, PinState.None, LocalState.None),
    )

    private fun <T> withThread(block: (java.util.concurrent.ExecutorService) -> T): T {
        val pool = Executors.newSingleThreadExecutor()
        try { return block(pool) } finally { pool.shutdownNow() }
    }

    /** Cancel lands after the stage's per-entry gate check but before the enqueue (while the
     * review decision runs). The entry must be dropped, not enqueued behind the closed gate. */
    @Test fun cancelBetweenCheckAndEnqueueDropsTheEntry() = withThread { pool ->
        val deciding = CountDownLatch(1)
        val resume = CountDownLatch(1)
        val enqueued = Collections.synchronizedList(ArrayList<String>())
        val admission = StagedAdmission(
            window = 4,
            items = names(4).asSequence(),
            describe = ::candidate,
            check = { candidates -> candidates.map { conflict(it.local_id) } },
            decide = {
                deciding.countDown()
                check(resume.await(30, TimeUnit.SECONDS))
                ConflictChoice.KeepBoth
            },
            admit = { name, _ -> enqueued += name; true },
        )
        val stage = pool.submit<StagedAdmission.Stage> { admission.stage() }
        assertTrue(deciding.await(30, TimeUnit.SECONDS))
        admission.cancel()
        resume.countDown()
        val result = stage.get(30, TimeUnit.SECONDS)
        assertEquals("nothing is enqueued after the gate closed", emptyList<String>(), enqueued)
        assertEquals(0, result.admitted)
        assertEquals(4, result.dropped)
        assertTrue(result.finished)
        assertEquals(0L, admission.admitted)
        assertEquals(4L, admission.dropped)
        assertEquals(0L, admission.resident)
    }

    /** Cancel lands while the vault check itself is running: no entry of that stage is enqueued. */
    @Test fun cancelDuringVaultCheckDropsTheWholeStage() = withThread { pool ->
        val checking = CountDownLatch(1)
        val resume = CountDownLatch(1)
        val enqueued = AtomicInteger()
        val admission = StagedAdmission(
            window = 3,
            items = names(9).asSequence(),
            describe = ::candidate,
            check = {
                checking.countDown()
                check(resume.await(30, TimeUnit.SECONDS))
                emptyList()
            },
            decide = { ConflictChoice.KeepBoth },
            admit = { _, _ -> enqueued.incrementAndGet(); true },
        )
        val stage = pool.submit<StagedAdmission.Stage> { admission.stage() }
        assertTrue(checking.await(30, TimeUnit.SECONDS))
        admission.cancel()
        resume.countDown()
        val result = stage.get(30, TimeUnit.SECONDS)
        assertEquals(0, enqueued.get())
        assertEquals(3, result.dropped)
        assertTrue(result.finished)
        assertEquals(3L, admission.pulled)
        assertEquals(0L, admission.resident)
    }

    /** An enqueue the host reports as failed (the host swallows the error after surfacing it)
     * is not a durable row and must not be counted as admitted. */
    @Test fun swallowedEnqueueFailureIsNotCountedAsAdmitted() {
        val admission = StagedAdmission(
            window = 4,
            items = names(4).asSequence(),
            describe = ::candidate,
            check = { emptyList() },
            decide = { ConflictChoice.KeepBoth },
            admit = { name, _ -> name != "file001.bin" && name != "file003.bin" },
        )
        val stage = admission.stage()
        assertEquals("only successful enqueues are admitted", 2, stage.admitted)
        assertEquals(2L, admission.admitted)
        assertEquals(0L, admission.resident)
        assertTrue(stage.finished)
    }

    /** An enqueue that throws aborts the stage: counts stay exact, the rest of the stage is
     * released (not left resident) and the gate is closed so no later stage enqueues. */
    @Test fun throwingEnqueueReleasesTheStageAndClosesTheGate() {
        val enqueued = ArrayList<String>()
        val admission = StagedAdmission(
            window = 4,
            items = names(12).asSequence(),
            describe = ::candidate,
            check = { emptyList() },
            decide = { ConflictChoice.KeepBoth },
            admit = { name, _ ->
                if (name == "file001.bin") throw SsyncError.Io("disk full")
                enqueued += name
                true
            },
        )
        assertThrows(SsyncError.Io::class.java) { admission.stage() }
        assertEquals(listOf("file000.bin"), enqueued)
        assertEquals(1L, admission.admitted)
        assertEquals("the aborted stage keeps nothing resident", 0L, admission.resident)
        assertTrue(admission.isFinished)
        val after = admission.stage()
        assertTrue(after.finished)
        assertEquals(0, after.admitted)
        assertEquals(listOf("file000.bin"), enqueued)
    }

    /** Cancel from another thread never waits for an enqueue in flight (no deadlock with a host
     * whose enqueue is blocked), and the in-flight entry, committed before the cancel, completes. */
    @Test fun cancelDoesNotBlockOnAnEnqueueInFlight() = withThread { pool ->
        val inEnqueue = CountDownLatch(1)
        val release = CountDownLatch(1)
        val enqueued = Collections.synchronizedList(ArrayList<String>())
        val admission = StagedAdmission(
            window = 4,
            items = names(8).asSequence(),
            describe = ::candidate,
            check = { emptyList() },
            decide = { ConflictChoice.KeepBoth },
            admit = { name, _ ->
                if (name == "file001.bin") {
                    inEnqueue.countDown()
                    check(release.await(30, TimeUnit.SECONDS))
                }
                enqueued += name
                true
            },
        )
        val stage = pool.submit<StagedAdmission.Stage> { admission.stage() }
        assertTrue(inEnqueue.await(30, TimeUnit.SECONDS))
        val canceller = Thread { admission.cancel() }
        canceller.start()
        canceller.join(5_000)
        assertFalse("cancel must not wait on the blocked enqueue", canceller.isAlive)
        assertTrue(admission.isCancelled)
        release.countDown()
        val result = stage.get(30, TimeUnit.SECONDS)
        assertEquals(listOf("file000.bin", "file001.bin"), enqueued)
        assertEquals(2, result.admitted)
        assertEquals(2, result.dropped)
        assertTrue(result.finished)
        assertEquals(0L, admission.resident)
    }

    /** Cancel from inside the host's enqueue (same thread) does not self-deadlock. */
    @Test fun cancelFromInsideEnqueueDoesNotDeadlock() {
        lateinit var admission: StagedAdmission<String>
        val enqueued = ArrayList<String>()
        admission = StagedAdmission(
            window = 4,
            items = names(4).asSequence(),
            describe = ::candidate,
            check = { emptyList() },
            decide = { ConflictChoice.KeepBoth },
            admit = { name, _ ->
                enqueued += name
                if (enqueued.size == 2) admission.cancel()
                true
            },
        )
        val stage = admission.stage()
        assertEquals(2, stage.admitted)
        assertEquals(2, stage.dropped)
        assertEquals(listOf("file000.bin", "file001.bin"), enqueued)
    }

    /** Racing cancels from another thread: after cancel returns at most the one entry that was
     * already committed may still be enqueued, and every pulled entry is accounted exactly once. */
    @Test fun racingCancelAdmitsNothingNewAfterItReturns() {
        val pool = Executors.newFixedThreadPool(2)
        try {
            repeat(300) { round ->
                val cancelReturned = AtomicBoolean(false)
                val lateStarts = AtomicInteger()
                val calls = AtomicInteger()
                val successes = AtomicInteger()
                val admission = StagedAdmission(
                    window = 16,
                    items = names(64).asSequence(),
                    describe = ::candidate,
                    check = { emptyList() },
                    decide = { ConflictChoice.KeepBoth },
                    admit = { _, _ ->
                        if (cancelReturned.get()) lateStarts.incrementAndGet()
                        val n = calls.incrementAndGet()
                        Thread.yield()
                        (n % 5 != 0).also { if (it) successes.incrementAndGet() }
                    },
                )
                val start = CountDownLatch(1)
                val driver = pool.submit {
                    start.await()
                    while (!admission.stage().finished) { /* drain */ }
                }
                val canceller = pool.submit {
                    start.await()
                    repeat(round % 7) { Thread.yield() }
                    admission.cancel()
                    cancelReturned.set(true)
                }
                start.countDown()
                canceller.get(30, TimeUnit.SECONDS)
                driver.get(30, TimeUnit.SECONDS)
                assertTrue("round $round: ${lateStarts.get()} enqueues began after cancel returned", lateStarts.get() <= 1)
                assertEquals("round $round", successes.get().toLong(), admission.admitted)
                assertEquals("round $round", 0L, admission.resident)
                assertTrue(admission.isFinished)
            }
        } finally { pool.shutdownNow() }
    }

    /** Claimed-entry race versus user-visible completion: an entry whose enqueue is in flight is
     * not yet user-visible (not counted complete), and if it was claimed before the cancel it still
     * completes and becomes visible exactly at its durable enqueue; nothing behind it is admitted. */
    @Test fun aClaimedEntryBecomesVisibleExactlyWhenItsEnqueueCompletes() = withThread { pool ->
        val inEnqueue = CountDownLatch(1)
        val release = CountDownLatch(1)
        val visible = Collections.synchronizedList(ArrayList<String>())
        val admission = StagedAdmission(
            window = 4,
            items = names(4).asSequence(),
            describe = ::candidate,
            check = { emptyList() },
            decide = { ConflictChoice.KeepBoth },
            admit = { name, _ ->
                if (name == "file001.bin") {
                    inEnqueue.countDown()
                    check(release.await(30, TimeUnit.SECONDS))
                }
                visible += name
                true
            },
        )
        val stage = pool.submit<StagedAdmission.Stage> { admission.stage() }
        assertTrue(inEnqueue.await(30, TimeUnit.SECONDS))
        assertFalse("claimed but unfinished is never shown complete", visible.contains("file001.bin"))
        admission.cancel()
        release.countDown()
        val result = stage.get(30, TimeUnit.SECONDS)
        assertEquals(listOf("file000.bin", "file001.bin"), visible)
        assertEquals(2, result.admitted)
        assertEquals(2, result.dropped)
        assertEquals(2L, admission.admitted)
        assertEquals(0L, admission.resident)
        assertTrue(admission.isFinished)
    }

    /** App-side memory bound: only the pulled window is ever resident. A 5000-row folder is staged
     * in 256-row windows and the resident count never exceeds the window, even though every row is
     * eventually admitted. This bounds the app's retained admission metadata independent of width. */
    @Test fun appResidentEntriesNeverExceedTheWindowForAWideFolder() {
        val window = 256
        var peakResident = 0L
        val admission = StagedAdmission(
            window = window,
            items = names(5_000).asSequence(),
            describe = ::candidate,
            check = { cs ->
                peakResident = maxOf(peakResident, cs.size.toLong())
                assertTrue("resident ${cs.size} exceeds window $window", cs.size <= window)
                emptyList()
            },
            decide = { ConflictChoice.KeepBoth },
            admit = { _, _ -> true },
        )
        var stages = 0
        while (true) {
            val s = admission.stage()
            assertTrue(s.admitted + s.skipped + s.dropped + s.failed <= window)
            stages++
            if (s.finished) break
        }
        assertEquals(5_000L, admission.admitted)
        assertEquals(0L, admission.resident)
        assertEquals("a wide folder fills every window", window.toLong(), peakResident)
        assertTrue("5000 rows span multiple windows", stages >= 5_000 / window)
    }
}
