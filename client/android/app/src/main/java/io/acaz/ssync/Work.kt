package io.acaz.ssync

import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.Context
import android.content.pm.ServiceInfo
import androidx.core.app.NotificationCompat
import androidx.work.*
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/** Only class tags, fixed unique names and the device network constraint go into WorkManager. */
object Jobs {
    const val SYNC = "ssync-sync"
    const val PINS = "ssync-pins"
    /** The durable upload queue's wake/retry (CLIENT_API §7.1); no job data, ever. */
    const val UPLOADS = "ssync-uploads"
    internal const val UPLOAD_WAKE = "ssync-upload-window"
    const val CHANNEL = "transfers"
    internal const val PROGRESS = 1
    internal const val ISSUE = 3
    internal const val UPLOAD_NOTICE = 4
    fun constraints(allowMobile: Boolean): Constraints = Constraints.Builder()
        .setRequiredNetworkType(if (allowMobile) NetworkType.CONNECTED else NetworkType.UNMETERED).build()

    fun periodicSync(context: Context, settings: AppSettings) {
        val req = PeriodicWorkRequestBuilder<SyncWorker>(1, TimeUnit.HOURS).setInitialDelay(1, TimeUnit.HOURS)
            .setConstraints(constraints(settings.allowMobileData)).build()
        schedule(context) { it.enqueueUniquePeriodicWork(SYNC, ExistingPeriodicWorkPolicy.UPDATE, req) }
    }
    private fun pins(settings: AppSettings) = OneTimeWorkRequestBuilder<PinDownloadWorker>()
        .setConstraints(constraints(settings.allowMobileData)).apply {
            // Earlier releases implement expedited work by promoting it *before* doWork,
            // outside our error handler. Use ordinary constrained work on those devices.
            if (android.os.Build.VERSION.SDK_INT >= 31) setExpedited(OutOfQuotaPolicy.RUN_AS_NON_EXPEDITED_WORK_REQUEST)
        }
        .setBackoffCriteria(BackoffPolicy.EXPONENTIAL, 30, TimeUnit.SECONDS).build()
    private val serial = java.util.concurrent.Executors.newSingleThreadExecutor()
    private val pending = java.util.concurrent.atomic.AtomicBoolean()
    private fun schedule(context: Context, owner: Installation? = null, started: () -> Unit = {}, enqueue: (WorkManager) -> Operation?) {
        val app = context.applicationContext as VaultApp
        val admitted = owner ?: app.installation
        serial.execute {
            started()
            if (admitted.current && !app.schedulerUnavailable.value) try {
                val result = enqueue(WorkManager.getInstance(app))?.result ?: return@execute
                result.addListener({
                    try { result.get() } catch (_: Exception) { app.schedulerFailed(admitted) }
                }, Runnable::run)
            } catch (_: Exception) { app.schedulerFailed(admitted) }
        }
    }
    fun enqueuePins(context: Context, settings: AppSettings) {
        val app = context.applicationContext as VaultApp
        if (!pending.compareAndSet(false, true)) return
        schedule(app, started = { pending.set(false) }) { wm ->
            val states = wm.getWorkInfosForUniqueWork(PINS).get(60, TimeUnit.SECONDS).map { it.state }
            if (needsReconcile(states)) wm.enqueueUniqueWork(PINS, ExistingWorkPolicy.APPEND_OR_REPLACE, pins(settings)) else null
        }
    }
    internal fun wakePolicyPins(app: VaultApp, owner: Installation) {
        schedule(app, owner) { wm ->
            val states = wm.getWorkInfosForUniqueWork(PINS).get(60, TimeUnit.SECONDS).map { it.state }
            val policy = when {
                WorkInfo.State.RUNNING !in states -> ExistingWorkPolicy.REPLACE
                needsReconcile(states) -> ExistingWorkPolicy.APPEND_OR_REPLACE
                else -> return@schedule null
            }
            wm.enqueueUniqueWork(PINS, policy, pins(app.settings))
        }
    }

    /** The upload Wi-Fi/LAN policy and the pin mobile-data preference are independent. */
    internal fun enqueueUploads(app: VaultApp, owner: Installation, wakeNow: Boolean = false) {
        schedule(app, owner) { wm ->
            val states = wm.getWorkInfosForUniqueWork(UPLOADS).get(60, TimeUnit.SECONDS).map { it.state }
            val policy = when {
                wakeNow && WorkInfo.State.RUNNING !in states -> ExistingWorkPolicy.REPLACE
                needsReconcile(states) -> ExistingWorkPolicy.APPEND_OR_REPLACE
                else -> return@schedule null
            }
            val delay = maxOf(app.uploadRetryGate.remainingMillis(), app.rateLimitGate.remainingMillis())
            val work = OneTimeWorkRequestBuilder<TransferWorker>()
                .apply {
                    if (delay > 0L) setInitialDelay(delay, TimeUnit.MILLISECONDS)
                    else if (android.os.Build.VERSION.SDK_INT >= 31) {
                        setExpedited(OutOfQuotaPolicy.RUN_AS_NON_EXPEDITED_WORK_REQUEST)
                    }
                }
                .setConstraints(constraints(allowMobile = true))
                .setBackoffCriteria(BackoffPolicy.EXPONENTIAL, 30, TimeUnit.SECONDS).build()
            wm.enqueueUniqueWork(UPLOADS, policy, work)
        }
    }

    /** Delaying a wake must not replace/cancel a running transfer or its retry. */
    internal fun enqueueUploadWake(app: VaultApp, owner: Installation, delayMs: Long) {
        schedule(app, owner) {
            val wake = OneTimeWorkRequestBuilder<UploadWindowWorker>()
                .setInitialDelay(delayMs, TimeUnit.MILLISECONDS).build()
            it.enqueueUniqueWork(UPLOAD_WAKE, ExistingWorkPolicy.REPLACE, wake)
        }
    }
    fun reschedulePins(context: Context, settings: AppSettings) {
        periodicSync(context, settings)
        schedule(context) { it.enqueueUniqueWork(PINS, ExistingWorkPolicy.REPLACE, pins(settings)) }
    }
    /** Ordered after earlier enqueue commands. Stop WorkManager-owned foreground promotions
     * too: cancelling work and fencing the already running app callbacks are both necessary. */
    internal fun cancelTransfers(app: VaultApp) {
        // An enqueue failure doesn't prove there was no earlier running WorkSpec.
        // If cancellation really is unavailable, report reset cleanup failure.
        try {
            serial.submit {
                val wm = WorkManager.getInstance(app)
                for (job in listOf(SYNC, PINS, UPLOADS, UPLOAD_WAKE)) wm.cancelUniqueWork(job).result.get()
            }.get()
        } catch (_: Exception) { throw SsyncError.Io("Could not cancel transfers") }
    }
    private fun builder(context: Context): NotificationCompat.Builder {
        val nm = context.getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(NotificationChannel(CHANNEL, context.getString(R.string.notif_channel), NotificationManager.IMPORTANCE_LOW))
        return NotificationCompat.Builder(context, CHANNEL).setSmallIcon(android.R.drawable.stat_sys_download).setOnlyAlertOnce(true)
    }
    fun foreground(context: Context, text: String, progress: Int?): ForegroundInfo {
        val b = builder(context).setContentTitle(context.getString(R.string.notif_pins_title)).setContentText(text).setOngoing(true)
        if (progress != null) b.setProgress(100, progress, false) else b.setProgress(0, 0, true)
        return ForegroundInfo(PROGRESS, b.build(), ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
    }
    /** Counts and percent only, for the durable upload queue's wake; no name of anything. */
    fun transfersForeground(context: Context, active: Int, progress: Int): ForegroundInfo {
        val b = builder(context).setContentTitle(context.getString(R.string.notif_transfers_title))
            .setContentText(context.getString(R.string.notif_transfers_text, active, progress)).setOngoing(true)
            .setSmallIcon(android.R.drawable.stat_sys_upload).setProgress(100, progress, false)
        return ForegroundInfo(UPLOAD_NOTICE, b.build(), ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
    }
    fun report(app: VaultApp, issue: TransferIssue) {
        app.transfers.issue.value = issue
        notifyIssue(app, issue, ISSUE)
    }
    fun notifyIssue(app: VaultApp, issue: TransferIssue, notificationId: Int) {
        val text = issue.count?.let { app.getString(issue.message, it) } ?: app.getString(issue.message)
        try {
            val n = builder(app).setContentTitle(app.getString(R.string.app_name)).setContentText(text)
                .setStyle(NotificationCompat.BigTextStyle().bigText(text)).build()
            val owner = app.installation
            owner.publish {
                owner.noticeRevision++
                app.getSystemService(NotificationManager::class.java).notify(notificationId, n)
            }
        } catch (_: RuntimeException) { /* The in-app status does not depend on notification permission. */ }
    }
}

internal fun needsReconcile(states: List<WorkInfo.State>) = states.none { it == WorkInfo.State.ENQUEUED || it == WorkInfo.State.BLOCKED }
internal fun retryWorker(e: SsyncError, attempts: Int) =
    attempts < 4 && (e is SsyncError.Network || e is SsyncError.UploadBusy || e is SsyncError.RateLimited || e is SsyncError.Cancelled)

/** Check before session restore, which can itself issue a remote read. The durable gate
 * also covers already-enqueued successors and replacements that ignore initial delay. */
internal suspend fun rateLimitedWork(gate: UploadRetryGate, run: suspend () -> ListenableWorker.Result): ListenableWorker.Result =
    if (gate.remainingMillis() > 0) ListenableWorker.Result.retry() else run()

internal fun recordWorkerRefusal(error: SsyncError, rate: UploadRetryGate, upload: UploadRetryGate) {
    when (error) {
        is SsyncError.RateLimited -> rate.defer(error.retryAfterMillis)
        is SsyncError.UploadBusy -> upload.defer(error.retryAfterMillis)
        else -> Unit
    }
}

/** WorkManager's reason for the stop in force; null before API 31, where it cannot be read. */
internal fun ListenableWorker.stopReasonCompat(): Int? = if (android.os.Build.VERSION.SDK_INT >= 31) getStopReason() else null

/**
 * One worker body under WorkManager's stop of a foreground service the system timed out for its
 * dataSync time (API 35+): Service.onTimeout stops every promoted worker with that reason. The
 * record must not wait for a CancellationException. A body is a blocking call with an `isStopped`
 * probe: once stopped it returns normally ([DrainOutcome.Cancelled], [PinRunOutcome.Stopped]) and
 * the coroutine's cancellation reaches it only afterwards, from withContext. So the stop is read
 * in `finally` on either way out, and a cancellation is passed on as it is.
 */
internal suspend fun <T> recordingServiceTimeout(
    stopped: () -> Boolean,
    stopReason: () -> Int?,
    onTimeout: () -> Unit,
    body: suspend () -> T,
): T {
    try { return body() } finally {
        if (stopped() && stopReason() == WorkInfo.STOP_REASON_FOREGROUND_SERVICE_TIMEOUT) onTimeout()
    }
}

internal abstract class InstallationWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    protected val app = applicationContext as VaultApp
    protected val admitted = app.installation
    protected fun report(issue: TransferIssue) = admitted.publish { Jobs.report(app, issue) }

    final override suspend fun doWork(): Result = withContext(Dispatchers.IO) {
        recordingServiceTimeout({ isStopped }, { stopReasonCompat() }, { app.dataSyncLimit.onTimeout() }) {
            try {
                if (!admitted.current) Result.success() else rateLimitedWork(app.rateLimitGate) {
                    if (app.gate.admitWorker(admitted)) runUnlocked() else Result.success()
                }
            } catch (e: SsyncError) {
                admitted.publish { recordWorkerRefusal(e, app.rateLimitGate, app.uploadRetryGate) }
                if (!e.isLocked()) report(TransferIssue(e.messageId()))
                if (retryWorker(e, runAttemptCount)) Result.retry() else Result.failure()
            }.let { if (admitted.current) it else Result.success() }
        }
    }
    protected abstract suspend fun runUnlocked(): Result
}

internal class SyncWorker(context: Context, params: WorkerParameters) : InstallationWorker(context, params) {
    override suspend fun runUnlocked(): Result { app.syncOnStart(admitted); return Result.success() }
}

/**
 * Drains the durable upload queue after a session restore (CLIENT_API §7.1). The driver itself
 * runs in the core; this worker reclassifies the network first (a cold process starts with
 * `Unknown`, which a Wi-Fi/LAN-only policy must not trust), drains with its own stop probe as the
 * driver's cancel token, and answers with a retry on transient failure or a time-window wake
 * when the policy blocks. Every decision is made against the core's policy, never a local guess.
 */
internal class TransferWorker(context: Context, params: WorkerParameters) : InstallationWorker(context, params) {
    override suspend fun getForegroundInfo(): ForegroundInfo {
        if (!admitted.current) throw SsyncError.Cancelled()
        return Jobs.transfersForeground(applicationContext, app.transferManager.queuedCount.value, 0)
    }
    override suspend fun runUnlocked(): Result {
        val manager = app.transferManager
        // A pre-existing successor or a policy/network wake may already be runnable. Recheck
        // the durable deadline at the actual drain owner, not just when building a WorkSpec.
        val remaining = app.uploadRetryGate.remainingMillis()
        if (remaining > 0) {
            Jobs.enqueueUploadWake(app, admitted, remaining)
            return Result.retry()
        }
        // While the dataSync limit is spent (API 35+) the system refuses the promotion: without
        // it, the queue drains as ordinary work and keeps every journal.
        val promoted = if (!app.dataSyncLimit.promotionAllowed()) false else try { setForeground(getForegroundInfo()); true }
        catch (e: kotlinx.coroutines.CancellationException) { throw e }
        catch (_: Exception) { false }
        if (!admitted.current) return Result.success()
        return when (val outcome = manager.backgroundDrain(admitted, { isStopped }) { active, percent ->
            if (promoted && !isStopped) runCatching {
                val info = Jobs.transfersForeground(app, active, percent)
                app.getSystemService(NotificationManager::class.java).notify(info.notificationId, info.notification)
            }
        }) {
            DrainOutcome.Ran -> Result.success()
            is DrainOutcome.Blocked -> when (outcome.reason) {
                PolicyBlockReason.Network -> Result.retry()
                PolicyBlockReason.Schedule -> { manager.scheduleWindow(admitted); Result.success() }
                PolicyBlockReason.Paused -> Result.success()
            }
            DrainOutcome.Cancelled -> Result.success() // stopped work is rescheduled by WorkManager
            is DrainOutcome.Failed -> failed(outcome.error)
        }
    }

    internal fun failed(error: SsyncError): Result {
        // Persist even on the final attempt: a user/network/policy wake must not
        // erase the server deadline. No row is failed, removed, or resumed here.
        admitted.publish { recordWorkerRefusal(error, app.rateLimitGate, app.uploadRetryGate) }
        return if (retryWorker(error, runAttemptCount)) Result.retry() else {
            app.transferManager.reportDrainError(admitted, error)
            Result.success() // do not poison a queued successor; rows remain available for user retry
        }
    }
}

internal class UploadWindowWorker(context: Context, params: WorkerParameters) : InstallationWorker(context, params) {
    override suspend fun runUnlocked(): Result {
        app.transferManager.onPolicyChanged(admitted)
        return Result.success()
    }
}

/**
 * The foreground service of the pin worker: pins never run without it. Nothing is downloaded
 * while the dataSync limit (API 35+) holds that service, or when the system refuses the promotion.
 * The pins stay intact and [deferred] reports why, where a bare success would report a run that did
 * nothing; the next foreground reconciliation checks what remains even if sync_now reports no
 * index changes. Don't loop on denial: the caller still answers WorkManager with a success.
 * False when the pins wait for a later run.
 */
internal suspend fun pinForegroundService(limit: DataSyncLimit, deferred: (TransferIssue) -> Unit, promote: suspend () -> Unit): Boolean {
    if (!limit.promotionAllowed()) { deferred(TransferIssue(R.string.pin_deferred)); return false }
    try { promote() }
    catch (e: kotlinx.coroutines.CancellationException) { throw e }
    catch (_: Exception) { deferred(TransferIssue(R.string.pin_deferred)); return false }
    return true
}

internal class PinDownloadWorker(context: Context, params: WorkerParameters) : InstallationWorker(context, params) {
    override suspend fun getForegroundInfo(): ForegroundInfo {
        if (!admitted.current) throw SsyncError.Cancelled()
        return Jobs.foreground(applicationContext, "", null)
    }
    override suspend fun runUnlocked(): Result {
        val service = pinForegroundService(app.dataSyncLimit, { report(it) }) { setForeground(getForegroundInfo()) }
        if (!service) return Result.success()
        if (!admitted.current) return Result.success()
        var total = 0L
        val vault = app.deviceVault(admitted)
        vault.setNetworkClass(currentNetworkClass(app))
        val outcome = try { app.pinRunner(admitted).run(isStopped = { isStopped }) { p ->
            // PinDownloadRunner publishes this callback under the admission fence.
            total += p.downloaded_bytes.toLong()
            val all = total + p.remaining_bytes.toLong()
            val text = app.getString(R.string.notif_pins_text, formatBytes(total), formatBytes(all), p.remaining_files.toLong())
            val info = Jobs.foreground(app, text, percent(total, all))
            admitted.noticeRevision++
            app.getSystemService(NotificationManager::class.java).notify(info.notificationId, info.notification)
        } } catch (_: SsyncError.PolicyBlocked) {
            return when (vault.transferPolicyBlock()) {
                PolicyBlockReason.Network, null -> Result.retry()
                PolicyBlockReason.Schedule -> { app.transferManager.scheduleWindow(admitted); Result.success() }
                PolicyBlockReason.Paused -> Result.success()
            }
        }
        return when (outcome) {
            PinRunOutcome.Done -> Result.success()
            is PinRunOutcome.Paused -> { report(TransferIssue(R.string.paused_space_text)); Result.success() }
            PinRunOutcome.Stalled -> { report(TransferIssue(R.string.pin_stalled)); Result.failure() }
            is PinRunOutcome.Failed -> { report(TransferIssue(R.string.failed_files, outcome.count.toLong())); Result.failure() }
            PinRunOutcome.Stopped -> Result.retry()
        }
    }
}
