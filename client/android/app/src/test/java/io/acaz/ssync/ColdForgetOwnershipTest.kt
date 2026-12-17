package io.acaz.ssync

import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

/** Cold gates and stores share only durable state. No normal onUnlock/resume is allowed. */
class ColdForgetOwnershipTest {
    @get:Rule val tmp = TemporaryFolder()

    private fun replay(deaths: Int, passwordOnly: Boolean = false) {
        val dir = tmp.newFolder()
        val receipts = dir.resolve("exports")
        val native = fake()
        val session = native.export_session_key()
        val keys = MemorySessionKeyStore()
        if (!passwordOnly) keys.save(session)
        val journal = ForgetJournal(dir)
        journal.record(emptySet())
        val owned = "content://provider/tree/a/document/partial"
        val sibling = "content://provider/tree/a/document/sibling"
        val files = mutableSetOf(owned, sibling)
        DurableExportStore(receipts).apply {
            unlock(session)
            put(DurableExportStore.ExportRecord("job", true, "tree-a", emptyList(),
                pendingOwnedUris = mapOf(owned to "tree-a")))
            lock()
        }
        var denied = true
        var grants = true
        var resets = 0
        var cleanupCalls = 0
        var loaded: ByteArray? = null
        val wrappers = object : SessionKeyStore by keys {
            override fun load() = keys.load()?.also { loaded = it }
        }
        fun cold(): SessionGate {
            native.lock()
            val store = DurableExportStore(receipts)
            lateinit var gate: SessionGate
            gate = SessionGate(native, wrappers,
                onUnlock = { error("Forget must never resume publications") },
                beforeReset = {
                    if (store.hasReceipts()) {
                        val key = gate.forgetSessionKey()
                        try { store.unlock(key, strict = true) } finally { key.fill(0) }
                        try {
                            store.cleanupPendingOwnedUris("job", "tree-a") { uri ->
                                assertEquals(owned, uri)
                                cleanupCalls++
                                if (denied) false else { files.remove(uri); true }
                            }
                            if (store.get("job")!!.pendingOwnedUris.isNotEmpty()) throw SsyncError.Io("Denied")
                        } finally { store.lock() }
                    }
                },
                onReset = {
                    assertFalse(owned in files)
                    assertTrue(sibling in files)
                    resets++; grants = false; store.wipe()
                },
                resetFinished = journal::finish,
                pendingForget = { if (journal.pending()) ({}) else null })
            return gate
        }
        repeat(deaths) {
            val gate = cold()
            assertThrows(SsyncError::class.java) { gate.resolve() }
            assertEquals(VaultState.Locked, gate.state.value)
            assertTrue(gate.retryForget.value)
            assertTrue(journal.pending())
            assertTrue(grants)
            assertTrue(owned in files)
            assertEquals(0, resets)
            assertEquals(VaultState.Locked, native.state())
            loaded?.let { assertTrue(it.all { b -> b == 0.toByte() }) }
            val before = cleanupCalls
            assertEquals(VaultState.Locked, gate.resolve())
            gate.retryApproved(gate.epoch.value - 1)
            assertEquals(before, cleanupCalls)
            assertTrue(DurableExportStore(receipts).hasReceipts())
        }
        denied = false
        val success = cold()
        if (passwordOnly) {
            assertThrows(SsyncError.Locked::class.java) { success.resolve() }
            success.unlockForForget(success.epoch.value, "wrong", false)
            assertTrue(success.retryForget.value)
            assertEquals(0, resets)
            success.unlockForForget(success.epoch.value, FakeVault.PASSWORD, false)
        } else assertEquals(VaultState.NotConfigured, success.resolve())
        assertFalse(success.retryForget.value)
        assertFalse(journal.pending())
        assertFalse(grants)
        assertFalse(receipts.exists())
        assertEquals(setOf(sibling), files)
        assertEquals(1, resets)
        assertNull(keys.load())
        session.fill(0)
    }

    @Test fun deniedAcrossThreeDeathsThenColdSuccess() = replay(3)
    @Test fun independentColdSuccess() = replay(0)
    @Test fun explicitlyLockedNeedsCleanupOnlyPasswordAcrossDeaths() = replay(2, passwordOnly = true)

    @Test fun strictAuthenticationNeverDiscardsOwnershipOnWrongKeyOrCorruption() {
        val dir = tmp.newFolder()
        val key = ByteArray(32) { 4 }
        DurableExportStore(dir).apply {
            unlock(key)
            put(DurableExportStore.ExportRecord("job", true, "tree", emptyList(), pendingOwnedUris = mapOf("owned" to "tree")))
            lock()
        }
        val file = dir.listFiles()!!.single { it.extension == "exp" }
        val sealed = file.readBytes()
        repeat(3) {
            val store = DurableExportStore(dir)
            assertTrue(store.hasReceipts())
            assertThrows(SsyncError.Io::class.java) { store.unlock(ByteArray(32) { 9 }, strict = true) }
            assertFalse(store.unlocked)
            assertArrayEquals(sealed, file.readBytes())
        }
        file.writeBytes(sealed.apply { this[0] = (this[0].toInt() xor 1).toByte() })
        val store = DurableExportStore(dir)
        assertThrows(SsyncError.Io::class.java) { store.unlock(key, strict = true) }
        assertTrue(file.exists())
    }

    @Test fun regrantUsesCleanupAuthenticationWithoutAdmittingWorkersOrSavingPassword() {
        val native = fake().apply { lock() }
        val keys = MemorySessionKeyStore()
        var grant = false
        var pending = true
        lateinit var gate: SessionGate
        gate = SessionGate(native, keys,
            onUnlock = { error("Cleanup must not resume transfers") },
            beforeReset = {
                val key = gate.forgetSessionKey()
                key.fill(0)
                if (!grant) throw SsyncError.Io("Access revoked")
            },
            resetFinished = { pending = false },
            pendingForget = { if (pending) ({}) else null })
        assertThrows(SsyncError.Locked::class.java) { gate.resolve() }
        gate.unlockForForget(gate.epoch.value, FakeVault.PASSWORD, false)
        assertTrue(gate.retryForget.value)
        assertEquals(VaultState.Locked, native.state())
        assertNull(keys.load())
        assertFalse(gate.admitWorker(Installation()))
        gate.regrantForForget(gate.epoch.value - 1, FakeVault.PASSWORD, false) { fail("stale picker admitted") }
        gate.regrantForForget(gate.epoch.value, FakeVault.PASSWORD, false) { authenticate ->
            val key = authenticate()
            assertEquals(32, key.size)
            key.fill(0)
            grant = true
        }
        assertFalse(pending)
        assertFalse(gate.retryForget.value)
        assertEquals(VaultState.NotConfigured, gate.state.value)
        assertNull(keys.load())
    }

    @Test fun coldForgetAndLockRetainOwnershipWhenReceiptIsOversized() {
        val dir = tmp.newFolder()
        val receipts = dir.resolve("exports")
        val key = ByteArray(32) { 7 }
        val owned = "content://provider/tree/orphaned-partial"
        DurableExportStore(receipts).apply {
            unlock(key)
            put(DurableExportStore.ExportRecord("job", true, "tree", emptyList(), pendingOwnedUris = mapOf(owned to "tree")))
            lock()
        }
        val receipt = receipts.listFiles()!!.single { it.extension == "exp" }
        val damaged = receipt.readBytes() + byteArrayOf(0)
        receipt.writeBytes(damaged)
        val providerObjects = mutableSetOf(owned, "content://provider/tree/unrelated")
        val journal = ForgetJournal(dir).apply { record(emptySet()) }
        fun coldForgetCleanup() {
            val attempt = DurableExportStore(receipts)
            try {
                attempt.unlock(key, strict = true)
                attempt.cleanupPendingOwnedUris("job", "tree") { uri -> providerObjects.remove(uri) }
                if (attempt.get("job")?.pendingOwnedUris?.isNotEmpty() == true) throw SsyncError.Io("Ownership remains")
            } finally { attempt.lock() }
        }

        repeat(2) {
            val coldStore = DurableExportStore(receipts)
            assertTrue(coldStore.hasReceipts())
            assertThrows(SsyncError.Io::class.java) { coldStore.unlock(key, strict = true) }
            assertFalse(coldStore.unlocked)
            assertThrows(SsyncError.Io::class.java) { coldForgetCleanup() }
            val ordinaryOpen = DurableExportStore(receipts)
            assertThrows(SsyncError.Io::class.java) { ordinaryOpen.unlock(key) }
            assertFalse(ordinaryOpen.unlocked)
            ordinaryOpen.lock()
            // An unauthenticated/oversized journal grants no authority to delete any URI.
            assertEquals(setOf(owned, "content://provider/tree/unrelated"), providerObjects)
            assertTrue(journal.pending())
            assertTrue(receipt.exists())
            assertArrayEquals(damaged, receipt.readBytes())
            coldStore.lock()
        }
        assertTrue(journal.pending())
    }

    @Test fun strictModeRetainsUnknownOrInterruptedReceipts() {
        for (name in listOf("pending", "unexpected")) {
            val dir = tmp.newFolder()
            val key = ByteArray(32) { 4 }
            DurableExportStore(dir).apply { unlock(key); lock() }
            dir.resolve(name).writeBytes(byteArrayOf(1, 2, 3))
            val store = DurableExportStore(dir)
            assertTrue(store.hasReceipts())
            assertThrows(SsyncError.Io::class.java) { store.unlock(key, strict = true) }
            assertArrayEquals(byteArrayOf(1, 2, 3), dir.resolve(name).readBytes())
        }
    }

    @Test fun coldReplayRetiresAndDrainsBeforeAuthenticatingOrResetting() {
        val fence = CallFence()
        val old = Installation(fence)
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val retired = CountDownLatch(1)
        val cleaned = CountDownLatch(1)
        val native = fake()
        val keys = MemorySessionKeyStore().apply { save(native.export_session_key()) }
        native.lock()
        lateinit var gate: SessionGate
        gate = SessionGate(native, keys, retire = { old.retire(); retired.countDown() },
            beforeReset = {
                fence.awaitDrain()
                val key = gate.forgetSessionKey()
                key.fill(0)
                cleaned.countDown()
            }, pendingForget = { {} })
        val pool = Executors.newFixedThreadPool(2)
        try {
            val writer = pool.submit { old.call { entered.countDown(); check(release.await(10, TimeUnit.SECONDS)) } }
            assertTrue(entered.await(10, TimeUnit.SECONDS))
            val reset = pool.submit<VaultState> { gate.resolve() }
            assertTrue(retired.await(10, TimeUnit.SECONDS))
            assertFalse(old.current)
            assertEquals(1L, cleaned.count)
            release.countDown()
            writer.get(10, TimeUnit.SECONDS)
            assertEquals(VaultState.NotConfigured, reset.get(10, TimeUnit.SECONDS))
            assertEquals(0L, cleaned.count)
            assertThrows(SsyncError.Cancelled::class.java) { old.call { fail("retired writer admitted") } }
        } finally { release.countDown(); pool.shutdownNow() }
    }
}
