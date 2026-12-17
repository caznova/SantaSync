package io.acaz.ssync

import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit.SECONDS
import org.junit.Assert.*
import org.junit.Test

class ManagedSessionTest {
    private class Handle : AutoCloseable {
        val revoked = CountDownLatch(1)
        var closes = 0
        override fun close() { closes++ }
    }

    @Test fun retirementRevokesBeforeTransitionAndClosesOnlyAfterLastCall() {
        val pool = Executors.newSingleThreadExecutor()
        val entered = CountDownLatch(1)
        val finish = CountDownLatch(1)
        val old = Handle()
        val replacement = Handle()
        var opens = 0
        val sessions = ManagedSession({ if (opens++ == 0) old else replacement }, { it.revoked.countDown() })
        try {
            val late = pool.submit<Throwable?> {
                runCatching {
                    sessions.use {
                        entered.countDown()
                        assertTrue(it.revoked.await(5, SECONDS))
                        assertTrue(finish.await(5, SECONDS))
                        assertEquals(0, it.closes)
                        "late result"
                    }
                }.exceptionOrNull()
            }
            assertTrue(entered.await(5, SECONDS))
            sessions.transition { assertEquals(0L, old.revoked.count); assertEquals(0, old.closes) }
            assertSame(replacement, sessions.use { it })
            finish.countDown()
            assertTrue(late.get(5, SECONDS) is SsyncError.Cancelled)
            assertEquals(1, old.closes)
            assertEquals(0, replacement.closes)
            assertEquals(2, opens)
        } finally {
            finish.countDown()
            sessions.transition { }
            pool.shutdownNow()
        }
    }

    @Test fun configurationDoesNotAdmitCallsUnderOldCredentialsOrBlockLock() {
        val old = Handle()
        val replacement = Handle()
        var opens = 0
        val sessions = ManagedSession({ if (opens++ == 0) old else replacement }, { it.revoked.countDown() })
        val pool = Executors.newSingleThreadExecutor()
        val entered = CountDownLatch(1)
        val finish = CountDownLatch(1)
        try {
            assertSame(old, sessions.use { it })
            val pending = pool.submit {
                sessions.reconfigure {
                    entered.countDown()
                    check(finish.await(5, SECONDS))
                }
            }
            assertTrue(entered.await(5, SECONDS))
            assertEquals(0L, old.revoked.count)
            assertEquals(1, old.closes)
            assertThrows(SsyncError.Cancelled::class.java) { sessions.use { fail("retired handle admitted") } }
            sessions.transition { assertEquals(1, opens) }
            finish.countDown()
            pending.get(5, SECONDS)
            assertSame(replacement, sessions.use { it })
        } finally {
            finish.countDown()
            sessions.transition { }
            pool.shutdownNow()
        }
    }
}
