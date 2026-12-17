package io.acaz.ssync

import android.app.Activity
import android.app.Application
import android.os.Bundle
import android.view.View
import android.view.ViewGroup
import android.view.ViewTreeObserver
import androidx.lifecycle.Lifecycle
import androidx.test.core.app.ActivityScenario
import androidx.test.platform.app.InstrumentationRegistry
import kotlinx.coroutines.flow.MutableStateFlow
import org.junit.Assert.*
import org.junit.Test
import java.io.File
import java.util.Collections
import java.util.concurrent.atomic.AtomicReference

/**
 * Device counterpart of the JVM AutoLockForegroundRevealTest: the framework, not the test,
 * dispatches MainActivity's real lifecycle (stop/restart through ActivityScenario) to the
 * production [AutoLockMonitor], and the real MainActivity collector decides what is revealed.
 *
 * The session is a disposable [FakeVault] with an in-memory key store and [MemorySettings],
 * swapped into [VaultApp] for this test only and restored afterwards; no real vault is unlocked
 * and nothing touches the network. Auto-lock stays disabled (0 s) while the activity is stopped,
 * so the watchdog cannot fire in the background; the test's own lifecycle callback (registered
 * before the monitor's) enables a deadline that has already passed exactly at the first
 * foreground callback. That is the frozen/cached-process case where no watchdog tick ran.
 */
class AutoLockLifecycleDeviceTest {
    private val inst = InstrumentationRegistry.getInstrumentation()
    private val app = inst.targetContext.applicationContext as VaultApp

    private class Snap(val event: String, val visibility: Int, val child: View?, val locking: Boolean) {
        override fun toString() = "$event(vis=$visibility, child=${child?.let { System.identityHashCode(it) }}, locking=$locking)"
    }

    private class MemoryKeys : SessionKeyStore {
        @Volatile var stored: ByteArray? = null
        override fun save(key: ByteArray) { stored = key.copyOf() }
        override fun load(): ByteArray? = stored?.copyOf()
        override fun clear() { stored = null }
    }

    private fun delegate(name: String) = VaultApp::class.java.getDeclaredField("$name\$delegate").apply { isAccessible = true }

    private fun <T> main(block: () -> T): T {
        val out = AtomicReference<T>()
        inst.runOnMainSync { out.set(block()) }
        return out.get()
    }

    private fun waitFor(label: String, timeoutMs: Long = 30_000, pred: () -> Boolean) {
        val deadline = System.nanoTime() + timeoutMs * 1_000_000
        while (!main(pred)) {
            check(System.nanoTime() < deadline) { "timed out waiting for $label" }
            Thread.sleep(20)
        }
    }

    private fun content(a: Activity) = a.findViewById<ViewGroup>(android.R.id.content)
    private fun snap(event: String, a: Activity): Snap {
        val c = content(a)
        return Snap(event, c?.visibility ?: View.GONE, c?.takeIf { it.childCount > 0 }?.getChildAt(0), app.autoLock.locking.value)
    }

    @Test fun deadlinePassedWhileStoppedHidesBeforeOnStartAndLockNeverRevealsTheStaleWindow() {
        val root = File(app.cacheDir, "autolock-device-${System.nanoTime()}")
        val fake = FakeVault(File(root, "data"), File(root, "cache")).apply {
            configure("https://demo.invalid", FakeVault.SERVER_TOKEN, "autolock-device")
            unlock_with_password(FakeVault.PASSWORD)
        }
        val keys = MemoryKeys()
        val settings = MemorySettings(autoLockSeconds = 0)
        @Suppress("UNCHECKED_CAST")
        val windows = VaultApp::class.java.getDeclaredField("activeWindow").apply { isAccessible = true }
            .get(app) as MutableStateFlow<Window>
        val gate = SessionGate(fake, keys, retire = { app.installation.retire() },
            renew = { windows.value = Window(windows.value.epoch + 1, app.Readers(fake)) },
            onLock = { app.recoveryKey.value = null })

        val savedGate = delegate("gate").get(app)
        val savedSettings = delegate("settings").get(app)
        val savedWindow = windows.value
        val savedRecovery = app.recoveryKey.value

        val snaps = Collections.synchronizedList(mutableListOf<Snap>())
        val frames = Collections.synchronizedList(mutableListOf<Snap>())
        // Applied by the next MainActivity pre-start, ahead of the monitor's own callback.
        val armed = AtomicReference<Long?>(null)
        val callbacks = object : Application.ActivityLifecycleCallbacks {
            override fun onActivityPreStarted(activity: Activity) {
                if (activity !is MainActivity) return
                armed.getAndSet(null)?.let { settings.autoLockSeconds = it }
                snaps += snap("preStarted", activity)
            }
            override fun onActivityPostCreated(activity: Activity, savedInstanceState: Bundle?) {
                if (activity !is MainActivity) return
                activity.window.decorView.viewTreeObserver.addOnPreDrawListener(object : ViewTreeObserver.OnPreDrawListener {
                    override fun onPreDraw(): Boolean { frames += snap("draw", activity); return true }
                })
            }
            override fun onActivityStarted(activity: Activity) { if (activity is MainActivity) snaps += snap("started", activity) }
            override fun onActivityPostResumed(activity: Activity) { if (activity is MainActivity) snaps += snap("resumed", activity) }
            override fun onActivityStopped(activity: Activity) { if (activity is MainActivity) snaps += snap("stopped", activity) }
            override fun onActivityCreated(activity: Activity, savedInstanceState: Bundle?) = Unit
            override fun onActivityResumed(activity: Activity) = Unit
            override fun onActivityPaused(activity: Activity) = Unit
            override fun onActivitySaveInstanceState(activity: Activity, outState: Bundle) = Unit
            override fun onActivityDestroyed(activity: Activity) = Unit
        }

        var scenario: ActivityScenario<MainActivity>? = null
        try {
            inst.uiAutomation.grantRuntimePermission(app.packageName, android.Manifest.permission.POST_NOTIFICATIONS)
            main {
                // Register ahead of the monitor; MainActivity.onCreate starts it again.
                app.autoLock.stop()
                delegate("settings").set(app, lazyOf(settings))
                delegate("gate").set(app, lazyOf(gate))
                windows.value = Window(savedWindow.epoch + 1, app.Readers(fake))
                // Unlocked renders only the recovery-key page: no MainNav, sync or WorkManager.
                app.recoveryKey.value = "TEST-ONLY-NOT-A-RECOVERY-KEY"
                app.registerActivityLifecycleCallbacks(callbacks)
            }
            assertEquals(VaultState.Unlocked, gate.resolve())
            gate.remember()
            val stale = windows.value

            scenario = ActivityScenario.launch(MainActivity::class.java)
            val activity = AtomicReference<MainActivity>()
            scenario.onActivity { activity.set(it) }
            fun shownChild() = content(activity.get())?.takeIf { it.visibility == View.VISIBLE && it.childCount > 0 }?.getChildAt(0)
            waitFor("unlocked window drawn") { frames.any { it.visibility == View.VISIBLE && it.child != null } }
            val staleView = main { shownChild() }
            assertNotNull(staleView)

            // 1. Stopped and restarted inside the deadline: the reveal proceeds untouched.
            scenario.moveToState(Lifecycle.State.CREATED)
            armed.set(3_600)
            var mark = snaps.size
            scenario.moveToState(Lifecycle.State.RESUMED)
            waitFor("post-resume") { snaps.drop(mark).any { it.event == "resumed" } }
            val early = snaps.drop(mark)
            assertTrue("$early", early.any { it.event == "started" })
            assertTrue("$early", early.filter { it.event != "stopped" }.all { it.visibility == View.VISIBLE && it.child === staleView && !it.locking })
            assertEquals(VaultState.Unlocked, fake.state())
            settings.autoLockSeconds = 0

            // 2. The deadline passed while stopped (no watchdog tick); the restart is the first callback.
            scenario.moveToState(Lifecycle.State.CREATED)
            waitFor("stopped") { snaps.last().event == "stopped" }
            Thread.sleep(1_200)
            assertEquals(VaultState.Unlocked, gate.state.value)
            mark = snaps.size
            val drawMark = frames.size
            armed.set(1)
            scenario.moveToState(Lifecycle.State.RESUMED)
            waitFor("post-resume") { snaps.drop(mark).any { it.event == "resumed" } }
            val late = snaps.drop(mark)
            val pre = late.first { it.event == "preStarted" }
            val started = late.first { it.event == "started" }
            val resumed = late.first { it.event == "resumed" }
            // The stale composition was still attached and visible just before the monitor ran...
            assertEquals("$late", View.VISIBLE, pre.visibility)
            assertSame(staleView, pre.child)
            // ...and the framework's onStart/onResume saw it hidden with the lock still queued.
            assertEquals("$late", View.INVISIBLE, started.visibility)
            assertTrue("$late", started.locking)
            assertEquals("$late", View.INVISIBLE, resumed.visibility)
            assertTrue("$late", resumed.locking)

            waitFor("lock settled and replacement shown") {
                gate.state.value == VaultState.Locked && !app.autoLock.locking.value &&
                    shownChild().let { it != null && it !== staleView }
            }
            waitFor("replacement drawn") { frames.drop(drawMark).any { it.visibility == View.VISIBLE && it.child !== staleView } }
            assertEquals(VaultState.Locked, fake.state())
            assertNull(keys.load())
            assertNull(app.recoveryKey.value)
            assertFalse("stale owner survived the lock", stale.readers.owner.current)
            assertEquals(stale.epoch + 1, windows.value.epoch)
            // Every drawn frame and every framework callback after the monitor's pre-start check.
            val after = frames.drop(drawMark) + snaps.drop(mark).filter { it.event != "preStarted" }
            assertTrue("stale window revealed after expiry: $after",
                after.none { it.visibility == View.VISIBLE && it.child === staleView })

            // 3. Revealing the locked gate later neither hides it nor starts another lock.
            scenario.moveToState(Lifecycle.State.CREATED)
            Thread.sleep(1_200)
            mark = snaps.size
            scenario.moveToState(Lifecycle.State.RESUMED)
            waitFor("post-resume") { snaps.drop(mark).any { it.event == "resumed" } }
            val relaunch = snaps.drop(mark)
            assertTrue("$relaunch", relaunch.filter { it.event != "stopped" }.all { it.visibility == View.VISIBLE && !it.locking })
            assertEquals(VaultState.Locked, gate.state.value)

            // 4. The next unlocked session is not hidden or locked by the earlier expiry.
            settings.autoLockSeconds = 0
            main { app.recoveryKey.value = "TEST-ONLY-NOT-A-RECOVERY-KEY" }
            assertTrue(gate.unlock(FakeVault.PASSWORD, false))
            val reopened = windows.value
            waitFor("reopened window shown") { gate.state.value == VaultState.Unlocked && shownChild() != null }
            scenario.moveToState(Lifecycle.State.CREATED)
            armed.set(3_600)
            mark = snaps.size
            scenario.moveToState(Lifecycle.State.RESUMED)
            waitFor("post-resume") { snaps.drop(mark).any { it.event == "resumed" } }
            val next = snaps.drop(mark)
            assertTrue("$next", next.filter { it.event != "stopped" }.all { it.visibility == View.VISIBLE && !it.locking })
            assertEquals(VaultState.Unlocked, fake.state())
            assertTrue(reopened.readers.owner.current)
        } finally {
            settings.autoLockSeconds = 0
            scenario?.close()
            main {
                app.unregisterActivityLifecycleCallbacks(callbacks)
                app.autoLock.stop()
                delegate("gate").set(app, savedGate)
                delegate("settings").set(app, savedSettings)
                windows.value = savedWindow
                app.recoveryKey.value = savedRecovery
            }
            root.deleteRecursively()
        }
    }
}
