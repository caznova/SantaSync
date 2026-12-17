package io.acaz.ssync

import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import kotlin.coroutines.CoroutineContext
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import org.junit.Assert.*
import org.junit.Test

class ForgottenContinuationReviewTest {
    @Test fun deliveredRefreshFailureCannotOverwriteSuccessfulForget() {
        val ownerQueue = LinkedBlockingQueue<Runnable>()
        val owner = CoroutineScope(SupervisorJob() + object : CoroutineDispatcher() {
            override fun dispatch(context: CoroutineContext, block: Runnable) { ownerQueue.add(block) }
        })
        var failing = true
        val core = object : SsyncVault by fake() {
            override fun state(): VaultState = if (failing) throw SsyncError.Io("state unavailable") else VaultState.NotConfigured
        }
        val gate = SessionGate(core, MemorySessionKeyStore())
        val old = AppViewModel(gate, Dispatchers.IO, owner)
        try {
            val refresh = old.launch { old.refresh() }
            fun nextDelivery() = requireNotNull(ownerQueue.poll(30, TimeUnit.SECONDS))
            nextDelivery().run() // begin refresh on the old window's dispatcher
            val deliverFailure = nextDelivery() // gate.resolve finished on IO, caller has not resumed
            assertTrue(gate.error.value is SsyncError.Io)
            failing = false
            gate.reset()
            assertEquals(VaultState.NotConfigured, gate.state.value)
            assertNull(gate.error.value)
            owner.cancel() // clearing the old Activity/ViewModel does not consume an exceptional return
            deliverFailure.run()
            assertTrue(refresh.isCompleted)
            assertNull("forgotten window republished its IO error on the setup page", gate.error.value)
        } finally { owner.cancel() }
    }
}
