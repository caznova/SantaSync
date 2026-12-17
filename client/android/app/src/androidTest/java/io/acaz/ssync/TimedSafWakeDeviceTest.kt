package io.acaz.ssync

import android.app.job.JobScheduler
import android.os.Bundle
import androidx.test.filters.SdkSuppress
import androidx.test.platform.app.InstrumentationRegistry
import androidx.work.WorkManager
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Test

/** No Activity and no direct drain call; run the actual persisted JobScheduler wake at its due time. */
class TimedSafWakeDeviceTest {
    @SdkSuppress(minSdkVersion = 34)
    @Test fun timedSafWakeDrainsWithoutActivity() = runBlocking {
        val inst = InstrumentationRegistry.getInstrumentation()
        val app = inst.targetContext.applicationContext as VaultApp
        val name = checkNotNull(InstrumentationRegistry.getArguments().getString("safTimed"))
        val wm = WorkManager.getInstance(app)
        val scheduler = app.getSystemService(JobScheduler::class.java)
        suspend fun resolveJob(): String = withTimeout(60_000) {
            while (true) {
                val wake = wm.getWorkInfosForUniqueWork(Jobs.UPLOAD_WAKE).get().firstOrNull {
                    !it.state.isFinished && UploadWindowWorker::class.java.name in it.tags
                }
                if (wake != null) {
                    for ((ns, jobs) in scheduler.pendingJobsInAllNamespaces) {
                        val job = jobs.firstOrNull { it.extras.getString("EXTRA_WORK_SPEC_ID") == wake.id.toString() }
                        if (job != null) return@withTimeout "$ns:${job.id}:${wake.nextScheduleTimeMillis}"
                    }
                }
                delay(200)
            }
            error("Unreachable")
        }
        inst.sendStatus(2, Bundle().apply { putString("periodicJob", resolveJob()) })
        withTimeout(120_000) {
            while (app.vault.state() != VaultState.Unlocked || app.vault.transferList(0u, 100u).none {
                    it.name == name && it.state == TransferJobState.Done
                }) delay(200)
        }
        check(app.vault.lookupExactChildren(ROOT_ID, name).size == 1)
    }
}
