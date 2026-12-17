package io.acaz.ssync

import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Test

class DelayedReadTest {
    @Test fun aReadQueuedByAnOldWindowCannotClearTheNewPauseStatus() {
        val app = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
        val args = InstrumentationRegistry.getArguments()
        assertEquals(VaultState.Unlocked, app.gate.resolve())
        // This is the facade held by an already-created viewer/foreground task.
        val old = app.vault
        app.gate.reset()
        app.vault.configure(args.getString("url")!!, args.getString("token")!!, "Cedar-phone-730a")
        app.gate.unlock(args.getString("password")!!, false)
        app.settings.pausedForSpace = true
        try { old.pin_download_step(0u) } catch (_: SsyncError.Cancelled) { /* expected stale admission */ }
        assertTrue("a forgotten window resumed downloads for the new owner", app.settings.pausedForSpace)
    }
}
