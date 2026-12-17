package io.acaz.ssync

import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test

class WindowAdmissionTest {
    @Test fun refreshDispatchedBeforeForgetCannotResolveTheNewInstallation() = runTest {
        var reads = 0
        val core = object : SsyncVault by fake() {
            override fun state(): VaultState { reads++; throw SsyncError.Io("unavailable") }
        }
        val gate = SessionGate(core, MemorySessionKeyStore())
        val oldWindow = AppViewModel(gate, StandardTestDispatcher(testScheduler))
        val queued = launch(start = CoroutineStart.UNDISPATCHED) { oldWindow.refresh() }
        gate.reset() // refresh has dispatched to IO but not entered SessionGate yet
        queued.join()
        assertEquals(0, reads)
        assertEquals(VaultState.NotConfigured, gate.state.value)
        assertNull(gate.error.value)
    }

    @Test fun queuedUnlockCannotSaveASessionForTheReplacement() = runTest {
        val core = fake()
        val keys = MemorySessionKeyStore()
        val gate = SessionGate(core, keys)
        val oldWindow = SetupViewModel(core, gate, StandardTestDispatcher(testScheduler))
        val unlock = launch(start = CoroutineStart.UNDISPATCHED) { oldWindow.unlock(FakeVault.PASSWORD, false) }
        gate.reset()
        core.configure("http://replacement", FakeVault.SERVER_TOKEN, "second")
        unlock.join()
        assertEquals(VaultState.Locked, core.state())
        assertNull(keys.load())
    }

    @Test fun lockFailureFromCoreIsPublishedByGate() {
        val core = object : SsyncVault by fake() {
            override fun lock() { throw SsyncError.Io("lock failed") }
        }
        val gate = SessionGate(core, MemorySessionKeyStore())
        val failure = assertThrows(SsyncError.Io::class.java) { gate.lock() }
        assertSame(failure, gate.error.value)
    }
}
