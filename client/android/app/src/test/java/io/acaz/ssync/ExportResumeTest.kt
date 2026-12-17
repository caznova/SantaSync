package io.acaz.ssync

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Test

/**
 * The hold an export waits in, as [TransferManager.awaitResume] uses it: the system's dataSync
 * limit (API 35+) and the user's transfer policy. A held export is neither cancelled nor failed,
 * so nothing resumable is lost when [TransferForegroundService] must stop on timeout.
 */
class ExportResumeTest {
    /** Every predicate answers from a count of its own calls, so each poll is fixed in advance. */
    private class Polls {
        var cancelled = 0
        var paused = 0
        var spent = 0
        val shown = ArrayList<Boolean>()
        suspend fun wait(cancelledAt: Int = -1, pausedUntil: Int = 0, spentFrom: Int = -1, spentUntil: Int = -1): Set<ExportWait> =
            awaitExportResume(
                paused = { paused++; paused <= pausedUntil },
                spent = { spent++; spent > spentFrom && spent <= spentUntil },
                cancelled = { cancelled++; cancelled == cancelledAt },
                onWaiting = { shown += it },
                pollMs = 1L,
            )
    }

    private fun row(status: TransferStatus) =
        TransferItem("exp-1", TransferKind.Export, "photo.bin", bytesDone = 50L, bytesTotal = 200L, status = status)

    @Test fun nothingToWaitForReturnsAtOnce() = runBlocking {
        val p = Polls()
        assertEquals(emptySet<ExportWait>(), p.wait())
        assertEquals(listOf<Boolean>(), p.shown)
        assertEquals("each hold is consulted exactly once", 1, p.cancelled)
        assertEquals(1, p.paused)
        assertEquals(1, p.spent)
    }

    /** The service stopped at the timeout; the row waits with its progress until the system lifts the limit. */
    @Test fun limitHoldKeepsTheRowAndEndsWhenTheSystemLiftsIt() = runBlocking {
        val p = Polls()
        assertEquals(setOf(ExportWait.Limit), p.wait(spentFrom = 0, spentUntil = 3))
        assertEquals(listOf(true, true, true, false), p.shown)
        assertEquals(4, p.spent) // three held polls, then one free
        assertEquals("never cancelled", 4, p.cancelled)

        val held = row(TransferStatus.Running)
        val waiting = held.waitingExport(true)
        assertEquals(TransferStatus.Paused, waiting.status)
        assertEquals(50L, waiting.bytesDone)
        assertEquals(TransferStatus.Running, waiting.waitingExport(false).status)
    }

    /** Lifting the policy never lifts the system limit, and the other way round. */
    @Test fun userPauseAndSystemLimitAreIndependent() = runBlocking {
        val p = Polls()
        // polls 1-2: policy only; 3-4: both; 5: limit only; 6: free
        assertEquals(setOf(ExportWait.Policy, ExportWait.Limit), p.wait(pausedUntil = 4, spentFrom = 2, spentUntil = 5))
        assertEquals(listOf(true, true, true, true, true, false), p.shown)
    }

    @Test fun policyPauseAloneIsUnchanged() = runBlocking {
        val p = Polls()
        assertEquals(setOf(ExportWait.Policy), p.wait(pausedUntil = 2))
        assertEquals(listOf(true, true, false), p.shown)
    }

    /** The user's Cancel is honored during the hold: no further wait, and never shown running again. */
    @Test fun cancelledExportStopsWaitingAtOnce() = runBlocking {
        val p = Polls()
        assertEquals(setOf(ExportWait.Limit), p.wait(cancelledAt = 3, spentFrom = 0, spentUntil = 100))
        assertEquals(listOf(true, true), p.shown)
        assertEquals("cancellation is checked before any other hold", 3, p.cancelled)
        assertEquals(2, p.paused)
        assertEquals(2, p.spent)

        val cancelled = row(TransferStatus.Cancelled)
        assertSame(cancelled, cancelled.waitingExport(true))
        assertSame(cancelled, cancelled.waitingExport(false))
    }

    /** The coroutine itself is cancelled (lock, Forget, cancelItem): the wait ends with it. */
    @Test fun cancellingTheExportCoroutineEndsTheWaitWithoutResuming() = runBlocking {
        val waiting = CompletableDeferred<Unit>()
        var checks = 0
        val shown = ArrayList<Boolean>()
        val job = launch(Dispatchers.Default, CoroutineStart.UNDISPATCHED) {
            awaitExportResume({ false }, { checks++; true }, { false }, { shown += it; waiting.complete(Unit) }, 60_000L)
        }
        waiting.await()
        assertEquals(listOf(true), shown)
        assertEquals("still held when the coroutine was cancelled", 1, checks)
        job.cancelAndJoin()
        assertEquals(listOf(true), shown)
        assertTrue(job.isCancelled)
    }

    /** Only Running moves to Paused and back; a row that settled meanwhile is not rewritten. */
    @Test fun waitingMovesOnlyTheStatusOfALiveRow() {
        for (status in listOf(TransferStatus.Pending, TransferStatus.Completed, TransferStatus.Failed)) {
            val item = row(status)
            assertSame(item, item.waitingExport(true))
            assertSame(item, item.waitingExport(false))
        }
        val running = row(TransferStatus.Running)
        assertSame(running, running.waitingExport(false))
        val paused = row(TransferStatus.Paused)
        assertSame(paused, paused.waitingExport(true))
        val resumed = paused.waitingExport(false)
        assertEquals(TransferStatus.Running, resumed.status)
        assertEquals(paused.copy(status = TransferStatus.Running), resumed)
    }
}
