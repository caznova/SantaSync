package io.acaz.ssync

import android.annotation.SuppressLint
import android.app.NotificationManager
import androidx.test.platform.app.InstrumentationRegistry
import androidx.work.Data
import androidx.work.WorkerParameters
import androidx.work.impl.utils.taskexecutor.WorkManagerTaskExecutor
import com.google.common.util.concurrent.Futures
import java.util.UUID
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertTrue
import org.junit.Test

/** The updater returns success *after* Forget and password unlock of a new installation.
 * No Activity here: a progress notification can only come from the returning worker. */
class AcceptedPromotionTest {
    @Test @SuppressLint("RestrictedApi") fun lateSuccessCannotRunPinsForTheNextInstallation() {
        val app = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
        val args = InstrumentationRegistry.getArguments()
        fun configure() {
            app.vault.configure(args.getString("url")!!, args.getString("token")!!, "Cedar-phone-730a")
            app.gate.unlock(args.getString("password")!!, false)
        }
        if (app.gate.resolve() == VaultState.NotConfigured) configure()
        val config = app.workManagerConfiguration
        var reconfigured = false
        val params = WorkerParameters(UUID.randomUUID(), Data.EMPTY, emptyList(), WorkerParameters.RuntimeExtras(),
            0, 0, config.executor, Dispatchers.IO, WorkManagerTaskExecutor(config.taskExecutor), config.workerFactory,
            { _, _, _ -> error("unexpected WorkData") }, { _, _, _ ->
                app.gate.reset()
                configure()
                // A completed step from the forgotten runner would clear the new owner's status.
                app.settings.pausedForSpace = true
                reconfigured = true
                Futures.immediateVoidFuture()
            })
        runBlocking { PinDownloadWorker(app, params).doWork() }
        assertTrue("updater never completed a replacement installation", reconfigured)
        assertTrue("old worker changed pause status after Forget", app.settings.pausedForSpace)
        assertTrue("old worker posted pin progress in the next installation",
            app.getSystemService(NotificationManager::class.java).activeNotifications.none { it.id == 1 })
    }
}
