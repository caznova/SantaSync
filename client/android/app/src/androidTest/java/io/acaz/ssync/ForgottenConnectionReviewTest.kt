package io.acaz.ssync

import androidx.test.platform.app.InstrumentationRegistry
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Test

class ForgottenConnectionReviewTest {
    @Test fun admittedConnectionEditCannotReconfigureTheForgottenVault() = runBlocking {
        val app = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
        val args = InstrumentationRegistry.getArguments()
        assertEquals(VaultState.Unlocked, app.gate.resolve())
        val captured = app.readers.index
        val entered = CountDownLatch(1)
        val resume = CountDownLatch(1)
        val window = CoroutineScope(SupervisorJob() + Dispatchers.Default)
        // Delay just the handoff from the admitted blocking IO call to this window's real facade.
        // No network, native return value, session state or publication is simulated.
        val boundary = object : SsyncVault by captured {
            override fun configure(url: String, token: String, device_name: String) {
                entered.countDown()
                check(resume.await(60, TimeUnit.SECONDS))
                captured.configure(url, token, device_name)
            }
        }
        val edit = SetupViewModel(boundary, app.gate, Dispatchers.IO, window)
        val pending = edit.launch { edit.connect(args.getString("url")!!, args.getString("token")!!, "Cedar-phone-730a") }
        try {
            assertTrue(entered.await(60, TimeUnit.SECONDS)) // probe succeeded
            app.gate.lock()
            app.gate.reset()
            assertEquals(VaultState.NotConfigured, app.gate.resolve())
            window.cancel() // like destruction of the editing window's VM
        } finally { resume.countDown(); pending.join(); window.cancel() }
        assertEquals("forgotten connection moved fresh setup back to the unlock page",
            VaultState.NotConfigured, app.gate.resolve())
    }
}
