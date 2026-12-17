package io.acaz.ssync

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.os.Debug
import android.view.accessibility.AccessibilityNodeInfo
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

/**
 * Real-Provider wide-folder and cursor-cancellation instrumentation over the bounded source walk.
 *
 * Drives the production [SafChildSource] -> [SourceTreeWalk] -> [StagedAdmission] path against the
 * actual [SyntheticDisposableSafProvider] through real projected DocumentsContract child cursors
 * (not the JVM fake). It pins the four properties the synthetic unit tests cannot:
 *
 *  - a wide folder (5000 rows) is enumerated through real provider cursors with no missing and no
 *    duplicate rows;
 *  - cancelling the staged admission drops the unadmitted tail *unenumerated* (the tail is never
 *    pulled past its window) and releases the still-open provider cursor (cleanup);
 *  - the claimed-entry accounting holds at the provider boundary: admitted == durable visible rows,
 *    and resident metadata never exceeds the admission window (app memory bound);
 *  - app-side retained memory stays bounded while the provider necessarily holds the full wide
 *    listing -- the app/provider memory split is reported as evidence, not hidden.
 *
 * The provider lives in its own process (like a real DocumentsProvider), so every state read goes
 * through the `ssync:*` control channel and cursor open/close is counted provider-side. A wide
 * child MatrixCursor is provider-resident; the walk keeps at most one cursor open per depth level.
 */
@RunWith(AndroidJUnit4::class)
class SafWideFolderCursorCancelDeviceTest {

    @get:Rule
    val composeRule = createAndroidComposeRule<MainActivity>()

    private val inst get() = InstrumentationRegistry.getInstrumentation()
    private val ctx: Context get() = inst.targetContext

    private fun callProvider(method: String, extras: Bundle?): Bundle =
        ctx.contentResolver.call(Uri.parse("content://" + SyntheticSafControlProvider.AUTHORITY), method, null, extras)
            ?: Bundle()

    private fun signal(key: String, value: String) {
        inst.sendStatus(2, Bundle().apply { putString(key, value) })
    }

    private fun waitUntil(timeoutMs: Long, condition: () -> Boolean): Boolean {
        val deadline = android.os.SystemClock.uptimeMillis() + timeoutMs
        while (android.os.SystemClock.uptimeMillis() < deadline) {
            if (condition()) return true
            android.os.SystemClock.sleep(50)
        }
        return condition()
    }

    /** One bounded walk over the real provider: a projected child cursor per directory. */
    private fun walk(treeUri: Uri): SourceTreeWalk<SourceEntry> = SourceTreeWalk(
        source = SafChildSource(ctx.contentResolver, treeUri),
        rootDocumentId = SyntheticDisposableSafProvider.ROOT_DOC_ID,
        rootName = "",
        bounds = SourceTreeWalk.Bounds(),
        cancelled = { false },
        describe = { entry, _ -> entry },
    )

    @Test
    fun wideFolderDropsTailUnenumeratedReleasesProviderCursorsAndBoundsResidentMemory() {
        callProvider("ssync:reset", null)
        val treeUri = grantedSyntheticRootTree()
        val wideCount = 5_000
        callProvider("ssync:seedWide", Bundle().apply {
            putString("parent", SyntheticDisposableSafProvider.ROOT_DOC_ID)
            putInt("count", wideCount)
            putString("prefix", "wide-")
        })
        val seededNames = callProvider("ssync:listChildNames", Bundle().apply {
            putString("parent", SyntheticDisposableSafProvider.ROOT_DOC_ID)
        }).getStringArrayList("names").orEmpty().toSet()
        assertEquals("the provider must hold the whole wide folder", wideCount, seededNames.size)

        // Only the walk's projected cursors are counted from here: the picker's DocumentsUI browse
        // cursor belongs to the system, not to the source walk being measured.
        callProvider("ssync:resetCursorStats", null)

        // Phase 1: a full walk over real projected cursors sees every row exactly once.
        val all = ArrayList<String>()
        val fullWalk = walk(treeUri)
        for (e in fullWalk) all += e.displayName
        fullWalk.close()
        assertEquals(wideCount, all.size)
        assertEquals("no duplicate rows through the real provider", all.size, all.toSet().size)
        assertEquals("no missing rows through the real provider", seededNames, all.toSet())

        // Phase 2: staged admission cancelled mid-enumeration drops the unadmitted tail. Reset the
        // cursor counters so this phase isolates the dropped tail's own projected child cursor.
        callProvider("ssync:resetCursorStats", null)
        val admitted = ArrayList<String>()
        var peakResident = 0L
        val stagedWalk = walk(treeUri)
        val admission = StagedAdmission(
            window = 256,
            items = stagedWalk,
            describe = { e -> UploadCandidate(relative_path = e.displayName, size = e.size ?: 0uL, mtime_ms = e.lastModified ?: 0L) },
            check = { cs ->
                peakResident = maxOf(peakResident, cs.size.toLong())
                emptyList()
            },
            decide = { ConflictChoice.KeepBoth },
            admit = { e, _ -> admitted += e.displayName; true },
        )
        repeat(2) { admission.stage() }
        val admittedBeforeCancel = admitted.size
        assertEquals("two full windows admitted before the stop", 512, admittedBeforeCancel)
        admission.cancel()
        while (!admission.stage().finished) { /* the aborted tail is dropped unenumerated */ }

        // No missing/duplicate rows across the admitted prefix; the tail never leaks in.
        assertEquals(admittedBeforeCancel, admitted.size)
        assertEquals("no duplicate admitted rows", admitted.size, admitted.toSet().size)
        assertTrue("admitted rows are real folder entries", admitted.all { it in seededNames })
        // The unadmitted tail is dropped unenumerated: the walk never pulled past the window.
        assertTrue("tail dropped unenumerated, pulled=${admission.pulled}", admission.pulled < wideCount)
        assertEquals(512L, admission.pulled)
        // Claimed-entry accounting: admitted == durable visible rows; nothing is left resident.
        assertEquals(admission.pulled, admission.admitted + admission.skipped + admission.dropped + admission.failed)
        assertEquals(0L, admission.resident)
        assertTrue("app resident metadata never exceeds the window", peakResident <= 256)
        // Release the still-open provider cursor of the dropped tail.
        stagedWalk.close()

        // Cleanup: the dropped tail's own projected child cursor is released exactly once.
        val cursors = callProvider("ssync:getCursorStats", null)
        val opened = cursors.getInt("opened")
        val closed = cursors.getInt("closed")
        assertEquals("the dropped tail opened exactly one provider cursor", 1, opened)
        assertEquals("the dropped tail's provider cursor is released on cleanup", opened, closed)

        // Report the app-vs-provider memory split: app bounded by the window, provider holds the list.
        val appNative = Debug.getNativeHeapAllocatedSize()
        val appJava = Runtime.getRuntime().let { it.totalMemory() - it.freeMemory() }
        val providerMem = callProvider("ssync:getMemory", null)
        signal(
            "wideCursorCancel",
            "opened=$opened closed=$closed admitted=${admitted.size} pulled=${admission.pulled} " +
                "peakResident=$peakResident appNativeHeap=$appNative appJavaUsed=$appJava " +
                "providerJavaUsed=${providerMem.getLong("javaUsed")} " +
                "providerNativeHeap=${providerMem.getLong("nativeHeap")}",
        )
    }

    /**
     * The synthetic provider is protected by MANAGE_DOCUMENTS, so this app reaches its tree only
     * through a system-picker URI grant. Reuse the OS-persisted read/write grant for the exact root
     * tree if one exists; otherwise obtain it through DocumentsUI and persist it.
     */
    private fun grantedSyntheticRootTree(): Uri {
        val treeUri = SyntheticDisposableSafProvider.treeUri()
        val persisted = ctx.contentResolver.persistedUriPermissions.any {
            it.uri == treeUri && it.isReadPermission && it.isWritePermission
        }
        if (persisted) {
            signal("synthetic_tree_grant", "persisted")
            return treeUri
        }
        val picked = pickSyntheticTreeForCleanup()
        assertEquals("System picker must grant the synthetic root tree", treeUri, picked)
        signal("synthetic_tree_grant", "picker")
        return picked
    }

    private fun pickSyntheticTreeForCleanup(): Uri {
        val latch = CountDownLatch(1)
        var picked: Uri? = null
        lateinit var launcher: androidx.activity.result.ActivityResultLauncher<Uri?>
        inst.runOnMainSync {
            launcher = composeRule.activity.activityResultRegistry.register(
                "wide-cancel-picker-${System.nanoTime()}", ActivityResultContracts.OpenDocumentTree(),
            ) { picked = it; latch.countDown() }
            launcher.launch(null)
        }
        val auto = inst.uiAutomation
        fun findNode(node: AccessibilityNodeInfo?, label: String, withinId: String? = null, inScope: Boolean = withinId == null): AccessibilityNodeInfo? {
            if (node == null) return null
            val scoped = inScope || node.viewIdResourceName == withinId
            if (scoped && (node.text?.toString()?.equals(label, true) == true ||
                node.contentDescription?.toString()?.equals(label, true) == true)
            ) return node
            for (i in 0 until node.childCount) findNode(node.getChild(i), label, withinId, scoped)?.let { return it }
            return null
        }
        fun clickNode(node: AccessibilityNodeInfo?): Boolean {
            var current = node
            while (current != null) {
                if (current.isVisibleToUser && current.isClickable && current.performAction(AccessibilityNodeInfo.ACTION_CLICK)) return true
                current = current.parent
            }
            return false
        }
        val drawer = waitUntil(5_000) {
            val root = auto.rootInActiveWindow ?: return@waitUntil false
            val nav = findNode(root, "Show roots") ?: return@waitUntil false
            nav.performAction(AccessibilityNodeInfo.ACTION_CLICK)
        }
        if (drawer) {
            assertTrue("Synthetic root must be selectable", waitUntil(10_000) {
                val root = auto.rootInActiveWindow ?: return@waitUntil false
                val node = findNode(root, "Synthetic SAF", "com.android.documentsui:id/roots_list") ?: return@waitUntil false
                clickNode(node)
            })
        }
        assertTrue("Use this folder must be selectable", waitUntil(15_000) {
            val root = auto.rootInActiveWindow ?: return@waitUntil false
            val node = findNode(root, "Use this folder") ?: return@waitUntil false
            val click = node.takeIf { it.isClickable } ?: node.parent?.takeIf { it.isClickable }
            click?.performAction(AccessibilityNodeInfo.ACTION_CLICK) == true
        })
        waitUntil(5_000) {
            val root = auto.rootInActiveWindow ?: return@waitUntil false
            findNode(root, "Allow")?.performAction(AccessibilityNodeInfo.ACTION_CLICK) == true
        }
        assertTrue("System picker must return a tree URI", latch.await(30, TimeUnit.SECONDS))
        inst.runOnMainSync { launcher.unregister() }
        val uri = requireNotNull(picked)
        assertEquals("System picker must return synthetic provider", SyntheticDisposableSafProvider.AUTHORITY, uri.authority)
        ctx.contentResolver.takePersistableUriPermission(
            uri, Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION,
        )
        val permission = ctx.contentResolver.persistedUriPermissions.singleOrNull { it.uri == uri }
        assertNotNull("System picker must persist the selected tree grant", permission)
        assertTrue(permission!!.isReadPermission && permission.isWritePermission)
        return uri
    }
}
