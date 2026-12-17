package io.acaz.ssync

import android.app.Activity
import android.app.Application
import android.os.Bundle
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.lifecycle.ViewModelProvider
import androidx.test.platform.app.InstrumentationRegistry
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test

class RecreatedLockReviewTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

    @Test fun lockFromRecreatedWindowIsNotIgnored() {
        val original = ui.activity
        val app = original.application as VaultApp
        val args = InstrumentationRegistry.getArguments()
        fun shown(text: String) = ui.waitUntil(90_000) { ui.onAllNodesWithText(text).fetchSemanticsNodes().isNotEmpty() }
        fun io(action: () -> Unit) = runBlocking { withContext(Dispatchers.IO) { action() } }
        shown(DeviceTest.PAGES)
        val epoch = app.gate.epoch.value
        val callbacks = object : Application.ActivityLifecycleCallbacks {
            override fun onActivityPostDestroyed(activity: Activity) {
                if (activity === original) io { app.gate.lock() } // lock from another window in the recreation gap
            }
            override fun onActivityDestroyed(activity: Activity) {}
            override fun onActivityCreated(activity: Activity, state: Bundle?) {}
            override fun onActivityStarted(activity: Activity) {}
            override fun onActivityResumed(activity: Activity) {}
            override fun onActivityPaused(activity: Activity) {}
            override fun onActivityStopped(activity: Activity) {}
            override fun onActivitySaveInstanceState(activity: Activity, state: Bundle) {}
        }
        app.registerActivityLifecycleCallbacks(callbacks)
        try { ui.activityRule.scenario.recreate() } finally { app.unregisterActivityLifecycleCallbacks(callbacks) }
        shown(app.getString(R.string.unlock_title))
        assertNotEquals(epoch, app.gate.epoch.value)
        // The other window unlocks with the password and publishes the gate's state.
        io { app.gate.unlock(args.getString("password")!!, false); app.gate.resolve() }
        shown(DeviceTest.PAGES)
        // Await exactly the action MainNav passes to the Lock button; UI idle isn't proof its IO finished.
        val visibleRoot = ui.runOnUiThread { ViewModelProvider(ui.activity)[AppViewModel::class.java] }
        runBlocking { visibleRoot.lock() }
        assertEquals("Lock returned to the recreated window with the vault still unlocked", VaultState.Locked, app.vault.state())
    }
}
