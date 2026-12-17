package io.acaz.ssync

import android.annotation.SuppressLint
import android.app.ForegroundServiceStartNotAllowedException
import android.app.NotificationManager
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.test.platform.app.InstrumentationRegistry
import androidx.work.Data
import androidx.work.WorkerParameters
import androidx.work.impl.utils.taskexecutor.WorkManagerTaskExecutor
import java.util.UUID
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test

/** Run after DeviceTest.firstRunAndSync, using its disposable vault and granted notification permission. */
class ResetWorkerRaceReviewTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

    @SuppressLint("RestrictedApi")
    @Test fun latePromotionDenialCannotNotifyForAForgottenInstallation() {
        val app = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
        val config = app.workManagerConfiguration
        fun waitText(s: String) = ui.waitUntil(90_000) { ui.onAllNodesWithText(s).fetchSemanticsNodes().isNotEmpty() }
        fun click(id: Int) { val s = app.getString(id); waitText(s); ui.onNodeWithText(s).performClick() }
        waitText(DeviceTest.PAGES)
        val promoting = CountDownLatch(1)
        val release = CountDownLatch(1)
        val params = WorkerParameters(UUID.randomUUID(), Data.EMPTY, emptyList(), WorkerParameters.RuntimeExtras(),
            0, 0, config.executor, Dispatchers.IO, WorkManagerTaskExecutor(config.taskExecutor), config.workerFactory,
            { _, _, _ -> error("unexpected WorkData") }, { _, _, _ ->
                promoting.countDown()
                check(release.await(120, TimeUnit.SECONDS))
                throw ForegroundServiceStartNotAllowedException("promotion denied")
            })
        val worker = CompletableFuture.runAsync { runBlocking { PinDownloadWorker(app, params).doWork() } }
        try {
            assertTrue("worker did not reach promotion", promoting.await(30, TimeUnit.SECONDS))
            click(R.string.menu); click(R.string.menu_lock); waitText(app.getString(R.string.unlock_title))
            click(R.string.reset_title); waitText(app.getString(R.string.reset_message)); click(R.string.ok)
            waitText(app.getString(R.string.setup_title))
            ui.waitUntil(30_000) { app.gate.state.value == VaultState.NotConfigured }
        } finally { release.countDown() }
        worker.get(30, TimeUnit.SECONDS)
        val active = app.getSystemService(NotificationManager::class.java).activeNotifications
        assertTrue("old worker posted notification after Forget: ${active.map { it.id }}", active.none { it.id == 3 })
        assertTrue("old worker published in-app status after Forget", app.transfers.issue.value == null)
    }
}
