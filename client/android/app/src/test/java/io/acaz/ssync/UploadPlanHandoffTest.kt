package io.acaz.ssync

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.withContext
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * The IO -> Main handoff of an [TransferManager.UploadPlan]: a cancellation landing after IO
 * produced the plan but before the caller resumed must release the staged tail exactly once; a
 * plan the receiver took (and an admission started) is never released by the handoff; a failed
 * plan leaves nothing to release.
 */
class UploadPlanHandoffTest {

    private class CountingTail : Iterator<TransferManager.UploadFile>, AutoCloseable {
        var closes = 0
        override fun hasNext() = closes == 0
        override fun next(): TransferManager.UploadFile = throw NoSuchElementException()
        override fun close() { closes++ }
    }

    private fun stagedPlan(tail: CountingTail) = TransferManager.UploadPlan(
        owner = Installation(), parentId = "p", files = emptyList(), conflicts = emptyList(),
        staged = true, sourceTree = null, tail = tail, windowConflicts = emptyMap(),
    )

    @Test fun naiveWithContextLosesPlanProducedBeforeCancellation() = runTest {
        val tail = CountingTail()
        var received: TransferManager.UploadPlan? = null
        val job = launch {
            val self = coroutineContext.job
            received = withContext(Dispatchers.IO) { stagedPlan(tail).also { self.cancel() } }
        }
        job.join()
        assertTrue(job.isCancelled)
        assertNull(received)
        assertEquals("reproduction: nobody owns the open tail", 0, tail.closes)
    }

    @Test fun cancellationAfterIoProducedPlanAbandonsExactlyOnce() = runTest {
        val tail = CountingTail()
        var abandons = 0
        var received = false
        val job = launch {
            val self = coroutineContext.job
            handOffPlan(
                io = Dispatchers.IO,
                produce = { stagedPlan(tail).also { self.cancel() } },
                abandon = { abandons++; it.abandon() },
            ) { received = true }
        }
        job.join()
        assertTrue(job.isCancelled)
        assertFalse(received)
        assertEquals(1, abandons)
        assertEquals(1, tail.closes)
    }

    @Test fun normalHandoffTransfersOwnershipAndNeverClosesAdmittedTail() = runTest {
        val tail = CountingTail()
        var abandons = 0
        var received: TransferManager.UploadPlan? = null
        val job = launch {
            val self = coroutineContext.job
            handOffPlan(
                io = Dispatchers.IO,
                produce = { stagedPlan(tail) },
                abandon = { abandons++; it.abandon() },
            ) { p ->
                received = p
                p.markStarted()
                self.cancel()
            }
        }
        job.join()
        val plan = received!!
        assertTrue(plan.started)
        assertEquals(0, abandons)
        plan.abandon()
        assertEquals("admission owns the tail; only its completion releases it", 0, tail.closes)
        plan.releaseTail()
        plan.releaseTail()
        assertEquals(1, tail.closes)
    }

    @Test fun receiverFailureBeforeAdmissionAbandonsExactlyOnce() = runTest {
        val tail = CountingTail()
        val plan = stagedPlan(tail)
        val boom = IllegalStateException("receiver")
        val thrown = runCatching {
            handOffPlan(
                io = Dispatchers.IO,
                produce = { plan },
                abandon = { it.abandon() },
            ) { throw boom }
        }.exceptionOrNull()
        assertSame(boom, thrown)
        assertFalse(plan.started)
        assertEquals(1, tail.closes)
        plan.abandon()
        assertEquals(1, tail.closes)
    }

    @Test fun successfulReviewKeepsUnstartedPlanOpenUntilDismissed() = runTest {
        val tail = CountingTail()
        var review: TransferManager.UploadPlan? = null
        handOffPlan(
            io = Dispatchers.IO,
            produce = { stagedPlan(tail) },
            abandon = { it.abandon() },
        ) { review = it }
        val plan = review!!
        assertFalse(plan.started)
        assertEquals(0, tail.closes)
        plan.abandon()
        plan.abandon()
        assertEquals(1, tail.closes)
    }

    @Test fun receiverFailureAfterAdmissionDoesNotCloseOwnedTail() = runTest {
        val tail = CountingTail()
        val plan = stagedPlan(tail)
        val boom = IllegalStateException("receiver")
        val thrown = runCatching {
            handOffPlan(
                io = Dispatchers.IO,
                produce = { plan },
                abandon = { it.abandon() },
            ) { p -> p.markStarted(); throw boom }
        }.exceptionOrNull()
        assertSame(boom, thrown)
        assertTrue(plan.started)
        assertEquals(0, tail.closes)
        plan.releaseTail()
        assertEquals(1, tail.closes)
    }

    @Test fun failedPlanPropagatesWithoutAbandonOrReceive() = runTest {
        var abandons = 0
        var received = false
        val failure = SsyncError.Io("Could not read the selection")
        val thrown = runCatching {
            handOffPlan<TransferManager.UploadPlan>(
                io = Dispatchers.IO,
                produce = { throw failure },
                abandon = { abandons++ },
            ) { received = true }
        }.exceptionOrNull()
        assertTrue(thrown is SsyncError.Io)
        assertEquals(failure.message, thrown!!.message)
        assertFalse(thrown is CancellationException)
        assertFalse(received)
        assertEquals(0, abandons)
    }
}
