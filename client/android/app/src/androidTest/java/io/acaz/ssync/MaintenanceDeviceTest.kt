package io.acaz.ssync

import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.state.ToggleableState
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.assertFalse
import org.junit.Rule
import org.junit.Test

/** Storage-extension phase: the controller restarted the same server with the
 * checkpoint slot and the GC plan enabled, listing the phone bearer as publisher
 * and operator for exactly this phase. Publish, the per-session bootstrap-consent
 * switch and GC consent run on the real screen. First-sync bootstrap itself is
 * proven by the controller driving the shipped library through the wire tap.
 */
class MaintenanceDeviceTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()
    private val inst get() = InstrumentationRegistry.getInstrumentation()
    private val app get() = inst.targetContext.applicationContext as VaultApp
    private fun arg(name: String) = requireNotNull(InstrumentationRegistry.getArguments().getString(name))
    private fun label(id: Int) = app.getString(id)
    private fun exists(m: SemanticsMatcher) = ui.onAllNodes(m).fetchSemanticsNodes().isNotEmpty()
    private fun waitFor(m: SemanticsMatcher) {
        try {
            ui.waitUntil(90_000) { exists(m) }
        } catch (e: Throwable) {
            throw AssertionError("waitFor failed: ${e.message}\n${screenDump()}", e)
        }
    }
    private fun shown(s: String) = waitFor(hasText(s))
    private fun tap(s: String) {
        shown(s)
        val n = ui.onNodeWithText(s)
        runCatching { n.performScrollTo() }
        n.performClick()
    }

    private fun screenDump(): String {
        fun walk(n: SemanticsNode, sb: StringBuilder) {
            for (t in n.config.getOrElse(SemanticsProperties.Text) { emptyList() }) sb.appendLine("text: $t")
            for (d in n.config.getOrElse(SemanticsProperties.ContentDescription) { emptyList() }) sb.appendLine("desc: $d")
            for (c in n.children) walk(c, sb)
        }
        val sb = StringBuilder()
        walk(ui.onRoot().fetchSemanticsNode(), sb)
        return sb.toString()
    }

    /** A fresh process is locked; a surviving one may still show an unlocked browser. */
    private fun ensureUnlocked() {
        if (exists(hasText(label(R.string.menu)))) return
        var ready = false
        ui.waitUntil(30_000) {
            ready = exists(hasText(label(R.string.unlock_title))) || exists(hasText(label(R.string.menu)))
            ready
        }
        if (!ready) throw AssertionError("neither unlock screen nor browser:\n" + screenDump())
        if (exists(hasText(label(R.string.unlock_title)))) {
            ui.onNode(hasSetTextAction()).performTextReplacement(arg("password"))
            tap(label(R.string.unlock_action))
        }
    }

    private fun storage() { ensureUnlocked(); tap(label(R.string.menu)); tap(label(R.string.menu_storage)) }
    private fun pull() = ui.onNode(hasScrollAction() and !hasSetTextAction()).performTouchInput { swipeDown() }

    /** Publish replays the verified prefix, so converge on the server head first. */
    private fun syncToHead() {
        ensureUnlocked(); pull()
        ui.waitUntil(90_000) {
            java.security.MessageDigest.getInstance("SHA-256").digest(app.filesDir.resolve("vault/header").readBytes())
                .joinToString("") { "%02x".format(it) } == arg("headerSha")
        }
    }

    private fun trustSwitch() = ui.onNodeWithTag("checkpoint-trust")

    @Test fun maintenancePublishTrustAndGcConsent() {
        syncToHead(); storage()
        shown(label(R.string.storage_checkpoint_title))
        // Bootstrap consent is opt-in per session: off out of the box, never earned
        // by the shared bearer alone, and switched off again before the test ends.
        trustSwitch().performScrollTo().assertIsOff()
        trustSwitch().performClick()
        ui.waitUntil(5_000) { trustSwitch().fetchSemanticsNode().config[SemanticsProperties.ToggleableState] == ToggleableState.On }
        tap(label(R.string.storage_checkpoint_publish))
        waitFor(hasText(label(R.string.storage_checkpoint_published), substring = true))
        tap(label(R.string.storage_gc_preview))
        waitFor(hasText(label(R.string.storage_gc_live), substring = true))
        tap(label(R.string.storage_gc_declare))
        shown(label(R.string.storage_gc_confirm_title))
        tap(label(R.string.storage_gc_confirm_ok))
        waitFor(hasText(label(R.string.storage_gc_declared), substring = true))
        trustSwitch().performScrollTo().performClick()
        ui.waitUntil(5_000) { trustSwitch().fetchSemanticsNode().config[SemanticsProperties.ToggleableState] == ToggleableState.Off }
    }

    @Test fun maintenancePublishRefusedForNonPublisher() {
        syncToHead(); storage()
        shown(label(R.string.storage_checkpoint_title))
        tap(label(R.string.storage_checkpoint_publish))
        shown(label(R.string.storage_checkpoint_unsupported))
        assertFalse(exists(hasText(label(R.string.storage_checkpoint_published), substring = true)))
    }
}
