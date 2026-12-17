package io.acaz.ssync.parity

import io.acaz.ssync.ConflictPolicy
import io.acaz.ssync.FakeVault
import io.acaz.ssync.Installation
import io.acaz.ssync.MemorySessionKeyStore
import io.acaz.ssync.MemorySettings
import io.acaz.ssync.MIB
import io.acaz.ssync.Node
import io.acaz.ssync.NodeKind
import io.acaz.ssync.PasswordChangeAuth
import io.acaz.ssync.ROOT_ID
import io.acaz.ssync.SessionGate
import io.acaz.ssync.SetupStep
import io.acaz.ssync.SetupViewModel
import io.acaz.ssync.SortKey
import io.acaz.ssync.StorageViewModel
import io.acaz.ssync.SsyncError
import io.acaz.ssync.UploadByteSource
import io.acaz.ssync.UploadCandidate
import io.acaz.ssync.UploadCancel
import io.acaz.ssync.TransferBandwidth
import io.acaz.ssync.TransferListener
import io.acaz.ssync.VaultState
import io.acaz.ssync.applyBandwidth
import io.acaz.ssync.child
import io.acaz.ssync.fake
import io.acaz.ssync.tmp
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test

/**
 * Parity tests for the data layer that exists at the base commit (FakeVault implementing
 * SsyncVault, Models/Settings/Setup view models). The assertions follow the error and
 * outcome strings of the native core where they are known (see CLIENT_API.md and
 * crates/ssync-core/src/mutations.rs).
 *
 * NOTE: the upstream task's TransferManager.kt / VaultSecurityViewModel are not committed
 * at this base; change-password is asserted here through PasswordChangeAuth directly.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class DataParityTest {

    private fun src(bytes: ByteArray) = object : UploadByteSource {
        override fun len() = bytes.size.toULong()
        override fun read(offset: ULong, len: UInt) =
            bytes.copyOfRange(offset.toInt(), minOf(bytes.size, offset.toInt() + len.toInt()))
    }

    private fun FakeVault.upload(
        parent: String, path: String, bytes: ByteArray, policy: ConflictPolicy = ConflictPolicy.Overwrite,
        mtime: Long = 1_700_000_000_000, cancel: UploadCancel? = null, progress: TransferListener? = null,
    ) = uploadStream(parent, path, bytes.size.toULong(), mtime, policy, src(bytes), null, cancel, progress, "text/plain", 0u, 0u, 0u, 0)

    // -- createVault --

    @Test fun createVaultReturnsRecoveryKeyAndRejectsBadInput() {
        val v = FakeVault(tmp(), tmp())
        assertEquals(VaultState.NotConfigured, v.state())
        val recovery = v.createVault("http://srv", FakeVault.SERVER_TOKEN, "dev", "pw")
        assertEquals(FakeVault.RECOVERY_KEY, recovery)
        assertEquals(VaultState.Unlocked, v.state())
        try { v.createVault("http://srv", FakeVault.SERVER_TOKEN, "dev", "pw2"); fail("already initialized") }
        catch (e: SsyncError.AlreadyInitialized) { /* expected */ }
    }

    @Test fun createVaultRejectsEmptyPassword() {
        val v = FakeVault(tmp(), tmp())
        try { v.createVault("http://srv", FakeVault.SERVER_TOKEN, "dev", ""); fail("empty password") }
        catch (e: SsyncError.InvalidArgument) { /* expected */ }
    }

    // -- CRUD: createFolder / renameNode / moveNodes / deleteNodes --

    @Test fun folderCrudRoundTrips() {
        val v = fake()
        val folder = v.createFolder(ROOT_ID, "docs")
        assertEquals(NodeKind.Dir, folder.kind)
        // duplicate name -> Conflict("already exists")
        try { v.createFolder(ROOT_ID, "docs"); fail("duplicate") } catch (e: SsyncError.Conflict) { /* expected */ }
        // rename
        val renamed = v.renameNode(folder.id, "papers")
        assertEquals("papers", renamed.name)
        // rename root is invalid
        try { v.renameNode(ROOT_ID, "x"); fail("rename root") } catch (e: SsyncError.InvalidArgument) { /* expected */ }
        // rename onto sibling name -> Conflict
        v.createFolder(ROOT_ID, "other")
        try { v.renameNode(renamed.id, "other"); fail("sibling") } catch (e: SsyncError.Conflict) { /* expected */ }
        // delete removes the node
        val gone = v.deleteNodes(listOf(renamed.id))
        assertEquals(1uL, gone)
        try { v.get_node(renamed.id); fail("deleted") } catch (e: SsyncError.NotFound) { /* expected */ }
    }

    @Test fun moveNodesValidCycleAndSiblingConflict() {
        val v = fake()
        val a = v.createFolder(ROOT_ID, "a")
        val b = v.createFolder(ROOT_ID, "b")
        val sub = v.createFolder(a.id, "sub")
        // valid move
        val moved = v.moveNodes(listOf(sub.id), b.id)
        assertEquals(1, moved.size)
        assertEquals(b.id, moved.single().parent_id)
        // move a folder into its own descendant -> error (cycle)
        val deep = v.createFolder(sub.id, "deep")
        try { v.moveNodes(listOf(b.id), deep.id); fail("cycle") } catch (e: SsyncError) { /* expected */ }
        // sibling name conflict at the destination -> Conflict
        v.createFolder(a.id, "sub")
        try { v.moveNodes(listOf(moved.single().id), a.id); fail("sibling") } catch (e: SsyncError.Conflict) { /* expected */ }
    }

    // -- conflict detection --

    @Test fun checkUploadConflictsFourKinds() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "up")
        v.upload(parent.id, "note.txt", ByteArray(10), mtime = 1_700_000_000_123)
        val existing: Node = v.child(parent.id, "note.txt")

        val none = v.checkUploadConflicts(parent.id, listOf(UploadCandidate("l1", "fresh.txt", 3uL, 1L)))
        assertTrue("fresh name has no conflict", none.isEmpty())

        val sameName = v.checkUploadConflicts(parent.id, listOf(UploadCandidate("l2", "note.txt", 99uL, 5L)))
        assertEquals("same_name", sameName.single().conflict_kind)
        assertFalse(sameName.single().likely_identical)
        assertEquals(existing.id, sameName.single().existing.id)

        val identical = v.checkUploadConflicts(parent.id, listOf(UploadCandidate("l3", "note.txt", 10uL, 1_700_000_000_123)))
        assertEquals("same_name", identical.single().conflict_kind)
        assertTrue("same size + mtime is likely identical", identical.single().likely_identical)

        val kind = v.checkUploadConflicts(parent.id, listOf(UploadCandidate("l4", "note.txt", 0uL, 0L, is_dir = true)))
        assertEquals("kind_mismatch", kind.single().conflict_kind)
        assertFalse(kind.single().likely_identical)
    }

    // -- uploadStream policies --

    @Test fun uploadStreamPoliciesSkipOverwriteKeepBoth() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "pol")

        val first = v.upload(parent.id, "f.bin", "one".toByteArray(), ConflictPolicy.Overwrite)
        assertEquals("uploaded", first.status)

        val skipped = v.upload(parent.id, "f.bin", "two".toByteArray(), ConflictPolicy.Skip)
        assertEquals("skipped", skipped.status)
        assertArrayEquals("one".toByteArray(), v.read_file(skipped.node.id, 0u, 64u))

        val overwritten = v.upload(parent.id, "f.bin", "two".toByteArray(), ConflictPolicy.Overwrite)
        assertEquals("overwritten", overwritten.status)
        assertArrayEquals("two".toByteArray(), v.read_file(overwritten.node.id, 0u, 64u))

        val kept = v.upload(parent.id, "f.bin", "three".toByteArray(), ConflictPolicy.KeepBoth)
        assertEquals("kept_both", kept.status)
        assertEquals(2, v.list_children(parent.id, SortKey.Name, false, 0u, 10u).size)
    }

    @Test fun uploadStreamCancelMidStreamThrowsCancelled() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "cxl")
        val ticks = ArrayList<Pair<ULong, ULong>>()
        var reads = 0
        val cancel = UploadCancel { reads >= 1 }
        val source = object : UploadByteSource {
            override fun len() = (FakeVault.CHUNK * 4).toULong()
            override fun read(offset: ULong, len: UInt): ByteArray {
                reads++
                return ByteArray(len.toInt())
            }
        }
        try {
            v.uploadStream(parent.id, "big.bin", (FakeVault.CHUNK * 4).toULong(), 0, ConflictPolicy.Overwrite,
                source, null, cancel, TransferListener { d, t -> ticks.add(d to t) }, "application/octet-stream", 0u, 0u, 0u, 0)
            fail("expected cancellation")
        } catch (e: SsyncError.Cancelled) { /* expected */ }
        assertTrue(v.list_children(parent.id, SortKey.Name, false, 0u, 10u).isEmpty())
    }

    @Test fun uploadStreamProgressIsMonotonic() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "prog")
        val ticks = ArrayList<Pair<ULong, ULong>>()
        val bytes = ByteArray(FakeVault.CHUNK * 3 + 7) { 1 }
        v.upload(parent.id, "p.bin", bytes, progress = TransferListener { d, t -> ticks.add(d to t) })
        assertTrue(ticks.size >= 2)
        val done = ticks.map { it.first }
        assertEquals(done.sorted(), done)
        assertEquals(bytes.size.toULong(), done.last())
        assertTrue(ticks.all { it.second == bytes.size.toULong() })
    }

    // -- readFileRange --

    @Test fun readFileRangeReturnsRequestedWindow() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "rd")
        val bytes = ByteArray(300) { it.toByte() }
        val up = v.upload(parent.id, "r.bin", bytes)
        assertArrayEquals(bytes.copyOfRange(0, 100), v.readFileRange(up.node.id, 0u, 100u))
        assertArrayEquals(bytes.copyOfRange(100, 250), v.readFileRange(up.node.id, 100u, 150u))
    }

    // -- serverStats / setTransferLimits --

    @Test fun serverStatsReflectUploadedContent() {
        val v = fake()
        val parent = v.createFolder(ROOT_ID, "st")
        v.upload(parent.id, "a.bin", ByteArray(64))
        val s = v.serverStats()
        assertEquals(1u, s.protocol)
        assertTrue(s.vault_initialized)
        assertTrue(s.blob_count > 0uL)
        assertTrue(s.blob_bytes >= 64uL)
    }

    @Test fun transferLimitsAcceptsZeroAsUnlimited() {
        val v = fake()
        v.setTransferLimits(0uL, 0uL)
        v.setTransferLimits(512uL * 1024uL, 1024uL * 1024uL)
    }

    // -- changePassword (VaultSecurityViewModel surface) --

    @Test fun changePasswordWithCurrentPassword() {
        val v = fake()
        v.changePassword(PasswordChangeAuth.CurrentPassword(FakeVault.PASSWORD), "new-pass")
        try {
            v.changePassword(PasswordChangeAuth.CurrentPassword("wrong"), "x")
            fail("wrong old password")
        } catch (e: SsyncError.WrongPassword) { /* expected */ }
        try {
            v.changePassword(PasswordChangeAuth.CurrentPassword(FakeVault.PASSWORD), "")
            fail("empty new password")
        } catch (e: SsyncError.InvalidArgument) { /* expected */ }
    }

    @Test fun changePasswordWithRecoveryKey() {
        val v = fake()
        v.changePassword(PasswordChangeAuth.RecoveryKey(FakeVault.RECOVERY_KEY), "recovered")
        try {
            v.changePassword(PasswordChangeAuth.RecoveryKey("RECOVERY-KEY-9999"), "x")
            fail("wrong recovery key")
        } catch (e: SsyncError.WrongPassword) { /* expected */ }
    }

    @Test fun changePasswordRequiresUnlockedVault() {
        val v = FakeVault(tmp(), tmp())
        try {
            v.changePassword(PasswordChangeAuth.CurrentPassword(FakeVault.PASSWORD), "x")
            fail("not configured")
        } catch (e: SsyncError) { /* expected: NotConfigured/Locked */ }
    }

    // -- Settings parity keys --

    @Test fun settingsParityKeysRoundTrip() {
        val s = MemorySettings()
        val bandwidth = TransferBandwidth(128uL * MIB.toULong(), 256uL * MIB.toULong())
        s.saveBandwidth(bandwidth)
        assertEquals(bandwidth, s.bandwidth.value)
        s.autoLockSeconds = 120L
        assertEquals(120L, s.autoLockSeconds)
        s.biometricEnabled = true
        assertTrue(s.biometricEnabled)
        s.browserViewMode = 1
        assertEquals(1, s.browserViewMode)
        s.sortKey = SortKey.Size
        assertEquals(SortKey.Size, s.sortKey)
        s.sortDescending = true
        assertTrue(s.sortDescending)
        s.allowMobileData = true
        assertTrue(s.allowMobileData)
        s.pausedForSpace = true
        assertTrue(s.pausedForSpace)
    }

    // -- StorageViewModel: storage stats + bandwidth-limit plumbing --

    @Test fun storageViewModelLoadsStatsAndReserve() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = fake()
        val settings = MemorySettings()
        val vm = StorageViewModel(v, settings, { 32L * MIB }, d, CoroutineScope(d))
        vm.load()
        assertNotNull(vm.ui.value.stats)
        assertEquals(32L * MIB, vm.ui.value.freeBytes)
        vm.setMinFree(4L * MIB)
        assertEquals(4L * MIB, settings.minFreeBytes)
        // Bandwidth-limit keys stay in step with the vault-side setTransferLimits caps.
        val bandwidth = TransferBandwidth(128uL * MIB.toULong(), 256uL * MIB.toULong())
        settings.saveBandwidth(bandwidth)
        settings.applyBandwidth(Installation(), setLimits = v::setTransferLimits)
        vm.clearCache()
        assertNotNull(vm.ui.value.freedByClear)
    }

    // -- SetupViewModel: create-vault offer + edit-connection --

    @Test fun setupViewModelCreateVaultOfferAndEditConnection() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = FakeVault(tmp(), tmp())
        val gate = SessionGate(v, MemorySessionKeyStore())
        val m = SetupViewModel(v, gate, d, CoroutineScope(d))
        m.start()
        assertEquals(SetupStep.Server, m.ui.value.step)
        assertTrue(m.ui.value.canChangeServer)

        // A server with no vault yet offers vault creation (notInitialized).
        m.connect("http://empty-server", FakeVault.SERVER_TOKEN, "dev")
        assertTrue("create-vault offer expected", m.ui.value.notInitialized)
        assertFalse(m.ui.value.busy)

        // Wrong token surfaces the error without advancing.
        m.connect("http://server", "bad-token", "dev")
        assertTrue(m.ui.value.error is SsyncError.Unauthorized)

        // Edit-connection: backToServer returns to the Server step and clears the error.
        m.backToServer()
        assertEquals(SetupStep.Server, m.ui.value.step)
        assertNull(m.ui.value.error)
    }

    @Test fun setupViewModelConfigureAndUnlockWithPassword() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = FakeVault(tmp(), tmp())
        val gate = SessionGate(v, MemorySessionKeyStore())
        val m = SetupViewModel(v, gate, d, CoroutineScope(d))
        m.start()
        m.connect("http://server", FakeVault.SERVER_TOKEN, "dev")
        assertEquals(SetupStep.Unlock, m.ui.value.step)
        assertFalse(m.ui.value.notInitialized)
        m.unlock(FakeVault.PASSWORD, recovery = false)
        assertTrue(m.ui.value.unlocked)
        assertTrue(m.ui.value.sessionSaved)
    }

    @Test fun setupViewModelUnlockWithRecoveryKeyAcknowledged() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = FakeVault(tmp(), tmp())
        v.configure("http://server", FakeVault.SERVER_TOKEN, "dev")
        val gate = SessionGate(v, MemorySessionKeyStore())
        val m = SetupViewModel(v, gate, d, CoroutineScope(d))
        m.start()
        assertEquals(SetupStep.Unlock, m.ui.value.step)
        m.unlock(FakeVault.RECOVERY_KEY, recovery = true)
        assertTrue(m.ui.value.unlocked)
        assertEquals(VaultState.Unlocked, v.state())
    }
}
