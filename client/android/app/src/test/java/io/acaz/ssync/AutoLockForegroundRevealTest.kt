package io.acaz.ssync

import android.app.Activity
import android.app.Application
import android.os.SystemClock
import android.view.View
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.UnconfinedTestDispatcher
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test

/**
 * Offline regression for the foreground auto-lock gap: the idle deadline passes while the
 * process is backgrounded and the watchdog never runs, so the first foreground lifecycle
 * callback must hide the window before reveal and the lock must never re-reveal the stale
 * unlocked window. Uses the production [VaultApp]/[AutoLockMonitor]/[SessionGate] code with a
 * disposable [FakeVault] session, an in-memory key store and the controllable [SystemClock].
 *
 * JVM limits: the Android framework does not dispatch here, so the test invokes the monitor's
 * registered callbacks in framework order; the reveal decision mirrors MainActivity's collector.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class AutoLockForegroundRevealTest {
    private val main = StandardTestDispatcher()
    private val observers = CoroutineScope(UnconfinedTestDispatcher(main.scheduler))

    @Before fun setUp() { Dispatchers.setMain(main); SystemClock.set(0) }
    @After fun tearDown() { observers.cancel(); Dispatchers.resetMain(); SystemClock.reset() }

    private class Content : View(null) {
        var shown = VISIBLE
        override fun setVisibility(visibility: Int) { shown = visibility }
        override fun getVisibility() = shown
    }

    private class Screen : Activity() {
        val content = Content()
        @Suppress("UNCHECKED_CAST")
        override fun <T : View?> findViewById(id: Int): T = (if (id == android.R.id.content) content else null) as T
    }

    private class Session {
        val vault = fake()
        val keys = MemorySessionKeyStore()
        val settings = MemorySettings(autoLockSeconds = 10)
        val app = VaultApp()
        private val window = field<MutableStateFlow<Window>>("activeWindow")
        // The same retire/renew boundary as VaultApp.gate, around a disposable fake core.
        val gate = SessionGate(vault, keys, retire = { app.installation.retire() },
            renew = { window.value = Window(window.value.epoch + 1, app.Readers()) })
        init {
            replace("settings", settings)
            replace("gate", gate)
        }
        val monitor get() = app.autoLock
        val callbacks get() = AutoLockMonitor::class.java.getDeclaredField("callbacks")
            .apply { isAccessible = true }.get(monitor) as Application.ActivityLifecycleCallbacks

        private fun replace(name: String, value: Any) =
            VaultApp::class.java.getDeclaredField("$name\$delegate").apply { isAccessible = true }.set(app, lazyOf(value))
        @Suppress("UNCHECKED_CAST")
        private fun <T> field(name: String) =
            VaultApp::class.java.getDeclaredField(name).apply { isAccessible = true }.get(app) as T
    }

    /** MainActivity's decision for one emission, captured when it is made: hide while locking
     * or when the window's owner was retired; otherwise reveal that window's composition. */
    private class Frame(val window: Window, locking: Boolean) {
        val revealed = !locking && window.readers.owner.current
        override fun toString() = "Frame(epoch=${window.epoch}, revealed=$revealed)"
    }

    private fun Session.record(): List<Frame> {
        val frames = java.util.Collections.synchronizedList(mutableListOf<Frame>())
        observers.launch { combine(app.windows, monitor.locking, ::Frame).collect { frames += it } }
        return frames
    }

    /** Run the queued Main lock command through its real IO hop until it has locked and settled. */
    private fun Session.drainLock() {
        val deadline = System.nanoTime() + 10_000_000_000L
        while (monitor.locking.value || gate.state.value == VaultState.Unlocked) {
            check(System.nanoTime() < deadline) { "lock command did not finish" }
            main.scheduler.runCurrent()
            Thread.sleep(1)
        }
        main.scheduler.runCurrent()
    }

    @Test fun deadlinePassedInBackgroundHidesBeforeRevealAndLockNeverRevealsTheStaleWindow() {
        SystemClock.set(1_000)
        val s = Session()
        assertEquals(VaultState.Unlocked, s.gate.resolve())
        s.gate.remember()
        // start() registers [callbacks] and the receiver with the framework; ContextCompat needs a
        // real Context, so the JVM drives the same callbacks object directly with no watchdog.
        val unlocked = s.app.windows.value
        val frames = s.record()
        assertTrue(frames.single().revealed)

        // Backgrounded inside the deadline; no watchdog tick runs (a cached, frozen process).
        SystemClock.set(5_000)
        s.callbacks.onActivityStopped(Screen())
        assertFalse(s.monitor.locking.value)

        // One millisecond short of the deadline the reveal proceeds untouched.
        SystemClock.set(10_999)
        val early = Screen()
        s.callbacks.onActivityPreStarted(early)
        assertEquals(View.VISIBLE, early.content.shown)
        assertFalse(s.monitor.locking.value)

        // At the deadline the first foreground callback hides before onStart can reveal.
        SystemClock.set(11_000)
        val late = Screen()
        s.callbacks.onActivityPreStarted(late)
        assertEquals(View.INVISIBLE, late.content.shown)
        assertTrue(s.monitor.locking.value)
        // The lock is still queued: the core is open, so only the hidden content protects it.
        assertEquals(VaultState.Unlocked, s.vault.state())
        assertNotNull(s.keys.load())
        assertFalse(frames.last().revealed)

        // Neither a touch in the gap nor the following resume can cancel or reveal.
        SystemClock.set(11_001)
        s.monitor.recordActivity()
        s.callbacks.onActivityPreResumed(late)
        val resumed = Screen()
        s.callbacks.onActivityPreResumed(resumed)
        assertEquals(View.INVISIBLE, resumed.content.shown)

        val expiredAt = frames.size - 1
        s.drainLock()

        assertEquals(VaultState.Locked, s.vault.state())
        assertEquals(VaultState.Locked, s.gate.state.value)
        assertNull(s.keys.load())
        assertFalse(s.monitor.locking.value)
        assertFalse("stale owner survived the lock", unlocked.readers.owner.current)
        assertEquals(unlocked.epoch + 1, s.app.windows.value.epoch)
        // Nothing on the lock path re-shows content hidden for the expired window.
        assertEquals(View.INVISIBLE, late.content.shown)
        assertEquals(View.INVISIBLE, resumed.content.shown)
        val after = frames.drop(expiredAt)
        assertTrue("stale unlocked window revealed after expiry: $after", after.none { it.revealed && it.window === unlocked })
        // Only the replacement window (which renders the locked gate) may be revealed.
        assertTrue(frames.last().revealed)
        assertNotSame(unlocked, frames.last().window)

        // A later reveal of the locked gate neither hides nor starts another lock.
        SystemClock.set(30_000)
        val relaunch = Screen()
        s.callbacks.onActivityPreStarted(relaunch)
        assertEquals(View.VISIBLE, relaunch.content.shown)
        assertFalse(s.monitor.locking.value)
    }

    @Test fun expiryTicketFromBeforeTheLockCannotHideOrLockTheNextUnlockedSession() {
        SystemClock.set(1_000)
        val s = Session()
        s.gate.resolve()
        SystemClock.set(11_000)
        s.callbacks.onActivityPreStarted(Screen())
        s.drainLock()
        assertEquals(VaultState.Locked, s.vault.state())

        // A fresh unlock restarts the deadline from the controllable clock.
        SystemClock.set(20_000)
        s.gate.unlock(FakeVault.PASSWORD, false)
        val reopened = s.app.windows.value
        val frames = s.record()
        SystemClock.set(29_999)
        val shown = Screen()
        s.callbacks.onActivityPreStarted(shown)
        s.callbacks.onActivityPreResumed(shown)
        main.scheduler.runCurrent()
        assertEquals(View.VISIBLE, shown.content.shown)
        assertFalse(s.monitor.locking.value)
        assertEquals(VaultState.Unlocked, s.vault.state())
        assertTrue(frames.last().revealed && frames.last().window === reopened)

        // ...and its own deadline still applies at the next foreground reveal.
        SystemClock.set(30_000)
        val hidden = Screen()
        s.callbacks.onActivityPreStarted(hidden)
        assertEquals(View.INVISIBLE, hidden.content.shown)
        s.drainLock()
        assertEquals(VaultState.Locked, s.vault.state())
        assertFalse(reopened.readers.owner.current)
    }

    @Test fun lockOnBackgroundLocksImmediatelyUnlessExternalPickerIsActive() {
        SystemClock.set(1_000)
        val s = Session()
        s.settings.autoLockSeconds = 0
        s.settings.lockOnBackground = true
        assertEquals(VaultState.Unlocked, s.gate.resolve())
        s.gate.remember()

        val activity = Screen()
        s.callbacks.onActivityStarted(activity)
        s.callbacks.onActivityResumed(activity)

        // Launching an in-app SAF picker exempts that single stop until resume.
        s.monitor.allowExternalActivity()
        s.callbacks.onActivityStopped(activity)
        assertFalse(s.monitor.locking.value)
        assertEquals(VaultState.Unlocked, s.vault.state())

        // Returning from picker clears the exemption; leaving the app now locks immediately.
        s.callbacks.onActivityStarted(activity)
        s.callbacks.onActivityResumed(activity)
        s.callbacks.onActivityStopped(activity)
        assertEquals(View.INVISIBLE, activity.content.shown)
        assertTrue(s.monitor.locking.value)
        s.drainLock()
        assertEquals(VaultState.Locked, s.vault.state())
        assertNull(s.keys.load())
    }

    @Test fun failedExternalActivityLaunchRollsBackStopExemptionSoBackgroundStillLocks() {
        SystemClock.set(1_000)
        val s = Session()
        s.settings.autoLockSeconds = 0
        s.settings.lockOnBackground = true
        assertEquals(VaultState.Unlocked, s.gate.resolve())
        s.gate.remember()

        val activity = Screen()
        s.callbacks.onActivityStarted(activity)
        s.callbacks.onActivityResumed(activity)

        assertThrows(IllegalStateException::class.java) {
            s.monitor.launchExternalActivity {
                throw IllegalStateException("No Activity found to handle Intent")
            }
        }

        // Because the launch threw and never paused/resumed, lockOnBackground must still lock on stop.
        s.callbacks.onActivityStopped(activity)
        assertEquals(View.INVISIBLE, activity.content.shown)
        assertTrue(s.monitor.locking.value)
        s.drainLock()
        assertEquals(VaultState.Locked, s.vault.state())
    }

    @Test fun hostInstanceSlotsIsolateAliasesAndBiometricFlags() {
        val settings = MemorySettings()
        assertTrue(settings.stealthLockScreen)
        assertEquals(HostInstanceSlot.DEFAULT_ID, settings.activeInstanceId)
        settings.setBiometricEnabled(true, HostInstanceSlot.DEFAULT_ID)

        val second = settings.createHostInstance("Work Host")
        assertTrue(HostInstanceSlot.isValidSlotId(second.id))
        assertEquals("Work Host", second.alias)
        assertFalse(settings.isBiometricEnabled(second.id))

        settings.activeInstanceId = second.id
        assertFalse(settings.biometricEnabled)
        settings.biometricEnabled = true
        assertTrue(settings.isBiometricEnabled(second.id))
        assertTrue(settings.isBiometricEnabled(HostInstanceSlot.DEFAULT_ID))

        settings.renameHostInstance(second.id, "Personal Host")
        assertEquals("Personal Host", settings.activeInstanceAlias())

        settings.removeHostInstance(second.id)
        assertEquals(HostInstanceSlot.DEFAULT_ID, settings.activeInstanceId)
        assertTrue(settings.biometricEnabled)
    }
}
