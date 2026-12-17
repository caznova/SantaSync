package io.acaz.ssync

import android.os.Bundle
import androidx.test.platform.app.InstrumentationRegistry
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkInfo
import androidx.work.WorkManager
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.*
import org.junit.Test

/** No Activity: on restart it is SyncWorker, not the foreground reconciliation, that runs.
 * The host first syncs a folder with one seed, then imports MARKER under it. It ends only
 * the reported instrumentation process at the barrier between native commit and enqueue.
 */
class KilledSyncContinuationReviewTest {
    private val inst = InstrumentationRegistry.getInstrumentation()
    private val app get() = inst.targetContext.applicationContext as VaultApp

    @Test fun stopAtCommittedPinDelta() {
        assertEquals(VaultState.Unlocked, app.gate.resolve())
        val owner = app.installation
        val index = app.readers.index
        val wm = WorkManager.getInstance(app)
        // Remove even an initial empty reconciliation waiting on an unmetered network.
        // In the scenario the original pin has finished. Replacement work must be eligible.
        app.settings.allowMobileData = true
        wm.cancelUniqueWork(Jobs.PINS).result.get(60, TimeUnit.SECONDS)
        runBlocking { withTimeout(90_000) {
            wm.getWorkInfosForUniqueWorkFlow(Jobs.PINS).first { rows -> rows.all { it.state.isFinished } }
        } }
        val parent = index.search(FOLDER, 0u, 2u).single()
        assertTrue(index.search(MARKER, 0u, 1u).isEmpty())
        index.set_pinned(parent.id, true)
        assertTrue(index.pin_download_step(1_048_576uL).done)
        synchronized(owner) {
            val sync = thread { app.sync(owner) }
            runBlocking { withTimeout(90_000) {
                while (index.search(MARKER, 0u, 1u).isEmpty() || sync.state != Thread.State.BLOCKED ||
                    sync.stackTrace.none { it.className == Installation::class.java.name && it.methodName == "publish" }) delay(20)
            } }
            val child = index.search(MARKER, 0u, 1u).single()
            assertEquals(PinState.Inherited, child.pin)
            assertNotEquals(LocalState.Full, child.local)
            assertFalse(index.pin_download_step(0u).done)
            inst.sendStatus(2, Bundle().apply { putString("ownedPid", android.os.Process.myPid().toString()) })
            failUnlessKilled()
        }
    }

    @Test fun nextBackgroundSyncContinuesAlreadyCommittedPins() = runBlocking {
        val wm = WorkManager.getInstance(app)
        // A regular invocation of the same worker the periodic WorkSpec uses, with no
        // dependence on advancing the OS clock. No test-side pin enqueue or foreground UI.
        val request = OneTimeWorkRequestBuilder<SyncWorker>().build()
        wm.enqueue(request).result.get(60, TimeUnit.SECONDS)
        val terminal = withTimeout(120_000) { wm.getWorkInfoByIdFlow(request.id).first { it?.state?.isFinished == true } }
        assertEquals(WorkInfo.State.SUCCEEDED, terminal?.state)
        assertEquals(VaultState.Unlocked, app.vault.state())
        val index = app.readers.index
        val child = index.search(MARKER, 0u, 1u).single()
        assertEquals(PinState.Inherited, child.pin)
        val full = kotlinx.coroutines.withTimeoutOrNull(90_000) {
            while (index.get_node(child.id).local != LocalState.Full) delay(100)
            true
        } ?: false
        assertTrue("background sync succeeded but never resumed the committed pin; pinWork=" +
            wm.getWorkInfosForUniqueWork(Jobs.PINS).get().map { it.state }, full)
    }

    private fun failUnlessKilled() {
        CountDownLatch(1).await(90, TimeUnit.SECONDS)
        fail("host did not stop the owned process at the commit barrier")
    }

    private companion object {
        const val FOLDER = "ReviewPinHandoffFolder"
        const val MARKER = "ReviewPinHandoffChild.txt"
    }
}
