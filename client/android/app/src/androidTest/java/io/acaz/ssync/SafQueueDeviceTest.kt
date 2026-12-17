package io.acaz.ssync

import android.content.Intent
import android.os.Bundle
import android.os.SystemClock
import android.view.accessibility.AccessibilityNodeInfo
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.test.platform.app.InstrumentationRegistry
import java.security.MessageDigest
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test

/** Actual DocumentsUI grants, real Kotlin/JNI worker, and a disposable real peer. */
class SafQueueDeviceTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()
    private val inst get() = InstrumentationRegistry.getInstrumentation()
    private val app get() = inst.targetContext.applicationContext as VaultApp
    private fun arg(key: String) = requireNotNull(InstrumentationRegistry.getArguments().getString(key))
    private fun label(id: Int) = app.getString(id)
    private fun signal(key: String, value: String) = inst.sendStatus(2, Bundle().apply { putString(key, value) })
    private fun shown(text: String) = ui.waitUntil(90_000) { ui.onAllNodesWithText(text).fetchSemanticsNodes().isNotEmpty() }
    private fun tap(text: String) { shown(text); ui.onNodeWithText(text).performClick() }
    private fun click(id: Int) = tap(label(id))
    private fun clickEnabledInStorage(id: Int) {
        val ready = hasText(label(id)) and hasClickAction() and isEnabled()
        ui.waitUntil(30_000) { ui.onAllNodes(ready).fetchSemanticsNodes().isNotEmpty() }
        ui.onNode(ready).performScrollTo().performClick()
    }
    private fun storage() { click(R.string.menu); click(R.string.menu_storage) }
    private fun leaveStorage() = ui.onNodeWithContentDescription(label(R.string.back)).performScrollTo().performClick()
    private fun transfers() = tap("\u21c5")
    private fun home() = shown(arg("vaultRootMarker"))
    private fun row(name: String) = ui.onNodeWithText(name)
    private fun job(name: String): TransferJobInfo? = app.vault.transferList(0u, 100u).singleOrNull { it.name == name }
    private fun grants() = app.contentResolver.persistedUriPermissions

    private fun setWindow() {
        storage()
        val start = ((utcMinute(System.currentTimeMillis()) + 120) % 1440).toUShort()
        val end = ((start.toInt() + 60) % 1440).toUShort().let { if (it == 0.toUShort()) 1440u.toUShort() else it }
        for ((id, value) in listOf(R.string.policy_window_start to start, R.string.policy_window_end to end)) {
            ui.onNode(hasText(label(id)) and hasSetTextAction()).performScrollTo().performTextReplacement(utcClock(value))
        }
        clickEnabledInStorage(R.string.policy_window_add)
        ui.waitUntil(10_000) { PrefsSettings(app).transferPolicy.value.windows == listOf(TimeWindowConfig(start, end)) }
        leaveStorage()
    }

    private fun removeWindow(requireWifi: Boolean = false) {
        storage()
        if (requireWifi) {
            val wifi = ui.onNodeWithTag("transfer-wifi-lan").performScrollTo()
            wifi.assertIsOff().performClick()
            ui.waitUntil(20_000) { PrefsSettings(app).transferPolicy.value.wifiLanOnly }
            wifi.assertIsOn()
            ui.waitUntil(40_000) {
                val cm = app.getSystemService(android.net.ConnectivityManager::class.java)
                val caps = cm.activeNetwork?.let(cm::getNetworkCapabilities)
                currentNetworkClass(app) in setOf(NetworkClassification.Wifi, NetworkClassification.Lan) &&
                    caps?.hasCapability(android.net.NetworkCapabilities.NET_CAPABILITY_VALIDATED) == true &&
                    caps.hasCapability(android.net.NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
            }
            signal("classifiedNetwork", currentNetworkClass(app).name + ":validated:unmetered")
        }
        val events = java.util.concurrent.CopyOnWriteArrayList<String>()
        PolicyEditTrace.observe = { events.add(it) }
        try {
            clickEnabledInStorage(R.string.policy_window_remove)
            events.add("performClick-return")
            ui.waitUntil(15_000) { app.settings.transferPolicy.value.windows.isEmpty() }
        } finally {
            PolicyEditTrace.observe = null
            signal("policyEvents", events.joinToString(","))
            signal("policyAfterRemove", "memory=${app.settings.transferPolicy.value}; cachedPrefs=${PrefsSettings(app).transferPolicy.value}; lifecycle=${ui.activity.lifecycle.currentState}; notices=${app.installation.commandNotices.value}")
        }
        val persisted = PrefsSettings(app).transferPolicy.value
        assertEquals("Cached preferences must match the process state", persisted, app.settings.transferPolicy.value)
        assertTrue("Published policy must already be committed to XML", persistedPolicyMatches(app, persisted))
        assertTrue("Remove must preserve the Wi-Fi restriction", !requireWifi || persisted.wifiLanOnly)
        // Persistence alone does not prove the Storage collector rendered the deletion.
        ui.waitUntil(15_000) { ui.onAllNodesWithText(label(R.string.policy_window_remove)).fetchSemanticsNodes().isEmpty() }
        assertNotEquals("Core must no longer block on the deleted schedule", PolicyBlockReason.Schedule, app.vault.transferPolicyBlock())
        ui.waitUntil(15_000) { app.transferManager.policyBlock.value != PolicyBlockReason.Schedule }
        signal("policyRemoveReadback", "persisted=$persisted; core=${app.vault.transferPolicyBlock()}; manager=${app.transferManager.policyBlock.value}; removeNodes=0")
        leaveStorage()
    }

    // DocumentsUI is outside Compose's semantics tree. Never persist a hierarchy dump.
    private fun pick(name: String) {
        val automation = inst.uiAutomation
        fun AccessibilityNodeInfo.find(matches: (AccessibilityNodeInfo) -> Boolean): AccessibilityNodeInfo? {
            if (matches(this)) return this
            for (i in 0 until childCount) getChild(i)?.find(matches)?.let { return it }
            return null
        }
        fun action(matches: (AccessibilityNodeInfo) -> Boolean): Boolean {
            val root = automation.rootInActiveWindow ?: return false
            if (root.packageName?.toString()?.endsWith(".documentsui") != true) return false
            var node = root.find(matches)
            while (node != null) {
                if (node.isVisibleToUser && node.isClickable && node.performAction(AccessibilityNodeInfo.ACTION_CLICK)) return true
                node = node.parent
            }
            return false
        }
        ui.waitUntil(30_000) { automation.rootInActiveWindow?.packageName?.toString()?.endsWith(".documentsui") == true }
        val openedAt = SystemClock.elapsedRealtime()
        var rootsOpened = false
        var downloadsChosen = false
        ui.waitUntil(45_000) {
            // DocumentsUI may restore Downloads but render its list after its toolbar. Keep
            // trying the actual document even if we already tried opening the roots drawer.
            if (action { it.text?.toString() == name }) true else {
                if (!downloadsChosen && rootsOpened) {
                    downloadsChosen = action { it.text?.toString() == "Downloads" }
                } else if (!rootsOpened && SystemClock.elapsedRealtime() - openedAt >= 2_000) {
                    rootsOpened = action { it.contentDescription?.toString() in listOf("Show roots", "Open navigation drawer") }
                }
                false
            }
        }
    }

    private fun enqueue(name: String) {
        click(R.string.menu); click(R.string.upload_files)
        pick(name)
        ui.waitUntil(40_000) { job(name) != null && !app.transferManager.admitting.value }
    }

    @Test fun utcPolicyEditsSurviveRecreation() {
        home()
        repeat(12) {
            setWindow()
            val saved = PrefsSettings(app).transferPolicy.value
            ui.activityRule.scenario.recreate()
            home()
            assertEquals(saved, app.settings.transferPolicy.value)
            assertEquals(saved, PrefsSettings(app).transferPolicy.value)
            removeWindow()
            assertTrue(app.settings.transferPolicy.value.windows.isEmpty())
            ui.activityRule.scenario.recreate()
            home()
            assertTrue(PrefsSettings(app).transferPolicy.value.windows.isEmpty())
        }
    }

    @Test fun consecutiveWifiAndWindowEdits() {
        home()
        repeat(30) {
            setWindow()
            removeWindow(requireWifi = true)
            storage()
            val wifi = ui.onNodeWithTag("transfer-wifi-lan").performScrollTo()
            wifi.assertIsOn().assertIsEnabled().performClick()
            ui.waitUntil(15_000) { !PrefsSettings(app).transferPolicy.value.wifiLanOnly }
            leaveStorage()
        }
    }

    @Test fun queueSafBehindUtcWindow() {
        home(); setWindow()
        val name = arg("safLarge")
        enqueue(name)
        transfers(); row(name).assertIsDisplayed(); shown(label(R.string.policy_block_schedule))
        assertEquals(TransferJobState.Queued, job(name)?.state)
        assertEquals(0uL, job(name)?.bytesDone)
        assertEquals(1, grants().count { it.isReadPermission })
    }

    @Test fun startSafBeforeProcessKill() {
        val name = arg("safLarge")
        home(); removeWindow(requireWifi = true); transfers()
        // Running is transient during a real 429 retry. First join the controller's
        // held subsequent PUT (after exactly four successful wire ACKs), then read
        // Running and durable progress together. This marker changes no app state.
        val token = arg("safKillBarrier")
        require(token.matches(Regex("[0-9a-f]{32}")))
        val barrier = java.io.File(app.cacheDir, "test-saf-kill-$token")
        var observed: TransferJobInfo? = null
        try { ui.waitUntil(120_000) {
            if (!barrier.isFile) false else {
                val row = job(name)
                if (row?.state == TransferJobState.Running && row.bytesDone >= 16uL * 1024uL * 1024uL) {
                    observed = row
                    true
                } else false
            }
        } }
        finally {
            val row = job(name)
            signal("uploadBarrierState", "${row?.state}:${row?.bytesDone}")
            app.transferManager.queueIssue.value?.let { signal("uploadBarrierIssue", app.resources.getResourceEntryName(it)) }
        }
        assertTrue("Consume this invocation's held-PUT marker", barrier.delete())
        val running = checkNotNull(observed)
        assertEquals(TransferJobState.Running, running.state)
        assertTrue(running.bytesDone >= 16uL * 1024uL * 1024uL)
        val nm = app.getSystemService(android.app.NotificationManager::class.java)
        val progress = nm.activeNotifications.filter { it.id == Jobs.UPLOAD_NOTICE }
        for (notice in progress) {
            val extras = notice.notification.extras
            assertEquals(label(R.string.notif_transfers_title), extras.getCharSequence(android.app.Notification.EXTRA_TITLE)?.toString())
            assertFalse(extras.toString().contains(name))
            assertFalse(extras.toString().contains("content://"))
        }
        signal("progressNotifications", progress.size.toString())
        signal("journaledBytes", running.bytesDone.toString())
        // Fail closed if the held operation expired while inspecting notifications.
        assertEquals(TransferJobState.Running, job(name)?.state)
        signal("safKillBarrierReady", token)
        signal("ownedPid", android.os.Process.myPid().toString())
        // The controller kills this exact PID only after a real subsequent PUT is stalled.
        ui.waitUntil(120_000) { job(name)?.state == TransferJobState.Done }
        fail("The controller missed the upload interruption barrier")
    }

    @Test fun resumedSafHasExactBytesAndNoGrant() {
        val name = arg("safLarge")
        home(); transfers(); shown(name)
        ui.waitUntil(90_000) { job(name)?.state == TransferJobState.Done && grants().isEmpty() }
        val node = app.vault.lookupExactChildren(ROOT_ID, name).single()
        val hash = MessageDigest.getInstance("SHA-256")
        app.vault.open_file(node.id).use { reader ->
            var compared = 0UL
            while (true) {
                val bytes = reader.read_next(256u * 1024u)
                if (bytes.isEmpty()) break
                hash.update(bytes)
                compared += bytes.size.toULong()
            }
            assertEquals(arg("safLargeSize").toULong(), compared)
        }
        assertEquals(arg("safLargeHash"), hash.digest().joinToString("") { "%02x".format(it) })
        // WorkManager's retry/wake and notifications carry no filename or picker path.
        assertEquals(0, grants().size)
    }

    @Test fun queueSafForTimedWake() {
        val name = arg("safTimed")
        home(); setWindow(); enqueue(name)
        assertEquals(TransferJobState.Queued, job(name)?.state)
        assertEquals(PolicyBlockReason.Schedule, app.vault.transferPolicyBlock())
        // Previous verification cached these bytes; the network gate must not block a local hit.
        val id = app.vault.lookupExactChildren(ROOT_ID, arg("safLarge")).single().id
        app.vault.open_file(id).use { assertEquals(512, it.read_next(512u).size) }
    }

    @Test fun queueSafDuringNetworkTransition() {
        val name = arg("safNetwork")
        home(); removeWindow()
        assertTrue(PrefsSettings(app).transferPolicy.value.wifiLanOnly)
        ui.waitUntil(20_000) { currentNetworkClass(app) == NetworkClassification.Cellular }
        enqueue(name); transfers(); shown(label(R.string.policy_block_network))
        assertEquals(TransferJobState.Queued, job(name)?.state)
        assertEquals(0uL, job(name)?.bytesDone)
        signal("waitingForWifi", "1")
        ui.waitUntil(90_000) { job(name)?.state == TransferJobState.Done && grants().isEmpty() }
    }

    @Test fun revokedSafGrantCanBeRelinked() {
        val name = arg("safRelink")
        home(); setWindow(); enqueue(name)
        val before = checkNotNull(job(name))
        val grant = grants().single { it.isReadPermission }
        app.contentResolver.releasePersistableUriPermission(grant.uri, Intent.FLAG_GRANT_READ_URI_PERMISSION)
        assertTrue(grants().isEmpty())
        removeWindow(); transfers()
        shown(label(R.string.transfer_relink_needed)); assertTrue(job(name)?.needsRelink() == true)
        click(R.string.transfer_relink); pick(name)
        ui.waitUntil(90_000) { job(name)?.state == TransferJobState.Done && grants().isEmpty() }
        assertEquals(before.id, job(name)?.id)
        assertNotNull(app.vault.lookupExactChildren(ROOT_ID, name).singleOrNull())
    }

    @Test fun cancelStalledSafThenLock() {
        val name = arg("safCancel")
        home(); enqueue(name); transfers()
        ui.waitUntil(90_000) { app.cacheDir.resolve("test-cancel-saf").delete() }
        val start = SystemClock.elapsedRealtime()
        click(R.string.cancel)
        ui.waitUntil(10_000) { job(name)?.state == TransferJobState.Cancelled }
        signal("cancelMs", (SystemClock.elapsedRealtime() - start).toString())
        assertEquals(1, grants().count { it.isReadPermission })
        ui.onNodeWithContentDescription(label(R.string.back)).performClick()
        click(R.string.menu); click(R.string.menu_lock); shown(label(R.string.unlock_title))
        assertEquals(1, grants().count { it.isReadPermission })
        ui.waitUntil(10_000) { app.transferManager.rows.value.isEmpty() }
    }

    @Test fun forgetLockedSaf() {
        shown(label(R.string.unlock_title))
        assertEquals(1, grants().count { it.isReadPermission })
        click(R.string.reset_title); shown(label(R.string.reset_message)); click(R.string.ok)
        shown(label(R.string.setup_title))
        assertTrue(grants().isEmpty())
        assertFalse(app.noBackupFilesDir.resolve("transfer-sources").exists())
        assertTrue(app.transferManager.rows.value.isEmpty())
    }
}
