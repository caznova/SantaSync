package io.acaz.ssync

import android.Manifest
import android.annotation.SuppressLint
import android.app.Notification
import android.app.NotificationManager
import android.content.Context
import android.os.Build
import androidx.lifecycle.Lifecycle
import androidx.test.core.app.ActivityScenario
import androidx.test.platform.app.InstrumentationRegistry
import androidx.work.Configuration
import androidx.work.ListenableWorker
import androidx.work.NetworkType
import androidx.work.WorkInfo
import androidx.work.WorkerFactory
import androidx.work.WorkerParameters
import androidx.work.impl.Scheduler
import androidx.work.impl.StartStopToken
import androidx.work.impl.WorkDatabase
import androidx.work.impl.WorkManagerImpl
import androidx.work.impl.close
import androidx.work.impl.model.WorkGenerationalId
import androidx.work.impl.model.WorkSpec
import androidx.work.impl.schedulers
import androidx.work.impl.utils.taskexecutor.WorkManagerTaskExecutor
import com.google.common.util.concurrent.Futures
import java.io.File
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import kotlinx.coroutines.cancel
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withTimeout
import org.junit.Assert.*
import org.junit.Assume.assumeTrue
import org.junit.Test

@SuppressLint("RestrictedApi")
class DeferredPinWorkManagerDeviceTest {
    @Test fun spentBudgetDefersPinAndSettledForegroundRunsNewUniqueWork() {
        assumeTrue(Build.VERSION.SDK_INT >= 35)
        val inst = InstrumentationRegistry.getInstrumentation()
        val app = inst.targetContext.applicationContext as VaultApp
        check(!WorkManagerImpl.isInitialized() && !app.filesDir.resolve("vault").exists()) {
            "Run alone with fresh disposable app data"
        }
        val notifications = app.getSystemService(NotificationManager::class.java)
        inst.uiAutomation.grantRuntimePermission(app.packageName, Manifest.permission.POST_NOTIFICATIONS)
        check(notifications.activeNotifications.none { it.id == Jobs.ISSUE || it.id == Jobs.PROGRESS })

        val temp = kotlin.io.path.createTempDirectory(app.cacheDir.toPath(), "deferred-pin-").toFile()
        val fake = FakeVault(File(temp, "data"), File(temp, "cache")).apply {
            configure("https://fixture.invalid", FakeVault.SERVER_TOKEN, "pin-fixture")
            unlock_with_password(FakeVault.PASSWORD)
        }
        val docs = fake.list_children(ROOT_ID, SortKey.Name, false, 0u, 100u).single { it.display_name == "เอกสาร" }
        val pin = fake.list_children(docs.id, SortKey.Name, false, 0u, 100u)
            .single { it.display_name.endsWith(".pdf") }
        val syncs = AtomicInteger()
        val downloads = AtomicInteger()
        val promotions = AtomicInteger()
        val vault = object : SsyncVault by fake {
            override fun sync_now() = fake.sync_now().also { syncs.incrementAndGet() }
            override fun pin_download_step(max_bytes: ULong): PinProgress {
                if (max_bytes > 0uL) {
                    check(promotions.get() > 0) { "Download preceded foreground promotion" }
                    downloads.incrementAndGet()
                }
                return fake.pin_download_step(max_bytes)
            }
        }
        val gate = SessionGate(vault, object : SessionKeyStore {
            override fun save(key: ByteArray) = error("Unexpected session persistence")
            override fun load(): ByteArray? = null
            override fun clear() = Unit
        })
        val elapsed = AtomicLong(10_000L)
        val wall = 1_700_000_000_000L
        val saved = AtomicLong()
        val limit = DataSyncLimit(elapsed::get, { wall }, saved::get, saved::set, { saved.set(0) })
        val scheduled = ConcurrentHashMap.newKeySet<WorkGenerationalId>()
        val scheduler = object : Scheduler {
            override fun schedule(vararg workSpecs: WorkSpec) {
                workSpecs.forEach { scheduled.add(WorkGenerationalId(it.id, it.generation)) }
            }
            override fun cancel(workSpecId: String) { scheduled.removeAll { it.workSpecId == workSpecId } }
            override fun hasLimitedSchedulingSlots() = true
        }
        val executor = Executors.newSingleThreadExecutor()
        val config = Configuration.Builder().setTaskExecutor(executor)
            .setExecutor(executor).setClock { wall }
            .setDefaultProcessName("${app.packageName}:unused_pin_fixture_process")
            .setWorkerFactory(object : WorkerFactory() {
                override fun createWorker(appContext: Context, workerClassName: String, workerParameters: WorkerParameters): ListenableWorker {
                    val params = workerParameters
                    check(workerClassName == PinDownloadWorker::class.java.name)
                    check(params.inputData.keyValueMap.isEmpty())
                    return PinDownloadWorker(appContext, WorkerParameters(
                        params.id, params.inputData, params.tags, params.runtimeExtras, params.runAttemptCount,
                        params.generation, params.backgroundExecutor, params.workerContext, params.taskExecutor,
                        params.workerFactory, params.progressUpdater,
                        { _, id, foreground ->
                            check(id == params.id && foreground.notificationId == Jobs.PROGRESS)
                            check(foreground.foregroundServiceType == android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
                            promotions.incrementAndGet()
                            Futures.immediateVoidFuture()
                        },
                    ))
                }
            }).build()
        val tasks = WorkManagerTaskExecutor(config.taskExecutor)
        val db = WorkDatabase.create(app, tasks.serialTaskExecutor, config.clock, true)
        val wm = WorkManagerImpl(app, config, tasks, workDatabase = db, schedulersCreator = schedulers(scheduler))

        @Suppress("UNCHECKED_CAST")
        val windows = VaultApp::class.java.getDeclaredField("activeWindow").apply { isAccessible = true }
            .get(app) as MutableStateFlow<Window>
        val previousWindow = windows.value
        val previousIssue = app.transfers.issue.value
        val previousSchedulerStatus = app.schedulerUnavailable.value
        val window = Window(gate.epoch.value, app.Readers(vault))
        val swaps = linkedMapOf<java.lang.reflect.Field, Any?>()
        fun swap(name: String, value: Lazy<*>) {
            val field = VaultApp::class.java.getDeclaredField("$name\$delegate").apply { isAccessible = true }
            swaps[field] = field.get(app)
            field.set(app, value)
        }
        fun noCooldown() = UploadRetryGate({ 0L }, { error("Unexpected cooldown") }, {})
        fun work() = wm.getWorkInfosForUniqueWork(Jobs.PINS).get(5, SECONDS)
        fun await(label: String, predicate: () -> Boolean) {
            val deadline = System.nanoTime() + SECONDS.toNanos(15)
            while (!predicate()) {
                check(System.nanoTime() < deadline) { "Timed out waiting for $label" }
                Thread.sleep(20)
            }
        }

        fun startAndAwaitSuccess(info: WorkInfo) {
            assertEquals(WorkInfo.State.ENQUEUED, info.state)
            assertEquals(NetworkType.UNMETERED, info.constraints.requiredNetworkType)
            val id = WorkGenerationalId(info.id.toString(), info.generation)
            await("WorkManager scheduling $id") { scheduled.remove(id) }
            assertTrue(wm.processor.startWork(StartStopToken(id)))
            val terminal = runBlocking {
                withTimeout(15_000) { wm.getWorkInfoByIdFlow(info.id).first { it?.state?.isFinished == true }!! }
            }
            assertEquals(WorkInfo.State.SUCCEEDED, terminal.state)
            assertEquals(1, terminal.runAttemptCount)
            assertTrue(terminal.outputData.keyValueMap.isEmpty())
        }

        var scenario: ActivityScenario<MainActivity>? = null
        try {
            WorkManagerImpl.setDelegate(wm)
            inst.runOnMainSync {
                swap("core", lazyOf(vault))
                swap("transferVault", lazyOf(vault))
                swap("gate", lazyOf(gate))
                swap("settings", lazyOf(MemorySettings(minFreeBytes = 0)))
                swap("dataSyncLimit", lazyOf(limit))
                swap("rateLimitGate", lazyOf(noCooldown()))
                swap("uploadRetryGate", lazyOf(noCooldown()))
                swap("transferManager", lazy { TransferManager(app,
                    sourceStoreFile = File(temp, "sources"), exportStoreDirectory = File(temp, "exports")) })
                app.transfers.issue.value = null
                windows.value = window
            }
            scenario = ActivityScenario.launch(MainActivity::class.java)
            await("initial unchanged sync") { syncs.get() == 1 }
            scenario.moveToState(Lifecycle.State.CREATED)
            assertTrue(work().isEmpty())

            limit.onTimeout()
            elapsed.addAndGet(2_000)
            assertTrue("the stopped Activity must not lift the simulated limit", limit.spent())
            fake.set_pinned(pin.id, true)
            val pending = fake.list_pins(0u, 2u).single()
            assertTrue(fake.pin_download_step(1u).downloaded_bytes > 0uL)
            val partial = fake.list_pins(0u, 2u).single()
            assertEquals(0uL, pending.local_bytes)
            assertTrue(partial.local_bytes in 1uL until partial.total_bytes)
            Jobs.enqueuePins(app, app.settings)
            await("first unique pin work") { work().size == 1 }
            val deferred = work().single()
            startAndAwaitSuccess(deferred)
            assertEquals(0, promotions.get())
            assertEquals(0, downloads.get())
            assertEquals(partial, fake.list_pins(0u, 2u).single())
            assertEquals(wall, saved.get())
            assertEquals(TransferIssue(R.string.pin_deferred), app.transfers.issue.value)
            await("deferred Pin notification") {
                notifications.activeNotifications.any { it.id == Jobs.ISSUE }
            }
            val notice = notifications.activeNotifications.single { it.id == Jobs.ISSUE }.notification
            val message = app.getString(R.string.pin_deferred)
            assertEquals(Jobs.CHANNEL, notice.channelId)
            assertEquals(message, notice.extras.getCharSequence(Notification.EXTRA_TEXT).toString())
            assertEquals(message, notice.extras.getCharSequence(Notification.EXTRA_BIG_TEXT).toString())
            assertTrue(notifications.activeNotifications.none { it.id == Jobs.PROGRESS })
            assertEquals(listOf(WorkInfo.State.SUCCEEDED), work().map { it.state })

            scenario.moveToState(Lifecycle.State.RESUMED)
            await("foreground reconciliation after unchanged sync") {
                syncs.get() == 2 && work().any { it.id != deferred.id }
            }
            assertEquals(wall, saved.get())
            elapsed.addAndGet(2_000)
            val retry = work().single { it.id != deferred.id }
            assertEquals(0, retry.runAttemptCount)
            startAndAwaitSuccess(retry)
            assertEquals(0L, saved.get())
            assertEquals(1, promotions.get())
            assertEquals(1, downloads.get())
            val complete = fake.list_pins(0u, 2u).single()
            assertEquals(pin.id, complete.node.id)
            assertEquals(pending.total_bytes, complete.local_bytes)
            assertTrue(fake.pin_download_step(0u).done)
            assertEquals(setOf(deferred.id, retry.id), work().map { it.id }.toSet())
            assertTrue(work().all { it.state == WorkInfo.State.SUCCEEDED })
            assertFalse(app.schedulerUnavailable.value)
        } finally {
            scenario?.close()
            gate.commands.cancel()
            window.readers.owner.retire()
            try {
                Jobs.cancelTransfers(app)
            } finally {
                inst.runOnMainSync {
                    app.autoLock.stop()
                    windows.value = previousWindow
                    app.transfers.issue.value = previousIssue
                    app.schedulerUnavailable.value = previousSchedulerStatus
                    swaps.entries.toList().asReversed().forEach { (field, value) -> field.set(app, value) }
                }
                notifications.cancel(Jobs.ISSUE)
                notifications.cancel(Jobs.PROGRESS)
                WorkManagerImpl.setDelegate(null)
                wm.close()
                executor.shutdownNow()
                temp.deleteRecursively()
            }
        }
    }
}
