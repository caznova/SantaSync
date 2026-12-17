package io.acaz.ssync

import android.app.Notification
import android.app.ForegroundServiceStartNotAllowedException
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.launch

/**
 * Keeps process-local exports running while the app is backgrounded. The queue itself is
 * process-local RAM state owned by [TransferManager]; this service only carries a
 * **generic** notification on [Jobs.CHANNEL] with its own id, so no file name, path or
 * count of a specific transfer ever reaches the notification shade.
 *
 * API 35+ bounds dataSync foreground time (6 h per 24 h) and calls [onTimeout] when it is up.
 * The service then stops at once and [DataSyncLimit] keeps the app from asking for it again
 * until the system would agree; the rows themselves are never cancelled or failed for it.
 */
class TransferForegroundService : Service() {
    companion object {
        /** Dedicated id: never collides with the pin/sync notifications. */
        const val NOTIFICATION_ID = 11
    }

    private var watch: Job? = null
    /** Latest delivered start; main thread only. */
    private var lastStartId = 0

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val app = application as VaultApp
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(
            NotificationChannel(Jobs.CHANNEL, getString(R.string.notif_channel), NotificationManager.IMPORTANCE_LOW),
        )
        lastStartId = startId
        try {
            ServiceCompat.startForeground(this, NOTIFICATION_ID, notification(app), ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        } catch (e: IllegalStateException) {
            if (android.os.Build.VERSION.SDK_INT < 35 || e !is ForegroundServiceStartNotAllowedException) throw e
            // The dataSync time limit is spent (API 35+): the system holds the whole app to it
            // until the app is next on top, so this start can no longer be promoted.
            app.dataSyncLimit.stopOnTimeout { stopSelf() }
            return START_NOT_STICKY
        }
        app.dataSyncLimit.onPromoted()
        val manager = app.transferManager
        // A later start after the rows already settled gets no new emission from the watch.
        if (watch != null && manager.items.value.none { it.active }) stopSelf(startId)
        if (watch == null) {
            watch = CoroutineScope(SupervisorJob() + Dispatchers.Main).launch {
                manager.items.collectLatest { items ->
                    // The service is the only party that stops itself, and only for a start it has
                    // already promoted to foreground. A newer startForegroundService() still waiting
                    // for onStartCommand keeps it alive; stopping then would crash the app with
                    // ForegroundServiceDidNotStartInTimeException.
                    if (items.none { it.active }) stopSelf(lastStartId)
                    else nm.notify(NOTIFICATION_ID, notification(app))
                }
            }
        }
        return START_NOT_STICKY
    }

    /**
     * API 35+: the system crashes the app a few seconds after this unless the service is gone.
     * The exports stay with [TransferManager] — RAM rows with their progress, held by
     * [DataSyncLimit] until the app is next on top — and the durable upload queue is not touched.
     */
    override fun onTimeout(startId: Int, fgsType: Int) {
        (application as VaultApp).dataSyncLimit.stopOnTimeout { stopSelf() }
    }

    /** Counts and percent only: the transfer list lives in RAM, names stay out of notifications. */
    private fun notification(app: VaultApp): Notification {
        val rows = app.transferManager.items.value.filter { it.active }
        val active = rows.size
        val progress = percent(rows.sumOf { it.bytesDone }, rows.sumOf { it.bytesTotal })
        val text = getString(R.string.notif_transfers_text, active, progress)
        return NotificationCompat.Builder(this, Jobs.CHANNEL)
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setContentTitle(getString(R.string.notif_transfers_title))
            .setContentText(text)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setProgress(100, progress, false)
            .build()
    }

    override fun onDestroy() {
        watch?.cancel()
        watch = null
        super.onDestroy()
    }
}
