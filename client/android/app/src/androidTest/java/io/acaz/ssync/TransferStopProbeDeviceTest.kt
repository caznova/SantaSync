package io.acaz.ssync

import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * On-ART regressions for [withCancellationProbe], the watcher that interrupts a stalled native
 * HTTP call on user cancel or WorkManager stop. Pure in-process: no vault, socket or native call.
 */
class TransferStopProbeDeviceTest {
    @Test fun cancelDuringStalledCallInterruptsOnceWithinBound() {
        val stopped = AtomicBoolean()
        val interrupted = CountDownLatch(1)
        val count = AtomicInteger()
        val result = withCancellationProbe(UploadCancel(stopped::get), { count.incrementAndGet(); interrupted.countDown() }) {
            val at = System.nanoTime()
            stopped.set(true)
            assertTrue("stalled call was not interrupted", interrupted.await(3, TimeUnit.SECONDS))
            val ms = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - at)
            assertTrue("interrupt took ${ms}ms", ms < 1_000)
            Thread.sleep(300) // further polls while still cancelled must not interrupt again
            "returned"
        }
        assertEquals("returned", result)
        assertEquals(1, count.get())
    }

    @Test fun preCancelledCallerNeverStartsWork() {
        val ran = AtomicBoolean()
        assertThrows(SsyncError.Cancelled::class.java) {
            withCancellationProbe(UploadCancel { true }, { error("interrupt without work") }) { ran.set(true) }
        }
        assertTrue("work started after cancel", !ran.get())
    }

    @Test fun watcherIsRetiredWhenCallReturnsOrFails() {
        val stopped = AtomicBoolean()
        val count = AtomicInteger()
        assertEquals(7, withCancellationProbe(UploadCancel(stopped::get), { count.incrementAndGet() }) { 7 })
        assertThrows(SsyncError.Io::class.java) {
            withCancellationProbe(UploadCancel(stopped::get), { count.incrementAndGet() }) { throw SsyncError.Io("fixture") }
        }
        // A cancel after the native token is disposed must never reach it.
        stopped.set(true)
        Thread.sleep(300)
        assertEquals(0, count.get())
    }

    @Test fun absentCancelRunsDirectly() {
        assertEquals("direct", withCancellationProbe(null, { error("no watcher without a cancel") }) { "direct" })
    }
}
