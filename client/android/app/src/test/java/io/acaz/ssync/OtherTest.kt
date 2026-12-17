package io.acaz.ssync

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
class OtherTest {
    @Test fun sessionKeyIsWrappedAndLockForgetsIt() {
        val dir = tmp()
        val v = FakeVault(dir, tmp())
        v.configure("http://x", FakeVault.SERVER_TOKEN, "phone")
        v.unlock_with_password(FakeVault.PASSWORD)
        val keys = MemorySessionKeyStore()
        val gate = SessionGate(v, keys)
        gate.remember()
        assertNotNull(keys.stored)
        v.lock()
        assertEquals(VaultState.Locked, v.state())
        assertEquals(VaultState.Unlocked, gate.resolve())
        gate.lock()
        assertNull(keys.load())
        assertEquals(VaultState.Locked, gate.resolve())
    }

    @Test fun wrongStoredKeyIsDroppedNotRetried() {
        val v = FakeVault(tmp(), tmp())
        v.configure("http://x", FakeVault.SERVER_TOKEN, "phone")
        val keys = MemorySessionKeyStore().also { it.save(ByteArray(32)) }
        assertEquals(VaultState.Locked, SessionGate(v, keys).resolve())
        assertNull(keys.load())
    }

    @Test fun setupFlow() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = FakeVault(tmp(), tmp())
        val keys = MemorySessionKeyStore()
        val m = SetupViewModel(v, SessionGate(v, keys), d, kotlinx.coroutines.CoroutineScope(d))
        m.start()
        assertEquals(SetupStep.Server, m.ui.value.step)
        m.connect("http://host", "wrong", "phone")
        assertTrue(m.ui.value.error is SsyncError.Unauthorized)
        m.connect("http://empty-host", FakeVault.SERVER_TOKEN, "phone")
        assertTrue(m.ui.value.notInitialized)
        assertEquals(VaultState.NotConfigured, v.state())
        m.connect("http://host", FakeVault.SERVER_TOKEN, "phone")
        assertEquals(SetupStep.Unlock, m.ui.value.step)
        m.unlock("nope", false)
        assertTrue(m.ui.value.error is SsyncError.WrongPassword)
        assertNull(keys.stored)
        m.unlock(FakeVault.RECOVERY_KEY, true)
        assertTrue(m.ui.value.unlocked)
        assertNotNull(keys.stored)
    }

    @Test fun viewerListsMediaSiblingsInOrder() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = fake()
        val pics = v.child(ROOT_ID, "ภาพถ่าย")
        val one = v.list_children(pics.id, SortKey.Name, false, 0u, 100u).first { it.name == "TOP_0002.jpg" }
        val m = ViewerViewModel(v, one.id, SortKey.Name, false, d, kotlinx.coroutines.CoroutineScope(d))
        m.load()
        val ui = m.ui.value
        assertEquals(one.id, ui.items[ui.start].id)
        assertTrue(ui.items.all { it.isImage() })
        assertEquals(5, ui.items.size)
    }

    @Test fun storageViewModel() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = fake()
        val s = MemorySettings()
        val m = StorageViewModel(v, s, { 123 }, d, kotlinx.coroutines.CoroutineScope(d))
        val pdf = v.child(v.child(ROOT_ID, "เอกสาร").id, "รายงาน ประจำปี.pdf")
        v.read_file(pdf.id, 0u, 100u)
        m.load()
        assertEquals(65536UL, m.ui.value.stats!!.cache_bytes)
        m.clearCache()
        assertEquals(65536L, m.ui.value.freedByClear)
        assertEquals(0UL, m.ui.value.stats!!.cache_bytes)
        m.setMinFree(5 * GIB)
        assertEquals(5 * GIB, s.minFreeBytes)
        assertEquals(123L, m.ui.value.freeBytes)
    }

    @Test fun offlineListsPinsWithProgress() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = fake()
        val docs = v.child(ROOT_ID, "เอกสาร")
        v.set_pinned(docs.id, true)
        val m = OfflineViewModel(v, MemorySettings(pausedForSpace = true), d, kotlinx.coroutines.CoroutineScope(d))
        m.load()
        assertTrue(m.ui.value.paused)
        val p = m.ui.value.pins.single()
        assertEquals(0UL, p.local_bytes)
        v.pin_download_step(1_000_000_000u)
        m.load()
        assertEquals(m.ui.value.pins.single().total_bytes, m.ui.value.pins.single().local_bytes)
        m.unpin(docs.id)
        assertTrue(m.ui.value.pins.isEmpty())
    }

    @Test fun fakeVaultHasRequiredShape() {
        val v = fake()
        assertEquals(5000UL, v.child(ROOT_ID, FakeVault.BIG_FOLDER).let { v.child_count(it.id) })
        val dup = v.list_children(v.child(ROOT_ID, "ภาพถ่าย").id, SortKey.Name, false, 0u, 100u).filter { it.name == "dup.jpg" }
        assertEquals(setOf("dup.jpg", "dup (2).jpg"), dup.map { it.display_name }.toSet())
        val jpg = v.child(v.child(ROOT_ID, "ภาพถ่าย").id, "TOP_0001.jpg")
        val t = v.thumbnail(jpg.id)!!
        assertEquals(0xFF.toByte(), t[0]); assertEquals(0xD8.toByte(), t[1])
        val mp4 = v.child(v.child(ROOT_ID, "วิดีโอ").id, "motion.mp4")
        assertEquals("ftyp", String(v.read_file(mp4.id, 4u, 4u)))
        assertEquals(0, v.read_file(mp4.id, mp4.size, 10u).size)
        assertThrows(SsyncError.NotFound::class.java) { v.get_node("ff".repeat(16)) }
        v.lock()
        assertThrows(SsyncError.Locked::class.java) { v.get_node(ROOT_ID) }
    }

    @Test fun formatting() {
        assertEquals("0 B", formatBytes(0))
        assertEquals(100, percent(5, 0))
        assertEquals(50, percent(5, 10))
    }
}
