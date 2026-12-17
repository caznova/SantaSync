package io.acaz.ssync

import android.os.Bundle
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.test.platform.app.InstrumentationRegistry
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test

class InterruptedForgetReviewTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()
    private val app get() = ui.activity.application as VaultApp
    private fun shown(id: Int) = ui.onAllNodesWithText(app.getString(id)).fetchSemanticsNodes().isNotEmpty()
    private fun click(id: Int) = ui.onNodeWithText(app.getString(id)).performClick()

    /** Host kills this PID exactly after the core reset returned and before inbox cleanup. */
    @Test fun stopAfterNativeForget() {
        val a = app
        ui.waitUntil(90_000) { a.gate.state.value == VaultState.Unlocked }
        assertTrue(a.shareInbox.record(ShareIssue.Corrupt.message))
        // Forget must remove a *present* live cooldown, not merely avoid creating zero.
        a.uploadRetryGate.defer(90_000)
        assertTrue(UploadRetryGate.open(a).remainingMillis() > 30_000)
        a.gate.lock()
        ui.waitUntil(60_000) { shown(R.string.reset_title) }
        val listed = approvalFingerprints(a)
        click(R.string.reset_title)
        ui.waitUntil(60_000) { shown(ShareIssue.Corrupt.message) && shown(R.string.reset_message) }
        synchronized(a.shareInbox) {
            click(R.string.ok)
            ui.waitUntil(90_000) { Thread.getAllStackTraces().any { (t, frames) -> t.state == Thread.State.BLOCKED &&
                frames.any { it.className == ShareInbox::class.java.name && it.methodName == "clear" } } }
            assertFalse(a.filesDir.resolve("vault/store.db").exists())
            assertFalse(a.filesDir.resolve("vault/header").exists())
            InstrumentationRegistry.getInstrumentation().sendStatus(2, Bundle().apply {
                putString("expectedPlan", listed)
                putString("ownedPid", android.os.Process.myPid().toString())
            })
            CountDownLatch(1).await(90, TimeUnit.SECONDS)
            fail("host did not stop the owned process at the Forget cleanup barrier")
        }
    }

    /** Fresh process, ordinary setup after the native vault was forgotten. */
    @Test fun configuringAfterInterruptedForgetDoesNotResurrectInbox() {
        val a = app
        ui.waitUntil(60_000) { shown(R.string.setup_title) }
        assertEquals(VaultState.NotConfigured, a.vault.state())
        assertEquals(0L, a.uploadRetryGate.remainingMillis())
        assertFalse(java.io.File(a.applicationInfo.dataDir, "shared_prefs/upload-admission.xml").exists())
        val args = InstrumentationRegistry.getArguments()
        a.vault.configure(args.getString("url")!!, args.getString("token")!!, "replacement")
        a.gate.unlock(args.getString("password")!!, false)
        ui.waitUntil(90_000) { shown(R.string.menu) }
        assertFalse("new installation displays the forgotten installation's read error",
            shown(R.string.shared_read_failed) && shown(ShareIssue.Corrupt.message))
    }
}
