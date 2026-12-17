package io.acaz.ssync

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.atomic.AtomicInteger

/**
 * Review w5/r-app: each test states a rule from README / CLIENT_API.md / FORMAT.md and fails while the defect exists.
 * See /Users/acaz/work/sSync-client-work/w5/r-app.md for the findings.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class ReviewFindingsTest {
    private class Counting(val v: SsyncVault) : SsyncVault by v {
        val listCalls = AtomicInteger()
        var maxLimit = 0u
        override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt): List<Node> {
            listCalls.incrementAndGet()
            if (limit > maxLimit) maxLimit = limit
            return v.list_children(parent_id, sort, descending, offset, limit)
        }
    }

    /** MUST-FIX 1: opening one photo must not page through the whole folder (500,000 siblings in production). */
    @Test fun viewerDoesNotLoadEverySibling() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val base = fake()
        val big = base.child(ROOT_ID, FakeVault.BIG_FOLDER)
        val first = base.list_children(big.id, SortKey.Name, false, 0u, 1u).single()
        val v = Counting(base)
        val m = ViewerViewModel(v, first.id, SortKey.Name, false, d, kotlinx.coroutines.CoroutineScope(d))
        m.load()
        assertEquals(first.id, m.ui.value.items[m.ui.value.start].id)
        assertTrue("viewer issued ${v.listCalls.get()} list_children calls", v.listCalls.get() <= 2)
        assertTrue("viewer holds ${m.ui.value.items.size} nodes", m.ui.value.items.size <= 2 * PAGE_SIZE)
    }

    /** MUST-FIX 2: one pin toggle after scrolling re-lists the whole loaded prefix in one native call. */
    @Test fun pinToggleDoesNotRelistEverythingLoaded() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val base = fake()
        val big = base.child(ROOT_ID, FakeVault.BIG_FOLDER)
        val v = Counting(base)
        val m = BrowserViewModel(v, big.id, d, kotlinx.coroutines.CoroutineScope(d))
        m.load()
        while (!m.ui.value.endReached) m.loadMore()
        v.maxLimit = 0u
        m.togglePin(m.ui.value.items.last())
        assertTrue("one pin toggle asked for ${v.maxLimit} rows", v.maxLimit <= PAGE_SIZE.toUInt())
    }

    /** MUST-FIX 7: Lock that fails to erase the wrapped key must not leave an automatic unlock behind. */
    @Test fun failedEraseOnLockMustNotAllowSilentUnlock() {
        val v = fake()
        var keystoreDown = false
        val keys = object : SessionKeyStore {
            var stored: ByteArray? = null
            override fun save(key: ByteArray) { stored = key.copyOf() }
            override fun load(): ByteArray? = stored?.copyOf()
            override fun clear() {
                if (keystoreDown) throw java.security.KeyStoreException("keystore unavailable")
                stored = null
            }
        }
        val gate = SessionGate(v, keys)
        gate.remember()
        keystoreDown = true
        val lockFailed = runCatching { gate.lock() }.exceptionOrNull()
        assertNotNull(lockFailed)
        assertEquals(VaultState.Locked, v.state())
        keystoreDown = false
        // Next start: the user pressed Lock, so the password must be asked for.
        assertEquals(VaultState.Locked, gate.resolve())
    }

    /** MUST-FIX 7 (second path): a Keystore error escapes AppViewModel as a non-SsyncError (crash in the UI scope). */
    @Test fun keystoreErrorOnStartIsHandled() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = fake().also { it.lock() }
        val keys = object : SessionKeyStore {
            override fun save(key: ByteArray) {}
            override fun load(): ByteArray? = throw java.security.ProviderException("Keystore operation failed")
            override fun clear() {}
        }
        val m = AppViewModel(SessionGate(v, keys), d, kotlinx.coroutines.CoroutineScope(d))
        val e = runCatching { m.refresh() }.exceptionOrNull()
        assertNull("refresh threw $e", e)
        assertEquals(VaultState.Locked, m.state.value)
    }

    /** MUST-FIX 7 (third path): a Keystore failure while saving after a password unlock escapes the setup screen. */
    @Test fun keystoreErrorAfterPasswordUnlockIsHandled() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = FakeVault(tmp(), tmp()).also { it.configure("http://x", FakeVault.SERVER_TOKEN, "phone") }
        val keys = object : SessionKeyStore {
            override fun save(key: ByteArray) = throw java.security.ProviderException("Keystore operation failed")
            override fun load(): ByteArray? = null
            override fun clear() {}
        }
        val m = SetupViewModel(v, SessionGate(v, keys), d, kotlinx.coroutines.CoroutineScope(d))
        m.start()
        val e = runCatching { m.unlock(FakeVault.PASSWORD, false) }.exceptionOrNull()
        assertNull("unlock threw $e out of the view model", e)
        assertFalse(m.ui.value.busy)
    }

    /** SHOULD-FIX: CLIENT_API §3 evicts only when free space falls below the setting; nothing to download -> Done. */
    @Test fun completePinsAboveThresholdNeitherEvictNorPause() {
        val v = fake()
        val docs = v.child(ROOT_ID, "เอกสาร")
        val notes = v.child(docs.id, "notes.txt")
        v.set_pinned(docs.id, true)
        v.pin_download_step(1_000_000_000u)
        val cached = v.child(ROOT_ID, "readme.txt")
        v.read_file(cached.id, 0u, 100u)
        val cacheBefore = v.storage_stats().cache_bytes
        assertTrue(cacheBefore > 0u)
        assertTrue(v.list_pins(0u, 1000u).all { it.local_bytes == it.total_bytes })
        val settings = MemorySettings(minFreeBytes = GIB)
        val free = GIB + MIB // above the user's reserve
        val out = PinDownloadRunner(DownloadGuard(v, settings), settings).run()
        assertEquals(cacheBefore, v.storage_stats().cache_bytes)
        assertFalse(settings.pausedForSpace)
        assertEquals(PinRunOutcome.Done, out)
        assertNotNull(notes)
    }

    /** SHOULD-FIX: a sync that rejected records must not look exactly like a clean no-op sync. */
    @Test fun rejectedRecordsAreVisible() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val base = fake()
        val v = object : SsyncVault by base {
            override fun sync_now() = SyncResult(7u, 0u, 1u, false)
        }
        val clean = object : SsyncVault by base {
            override fun sync_now() = SyncResult(7u, 0u, 0u, false)
        }
        val a = BrowserViewModel(v, ROOT_ID, d, kotlinx.coroutines.CoroutineScope(d)).apply { load(); sync() }
        val b = BrowserViewModel(clean, ROOT_ID, d, kotlinx.coroutines.CoroutineScope(d)).apply { load(); sync() }
        assertNotEquals(b.ui.value, a.ui.value)
    }

    /** SHOULD-FIX: a failed open is not "not configured"; the user must see the error, not the Connect form. */
    @Test fun openErrorIsNotShownAsFirstRun() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val base = fake()
        val v = object : SsyncVault by base {
            override fun state(): VaultState = throw SsyncError.Io("legacy index.sqlite present")
        }
        val m = SetupViewModel(v, SessionGate(v, MemorySessionKeyStore()), d, kotlinx.coroutines.CoroutineScope(d))
        m.start()
        assertNotNull("open error was swallowed; step=${m.ui.value.step}", m.ui.value.error)
    }

    /** SHOULD-FIX: a failed Clear cache must stay on screen; the reload after it erases the error. */
    @Test fun clearCacheErrorIsNotErasedByReload() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = fake { if (it == "clear_cache") SsyncError.Io("disk") else null }
        val m = StorageViewModel(v, MemorySettings(), { 0 }, d, kotlinx.coroutines.CoroutineScope(d))
        m.load()
        m.clearCache()
        assertTrue("error after failed clear: ${m.ui.value.error}", m.ui.value.error is SsyncError.Io)
    }

    /** SHOULD-FIX: same for Unpin on the Offline screen. */
    @Test fun unpinErrorIsNotErasedByReload() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = fake { if (it == "set_pinned") SsyncError.Io("disk") else null }
        val m = OfflineViewModel(v, MemorySettings(), d, kotlinx.coroutines.CoroutineScope(d))
        m.load()
        m.unpin(ROOT_ID)
        assertTrue("error after failed unpin: ${m.ui.value.error}", m.ui.value.error is SsyncError.Io)
    }

    /** MUST-FIX 4: a whole image whose reads end early (file replaced/shrunk between get_node and read) is accepted. */
    @Test fun shortWholeImageReadIsAnError() {
        val base = fake()
        val pics = base.child(ROOT_ID, "ภาพถ่าย")
        val img = base.child(pics.id, "TOP_0001.jpg")
        val cut = img.size.toLong() / 2
        val v = object : SsyncVault by base {
            override fun open_file(id: String): FileReader {
                val reader = base.open_file(id)
                return object : FileReader by reader {
                    var left = cut
                    override fun read_next(len: UInt) = reader.read_next(minOf(len.toLong(), left).toUInt()).also { left -= it.size }
                }
            }
        }
        val r = runCatching { runBlocking { VaultImageFetcher(v, VaultImage(img.id, full = true)).fetch() } }
        assertTrue("truncated whole-file read was delivered as success: $r", r.isFailure)
    }
}
