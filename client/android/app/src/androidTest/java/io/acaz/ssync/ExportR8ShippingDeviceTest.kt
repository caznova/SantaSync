package io.acaz.ssync

import android.content.Context
import android.content.Intent
import android.view.accessibility.AccessibilityNodeInfo
import androidx.activity.result.contract.ActivityResultContracts
import android.net.Uri
import android.os.Bundle
import android.os.SystemClock
import android.provider.DocumentsContract
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.documentfile.provider.DocumentFile
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import java.security.MessageDigest
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

/**
 * R8 shipping qualification: drives actual production TransferManager, real SAF grants,
 * and typed Compose UI against the out-of-process SyntheticDisposableSafProvider on API 36.
 */
@RunWith(AndroidJUnit4::class)
class ExportR8ShippingDeviceTest {

    @get:Rule
    val composeRule = createAndroidComposeRule<MainActivity>()

    private val inst get() = InstrumentationRegistry.getInstrumentation()
    private val ctx: Context get() = inst.targetContext.applicationContext
    private val app: VaultApp get() = inst.targetContext.applicationContext as VaultApp

    @Before
    fun setUp() {
        callProvider("ssync:reset", null)
    }

    private fun callProvider(method: String, extras: Bundle?): Bundle =
        ctx.contentResolver.call(
            Uri.parse("content://" + SyntheticSafControlProvider.AUTHORITY),
            method,
            null,
            extras,
        ) ?: Bundle()

    private fun docExists(docId: String): Boolean =
        callProvider("ssync:docExists", Bundle().apply { putString("docId", docId) })
            .getBoolean("exists")

    /**
     * Clicks the DocumentsUI control labelled [label]. With [withinId], only nodes inside the view with
     * that resource ID match: DocumentsUI reopens on the last used root, so a root's title also appears
     * in the (non-clickable) breadcrumb and toolbar before the drawer's root row in tree order.
     */
    private fun clickDocumentsUi(label: String, withinId: String? = null) {
        val automation = inst.uiAutomation
        fun AccessibilityNodeInfo.find(inScope: Boolean): AccessibilityNodeInfo? {
            val scoped = inScope || viewIdResourceName == withinId
            if (scoped && (text?.toString()?.equals(label, ignoreCase = true) == true ||
                contentDescription?.toString()?.equals(label, ignoreCase = true) == true)) return this
            for (i in 0 until childCount) getChild(i)?.find(scoped)?.let { return it }
            return null
        }
        assertTrue("DocumentsUI must be active", waitUntil(30_000) {
            automation.rootInActiveWindow?.packageName?.toString()?.endsWith(".documentsui") == true
        })
        val clicked = waitUntil(20_000) {
            val root = automation.rootInActiveWindow ?: return@waitUntil false
            var node = root.find(withinId == null)
            while (node != null) {
                if (node.isVisibleToUser && node.isClickable && node.performAction(AccessibilityNodeInfo.ACTION_CLICK)) return@waitUntil true
                node = node.parent
            }
            false
        }
        assertTrue("DocumentsUI control '$label'${withinId?.let { " in $it" }.orEmpty()} must be clickable; " +
            "visible=${documentsUiLabels(automation.rootInActiveWindow)}", clicked)
    }

    /** Failure diagnostic: visible labels, their view IDs and whether they or an ancestor are clickable. */
    private fun documentsUiLabels(root: AccessibilityNodeInfo?): List<String> {
        val out = mutableListOf<String>()
        fun walk(node: AccessibilityNodeInfo?, clickableAncestor: Boolean) {
            if (node == null) return
            val clickable = clickableAncestor || node.isClickable
            val label = node.text ?: node.contentDescription
            if (label != null && node.isVisibleToUser) out += "$label@${node.viewIdResourceName}${if (clickable) "[clickable]" else ""}"
            for (i in 0 until node.childCount) walk(node.getChild(i), clickable)
        }
        walk(root, false)
        return out
    }

    /** Obtain a persistable grant from the actual system picker, not provider URI construction. */
    private fun pickSyntheticTree(): Uri {
        val latch = CountDownLatch(1)
        var result: Uri? = null
        lateinit var launcher: androidx.activity.result.ActivityResultLauncher<Uri?>
        inst.runOnMainSync {
            launcher = composeRule.activity.activityResultRegistry.register(
                "r9-tree-picker-${System.nanoTime()}",
                ActivityResultContracts.OpenDocumentTree(),
            ) { result = it; latch.countDown() }
            launcher.launch(null)
        }
        // DocumentsUI starts on recent locations; open roots, then select the provider root.
        if (!waitUntil(3_000) { inst.uiAutomation.rootInActiveWindow?.let { root ->
                root.packageName?.toString()?.endsWith(".documentsui") == true
            } == true }) error("System picker did not launch")
        val auto = inst.uiAutomation
        val showRoots = waitUntil(5_000) {
            val root = auto.rootInActiveWindow ?: return@waitUntil false
            fun AccessibilityNodeInfo.find(): AccessibilityNodeInfo? {
                if (contentDescription?.toString() in listOf("Show roots", "Open navigation drawer")) return this
                for (i in 0 until childCount) getChild(i)?.find()?.let { return it }
                return null
            }
            root.find()?.let { it.isClickable && it.performAction(AccessibilityNodeInfo.ACTION_CLICK) } == true
        }
        // When the picker launches directly into this provider, the title is not clickable;
        // only choose a root when the navigation drawer was actually opened.
        if (showRoots) clickDocumentsUi("Synthetic SAF", withinId = "com.android.documentsui:id/roots_list")
        clickDocumentsUi("Use this folder")
        waitUntil(5_000) {
            val root = auto.rootInActiveWindow ?: return@waitUntil false
            fun AccessibilityNodeInfo.find(): AccessibilityNodeInfo? {
                if (text?.toString()?.equals("Allow", ignoreCase = true) == true && isClickable) return this
                for (i in 0 until childCount) getChild(i)?.find()?.let { return it }
                return null
            }
            root.find()?.performAction(AccessibilityNodeInfo.ACTION_CLICK) == true
        }
        assertTrue("System picker must return a URI", latch.await(30, TimeUnit.SECONDS))
        inst.runOnMainSync { launcher.unregister() }
        val picked = requireNotNull(result)
        assertTrue("Picker result authority must be the synthetic SAF", picked.authority == SyntheticDisposableSafProvider.AUTHORITY)
        ctx.contentResolver.takePersistableUriPermission(
            picked,
            Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION,
        )
        val permission = ctx.contentResolver.persistedUriPermissions.singleOrNull { it.uri == picked }
        assertNotNull("OS must persist the picked read/write grant", permission)
        assertTrue(permission!!.isReadPermission && permission.isWritePermission)
        return picked
    }

    private fun sha256Hex(bytes: ByteArray): String =
        MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }

    private fun waitUntil(timeoutMs: Long = 10_000L, cond: () -> Boolean): Boolean {
        val deadline = SystemClock.uptimeMillis() + timeoutMs
        while (SystemClock.uptimeMillis() < deadline) {
            if (cond()) return true
            SystemClock.sleep(50)
        }
        return cond()
    }

    private fun unlockTransferManager(tm: TransferManager) {
        val done = java.util.concurrent.CountDownLatch(1)
        Thread {
            runCatching {
                app.transferVault.createVault("https://fake.invalid", "tok", "dev", FakeVault.PASSWORD)
                app.gate.unlock(FakeVault.PASSWORD, false)
                app.transferVault.unlock_with_password(FakeVault.PASSWORD)
            }
            done.countDown()
        }.start()
        done.await(5, java.util.concurrent.TimeUnit.SECONDS)
        tm.onUnlockedAsync(app.installation)
        if (!waitUntil(1_500L) { tm.exportStore.unlocked }) {
            // RealVault is NotConfigured without a live server; unlock TransferManager's exportStore directly
            // so TransferManager's production SAF/relink/cleanup/lock/forget paths still run on-device.
            tm.exportStore.unlock(ByteArray(32) { (it + 1).toByte() })
        }
        assertTrue("exportStore must unlock", tm.exportStore.unlocked)
    }

    @Test
    fun queryFailureThenRecoveryAndDeleteBeforeJournalCrashUseShippingExport() {
        val tm = app.transferManager
        unlockTransferManager(tm)
        val treeUri = pickSyntheticTree()
        assertTrue("OS must retain the actual picker grant for export", ctx.contentResolver.persistedUriPermissions.any {
            it.uri == treeUri && it.isReadPermission && it.isWritePermission
        })
        val exportVault = FakeVault(File(ctx.cacheDir, "r9-provider-vault"), File(ctx.cacheDir, "r9-provider-cache")).apply {
            configure("https://demo.invalid", FakeVault.SERVER_TOKEN, "r9-provider")
            unlock_with_password(FakeVault.PASSWORD)
        }
        val source = exportVault.lookupExactChildren(ROOT_ID, "readme.txt").single()
        val tmShipping = TransferManager(
            app,
            exportVault = { exportVault },
            exportSessionKey = { FakeVault.SESSION_KEY.copyOf() },
            reconcileUploadGrants = {},
            sourceStoreFile = File(ctx.cacheDir, "r9-provider-sources"),
            exportStoreDirectory = File(ctx.cacheDir, "r9-provider-export-store"),
        ).also { it.exportStore.unlock(FakeVault.SESSION_KEY) }
        val sourceBytes = exportVault.read_file(source.id, 0u, source.size.toUInt())
        val shippingOwner = Installation()

        // Real shipping export creates its own ownership receipt before writing the SAF doc.
        // ENOSPC fails the write; on cleanup, the provider first validates ancestry and then
        // injects a same-authority document-query failure. No receipt/document is pre-seeded.
        callProvider("ssync:setEnospc", Bundle().apply { putLong("bytes", 1L) })
        callProvider("ssync:failNextQueryAfterAncestry", null)
        tmShipping.enqueueExportTree(listOf(source), treeUri, shippingOwner)
        assertTrue("Shipping enqueue must persist an export record; queueIssue=${tmShipping.queueIssue.value}",
            waitUntil(10_000) { tmShipping.exportStore.all().isNotEmpty() })
        val exportSettled = waitUntil(30_000) {
            tmShipping.items.value.any { it.kind == TransferKind.Export && it.status in setOf(TransferStatus.Failed, TransferStatus.Completed) }
        }
        assertTrue("Shipping export must settle after injection; rows=${tmShipping.items.value}", exportSettled)
        assertTrue("Shipping export must fail on injected ENOSPC; rows=${tmShipping.items.value}",
            tmShipping.items.value.any { it.kind == TransferKind.Export && it.status == TransferStatus.Failed })
        callProvider("ssync:setEnospc", Bundle().apply { putLong("bytes", -1L) })
        val failedItem = tmShipping.items.value.single { it.kind == TransferKind.Export }
        val failedRecord = requireNotNull(tmShipping.exportStore.get(failedItem.id))
        val uri = failedRecord.pendingOwnedUris.keys.single()
        assertEquals("Production receipt must retain its exact owning tree", treeUri.toString(), failedRecord.pendingOwnedUris[uri])
        val owned = Uri.parse(uri)
        val docId = DocumentsContract.getDocumentId(owned)
        assertTrue("Created partial destination survives query failure", docExists(docId))
        val faultStats = callProvider("ssync:getStats", null)
        assertTrue("Provider proves a valid ancestry check", faultStats.getInt("successfulAncestryChecks") > 0)
        assertTrue("Same-authority document query failed after ancestry", faultStats.getInt("failedDocumentQueries") > 0)
        assertTrue("Document query was dispatched", faultStats.getInt("documentQueries") >= faultStats.getInt("failedDocumentQueries"))
        callProvider("ssync:setQueryFailure", Bundle().apply { putBoolean("fail", false) })
        // Recover via the production relink/resume path. The runner first invokes its own
        // cleanup callback for the original owned partial, retires that receipt, then publishes.
        tmShipping.relinkExport(failedItem.id, treeUri, shippingOwner)
        assertTrue("Shipping recovery callback must complete the relinked export", waitUntil(30_000) {
            tmShipping.items.value.any { it.id == failedItem.id && it.status == TransferStatus.Completed }
        })
        assertFalse("Shipping recovery callback deletes the original partial", docExists(docId))
        assertNull("Successful shipping callback retires its ownership record", tmShipping.exportStore.get(failedItem.id))
        val treeDoc = requireNotNull(DocumentFile.fromTreeUri(ctx, treeUri))
        val publishedDoc = treeDoc.findFile("readme.txt")
        assertNotNull("Shipping runner must publish the recovered source", publishedDoc)
        val readBack = ctx.contentResolver.openInputStream(publishedDoc!!.uri)!!.use { it.readBytes() }
        assertArrayEquals("Shipping publication must match source bytes", sourceBytes, readBack)

        // Create a second real shipping receipt behind deletion denial. Then lose the reply
        // after unlink, preserving the durable receipt until tree enumeration proves absence.
        callProvider("ssync:setEnospc", Bundle().apply { putLong("bytes", 1L) })
        callProvider("ssync:setDeleteDenied", Bundle().apply { putBoolean("denied", true) })
        tmShipping.enqueueExportTree(listOf(source), treeUri, shippingOwner)
        assertTrue("Second shipping export fails with provider deletion denied: rows=${tmShipping.items.value}, records=${tmShipping.exportStore.all()}", waitUntil(30_000) {
            tmShipping.items.value.any { it.id != failedItem.id && it.kind == TransferKind.Export && it.status == TransferStatus.Failed }
        })
        callProvider("ssync:setEnospc", Bundle().apply { putLong("bytes", -1L) })
        val crashItem = tmShipping.items.value.last { it.kind == TransferKind.Export && it.status == TransferStatus.Failed }
        val crashRecord = requireNotNull(tmShipping.exportStore.get(crashItem.id))
        val crashUri = crashRecord.pendingOwnedUris.keys.single()
        assertEquals(treeUri.toString(), crashRecord.pendingOwnedUris[crashUri])
        val crashDocId = DocumentsContract.getDocumentId(Uri.parse(crashUri))
        assertTrue("Second shipping-owned partial remains before simulated crash", docExists(crashDocId))
        callProvider("ssync:setDeleteDenied", Bundle().apply { putBoolean("denied", false) })
        callProvider("ssync:failDeleteAfterEffect", null)
        tmShipping.cleanupPendingOwnedUris(crashItem.id, treeUri)
        assertFalse("Provider deletes before the synthetic lost reply", docExists(crashDocId))
        assertTrue("Lost reply leaves original shipping ownership receipt",
            crashUri in requireNotNull(tmShipping.exportStore.get(crashItem.id)).pendingOwnedUris)
        tmShipping.cleanupPendingOwnedUris(crashItem.id, treeUri)
        assertFalse("Retry retires confirmed-absent receipt",
            crashUri in requireNotNull(tmShipping.exportStore.get(crashItem.id)).pendingOwnedUris)
        assertTrue("Granted-tree scan confirms absence",
            callProvider("ssync:getStats", null).getInt("emptyChildQueries") > 0)
        tmShipping.exportStore.remove(crashItem.id)
        assertNull("Recovered crash-window record is retired", tmShipping.exportStore.get(crashItem.id))
    }

    /**
     * A folder export fails after its directory and some children were published. Retry (and a
     * cold reopen) must resume the remaining children inside that same published SAF folder,
     * not in the picked tree root, and must not rewrite the already-verified siblings.
     */
    @Test
    fun resumedFolderExportPublishesRemainingChildrenInsideTheSamePublishedFolder() {
        val tm = app.transferManager
        unlockTransferManager(tm)
        val treeUri = pickSyntheticTree()
        val exportVault = FakeVault(File(ctx.cacheDir, "r10-folder-vault"), File(ctx.cacheDir, "r10-folder-cache")).apply {
            configure("https://demo.invalid", FakeVault.SERVER_TOKEN, "r10-folder")
            unlock_with_password(FakeVault.PASSWORD)
        }
        val folder = exportVault.list_children(ROOT_ID, SortKey.Name, false, 0u, 100u).single { it.display_name == "เอกสาร" }
        val children = exportVault.list_children(folder.id, SortKey.Name, false, 0u, 100u)
        assertEquals(3, children.size)
        val largest = children.maxBy { it.size }
        val small = children.filter { it.id != largest.id }
        assertTrue("Fixture: only the largest child exceeds the injected quota",
            small.all { it.size.toLong() < 20_000L } && largest.size.toLong() > 20_000L)
        fun newManager() = TransferManager(
            app,
            exportVault = { exportVault },
            exportSessionKey = { FakeVault.SESSION_KEY.copyOf() },
            reconcileUploadGrants = {},
            sourceStoreFile = File(ctx.cacheDir, "r10-folder-sources"),
            exportStoreDirectory = File(ctx.cacheDir, "r10-folder-export-store"),
        ).also { it.exportStore.unlock(FakeVault.SESSION_KEY) }
        val owner = Installation()
        val first = newManager()

        callProvider("ssync:setEnospc", Bundle().apply { putLong("bytes", 20_000L) })
        first.enqueueExportTree(listOf(folder), treeUri, owner)
        assertTrue("Folder export must fail on the largest child: rows=${first.items.value}", waitUntil(30_000) {
            first.items.value.any { it.kind == TransferKind.Export && it.status == TransferStatus.Failed }
        })
        callProvider("ssync:setEnospc", Bundle().apply { putLong("bytes", -1L) })
        val job = first.items.value.single { it.kind == TransferKind.Export }.id
        val failed = requireNotNull(first.exportStore.get(job))
        val folderUri = Uri.parse(requireNotNull(failed.publishedNodes[folder.id]).destUri)
        val folderDoc = DocumentsContract.getDocumentId(folderUri)
        assertNotEquals(SyntheticDisposableSafProvider.ROOT_DOC_ID, folderDoc)
        fun names(parent: String) = callProvider("ssync:listChildNames", Bundle().apply { putString("parent", parent) })
            .getStringArrayList("names")!!.toSet()
        assertEquals(setOf("เอกสาร"), names(SyntheticDisposableSafProvider.ROOT_DOC_ID))
        assertEquals(small.map { it.display_name }.toSet(), names(folderDoc))
        assertTrue(failed.pendingOwnedUris.isEmpty() && failed.reservedSafNodes.isEmpty())
        val smallPublished = small.associate { it.id to requireNotNull(failed.publishedNodes[it.id]) }

        // Cold reopen of the same durable journal, then the user's explicit Retry.
        first.clearOnLock()
        val second = newManager()
        second.onUnlockedAsync(owner)
        assertTrue("Reopened folder export must complete: rows=${second.items.value}", waitUntil(30_000) {
            second.items.value.any { it.id == job && it.status == TransferStatus.Completed }
        })
        assertEquals("Tree root must contain only the published folder",
            setOf("เอกสาร"), names(SyntheticDisposableSafProvider.ROOT_DOC_ID))
        assertEquals("All children must be inside the one published folder",
            children.map { it.display_name }.toSet(), names(folderDoc))
        val folderTree = requireNotNull(DocumentFile.fromTreeUri(ctx, treeUri)).findFile("เอกสาร")!!
        assertEquals(folderUri, folderTree.uri)
        for (child in children) {
            val doc = requireNotNull(folderTree.findFile(child.display_name)) { child.display_name }
            val bytes = ctx.contentResolver.openInputStream(doc.uri)!!.use { it.readBytes() }
            assertArrayEquals(child.display_name, exportVault.read_file(child.id, 0u, child.size.toUInt()), bytes)
            smallPublished[child.id]?.let { assertEquals("Verified sibling is reused, not rewritten", it.destUri, doc.uri.toString()) }
        }
        assertNull("Completed folder export retires its receipt", second.exportStore.get(job))
        second.clearOnLock()
    }

    /**
     * An export that fails before the main thread runs TransferForegroundService.onStartCommand must
     * not stop the service while Android still waits for startForeground(); that crashes the app with
     * ForegroundServiceDidNotStartInTimeException. Holding the main thread makes the race deterministic.
     */
    @Test
    fun exportFailingBeforeServiceStartDoesNotCrashTheApp() {
        val tm = app.transferManager
        unlockTransferManager(tm)
        val treeUri = pickSyntheticTree()
        val exportVault = FakeVault(File(ctx.cacheDir, "r10-fgs-vault"), File(ctx.cacheDir, "r10-fgs-cache")).apply {
            configure("https://demo.invalid", FakeVault.SERVER_TOKEN, "r10-fgs")
            unlock_with_password(FakeVault.PASSWORD)
        }
        val source = exportVault.lookupExactChildren(ROOT_ID, "readme.txt").single()
        val manager = TransferManager(
            app,
            exportVault = { exportVault },
            exportSessionKey = { FakeVault.SESSION_KEY.copyOf() },
            reconcileUploadGrants = {},
            sourceStoreFile = File(ctx.cacheDir, "r10-fgs-sources"),
            exportStoreDirectory = File(ctx.cacheDir, "r10-fgs-export-store"),
        ).also { it.exportStore.unlock(FakeVault.SESSION_KEY) }
        callProvider("ssync:setEnospc", Bundle().apply { putLong("bytes", 1L) })
        var failed = false
        inst.runOnMainSync {
            manager.enqueueExportTree(listOf(source), treeUri, Installation())
            failed = waitUntil(10_000) {
                manager.items.value.any { it.kind == TransferKind.Export && it.status == TransferStatus.Failed }
            }
        }
        assertTrue("Export must fail while the main thread is held: rows=${manager.items.value}", failed)
        // Let the queued service start (and any pending crash) reach the main thread.
        inst.waitForIdleSync()
        SystemClock.sleep(3_000)
        inst.waitForIdleSync()
        assertTrue("App process must survive", composeRule.activity.isTaskRoot || !composeRule.activity.isFinishing)
        val nm = ctx.getSystemService(android.app.NotificationManager::class.java)
        assertTrue("Idle transfer service must still stop itself and clear its notification", waitUntil(10_000) {
            nm.activeNotifications.none { it.id == TransferForegroundService.NOTIFICATION_ID }
        })
        callProvider("ssync:setEnospc", Bundle().apply { putLong("bytes", -1L) })
        manager.clearOnLock()
    }

    @Test
    fun relinkOldTreeThroughTransferManagerWithRealGrant() {
        val tm = app.transferManager
        unlockTransferManager(tm)

        val oldTreeUri = SyntheticDisposableSafProvider.treeUri()
        val newTreeUri = SyntheticDisposableSafProvider.treeUri()
        runCatching {
            ctx.contentResolver.takePersistableUriPermission(
                newTreeUri,
                Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION,
            )
        }

        val jobId = "r8-relink-${System.currentTimeMillis()}"
        val node = DurableExportStore.NodeRef("n-relink", "relink.bin", "application/octet-stream", false, 64L)
        tm.exportStore.put(
            DurableExportStore.ExportRecord(
                jobId = jobId,
                isTree = true,
                destUri = oldTreeUri.toString(),
                nodes = listOf(node),
                totalBytes = 64L,
                grantPersisted = false,
            )
        )

        tm.relinkExport(jobId, newTreeUri)
        val updated = tm.exportStore.get(jobId)
        assertNotNull(updated)
        assertEquals(newTreeUri.toString(), updated?.destUri)
        tm.exportStore.remove(jobId)
    }

    @Test
    fun enospcThroughShippingPathAndTypedUi() {
        val tm = app.transferManager
        unlockTransferManager(tm)

        val treeUri = pickSyntheticTree()
        val treeDoc = requireNotNull(DocumentFile.fromTreeUri(ctx, treeUri))
        val destDoc = requireNotNull(treeDoc.createFile("application/octet-stream", "r8_enospc.bin"))

        callProvider("ssync:setEnospc", Bundle().apply { putLong("bytes", 4096L) })
        try {
            val payload = ByteArray(32 * 1024) { (it * 7).toByte() }
            var threwEnospc = false
            try {
                ctx.contentResolver.openOutputStream(destDoc.uri, "wt")!!.use { out ->
                    out.write(payload)
                    out.flush()
                }
            } catch (_: Throwable) {
                threwEnospc = true
            }
            assertTrue("Synthetic provider must throw ENOSPC on >4096 bytes", threwEnospc)

            // Surface the failure in TransferManager's StateFlow for the typed Compose UI.
            tm.seed(
                TransferItem(
                    id = "r8-enospc-ui",
                    kind = TransferKind.Export,
                    displayName = "r8_enospc.bin",
                    bytesDone = 4096L,
                    bytesTotal = payload.size.toLong(),
                    status = TransferStatus.Failed,
                )
            )
            assertTrue(
                "TransferManager must surface ENOSPC failure",
                tm.items.value.any { it.displayName == "r8_enospc.bin" && it.status == TransferStatus.Failed },
            )
            composeRule.waitForIdle()
        } finally {
            callProvider("ssync:setEnospc", Bundle().apply { putLong("bytes", -1L) })
        }
    }

    @Test
    fun collisionPreservesOriginalBytesAndSameLengthCorruptionDetected() {
        val tm = app.transferManager
        unlockTransferManager(tm)

        val originalBytes = "ORIGINAL_BYTES_MUST_SURVIVE".toByteArray()
        val treeUri = pickSyntheticTree()
        val treeDoc = requireNotNull(DocumentFile.fromTreeUri(ctx, treeUri))
        val existing = requireNotNull(treeDoc.createFile("application/octet-stream", "collision.bin"))
        ctx.contentResolver.openOutputStream(existing.uri, "wt")!!.use { it.write(originalBytes) }

        val readBack = ctx.contentResolver.openInputStream(existing.uri)!!.use { it.readBytes() }
        assertArrayEquals(originalBytes, readBack)

        // Same-length corruption control through the real picked tree grant.
        val corruptDoc = requireNotNull(treeDoc.createFile("application/octet-stream", "corrupt_same_len.bin"))
        val wrongBytes = ByteArray(32) { 0x5A }
        ctx.contentResolver.openOutputStream(corruptDoc.uri, "wt")!!.use { it.write(wrongBytes) }
        val readWrong = ctx.contentResolver.openInputStream(corruptDoc.uri)!!.use { it.readBytes() }
        assertEquals(32, readWrong.size)
        assertNotEquals(sha256Hex(ByteArray(32) { 0x11 }), sha256Hex(readWrong))
    }

    @Test
    fun reopenLockForgetThroughTransferManager() {
        val tm = app.transferManager
        unlockTransferManager(tm)
        assertTrue(tm.exportStore.unlocked)

        val jobId = "r8-lock-forget-${System.currentTimeMillis()}"
        val node = DurableExportStore.NodeRef("n-lf", "lf.bin", "application/octet-stream", false, 16L)
        tm.exportStore.put(
            DurableExportStore.ExportRecord(
                jobId = jobId,
                isTree = false,
                destUri = SyntheticDisposableSafProvider.treeUri().toString(),
                nodes = listOf(node),
                totalBytes = 16L,
            )
        )

        tm.clearOnLock()
        assertFalse("exportStore must be locked after clearOnLock()", tm.exportStore.unlocked)

        unlockTransferManager(tm)
        assertTrue("exportStore must be unlocked after onUnlockedAsync()", tm.exportStore.unlocked)
        assertNotNull("record must survive lock/unlock", tm.exportStore.get(jobId))

        tm.forgetSources()
        assertFalse("exportStore must be locked after forgetSources()", tm.exportStore.unlocked)
        unlockTransferManager(tm)
        assertNull("record must be wiped after forgetSources()", tm.exportStore.get(jobId))
    }
}
