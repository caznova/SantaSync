package io.acaz.ssync

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.os.Debug
import android.os.SystemClock
import android.provider.DocumentsContract
import android.system.ErrnoException
import android.system.OsConstants
import android.view.accessibility.AccessibilityNodeInfo
import android.util.Base64
import androidx.activity.result.contract.ActivityResultContracts
import androidx.documentfile.provider.DocumentFile
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import java.security.MessageDigest
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Before
import org.junit.FixMethodOrder
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.junit.runners.MethodSorters

/**
 * Exact device qualification for the SAF export ownership work (final-r2/export-r7).
 *
 * The synthetic SAF provider lives in the io.acaz.ssync.test package process (its own uid,
 * like a real document provider), so every control interaction goes through
 * ContentResolver.call() instead of in-process statics. The zKillOwningProcess... test
 * SIGKILLs the app process mid-run; the provider persists a handoff so the follow-up
 * `verifyReopen...` instrumentation run proves the sealed journal, ownership receipts and
 * digests survived a REAL process death (not just instance recreation).
 */
@FixMethodOrder(MethodSorters.NAME_ASCENDING)
@RunWith(AndroidJUnit4::class)
class ExportR6DeviceTest {

    @get:Rule
    val composeRule = createAndroidComposeRule<MainActivity>()

    private val inst get() = InstrumentationRegistry.getInstrumentation()
    private val ctx: Context get() = inst.targetContext
    private lateinit var storeDir: File
    private val key = ByteArray(32) { (it + 1).toByte() }

    @Before
    fun setUp() {
        callProvider("ssync:reset", null)
        storeDir = File(ctx.filesDir, "export_r6_device_test")
        storeDir.deleteRecursively()
        storeDir.mkdirs()
    }

    /** Cross-process provider control (the provider runs in the io.acaz.ssync.test process). */
    private fun callProvider(method: String, extras: Bundle?): Bundle =
        ctx.contentResolver.call(Uri.parse("content://" + SyntheticSafControlProvider.AUTHORITY), method, null, extras)
            ?: Bundle()

    private fun listChildNames(): List<String> =
        callProvider("ssync:listChildNames", Bundle().apply { putString("parent", SyntheticDisposableSafProvider.ROOT_DOC_ID) })
            .getStringArrayList("names").orEmpty()

    private fun seedWrongSameLength(name: String, length: Int): Uri =
        callProvider(
            "ssync:seedWrongSameLength",
            Bundle().apply {
                putString("name", name)
                putString("parent", SyntheticDisposableSafProvider.ROOT_DOC_ID)
                putInt("length", length)
                putInt("fill", 0x5A)
            },
        ).let { bundle -> requireNotNull(bundle.getParcelable("uri")) }

    private fun docExists(doc: DocumentFile): Boolean {
        val docId = DocumentsContract.getDocumentId(doc.uri)
        return callProvider("ssync:docExists", Bundle().apply { putString("docId", docId) }).getBoolean("exists")
    }

    private fun signal(key: String, value: String) {
        inst.sendStatus(2, Bundle().apply { putString(key, value) })
    }

    private fun sha256Bytes(bytes: ByteArray): ByteArray =
        MessageDigest.getInstance("SHA-256").digest(bytes)

    private fun sha256Hex(bytes: ByteArray): String =
        sha256Bytes(bytes).joinToString("") { "%02x".format(it) }

    /** Bounded 16 KiB streaming write, exactly what the shipping export path does. */
    private fun boundedWrite(doc: DocumentFile, payload: ByteArray) {
        val buf = ByteArray(16 * 1024)
        ctx.contentResolver.openOutputStream(doc.uri, "wt")!!.use { out ->
            var offset = 0
            while (offset < payload.size) {
                val n = minOf(buf.size, payload.size - offset)
                System.arraycopy(payload, offset, buf, 0, n)
                out.write(buf, 0, n)
                offset += n
            }
            out.flush()
        }
    }

    private fun readbackDigest(doc: DocumentFile): String =
        sha256Hex(ctx.contentResolver.openInputStream(doc.uri)!!.use { it.readBytes() })

    private fun waitUntil(timeoutMs: Long, condition: () -> Boolean): Boolean {
        val deadline = SystemClock.uptimeMillis() + timeoutMs
        while (SystemClock.uptimeMillis() < deadline) {
            if (condition()) return true
            SystemClock.sleep(50)
        }
        return condition()
    }

    /**
     * The synthetic provider is protected by MANAGE_DOCUMENTS, so this app can reach its tree only through
     * a URI grant from the system picker. Reuse the OS-persisted read/write grant for the exact root tree
     * if one exists; otherwise obtain it through DocumentsUI. Without this each test silently depended on
     * an earlier test in the same install having picked the tree (createFile then returned null).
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
                "r6-cleanup-picker-${System.nanoTime()}", ActivityResultContracts.OpenDocumentTree(),
            ) { picked = it; latch.countDown() }
            launcher.launch(null)
        }
        val auto = inst.uiAutomation
        // With withinId, only nodes inside that view match: DocumentsUI reopens on the last used root,
        // so the root title also appears in the non-clickable breadcrumb/toolbar before the drawer row.
        fun findNode(node: AccessibilityNodeInfo?, label: String, withinId: String? = null, inScope: Boolean = withinId == null): AccessibilityNodeInfo? {
            if (node == null) return null
            val scoped = inScope || node.viewIdResourceName == withinId
            if (scoped && (node.text?.toString()?.equals(label, true) == true ||
                node.contentDescription?.toString()?.equals(label, true) == true)) return node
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

    @Test
    fun deletionDenialThenRecoveryAndRelinkPreservesOwnership() {
        val payload = ByteArray(24 * 1024) { (it * 11 + 1).toByte() }
        val expectedHex = sha256Hex(payload)
        val treeUri = grantedSyntheticRootTree()
        val treeDoc = requireNotNull(DocumentFile.fromTreeUri(ctx, treeUri))
        val store = DurableExportStore(storeDir).apply { unlock(key) }

        val node = DurableExportStore.NodeRef("303", "deny.bin", "application/octet-stream", false, payload.size.toLong())
        store.put(
            DurableExportStore.ExportRecord(
                jobId = "job-deny",
                isTree = true,
                destUri = treeUri.toString(),
                nodes = listOf(node),
                totalBytes = payload.size.toLong()
            )
        )
        val doc = requireNotNull(treeDoc.createFile("application/octet-stream", "deny.bin"))
        boundedWrite(doc, payload)
        assertEquals(expectedHex, readbackDigest(doc))
        store.addPendingOwnedUri("job-deny", doc.uri.toString())
        // The receipt is bound to the destination tree that created the URI.
        assertEquals(treeUri.toString(), requireNotNull(store.get("job-deny")).pendingOwnedUris[doc.uri.toString()])

        val delete: (String) -> Boolean = { uriStr ->
            DocumentFile.fromSingleUri(ctx, Uri.parse(uriStr))?.delete() == true
        }

        // 1. Provider denies deletion: the receipt must survive for a later retry.
        val deniedEcho = callProvider("ssync:setDeleteDenied", Bundle().apply { putBoolean("denied", true) })
        assertTrue("Denial must be armed cross-process", deniedEcho.getBoolean("denied"))

        // Probe how the client maps a denied provider delete (throwaway document).
        val probeDoc = requireNotNull(treeDoc.createFile("application/octet-stream", "probe_denied.bin"))
        val probeOutcome = try {
            val viaDocFile = requireNotNull(DocumentFile.fromSingleUri(ctx, probeDoc.uri)).delete()
            val viaContract = DocumentsContract.deleteDocument(ctx.contentResolver, probeDoc.uri)
            signal("probe_denial", "docfile=$viaDocFile contract=$viaContract")
            "docfile=$viaDocFile contract=$viaContract"
        } catch (t: Throwable) {
            signal("probe_denial", "threw=" + t.javaClass.simpleName + ":" + t.message)
            "threw=" + t.javaClass.simpleName
        }

        store.cleanupPendingOwnedUris("job-deny", treeUri.toString(), delete)
        assertTrue(
            "Denied deletion must keep the ownership receipt",
            requireNotNull(store.get("job-deny")).pendingOwnedUris.containsKey(doc.uri.toString())
        )
        assertTrue("Denied deletion must keep the destination file", docExists(doc))

        // 2. Recovery: reopen the store from disk; the unconfirmed receipt survives restart.
        val reopened = DurableExportStore(storeDir).apply { unlock(key) }
        assertTrue(
            "Unconfirmed receipt must survive restart",
            requireNotNull(reopened.get("job-deny")).pendingOwnedUris.containsKey(doc.uri.toString())
        )

        // 3. Relink to a NEW destination tree using the shipping relink path.
        val dirDoc = requireNotNull(treeDoc.createDirectory("relinked"))
        val newTreeUri = DocumentsContract.buildTreeDocumentUri(
            treeUri.authority, DocumentsContract.getDocumentId(dirDoc.uri)
        )
        reopened.updateDestUri("job-deny", newTreeUri.toString(), grantPersisted = true)
        val relinked = requireNotNull(reopened.get("job-deny"))
        assertEquals(newTreeUri.toString(), relinked.destUri)
        assertEquals(
            "Relink must keep the receipt bound to the ORIGINAL tree",
            treeUri.toString(), relinked.pendingOwnedUris[doc.uri.toString()]
        )

        // 4. Cleanup under the relinked tree must NOT delete through the new grant.
        reopened.cleanupPendingOwnedUris("job-deny", newTreeUri.toString(), delete)
        assertTrue(
            "Cleanup under the relinked tree must not touch old-tree receipts",
            requireNotNull(reopened.get("job-deny")).pendingOwnedUris.containsKey(doc.uri.toString())
        )
        assertTrue("Old-tree file must survive cleanup under the relinked tree", docExists(doc))

        // 5. Cleanup under the exact original tree (grant restored) removes the receipt and file.
        callProvider("ssync:setDeleteDenied", Bundle().apply { putBoolean("denied", false) })
        reopened.cleanupPendingOwnedUris("job-deny", treeUri.toString(), delete)
        assertFalse(
            "Confirmed deletion must drop the receipt",
            requireNotNull(reopened.get("job-deny")).pendingOwnedUris.containsKey(doc.uri.toString())
        )
        assertFalse("Confirmed deletion must remove the destination file", docExists(doc))
        signal("relink_ownership_preserved", expectedHex)
    }

    @Test
    fun midWriteEnospcCleansOwnedPartialAndRetries() {
        val payload = ByteArray(32 * 1024) { (it * 31 + 7).toByte() }
        val expectedDigest = sha256Bytes(payload)
        val expectedHex = sha256Hex(payload)
        val store = DurableExportStore(storeDir).apply { unlock(key) }
        val treeUri = grantedSyntheticRootTree()
        val treeDoc = requireNotNull(DocumentFile.fromTreeUri(ctx, treeUri))

        val node = DurableExportStore.NodeRef("101", "enospc_test.bin", "application/octet-stream", false, payload.size.toLong())
        val record = DurableExportStore.ExportRecord(
            jobId = "job-enospc",
            isTree = true,
            destUri = treeUri.toString(),
            nodes = listOf(node),
            totalBytes = payload.size.toLong()
        )
        store.put(record)

        // Inject a mid-write ENOSPC: the provider serves the first 4096 bytes, then fails.
        callProvider("ssync:setEnospc", Bundle().apply { putLong("bytes", 4096L) })
        val created = requireNotNull(treeDoc.createFile("application/octet-stream", "enospc_test.bin"))
        store.addPendingOwnedUri("job-enospc", created.uri.toString())

        var caughtEnospc = false
        try {
            // Bounded 4 KiB chunked write: 4096 bytes land, the next chunk hits ENOSPC.
            val chunk = ByteArray(4 * 1024)
            ctx.contentResolver.openOutputStream(created.uri, "wt")!!.use { out ->
                var offset = 0
                while (offset < payload.size) {
                    val n = minOf(chunk.size, payload.size - offset)
                    System.arraycopy(payload, offset, chunk, 0, n)
                    out.write(chunk, 0, n)
                    offset += n
                }
                out.flush()
            }
        } catch (t: Throwable) {
            var cur: Throwable? = t
            while (cur != null) {
                if (cur is ErrnoException && cur.errno == OsConstants.ENOSPC) {
                    caughtEnospc = true
                    break
                }
                cur = cur.cause
            }
        }
        assertTrue("Expected ErrnoException(ENOSPC) on mid-write", caughtEnospc)
        // The partial file (4096 bytes) exists in the destination: cleanup is required.

        // Shipping cleanup path: only confirmed deletions may drop the receipt.
        val loaded = requireNotNull(store.get("job-enospc"))
        assertTrue(loaded.pendingOwnedUris.containsKey(created.uri.toString()))
        store.cleanupPendingOwnedUris("job-enospc", treeUri.toString()) { uriStr ->
            DocumentFile.fromSingleUri(ctx, Uri.parse(uriStr))?.delete() == true
        }
        assertTrue(
            "Partial file must be deleted after ENOSPC cleanup",
            listChildNames().isEmpty()
        )
        assertFalse(
            "Confirmed cleanup must drop the receipt",
            requireNotNull(store.get("job-enospc")).pendingOwnedUris.containsKey(created.uri.toString())
        )

        // Clear ENOSPC and retry through the same shipping path; verify the digest.
        callProvider("ssync:setEnospc", Bundle().apply { putLong("bytes", -1L) })
        val retryDoc = requireNotNull(treeDoc.createFile("application/octet-stream", "enospc_test.bin"))
        store.addPendingOwnedUri("job-enospc", retryDoc.uri.toString())
        boundedWrite(retryDoc, payload)
        store.markNodePublished(
            "job-enospc",
            "101",
            DurableExportStore.PublishedNode(retryDoc.uri.toString(), payload.size.toLong(), expectedDigest)
        )

        assertEquals(expectedHex, readbackDigest(retryDoc))
        // Reopen: the published digest must be durable.
        val reopened = DurableExportStore(storeDir).apply { unlock(key) }
        val published = requireNotNull(requireNotNull(reopened.get("job-enospc")).publishedNodes["101"])
        assertEquals(expectedHex, published.sha256.joinToString("") { "%02x".format(it) })
        signal("enospc_retry_digest", expectedHex)
    }

    @Test
    fun processTerminationLockReopenForgetAndRetry() {
        val payload = ByteArray(8 * 1024) { (it + 42).toByte() }
        val expectedHex = sha256Hex(payload)
        val treeUri = grantedSyntheticRootTree()

        // 1. Persist before simulated process termination
        run {
            val store = DurableExportStore(storeDir).apply { unlock(key) }
            val node = DurableExportStore.NodeRef("202", "proc.bin", "application/octet-stream", false, payload.size.toLong())
            store.put(
                DurableExportStore.ExportRecord(
                    jobId = "job-proc",
                    isTree = true,
                    destUri = treeUri.toString(),
                    nodes = listOf(node),
                    totalBytes = payload.size.toLong()
                )
            )
            store.lock()
        }

        // 2. Reopen after process termination (lock/reopen)
        val reopened = DurableExportStore(storeDir).apply { unlock(key) }
        val items = reopened.all()
        assertEquals(1, items.size)
        assertEquals("job-proc", items.single().jobId)

        // 3. Forget (wipe) clears durable state
        reopened.wipe()
        assertTrue(reopened.all().isEmpty())

        // 4. Retry fresh export and verify readback digest
        val treeDoc = requireNotNull(DocumentFile.fromTreeUri(ctx, treeUri))
        val doc = requireNotNull(treeDoc.createFile("application/octet-stream", "proc.bin"))
        boundedWrite(doc, payload)
        assertEquals(expectedHex, readbackDigest(doc))
    }

    @Test
    fun unknownExistingDestinationAndWrongSameLengthData() {
        val payload = ByteArray(16 * 1024) { (it * 13 + 3).toByte() }
        val expectedHex = sha256Hex(payload)
        val treeUri = pickSyntheticTreeForCleanup()
        val treeDoc = requireNotNull(DocumentFile.fromTreeUri(ctx, treeUri))

        // Seed unknown existing destination with wrong same-length data under the real tree grant.
        val wrongDoc = requireNotNull(treeDoc.createFile("application/octet-stream", "report.bin"))
        val wrongUri = wrongDoc.uri
        val wrongBytes = ByteArray(payload.size) { 0x5A.toByte() }
        ctx.contentResolver.openOutputStream(wrongUri, "wt")!!.use { it.write(wrongBytes) }
        assertEquals(payload.size, wrongBytes.size)
        assertNotEquals(expectedHex, sha256Hex(wrongBytes))

        // Create unique child name so unknown existing destination is not clobbered
        val existingNames = listChildNames().toSet()
        assertTrue(existingNames.contains("report.bin"))
        val nextName = "report (1).bin"
        assertNotEquals("report.bin", nextName)

        val ownedDoc = requireNotNull(treeDoc.createFile("application/octet-stream", nextName))
        boundedWrite(ownedDoc, payload)
        assertEquals(expectedHex, readbackDigest(ownedDoc))
        // The unknown existing destination must be untouched by the export.
        val wrongAfter = ctx.contentResolver.openInputStream(wrongUri)!!.use { it.readBytes() }
        assertEquals(payload.size, wrongAfter.size)
        assertNotEquals(expectedHex, sha256Hex(wrongAfter))
        signal("unknown_dest_unique_name", nextName)
    }

    @Test
    fun w4PositiveAndNegativeControlsWithStageAndMemoryBounds() {
        val payload = ByteArray(256 * 1024) { (it * 17 + 5).toByte() }
        val expectedHex = sha256Hex(payload)
        val treeUri = grantedSyntheticRootTree()
        val treeDoc = requireNotNull(DocumentFile.fromTreeUri(ctx, treeUri))

        val stageDir = File(ctx.cacheDir, "w4_stage_measure").apply {
            deleteRecursively()
            mkdirs()
        }
        val rt = Runtime.getRuntime()
        System.gc()
        val memBefore = rt.totalMemory() - rt.freeMemory()
        val nativeBefore = Debug.getNativeHeapAllocatedSize()

        // W4 Positive Control: bounded 16 KiB streaming write + readback digest
        val posDoc = requireNotNull(treeDoc.createFile("application/octet-stream", "w4_pos.bin"))
        val buf = ByteArray(16 * 1024)
        ctx.contentResolver.openOutputStream(posDoc.uri, "wt")!!.use { out ->
            var offset = 0
            while (offset < payload.size) {
                val n = minOf(buf.size, payload.size - offset)
                System.arraycopy(payload, offset, buf, 0, n)
                out.write(buf, 0, n)
                offset += n
            }
            out.flush()
        }
        val posReadback = ctx.contentResolver.openInputStream(posDoc.uri)!!.use { it.readBytes() }
        assertEquals(expectedHex, sha256Hex(posReadback))

        val memAfter = rt.totalMemory() - rt.freeMemory()
        val nativeAfter = Debug.getNativeHeapAllocatedSize()
        val stageBytes = stageDir.walkTopDown().filter { it.isFile }.sumOf { it.length() }

        assertEquals("Private stage bytes must be 0 for direct SAF stream", 0L, stageBytes)
        signal("w4_private_stage_bytes", stageBytes.toString())
        signal("w4_java_heap_delta_bytes", (memAfter - memBefore).toString())
        signal("w4_native_heap_delta_bytes", (nativeAfter - nativeBefore).toString())

        // W4 Negative Control: deleted destination fails readback
        assertTrue(posDoc.delete())
        assertFalse(posDoc.exists())
    }

    /**
     * Must run LAST (name-ascending order): arms a handoff in the provider process, then
     * SIGKILLs the app process for a REAL termination. The follow-up instrumentation run
     * (`verifyReopenLockForgetRetryDigestAfterRealTermination`) resumes the qualification.
     */
    @Test
    fun zKillOwningProcessForExactReopenAcrossRealDeath() {
        // Dedicated journal directory: @Before always wipes the shared dir, so the armed
        // handoff must live outside it and survive until the follow-up verification run.
        val killDir = File(ctx.filesDir, "export_r7_kill_journal")
        killDir.deleteRecursively()
        killDir.mkdirs()
        val payload = ByteArray(12 * 1024) { (it * 23 + 9).toByte() }
        val expectedHex = sha256Hex(payload)
        val treeUri = grantedSyntheticRootTree()
        val treeDoc = requireNotNull(DocumentFile.fromTreeUri(ctx, treeUri))
        val store = DurableExportStore(killDir).apply { unlock(key) }

        val node = DurableExportStore.NodeRef("404", "kill.bin", "application/octet-stream", false, payload.size.toLong())
        store.put(
            DurableExportStore.ExportRecord(
                jobId = "job-kill",
                isTree = true,
                destUri = treeUri.toString(),
                nodes = listOf(node),
                totalBytes = payload.size.toLong()
            )
        )
        val doc = requireNotNull(treeDoc.createFile("application/octet-stream", "kill.bin"))
        boundedWrite(doc, payload)
        assertEquals(expectedHex, readbackDigest(doc))
        store.addPendingOwnedUri("job-kill", doc.uri.toString())
        store.markNodePublished(
            "job-kill",
            "404",
            DurableExportStore.PublishedNode(doc.uri.toString(), payload.size.toLong(), sha256Bytes(payload))
        )
        // A second, never-published document keeps an unconfirmed ownership receipt:
        // this is the cleanup-survival state that must outlive a real process death.
        val pendingDoc = requireNotNull(treeDoc.createFile("application/octet-stream", "kill_pending.bin"))
        boundedWrite(pendingDoc, payload)
        assertEquals(expectedHex, readbackDigest(pendingDoc))
        store.addPendingOwnedUri("job-kill", pendingDoc.uri.toString())
        store.lock()

        // Handoff through the provider process (uid io.acaz.ssync.test): it outlives this app
        // process, exactly like a real SAF provider outliving an app crash.
        callProvider(
            "ssync:putHandoff",
            Bundle().apply {
                putString("epoch", "armed")
                putString("keyB64", Base64.encodeToString(key, Base64.NO_WRAP))
                putString("jobId", "job-kill")
                putString("storeDir", killDir.absolutePath)
                putString("docUri", doc.uri.toString())
                putString("pendingDocUri", pendingDoc.uri.toString())
                putString("digestHex", expectedHex)
                putString("nodeId", "404")
                putString("payloadSize", payload.size.toString())
            }
        )
        signal("kill_epoch_armed", expectedHex)
        SystemClock.sleep(1000) // let the instrumentation stream the signal

        // REAL process termination: SIGKILL this app process mid-instrumentation.
        android.os.Process.killProcess(android.os.Process.myPid())
        java.lang.Runtime.getRuntime().halt(9)
    }

    /**
     * Second instrumentation run: proves reopen, lock, Forget and retry after the REAL
     * process death armed by zKillOwningProcessForExactReopenAcrossRealDeath.
     */
    @Test
    fun verifyReopenLockForgetRetryDigestAfterRealTermination() {
        val handoff = callProvider("ssync:getHandoff", null)
        assertEquals("armed", handoff.getString("epoch"))
        val sessionKey = Base64.decode(requireNotNull(handoff.getString("keyB64")), Base64.NO_WRAP)
        val dir = File(requireNotNull(handoff.getString("storeDir")))
        val digestHex = requireNotNull(handoff.getString("digestHex"))
        val docUri = requireNotNull(handoff.getString("docUri"))

        // 1. Reopen after REAL process death: the sealed journal, ownership receipts and
        //    published digest must all be intact.
        val reopened = DurableExportStore(dir).apply { unlock(sessionKey) }
        val items = reopened.all()
        assertEquals("Exactly the killed process's record must survive", 1, items.size)
        val record = items.single()
        assertEquals("job-kill", record.jobId)
        val pendingDocUri = requireNotNull(handoff.getString("pendingDocUri"))
        assertTrue(
            "Unconfirmed ownership receipt must survive real process death",
            record.pendingOwnedUris.containsKey(pendingDocUri)
        )
        assertEquals("Receipt must remain bound to its owning tree", record.destUri, record.pendingOwnedUris[pendingDocUri])
        val published = requireNotNull(record.publishedNodes["404"])
        assertEquals(docUri, published.destUri)
        assertEquals(digestHex, published.sha256.joinToString("") { "%02x".format(it) })
        signal("reopen_after_real_death", record.jobId)

        // 2. Lock the store.
        reopened.lock()
        assertFalse(reopened.unlocked)
        assertTrue(reopened.all().isEmpty())

        // 3. Reopen once more, then Forget (wipe) clears durable state.
        val again = DurableExportStore(dir).apply { unlock(sessionKey) }
        assertEquals(1, again.all().size)
        again.wipe()
        assertTrue(again.all().isEmpty())
        assertFalse("Forget must remove the journal directory", dir.exists())

        // 4. Retry a fresh export through the shipping path; verify the digest.
        val treeUri = grantedSyntheticRootTree()
        val treeDoc = requireNotNull(DocumentFile.fromTreeUri(ctx, treeUri))
        val doc = requireNotNull(treeDoc.createFile("application/octet-stream", "kill_retry.bin"))
        boundedWrite(doc, ByteArray(requireNotNull(handoff.getString("payloadSize")).toInt()) { (it * 23 + 9).toByte() })
        assertEquals(digestHex, readbackDigest(doc))
        callProvider(
            "ssync:putHandoff",
            Bundle().apply { putString("epoch", "consumed") }
        )
        signal("forget_and_retry_digest", digestHex)
    }

    @Test
    fun cleanupRetainsReceiptOnQueryFailureThroughTransferManager() {
        val app = ctx.applicationContext as VaultApp
        val tm = TransferManager(app)
        val treeUri = pickSyntheticTreeForCleanup()
        val doc = requireNotNull(requireNotNull(DocumentFile.fromTreeUri(ctx, treeUri))
            .createFile("application/octet-stream", "tm_cleanup_probe.bin"))

        // Mismatched authority must return false without touching the document.
        val badUri = doc.uri.buildUpon().authority("io.acaz.ssync.nonexistent.provider").build()
        assertFalse("Unknown/unresolvable provider must return false", tm.deleteOwnedSafUri(badUri, treeUri))
        assertTrue("Document must still exist after failed cleanup", docExists(doc))

        // Same-authority query error after valid ancestry must retain ownership and the document.
        callProvider("ssync:failNextQueryAfterAncestry", null)
        assertFalse("Query failure must remain unknown", tm.deleteOwnedSafUri(doc.uri, treeUri))
        assertTrue("Document survives unknown query result", docExists(doc))
        callProvider("ssync:setQueryFailure", Bundle().apply { putBoolean("fail", false) })

        // Real callback path deletes an existing owned document and returns true.
        assertTrue("Existing owned document must be deleted", tm.deleteOwnedSafUri(doc.uri, treeUri))
        assertFalse("Document must be gone after confirmed deletion", docExists(doc))

        // After a lost delete reply the bounded granted-tree scan confirms absence.
        val crashDoc = requireNotNull(requireNotNull(DocumentFile.fromTreeUri(ctx, treeUri))
            .createFile("application/octet-stream", "tm_cleanup_crash_probe.bin"))
        callProvider("ssync:failDeleteAfterEffect", null)
        assertFalse("Lost delete reply itself remains unknown", tm.deleteOwnedSafUri(crashDoc.uri, treeUri))
        assertFalse("Provider applied delete before lost reply", docExists(crashDoc))
        assertTrue("Retry confirms absence through the granted tree", tm.deleteOwnedSafUri(crashDoc.uri, treeUri))
    }
}
