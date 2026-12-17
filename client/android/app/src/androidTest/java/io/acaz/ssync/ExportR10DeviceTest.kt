package io.acaz.ssync

import android.net.Uri
import android.os.Bundle
import android.os.Process
import android.os.SystemClock
import android.provider.DocumentsContract
import android.view.accessibility.AccessibilityNodeInfo
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTextInput
import androidx.test.platform.app.InstrumentationRegistry
import java.nio.charset.StandardCharsets.US_ASCII
import java.security.MessageDigest
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test

/** Each invocation is a fresh process against the same disposable installation and provider disk. */
class ExportR10DeviceTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()
    private val inst get() = InstrumentationRegistry.getInstrumentation()
    private val args get() = InstrumentationRegistry.getArguments()
    private val app get() = inst.targetContext.applicationContext as VaultApp
    private val tm get() = app.transferManager
    private val resolver get() = app.contentResolver
    private val treeA get() = R10Disk.tree("a")
    private val treeB get() = R10Disk.tree("b")

    private fun control(method: String, arg: String? = null): Bundle = requireNotNull(
        resolver.call(Uri.parse("content://${R10Disk.CONTROL}"), method, arg, null),
    )
    private fun events() = control("events").getString("events")!!.lineSequence().filter { it.isNotEmpty() }.toList()
    private fun ids(root: String): Set<String> = control("inventory", root).getStringArrayList("ids")!!.toSet()
    private fun granted(uri: Uri) = resolver.persistedUriPermissions.any { it.uri == uri && it.isReadPermission && it.isWritePermission }
    private fun until(description: String, timeout: Long = 60_000, ready: () -> Boolean) {
        val deadline = SystemClock.elapsedRealtime() + timeout
        while (SystemClock.elapsedRealtime() < deadline) {
            if (ready()) return
            SystemClock.sleep(50)
        }
        error("Timeout: $description; rows=${tm.items.value}")
    }

    private fun clickSystem(label: String) = until("DocumentsUI: $label", 15_000) {
        val root = inst.uiAutomation.rootInActiveWindow ?: return@until false
        if (!root.packageName.toString().endsWith("documentsui")) return@until false
        fun find(node: AccessibilityNodeInfo): Boolean {
            if (node.text?.toString().equals(label, ignoreCase = true) ||
                node.contentDescription?.toString().equals(label, ignoreCase = true)) {
                var target: AccessibilityNodeInfo? = node
                while (target != null) {
                    if (target.isClickable && target.isVisibleToUser && target.performAction(AccessibilityNodeInfo.ACTION_CLICK)) return true
                    target = target.parent
                }
            }
            return (0 until node.childCount).any { node.getChild(it)?.let(::find) == true }
        }
        find(root)
    }

    private fun chooseTree(root: String) {
        clickSystem("Show roots")
        clickSystem(R10Disk.roots.getValue(root))
        clickSystem("Use this folder")
        clickSystem("Allow")
    }

    private fun pick(root: String): Uri {
        val returned = CountDownLatch(1)
        var result: Uri? = null
        lateinit var launcher: ActivityResultLauncher<Uri?>
        inst.runOnMainSync {
            launcher = ui.activity.activityResultRegistry.register("r10-pick-$root", ActivityResultContracts.OpenDocumentTree()) {
                result = it
                returned.countDown()
            }
            launcher.launch(null)
        }
        try {
            chooseTree(root)
            assertTrue("Picker did not return", returned.await(15, TimeUnit.SECONDS))
            val uri = requireNotNull(result)
            assertEquals(R10Disk.tree(root), uri)
            resolver.takePersistableUriPermission(uri, R10Disk.RW)
            assertTrue("Missing real persisted read/write grant", granted(uri))
            return uri
        } finally { inst.runOnMainSync { launcher.unregister() } }
    }

    private fun click(label: Int) {
        val text = app.getString(label)
        ui.waitUntil(30_000) { ui.onAllNodesWithText(text).fetchSemanticsNodes().isNotEmpty() }
        ui.onNodeWithText(text).performClick()
    }
    /** Types into the pending-Forget secret field, as a user would; the screen clears it on dispatch. */
    private fun typePassword() {
        val label = app.getString(R.string.unlock_password)
        ui.waitUntil(30_000) { ui.onAllNodesWithText(label).fetchSemanticsNodes().isNotEmpty() }
        ui.onNodeWithText(label).performTextInput(args.getString("password")!!)
    }
    private fun transfers() { click(R.string.menu); click(R.string.transfers_title) }
    private fun unlock() {
        if (app.gate.resolve() != VaultState.Unlocked) app.gate.unlock(args.getString("password")!!, false)
        assertEquals(VaultState.Unlocked, app.gate.resolve())
        until("native session opened export store") { tm.exportStore.unlocked }
    }

    private fun source(name: String) = object : UploadByteSource {
        val marker = "R10_CLEAR_PAYLOAD_${name.removeSuffix(".bin")}_f571690".toByteArray(US_ASCII)
        val length = if (name == LARGE) 12 * 1024 * 1024 else 32 * 1024
        override fun len() = length.toULong()
        override fun read(offset: ULong, len: UInt) = ByteArray(len.toInt()) { i ->
            marker[((offset + i.toULong()) % marker.size.toULong()).toInt()]
        }
    }
    private fun node(name: String) = app.vault.lookupExactChildren(ROOT_ID, name).single()
    private fun sha(name: String): ByteArray {
        val source = source(name)
        val digest = MessageDigest.getInstance("SHA-256")
        var offset = 0uL
        while (offset < source.len()) {
            val bytes = source.read(offset, minOf(65536uL, source.len() - offset).toUInt())
            digest.update(bytes)
            offset += bytes.size.toULong()
        }
        return digest.digest()
    }
    private fun uri(id: String) = DocumentsContract.buildDocumentUriUsingTree(R10Disk.tree(id.substringBefore('/')), id)
    private fun docId(uri: String) = DocumentsContract.getDocumentId(Uri.parse(uri))
    private fun readback(id: String): Pair<Long, ByteArray> = control("digest", id).let {
        it.getLong("size") to requireNotNull(it.getByteArray("sha"))
    }
    private fun validate(id: String, name: String) {
        val (size, hash) = readback(id)
        assertEquals(source(name).len().toLong(), size)
        assertArrayEquals("Readback for $id", sha(name), hash)
    }

    private fun enqueue(tree: Uri, vararg names: String): String {
        val old = tm.items.value.map { it.id }.toSet()
        tm.enqueueExportTree(names.map(::node), tree)
        until("new export entry") { tm.items.value.any { it.id !in old } }
        return tm.items.value.single { it.id !in old }.id
    }
    private fun failed(id: String, issue: Int = R.string.err_no_space) {
        until("failed export") { tm.items.value.any { it.id == id && it.terminal } }
        val row = tm.items.value.single { it.id == id }
        assertEquals(TransferStatus.Failed, row.status)
        assertEquals(issue, row.issue)
    }
    private fun complete(id: String, cleanupOnly: Boolean = false) = until("completed export $id") {
        tm.items.value.any { it.id == id && it.status == TransferStatus.Completed } &&
            if (cleanupOnly) tm.exportStore.get(id)?.cleanupOnly == true else tm.exportStore.get(id) == null
    }

    // Authenticate copies with the real native session key; never open or modify the shipping store here.
    private fun authenticated(job: String): DurableExportStore.ExportRecord {
        val from = app.noBackupFilesDir.resolve("export-staging")
        val copy = java.nio.file.Files.createTempDirectory(app.cacheDir.toPath(), "r10-auth-").toFile()
        val key = app.vault.export_session_key()
        val oracle = DurableExportStore(copy)
        try {
            check(from.copyRecursively(copy, overwrite = true))
            oracle.unlock(key)
            return requireNotNull(oracle.get(job)).also { assertEquals(tm.exportStore.get(job), it) }
        } finally {
            key.fill(0)
            oracle.lock()
            check(copy.deleteRecursively())
        }
    }

    private fun checkpoint(name: String, record: DurableExportStore.ExportRecord? = null, expectKill: Boolean = false) {
        inst.sendStatus(2, Bundle().apply {
            putString("r10Phase", name)
            putString("r10Pid", Process.myPid().toString())
            putString("r10VaultState", app.gate.resolve().toString())
            if (record != null) {
                putString("r10Job", record.jobId)
                putString("r10Tree", record.destUri)
                putString("r10Pending", record.pendingOwnedUris.toString())
                putString("r10Reserved", record.reservedSafNodes.toString().replace('\u0000', '@'))
                putString("r10Published", record.publishedNodes.values.map { it.destUri }.toString())
            }
        })
        until("host checkpoint acknowledgement $name", 120_000) { control("acked", name).getBoolean("acked") }
        check(!expectKill) { "Host acknowledged instead of killing the owned export process" }
    }

    @Test fun provision() {
        assertEquals(VaultState.NotConfigured, app.gate.resolve())
        val password = args.getString("password")!!
        app.vault.createVault(args.getString("url")!!, args.getString("token")!!, "r10-synthetic-device", password)
        unlock()
        for (name in listOf(FIRST, LARGE)) {
            val source = source(name)
            val created = app.vault.uploadStream(ROOT_ID, name, source.len(), 0L, source = source, mime = "application/octet-stream")
            assertEquals(created.node.id, node(name).id)
            inst.sendStatus(2, Bundle().apply { putString("r10Node", created.node.id) })
        }
        checkpoint("provisioned")
    }

    @Test fun failAndRevoke() {
        unlock()
        val old = pick("a")
        assertTrue(ids("a").isEmpty() && ids("b").isEmpty())
        control("deny", "a")
        control("space", LARGE)
        val eventStart = events().size
        val job = enqueue(old, FIRST, LARGE)
        failed(job)
        transfers()
        ui.onNodeWithText(app.getString(R.string.err_no_space)).assertIsDisplayed()
        val record = authenticated(job)
        val partial = docId(record.pendingOwnedUris.keys.single())
        val published = docId(record.publishedNodes.getValue(node(FIRST).id).destUri)
        assertEquals(mapOf(uri(partial).toString() to old.toString()), record.pendingOwnedUris)
        assertEquals(setOf(partial, published), ids("a"))
        assertTrue(events().drop(eventStart).any { it.startsWith("enospc $partial ") })
        assertTrue(events().drop(eventStart).contains("deny $partial"))
        validate(published, FIRST)
        checkpoint("space-denied", record)

        control("revoke", "a")
        until("original persisted grant revoked") { !granted(old) }
        checkpoint("revoked", authenticated(job))
    }

    @Test fun relinkRestore() {
        unlock()
        val job = args.getString("job")!!
        val old = treeA
        val record = authenticated(job)
        val partial = docId(record.pendingOwnedUris.keys.single())
        val published = docId(record.publishedNodes.getValue(node(FIRST).id).destUri)
        assertFalse(granted(old))
        assertThrows(SecurityException::class.java) { resolver.openInputStream(uri(published))?.close() }
        val eventStart = events().size
        control("space")
        until("shipping relink row after reopen") { tm.items.value.singleOrNull { it.id == job }?.relink == true }
        transfers()
        click(R.string.transfer_relink)
        chooseTree("b")
        complete(job, cleanupOnly = true)
        assertTrue(granted(treeB))
        assertFalse(granted(old))
        val relinked = authenticated(job)
        assertEquals(treeB.toString(), relinked.destUri)
        assertEquals(record.pendingOwnedUris, relinked.pendingOwnedUris)
        assertEquals(setOf(partial, published), ids("a"))
        assertFalse(events().drop(eventStart).contains("delete $partial"))
        for (name in listOf(FIRST, LARGE)) {
            validate(docId(relinked.publishedNodes.getValue(node(name).id).destUri), name)
        }
        checkpoint("replacement", relinked)

        assertEquals(old, pick("a"))
        val restoreStart = events().size
        tm.cleanupPendingOwnedUris(job, old)
        assertTrue(events().drop(restoreStart).contains("deny $partial"))
        assertEquals(relinked.pendingOwnedUris, authenticated(job).pendingOwnedUris)
        control("deny")
        tm.cleanupPendingOwnedUris(job, old)
        assertTrue(events().drop(restoreStart).contains("delete $partial"))
        until("cleanup-only receipt retired") { tm.exportStore.get(job) == null }
        assertEquals(setOf(published), ids("a"))
        validate(published, FIRST)
        assertEquals(relinked.publishedNodes.values.map { docId(it.destUri) }.toSet(), ids("b"))
        checkpoint("grant-restored")
    }

    private fun repair(damage: String) {
        unlock()
        val tree = pick("a")
        val before = ids("a")
        control("space", nextLargeLabel(tree))
        val job = enqueue(tree, FIRST, LARGE)
        failed(job)
        val record = authenticated(job)
        assertTrue(record.pendingOwnedUris.isEmpty())
        val damaged = docId(record.publishedNodes.getValue(node(FIRST).id).destUri)
        assertFalse(damaged in before)
        validate(damaged, FIRST)
        val original = readback(damaged)
        control(damage, damaged)
        if (damage == "corrupt") {
            val after = readback(damaged)
            assertEquals(original.first, after.first)
            assertFalse(original.second.contentEquals(after.second))
        } else assertFalse(damaged in ids("a"))
        checkpoint("$damage-before-retry", record)
        control("space")
        val start = events().size
        tm.retryItem(job, app.installation)
        complete(job)
        val created = events().drop(start).filter { it.startsWith("create ") }
        assertEquals(2, created.size)
        val replacement = created.first().split(' ', limit = 3)
        assertNotEquals(damaged, replacement[1])
        if (damage == "corrupt") {
            assertTrue(Regex("r10-first \\([0-9]+\\)\\.bin").matches(replacement[2]))
            assertTrue(damaged in ids("a"))
            assertFalse(original.second.contentEquals(readback(damaged).second))
        }
        assertTrue(ids("a").containsAll(before))
        validate(replacement[1], FIRST)
        validate(created.last().split(' ', limit = 3)[1], LARGE)
        checkpoint("$damage-repaired")
    }

    @Test fun repairCorruption() = repair("corrupt")
    @Test fun repairMissing() = repair("remove")

    private fun nextLargeLabel(tree: Uri): String {
        // Faults target the next real publication, including its collision suffix.
        val existing = DocumentsContract.buildChildDocumentsUriUsingTree(tree, DocumentsContract.getTreeDocumentId(tree))
        val labels = mutableSetOf<String>()
        requireNotNull(resolver.query(existing, arrayOf(DocumentsContract.Document.COLUMN_DISPLAY_NAME), null, null, null)).use { c ->
            while (c.moveToNext()) labels.add(c.getString(0))
        }
        return (0..labels.size).map { if (it == 0) LARGE else "r10-large ($it).bin" }.first { it !in labels }
    }

    @Test fun killWhileStreaming() {
        unlock()
        val tree = pick("b")
        val start = events().size
        control("park", nextLargeLabel(tree))
        val job = enqueue(tree, FIRST, LARGE)
        until("provider parked after real write") { events().drop(start).any { it.startsWith("park ") } }
        val parked = events().drop(start).single { it.startsWith("park ") }.split(' ')
        assertTrue(parked[2].toLong() in 1 until source(LARGE).len().toLong())
        val record = authenticated(job)
        assertEquals(setOf(node(FIRST).id), record.publishedNodes.keys)
        assertEquals(mapOf(uri(parked[1]).toString() to tree.toString()), record.pendingOwnedUris)
        validate(docId(record.publishedNodes.values.single().destUri), FIRST)
        assertEquals(parked[2].toLong(), readback(parked[1]).first)
        checkpoint("kill-live", record, expectKill = true)
    }

    @Test fun recoverKilledExport() {
        val start = events().size
        val parked = events().last { it.startsWith("park ") }.split(' ')
        val partial = parked[1]
        val previous = ids("b")
        assertTrue(partial in previous)
        control("park")
        unlock()
        val job = args.getString("job")!!
        complete(job)
        val delta = events().drop(start)
        assertTrue(delta.contains("delete $partial"))
        val created = delta.filter { it.startsWith("create ") }.single().split(' ', limit = 3)[1]
        assertEquals(previous - partial + created, ids("b"))
        validate(created, LARGE)
        val first = events().take(start).last { it.startsWith("create b/") && it.contains("r10-first") }.split(' ', limit = 3)[1]
        validate(first, FIRST)
        checkpoint("kill-recovered")
    }

    private fun inventory(root: String) = ids(root).associateWith(::readback)

    private fun assertPreserved(before: Map<String, Pair<Long, ByteArray>>) {
        for ((id, expected) in before) {
            val (size, hash) = readback(id)
            assertEquals("Size of $id", expected.first, size)
            assertArrayEquals("Digest of $id", expected.second, hash)
        }
    }

    private fun seedCollision(tree: Uri) {
        val root = DocumentsContract.getTreeDocumentId(tree)
        if (nextLargeLabel(tree) != LARGE) return
        val dest = requireNotNull(DocumentsContract.createDocument(resolver, uri(root), "application/octet-stream", LARGE))
        requireNotNull(resolver.openOutputStream(dest, "wt")).use { it.write("unrelated R10 collision".toByteArray(US_ASCII)) }
    }

    private fun parkedId(fault: String): String = events().last { it.startsWith("$fault ") }.split(' ')[1]
    private fun creates(delta: List<String>) = delta.filter { it.startsWith("create ") }.map { it.split(' ', limit = 3)[1] }
    private fun assertNotMutated(protected: Set<String>, delta: List<String>) {
        assertTrue("Unexpected document mutation: $delta", protected.none { "write $it" in delta || "delete $it" in delta })
    }

    @Test fun killBeforeUriReceipt() {
        unlock()
        val tree = pick("b")
        seedCollision(tree)
        val before = inventory("b")
        control("park-create", nextLargeLabel(tree))
        val job = enqueue(tree, LARGE)
        until("provider created file but has not returned its URI") { events().any { it.startsWith("park-create ") } }
        val unclaimed = parkedId("park-create")
        assertEquals(before.keys + unclaimed, ids("b"))
        assertPreserved(before)
        assertEquals(0L, readback(unclaimed).first)
        val record = authenticated(job)
        assertEquals(mapOf(node(LARGE).id to tree.toString()), record.reservedSafNodes)
        assertTrue(record.pendingOwnedUris.isEmpty() && record.publishedNodes.isEmpty())
        checkpoint("kill-create", record, expectKill = true)
    }

    @Test fun retryUnknownCreationTwice() {
        val before = inventory("b")
        val start = events().size
        val job = args.getString("job")!!
        unlock()
        failed(job, R.string.err_io)
        val record = authenticated(job)
        assertEquals(mapOf(node(LARGE).id to treeB.toString()), record.reservedSafNodes)
        assertTrue(record.pendingOwnedUris.isEmpty() && record.publishedNodes.isEmpty())
        assertTrue(granted(treeB))
        transfers()
        // With no returned URI, a matching label is not ownership. Both retries must fail closed.
        repeat(2) { attempt ->
            click(R.string.retry)
            failed(job, R.string.err_io)
            assertFalse(tm.items.value.single { it.id == job }.relink)
            assertEquals(record, authenticated(job))
            assertEquals(before.keys, ids("b"))
            assertPreserved(before)
            val delta = events().drop(start)
            assertTrue(creates(delta).isEmpty())
            assertNotMutated(before.keys, delta)
            checkpoint(if (attempt == 0) "create-retry-one" else "create-retry-two", record)
        }
    }

    private fun sealedReceiptDigest(): ByteArray {
        val dir = app.noBackupFilesDir.resolve("export-staging")
        val digest = MessageDigest.getInstance("SHA-256")
        for (file in dir.listFiles().orEmpty().sortedBy { it.name }) {
            digest.update(file.name.toByteArray(US_ASCII)); digest.update(file.readBytes())
        }
        return digest.digest()
    }

    /** Confirmed Forget over the cut: refused, and every offered escape replays the same refusal.
     * The folder grant is revoked first, and the folder is asked nothing about the unproven name. */
    @Test fun forgetStuckOnUnresolvedCreation() {
        val job = args.getString("job")!!
        val unclaimed = parkedId("park-create")
        val before = inventory("b")
        assertEquals(before.keys, ids("b"))
        control("revoke", "b")
        until("export folder grant revoked") { !granted(treeB) }
        unlock()
        failed(job, R.string.err_io)
        val record = authenticated(job)
        assertEquals(mapOf(node(LARGE).id to treeB.toString()), record.reservedSafNodes)
        assertTrue(record.pendingOwnedUris.isEmpty() && record.publishedNodes.isEmpty())
        val sealed = sealedReceiptDigest()
        val start = events().size

        click(R.string.menu); click(R.string.menu_lock)
        ui.waitUntil(30_000) { ui.onAllNodesWithText(app.getString(R.string.unlock_title)).fetchSemanticsNodes().isNotEmpty() }
        click(R.string.reset_title)
        // A notice that changed since the dialog listed it withdraws that confirmation; confirm it again.
        var confirmations = 0
        ui.waitUntil(90_000) {
            if (ui.onAllNodesWithText(app.getString(R.string.forget_pending_title)).fetchSemanticsNodes().isNotEmpty()) return@waitUntil true
            if (ui.onAllNodesWithText(app.getString(R.string.reset_message)).fetchSemanticsNodes().isNotEmpty()) {
                ui.onNodeWithText(app.getString(R.string.ok)).performClick(); confirmations++
            }
            false
        }
        check(confirmations in 1..6) { "confirmations=$confirmations" }
        // The explicit Lock erased the wrapped key: the confirmed Forget cannot even read its receipts
        // until the user authenticates, so nothing is named yet.
        ui.waitUntil(30_000) { app.gate.retryForget.value }
        assertTrue(app.gate.error.value is SsyncError.Locked)
        assertNull(app.transferManager.unresolvedForForget.value)
        typePassword(); click(R.string.retry)
        ui.waitUntil(30_000) { app.gate.retryForget.value &&
            ui.onAllNodesWithText(app.getString(R.string.forget_unresolved_help)).fetchSemanticsNodes().isNotEmpty() }
        // The confirmation names the creation; it is not resolved, deleted or admitted.
        ui.onNodeWithText(LARGE).assertIsDisplayed()
        assertEquals(VaultState.Locked, app.gate.resolve())
        assertTrue(app.gate.error.value!!.isUnresolvedExport())
        // The vault stays locked for a pending Forget, so the record is compared sealed, byte for byte.
        assertArrayEquals("authenticated retry rewrote the sealed receipt", sealed, sealedReceiptDigest())
        fun refused(action: () -> Unit) {
            action()
            assertTrue("Forget must stay pending", app.gate.retryForget.value)
            assertEquals(VaultState.Locked, app.gate.resolve())
            assertArrayEquals("refused escape rewrote the sealed receipt", sealed, sealedReceiptDigest())
            val delta = events().drop(start)
            assertNotMutated(before.keys, delta)
            assertTrue("Folder was asked about $unclaimed: $delta", delta.none { it.contains(unclaimed) })
        }
        val password = args.getString("password")!!
        refused { app.gate.retryApproved(app.gate.epoch.value) }
        refused { app.gate.unlockForForget(app.gate.epoch.value, password, false) }
        refused { app.gate.regrantForForget(app.gate.epoch.value, password, false) { it().fill(0) } }
        refused { app.gate.retryAbandoningUnresolved(app.gate.epoch.value - 1) }
        refused {
            // No wrapped key survives the explicit Lock: the export half cannot open the receipts,
            // refuses, and keeps offering the names learned by the authenticated attempt.
            assertThrows(SsyncError.Locked::class.java) {
                app.transferManager.cleanupPendingExportsForForget { app.gate.forgetSessionKey() }
            }
            assertFalse(tm.exportStore.unlocked)
            assertEquals(listOf(LARGE), app.transferManager.unresolvedForForget.value!!.map { it.name })
        }
        assertEquals(before.keys, ids("b"))
        assertPreserved(before)
        assertTrue(resolver.persistedUriPermissions.isEmpty())
        checkpoint("forget-stuck")
    }

    /** A new process replays the refusal, then the naming confirmation is the only way through.
     * Cancel leaves everything; OK completes Forget locally and the folder is asked nothing. */
    @Test fun abandonUnresolvedCreationForForget() {
        val unclaimed = parkedId("park-create")
        val before = inventory("b")
        val start = events().size
        // The cold replay of the confirmed Forget cannot open the receipts without a key: it refuses.
        if (!app.gate.retryForget.value) assertThrows(SsyncError.Locked::class.java) { app.gate.resolve() }
        assertTrue(app.gate.retryForget.value)
        assertEquals(VaultState.Locked, app.gate.resolve())
        assertFalse(granted(treeB))
        val sealed = sealedReceiptDigest()
        val abandon = app.getString(R.string.forget_abandon)
        // A new process has no wrapped key and no names: only authenticating learns them.
        assertTrue(app.gate.error.value is SsyncError.Locked)
        assertNull(app.transferManager.unresolvedForForget.value)
        typePassword(); click(R.string.retry)
        ui.waitUntil(60_000) { ui.onAllNodesWithText(app.getString(R.string.forget_unresolved_help)).fetchSemanticsNodes().isNotEmpty() }
        ui.onNodeWithText(LARGE).assertIsDisplayed()
        assertTrue(app.gate.retryForget.value)
        assertArrayEquals(sealed, sealedReceiptDigest())
        fun confirmation() {
            // The naming text is long; the button sits below the fold of the scrolling screen.
            ui.onNodeWithText(abandon).performScrollTo().performClick()
            ui.waitUntil(30_000) { ui.onAllNodesWithText(app.getString(R.string.forget_abandon_title)).fetchSemanticsNodes().isNotEmpty() }
            ui.onNodeWithText(app.getString(R.string.forget_abandon_message)).assertIsDisplayed()
            assertEquals("the confirmation names the creation", 2, ui.onAllNodesWithText(LARGE).fetchSemanticsNodes().size)
        }
        confirmation()
        click(R.string.cancel)
        ui.waitUntil(30_000) { ui.onAllNodesWithText(app.getString(R.string.forget_abandon_title)).fetchSemanticsNodes().isEmpty() }
        assertTrue(app.gate.retryForget.value)
        assertArrayEquals(sealed, sealedReceiptDigest())
        assertTrue(abandon.isNotEmpty())
        // The confirmation authenticates itself: the secret is not kept between attempts.
        ui.onNodeWithText(app.getString(R.string.unlock_password)).performScrollTo()
        typePassword()
        confirmation()
        click(R.string.ok)
        ui.waitUntil(60_000) { app.gate.state.value == VaultState.NotConfigured }
        assertFalse(app.gate.retryForget.value)
        assertEquals(VaultState.NotConfigured, app.gate.resolve())
        assertFalse(app.forgetJournal.pending())
        assertFalse(tm.exportStore.unlocked)
        assertFalse(app.noBackupFilesDir.resolve("export-staging").exists())
        assertTrue(tm.items.value.isEmpty())
        assertTrue(resolver.persistedUriPermissions.isEmpty())
        assertEquals(before.keys, ids("b"))
        assertPreserved(before)
        val delta = events().drop(start)
        assertTrue("Folder was asked about $unclaimed: $delta", delta.none { it.contains(unclaimed) })
        assertNotMutated(before.keys, delta)
        assertTrue(creates(delta).isEmpty())
        assertEquals(0L, readback(unclaimed).first)
        checkpoint("forget-abandoned")
    }

    /** The abandonment outlives the process: nothing replays, nothing is pending, the folder is as it was. */
    @Test fun restartAfterAbandonedForget() {
        val before = inventory("b")
        val start = events().size
        assertEquals(VaultState.NotConfigured, app.gate.resolve())
        assertFalse(app.gate.retryForget.value)
        assertFalse(app.forgetJournal.pending())
        assertFalse(tm.exportStore.unlocked)
        assertFalse(app.noBackupFilesDir.resolve("export-staging").exists())
        assertTrue(tm.items.value.isEmpty())
        assertTrue(resolver.persistedUriPermissions.isEmpty())
        assertEquals(before.keys, ids("b"))
        assertPreserved(before)
        assertTrue(events().drop(start).none { it.contains(parkedId("park-create")) })
        assertNotMutated(before.keys, events().drop(start))
        assertTrue(creates(events().drop(start)).isEmpty())
        checkpoint("forget-restarted")
    }

    private fun killReadback(phase: String) {
        unlock()
        seedCollision(pick("a"))
        val tree = pick("b")
        seedCollision(tree)
        val before = inventory("b")
        val start = events().size
        control("park-readback", nextLargeLabel(tree))
        val job = enqueue(tree, FIRST, LARGE)
        until("provider sent readback bytes without EOF") { events().drop(start).any { it.startsWith("park-readback ") } }
        val pending = parkedId("park-readback")
        val record = authenticated(job)
        assertEquals(mapOf(uri(pending).toString() to tree.toString()), record.pendingOwnedUris)
        assertEquals(mapOf(node(LARGE).id to "\u0000${uri(pending)}"), record.reservedSafNodes)
        val published = docId(record.publishedNodes.getValue(node(FIRST).id).destUri)
        assertEquals(1, record.publishedNodes.size)
        assertEquals(listOf(published, pending), creates(events().drop(start)))
        assertTrue(events().drop(start).contains("park-readback $pending ${source(LARGE).len()}"))
        validate(published, FIRST)
        validate(pending, LARGE)
        assertEquals(before.keys + published + pending, ids("b"))
        assertPreserved(before)
        // Let the real readback finish while holding the journal monitor, so the worker
        // reaches publication but cannot commit its receipt before the host kills it.
        synchronized(tm.exportStore) {
            control("park-readback")
            until("verified worker blocked at the publication receipt", 15_000) {
                Thread.getAllStackTraces().any { (thread, stack) ->
                    thread.state == Thread.State.BLOCKED &&
                        stack.any { it.className == TransferManager::class.java.name && it.methodName == "exportFile" } &&
                        stack.any { it.className == DurableExportStore::class.java.name && it.methodName == "getUnlocked" }
                }
            }
            checkpoint(phase, authenticated(job).also { assertEquals(record, it) }, expectKill = true)
        }
    }

    @Test fun killBeforePublicationReceipt() = killReadback("kill-readback")

    @Test fun retryUnpublishedReadbackTwice() {
        val job = args.getString("job")!!
        val pending = parkedId("park-readback")
        val before = inventory("b") - pending
        val start = events().size
        // Startup and the first explicit retry hit a real write failure. The second must complete.
        // Recovery deletes the pending document before allocating, so its label becomes available again.
        val label = events().single { it.startsWith("create $pending ") }.split(' ', limit = 3)[2]
        control("space", label)
        unlock()
        failed(job)
        assertTrue(events().drop(start).contains("delete $pending"))
        val record = authenticated(job)
        val first = docId(record.publishedNodes.getValue(node(FIRST).id).destUri)
        assertTrue(record.pendingOwnedUris.isEmpty() && record.reservedSafNodes.isEmpty())
        transfers()
        val retryStart = events().size
        click(R.string.retry)
        failed(job)
        val failedRetry = events().drop(retryStart)
        val attempt = creates(failedRetry).single()
        assertTrue(failedRetry.contains("delete $attempt"))
        assertEquals(record, authenticated(job))
        assertEquals(before.keys, ids("b"))
        assertPreserved(before)
        checkpoint("readback-retry-one", record)

        control("space")
        click(R.string.retry)
        complete(job)
        val delta = events().drop(start)
        val final = creates(delta).last()
        assertEquals(3, creates(delta).size)
        assertEquals(3, delta.count { it == "read $first" })
        assertNotMutated(before.keys, delta)
        assertEquals(before.keys + final, ids("b"))
        assertPreserved(before)
        validate(final, LARGE)
        checkpoint("readback-retry-two")
    }

    @Test fun killBeforePublicationReceiptThenRevoke() = killReadback("kill-readback-revoke")

    @Test fun relinkUnpublishedReadback() {
        val job = args.getString("job")!!
        val old = inventory("b")
        val replacement = inventory("a")
        val pending = parkedId("park-readback")
        assertFalse(granted(treeB))
        assertThrows(SecurityException::class.java) { resolver.openInputStream(uri(pending))?.close() }
        val start = events().size
        unlock()
        failed(job, R.string.err_io)
        assertTrue(tm.items.value.single { it.id == job }.relink)
        val record = authenticated(job)
        assertEquals(mapOf(uri(pending).toString() to treeB.toString()), record.pendingOwnedUris)
        assertEquals(old.keys, ids("b"))
        assertEquals(replacement.keys, ids("a"))
        assertTrue(creates(events().drop(start)).isEmpty())
        assertNotMutated(old.keys + replacement.keys, events().drop(start))
        transfers()
        ui.onNodeWithText(app.getString(R.string.transfer_relink)).assertIsDisplayed()
        ui.onNodeWithText(app.getString(R.string.retry)).assertDoesNotExist()
        checkpoint("readback-needs-relink", record)
        click(R.string.transfer_relink)
        chooseTree("a")
        complete(job, cleanupOnly = true)
        val relinked = authenticated(job)
        assertEquals(treeA.toString(), relinked.destUri)
        assertEquals(record.pendingOwnedUris, relinked.pendingOwnedUris)
        assertTrue(relinked.reservedSafNodes.isEmpty())
        assertEquals(old.keys, ids("b"))
        assertNotMutated(old.keys + replacement.keys, events().drop(start))
        assertPreserved(old + replacement)
        val published = listOf(FIRST, LARGE).map { name ->
            docId(relinked.publishedNodes.getValue(node(name).id).destUri).also { validate(it, name) }
        }
        assertEquals(replacement.keys + published, ids("a"))
        assertEquals(published, creates(events().drop(start)))
        checkpoint("readback-relinked", relinked)

        pick("b")
        tm.cleanupPendingOwnedUris(job, treeB)
        until("old readback cleanup receipt retired") { tm.exportStore.get(job) == null }
        assertEquals(old.keys - pending, ids("b"))
        assertPreserved(old - pending)
        assertTrue(events().drop(start).contains("delete $pending"))
        checkpoint("readback-old-grant-restored")
    }

    @Test fun lockAndForgetWhileStreaming() {
        unlock()
        val tree = pick("b")
        val durable = ids("b")
        fun begin(): String {
            val start = events().size
            control("park", nextLargeLabel(tree))
            return enqueue(tree, LARGE).also {
                until("active write for session transition") { events().drop(start).any { line -> line.startsWith("park ") } }
                val record = authenticated(it)
                assertTrue(record.publishedNodes.isEmpty())
                assertTrue(readback(docId(record.pendingOwnedUris.keys.single())).first in 1 until source(LARGE).len().toLong())
            }
        }
        fun transition(action: () -> Unit) {
            val owner = app.installation
            val task = java.util.concurrent.FutureTask<Unit> { action() }
            Thread(task, "r10-session-transition").start()
            try { until("shipping session retired the live writer", 10_000) { !owner.current } }
            finally { control("park") }
            task.get(30, TimeUnit.SECONDS)
        }
        val lockedJob = begin()
        checkpoint("lock-active", authenticated(lockedJob))
        transition(app.gate::lock)
        assertEquals(VaultState.Locked, app.gate.resolve())
        assertFalse(tm.exportStore.unlocked)
        assertTrue(tm.items.value.isEmpty())
        assertTrue(ids("b").containsAll(durable))
        checkpoint("locked")
        unlock()
        complete(lockedJob)
        val recovered = (ids("b") - durable).single()
        validate(recovered, LARGE)
        checkpoint("lock-recovered")

        assertEquals(tree, pick("b"))
        val preForgetIds = ids("b")
        val siblingBefore = readback(recovered)
        val forgottenJob = begin()
        checkpoint("forget-active", authenticated(forgottenJob))
        control("deny", "b")
        val denied = assertThrows(java.util.concurrent.ExecutionException::class.java) {
            transition(app.gate::reset)
        }
        assertTrue(denied.cause is SsyncError.Io)
        assertTrue(events().any { it.startsWith("deny b/") })
        assertTrue(app.gate.resolve() != VaultState.NotConfigured)
        assertTrue(resolver.persistedUriPermissions.isNotEmpty())
        assertTrue(tm.exportStore.unlocked)
        assertTrue(authenticated(forgottenJob).pendingOwnedUris.isNotEmpty())
        control("deny")
        app.gate.reset()
        assertEquals(VaultState.NotConfigured, app.gate.resolve())
        assertFalse(tm.exportStore.unlocked)
        assertTrue(tm.items.value.isEmpty())
        assertTrue(resolver.persistedUriPermissions.isEmpty())
        assertFalse(app.noBackupFilesDir.resolve("export-staging").exists())
        assertEquals(preForgetIds, ids("b"))
        assertEquals(siblingBefore.first, readback(recovered).first)
        assertTrue(siblingBefore.second.contentEquals(readback(recovered).second))
        validate(recovered, LARGE)
        checkpoint("forgotten")
    }

    companion object {
        private const val FIRST = "r10-first.bin"
        private const val LARGE = "r10-large.bin"
    }
}
