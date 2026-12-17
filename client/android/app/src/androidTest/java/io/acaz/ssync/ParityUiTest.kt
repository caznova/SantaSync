package io.acaz.ssync

import android.view.View
import android.view.ViewGroup
import android.view.WindowManager.LayoutParams.FLAG_SECURE
import androidx.activity.compose.setContent
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.semantics.ProgressBarRangeInfo
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.assertCountEquals
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.assertIsNotSelected
import androidx.compose.ui.test.assertIsSelected
import androidx.compose.ui.test.hasAnyAncestor
import androidx.compose.ui.test.hasClickAction
import androidx.compose.ui.test.hasContentDescription
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.hasProgressBarRangeInfo
import androidx.compose.ui.test.hasScrollAction
import androidx.compose.ui.test.hasScrollToIndexAction
import androidx.compose.ui.test.hasSetTextAction
import androidx.compose.ui.test.hasTestTag
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.isOff
import androidx.compose.ui.test.isOn
import androidx.compose.ui.test.isDialog
import androidx.compose.ui.test.isNotEnabled
import androidx.compose.ui.test.isToggleable
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onRoot
import androidx.compose.ui.test.longClick
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performScrollToIndex
import androidx.compose.ui.test.performScrollToNode
import androidx.compose.ui.test.performTextReplacement
import androidx.compose.ui.test.performTouchInput
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.ViewModelStoreOwner
import androidx.lifecycle.viewmodel.compose.LocalViewModelStoreOwner
import androidx.media3.common.Player
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.ui.PlayerView
import androidx.navigation.NavHostController
import androidx.navigation.compose.NavHost
import androidx.navigation.compose.composable
import androidx.navigation.compose.rememberNavController
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import java.util.UUID
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test

/**
 * Compose UI parity verification against [FakeVault] and [VaultApp].
 *
 * Uses isolated [ViewModelStoreOwner], isolated [FakeVault] temp dirs under the test instrumentation
 * cache directory, and restores any touched [AppSettings] so global [DeviceTest] state is untouched.
 */
@androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
class ParityUiTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

    private val inst get() = InstrumentationRegistry.getInstrumentation()
    private val app get() = inst.targetContext.applicationContext as VaultApp
    private fun label(id: Int) = app.getString(id)
    private fun exists(m: SemanticsMatcher) = ui.onAllNodes(m).fetchSemanticsNodes().isNotEmpty()
    private fun waitFor(m: SemanticsMatcher, timeoutMs: Long = 30_000) = ui.waitUntil(timeoutMs) { exists(m) }
    private fun shown(text: String) = waitFor(hasText(text))

    private fun newFakeVault(): Pair<FakeVault, File> {
        val tempRoot = File(app.codeCacheDir, "parity-fake-${UUID.randomUUID()}").apply { mkdirs() }
        val fake = FakeVault(File(tempRoot, "data"), File(tempRoot, "cache")).apply {
            configure("https://demo.invalid", FakeVault.SERVER_TOKEN, "parity-phone")
            unlock_with_password(FakeVault.PASSWORD)
        }
        return fake to tempRoot
    }

    @Test fun httpJoinAndCreateRequireApprovalBeforeProbing() {
        val (fake, root) = newFakeVault()
        val probes = java.util.concurrent.atomic.AtomicInteger()
        val unconfigured = object : SsyncVault by fake {
            override fun state() = VaultState.NotConfigured
            override fun probe_server(url: String, token: String): ServerInfo {
                probes.incrementAndGet()
                throw SsyncError.Unauthorized()
            }
        }
        try {
            withContent(fake = unconfigured, content = { app, _, _ -> SetupScreen(app) }) {
                shown(label(R.string.setup_title))
                fun field(id: Int, value: String) = ui.onNode(hasSetTextAction() and hasText(label(id))).performTextReplacement(value)
                fun tap(id: Int) = ui.onNodeWithText(label(id)).performScrollTo().performClick()
                field(R.string.setup_server, " HTTP://demo.invalid ")
                field(R.string.setup_token, "fixture-only")
                field(R.string.setup_device, "fixture-device")
                tap(R.string.setup_connect)
                shown(label(R.string.http_warning))
                assertEquals(0, probes.get())
                ui.onNodeWithText(label(R.string.cancel)).performClick()
                tap(R.string.setup_mode_create)
                field(R.string.new_password, "fixture-password")
                field(R.string.confirm_password, "fixture-password")
                tap(R.string.setup_create)
                shown(label(R.string.http_warning))
                assertEquals(0, probes.get())
                ui.onNodeWithText(label(R.string.ok)).performClick()
                ui.waitUntil(5_000) { probes.get() == 1 }
            }
        } finally { root.deleteRecursively() }
    }

    private fun withContent(
        fake: SsyncVault? = null,
        content: @Composable (VaultApp, NavHostController, Window) -> Unit,
        assertions: () -> Unit,
    ) {
        val storeOwner = object : ViewModelStoreOwner {
            override val viewModelStore = ViewModelStore()
        }
        val window = if (fake != null) Window(epoch = 10_000L, readers = app.Readers(fake)) else app.windows.value
        ui.waitForIdle()
        ui.runOnUiThread {
            ui.activity.setContent {
                CompositionLocalProvider(
                    LocalViewModelStoreOwner provides storeOwner,
                    LocalWindow provides window,
                ) {
                    MaterialTheme {
                        val nav = rememberNavController()
                        content(app, nav, window)
                    }
                }
            }
        }
        try {
            assertions()
        } finally {
            ui.runOnUiThread { ui.activity.setContent {} }
            ui.waitForIdle()
            storeOwner.viewModelStore.clear()
        }
    }

    /**
     * Queue Pause/Resume persist through the real transfer core, so the app vault itself must be
     * configured and unlocked. Same pattern as ExportR10DeviceTest: create a disposable vault on the
     * fresh peer named by the `url`/`token`/`password` instrumentation args, then unlock via the gate.
     */
    private fun ensureRealVaultUnlocked() {
        val args = InstrumentationRegistry.getArguments()
        val password = requireNotNull(args.getString("password")) { "needs -e url/token/password of a fresh peer" }
        if (app.gate.resolve() == VaultState.NotConfigured) {
            app.vault.createVault(
                requireNotNull(args.getString("url")), requireNotNull(args.getString("token")),
                "parity-transfers", password,
            )
        }
        if (app.gate.resolve() != VaultState.Unlocked) app.gate.unlock(password, false)
        assertEquals(VaultState.Unlocked, app.gate.resolve())
    }

    private fun snapshotFiles(vararg roots: File): Set<String> =
        roots.flatMap { root ->
            if (!root.exists()) emptyList()
            else root.walkTopDown().filter { it.isFile }.map { it.absolutePath }.toList()
        }.toSet()

    private fun View.players(): List<PlayerView> = when (this) {
        is PlayerView -> listOf(this)
        is ViewGroup -> (0 until childCount).flatMap { getChildAt(it).players() }
        else -> emptyList()
    }

    @Test fun consecutiveUtcPolicyEditsPersist() {
        val (fake, temp) = newFakeVault()
        val saved = app.settings.transferPolicy.value
        try {
            app.settings.saveTransferPolicy(TransferPolicyConfig())
            withContent(fake, { a, nav, _ -> StorageScreen(a, nav) }) {
                repeat(12) { attempt ->
                    val window = TimeWindowConfig(600u, 660u)
                    for ((id, text) in listOf(R.string.policy_window_start to "10:00", R.string.policy_window_end to "11:00")) {
                        ui.onNode(hasText(label(id)) and hasSetTextAction()).performScrollTo().performTextReplacement(text)
                    }
                    fun clickReady(id: Int) {
                        val ready = hasText(label(id)) and hasClickAction() and androidx.compose.ui.test.isEnabled()
                        ui.waitUntil(30_000) { exists(ready) }
                        ui.onNode(ready).performScrollTo().performClick()
                    }
                    clickReady(R.string.policy_window_add)
                    ui.waitUntil(10_000) { PrefsSettings(app).transferPolicy.value.windows == listOf(window) }
                    ui.onNodeWithTag("transfer-wifi-lan").performScrollTo().performClick()
                    ui.waitUntil(10_000) { PrefsSettings(app).transferPolicy.value.wifiLanOnly == (attempt % 2 == 0) }
                    clickReady(R.string.policy_window_remove)
                    ui.waitUntil(15_000) { PrefsSettings(app).transferPolicy.value.windows.isEmpty() }
                    assertEquals(app.settings.transferPolicy.value, PrefsSettings(app).transferPolicy.value)
                }
            }
        } finally {
            app.settings.saveTransferPolicy(saved)
            temp.deleteRecursively()
        }
    }

    /** A click is not a persistence receipt, and persistence is not a rendered frame. */
    @Test fun utcRemovalSeparatesAdmissionPersistenceAndCollection() {
        val (fake, temp) = newFakeVault()
        val saved = app.settings.transferPolicy.value
        val minute = utcMinute(System.currentTimeMillis())
        val window = TimeWindowConfig(((minute + 120) % 1440).toUShort(), ((minute + 180) % 1440).toUShort())
        val before = TransferPolicyConfig(wifiLanOnly = true, windows = listOf(window))
        val after = before.copy(windows = emptyList())
        val entered = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        val calls = java.util.concurrent.atomic.AtomicInteger()
        val received = java.util.concurrent.atomic.AtomicReference<TransferPolicyConfig>()
        val controlled = object : SsyncVault by fake {
            override fun setTransferPolicy(policy: TransferPolicyConfig) {
                received.set(policy)
                calls.incrementAndGet()
                entered.countDown()
                check(release.await(15, java.util.concurrent.TimeUnit.SECONDS)) { "Policy test barrier not released" }
                fake.setTransferPolicy(policy)
            }
        }
        try {
            app.settings.saveTransferPolicy(before)
            fake.setNetworkClass(NetworkClassification.Wifi)
            fake.setTransferPolicy(before)
            withContent(controlled, { a, nav, _ -> StorageScreen(a, nav) }) {
                val remove = hasText(label(R.string.policy_window_remove)) and hasClickAction()
                ui.onNode(remove).performScrollTo().assertIsEnabled().performClick()
                // Admission is observed at the production command's core boundary, not inferred
                // from performClick returning or from the switch's collected visual state.
                assertTrue("Remove did not enter setTransferPolicy", entered.await(15, java.util.concurrent.TimeUnit.SECONDS))
                assertEquals(1, calls.get())
                assertEquals(after, received.get())
                assertEquals(before, app.settings.transferPolicy.value)
                assertEquals(before, PrefsSettings(app).transferPolicy.value)
                assertTrue("Old policy must still be on disk while admission is blocked", persistedPolicyMatches(app, before))
                ui.onNode(remove).assertIsNotEnabled()
                release.countDown()
                ui.waitUntil(15_000) { app.settings.transferPolicy.value == after }
                assertEquals(after, PrefsSettings(app).transferPolicy.value)
                assertTrue("Policy flow must publish only after the XML commit", persistedPolicyMatches(app, after))
                // Runtime schedule behavior is asserted separately with JNI in SafQueueDeviceTest;
                // FakeVault does not implement UTC schedule gating.
                // Separate collector assertion: no retry click and no navigation/recreation
                // may be used to conceal a stale rendered window.
                ui.waitUntil(15_000) { !exists(remove) }
                ui.waitUntil(15_000) {
                    exists(hasText(label(R.string.policy_window_add)) and hasClickAction() and androidx.compose.ui.test.isEnabled())
                }
                assertEquals(1, calls.get())
            }
        } finally {
            release.countDown()
            app.settings.saveTransferPolicy(saved)
            temp.deleteRecursively()
        }
    }

    /** Resolve a tap coordinate, deliver the late panel, then inject that exact tap once. */
    @Test fun utcRemoveSurvivesLateServerPanel() {
        val (fake, temp) = newFakeVault()
        val saved = app.settings.transferPolicy.value
        val entered = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        val events = java.util.concurrent.CopyOnWriteArrayList<String>()
        val controlled = object : SsyncVault by fake {
            override fun serverStats(): ServerStats {
                entered.countDown()
                check(release.await(15, java.util.concurrent.TimeUnit.SECONDS))
                return fake.serverStats()
            }
        }
        try {
            app.settings.saveTransferPolicy(TransferPolicyConfig(windows = listOf(TimeWindowConfig(600u, 660u))))
            PolicyEditTrace.observe = { events.add(it) }
            withContent(controlled, { a, nav, _ -> StorageScreen(a, nav) }) {
                ui.waitUntil(15_000) { entered.count == 0L }
                val remove = ui.onNodeWithText(label(R.string.policy_window_remove))
                remove.performScrollTo().assertIsEnabled()
                val before = remove.fetchSemanticsNode().boundsInRoot
                release.countDown()
                ui.waitUntil(15_000) { exists(hasText(label(R.string.server_vault_bytes) + ":", substring = true)) }
                ui.waitForIdle()
                val after = remove.fetchSemanticsNode().boundsInRoot
                ui.onRoot().performTouchInput { down(before.center); up() }
                androidx.test.platform.app.InstrumentationRegistry.getInstrumentation().sendStatus(2, android.os.Bundle().apply {
                    putString("policyPointerTrace", "before=$before; after=$after; events=$events")
                })
                ui.waitUntil(15_000) { app.settings.transferPolicy.value.windows.isEmpty() }
                assertEquals(listOf("click-ready", "command-admitted", "core-enter", "core-return", "persisted-published"), events.toList())
                assertTrue(persistedPolicyMatches(app, app.settings.transferPolicy.value))
            }
        } finally {
            release.countDown()
            PolicyEditTrace.observe = null
            app.settings.saveTransferPolicy(saved)
            temp.deleteRecursively()
        }
    }

    @Test fun flagSecureEnabledOnMainActivity() {
        ui.waitForIdle()
        val flags = ui.runOnUiThread { ui.activity.window.attributes.flags }
        assertTrue("MainActivity window must set FLAG_SECURE", (flags and FLAG_SECURE) != 0)
        val autofill = ui.runOnUiThread { ui.activity.window.decorView.importantForAutofill }
        assertEquals(View.IMPORTANT_FOR_AUTOFILL_NO_EXCLUDE_DESCENDANTS, autofill)
    }

    @Test fun browserNewFolderRenameMoveMultiSelectAndViewToggle() {
        val (fake, tempRoot) = newFakeVault()
        try {
            val pics = fake.lookupExactChildren(ROOT_ID, "ภาพถ่าย").single()
            val y24 = fake.lookupExactChildren(pics.id, "2024").single()
            val docs = fake.lookupExactChildren(ROOT_ID, "เอกสาร").single()

            // Pure descendant-blocking invariants.
            assertEquals(R.string.move_into_self, moveBlocked(listOf(pics), pics.id, emptyList()))
            assertEquals(R.string.move_into_descendant, moveBlocked(listOf(pics), y24.id, listOf(pics.id)))
            assertEquals(R.string.move_same_parent, moveBlocked(listOf(pics), ROOT_ID, emptyList()))
            assertNull(moveBlocked(listOf(pics), docs.id, emptyList()))

            withContent(
                fake = fake,
                content = { app, nav, window ->
                    val appVm = vm { AppViewModel(app.gate, window = window.epoch) }
                    NavHost(nav, startDestination = Routes.browser(ROOT_ID)) {
                        composable(Routes.BROWSER) { entry ->
                            BrowserScreen(app, appVm, nav, entry.arguments?.getString("id") ?: ROOT_ID)
                        }
                    }
                },
            ) {
                shown("ภาพถ่าย")
                shown("เอกสาร")
                shown("readme.txt")

                // 1. New Folder creation with invalid & duplicate name validation.
                ui.onNodeWithText(label(R.string.menu)).performClick()
                shown(label(R.string.new_folder))
                ui.onNodeWithText(label(R.string.new_folder)).performClick()
                waitFor(hasSetTextAction())

                val createBtn = hasText(label(R.string.create)) and hasClickAction()
                ui.onNode(hasSetTextAction()).performTextReplacement("bad/name")
                shown(label(R.string.name_invalid))
                ui.onNode(createBtn).assertIsNotEnabled()

                ui.onNode(hasSetTextAction()).performTextReplacement("เอกสาร")
                shown(label(R.string.name_taken))
                ui.onNode(createBtn).assertIsNotEnabled()

                ui.onNode(hasSetTextAction()).performTextReplacement("งานใหม่")
                ui.waitUntil(10_000) { exists(createBtn and !isNotEnabled()) }
                ui.onNode(createBtn).performClick()
                shown("งานใหม่")
                assertEquals(NodeKind.Dir, fake.lookupExactChildren(ROOT_ID, "งานใหม่").single().kind)

                // 2. Rename folder.
                ui.onNodeWithText("งานใหม่").performTouchInput { longClick() }
                shown(label(R.string.rename))
                ui.onNodeWithText(label(R.string.rename)).performClick()
                waitFor(hasSetTextAction())
                ui.onNode(hasSetTextAction()).performTextReplacement("งานเปลี่ยนชื่อ")
                val renameConfirm = hasText(label(R.string.rename)) and hasClickAction()
                ui.waitUntil(10_000) { exists(renameConfirm and !isNotEnabled()) }
                ui.onNode(renameConfirm).performClick()
                shown("งานเปลี่ยนชื่อ")
                ui.waitUntil(10_000) { !exists(hasText("งานใหม่")) }
                val renamedDir = fake.lookupExactChildren(ROOT_ID, "งานเปลี่ยนชื่อ").single()
                assertEquals(NodeKind.Dir, renamedDir.kind)

                // 3. Move picker blocks self & descendants, allows moving into valid folder.
                ui.onNodeWithText("ภาพถ่าย").performTouchInput { longClick() }
                shown(label(R.string.move_to))
                ui.onNodeWithText(label(R.string.move_to)).performClick()
                val moveHereBtn = hasAnyAncestor(isDialog()) and hasText(label(R.string.move_here)) and hasClickAction()
                waitFor(moveHereBtn)
                // Root is current parent -> Move here disabled.
                shown(label(R.string.move_same_parent))
                ui.onNode(moveHereBtn).assertIsNotEnabled()
                // Moving folder itself cannot be entered (blocks self and all descendants).
                val selfRow = hasAnyAncestor(isDialog()) and hasText("ภาพถ่าย") and hasClickAction()
                waitFor(selfRow)
                ui.onNode(selfRow).assertIsNotEnabled()
                // Navigate into valid destination and move.
                val destRow = hasAnyAncestor(isDialog()) and hasText("งานเปลี่ยนชื่อ") and hasClickAction()
                waitFor(destRow)
                ui.onNode(destRow).assertIsEnabled().performClick()
                ui.waitUntil(10_000) { exists(moveHereBtn and !isNotEnabled()) }
                ui.onNode(moveHereBtn).performClick()
                ui.waitUntil(15_000) { !exists(hasText("ภาพถ่าย")) }
                assertEquals(renamedDir.id, fake.get_node(pics.id).parent_id)

                // 4. Multi-select contextual bar.
                ui.onNodeWithText(label(R.string.menu)).performClick()
                shown(label(R.string.select_multiple))
                ui.onNodeWithText(label(R.string.select_multiple)).performClick()
                shown(app.getString(R.string.selected_count, 0))
                val moveAction = hasText(label(R.string.move)) and hasClickAction()
                val deleteAction = hasText(label(R.string.delete)) and hasClickAction()
                ui.onNode(moveAction).assertIsNotEnabled()
                ui.onNode(deleteAction).assertIsNotEnabled()

                ui.onNodeWithText("เอกสาร").performClick()
                ui.onNodeWithText("readme.txt").performClick()
                shown(app.getString(R.string.selected_count, 2))
                ui.onNode(moveAction).assertIsEnabled()
                ui.onNode(deleteAction).assertIsEnabled()

                ui.onNodeWithText(label(R.string.clear)).performClick()
                shown(label(R.string.menu))
                assertFalse(exists(hasText(app.getString(R.string.selected_count, 2))))

                // 5. View toggle (list <-> grid).
                assertTrue("List view should render overflow buttons", ui.onAllNodesWithText("⋮").fetchSemanticsNodes().isNotEmpty())
                ui.onNodeWithText(label(R.string.menu)).performClick()
                shown(label(R.string.view_grid))
                ui.onNodeWithText(label(R.string.view_grid)).performClick()
                ui.waitUntil(10_000) { ui.onAllNodesWithText("⋮").fetchSemanticsNodes().isEmpty() }

                ui.onNodeWithText(label(R.string.menu)).performClick()
                shown(label(R.string.view_list))
                ui.onNodeWithText(label(R.string.view_list)).performClick()
                ui.waitUntil(10_000) { ui.onAllNodesWithText("⋮").fetchSemanticsNodes().isNotEmpty() }
            }
        } finally {
            tempRoot.deleteRecursively()
        }
    }

    @Test fun uploadConflictDialogRenderingAndBulkActions() {
        val (fake, tempRoot) = newFakeVault()
        try {
            val docs = fake.lookupExactChildren(ROOT_ID, "เอกสาร").single()
            val notes = fake.lookupExactChildren(docs.id, "notes.txt").single()
            val pdf = fake.lookupExactChildren(docs.id, "รายงาน ประจำปี.pdf").single()
            val conflicts = listOf(
                UploadConflict(
                    local_id = "0",
                    relative_path = "รายงาน ประจำปี.pdf",
                    local_size = pdf.size + 128uL,
                    local_mtime_ms = pdf.mtime_ms + 1_000L,
                    conflict_kind = "same_name",
                    likely_identical = false,
                    existing = pdf,
                ),
                UploadConflict(
                    local_id = "1",
                    relative_path = "notes.txt",
                    local_size = notes.size,
                    local_mtime_ms = notes.mtime_ms,
                    conflict_kind = "same_name",
                    likely_identical = true,
                    existing = notes,
                ),
                UploadConflict(
                    local_id = "2",
                    relative_path = "เอกสาร",
                    local_size = 4096uL,
                    local_mtime_ms = docs.mtime_ms,
                    conflict_kind = "kind_mismatch",
                    likely_identical = false,
                    existing = docs,
                ),
            )

            // Verify defaults, kind_mismatch lock, and Overwrite All bulk action.
            var resolved: Map<String, ConflictChoice>? = null
            var cancelled = false
            withContent(
                content = { _, _, _ ->
                    UploadConflictDialog(
                        conflicts = conflicts,
                        totalFiles = 5,
                        onCancelAll = { cancelled = true },
                        onContinue = { resolved = it },
                    )
                },
            ) {
                shown(app.getString(R.string.conflict_title, 3))
                shown(app.getString(R.string.conflict_message, 3, 5))
                shown("รายงาน ประจำปี.pdf")
                shown("notes.txt")
                shown(label(R.string.conflict_identical))

                // Scroll the conflict list to inspect the kind_mismatch row and its locked chips.
                val list = ui.onNode(hasAnyAncestor(isDialog()) and hasScrollAction())
                list.performScrollToNode(hasText("เอกสาร"))
                shown(label(R.string.conflict_kind_mismatch))
                ui.onAllNodes(hasAnyAncestor(isDialog()) and hasText(label(R.string.conflict_overwrite)) and isNotEnabled())
                    .assertCountEquals(1)
                ui.onAllNodes(hasAnyAncestor(isDialog()) and hasText(label(R.string.conflict_keep_both)) and isNotEnabled())
                    .assertCountEquals(1)

                // Overwrite all updates same_name rows but keeps kind_mismatch locked to Skip.
                ui.onNodeWithText(label(R.string.conflict_overwrite_all)).performClick()
                ui.onNodeWithText(label(R.string.conflict_continue)).performClick()
                ui.waitForIdle()
                assertFalse(cancelled)
                assertEquals(
                    mapOf(
                        "0" to ConflictChoice.Overwrite,
                        "1" to ConflictChoice.Overwrite,
                        "2" to ConflictChoice.Skip,
                    ),
                    resolved,
                )
            }

            // Verify Keep all, Skip all, and Cancel all.
            var kept: Map<String, ConflictChoice>? = null
            withContent(
                content = { _, _, _ ->
                    UploadConflictDialog(conflicts, totalFiles = 5, onCancelAll = {}, onContinue = { kept = it })
                },
            ) {
                shown(label(R.string.conflict_keep_all))
                ui.onNodeWithText(label(R.string.conflict_keep_all)).performClick()
                ui.onNodeWithText(label(R.string.conflict_continue)).performClick()
                ui.waitForIdle()
                assertEquals(
                    mapOf("0" to ConflictChoice.KeepBoth, "1" to ConflictChoice.KeepBoth, "2" to ConflictChoice.Skip),
                    kept,
                )
            }

            var skipped: Map<String, ConflictChoice>? = null
            withContent(
                content = { _, _, _ ->
                    UploadConflictDialog(conflicts, totalFiles = 5, onCancelAll = {}, onContinue = { skipped = it })
                },
            ) {
                shown(label(R.string.conflict_skip_all))
                ui.onNodeWithText(label(R.string.conflict_skip_all)).performClick()
                ui.onNodeWithText(label(R.string.conflict_continue)).performClick()
                ui.waitForIdle()
                assertEquals(
                    mapOf("0" to ConflictChoice.Skip, "1" to ConflictChoice.Skip, "2" to ConflictChoice.Skip),
                    skipped,
                )
            }

            var cancelClicked = false
            withContent(
                content = { _, _, _ ->
                    UploadConflictDialog(conflicts, totalFiles = 5, onCancelAll = { cancelClicked = true }, onContinue = {})
                },
            ) {
                shown(label(R.string.conflict_cancel_all))
                ui.onNodeWithText(label(R.string.conflict_cancel_all)).performClick()
                ui.waitForIdle()
                assertTrue(cancelClicked)
            }
        } finally {
            tempRoot.deleteRecursively()
        }
    }

    /**
     * Seeded rows ([TransferManager.seed]) are RAM-only and have no driver: they cover rendering, the
     * filters and Cancel / Cancel all / Clear finished only. Pause/Resume is asserted on an actual
     * export that the manager is running. Its reader is a second device on the same fresh peer, behind
     * [PinBlobGate], so the first blob GET is held at the peer while Pause is pressed. Durable upload rows
     * have no Paused state (the core queue reports the pause as [PolicyBlockReason.Paused]). Only a running
     * export shows Paused, and only at its next chunk boundary ([TransferManager] `checkLive`).
     */
    @Test fun transfersScreenFiltersAndControls() {
        ensureRealVaultUnlocked()
        val args = InstrumentationRegistry.getArguments()
        val url = requireNotNull(args.getString("url"))
        val token = requireNotNull(args.getString("token"))
        val password = requireNotNull(args.getString("password"))
        val savedPolicy = app.settings.transferPolicy.value
        val temp = kotlin.io.path.createTempDirectory(app.cacheDir.toPath(), "parity-transfers-").toFile()
        val payload = kotlin.random.Random(4242).nextBytes(1024 * 1024)
        val exportName = "export_live_${UUID.randomUUID()}.bin"
        app.vault.uploadStream(ROOT_ID, exportName, payload.size.toULong(), 0, source = object : UploadByteSource {
            override fun len() = payload.size.toULong()
            override fun read(offset: ULong, len: UInt) = payload.copyOfRange(offset.toInt(), offset.toInt() + len.toInt())
        })
        val gate = PinBlobGate(url)
        val reader = SsyncVault.open(File(temp, "reader-data").path, File(temp, "reader-cache").path)
        val manager = TransferManager(
            app,
            exportVault = { reader },
            reconcileUploadGrants = {},
            sourceStoreFile = File(temp, "sources"),
            exportStoreDirectory = File(temp, "export-store"),
        )
        val dest = File(temp, "exported.bin").apply { createNewFile() }
        try {
            reader.configure(gate.readerUrl, token, "parity-export-reader")
            reader.unlock_with_password(password)
            reader.sync_now()
            val source = reader.lookupExactChildren(ROOT_ID, exportName).single()
            assertEquals(payload.size.toULong(), source.size)

            manager.seed(
                TransferItem(
                    id = "u1",
                    kind = TransferKind.Upload,
                    displayName = "upload_running.jpg",
                    bytesDone = 50,
                    bytesTotal = 100,
                    status = TransferStatus.Running,
                    speedBps = 2048,
                ),
                TransferItem(
                    id = "u2",
                    kind = TransferKind.Upload,
                    displayName = "upload_done.txt",
                    bytesDone = 200,
                    bytesTotal = 200,
                    status = TransferStatus.Completed,
                ),
                TransferItem(
                    id = "d1",
                    kind = TransferKind.Export,
                    displayName = "download_pending.mp4",
                    bytesDone = 0,
                    bytesTotal = 500,
                    status = TransferStatus.Pending,
                ),
                TransferItem(
                    id = "d2",
                    kind = TransferKind.Export,
                    displayName = "download_failed.pdf",
                    bytesDone = 10,
                    bytesTotal = 100,
                    status = TransferStatus.Failed,
                    issue = R.string.err_network,
                ),
            )

            withContent(
                content = { app, nav, _ -> TransfersScreen(app, nav, manager) },
            ) {
                // The filter chips sit in a LazyRow that is wider than a 320dp screen. A chip past the
                // viewport may be composed by prefetch but not placed, so its semantics bounds are stale
                // and performScrollTo() is a no-op whose click lands on a visible neighbour. Scroll the
                // row by index (same order as TransfersScreen FILTER_LABELS), then require the chip to be
                // the selected one before any row assertion.
                val filterOrder = listOf(
                    R.string.filter_all, R.string.filter_active, R.string.filter_uploads,
                    R.string.filter_downloads, R.string.filter_issues,
                )
                val filterRow = SemanticsMatcher.keyIsDefined(SemanticsProperties.HorizontalScrollAxisRange) and
                    hasScrollToIndexAction()
                val transferList = SemanticsMatcher.keyIsDefined(SemanticsProperties.VerticalScrollAxisRange) and
                    hasScrollToIndexAction()
                fun selectFilter(resId: Int) {
                    ui.onNode(filterRow).performScrollToIndex(filterOrder.indexOf(resId))
                    ui.waitForIdle()
                    ui.onNodeWithText(label(resId)).assertIsDisplayed().performClick()
                    ui.waitForIdle()
                    ui.onNodeWithText(label(resId)).assertIsSelected()
                    // The transfer LazyColumn keeps its keyed anchor across filters (after Issues the
                    // anchor is d2, the last row of All), so start each filter's rows from the top.
                    ui.onNode(transferList).performScrollToIndex(0)
                    ui.waitForIdle()
                }

                // All filter shows every row.
                shown("upload_running.jpg")
                shown("upload_done.txt")
                shown("download_pending.mp4")
                shown("download_failed.pdf")

                // Active filter shows only Running/Pending rows.
                selectFilter(R.string.filter_active)
                shown("upload_running.jpg")
                shown("download_pending.mp4")
                assertFalse(exists(hasText("upload_done.txt")))
                assertFalse(exists(hasText("download_failed.pdf")))

                // Uploads filter.
                selectFilter(R.string.filter_uploads)
                shown("upload_running.jpg")
                shown("upload_done.txt")
                assertFalse(exists(hasText("download_pending.mp4")))
                assertFalse(exists(hasText("download_failed.pdf")))

                // Downloads filter.
                selectFilter(R.string.filter_downloads)
                shown("download_pending.mp4")
                shown("download_failed.pdf")
                assertFalse(exists(hasText("upload_running.jpg")))
                assertFalse(exists(hasText("upload_done.txt")))

                // Issues filter.
                selectFilter(R.string.filter_issues)
                shown("download_failed.pdf")
                shown(label(R.string.err_network))
                assertFalse(exists(hasText("upload_running.jpg")))
                assertFalse(exists(hasText("upload_done.txt")))
                assertFalse(exists(hasText("download_pending.mp4")))

                // Back to All for Pause / Resume / Cancel / Clear controls.
                selectFilter(R.string.filter_all)
                shown("upload_running.jpg")

                // Start an actual export. The first blob GET is held at the peer, so this transfer is
                // running and has not reached its next chunk boundary.
                val owner = app.installation
                gate.arm()
                manager.enqueueExportFile(source, android.net.Uri.fromFile(dest), owner)
                gate.awaitBlob()
                fun live() = manager.items.value.single { it.displayName == exportName }
                ui.waitUntil(10_000) { manager.items.value.any { it.displayName == exportName } }
                val liveId = live().id
                fun rowText(status: Int, done: Long) =
                    "${label(status)} · ${formatBytes(done)} / ${formatBytes(payload.size.toLong())}"
                fun showLive(status: Int, done: Long) {
                    ui.onNode(transferList).performScrollToIndex(manager.shown.value.indexOfFirst { it.id == liveId })
                    waitFor(hasText(rowText(status, done)))
                }
                assertEquals(TransferStatus.Running, live().status)
                showLive(R.string.status_running, 0)
                ui.waitUntil(10_000) { manager.activeCount.value == 3 }

                // Pause: the button and the core policy change at once. The in-flight read is not
                // interrupted, so the row stays Running until the held reply arrives.
                ui.onNodeWithText(label(R.string.transfers_pause)).performClick()
                shown(label(R.string.transfers_resume))
                shown(label(R.string.policy_block_paused))
                assertTrue(manager.isPaused)
                assertEquals(PolicyBlockReason.Paused, manager.policyBlock.value)
                assertEquals(TransferStatus.Running, live().status)

                // Release the held reply. At the chunk boundary the export reports Paused and writes no bytes.
                gate.resume()
                ui.waitUntil(15_000) { live().status == TransferStatus.Paused }
                showLive(R.string.transfers_paused, 0)
                assertEquals(0L, live().bytesDone)
                assertEquals(0L, dest.length())
                assertTrue("Paused stays active", live().active)
                ui.waitUntil(10_000) { manager.activeCount.value == 3 }

                // Resume: the same export continues and finishes with the source bytes.
                ui.onNodeWithText(label(R.string.transfers_resume)).performClick()
                shown(label(R.string.transfers_pause))
                assertFalse(manager.isPaused)
                ui.waitUntil(30_000) { live().status == TransferStatus.Completed }
                showLive(R.string.status_completed, payload.size.toLong())
                ui.waitUntil(10_000) { !exists(hasText(label(R.string.policy_block_paused))) }
                assertTrue("Export must publish the source bytes", payload.contentEquals(dest.readBytes()))
                ui.waitUntil(10_000) { manager.activeCount.value == 2 }
                inst.sendStatus(2, android.os.Bundle().apply {
                    putString("transferPauseTrace", "export=${payload.size}B held->Pause->Running, release->Paused@0B, Resume->Completed")
                })

                // Cancel single active row, then Cancel all remaining active rows.
                ui.onNode(transferList).performScrollToIndex(0)
                ui.waitForIdle()
                ui.onAllNodes(hasText(label(R.string.cancel)) and hasClickAction())[0].performClick()
                ui.waitUntil(10_000) { manager.activeCount.value == 1 }

                ui.onNodeWithText(label(R.string.transfers_cancel_all)).performClick()
                ui.waitUntil(10_000) { manager.activeCount.value == 0 }
                assertTrue(manager.items.value.none { it.active })

                // Clear finished removes all completed/failed/cancelled items.
                ui.onNodeWithText(label(R.string.transfers_clear_finished)).performClick()
                shown(label(R.string.transfers_empty))
                assertTrue(manager.items.value.isEmpty())
            }
        } finally {
            gate.resume()
            manager.clearOnLock()
            app.settings.saveTransferPolicy(savedPolicy)
            gate.close()
            reader.lock()
            temp.deleteRecursively()
        }
    }

    /**
     * Offline counterpart of [transfersScreenFiltersAndControls] on a [FakeVault] window: seeded RAM rows
     * only, no peer, no export. Covers the filter chips, per-row Cancel, Cancel all and Clear finished.
     * Pause/Resume persist through the real core and are only checked for enablement here; the live
     * Pause -> Paused@0B -> Resume -> Completed export stays with the real-peer test.
     */
    @Test fun transfersScreenFiltersAndControlsOffline() {
        val (fake, tempRoot) = newFakeVault()
        val manager = TransferManager(
            app,
            exportVault = { fake },
            reconcileUploadGrants = {},
            sourceStoreFile = File(tempRoot, "sources"),
            exportStoreDirectory = File(tempRoot, "export-store"),
        )
        val issue = R.string.err_no_space
        val rows = listOf(
            TransferItem("o1", TransferKind.Upload, "offline_up_running.jpg", 50, 100, TransferStatus.Running, speedBps = 2048),
            TransferItem("o2", TransferKind.Upload, "offline_up_done.txt", 200, 200, TransferStatus.Completed),
            TransferItem("o3", TransferKind.Export, "offline_down_pending.mp4", 0, 500, TransferStatus.Pending),
            TransferItem("o4", TransferKind.Export, "offline_down_failed.pdf", 10, 100, TransferStatus.Failed, issue = issue),
            TransferItem("o5", TransferKind.Export, "offline_down_paused.bin", 30, 300, TransferStatus.Paused),
            TransferItem("o6", TransferKind.Upload, "offline_up_cancelled.zip", 5, 50, TransferStatus.Cancelled),
        )
        val names = rows.associate { it.id to it.displayName }
        fun status(id: String) = manager.items.value.single { it.id == id }.status
        try {
            manager.seed(*rows.toTypedArray())
            withContent(fake, { a, nav, _ -> TransfersScreen(a, nav, manager) }) {
                val filterOrder = listOf(
                    R.string.filter_all, R.string.filter_active, R.string.filter_uploads,
                    R.string.filter_downloads, R.string.filter_issues,
                )
                val filterRow = SemanticsMatcher.keyIsDefined(SemanticsProperties.HorizontalScrollAxisRange) and
                    hasScrollToIndexAction()
                val transferList = SemanticsMatcher.keyIsDefined(SemanticsProperties.VerticalScrollAxisRange) and
                    hasScrollToIndexAction()
                fun button(id: Int) = ui.onNode(hasText(label(id)) and hasClickAction())
                fun expectRows(vararg ids: String) {
                    ui.waitUntil(10_000) { manager.shown.value.map { it.id } == ids.toList() }
                    for (id in ids) {
                        ui.onNode(transferList).performScrollToNode(hasText(names.getValue(id)))
                        waitFor(hasText(names.getValue(id)))
                    }
                    for (id in names.keys - ids.toSet()) assertFalse(id, exists(hasText(names.getValue(id))))
                    if (ids.isNotEmpty()) ui.onNode(transferList).performScrollToIndex(0)
                    ui.waitForIdle()
                }
                fun selectFilter(resId: Int) {
                    ui.onNode(filterRow).performScrollToIndex(filterOrder.indexOf(resId))
                    ui.waitForIdle()
                    ui.onNodeWithText(label(resId)).assertIsDisplayed().performClick()
                    ui.waitForIdle()
                    ui.onNodeWithText(label(resId)).assertIsSelected()
                    for (other in filterOrder - resId) {
                        ui.onNode(filterRow).performScrollToIndex(filterOrder.indexOf(other))
                        ui.waitForIdle()
                        ui.onNodeWithText(label(other)).assertIsNotSelected()
                    }
                    ui.onNode(filterRow).performScrollToIndex(filterOrder.indexOf(resId))
                    ui.waitForIdle()
                }

                ui.onNodeWithText(label(R.string.filter_all)).assertIsSelected()
                expectRows("o1", "o2", "o3", "o4", "o5", "o6")

                // Active = Pending, Running and Paused; Paused counts as active.
                selectFilter(R.string.filter_active)
                expectRows("o1", "o3", "o5")

                selectFilter(R.string.filter_uploads)
                expectRows("o1", "o2", "o6")
                assertFalse(exists(hasText(label(issue))))

                selectFilter(R.string.filter_downloads)
                expectRows("o3", "o4", "o5")

                // Issues = Failed or carrying an issue; a plain Cancelled row is not an issue.
                selectFilter(R.string.filter_issues)
                expectRows("o4")
                waitFor(hasText(label(issue)))

                selectFilter(R.string.filter_all)
                expectRows("o1", "o2", "o3", "o4", "o5", "o6")
                assertFalse(exists(hasText(label(R.string.transfers_empty))))

                // Pause/Resume go through the real core; offline only their enablement is checked.
                button(R.string.transfers_pause).assertIsEnabled()
                button(R.string.transfers_cancel_all).assertIsEnabled()
                button(R.string.transfers_stop_pending).assertIsEnabled()
                button(R.string.transfers_clear_finished).assertIsEnabled()
                assertEquals(3, manager.activeCount.value)

                // Per-row Cancel on the first active row (o1) touches only that row.
                ui.onAllNodes(hasText(label(R.string.cancel)) and hasClickAction())[0].performClick()
                ui.waitUntil(10_000) { status("o1") == TransferStatus.Cancelled }
                ui.waitUntil(10_000) { manager.activeCount.value == 2 }
                assertEquals(TransferStatus.Pending, status("o3"))
                assertEquals(TransferStatus.Paused, status("o5"))
                assertEquals(TransferStatus.Completed, status("o2"))

                // The cancelled row leaves Active and is still listed under All.
                selectFilter(R.string.filter_active)
                expectRows("o3", "o5")
                selectFilter(R.string.filter_all)

                // Cancel all ends the remaining active rows; finished rows keep their state and issue.
                button(R.string.transfers_cancel_all).performClick()
                ui.waitUntil(10_000) { manager.activeCount.value == 0 }
                assertEquals(TransferStatus.Cancelled, status("o3"))
                assertEquals(TransferStatus.Cancelled, status("o5"))
                assertEquals(TransferStatus.Completed, status("o2"))
                assertEquals(TransferStatus.Failed, status("o4"))
                assertEquals(issue, manager.items.value.single { it.id == "o4" }.issue)
                assertEquals(6, manager.items.value.size)
                ui.waitUntil(10_000) { exists(hasText(label(R.string.transfers_cancel_all)) and isNotEnabled()) }
                ui.waitUntil(10_000) { exists(hasText(label(R.string.transfers_pause)) and isNotEnabled()) }
                ui.waitUntil(10_000) { exists(hasText(label(R.string.transfers_stop_pending)) and isNotEnabled()) }
                assertFalse(manager.isPaused)

                // A filter with no rows shows the empty state while the rows still exist.
                selectFilter(R.string.filter_active)
                expectRows()
                waitFor(hasText(label(R.string.transfers_empty)))
                selectFilter(R.string.filter_all)
                expectRows("o1", "o2", "o3", "o4", "o5", "o6")

                // Clear finished drops every non-active row.
                button(R.string.transfers_clear_finished).performClick()
                ui.waitUntil(10_000) { manager.items.value.isEmpty() }
                waitFor(hasText(label(R.string.transfers_empty)))
                ui.waitUntil(10_000) { exists(hasText(label(R.string.transfers_clear_finished)) and isNotEnabled()) }
                for (name in names.values) assertFalse(name, exists(hasText(name)))
            }
        } finally {
            manager.clearOnLock()
            tempRoot.deleteRecursively()
        }
    }

    /** Stop pending cancels only unstarted rows; running and finished rows keep their state. */
    @Test fun transfersScreenStopPendingKeepsActiveAndFinishedRows() {
        val manager = TransferManager(app)
        try {
            manager.seed(
                TransferItem(
                    id = "u1",
                    kind = TransferKind.Upload,
                    displayName = "stop_running.jpg",
                    bytesDone = 50,
                    bytesTotal = 100,
                    status = TransferStatus.Running,
                ),
                TransferItem(
                    id = "u2",
                    kind = TransferKind.Upload,
                    displayName = "stop_done.txt",
                    bytesDone = 200,
                    bytesTotal = 200,
                    status = TransferStatus.Completed,
                ),
                TransferItem(
                    id = "d1",
                    kind = TransferKind.Export,
                    displayName = "stop_pending.mp4",
                    bytesDone = 0,
                    bytesTotal = 500,
                    status = TransferStatus.Pending,
                ),
            )

            withContent(
                content = { app, nav, _ -> TransfersScreen(app, nav, manager) },
            ) {
                shown("stop_running.jpg")
                shown("stop_done.txt")
                shown("stop_pending.mp4")
                val stop = ui.onNodeWithText(label(R.string.transfers_stop_pending))
                stop.assertIsDisplayed().assertIsEnabled().performClick()
                ui.waitUntil(10_000) { manager.items.value.first { it.id == "d1" }.status == TransferStatus.Cancelled }

                assertEquals(TransferStatus.Running, manager.items.value.first { it.id == "u1" }.status)
                assertEquals(TransferStatus.Completed, manager.items.value.first { it.id == "u2" }.status)
                assertEquals(3, manager.items.value.size)
                shown("stop_running.jpg")
                shown("stop_done.txt")
                shown("stop_pending.mp4")

                // Nothing is left to stop: no pending row and no open admission.
                assertFalse(manager.admitting.value)
                ui.waitUntil(10_000) { exists(hasText(label(R.string.transfers_stop_pending)) and isNotEnabled()) }
                ui.onNodeWithText(label(R.string.transfers_cancel_all)).assertIsEnabled()
            }
        } finally {
            manager.clearOnLock()
        }
    }

    @Test fun viewerScreenAndLightboxZeroTempFiles() {
        val (fake, tempRoot) = newFakeVault()
        try {
            val pics = fake.lookupExactChildren(ROOT_ID, "ภาพถ่าย").single()
            val imageNode = fake.lookupExactChildren(pics.id, "TOP_0001.jpg").single()
            val docs = fake.lookupExactChildren(ROOT_ID, "เอกสาร").single()
            val pdfNode = fake.lookupExactChildren(docs.id, "รายงาน ประจำปี.pdf").single()
            val audioNode = fake.lookupExactChildren(docs.id, "บันทึกเสียง.wav").single()
            val textNode = fake.lookupExactChildren(docs.id, "notes.txt").single()

            // MainActivity opens the sandbox vault asynchronously. Include its startup lock
            // files in the baseline, rather than excluding any path from the viewer check.
            app.vault.state()
            val before = snapshotFiles(app.filesDir, app.cacheDir, app.noBackupFilesDir)
            var currentNode by mutableStateOf<Node?>(imageNode)

            withContent(
                fake = fake,
                content = { app, nav, _ ->
                    currentNode?.let { node ->
                        key(node.id) {
                            ViewerScreen(app, nav, node.id, SortKey.Name, false, 0)
                        }
                    }
                },
            ) {
                // 1. Image (ZoomableImage via Coil + VaultImageFetcher).
                waitFor(hasContentDescription(imageNode.display_name))

                // 2. PDF (PdfPage via PdfDocumentHolder + StorageManager proxy FD, zero temp files).
                ui.runOnUiThread { currentNode = pdfNode }
                waitFor(hasText(pdfNode.display_name, substring = true))
                val spinner = hasProgressBarRangeInfo(ProgressBarRangeInfo.Indeterminate)
                ui.waitUntil(30_000) { !exists(spinner) }
                assertFalse("PDF viewer reported an error", exists(hasText(label(R.string.media_failed))))
                PdfDocumentHolder(app, fake.open_file(pdfNode.id)).use { holder ->
                    assertEquals(1, holder.pageCount)
                    holder.openPage(0).use { page ->
                        assertEquals(612, page.width)
                        assertEquals(792, page.height)
                    }
                }

                // 3. Audio (AudioPlaceholder + ExoPlayer over VaultDataSource reading sampleWav).
                ui.runOnUiThread { currentNode = audioNode }
                shown("♪")
                shown(audioNode.display_name)
                shown(formatDuration(audioNode.duration_ms.toLong()))
                ui.waitUntil(30_000) {
                    ui.runOnUiThread {
                        val player = ui.activity.window.decorView.players().singleOrNull()?.player as? ExoPlayer
                        player != null && player.playbackState == Player.STATE_READY && player.playerError == null
                    }
                }

                // 4. Text (TextPage reading notes.txt in memory).
                ui.runOnUiThread { currentNode = textNode }
                waitFor(hasText("สวัสดี sSync", substring = true))

                // Unmount viewer so PdfDocumentHolder & ExoPlayer release before checking disk.
                ui.runOnUiThread { currentNode = null }
                ui.waitForIdle()
            }

            val after = snapshotFiles(app.filesDir, app.cacheDir, app.noBackupFilesDir)
            assertEquals(
                "Viewing image/PDF/audio/text must write zero temporary decrypted files",
                emptySet<String>(),
                after - before,
            )
        } finally {
            tempRoot.deleteRecursively()
        }
    }

    @Test fun storageSecurityAndChangePasswordScreens() {
        val (fake, tempRoot) = newFakeVault()
        val settings = app.settings
        val savedMobile = settings.allowMobileData
        val savedBandwidth = settings.bandwidth.value
        val savedAutoLock = settings.autoLockSeconds
        val savedBiometric = settings.biometricEnabled
        val savedMinFree = settings.minFreeBytes
        val savedPaused = settings.pausedForSpace
        // Asymmetric saved pair: no preset matches, so no chip may look selected and the custom pair is shown.
        val custom = TransferBandwidth(BandwidthPreset.MiB5.bandwidth.uploadBps, BandwidthPreset.MiB10.bandwidth.downloadBps)
        try {
            settings.saveBandwidth(custom)
            withContent(
                fake = fake,
                content = { app, nav, _ ->
                    NavHost(nav, startDestination = Routes.STORAGE) {
                        composable(Routes.STORAGE) { StorageScreen(app, nav) }
                        composable(Routes.VAULT_SECURITY) { VaultSecurityScreen(app, nav) }
                        composable(Routes.CHANGE_PASSWORD) { ChangePasswordScreen(app, nav) }
                        composable(Routes.TRANSFERS) { TransfersScreen(app, nav) }
                    }
                },
            ) {
                // 1. StorageScreen: On Server stats card and separate transfer policy controls.
                shown(label(R.string.storage_title))
                shown(label(R.string.server_card))
                shown(app.getString(R.string.server_version, "demo-1.0.0"))
                waitFor(hasText(label(R.string.server_vault_bytes), substring = true))
                waitFor(hasText(label(R.string.server_blob_count), substring = true))
                waitFor(hasText(label(R.string.server_disk_free), substring = true))
                waitFor(hasText(label(R.string.server_last_scrub), substring = true))

                ui.onAllNodes(isToggleable() and hasContentDescription(label(R.string.settings_mobile))).assertCountEquals(1)
                ui.onNode(isToggleable() and hasContentDescription(label(R.string.settings_mobile)))
                    .performScrollTo().assertIsDisplayed()
                ui.onNodeWithTag("pin-mobile-data").performScrollTo().assertIsDisplayed()
                ui.onNodeWithTag("transfer-wifi-lan").performScrollTo().assertIsDisplayed()

                // Compression and delta are real core-persisted switches (default on).
                for (toggle in WriterToggle.entries) {
                    ui.onNodeWithText(label(toggle.title)).performScrollTo().assertIsDisplayed()
                    ui.onNodeWithText(label(toggle.explanation)).performScrollTo().assertIsDisplayed()
                    ui.waitUntil(10_000) { exists(hasTestTag(toggle.tag) and isOn() and !isNotEnabled()) }
                }
                ui.onNodeWithTag(WriterToggle.Delta.tag).performScrollTo().performClick()
                ui.waitUntil(10_000) { !fake.writerOptions().delta }
                ui.waitUntil(10_000) { exists(hasTestTag(WriterToggle.Delta.tag) and isOff() and !isNotEnabled()) }
                assertEquals(WriterSettings(compression = true, delta = false), fake.writerOptions())
                fun chipLabel(p: BandwidthPreset) = when (p) {
                    BandwidthPreset.Unlimited -> label(R.string.bandwidth_unlimited)
                    else -> app.getString(R.string.bandwidth_mib_per_second, p.mibPerSecond)
                }
                val customText = app.getString(
                    R.string.bandwidth_custom,
                    app.getString(R.string.bandwidth_mib_per_second, 5),
                    app.getString(R.string.bandwidth_mib_per_second, 10),
                )
                ui.onNodeWithText(customText).performScrollTo().assertIsDisplayed()
                for (p in BandwidthPreset.entries) ui.onNode(hasText(chipLabel(p)) and hasClickAction()).assertIsNotSelected()
                val preset = BandwidthPreset.MiB25
                val chip = ui.onNode(hasText(chipLabel(preset)) and hasClickAction())
                chip.performScrollTo().assertIsEnabled().performClick()
                ui.waitUntil(10_000) { settings.bandwidth.value == preset.bandwidth }
                chip.assertIsSelected()
                ui.waitUntil(10_000) { !exists(hasText(customText)) }
                for (p in BandwidthPreset.entries - preset) ui.onNode(hasText(chipLabel(p)) and hasClickAction()).assertIsNotSelected()
                assertEquals(preset.bandwidth, PrefsSettings(app).bandwidth.value)

                // Navigate to VaultSecurityScreen.
                ui.onNodeWithText(label(R.string.vault_security_title)).performScrollTo().performClick()

                // 2. VaultSecurityScreen: Biometric row + Auto-Lock choices.
                shown(label(R.string.vault_security_title))
                shown(label(R.string.biometric_unlock))
                shown(label(R.string.auto_lock))
                ui.onNodeWithText(app.getString(R.string.auto_lock_minutes, 5)).performScrollTo().performClick()
                ui.waitForIdle()
                assertEquals(300L, app.settings.autoLockSeconds)
                ui.onNodeWithText(label(R.string.auto_lock_off)).performScrollTo().performClick()
                ui.waitForIdle()
                assertEquals(0L, app.settings.autoLockSeconds)

                // Navigate to ChangePasswordScreen.
                ui.onNodeWithText(label(R.string.change_password_title)).performScrollTo().performClick()

                // 3. ChangePasswordScreen UI validation + successful submission against FakeVault.
                shown(label(R.string.change_password_title))
                shown(label(R.string.unlock_recovery))
                val submitBtn = hasText(label(R.string.change_password_action)) and hasClickAction()
                ui.onNode(submitBtn).performScrollTo().assertIsNotEnabled()

                val fields = ui.onAllNodes(hasSetTextAction())
                fields.assertCountEquals(3)

                // Too short (< MIN_PASSWORD).
                fields[0].performTextReplacement(FakeVault.PASSWORD)
                fields[1].performTextReplacement("short")
                fields[2].performTextReplacement("short")
                shown(app.getString(R.string.password_too_short, MIN_PASSWORD))
                ui.onNode(submitBtn).performScrollTo().assertIsNotEnabled()

                // Mismatch.
                fields[1].performTextReplacement("new strong password")
                fields[2].performTextReplacement("different password")
                shown(label(R.string.password_mismatch))
                ui.onNode(submitBtn).performScrollTo().assertIsNotEnabled()

                // Same as current password.
                fields[1].performTextReplacement(FakeVault.PASSWORD)
                fields[2].performTextReplacement(FakeVault.PASSWORD)
                shown(label(R.string.password_same))
                ui.onNode(submitBtn).performScrollTo().assertIsNotEnabled()

                // Valid new password -> enabled -> succeeds.
                fields[1].performTextReplacement("brand new strong pass")
                fields[2].performTextReplacement("brand new strong pass")
                ui.waitUntil(10_000) { exists(submitBtn and !isNotEnabled()) }
                ui.onNode(submitBtn).performScrollTo().performClick()
                shown(label(R.string.change_password_done))
            }
        } finally {
            settings.allowMobileData = savedMobile
            settings.saveBandwidth(savedBandwidth)
            settings.autoLockSeconds = savedAutoLock
            settings.biometricEnabled = savedBiometric
            settings.saveReserve(savedMinFree)
            settings.pausedForSpace = savedPaused
            tempRoot.deleteRecursively()
        }
    }
}
