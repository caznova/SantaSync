package io.acaz.ssync

import android.os.Bundle
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test

/** The §11 sealed sweep driven through the shipped library surface on device —
 * the exact calls behind the storage card — against the real managed server
 * behind the vault's own endpoint during this phase: the look-only seal over
 * aged synthetic staging, a local-only cancel that sends nothing, a reseal,
 * and the separate confirmation — whose first reply the controller withholds
 * *after* the server executed it, so the retry must surface the durable receipt
 * of the journaled request identity instead of reclaiming a second time. The
 * controller watches the wire and the server's disk; this file only drives the
 * library and reports what it returned. */
class ManagedSweepDeviceTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()
    private val inst get() = InstrumentationRegistry.getInstrumentation()
    private val app get() = inst.targetContext.applicationContext as VaultApp
    private fun arg(name: String) = requireNotNull(InstrumentationRegistry.getArguments().getString(name))
    /** Controller-visible marker, the way every device test reports its facts. */
    private fun signal(name: String, value: String) = inst.sendStatus(2, Bundle().apply { putString(name, value) })
    private fun label(id: Int, vararg args: Any) = app.getString(id, *args)
    private fun exists(m: SemanticsMatcher) = ui.onAllNodes(m).fetchSemanticsNodes().isNotEmpty()

    /** When a call fails, name the vault state and what the surface returns now. */
    private fun diagnose(e: Throwable? = null): String {
        fun <T> step(name: String, f: () -> T) = "$name=" + runCatching(f).fold(
            { v -> if (v is List<*>) v.size.toString() else v.toString() },
            { x -> x.javaClass.simpleName + ": " + x.message })
        return (listOfNotNull(e?.let { "thrown=${it.javaClass.simpleName}: ${it.message}" },
            "state=" + runCatching { app.vault.state() }.fold(
                { it.toString() }, { x -> x.javaClass.simpleName + ": " + x.message })) +
            listOf(step("listSweepPending") { app.vault.listSweepPending() },
                   step("managedPreview") { app.vault.managedPreview() }))
            .joinToString("\n")
    }

    private fun screenDump(): String {
        fun walk(n: SemanticsNode, sb: StringBuilder) {
            val ts = n.config.getOrElse(SemanticsProperties.Text) { emptyList() }
            val ds = n.config.getOrElse(SemanticsProperties.ContentDescription) { emptyList() }
            if (ts.isNotEmpty() || ds.isNotEmpty()) {
                for (t in ts) sb.appendLine("text: $t")
                for (d in ds) sb.appendLine("desc: $d")
            }
            for (c in n.children) walk(c, sb)
        }
        val sb = StringBuilder()
        runCatching { walk(ui.onRoot().fetchSemanticsNode(), sb) }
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
            ui.onNodeWithText(label(R.string.unlock_action)).performClick()
        }
    }

    private fun seal(): ManagedSweepManifest {
        val preview = app.vault.managedPreview()
        assertTrue("preview must seal on a managed server: $preview\n" + diagnose(),
            preview is ManagedPreview.Done)
        return (preview as ManagedPreview.Done).manifest
    }

    @Test fun managedSweepPreviewThenCancelSendsNothing() {
        ensureUnlocked()
        // The look-only preview through the shipped library first: the full sealed
        // manifest for the controller to compare with the server's durable files.
        val manifest = seal()
        assertEquals(arg("sweepEntries").toInt(), manifest.entries.size)
        assertEquals(arg("sweepBytes").toLong(), manifest.totalBytes)
        assertTrue(manifest.entries.all { it.state == "released" })
        signal("sweepSealManifest", manifest.manifest)
        signal("sweepSealEntries", manifest.entries.joinToString(";") { "${it.id}:${it.generation}:${it.state}:${it.length}" })

        // Cancelling a look is local-only: nothing is sent, and the journal of
        // journaled reclaim identities stays empty.
        val cancelled = runCatching { app.vault.sweepCancel(manifest.manifest) }
        assertTrue("a never-journaled look cancels as a typed absence, got ${cancelled.exceptionOrNull()}",
            cancelled.exceptionOrNull() is SsyncError.NotFound)
        assertEquals(emptyList<ManagedSweepPending>(), app.vault.listSweepPending())
        signal("sweepCancelDone", "1")
    }

    @Test fun managedSweepConfirmLostReplyKeepsIdentity() {
        ensureUnlocked()
        // Reseal on a cold process: the same eligible set answers the same seal id.
        val manifest = seal()
        assertEquals(arg("sweepManifestId"), manifest.manifest)

        // First confirmation. The controller withholds every reply after the
        // server has executed, so the attempt must settle as an ordinary
        // transport failure while the journaled identity stays pending — the
        // only durable fact the retry will need after this process is gone.
        val first = runCatching { app.vault.sweepConfirm(manifest.manifest) }
        assertTrue("a withheld reply fails as an ordinary transport error, got " +
            first.fold({ it.toString() }, { it.javaClass.simpleName + ": " + it.message }),
            first.exceptionOrNull() is SsyncError.Network)
        val journaled = app.vault.listSweepPending().single()
        assertEquals(manifest.manifest, journaled.manifest)
        signal("sweepJournaled", journaled.request_id)
    }

    @Test fun managedSweepRetrySettlesReceipt() {
        ensureUnlocked()
        // A fresh process replays exactly the identity the controller verified
        // out-of-band; it must surface the executed receipt, not reclaim again.
        val journaled = app.vault.listSweepPending().single()
        assertEquals(arg("sweepManifestId"), journaled.manifest)
        val outcome = app.vault.sweepConfirm(journaled.manifest)
        assertTrue("the retry must surface the executed receipt, got $outcome\n" + diagnose(),
            outcome is ManagedSweepOutcome.Done)
        val receipt = (outcome as ManagedSweepOutcome.Done).receipt
        assertEquals(journaled.manifest, receipt.manifest)
        assertEquals(journaled.request_id, receipt.request)
        assertEquals(arg("sweepReceiptEntries"), receipt.entries.joinToString(";") {
            "${it.id}:${it.target}:${it.length}:${it.generation}"
        })
        assertEquals(arg("sweepReclaimedAt").toLong(), receipt.reclaimed_at)
        assertTrue("the settled receipt consumes the journaled identity",
            app.vault.listSweepPending().isEmpty())
        signal("sweepReceiptDone", "1")
    }

    @Test fun managedSweepUnknownManifestIsTypedAbsence() {
        ensureUnlocked()
        assertTrue(app.vault.listSweepPending().isEmpty())
        // A manifest the server never sealed: the typed absence, nothing reclaimed,
        // and the identity minted for the attempt settled, never left pending.
        val outcome = app.vault.sweepConfirm("e".repeat(64))
        assertEquals(ManagedSweepOutcome.Absent, outcome)
        assertTrue(app.vault.listSweepPending().isEmpty())
        signal("sweepUnknown", "Absent")
    }
}
