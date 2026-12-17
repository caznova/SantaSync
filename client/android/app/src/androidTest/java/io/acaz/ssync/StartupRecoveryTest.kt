package io.acaz.ssync

import androidx.compose.ui.test.junit4.v2.createEmptyComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.test.core.app.ActivityScenario
import androidx.test.platform.app.InstrumentationRegistry
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkInfo
import androidx.work.WorkManager
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test

class StartupRecoveryTest {
    @get:Rule val ui = createEmptyComposeRule()
    private val app get() = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
    private fun shown(id: Int) = ui.onAllNodesWithText(app.getString(id)).fetchSemanticsNodes().isNotEmpty()
    private fun click(id: Int) = ui.onNodeWithText(app.getString(id)).performClick()

    @Test fun retryConfirmedCleanup() = ActivityScenario.launch(MainActivity::class.java).use {
        ui.waitUntil(60_000) { app.gate.state.value == VaultState.Unlocked }
        app.gate.lock()
        ui.waitUntil(30_000) { shown(R.string.reset_title) }
        click(R.string.reset_title)
        ui.waitUntil(30_000) { shown(R.string.reset_message) }
        val dir = app.noBackupFilesDir
        try {
            val old = app.installation
            old.call {
                click(R.string.ok)
                ui.waitUntil(30_000) { !old.current && app.forgetJournal.pending() }
                // Native reset clears its own subdirectories. Unlinking the approval in
                // their parent is the last cleanup step; make just that step fail.
                assertTrue(dir.setWritable(false, false))
            }
            ui.waitUntil(30_000) { shown(R.string.err_io) }
            assertEquals(VaultState.NotConfigured, app.vault.state())
            assertTrue(app.forgetJournal.pending())
        } finally { assertTrue(dir.setWritable(true, true)) }
        assertTrue("pending approved cleanup has no retry on setup", shown(R.string.retry))
        click(R.string.retry)
        ui.waitUntil(30_000) { shown(R.string.setup_connect) && !app.forgetJournal.pending() }
        assertFalse(shown(R.string.err_io))
    }

    private fun withObstruction(test: () -> Unit) {
        assertEquals(VaultState.Unlocked, app.gate.resolve())
        val blobs = app.noBackupFilesDir.resolve("vault-cache/blobs").apply { mkdirs() }
        val shard = (0..255).map { blobs.resolve("%02x".format(it)) }.first { !it.exists() }
        assertTrue(shard.createNewFile())
        try {
            try { app.vault.pin_download_step(0u); fail("obstruction did not affect reconciliation") }
            catch (_: SsyncError.Io) { }
            test()
        } finally { assertTrue(shard.delete()) }
    }

    @Test fun foregroundSyncDespiteCacheFault() = withObstruction {
        val marker = "ForegroundFaultProbe.txt"
        assertTrue(app.vault.search(marker, 0u, 1u).isEmpty())
        ActivityScenario.launch(MainActivity::class.java).use {
            ui.waitUntil(30_000) { app.transfers.issue.value?.message == R.string.err_io }
            ui.waitUntil("foreground index sync suppressed by cache fault", 15_000) { app.vault.search(marker, 0u, 1u).isNotEmpty() }
        }
    }

    @Test fun workerSyncDespiteCacheFault() = withObstruction {
        val marker = "WorkerFaultProbe.txt"
        assertTrue(app.vault.search(marker, 0u, 1u).isEmpty())
        val request = OneTimeWorkRequestBuilder<SyncWorker>().build()
        val wm = WorkManager.getInstance(app)
        wm.enqueue(request).result.get(30, TimeUnit.SECONDS)
        val result = runBlocking { withTimeout(60_000) { wm.getWorkInfoByIdFlow(request.id).first { it?.state?.isFinished == true } } }
        assertEquals(WorkInfo.State.SUCCEEDED, result?.state)
        assertTrue(app.vault.search(marker, 0u, 1u).isNotEmpty())
        assertEquals(R.string.err_io, app.transfers.issue.value?.message)
    }
}
