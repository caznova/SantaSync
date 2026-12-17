package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertTrue
import org.junit.Test

class ResetErrorReviewTest {
    @Test fun installationNoticesSurviveLockAndFailedCoreReset() {
        var refuse = true
        val v = fake { if (refuse && it == "reset") SsyncError.Io("unavailable") else null }
        var cleared = false
        val gate = SessionGate(v, MemorySessionKeyStore(), onReset = {
            org.junit.Assert.assertEquals(VaultState.NotConfigured, v.state())
            cleared = true
        })
        gate.lock()
        org.junit.Assert.assertFalse(cleared)
        org.junit.Assert.assertThrows(SsyncError.Io::class.java) { gate.reset() }
        org.junit.Assert.assertFalse(cleared)
        refuse = false
        gate.reset()
        assertTrue(cleared)
    }

    @Test fun newUnlockRootReceivesTheFailedReset() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = fake { if (it == "reset") SsyncError.Io("unavailable") else null }
        val gate = SessionGate(v, MemorySessionKeyStore())
        val old = SetupViewModel(v, gate, d)
        val epoch = gate.epoch.value
        old.confirmedReset()
        assertTrue("Lock replaced this setup root", gate.epoch.value > epoch)
        val root = AppViewModel(gate, d)
        val new = SetupViewModel(v, gate, d)
        root.refresh(); new.start()
        assertTrue("new root lost the failed reset: old=${old.ui.value.error}, new=${new.ui.value.error}, app=${root.error.value}",
            root.error.value is SsyncError.Io || new.ui.value.error is SsyncError.Io)
    }
}
