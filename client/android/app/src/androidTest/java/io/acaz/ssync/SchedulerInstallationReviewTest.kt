package io.acaz.ssync

import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Test

/** Runs against the disposable device-test vault, like AcceptedPromotionTest. */
class SchedulerInstallationReviewTest {
    @Test fun currentSchedulingFailureAfterForgetReachesCurrentControls() {
        val app = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
        val args = InstrumentationRegistry.getArguments()
        assertEquals(VaultState.Unlocked, app.gate.resolve())
        val config = app.workManagerConfiguration
        val old = app.installation
        app.gate.reset()
        app.vault.configure(args.getString("url")!!, args.getString("token")!!, "Cedar-phone-730a")
        app.gate.unlock(args.getString("password")!!, false)
        assertFalse(old.current)
        assertTrue(app.installation.current)
        assertSame(config, app.workManagerConfiguration)
        assertFalse(app.schedulerUnavailable.value)
        // Not a delayed result of work A: this failure is for scheduling work *now*.
        // WorkManager has one Configuration in this process and calls this handler.
        requireNotNull(config.schedulingExceptionHandler).accept(IllegalStateException("JobScheduler job limit"))
        assertTrue("failure for new work after Forget left pin/download controls available", app.schedulerUnavailable.value)
        assertEquals(R.string.scheduler_unavailable, app.transfers.issue.value?.message)
    }
}
