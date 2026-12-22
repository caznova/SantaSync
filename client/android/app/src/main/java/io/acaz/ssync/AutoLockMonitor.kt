package io.acaz.ssync

import android.app.Activity
import android.app.Application
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.os.Bundle
import android.os.SystemClock
import androidx.core.content.ContextCompat
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

internal class IdleDeadline {
    private var lastInteraction = 0L
    private var expired = false
    private var generation = 0L

    @Synchronized fun reset(now: Long) {
        generation++
        lastInteraction = now
        expired = false
    }

    @Synchronized fun check(now: Long, seconds: Long, interaction: Boolean): Long? {
        if (seconds > 0 && (now - lastInteraction) / 1000 >= seconds) expired = true
        if (!expired && interaction) lastInteraction = maxOf(lastInteraction, now)
        return generation.takeIf { expired }
    }

    @Synchronized fun isExpired(ticket: Long) = expired && ticket == generation
}

class AutoLockMonitor(private val app: VaultApp) {
    private companion object {
        const val POLL_MS = 5_000L
    }

    private val watchdogScope = kotlinx.coroutines.CoroutineScope(kotlinx.coroutines.SupervisorJob() + Dispatchers.Main.immediate)
    private var watchdogJob: Job? = null
    private val lockPending = MutableStateFlow(false)
    internal val locking = lockPending.asStateFlow()
    private var startedActivities = 0
    @Volatile private var suppressExternalStop = false

    /**
     * Exempts the immediately following Activity stop caused by launching an in-app system picker,
     * permission prompt, or share chooser so `lockOnBackground` does not lock mid-selection.
     * Cleared automatically when an Activity next resumes.
     */
    @androidx.annotation.MainThread
    fun allowExternalActivity() {
        suppressExternalStop = true
    }

    @androidx.annotation.MainThread
    fun cancelExternalActivityAllowance() {
        suppressExternalStop = false
    }

    @androidx.annotation.MainThread
    inline fun launchExternalActivity(launch: () -> Unit) {
        allowExternalActivity()
        try {
            launch()
        } catch (t: Throwable) {
            cancelExternalActivityAllowance()
            throw t
        }
    }

    private val callbacks = object : Application.ActivityLifecycleCallbacks {
        override fun onActivityPreStarted(activity: Activity) = checkBeforeReveal(activity)
        override fun onActivityPreResumed(activity: Activity) = checkBeforeReveal(activity)
        override fun onActivityStarted(activity: Activity) {
            startedActivities++
        }
        override fun onActivityStopped(activity: Activity) {
            if (startedActivities > 0) startedActivities--
            val changingConfig = runCatching { activity.isChangingConfigurations }.getOrDefault(false)
            val appInBackground = startedActivities == 0 && !changingConfig
            if (appInBackground && app.settings.lockOnBackground && !suppressExternalStop) {
                lockImmediately(activity)
            } else {
                check()
            }
        }
        override fun onActivityCreated(activity: Activity, savedInstanceState: Bundle?) = Unit
        override fun onActivityResumed(activity: Activity) {
            suppressExternalStop = false
        }
        override fun onActivityPaused(activity: Activity) = Unit
        override fun onActivitySaveInstanceState(activity: Activity, outState: Bundle) = Unit
        override fun onActivityDestroyed(activity: Activity) = Unit
    }

    private val screenOff = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.action == Intent.ACTION_SCREEN_OFF) onScreenOff()
        }
    }

    @androidx.annotation.MainThread
    fun start() {
        if (watchdogJob != null) return
        startedActivities = 0
        suppressExternalStop = false
        ContextCompat.registerReceiver(
            app, screenOff, IntentFilter(Intent.ACTION_SCREEN_OFF), ContextCompat.RECEIVER_NOT_EXPORTED,
        )
        app.registerActivityLifecycleCallbacks(callbacks)
        watchdogJob = watchdogScope.launch {
            while (true) {
                delay(POLL_MS)
                check()
            }
        }
    }

    @androidx.annotation.MainThread
    fun stop() {
        watchdogJob?.cancel() ?: return
        watchdogJob = null
        startedActivities = 0
        suppressExternalStop = false
        app.unregisterActivityLifecycleCallbacks(callbacks)
        app.unregisterReceiver(screenOff)
    }

    @androidx.annotation.MainThread
    fun recordActivity() { check(interaction = true) }

    private fun checkBeforeReveal(activity: Activity) {
        if (check()) activity.findViewById<android.view.View>(android.R.id.content)?.visibility = android.view.View.INVISIBLE
    }

    internal fun onScreenOff() {
        if (app.settings.lockOnBackground) {
            lockImmediately(null)
        } else {
            check()
        }
    }

    private fun lockImmediately(activity: Activity?): Boolean {
        if (lockPending.value) {
            activity?.findViewById<android.view.View>(android.R.id.content)?.visibility = android.view.View.INVISIBLE
            return true
        }
        val gate = app.gate
        if (gate.state.value != VaultState.Unlocked) return false
        activity?.findViewById<android.view.View>(android.R.id.content)?.visibility = android.view.View.INVISIBLE
        lockPending.value = true
        app.documentStreams.revokeAll()
        val targetEpoch = gate.epoch.value
        gate.commands.launch(Dispatchers.Main.immediate) {
            try {
                withContext(Dispatchers.IO) { gate.fromWindow(targetEpoch) { gate.lock() } }
            } finally {
                lockPending.value = false
                app.notifyDocuments()
            }
        }
        return true
    }

    private fun check(interaction: Boolean = false): Boolean {
        if (lockPending.value) return true
        val gate = app.gate
        if (gate.state.value != VaultState.Unlocked) return false
        val ticket = gate.idleDeadline.check(SystemClock.elapsedRealtime(), app.settings.autoLockSeconds, interaction)
            ?: return false
        lockPending.value = true
        app.documentStreams.revokeAll()
        gate.commands.launch(Dispatchers.Main.immediate) {
            try {
                withContext(Dispatchers.IO) { gate.lockIfIdle(ticket) }
            } finally {
                lockPending.value = false
                app.notifyDocuments()
            }
        }
        return true
    }
}
