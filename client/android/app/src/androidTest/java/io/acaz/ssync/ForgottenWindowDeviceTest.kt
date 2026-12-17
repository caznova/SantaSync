package io.acaz.ssync

import androidx.compose.ui.test.junit4.v2.createEmptyComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.test.core.app.ActivityScenario
import androidx.test.platform.app.InstrumentationRegistry
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import kotlin.coroutines.CoroutineContext
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test

/** Start with pm-cleared disposable test storage (no setup or pre-existing vault). */
class ForgottenWindowDeviceTest {
    @get:Rule val ui = createEmptyComposeRule()

    @Test fun aForgottenOpenErrorIsNotRenderedOnFreshSetup() {
        val app = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext as VaultApp
        val dir = app.filesDir.resolve("vault")
        check(!dir.resolve("store.db").exists() && !dir.resolve("header").exists())
        dir.mkdirs()
        // A real, documented local-open error. Remove only our own empty sentinel.
        val sentinel = dir.resolve("index.sqlite")
        check(sentinel.createNewFile())
        val queue = LinkedBlockingQueue<Runnable>()
        val window = CoroutineScope(SupervisorJob() + object : CoroutineDispatcher() {
            override fun dispatch(context: CoroutineContext, block: Runnable) { queue.add(block) }
        })
        try {
            val old = AppViewModel(app.gate, Dispatchers.IO, window)
            val refresh = old.launch { old.refresh() }
            fun next() = requireNotNull(queue.poll(30, TimeUnit.SECONDS))
            next().run()
            val delivery = next()
            val failure = requireNotNull(old.error.value)
            check(sentinel.delete())
            app.gate.reset()
            assertEquals(VaultState.NotConfigured, app.gate.state.value)
            assertNull(app.gate.error.value)
            window.cancel()
            delivery.run()
            assertTrue(refresh.isCompleted)
            ActivityScenario.launch(MainActivity::class.java).use {
                fun visible(text: String) = ui.onAllNodesWithText(text).fetchSemanticsNodes().isNotEmpty()
                ui.waitUntil(90_000) { visible(app.getString(R.string.setup_title)) }
                ui.waitForIdle()
                assertFalse("fresh setup rendered the pre-Forget open error", visible(app.getString(failure.messageId())))
            }
        } finally { window.cancel() }
    }
}
