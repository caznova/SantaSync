package io.acaz.ssync

import java.io.File
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

/** A creation the folder was asked for and never answered is not owned: nothing may be asked about
 * it. The confirmed Forget stays refused on every fail-closed path, and is completed only by the
 * separately confirmed, local-only abandonment, which touches receipts and nothing else. */
class ForgetAbandonmentTest {
    @get:Rule val tmp = TemporaryFolder()
    private val key = ByteArray(32) { 9 }
    private val tree = "content://provider/tree/export"
    private val large = DurableExportStore.NodeRef("n-large", "r10-large.bin", "application/octet-stream", false, 12L * 1024 * 1024)
    private val known = "content://provider/tree/export/document/partial"

    /** What killBeforeUriReceipt leaves behind: the folder was asked, the process died before the URI. */
    private fun uncertainStore(dir: File, sealingKey: ByteArray = key): DurableExportStore = DurableExportStore(dir).apply {
        unlock(sealingKey)
        put(DurableExportStore.ExportRecord("exp-cut", true, tree, listOf(large), totalBytes = large.size))
        reserveSafCreation("exp-cut", large.id)
        lock()
    }
    private fun sealed(dir: File) = dir.listFiles()!!.single { it.extension == "exp" }.readBytes()

    @Test fun abandonmentDropsTheSealedReservationAndNothingElse() {
        val dir = tmp.newFolder()
        uncertainStore(dir)
        val store = DurableExportStore(dir).apply { unlock(key) }
        val before = sealed(dir)
        assertTrue(store.hasUncertainOwnership("exp-cut"))

        store.abandonUncertainSafNodes("exp-cut")

        assertNull(store.get("exp-cut"))
        assertFalse(dir.listFiles()!!.any { it.extension == "exp" })
        // A later process finds nothing to clean, block or abandon.
        val cold = DurableExportStore(dir)
        cold.unlock(key, strict = true)
        assertTrue(cold.all().isEmpty())
        assertFalse(DurableExportStore(dir).hasReceipts())
    }

    @Test fun abandonmentRefusesWhileAKnownDocumentRemains() {
        val dir = tmp.newFolder()
        uncertainStore(dir)
        val store = DurableExportStore(dir).apply { unlock(key) }
        store.put(requireNotNull(store.get("exp-cut")).copy(pendingOwnedUris = mapOf(known to tree)))
        val before = sealed(dir)
        val error = assertThrows(SsyncError.Io::class.java) { store.abandonUncertainSafNodes("exp-cut") }
        assertEquals(EXPORT_CLEANUP_FAILED, error.message)
        assertArrayEquals(before, sealed(dir))
        assertNotNull(store.get("exp-cut"))

        // The URI did arrive after all: nothing is unknown, so there is nothing to abandon.
        val arrived = tmp.newFolder()
        DurableExportStore(arrived).apply {
            unlock(key)
            put(DurableExportStore.ExportRecord("exp-arrived", true, tree, listOf(large)))
            reserveSafCreation("exp-arrived", large.id)
            recordSafCreated("exp-arrived", large.id, known)
            abandonUncertainSafNodes("exp-arrived")
            assertEquals(mapOf(large.id to "\u0000$known"), get("exp-arrived")!!.reservedSafNodes)
            abandonUncertainSafNodes("missing")
            lock()
        }
        assertTrue(arrived.listFiles()!!.any { it.extension == "exp" })
    }

    @Test fun unknownCreationRefusesEveryFailClosedRetryAndIsNamed() {
        val store = uncertainStore(tmp.newFolder()).apply { unlock(key) }
        val before = store.get("exp-cut")
        val asked = ArrayList<String>()
        repeat(3) {
            val error = assertThrows(SsyncError.Io::class.java) {
                ForgetExportCleanup.finish(store, abandonUncertain = false) { uri, _ -> asked += uri; true }
            }
            assertTrue(error.isUnresolvedExport())
            assertEquals("Could not resolve uncertain exported files", error.message)
            assertEquals(before, store.get("exp-cut"))
        }
        assertEquals(listOf(UncertainCreation("r10-large.bin", false)), ForgetExportCleanup.uncertain(store))
        assertTrue("Nothing known, so nothing was asked of any folder", asked.isEmpty())
    }

    @Test fun confirmedAbandonmentAsksTheFolderNothingAboutTheUnknownCreation() {
        val dir = tmp.newFolder()
        uncertainStore(dir)
        val store = DurableExportStore(dir).apply {
            unlock(key)
            put(DurableExportStore.ExportRecord("exp-known", true, tree, emptyList(), pendingOwnedUris = mapOf(known to tree), cleanupOnly = true))
        }
        val asked = ArrayList<String>()

        ForgetExportCleanup.finish(store, abandonUncertain = true) { uri, owner -> asked += "$owner $uri"; true }

        // The one document this installation owns was removed under the tree that created it; the
        // unproven one was never named to the folder.
        assertEquals(listOf("$tree $known"), asked)
        assertNull(store.get("exp-cut"))
        assertNull(store.get("exp-known"))
        assertTrue(store.all().isEmpty())
    }

    @Test fun abandonmentIsRefusedWhileAKnownDocumentIsNotConfirmedRemoved() {
        val store = uncertainStore(tmp.newFolder()).apply {
            unlock(key)
            put(DurableExportStore.ExportRecord("exp-known", true, tree, emptyList(), pendingOwnedUris = mapOf(known to tree), cleanupOnly = true))
        }
        val error = assertThrows(SsyncError.Io::class.java) { ForgetExportCleanup.finish(store, abandonUncertain = true) { _, _ -> false } }
        assertEquals(EXPORT_CLEANUP_FAILED, error.message)
        assertFalse(error.isUnresolvedExport())
        assertEquals(mapOf(large.id to tree), store.get("exp-cut")!!.reservedSafNodes)
        assertNotNull(store.get("exp-known"))
    }

    @Test fun knownDocumentsAreCleanedByTheOrdinaryRetryBeforeTheUnknownOnesAreReported() {
        val store = uncertainStore(tmp.newFolder()).apply {
            unlock(key)
            put(DurableExportStore.ExportRecord("exp-known", true, tree, emptyList(), pendingOwnedUris = mapOf(known to tree), cleanupOnly = true))
        }
        val asked = ArrayList<String>()
        val error = assertThrows(SsyncError.Io::class.java) { ForgetExportCleanup.finish(store, abandonUncertain = false) { uri, _ -> asked += uri; true } }
        assertTrue(error.isUnresolvedExport())
        assertEquals(listOf(known), asked)
        assertNull(store.get("exp-known"))
        assertNotNull(store.get("exp-cut"))
    }

    @Test fun folderCreationsAreNamedAsFolders() {
        val dir = tmp.newFolder()
        DurableExportStore(dir).apply {
            unlock(key)
            put(DurableExportStore.ExportRecord("exp-tree", false, tree, listOf(
                DurableExportStore.NodeRef("n-a", "Album", "inode/directory", true, 0L),
                DurableExportStore.NodeRef("n-b", "Photo.jpg", "image/jpeg", false, 4L))))
            reserveSafCreation("exp-tree", "n-a")
            reserveSafCreation("exp-tree", "n-b")
            lock()
        }
        val store = DurableExportStore(dir).apply { unlock(key) }
        assertEquals(listOf(UncertainCreation("Album", true), UncertainCreation("Photo.jpg", false)), ForgetExportCleanup.uncertain(store))
    }

    @Test fun aReservationThatCannotBeNamedIsNeitherOfferedNorAbandoned() {
        val store = uncertainStore(tmp.newFolder()).apply {
            unlock(key)
            put(DurableExportStore.ExportRecord("exp-ghost", true, tree, emptyList(), reservedSafNodes = mapOf("gone" to tree)))
        }
        assertNull(ForgetExportCleanup.uncertain(store))
        val error = assertThrows(SsyncError.Io::class.java) { ForgetExportCleanup.finish(store, abandonUncertain = true) { _, _ -> true } }
        assertTrue(error.isUnresolvedExport())
        assertEquals(mapOf("gone" to tree), store.get("exp-ghost")!!.reservedSafNodes)
        assertEquals(mapOf(large.id to tree), store.get("exp-cut")!!.reservedSafNodes)
    }

    /** Cold gates over the same durable state, as after process death. */
    @Test fun coldForgetStaysRefusedOnEveryEscapeUntilAbandonmentIsConfirmed() {
        val dir = tmp.newFolder()
        val receipts = dir.resolve("exports")
        val native = fake()
        val session = native.export_session_key() // the real session key seals the shipping receipts
        uncertainStore(receipts, session)
        val keys = MemorySessionKeyStore().apply { save(session) }
        val journal = ForgetJournal(dir).apply { record(emptySet()) }
        val asked = ArrayList<String>()
        val abandonFlags = ArrayList<Boolean>()
        var resets = 0
        lateinit var gate: SessionGate
        fun cold(): SessionGate {
            native.lock()
            val store = DurableExportStore(receipts)
            gate = SessionGate(native, keys,
                onUnlock = { error("Forget must never resume publications") },
                beforeReset = { abandon ->
                    abandonFlags += abandon
                    if (store.hasReceipts()) {
                        val key = gate.forgetSessionKey()
                        try { store.unlock(key, strict = true) } finally { key.fill(0) }
                        try {
                            ForgetExportCleanup.finish(store, abandon) { uri, _ -> asked += uri; false }
                            store.wipe()
                        } finally { store.lock() }
                    }
                },
                onReset = { resets++; store.wipe() },
                resetFinished = journal::finish,
                pendingForget = { if (journal.pending()) ({}) else null })
            return gate
        }
        val before = sealed(receipts)

        repeat(2) { deaths ->
            val stuck = cold()
            assertThrows(SsyncError.Io::class.java) { stuck.resolve() }
            assertTrue(stuck.retryForget.value)
            assertTrue(journal.pending())
            assertTrue(stuck.error.value!!.isUnresolvedExport())
            // Every offered escape replays the same fail-closed cleanup.
            stuck.retryApproved(stuck.epoch.value - 1)
            assertTrue(stuck.retryForget.value)
            stuck.retryApproved(stuck.epoch.value)
            assertTrue(stuck.retryForget.value)
            stuck.unlockForForget(stuck.epoch.value, FakeVault.PASSWORD, false)
            assertTrue(stuck.retryForget.value)
            stuck.regrantForForget(stuck.epoch.value, FakeVault.PASSWORD, false) { authenticate -> authenticate().fill(0) }
            assertTrue(stuck.retryForget.value)
            assertEquals(VaultState.Locked, stuck.state.value)
            assertEquals(VaultState.Locked, native.state())
            assertArrayEquals("receipt byte-identical after $deaths deaths", before, sealed(receipts))
            assertEquals(0, resets)
        }
        // Per death: the cold replay, the plain retry, the cleanup-only unlock and the regrant.
        assertEquals(List(2 * 4) { false }, abandonFlags)
        assertTrue(asked.isEmpty())

        val confirmed = cold()
        assertThrows(SsyncError.Io::class.java) { confirmed.resolve() } // the cold replay itself never abandons
        confirmed.retryAbandoningUnresolved(confirmed.epoch.value - 1) // a replaced window cannot
        assertTrue(confirmed.retryForget.value)
        assertEquals(List(3 * 4 - 3) { false }, abandonFlags)

        confirmed.retryAbandoningUnresolved(confirmed.epoch.value)

        val expected = List(3 * 4 - 3) { false } + true
        assertEquals(expected, abandonFlags)
        assertFalse(confirmed.retryForget.value)
        assertEquals(VaultState.NotConfigured, confirmed.state.value)
        assertEquals(VaultState.NotConfigured, native.state())
        assertNull(confirmed.error.value)
        assertFalse(journal.pending())
        assertFalse(receipts.exists())
        assertEquals(1, resets)
        assertNull(keys.load())
        assertTrue("Nothing was ever asked about the unproven creation", asked.isEmpty())
        // Nothing is left to abandon; the flag never outlives the replay that used it.
        confirmed.retryAbandoningUnresolved(confirmed.epoch.value)
        assertEquals(expected, abandonFlags)
        session.fill(0)
    }

    /** An explicit Lock erased the wrapped key: the names are learned only by authenticating, and the
     * confirmation itself must authenticate again, since nothing keeps the secret or the key. */
    @Test fun afterAnExplicitLockTheConfirmationAuthenticates() {
        val dir = tmp.newFolder()
        val receipts = dir.resolve("exports")
        val native = fake()
        val session = native.export_session_key()
        uncertainStore(receipts, session)
        session.fill(0)
        val keys = MemorySessionKeyStore() // erased by the explicit Lock
        val journal = ForgetJournal(dir).apply { record(emptySet()) }
        val store = DurableExportStore(receipts)
        var named: List<UncertainCreation>? = null
        val flags = ArrayList<Boolean>()
        lateinit var gate: SessionGate
        native.lock()
        gate = SessionGate(native, keys,
            onUnlock = { error("Forget must never resume publications") },
            beforeReset = { abandon ->
                flags += abandon
                if (store.hasReceipts()) {
                    try {
                        val key = gate.forgetSessionKey()
                        try { store.unlock(key, strict = true) } finally { key.fill(0) }
                        try {
                            ForgetExportCleanup.finish(store, abandon) { _, _ -> error("nothing known to delete") }
                            store.wipe()
                            named = null
                        } finally { store.lock() }
                    } catch (e: SsyncError) {
                        if (e.isUnresolvedExport()) named = ForgetExportCleanup.uncertain(store.apply {
                            val key = gate.forgetSessionKey(); try { unlock(key, strict = true) } finally { key.fill(0) }
                        }).also { store.lock() }
                        throw e
                    }
                }
            },
            onReset = { store.wipe() },
            resetFinished = journal::finish,
            pendingForget = { if (journal.pending()) ({}) else null })

        assertThrows(SsyncError.Locked::class.java) { gate.resolve() }
        assertNull(named)
        gate.unlockForForget(gate.epoch.value, FakeVault.PASSWORD, false)
        assertTrue(gate.error.value!!.isUnresolvedExport())
        assertEquals(listOf(UncertainCreation("r10-large.bin", false)), named)
        assertEquals(VaultState.Locked, native.state())

        // Without a secret there is no key: the abandonment refuses and nothing is dropped.
        gate.abandonUnresolvedForForget(gate.epoch.value, "", false)
        assertTrue(gate.error.value is SsyncError.Locked)
        assertTrue(gate.retryForget.value)
        assertTrue(store.hasReceipts())
        gate.abandonUnresolvedForForget(gate.epoch.value, "wrong", false)
        assertTrue(gate.retryForget.value)
        assertTrue(store.hasReceipts())

        gate.abandonUnresolvedForForget(gate.epoch.value, FakeVault.PASSWORD, false)
        assertFalse(gate.retryForget.value)
        assertEquals(VaultState.NotConfigured, gate.state.value)
        assertFalse(journal.pending())
        assertFalse(store.hasReceipts())
        assertEquals(listOf(false, false, true, true), flags)
    }

    @Test fun aFailedAbandonmentLeavesTheNextRetryFailClosed() {
        val native = fake()
        val keys = MemorySessionKeyStore().apply { save(native.export_session_key()) }
        var pending = true
        val flags = ArrayList<Boolean>()
        var grant = false
        lateinit var gate: SessionGate
        gate = SessionGate(native, keys,
            onUnlock = { error("Forget must never resume publications") },
            beforeReset = { abandon -> flags += abandon; if (!grant) throw SsyncError.Io(EXPORT_CLEANUP_FAILED) },
            resetFinished = { pending = false },
            pendingForget = { if (pending) ({}) else null })
        assertThrows(SsyncError.Io::class.java) { gate.resolve() }
        assertTrue(gate.retryForget.value)
        gate.retryAbandoningUnresolved(gate.epoch.value)
        assertTrue(gate.retryForget.value)
        assertEquals(listOf(false, true), flags)
        gate.retryApproved(gate.epoch.value)
        assertEquals(listOf(false, true, false), flags)
        grant = true
        gate.retryApproved(gate.epoch.value)
        assertEquals(listOf(false, true, false, false), flags)
        assertFalse(gate.retryForget.value)
        assertEquals(VaultState.NotConfigured, gate.state.value)
        assertFalse(pending)
    }
}
