package io.acaz.ssync

import android.os.Bundle
import androidx.test.platform.app.InstrumentationRegistry
import androidx.work.WorkInfo
import androidx.work.WorkManager
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.*
import org.junit.Test
import java.util.UUID

/** No Activity rule and no enqueue. After Android force-stop an explicit component launch is
 * required to unstop a package. Only initialize WorkManager and watch the original persisted id. */
class BackgroundPinTest {
    /** No UI, enqueue, or manual sync. The host starts the matching installed OS job. */
    @androidx.test.filters.SdkSuppress(minSdkVersion = 34)
    @Test fun periodicSyncDownloadsNewPin() = runBlocking {
        val inst = InstrumentationRegistry.getInstrumentation()
        val app = inst.targetContext.applicationContext as VaultApp
        val wm = WorkManager.getInstance(app)
        val sync = wm.getWorkInfosForUniqueWork(Jobs.SYNC).get().singleOrNull { !it.state.isFinished }
        assertNotNull("no installed periodic sync request", sync)
        requireNotNull(sync)
        assertNotNull(sync.periodicityInfo)
        assertTrue(SyncWorker::class.java.name in sync.tags)
        val scheduler = app.getSystemService(android.app.job.JobScheduler::class.java)
        fun scheduled() = scheduler.pendingJobsInAllNamespaces.entries.flatMap { (ns, jobs) -> jobs.map { ns to it } }
            .singleOrNull { (_, job) -> job.extras.getString("EXTRA_WORK_SPEC_ID") == sync.id.toString() }
        val (namespace, job) = withTimeout(60_000) {
            var pending = scheduled()
            while (pending == null) { kotlinx.coroutines.delay(200); pending = scheduled() }
            pending
        }
        inst.sendStatus(2, Bundle().apply {
            putString("periodicJob", "$namespace:${job.id}:${sync.nextScheduleTimeMillis}")
        })
        val name = "Cedar-periodic-730a.txt"
        withTimeout(180_000) {
            while (app.vault.state() != VaultState.Unlocked || app.vault.search(name, 0u, 1u).singleOrNull()?.local != LocalState.Full)
                kotlinx.coroutines.delay(200)
        }
        val node = app.vault.search(name, 0u, 1u).single()
        assertEquals(PinState.Inherited, node.pin)
        assertArrayEquals(DeviceTest.BODY.toByteArray(), app.vault.read_file(node.id, 0u, 128u))
    }

    @Test fun backgroundResume() {
        val inst = InstrumentationRegistry.getInstrumentation()
        val app = inst.targetContext.applicationContext as VaultApp
        val id = UUID.fromString(InstrumentationRegistry.getArguments().getString("pinJob"))
        inst.sendStatus(2, Bundle().apply { putString("ownedPid", android.os.Process.myPid().toString()) })
        val wm = WorkManager.getInstance(app)
        val terminal = runBlocking { withTimeout(270_000) { wm.getWorkInfoByIdFlow(id).first { it?.state?.isFinished == true } } }
        assertEquals(WorkInfo.State.SUCCEEDED, terminal?.state)
        assertEquals(VaultState.Unlocked, app.gate.resolve())
        assertEquals(4uL, app.vault.list_pins(0u, 1u).single().local_file_count)
    }
}
