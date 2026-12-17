package io.acaz.ssync

import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Test

class BlockingAdmissionTest {
    @Test fun resetDrainsConfigureAlreadyInsideTheCore() {
        val entered = CountDownLatch(1)
        val resume = CountDownLatch(1)
        val closing = CountDownLatch(1)
        val base = fake()
        val core = object : SsyncVault by base {
            override fun configure(url: String, token: String, device_name: String) {
                entered.countDown()
                check(resume.await(30, TimeUnit.SECONDS))
                base.configure(url, token, device_name)
            }
            override fun lock() { base.lock(); closing.countDown() }
        }
        val fence = CallFence()
        val owner = Installation(fence)
        val scoped = ScopedVault(core, owner)
        val gate = SessionGate(core, MemorySessionKeyStore(), retire = owner::retire, drain = fence::awaitDrain)
        val pool = Executors.newFixedThreadPool(2)
        try {
            val configure = pool.submit { scoped.configure("http://demo", FakeVault.SERVER_TOKEN, "old") }
            assertTrue(entered.await(30, TimeUnit.SECONDS))
            val reset = pool.submit { gate.reset() }
            // Lock is not stuck behind network IO. But Forget cannot expose a new setup yet.
            assertTrue(closing.await(30, TimeUnit.SECONDS))
            assertFalse(owner.current)
            resume.countDown()
            configure.get(30, TimeUnit.SECONDS); reset.get(30, TimeUnit.SECONDS)
            assertEquals(VaultState.NotConfigured, gate.resolve())
            assertThrows(SsyncError.Cancelled::class.java) { scoped.configure("http://demo", FakeVault.SERVER_TOKEN, "old") }
        } finally { resume.countDown(); pool.shutdownNow() }
    }
}
