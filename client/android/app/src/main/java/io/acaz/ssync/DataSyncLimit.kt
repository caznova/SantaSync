package io.acaz.ssync

/**
 * The app's record of the API 35+ dataSync foreground-service time limit.
 *
 * The system keeps one ledger per app and type (ActiveServices.TimeLimitedFgsInfo), drawn on by
 * [TransferForegroundService] and WorkManager's foreground notifications alike. Once any dataSync
 * service of the app has timed out, every later dataSync `startForeground()` throws
 * `ForegroundServiceStartNotAllowedException` until the app is next on top or a day has passed,
 * and a promoting start that cannot promote crashes the app. So nothing asks for a promotion
 * while the limit is spent, and exports wait for [TransferForegroundService] instead of running
 * without it. The record is a non-secret time: a later process cannot learn of the timeout
 * otherwise. Every method is thread-safe and never waits for transfer work.
 */
internal class DataSyncLimit(
    private val elapsed: () -> Long,
    private val wall: () -> Long,
    private val saved: () -> Long,
    private val save: (Long) -> Unit,
    private val clear: () -> Unit,
) {
    /** How [TransferManager] may ask for [TransferForegroundService]. */
    enum class ServiceStart { Promoting, Plain, None }

    /** Elapsed time of the timeout in force; null while the system would accept a promotion. */
    private var spentAt: Long? = null
    /** The limit lifted while the app was on top; the next accepted promotion proves it. */
    private var unconfirmed = false
    /** Start of the app's current foreground visit; null while it is in the background. */
    private var foregroundAt: Long? = null

    init {
        val at = saved()
        when {
            at > 0 && wall() - at < DAY -> spentAt = elapsed()
            at != 0L -> clear()
        }
    }

    /** Service.onTimeout of a dataSync service, or WorkManager's stop for that reason. Keeps the first record. */
    @Synchronized fun onTimeout() {
        if (spentAt != null) return
        spentAt = elapsed()
        unconfirmed = false
        save(wall())
    }

    /** True while the system would still refuse the export service: exports wait for it. */
    @Synchronized fun spent(): Boolean {
        val at = spentAt ?: return false
        when {
            elapsed() - at >= DAY || wall() - saved() >= DAY -> release(confirmed = true)
            onTop(at) -> release(confirmed = false)
            else -> return true
        }
        return false
    }

    @Synchronized fun onAppForeground() { foregroundAt = elapsed() }

    @Synchronized fun onAppBackground() {
        // Leaving the top is the proof the system stamps itself, so a settled visit is certain.
        if (spentAt?.let { onTop(it) } == true) release(confirmed = true)
        unconfirmed = false
        foregroundAt = null
    }

    /** The system accepted a dataSync promotion: its ledger is open again. */
    @Synchronized fun onPromoted() { unconfirmed = false }

    @Synchronized fun serviceStart(): ServiceStart = when {
        spent() -> ServiceStart.None
        unconfirmed -> ServiceStart.Plain
        else -> ServiceStart.Promoting
    }

    /**
     * Whether a worker may ask WorkManager for its foreground service. Not while the limit is
     * spent. Allowed again as soon as the app's visit on top has reset the system's ledger: a
     * refusal WorkManager would still meet is caught in its own startForeground (2.12), so
     * [ServiceStart.Plain] keeps its caution for the export service alone.
     */
    @Synchronized fun promotionAllowed(): Boolean = !spent()

    /** Whether the app has been on top since [at] for longer than the system needs to notice. */
    private fun onTop(at: Long): Boolean {
        val since = foregroundAt ?: return false
        return elapsed() - maxOf(since, at) >= ON_TOP_SETTLE_MS
    }

    private fun release(confirmed: Boolean) {
        spentAt = null
        unconfirmed = !confirmed
        clear()
    }

    companion object {
        private const val DAY = 24 * 60 * 60 * 1000L
        /** No promotion is asked for before this: the system raises an app to TOP shortly after the activity starts. */
        private const val ON_TOP_SETTLE_MS = 2_000L

        internal fun open(context: android.content.Context): DataSyncLimit {
            // deleteSharedPreferences evicts Android's cached handle, so resolve it on each access.
            fun prefs() = context.getSharedPreferences("datasync-limit", android.content.Context.MODE_PRIVATE)
            return DataSyncLimit(
                elapsed = android.os.SystemClock::elapsedRealtime,
                wall = System::currentTimeMillis,
                saved = { prefs().getLong("spent-at", 0) },
                save = { at -> runCatching { prefs().edit().putLong("spent-at", at).apply() } },
                clear = { runCatching { context.deleteSharedPreferences("datasync-limit") } },
            )
        }
    }
}

/**
 * Service.onTimeout for [TransferForegroundService]: record, then stop at once. The record comes
 * first because the process may die with the service. Nothing waits for a transfer, and the stop
 * is never bound to a start id: stopSelf(startId) does nothing once a newer start exists, while
 * the system crashes the app a few seconds later if a timed-out service is still up. The work of
 * newer starts is not lost either: the limit holds those exports until the app is next on top.
 */
internal inline fun DataSyncLimit.stopOnTimeout(stop: () -> Unit) {
    try { onTimeout() } finally { stop() }
}
