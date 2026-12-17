package io.acaz.ssync

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class ForgetReplayRecoveryTest {
    @get:Rule val temp = TemporaryFolder()

    @Test fun failedCleanupKeepsApprovalForTheNextColdGate() = checkRecovery(restart = true)
    @Test fun failedReplayCanRetryWithoutAnotherProcess() = checkRecovery(restart = false)

    private fun checkRecovery(restart: Boolean) {
        val vault = fake().apply { lock() }
        val calls = mutableListOf<String>()
        val keys = object : SessionKeyStore by MemorySessionKeyStore() {
            override fun load(): ByteArray? = error("Forget must run before session restore")
            override fun clear() { calls += "erase" }
        }
        val core = object : SsyncVault by vault {
            override fun reset() {
                calls += "reset"
                vault.reset()
            }
        }
        val directory = temp.newFolder()
        ForgetJournal(directory).record(emptySet())
        var obstructed = true
        fun coldGate(): SessionGate {
            val journal = ForgetJournal(directory)
            return SessionGate(core, keys,
                retire = { calls += "retire" }, drain = { calls += "drain" }, renew = { calls += "renew" },
                onReset = {
                    calls += "cleanup"
                    if (obstructed) throw SsyncError.Io("Transient cleanup failure")
                },
                resetFinished = { calls += "finish"; journal.finish() },
                pendingForget = {
                    if (!journal.pending()) null else {
                        assertTrue(journal.approved().isEmpty())
                        val cleanup: () -> Unit = { calls += "notices" }
                        cleanup
                    }
                },
            )
        }
        val failed = coldGate()
        try {
            failed.resolve()
            fail("Cleanup failure was not surfaced")
        } catch (error: SsyncError.Io) {
            assertEquals(error, failed.error.value)
            assertEquals(VaultState.NotConfigured, core.state())
            assertTrue("A failed cleanup must leave the confirmation available", ForgetJournal(directory).pending())
            assertEquals(listOf("retire", "erase", "drain", "reset", "cleanup", "notices", "renew"), calls)
        }

        obstructed = false
        calls.clear()
        val recovered = if (restart) coldGate() else failed.also { gate ->
            // Merely recreating the root must not spin on another destructive operation.
            assertEquals(VaultState.Locked, gate.resolve())
            gate.retryApproved(gate.epoch.value - 1)
            assertTrue(calls.isEmpty())
            gate.retryApproved(gate.epoch.value)
        }
        assertEquals(VaultState.NotConfigured, recovered.resolve())
        assertFalse(ForgetJournal(directory).pending())
        assertEquals(listOf("retire", "erase", "drain", "reset", "cleanup", "notices", "finish", "renew"), calls)
    }
}
