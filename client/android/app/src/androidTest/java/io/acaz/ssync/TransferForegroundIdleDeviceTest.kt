package io.acaz.ssync

import android.app.ActivityManager
import android.content.Intent
import android.os.Build
import android.os.SystemClock
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.core.content.ContextCompat
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Rule
import org.junit.Test

/**
 * Offline lifecycle regressions for [TransferForegroundService] (dataSync). No row, vault, socket
 * or peer is involved: the service is started directly while the transfer list holds no active row.
 */
class TransferForegroundIdleDeviceTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

    private val inst get() = InstrumentationRegistry.getInstrumentation()
    private val app get() = inst.targetContext.applicationContext as VaultApp

    @Suppress("DEPRECATION")
    private fun running(): Boolean = app.getSystemService(ActivityManager::class.java)
        .getRunningServices(Int.MAX_VALUE)
        .any { it.service.className == TransferForegroundService::class.java.name && it.pid == android.os.Process.myPid() }

    private fun waitUntil(ms: Long, cond: () -> Boolean): Boolean {
        val deadline = SystemClock.uptimeMillis() + ms
        while (SystemClock.uptimeMillis() < deadline) { if (cond()) return true; SystemClock.sleep(50) }
        return cond()
    }

    /**
     * A burst of starts with nothing active (late fast failure, repeated enqueue) must promote every
     * start to foreground and then stop by itself; stopping a start Android still waits on would
     * kill this process with ForegroundServiceDidNotStartInTimeException.
     */
    @Test fun idleStartBurstPromotesThenStopsItself() {
        ui.waitForIdle()
        assumeTrue("needs an idle transfer list", app.transferManager.items.value.none { it.active })
        inst.runOnMainSync {
            repeat(3) { ContextCompat.startForegroundService(app, Intent(app, TransferForegroundService::class.java)) }
        }
        inst.waitForIdleSync()
        assertTrue("idle transfer service did not stop itself", waitUntil(15_000) { !running() })
        // Past Android's start-to-foreground deadline the process must still be alive.
        SystemClock.sleep(Build.VERSION.SDK_INT.let { if (it >= 34) 11_000L else 6_000L })
        inst.waitForIdleSync()
        assertTrue(!ui.activity.isFinishing)
        assertTrue(!running())
    }

    /**
     * Android 15+ bounds dataSync foreground time (6 h per 24 h) and calls
     * Service.onTimeout(int, int); a service that does not stop itself there is crashed by the
     * system. Structural guard only: the real timeout cannot be reached in an offline run.
     */
    @Test fun dataSyncServiceHandlesSystemTimeout() {
        assumeTrue("dataSync timeout exists from API 35", Build.VERSION.SDK_INT >= 35)
        val handler = runCatching {
            TransferForegroundService::class.java.getDeclaredMethod(
                "onTimeout", Int::class.javaPrimitiveType, Int::class.javaPrimitiveType)
        }.getOrNull()
        assertNotNull("TransferForegroundService must override onTimeout(int, int) and stop itself", handler)
    }
}
