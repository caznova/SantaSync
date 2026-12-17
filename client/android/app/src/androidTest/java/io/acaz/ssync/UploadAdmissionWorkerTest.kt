package io.acaz.ssync

import android.annotation.SuppressLint
import androidx.test.platform.app.InstrumentationRegistry
import androidx.work.*
import androidx.work.impl.utils.taskexecutor.WorkManagerTaskExecutor
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Test
import java.util.UUID
import java.util.concurrent.TimeUnit

/** Runs while the real SAF row is queued behind UTC. No test controller performs a retry. */
class UploadAdmissionWorkerTest {
    private fun parameters(app: VaultApp): WorkerParameters {
        val config = app.workManagerConfiguration
        return WorkerParameters(UUID.randomUUID(), Data.EMPTY, emptyList(), WorkerParameters.RuntimeExtras(),
            0, 0, config.executor, Dispatchers.IO, WorkManagerTaskExecutor(config.taskExecutor), config.workerFactory,
            { _, _, _ -> error("unexpected WorkData") }, { _, _, _ -> error("cooldown must precede foreground/drain") })
    }

    /** Real Android preference cache + production reset/worker boundaries, not a map fake. */
    @Test @SuppressLint("RestrictedApi") fun clearForgetReopenAndConcurrentWorkLeaveNoAdmissionFile() {
        val app = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
        val args = InstrumentationRegistry.getArguments()
        val xml = java.io.File(app.applicationInfo.dataDir, "shared_prefs/upload-admission.xml")
        val backup = java.io.File(xml.path + ".bak")
        fun absent() {
            assertEquals(0L, app.uploadRetryGate.remainingMillis())
            assertEquals(0L, UploadRetryGate.open(app).remainingMillis())
            assertFalse("residual admission XML", xml.exists())
            assertFalse("residual admission backup", backup.exists())
        }
        fun configure() {
            app.vault.configure(args.getString("url")!!, args.getString("token")!!, "admission-cleanup")
            app.gate.unlock(args.getString("password")!!, false)
        }
        app.gate.resolve()
        app.gate.reset()
        absent() // Reset on an installation which never received a server hint.
        repeat(2) { app.uploadRetryGate.clear(); absent() }
        configure()
        val worker = TransferWorker(app, parameters(app))
        worker.failed(SsyncError.UploadBusy(90_000))
        assertTrue(xml.isFile)
        assertTrue(UploadRetryGate.open(app).remainingMillis() > 30_000)
        xml.copyTo(backup, overwrite = true) // Android can leave a backup after an interrupted commit.
        app.uploadRetryGate.clear()
        absent()
        worker.failed(SsyncError.UploadBusy(90_000)) // Same owner must write a new, readable store.
        assertTrue(UploadRetryGate.open(app).remainingMillis() > 30_000)

        val owner = app.installation
        val entered = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        val pool = java.util.concurrent.Executors.newFixedThreadPool(2)
        try {
            val publishing = pool.submit {
                owner.publish {
                    entered.countDown()
                    check(release.await(30, TimeUnit.SECONDS))
                    worker.failed(SsyncError.UploadBusy(90_000))
                }
            }
            assertTrue(entered.await(30, TimeUnit.SECONDS))
            // Queue real WorkManager operations too: cancellation must follow earlier enqueues.
            repeat(4) { Jobs.enqueueUploads(app, owner, wakeNow = true) }
            val resetting = pool.submit { app.gate.reset() }
            val limit = System.nanoTime() + TimeUnit.SECONDS.toNanos(15)
            fun blockedAtRetirement() = Thread.getAllStackTraces().any { (thread, frames) ->
                thread.state == Thread.State.BLOCKED && frames.any {
                    it.className == Installation::class.java.name && it.methodName == "retire"
                }
            }
            while (System.nanoTime() < limit && !blockedAtRetirement()) Thread.sleep(10)
            assertTrue("reset reached the production retirement boundary", blockedAtRetirement())
            assertFalse("reset must wait for the admitted publisher", resetting.isDone)
            release.countDown()
            publishing.get(30, TimeUnit.SECONDS)
            resetting.get(60, TimeUnit.SECONDS)
            absent()
            worker.failed(SsyncError.UploadBusy(90_000)) // Late failed drain from retired installation.
            Jobs.enqueueUploads(app, owner, wakeNow = true)
            Jobs.cancelTransfers(app) // Barrier behind the stale enqueue.
            absent()
            assertEquals(ListenableWorker.Result.success(), runBlocking { worker.doWork() })
            configure()
            absent()
            worker.failed(SsyncError.UploadBusy(90_000))
            absent() // Reconfiguration must not revive the old handle/deadline.
            val replacement = TransferWorker(app, parameters(app))
            replacement.failed(SsyncError.UploadBusy(90_000))
            assertTrue(app.uploadRetryGate.remainingMillis() > 30_000)
            assertTrue(UploadRetryGate.open(app).remainingMillis() > 30_000)
            app.gate.reset()
            absent()
            InstrumentationRegistry.getInstrumentation().sendStatus(2, android.os.Bundle().apply {
                putString("uploadAdmissionCleanup", "absent-clear; present-clear; backup; reopen; forget; concurrent-publisher; stale-work; reconfigure=passed")
            })
        } finally {
            release.countDown()
            pool.shutdownNow()
        }
    }

    @Test @SuppressLint("RestrictedApi") fun serverCooldownFencesProductionOwnerAndWakeReplacement() {
        val app = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
        assertTrue(app.gate.admitWorker(app.installation))
        val before = app.vault.transferList(0u, 100u)
        assertTrue(before.any { it.state == TransferJobState.Queued })
        val params = parameters(app)
        val wm = WorkManager.getInstance(app)
        try {
            val worker = TransferWorker(app, params)
            val at = System.currentTimeMillis()
            assertEquals(ListenableWorker.Result.retry(), worker.failed(SsyncError.UploadBusy(90_000)))
            val prefs = app.getSharedPreferences("upload-admission", android.content.Context.MODE_PRIVATE)
            val deadline = prefs.getLong("not-before", 0)
            assertTrue(deadline >= at + 90_000)
            assertTrue(app.uploadRetryGate.remainingMillis() > 30_000)
            assertEquals(ListenableWorker.Result.retry(), runBlocking { worker.doWork() })
            repeat(2) {
                val old = wm.getWorkInfosForUniqueWork(Jobs.UPLOADS).get().map { it.id }.toSet()
                Jobs.enqueueUploads(app, app.installation, wakeNow = true)
                val limit = System.nanoTime() + TimeUnit.SECONDS.toNanos(15)
                var scheduled: WorkInfo? = null
                while (scheduled == null && System.nanoTime() < limit) {
                    scheduled = wm.getWorkInfosForUniqueWork(Jobs.UPLOADS).get().firstOrNull { it.id !in old && !it.state.isFinished }
                    if (scheduled == null) Thread.sleep(20)
                }
                val work = checkNotNull(scheduled)
                assertEquals(NetworkType.CONNECTED, work.constraints.requiredNetworkType)
                assertTrue("wake bypassed server deadline", work.nextScheduleTimeMillis >= deadline)
                assertTrue(work.outputData.keyValueMap.isEmpty())
            }
            assertEquals(before, app.vault.transferList(0u, 100u))
            InstrumentationRegistry.getInstrumentation().sendStatus(2, android.os.Bundle().apply {
                putString("uploadAdmissionOwner", "hint=90000; default=30000; earlyDrain=blocked; replacements=2; rows=unchanged")
            })
        } finally {
            wm.cancelUniqueWork(Jobs.UPLOADS).result.get()
            wm.cancelUniqueWork(Jobs.UPLOAD_WAKE).result.get()
            app.uploadRetryGate.clear()
        }
    }
}
