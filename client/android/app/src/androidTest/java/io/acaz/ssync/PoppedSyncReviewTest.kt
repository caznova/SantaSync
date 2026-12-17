package io.acaz.ssync

import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.viewmodel.initializer
import androidx.lifecycle.viewmodel.viewModelFactory
import androidx.test.platform.app.InstrumentationRegistry
import androidx.work.WorkManager
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.*
import org.junit.Test

/** Fixture: sync the phone, then import a child named Cedar-later-730a.txt into an existing folder on the writer. */
class PoppedSyncReviewTest {
    @Test fun leavingBrowserDuringSyncStillSchedulesChangedPins() = runBlocking {
        val inst = InstrumentationRegistry.getInstrumentation()
        val app = inst.targetContext.applicationContext as VaultApp
        assertEquals(VaultState.Unlocked, app.gate.resolve())
        val readers = app.readers
        val index = readers.index
        val marker = "Cedar-later-730a.txt"
        assertTrue(index.search(marker, 0u, 2u).isEmpty())
        val parent = index.search("Cedar-pages-730a", 0u, 2u).single()
        index.set_pinned(parent.id, true)
        val wm = WorkManager.getInstance(app)
        Jobs.cancelTransfers(app)
        val previous = wm.getWorkInfosForUniqueWork(Jobs.PINS).get().mapTo(mutableSetOf()) { it.id }
        val store = ViewModelStore()
        lateinit var browser: BrowserViewModel
        inst.runOnMainSync {
            browser = ViewModelProvider.create(store, viewModelFactory {
                initializer { readers.browser(parent.id) }
            })[BrowserViewModel::class]
        }
        // Hold only publication. The writer delta has committed, but the real pull-to-refresh
        // command cannot yet enqueue anything. Pop its store before allowing the handoff.
        val refresh = synchronized(readers.owner) {
            val command = readers.refresh(browser)
            try {
                runBlocking { withTimeout(90_000) {
                    while (index.search(marker, 0u, 1u).isEmpty()) delay(20)
                } }
                assertEquals(PinState.Inherited, index.search(marker, 0u, 1u).single().pin)
            } finally { inst.runOnMainSync { store.clear() } }
            command
        }
        refresh.join()
        val accepted = kotlinx.coroutines.withTimeoutOrNull(90_000) {
            wm.getWorkInfosForUniqueWorkFlow(Jobs.PINS).first { work -> work.any { it.id !in previous } }
        }
        assertNotNull("changed sync committed a new pinned child but lost its enqueue on leaving the screen", accepted)
    }
}
