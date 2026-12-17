package io.acaz.ssync

import android.annotation.SuppressLint
import android.content.Context
import androidx.test.platform.app.InstrumentationRegistry
import androidx.work.*
import androidx.work.impl.utils.taskexecutor.WorkManagerTaskExecutor
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import java.io.File
import java.util.UUID
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit

/** Destructive, self-contained device regression: no configured vault, peer or test scheduler.
 * Run only on a disposable app installation, with instrumentation argument disposable=true.
 * The real preference files and WorkManager database are used throughout. */
@SuppressLint("RestrictedApi")
class RateLimitPersistenceTest {
    private lateinit var app: VaultApp
    private val rateStore = "rate-limit"
    private val uploadStore = "upload-admission"

    @Before fun resetDisposableInstallation() {
        assertEquals("Use a private disposable device", "true",
            InstrumentationRegistry.getArguments().getString("disposable"))
        app = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
        app.gate.resolve()
        app.gate.reset()
    }

    private fun parameters(): WorkerParameters {
        val config = app.workManagerConfiguration
        return WorkerParameters(UUID.randomUUID(), Data.EMPTY, emptyList(), WorkerParameters.RuntimeExtras(),
            0, 0, config.executor, Dispatchers.IO, WorkManagerTaskExecutor(config.taskExecutor), config.workerFactory,
            { _, _, _ -> error("unexpected WorkData") }, { _, _, _ -> error("gate must precede foreground/drain") })
    }

    private fun deadline(store: String) = app.getSharedPreferences(store, Context.MODE_PRIVATE).getLong("not-before", 0)
    private fun xml(store: String) = File(app.applicationInfo.dataDir, "shared_prefs/$store.xml")

    private fun assertPersisted(store: String, expected: Long) {
        assertEquals(expected, deadline(store))
        // A new gate alone could still read Android's cached preferences. Check the committed
        // disk XML too, without deleting the cache (which would also delete the persistent data).
        val parser = android.util.Xml.newPullParser()
        xml(store).inputStream().use { stream ->
            parser.setInput(stream, "UTF-8")
            var found: Long? = null
            while (parser.next() != org.xmlpull.v1.XmlPullParser.END_DOCUMENT) {
                if (parser.eventType == org.xmlpull.v1.XmlPullParser.START_TAG &&
                    parser.name == "long" && parser.getAttributeValue(null, "name") == "not-before") {
                    found = parser.getAttributeValue(null, "value").toLong()
                }
            }
            assertEquals(expected, found)
        }
        assertTrue(UploadRetryGate.open(app, store).remainingMillis() > 0)
    }

    private fun assertAbsent() {
        for (store in listOf(rateStore, uploadStore)) {
            assertEquals(0L, UploadRetryGate.open(app, store).remainingMillis())
            assertFalse("residual $store XML", xml(store).exists())
            assertFalse("residual $store backup", File(xml(store).path + ".bak").exists())
        }
        assertEquals(0L, app.rateLimitGate.remainingMillis())
        assertEquals(0L, app.uploadRetryGate.remainingMillis())
    }

    @Test fun simultaneousHintsKeepMaximumOnDiskAcrossWorkerReplacementAndReopen() {
        val hints = listOf(600_000L, 30_000L, 120_000L, 0L, 60_000L, 900_000L, 1L, 45_000L)
        val pool = Executors.newFixedThreadPool(hints.size)
        try {
            repeat(32) { round ->
                app.rateLimitGate.clear()
                val ready = CountDownLatch(hints.size)
                val start = CountDownLatch(1)
                val before = System.currentTimeMillis()
                // Alternate actual worker publishers and direct shared-gate contention:
                // Installation.publish also serializes workers, and must not mask a missing
                // gate-level max/monitor. Every task gets its own replacement worker.
                val updates = hints.shuffled(java.util.Random(round.toLong())).map { hint ->
                    val worker = TransferWorker(app, parameters())
                    pool.submit {
                        ready.countDown()
                        check(start.await(15, TimeUnit.SECONDS))
                        if (round % 2 == 0) {
                            assertEquals(ListenableWorker.Result.retry(), worker.failed(SsyncError.RateLimited(hint)))
                        } else {
                            recordWorkerRefusal(SsyncError.RateLimited(hint), app.rateLimitGate, app.uploadRetryGate)
                        }
                    }
                }
                try { assertTrue(ready.await(15, TimeUnit.SECONDS)) } finally { start.countDown() }
                updates.forEach { it.get(30, TimeUnit.SECONDS) }
                val after = System.currentTimeMillis()
                val maximum = deadline(rateStore)
                assertTrue("longest hint lost in round $round", maximum >= before + hints.max())
                assertTrue("deadline grew beyond the supplied hints", maximum <= after + hints.max())
                assertPersisted(rateStore, maximum)
                assertEquals(0L, deadline(uploadStore))

                // Replacement workers share the persisted gate and cannot shorten it or enter
                // session restore. An unconfigured worker would return success without this fence.
                repeat(2) {
                    val replacement = TransferWorker(app, parameters())
                    assertEquals(ListenableWorker.Result.retry(), replacement.failed(SsyncError.RateLimited(1)))
                    assertEquals(ListenableWorker.Result.retry(), runBlocking { replacement.doWork() })
                    assertEquals(ListenableWorker.Result.retry(), runBlocking { SyncWorker(app, parameters()).doWork() })
                    assertPersisted(rateStore, maximum)
                }
            }
            val rate = deadline(rateStore)
            TransferWorker(app, parameters()).failed(SsyncError.UploadBusy(1_800_000))
            assertPersisted(rateStore, rate)
            val upload = deadline(uploadStore)
            assertTrue(upload > rate)
            app.rateLimitGate.clear()
            var readEntered = false
            assertEquals(ListenableWorker.Result.success(), runBlocking {
                rateLimitedWork(app.rateLimitGate) { readEntered = true; ListenableWorker.Result.success() }
            })
            assertTrue("upload_busy must not gate reads", readEntered)
            assertPersisted(uploadStore, upload)
            assertEquals(ListenableWorker.Result.success(), runBlocking { SyncWorker(app, parameters()).doWork() })
        } finally {
            pool.shutdownNow()
            assertTrue(pool.awaitTermination(30, TimeUnit.SECONDS))
            app.gate.reset()
        }
        assertAbsent()
    }

    @Test fun forgetWaitsForPublisherClearsBothStoresAndRejectsRetiredWorkers() {
        val owner = app.installation
        val oldWorker = TransferWorker(app, parameters())
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val pool = Executors.newFixedThreadPool(2)
        try {
            val publisher = pool.submit {
                owner.publish {
                    entered.countDown()
                    check(release.await(30, TimeUnit.SECONDS))
                    oldWorker.failed(SsyncError.RateLimited(900_000))
                    oldWorker.failed(SsyncError.UploadBusy(1_800_000))
                    assertPersisted(rateStore, deadline(rateStore))
                    assertPersisted(uploadStore, deadline(uploadStore))
                }
            }
            assertTrue(entered.await(15, TimeUnit.SECONDS))
            repeat(2) { Jobs.enqueueUploads(app, owner, wakeNow = true) }
            val resetting = pool.submit { app.gate.reset() }
            await("Forget blocked at owner retirement") {
                Thread.getAllStackTraces().any { (thread, frames) ->
                    thread.state == Thread.State.BLOCKED && frames.any {
                        it.className == Installation::class.java.name && it.methodName == "retire"
                    }
                }
            }
            assertFalse(resetting.isDone)
            release.countDown()
            publisher.get(30, TimeUnit.SECONDS)
            resetting.get(60, TimeUnit.SECONDS)
            assertFalse(owner.current)
            assertAbsent()
            repeat(2) {
                oldWorker.failed(SsyncError.RateLimited(3_600_000))
                oldWorker.failed(SsyncError.UploadBusy(3_600_000))
                Jobs.enqueueUploads(app, owner, wakeNow = true)
                Jobs.cancelTransfers(app) // barrier after the stale enqueue
                assertEquals(ListenableWorker.Result.success(), runBlocking { oldWorker.doWork() })
                assertAbsent()
            }
            assertTrue(app.installation.current)
            val replacement = TransferWorker(app, parameters())
            replacement.failed(SsyncError.RateLimited(600_000))
            assertPersisted(rateStore, deadline(rateStore))
            assertEquals(0L, deadline(uploadStore))
            app.gate.reset()
            assertAbsent()
        } finally {
            release.countDown()
            pool.shutdownNow()
            assertTrue(pool.awaitTermination(30, TimeUnit.SECONDS))
            app.gate.reset()
        }
    }

    @Test fun realWorkManagerReplacementsRespectBothDeadlinesAndEarlySyncRetries() {
        val wm = WorkManager.getInstance(app)
        try {
            val worker = TransferWorker(app, parameters())
            worker.failed(SsyncError.RateLimited(600_000))
            worker.failed(SsyncError.UploadBusy(300_000))
            repeat(2) { phase ->
                if (phase == 1) worker.failed(SsyncError.UploadBusy(900_000))
                val maximum = maxOf(deadline(rateStore), deadline(uploadStore))
                repeat(2) {
                    val old = wm.getWorkInfosForUniqueWork(Jobs.UPLOADS).get(15, TimeUnit.SECONDS).map { it.id }.toSet()
                    Jobs.enqueueUploads(app, app.installation, wakeNow = true)
                    var scheduled: WorkInfo? = null
                    await("production upload replacement") {
                        scheduled = wm.getWorkInfosForUniqueWork(Jobs.UPLOADS).get(15, TimeUnit.SECONDS)
                            .firstOrNull { it.id !in old && !it.state.isFinished }
                        scheduled != null
                    }
                    val work = checkNotNull(scheduled)
                    assertEquals(WorkInfo.State.ENQUEUED, work.state)
                    assertEquals(NetworkType.CONNECTED, work.constraints.requiredNetworkType)
                    assertTrue("replacement bypassed max(rate, upload)", work.nextScheduleTimeMillis >= maximum)
                    assertTrue(work.outputData.keyValueMap.isEmpty())
                }
            }
            // Real WorkManager constructs and runs SyncWorker, with no initial delay and no
            // TestDriver. Retry (not success on this unconfigured install) proves the early fence.
            repeat(2) {
                val request = OneTimeWorkRequestBuilder<SyncWorker>()
                    .setBackoffCriteria(BackoffPolicy.EXPONENTIAL, 30, TimeUnit.SECONDS).build()
                wm.enqueueUniqueWork(Jobs.SYNC, ExistingWorkPolicy.REPLACE, request).result.get(15, TimeUnit.SECONDS)
                await("real early/replacement SyncWorker retried") {
                    val info = wm.getWorkInfoById(request.id).get(15, TimeUnit.SECONDS)
                    assertFalse("early worker bypassed rate gate: ${info?.state}", info?.state?.isFinished == true)
                    info?.state == WorkInfo.State.ENQUEUED && info.runAttemptCount > 0
                }
            }
        } finally {
            app.gate.reset()
        }
        assertAbsent()
        for (name in listOf(Jobs.SYNC, Jobs.PINS, Jobs.UPLOADS, Jobs.UPLOAD_WAKE)) {
            assertTrue(wm.getWorkInfosForUniqueWork(name).get(15, TimeUnit.SECONDS).all { it.state.isFinished })
        }
    }

    private fun await(description: String, condition: () -> Boolean) {
        val end = System.nanoTime() + TimeUnit.SECONDS.toNanos(15)
        while (System.nanoTime() < end) {
            if (condition()) return
            Thread.sleep(20)
        }
        fail("Timed out: $description")
    }
}
