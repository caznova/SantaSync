package io.acaz.ssync

import android.view.KeyEvent
import android.view.inspector.WindowInspector
import androidx.activity.compose.setContent
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.hasClickAction
import androidx.compose.ui.test.hasSetTextAction
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTextReplacement
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.ViewModelStoreOwner
import androidx.lifecycle.viewmodel.compose.LocalViewModelStoreOwner
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import java.util.UUID
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test

/**
 * Offline regressions for the plain-HTTP approval dialog on [SetupScreen]. Every probe goes to an
 * isolated [FakeVault] wrapper that counts calls and never touches a socket; addresses use the
 * reserved `.invalid` TLD and all credentials are dummy fixture strings.
 */
class LocalHttpConfirmationUiTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

    private val inst get() = InstrumentationRegistry.getInstrumentation()
    private val app get() = inst.targetContext.applicationContext as VaultApp
    private fun label(id: Int) = app.getString(id)
    private fun exists(m: SemanticsMatcher) = ui.onAllNodes(m).fetchSemanticsNodes().isNotEmpty()
    private fun shown(text: String) = ui.waitUntil(30_000) { exists(hasText(text)) }
    private fun gone(text: String) = ui.waitUntil(30_000) { !exists(hasText(text)) }
    private fun field(id: Int, value: String) =
        ui.onNode(hasSetTextAction() and hasText(label(id))).performTextReplacement(value)
    private fun tap(id: Int) = ui.onNodeWithText(label(id)).performScrollTo().performClick()
    private fun connectButton() = ui.onNode(hasText(label(R.string.setup_connect)) and hasClickAction())

    private fun <T> onMain(read: () -> T): T {
        var value: Result<T>? = null
        inst.runOnMainSync { value = runCatching(read) }
        return value!!.getOrThrow()
    }
    private fun imeVisible() = onMain {
        WindowInspector.getGlobalWindowViews().any {
            ViewCompat.getRootWindowInsets(it)?.isVisible(WindowInsetsCompat.Type.ime()) == true
        }
    }

    /**
     * While the soft keyboard raised by the form is up, API 36 routes KEYCODE_BACK to the IME's
     * back callback, which swallows it even when the IME is already being hidden for the newly
     * focused dialog window. Close the keyboard before the dialog exists so Back reaches the dialog.
     */
    private fun closeKeyboard() {
        ui.runOnUiThread {
            val window = ui.activity.window
            WindowCompat.getInsetsController(window, window.decorView).hide(WindowInsetsCompat.Type.ime())
        }
        ui.waitUntil("soft keyboard hidden", 10_000) { !imeVisible() }
        ui.waitForIdle()
    }

    /** Only the dialog window may hold input focus, with no IME in front of it, before Back is sent. */
    private fun awaitDialogOwnsBack() {
        val activityRoot = ui.activity.window.decorView
        ui.waitUntil("dialog window focused without IME", 10_000) {
            onMain {
                val focused = WindowInspector.getGlobalWindowViews().filter { it.hasWindowFocus() }
                focused.size == 1 && focused[0] !== activityRoot
            } && !imeVisible()
        }
        ui.waitForIdle()
    }

    private class Probe(private val gate: CountDownLatch? = null) {
        val calls = AtomicInteger()
        val urls = java.util.Collections.synchronizedList(mutableListOf<String>())
        val entered = CountDownLatch(1)
        fun probe(url: String): Nothing {
            calls.incrementAndGet(); urls += url; entered.countDown()
            gate?.let { check(it.await(30, TimeUnit.SECONDS)) { "probe gate not released" } }
            throw SsyncError.Unauthorized()
        }
    }

    private fun withSetup(probe: Probe, assertions: () -> Unit) {
        val root = File(app.codeCacheDir, "http-confirm-${UUID.randomUUID()}").apply { mkdirs() }
        val fake = FakeVault(File(root, "data"), File(root, "cache"))
        val unconfigured = object : SsyncVault by fake {
            override fun state() = VaultState.NotConfigured
            override fun probe_server(url: String, token: String): ServerInfo = probe.probe(url)
        }
        val store = object : ViewModelStoreOwner { override val viewModelStore = ViewModelStore() }
        val window = Window(epoch = 20_000L, readers = app.Readers(unconfigured))
        ui.waitForIdle()
        ui.runOnUiThread {
            ui.activity.setContent {
                CompositionLocalProvider(LocalViewModelStoreOwner provides store, LocalWindow provides window) {
                    MaterialTheme { SetupScreen(app) }
                }
            }
        }
        try {
            shown(label(R.string.setup_title))
            assertions()
        } finally {
            ui.runOnUiThread { ui.activity.setContent {} }
            ui.waitForIdle()
            store.viewModelStore.clear()
            root.deleteRecursively()
        }
    }

    private fun fill(url: String) {
        field(R.string.setup_server, url)
        field(R.string.setup_token, "fixture-only")
        field(R.string.setup_device, "fixture-device")
    }

    /** No probe may run while the warning is up or after it was refused; settle before counting. */
    private fun assertNoProbe(probe: Probe) {
        ui.waitForIdle(); Thread.sleep(500); ui.waitForIdle()
        assertEquals("plain-HTTP address was probed without approval", 0, probe.calls.get())
    }

    @Test fun httpsJoinProbesWithoutApproval() {
        val probe = Probe()
        withSetup(probe) {
            fill(" https://demo.invalid ")
            tap(R.string.setup_connect)
            ui.waitUntil(5_000) { probe.calls.get() == 1 }
            assertFalse("HTTPS must not show the plain-HTTP warning", exists(hasText(label(R.string.http_warning))))
            assertEquals("https://demo.invalid", probe.urls.single())
        }
    }

    @Test fun httpJoinApprovedProbesExactlyOnce() {
        val probe = Probe()
        withSetup(probe) {
            fill(" hTtP://demo.invalid ")
            tap(R.string.setup_connect)
            shown(label(R.string.http_warning))
            assertNoProbe(probe)
            ui.onNodeWithText(label(R.string.ok)).performClick()
            gone(label(R.string.http_warning))
            ui.waitUntil(5_000) { probe.calls.get() == 1 }
            ui.waitForIdle(); Thread.sleep(500); ui.waitForIdle()
            assertEquals(1, probe.calls.get())
            assertEquals("hTtP://demo.invalid", probe.urls.single())
            // submit() consumes the bearer token, so the same press cannot be replayed.
            connectButton().assertIsNotEnabled()
        }
    }

    @Test fun httpCancelAndBackDismissalSendNothing() {
        val probe = Probe()
        withSetup(probe) {
            fill("http://demo.invalid")
            tap(R.string.setup_connect)
            shown(label(R.string.http_warning))
            ui.onNodeWithText(label(R.string.cancel)).performClick()
            gone(label(R.string.http_warning))
            assertNoProbe(probe)
            // Refusal keeps the form so the owner can switch to HTTPS without retyping the token.
            connectButton().assertIsEnabled()

            closeKeyboard()
            tap(R.string.setup_connect)
            shown(label(R.string.http_warning))
            awaitDialogOwnsBack()
            inst.sendKeyDownUpSync(KeyEvent.KEYCODE_BACK)
            gone(label(R.string.http_warning))
            assertNoProbe(probe)
            assertTrue("Back must dismiss only the dialog", exists(hasText(label(R.string.setup_title))))

            field(R.string.setup_server, "https://demo.invalid")
            tap(R.string.setup_connect)
            ui.waitUntil(5_000) { probe.calls.get() == 1 }
            assertFalse(exists(hasText(label(R.string.http_warning))))
            assertEquals("https://demo.invalid", probe.urls.single())
        }
    }

    @Test fun approvedHttpProbeInFlightBlocksResubmission() {
        val release = CountDownLatch(1)
        val probe = Probe(release)
        try {
            withSetup(probe) {
                fill("http://demo.invalid")
                tap(R.string.setup_connect)
                shown(label(R.string.http_warning))
                ui.onNodeWithText(label(R.string.ok)).performClick()
                assertTrue("approved probe did not start", probe.entered.await(10, TimeUnit.SECONDS))
                field(R.string.setup_token, "fixture-only-2")
                ui.waitForIdle()
                connectButton().assertIsNotEnabled()
                assertFalse(exists(hasText(label(R.string.http_warning))))
                release.countDown()
                ui.waitUntil(10_000) { runCatching { connectButton().assertIsEnabled() }.isSuccess }
                assertEquals("only the approved request may reach the vault", 1, probe.calls.get())
            }
        } finally { release.countDown() }
    }
}
