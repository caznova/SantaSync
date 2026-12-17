package io.acaz.ssync

import android.os.Bundle
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import android.provider.OpenableColumns
import android.view.accessibility.AccessibilityNodeInfo
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.test.platform.app.InstrumentationRegistry
import androidx.work.WorkManager
import io.acaz.ssync.MixedLoadDeviceTest.Companion.COMBINED_BIN_SIZE
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import java.io.ByteArrayOutputStream
import java.io.File
import java.security.MessageDigest
import kotlin.io.path.createTempDirectory

/**
 * The four mixed lanes, each started by the production app and held at the wire tap at the same
 * instant. Nothing here runs a lane's core entry point on the app's behalf: the pin lane is started
 * by the browser's Pin action and drained by WorkManager, the export by the browser's Export action
 * into a system create-document URI, the upload by the menu's file picker through TransferManager
 * and its worker, and the thumbnail lane by opening the folder in the browser. A second vault,
 * which the app never opens, writes the fixture and teaches the tap which blob ids belong to which
 * lane. Per-lane bytes and progress are asserted before and after release; no order is imposed
 * between lanes. The queue-level ordering that the app itself imposes is reported, not asserted.
 */
class MixedOrchestrationDeviceTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()
    private val inst get() = InstrumentationRegistry.getInstrumentation()
    private val app get() = inst.targetContext.applicationContext as VaultApp
    private val args get() = InstrumentationRegistry.getArguments()
    private fun arg(key: String) = requireNotNull(args.getString(key))
    private fun label(id: Int) = app.getString(id)
    private fun status(key: String, value: String) {
        val parts = value.chunked(800)
        for ((index, part) in parts.withIndex()) {
            val field = if (parts.size == 1) key else "${key}_part_$index"
            inst.sendStatus(2, Bundle().apply { putString(field, part) })
        }
    }

    private fun shown(text: String) = ui.waitUntil(UI_MS) { ui.onAllNodesWithText(text).fetchSemanticsNodes().isNotEmpty() }
    private fun tap(text: String) { shown(text); ui.onNodeWithText(text).performClick() }
    private fun click(id: Int) = tap(label(id))
    private fun longPress(text: String) { shown(text); ui.onNodeWithText(text).performTouchInput { longClick() } }
    private fun browserCheckpoint(step: String, folderA: Node, folderB: Node) {
        fun geometry(node: SemanticsNodeInteraction) = JSONObject()
            .put("displayed", node.isDisplayed())
            .put("bounds", node.fetchSemanticsNode().boundsInRoot.toString())
        val rows = JSONObject()
        for (name in listOf("A", "B", "local", "export.bin", "pin.bin", "visible.png")) {
            val row = hasText(name) and hasClickAction()
            val count = ui.onAllNodes(row).fetchSemanticsNodes().size
            rows.put(name, JSONArray((0 until count).map { geometry(ui.onAllNodes(row)[it]) }))
        }
        val viewport = ui.onAllNodes(SemanticsMatcher.keyIsDefined(SemanticsProperties.VerticalScrollAxisRange))
        val focus = app.browserFocus.selection.value?.folder
        val activePackage = inst.uiAutomation.rootInActiveWindow?.packageName?.toString()
        status("browser", JSONObject().put("at", step)
            .put("focus", when (focus) { ROOT_ID -> "root"; folderA.id -> "A"; folderB.id -> "B"; null -> "none"; else -> "other" })
            .put("window", when { activePackage == app.packageName -> "app"; activePackage?.endsWith(".documentsui") == true -> "picker"; activePackage == null -> "none"; else -> "other" })
            .put("dialogs", ui.onAllNodes(isDialog(), useUnmergedTree = true).fetchSemanticsNodes().size)
            .put("popups", ui.onAllNodes(isPopup(), useUnmergedTree = true).fetchSemanticsNodes().size)
            .put("viewports", JSONArray(viewport.fetchSemanticsNodes().indices.map { geometry(viewport[it]) }))
            .put("rows", rows).toString())
    }
    private fun back() = ui.onNodeWithContentDescription(label(R.string.back)).performClick()
    private fun storageBack() = ui.onNodeWithContentDescription(label(R.string.back)).performScrollTo().performClick()
    private fun menu(id: Int) { click(R.string.menu); click(id) }
    private fun password(secret: String) {
        shown(label(R.string.unlock_title)); ui.onNode(hasSetTextAction()).performTextReplacement(secret); click(R.string.unlock_action)
    }

    // DocumentsUI is outside Compose's semantics tree. Never persist a hierarchy dump.
    private fun clickSystemOnce(text: String): Boolean {
        val root = inst.uiAutomation.rootInActiveWindow ?: return false
        if (root.packageName?.toString()?.endsWith(".documentsui") != true) return false
        fun click(node: AccessibilityNodeInfo): Boolean {
            if (text.equals(node.text?.toString(), ignoreCase = true) || text.equals(node.contentDescription?.toString(), ignoreCase = true)) {
                var target: AccessibilityNodeInfo? = node
                while (target != null) {
                    if (target.isClickable && target.isVisibleToUser && target.performAction(AccessibilityNodeInfo.ACTION_CLICK)) return true
                    target = target.parent
                }
            }
            return (0 until node.childCount).any { node.getChild(it)?.let(::click) == true }
        }
        return click(root)
    }
    private fun clickSystem(text: String) = ui.waitUntil(PICKER_MS) { clickSystemOnce(text) }

    private fun pick(name: String) {
        ui.waitUntil(PICKER_MS) { inst.uiAutomation.rootInActiveWindow?.packageName?.toString()?.endsWith(".documentsui") == true }
        val openedAt = SystemClock.elapsedRealtime()
        var rootsOpened = false
        var downloadsChosen = false
        ui.waitUntil(PICKER_MS) {
            if (clickSystemOnce(name)) true else {
                // DocumentsUI may restore Downloads but render its list after its toolbar.
                if (!downloadsChosen && rootsOpened) downloadsChosen = clickSystemOnce("Downloads")
                else if (!rootsOpened && SystemClock.elapsedRealtime() - openedAt >= 2_000) {
                    rootsOpened = clickSystemOnce("Show roots") || clickSystemOnce("Open navigation drawer")
                }
                false
            }
        }
    }

    private fun sha256(bytes: ByteArray) = MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }

    private fun readAll(vault: SsyncVault, node: Node): ByteArray {
        val out = ByteArrayOutputStream()
        var offset = 0uL
        while (offset < node.size) {
            val chunk = vault.read_file(node.id, offset, minOf(1uL shl 20, node.size - offset).toUInt())
            assertTrue("read_file returned no bytes", chunk.isNotEmpty())
            out.write(chunk)
            offset += chunk.size.toULong()
        }
        return out.toByteArray()
    }

    @Test fun mixedLanesOverlapThroughAppOrchestration() {
        val url = arg("url")
        val token = arg("token")
        val uploadName = arg("uploadName")
        // The host controller seeds the picker's source and pulls the exported document. Its copy
        // of the fixture formula must agree with this one before anything is measured.
        assertEquals(arg("exportHash"), sha256(fixtureBytes("B/export.bin", COMBINED_BIN_SIZE)))
        assertEquals(VaultState.NotConfigured, app.gate.resolve())
        val startedAt = SystemClock.elapsedRealtime()
        fun mark(step: String) = status("step", "$step@${SystemClock.elapsedRealtime() - startedAt}ms")

        val temp = createTempDirectory(app.filesDir.toPath(), "mixed-orchestration-").toFile()
        fun open(name: String) = SsyncVault.open(File(temp, "$name-data").path, File(temp, "$name-cache").path)
        val gate = OrchestrationWireGate(url)
        val writer = open("writer")
        val prober = open("prober")
        var primary: Throwable? = null
        var exportReadback: ParcelFileDescriptor.AutoCloseInputStream? = null
        try {
            // -- the five-input combined fixture, written by a vault the app never opens --
            writer.createVault(gate.readerUrl, token, "mixed-orchestration-writer", PASSWORD)
            val folderA = writer.createFolder(ROOT_ID, "A")
            val folderB = writer.createFolder(ROOT_ID, "B")
            val folderLocal = writer.createFolder(ROOT_ID, "local")
            val aPin = combinedUpload(writer, folderA, "pin.bin", fixtureBytes("A/pin.bin", COMBINED_BIN_SIZE))
            val bPin = combinedUpload(writer, folderB, "pin.bin", fixtureBytes("B/pin.bin", COMBINED_BIN_SIZE))
            val bExport = combinedUpload(writer, folderB, "export.bin", fixtureBytes("B/export.bin", COMBINED_BIN_SIZE))
            gate.learn(OrchestrationWireGate.Lane.UPLOAD) {
                combinedUpload(writer, folderLocal, "upload.bin", fixtureBytes("local/upload.bin", COMBINED_BIN_SIZE))
            }
            val bVisible = combinedUpload(writer, folderB, "visible.png", fixturePng256())
            assertTrue("B/visible.png must carry a generated thumbnail", bVisible.has_thumb)
            mark("seeded")

            // -- teach the tap each lane's blob ids with the core entry points the app's lanes use --
            prober.configure(gate.readerUrl, token, "mixed-orchestration-prober")
            prober.unlock_with_password(PASSWORD)
            prober.sync_now()
            prober.set_pinned(aPin.id, true)
            prober.set_pinned(bPin.id, true)
            gate.learn(OrchestrationWireGate.Lane.PIN) {
                var done = false
                repeat(20) { if (!done) done = prober.pin_download_step(8uL * 1024u * 1024u).done }
                assertTrue("the prober must finish both pinned files", done)
            }
            val proberExport = File(temp, "prober-export").also { check(it.mkdirs() || it.isDirectory) }
            gate.learn(OrchestrationWireGate.Lane.EXPORT) {
                val job = prober.exportEnqueueFile(bExport.id, proberExport.absolutePath, "export.bin")
                assertEquals(1u, prober.exportRunQueue(1u))
                assertEquals(TransferJobState.Done, prober.exportList(0u, 10u).single { it.id == job }.state)
            }
            val thumbPlain = gate.learn(OrchestrationWireGate.Lane.THUMBNAIL) { prober.thumbnail(bVisible.id) }
            assertNotNull("the prober must fetch the generated thumbnail through the tap", thumbPlain)
            val learned = gate.snapshot().getJSONObject("lanes")
            for (lane in OrchestrationWireGate.Lane.entries) {
                assertTrue("tap learned no blob id for the ${lane.label} lane: $learned", learned.getJSONObject(lane.label).getInt("learnedIds") > 0)
            }
            mark("learned")

            // -- the production app: first-run setup in its own UI, pointed at the tap --
            shown(label(R.string.setup_title))
            val fields = ui.onAllNodes(hasSetTextAction())
            fields[0].performTextReplacement(gate.readerUrl)
            fields[1].performTextReplacement(token)
            fields[2].performTextReplacement("mixed-orchestration-phone")
            click(R.string.setup_connect)
            shown(label(R.string.http_warning)); click(R.string.ok)
            password(PASSWORD)
            shown("A"); shown("B"); shown("local")
            assertEquals(VaultState.Unlocked, app.gate.resolve())
            mark("unlocked")

            // A metered emulator network needs the same user opt-in DeviceTest.pinWhileRunning applies.
            ui.waitUntil(30_000) { currentNetworkClass(app) !in UNCLASSIFIED }
            val network = currentNetworkClass(app)
            val mobile = if (network !in UNMETERED && !app.settings.allowMobileData) {
                menu(R.string.menu_storage)
                val toggle = ui.onNode(isToggleable() and hasContentDescription(label(R.string.settings_mobile)))
                toggle.performScrollTo(); toggle.assertIsOff(); toggle.performClick(); toggle.assertIsOn()
                storageBack(); shown("A")
                true
            } else false
            status("network", "class=$network mobileOptIn=$mobile allowMobileData=${app.settings.allowMobileData}")
            assertEquals("nothing may be cached for the thumbnail lane before arming", 0uL, app.vault.storage_stats().thumb_bytes)
            for (node in listOf(aPin, bPin, bExport)) assertEquals(LocalState.None, app.vault.get_node(node.id).local)
            assertTrue("the app's index must know the generated thumbnail", app.vault.get_node(bVisible.id).has_thumb)

            fun exportRow() = app.transferManager.items.value.singleOrNull { it.kind == TransferKind.Export && it.displayName == "export.bin" }
            fun uploadJob() = app.vault.transferList(0u, 100u).singleOrNull { it.name == uploadName }
            fun wmStates(name: String) = WorkManager.getInstance(app).getWorkInfosForUniqueWork(name).get().map { it.state.name }.sorted().joinToString(",")
            fun appProgress() = JSONObject()
                .put("pinWork", wmStates(Jobs.PINS)).put("pinLocal", "${app.vault.get_node(aPin.id).local}/${app.vault.get_node(bPin.id).local}")
                .put("pins", app.vault.list_pins(0u, 10u).joinToString { "${it.node.name}:${it.local_file_count}/${it.file_count}:${it.local_bytes}/${it.total_bytes}" })
                .put("export", exportRow()?.let { "${it.status}:${it.bytesDone}/${it.bytesTotal}" } ?: "none")
                .put("upload", uploadJob()?.let { "${it.state}:${it.bytesDone}/${it.size}" } ?: "none")
                .put("uploadWork", wmStates(Jobs.UPLOADS))
                .put("thumbBytes", app.vault.storage_stats().thumb_bytes)
            val active = setOf("RUNNING", "ENQUEUED")
            fun complete() = app.vault.get_node(aPin.id).local == LocalState.Full && app.vault.get_node(bPin.id).local == LocalState.Full &&
                wmStates(Jobs.PINS).split(',').none { it in active } && exportRow()?.status == TransferStatus.Completed &&
                uploadJob()?.state == TransferJobState.Done && wmStates(Jobs.UPLOADS).split(',').none { it in active } &&
                app.vault.storage_stats().thumb_bytes > 0uL

            // -- drive every lane through the app; the tap holds each lane's first response --
            gate.arm()
            val armedAt = SystemClock.elapsedRealtime()
            // The export must be queued before any upload drain holds TransferManager's queue mutex.
            tap("B"); shown("visible.png"); mark("folder-B-open")
            longPress("export.bin"); click(R.string.export)
            clickSystem("Save")
            ui.waitUntil(UI_MS) { exportRow() != null }
            mark("export-queued")
            longPress("pin.bin"); click(R.string.pin)
            ui.waitUntil(UI_MS) { app.vault.get_node(bPin.id).pin == PinState.Pinned }
            mark("pin-B")
            back(); tap("A")
            val aPinRow = ui.onNode(hasText("pin.bin") and SemanticsMatcher.keyIsDefined(SemanticsActions.OnLongClick))
            ui.waitUntil(UI_MS) { app.browserFocus.selection.value?.folder == folderA.id && aPinRow.isDisplayed() }
            browserCheckpoint("before-pin-A-long-press", folderA, folderB)
            aPinRow.performTouchInput { longClick() }; click(R.string.pin)
            ui.waitUntil(UI_MS) { app.vault.get_node(aPin.id).pin == PinState.Pinned }
            mark("pin-A")
            menu(R.string.upload_files)
            pick(uploadName)
            ui.waitUntil(UI_MS) { uploadJob() != null }
            mark("upload-queued")
            back(); shown("B")
            tap("B"); shown("visible.png")
            mark("folder-B-reopened")

            // -- barrier: every lane must have a response withheld at one and the same instant --
            while (SystemClock.elapsedRealtime() - armedAt < BARRIER_MS && !gate.allLive && gate.oldestLiveParkMs() < MAX_PARK_MS) SystemClock.sleep(50)
            val overlap = gate.allLive
            val barrier = gate.snapshot()
            val appAtBarrier = appProgress()
            status("barrier", JSONObject().put("overlap", overlap).put("tap", barrier).put("app", appAtBarrier).toString())
            val resolver = app.contentResolver
            val exportDest = resolver.persistedUriPermissions.filter { it.isReadPermission && it.isWritePermission }.singleOrNull { grant ->
                resolver.query(grant.uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
                    cursor.moveToFirst() && cursor.getString(0) == "export.bin"
                } == true
            }
            exportReadback = exportDest?.let { resolver.openFileDescriptor(it.uri, "r") }
                ?.let { ParcelFileDescriptor.AutoCloseInputStream(it) }
            status("saf", "readback-open=${exportReadback != null}")

            gate.release()
            val drain = JSONArray()
            val releasedAt = SystemClock.elapsedRealtime()
            while (SystemClock.elapsedRealtime() - releasedAt < DRAIN_MS && !complete()) {
                SystemClock.sleep(DRAIN_SAMPLE_MS)
                if (drain.length() < DRAIN_SAMPLES) drain.put(JSONObject().put("ms", SystemClock.elapsedRealtime() - releasedAt)
                    .put("pin", gate.served(OrchestrationWireGate.Lane.PIN)).put("export", gate.served(OrchestrationWireGate.Lane.EXPORT))
                    .put("thumbnail", gate.served(OrchestrationWireGate.Lane.THUMBNAIL)).put("upload", gate.served(OrchestrationWireGate.Lane.UPLOAD)))
            }
            gate.finishRecording()
            val finalTap = gate.snapshot()
            val appFinal = appProgress()
            val exported = exportReadback?.readBytes()
            status("final", JSONObject().put("complete", complete()).put("tap", finalTap).put("app", appFinal).put("drain", drain)
                .put("safReadback", exported?.let { "${it.size}:${sha256(it)}" } ?: "unavailable").toString())
            status("timeline", gate.timeline().toString())

            val missing = OrchestrationWireGate.Lane.entries.filter { barrier.getJSONObject("lanes").getJSONObject(it.label).getInt("live") == 0 }.map { it.label }
            assertTrue("no withheld response at the barrier for: $missing. tap=$barrier app=$appAtBarrier", missing.isEmpty())
            assertTrue("lanes did not all finish after release. app=$appFinal", complete())
            assertEquals("pin lane: A/pin.bin", sha256(fixtureBytes("A/pin.bin", COMBINED_BIN_SIZE)), sha256(readAll(app.vault, aPin)))
            assertEquals("pin lane: B/pin.bin", sha256(fixtureBytes("B/pin.bin", COMBINED_BIN_SIZE)), sha256(readAll(app.vault, bPin)))
            assertEquals("export lane: the SAF document must hold the plaintext", arg("exportHash"), exported?.let(::sha256))
            assertArrayEquals("thumbnail lane: the viewport's bytes", thumbPlain, app.vault.thumbnail(bVisible.id))
            writer.sync_now()
            val published = writer.lookupExactChildren(folderA.id, uploadName).single()
            assertEquals(COMBINED_BIN_SIZE.toULong(), published.size)
            assertEquals("upload lane: the peer must hold the picked file", arg("uploadHash"), sha256(readAll(writer, published)))
            val lanes = finalTap.getJSONObject("lanes")
            assertTrue("pin lane wire bytes", lanes.getJSONObject("pin").getLong("payloadBytes") >= 2 * COMBINED_BIN_SIZE)
            assertTrue("export lane wire bytes", lanes.getJSONObject("export").getLong("payloadBytes") >= COMBINED_BIN_SIZE)
            assertTrue("thumbnail lane wire bytes", lanes.getJSONObject("thumbnail").getLong("respBytes") >= thumbPlain!!.size)
            assertTrue("upload lane wire bytes", lanes.getJSONObject("upload").getLong("reqBytes") >= COMBINED_BIN_SIZE)
            for (lane in OrchestrationWireGate.Lane.entries) assertTrue("${lane.label} lane was never held", lanes.getJSONObject(lane.label).getInt("parked") >= 1)
            mark("lane-and-byte-assertions-passed")
        } catch (t: Throwable) {
            primary = t
            throw t
        } finally {
            gate.release()
            runCatching { exportReadback?.close() }
            runCatching { prober.lock() }
            runCatching { writer.lock() }
            temp.deleteRecursively()
            try { gate.close() } catch (tap: Throwable) { if (primary == null) throw tap else primary.addSuppressed(tap) }
        }
    }

    private companion object {
        const val PASSWORD = "mixed-orchestration-password"
        const val UI_MS = 60_000L
        const val PICKER_MS = 45_000L
        const val BARRIER_MS = 120_000L
        /** Below the client's 75 s response-header timeout. */
        const val MAX_PARK_MS = 60_000L
        const val DRAIN_MS = 240_000L
        const val DRAIN_SAMPLE_MS = 250L
        const val DRAIN_SAMPLES = 240
        val UNCLASSIFIED = setOf(NetworkClassification.Unknown, NetworkClassification.Offline)
        val UNMETERED = setOf(NetworkClassification.Wifi, NetworkClassification.Lan)
    }
}
