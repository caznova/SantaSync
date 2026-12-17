package io.acaz.ssync

import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.lifecycle.Lifecycle
import androidx.test.platform.app.InstrumentationRegistry
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.joinAll
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test

/** Independent submitted controls, two native errors, no visible submitting page at completion. */
class IndependentCommandResultsTest {
    @get:Rule val ui = createAndroidComposeRule<MainActivity>()

    @Test fun independentFailuresBothReachTheReplacement() {
        val app = ui.activity.application as VaultApp
        val readers = app.readers
        val owner = readers.owner
        ui.waitUntil(90_000) { ui.onAllNodesWithText(DeviceTest.PAGES).fetchSemanticsNodes().isNotEmpty() }
        val editor = SetupViewModel(readers.index, app.gate)
        val browser = readers.browser(ROOT_ID)
        // A row that is no longer in the index when its pin action enters the core.
        val gone = readers.index.search(DeviceTest.PAGES, 0u, 2u).single().copy(id = "f".repeat(32), pin = PinState.None)
        val url = InstrumentationRegistry.getArguments().getString("url")!!
        val finish = CountDownLatch(1)
        suspend fun waitForReplacement() = withContext(Dispatchers.IO) { check(finish.await(90, TimeUnit.SECONDS)) }
        val pin = app.command(owner, WindowAction.Pin) { waitForReplacement(); browser.togglePin(gone) }
        val connect = app.command(owner, WindowAction.Connect) { waitForReplacement(); editor.connect(url, "A".repeat(32), "refused") }
        try {
            ui.activityRule.scenario.moveToState(Lifecycle.State.CREATED)
            ui.activityRule.scenario.recreate()
        } finally { finish.countDown() }
        runBlocking { kotlinx.coroutines.withTimeout(90_000) { joinAll(pin, connect) } }
        ui.activityRule.scenario.moveToState(Lifecycle.State.RESUMED)
        fun shown(id: Int) = ui.onAllNodesWithText(app.getString(id)).fetchSemanticsNodes().isNotEmpty()
        ui.waitUntil(60_000) { shown(R.string.menu) }
        assertTrue("replacement lost an independent command error: missing=${shown(R.string.err_not_found)}, auth=${shown(R.string.err_unauthorized)}",
            shown(R.string.err_not_found) && shown(R.string.err_unauthorized))
    }
}
