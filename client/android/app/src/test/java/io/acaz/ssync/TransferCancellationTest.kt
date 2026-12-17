package io.acaz.ssync

import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class TransferCancellationTest {
    @Test fun aStalledCallDoesNotNeedProgressCallbacksToObserveStop() {
        val stopped = AtomicBoolean()
        val interrupted = CountDownLatch(1)
        val count = AtomicInteger()
        withCancellationProbe(UploadCancel(stopped::get), { count.incrementAndGet(); interrupted.countDown() }) {
            stopped.set(true)
            assertTrue("native interrupt did not fire while blocked", interrupted.await(3, TimeUnit.SECONDS))
        }
        assertEquals(1, count.get())
    }

    @Test fun aStoppedCallerDoesNotStartNativeWork() {
        assertThrows(SsyncError.Cancelled::class.java) {
            withCancellationProbe(UploadCancel { true }, { error("not started") }) { error("not started") }
        }
    }
}
