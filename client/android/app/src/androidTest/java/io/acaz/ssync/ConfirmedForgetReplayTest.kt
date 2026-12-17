package io.acaz.ssync

import android.app.NotificationManager
import android.os.Bundle
import androidx.compose.ui.test.junit4.v2.createEmptyComposeRule
import androidx.test.core.app.ActivityScenario
import androidx.work.Data
import androidx.work.WorkerParameters
import androidx.work.impl.utils.taskexecutor.WorkManagerTaskExecutor
import com.google.common.util.concurrent.Futures
import java.util.UUID
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.runBlocking
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.test.platform.app.InstrumentationRegistry
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test

/** Independent encoding of the OS identities visible when the confirmation opens. */
internal fun approvalFingerprints(app: VaultApp): String = app.getSystemService(NotificationManager::class.java)
    .activeNotifications.map { n ->
        val bytes = java.io.ByteArrayOutputStream()
        java.io.DataOutputStream(bytes).use { out ->
            out.writeInt(n.id); out.writeLong(n.postTime); out.writeBoolean(n.tag != null)
            n.tag?.let { out.write(it.toByteArray(Charsets.UTF_8)) }
        }
        android.util.Base64.encodeToString(java.security.MessageDigest.getInstance("SHA-256").digest(bytes.toByteArray()), android.util.Base64.NO_WRAP)
    }.sorted().joinToString(",", prefix = "[", postfix = "]")

/** Complement the kill after reset: a durable approval must suffice even before native reset starts. */
class ConfirmedForgetReplayTest {
    @get:Rule val ui = createEmptyComposeRule()
    private val app get() = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
    private val nm get() = app.getSystemService(NotificationManager::class.java)
    private fun shown(id: Int) = ui.onAllNodesWithText(app.getString(id)).fetchSemanticsNodes().isNotEmpty()

    @Test fun killConfirmedForgetBeforeReset() = ActivityScenario.launch(MainActivity::class.java).use {
        ui.waitUntil(90_000) { app.gate.state.value == VaultState.Unlocked }
        app.gate.lock()
        ui.waitUntil(60_000) { shown(R.string.reset_title) }
        // Do not let a separate empty reconciliation race the deliberately delayed worker.
        Jobs.cancelTransfers(app)
        val id = ShareIssue.Io.message
        app.shareInbox.record(id)
        Jobs.notifyIssue(app, TransferIssue(id), id)
        ui.waitUntil(30_000) { nm.activeNotifications.any { it.id == id } }
        val expected = approvalFingerprints(app)
        ui.onNodeWithText(app.getString(R.string.reset_title)).performClick()
        ui.waitUntil(30_000) { shown(R.string.reset_message) }
        // Simulate an already admitted operation which the real reset must drain.
        val owner = app.installation
        owner.call {
            ui.onNodeWithText(app.getString(R.string.ok)).performClick()
            ui.waitUntil(30_000) { !owner.current && Thread.getAllStackTraces().values.any { stack ->
                stack.any { it.className == CallFence::class.java.name && it.methodName == "awaitDrain" }
            } }
            assertTrue(app.filesDir.resolve("vault/header").exists())
            assertTrue(app.filesDir.resolve("vault/store.db").exists())
            // A different Android identity posted after approval. Never blanket-cancel on replay.
            val listed = nm.activeNotifications.single { it.id == id && it.tag == null }
            nm.notify(LATER, id, listed.notification)
            ui.waitUntil(30_000) { nm.activeNotifications.any { it.tag == LATER } }
            InstrumentationRegistry.getInstrumentation().sendStatus(2, Bundle().apply {
                putString("expectedPlan", expected)
                putString("ownedPid", android.os.Process.myPid().toString())
            })
            CountDownLatch(1).await(90, TimeUnit.SECONDS)
            fail("controller did not kill the approved reset")
        }
    }

    @Test @android.annotation.SuppressLint("RestrictedApi") fun replayOnlyWhatWasConfirmed() {
        // WorkManager may construct a worker of the forgotten queue before an Activity
        // opens the vault. Delay its admission until the replacement is unlocked.
        val config = app.workManagerConfiguration
        var promoted = false
        val params = WorkerParameters(UUID.randomUUID(), Data.EMPTY, emptyList(), WorkerParameters.RuntimeExtras(),
            0, 0, config.executor, Dispatchers.IO, WorkManagerTaskExecutor(config.taskExecutor), config.workerFactory,
            { _, _, _ -> error("unexpected WorkData") }, { _, _, _ -> promoted = true; Futures.immediateVoidFuture() })
        val oldWorker = PinDownloadWorker(app, params)
        ActivityScenario.launch(MainActivity::class.java).use {
            ui.waitUntil(90_000) { shown(R.string.setup_title) }
            assertEquals(VaultState.NotConfigured, app.vault.state())
            assertTrue(app.shareInbox.pending.value.isEmpty())
            ui.waitUntil(30_000) { nm.activeNotifications.none { it.id == ShareIssue.Io.message && it.tag == null } }
            try {
                assertTrue("cleanup cancelled an unapproved notification", nm.activeNotifications.any { it.tag == LATER })
            } finally { nm.cancel(LATER, ShareIssue.Io.message) }
            val args = InstrumentationRegistry.getArguments()
            app.vault.configure(args.getString("url")!!, args.getString("token")!!, "replacement")
            app.gate.unlock(args.getString("password")!!, false)
            runBlocking { oldWorker.doWork() }
            assertFalse("worker admitted before cold Forget replay was promoted for the replacement", promoted)
        }
    }

    private companion object { const val LATER = "post-approval" }
}
