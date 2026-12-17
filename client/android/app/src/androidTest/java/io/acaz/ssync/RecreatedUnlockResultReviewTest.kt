package io.acaz.ssync

import androidx.compose.ui.test.hasSetTextAction
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performTextReplacement
import androidx.lifecycle.ViewModelProvider
import kotlinx.coroutines.Job
import kotlinx.coroutines.joinAll
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test

class RecreatedUnlockResultReviewTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

    @Test fun wrongPasswordStillReachesWindowRecreatedDuringUnlock() {
        val app = ui.activity.application as VaultApp
        app.gate.lock()
        val unlock = app.getString(R.string.unlock_action)
        val prompt = app.getString(R.string.unlock_title)
        val error = app.getString(R.string.err_wrong_password)
        fun shown(text: String) = ui.onAllNodesWithText(text).fetchSemanticsNodes().isNotEmpty()
        ui.waitUntil(60_000) { shown(prompt) && shown(unlock) }
        fun setup() = ui.runOnUiThread { ViewModelProvider(ui.activity)[SetupViewModel::class.java] }
        val old = setup()
        val submitted = synchronized(app.gate) {
            ui.onNode(hasSetTextAction()).performTextReplacement("deliberately wrong")
            // The process-lifetime auto-lock watchdog is also a child of this scope.
            val scope = app.gate.commands.coroutineContext[Job]!!
            val existing = scope.children.toSet()
            ui.onNodeWithText(unlock).performClick()
            ui.waitUntil(30_000) { old.ui.value.busy }
            val accepted = scope.children.filterNot { it in existing }.toList()
            assertTrue(accepted.isNotEmpty())
            ui.activityRule.scenario.recreate()
            accepted
        }
        runBlocking { withTimeout(90_000) { submitted.joinAll() } }
        ui.waitUntil(60_000) { shown(prompt) && shown(unlock) }
        assertNotSame(old, setup())
        assertEquals(VaultState.Locked, app.vault.state())
        ui.waitForIdle()
        assertTrue("completed unlock error never reached recreated window; oldModelError=${old.ui.value.error?.javaClass?.simpleName}", shown(error))
    }
}
