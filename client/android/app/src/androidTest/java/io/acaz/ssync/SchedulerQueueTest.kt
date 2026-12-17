package io.acaz.ssync

import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Test

class SchedulerQueueTest {
    @Test fun onlyTheLiveQueueCanPublishAfterRepeatedReplacement() {
        val app = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
        val args = InstrumentationRegistry.getArguments()
        assertEquals(VaultState.Unlocked, app.gate.resolve())
        val handler = requireNotNull(app.workManagerConfiguration.schedulingExceptionHandler)
        repeat(3) {
            val old = app.installation
            handler.accept(IllegalStateException())
            assertTrue(app.schedulerUnavailable.value)
            app.gate.reset()
            handler.accept(IllegalStateException()) // no replacement queue yet
            assertNull(app.transfers.issue.value)
            app.vault.configure(args.getString("url")!!, args.getString("token")!!, "Cedar-phone-730a")
            app.gate.unlock(args.getString("password")!!, false)
            app.schedulerFailed(old) // delayed, attributable Operation failure
            assertNull(app.transfers.issue.value)
            assertFalse("failure from the drained queue disabled the next one", app.schedulerUnavailable.value)
        }
        handler.accept(IllegalStateException())
        assertEquals(R.string.scheduler_unavailable, app.transfers.issue.value?.message)
    }
}
