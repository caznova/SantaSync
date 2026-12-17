package io.acaz.ssync

import androidx.work.ListenableWorker
import androidx.work.WorkInfo
import java.io.File
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

/**
 * The dataSync time limit (API 35+) as the workers meet it. When the system times WorkManager's
 * foreground service out, Service.onTimeout stops each promoted worker with
 * STOP_REASON_FOREGROUND_SERVICE_TIMEOUT; the limit must be recorded whichever way that stop
 * leaves the worker. The clock and the store of the limit are the test's.
 */
class DataSyncWorkerTest {
    @get:Rule val temp = TemporaryFolder()

    private class Rig {
        var elapsed = 10_000L
        var wall = 1_700_000_000_000L
        var stored = 0L
        fun limit() = DataSyncLimit({ elapsed }, { wall }, { stored }, { stored = it }, { stored = 0 })
        fun hour() { elapsed += 3_600_000; wall += 3_600_000 }
    }

    /** ListenableWorker.stop(reason) as the worker sees it. */
    private class Stopped {
        @Volatile var stopped = false
        @Volatile var reason: Int? = null
        fun stop(stopReason: Int) { stopped = true; reason = stopReason }
    }

    private val timeout = WorkInfo.STOP_REASON_FOREGROUND_SERVICE_TIMEOUT

    /** InstallationWorker.doWork around a drain: a blocking body that returns once its stop probe trips. */
    @Test fun stoppedBodyThatReturnsNormallyStillRecordsTheTimeout() = runBlocking {
        val worker = Stopped()
        val entered = CompletableDeferred<Unit>()
        val answer = ListenableWorker.Result.success()
        var passedOn: ListenableWorker.Result? = null
        var recorded = 0
        val job = launch(Dispatchers.Default) {
            withContext(Dispatchers.IO) {
                passedOn = recordingServiceTimeout({ worker.stopped }, { worker.reason }, { recorded++ }) {
                    entered.complete(Unit)
                    while (!worker.stopped) Thread.sleep(1) // backgroundDrain(cancel = { isStopped() })
                    answer // DrainOutcome.Cancelled -> Result.success(), PinRunOutcome.Stopped -> Result.retry()
                }
            }
        }
        entered.await()
        worker.stop(timeout) // ListenableWorker.stop(reason), then CoroutineWorker cancels its job
        job.cancel()
        job.join()
        assertTrue(job.isCancelled) // the cancellation is passed on, never answered with a result
        assertSame("the body's own answer is neither replaced nor swallowed", answer, passedOn)
        assertEquals("a catch for a CancellationException is not reached on this path", 1, recorded)
    }

    /** The body is at a suspension point when the stop arrives: recorded, and the cancellation passed on. */
    @Test fun stoppedBodyThatTakesTheCancellationRecordsTheTimeoutAndRethrows() = runBlocking {
        val worker = Stopped()
        val entered = CompletableDeferred<Unit>()
        var recorded = 0
        val job = launch(Dispatchers.Default) {
            recordingServiceTimeout({ worker.stopped }, { worker.reason }, { recorded++ }) {
                entered.complete(Unit)
                delay(60_000)
            }
        }
        entered.await()
        worker.stop(timeout)
        job.cancel()
        job.join()
        assertTrue(job.isCancelled)
        assertEquals(1, recorded)
    }

    /** Only the system's timeout is one: a finished body, the app's cancel or a constraint is not. */
    @Test fun otherStopsAreNotRecorded() = runBlocking {
        var stopped = false
        var reason: Int? = WorkInfo.STOP_REASON_NOT_STOPPED
        var reads = 0
        var recorded = 0
        suspend fun run() = recordingServiceTimeout({ stopped }, { reads++; reason }, { recorded++ }) { "done" }
        assertEquals("done", run())
        assertEquals("a body that ran to its end is not asked for a reason", 0, reads)
        stopped = true
        // null is what a worker before API 31 answers, where no reason can be read.
        for (other in listOf(null, WorkInfo.STOP_REASON_CANCELLED_BY_APP, WorkInfo.STOP_REASON_TIMEOUT, WorkInfo.STOP_REASON_CONSTRAINT_CONNECTIVITY)) {
            reason = other
            run()
            assertEquals("stop reason $other", 0, recorded)
        }
        reason = timeout
        run()
        assertEquals(1, recorded)
    }

    /** The limit is spent: a pin asked for now is neither downloaded nor reported as done. */
    @Test fun heldPinsWaitWithANoticeInsteadOfASilentSuccess() = runBlocking {
        val r = Rig()
        val limit = r.limit()
        limit.onTimeout()
        val recordedAt = r.wall
        val notices = ArrayList<TransferIssue>()
        var asked = 0
        r.hour()
        assertFalse(pinForegroundService(limit, { notices += it }) { asked++; error("must not ask while the limit is spent") })
        assertEquals(listOf(TransferIssue(R.string.pin_deferred)), notices)
        assertEquals(0, asked)
        assertEquals("the record of the timeout is kept for a later worker", recordedAt, r.stored)
    }

    /** The visit on top that lifted the limit lets a pin run: the system's ledger is reset as well. */
    @Test fun pinsAskedForDuringTheVisitThatLiftedTheLimitRun() = runBlocking {
        val r = Rig()
        val limit = r.limit()
        limit.onTimeout()
        val notices = ArrayList<TransferIssue>()
        var asked = 0
        limit.onAppForeground()
        r.elapsed += 1_999
        assertFalse("the system has not raised the app to the top yet", pinForegroundService(limit, { notices += it }) { asked++ })
        assertEquals("that one is still a pin waiting for its notice", listOf(TransferIssue(R.string.pin_deferred)), notices)
        r.elapsed += 1
        repeat(6) {
            r.hour()
            assertTrue("still on top: no later sync-on-start is needed", pinForegroundService(limit, { notices += it }) { asked++ })
        }
        assertEquals(6, asked)
        assertEquals("no further notice", 1, notices.size)
    }

    @Test fun retainedPartialPinCompletesOnlyWhenPromotionIsAllowed() = runBlocking {
        val dir = temp.newFolder()
        val vault = FakeVault(File(dir, "data"), File(dir, "cache")).apply {
            configure("https://fixture.invalid", FakeVault.SERVER_TOKEN, "pin-fixture")
            unlock_with_password(FakeVault.PASSWORD)
        }
        val pin = vault.child(vault.child(ROOT_ID, "เอกสาร").id, "รายงาน ประจำปี.pdf")
        vault.set_pinned(pin.id, true)
        assertFalse(vault.pin_download_step(1u).done)
        val partial = vault.list_pins(0u, 2u).single()
        assertTrue(partial.local_bytes in 1uL until partial.total_bytes)
        val rig = Rig()
        rig.limit().onTimeout()
        val limit = rig.limit()
        val notices = mutableListOf<TransferIssue>()
        val runner = PinDownloadRunner(vault, MemorySettings())
        var promotions = 0
        suspend fun attempt(): PinRunOutcome? =
            if (pinForegroundService(limit, { notices += it }) { promotions++ }) runner.run() else null

        assertNull(attempt())
        assertEquals(listOf(TransferIssue(R.string.pin_deferred)), notices)
        assertEquals(0, promotions)
        assertEquals(partial, vault.list_pins(0u, 2u).single())
        limit.onAppForeground()
        rig.elapsed += 2_000
        assertFalse(vault.sync_now().changed)
        assertEquals(PinRunOutcome.Done, attempt())
        assertEquals(1, promotions)
        assertEquals(1, notices.size)
        assertEquals(0L, rig.stored)
        val complete = vault.list_pins(0u, 2u).single()
        assertEquals(pin.id, complete.node.id)
        assertEquals(partial.total_bytes, complete.local_bytes)
    }

    /** A refusal that reaches the worker leaves the pins intact and tells the user, as before. */
    @Test fun refusedPromotionStillDefersThePins() = runBlocking {
        val notices = ArrayList<TransferIssue>()
        assertFalse(pinForegroundService(Rig().limit(), { notices += it }) { throw IllegalStateException("system denied start") })
        assertEquals(listOf(TransferIssue(R.string.pin_deferred)), notices)
    }

    /** The stop of the worker is neither a refusal nor a deferred pin. */
    @Test fun cancelledPromotionIsPassedOnWithoutANotice() = runBlocking {
        val notices = ArrayList<TransferIssue>()
        val failure = runCatching { pinForegroundService(Rig().limit(), { notices += it }) { throw CancellationException("stopped") } }.exceptionOrNull()
        assertTrue(failure is CancellationException)
        assertEquals(listOf<TransferIssue>(), notices)
    }
}
