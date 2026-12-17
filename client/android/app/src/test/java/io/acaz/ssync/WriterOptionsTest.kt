package io.acaz.ssync

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

/** Storage's compression/delta switches drive the core's vault-persisted writer options. */
class WriterOptionsTest {
    @Test fun storageLoadsTheCoreDefaultAndPersistsEachToggleThroughTheCore() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = fake()
        val vm = StorageViewModel(v, MemorySettings(), { 0L }, d, CoroutineScope(d))
        assertNull("nothing is shown before the core answers", vm.ui.value.writer)
        vm.load()
        assertEquals(WriterSettings(compression = true, delta = true), vm.ui.value.writer)

        vm.setWriterOptions(WriterToggle.Delta.with(vm.ui.value.writer!!, false))
        assertEquals(WriterSettings(compression = true, delta = false), v.writerOptions())
        assertEquals(v.writerOptions(), vm.ui.value.writer)

        vm.setWriterOptions(WriterToggle.Compression.with(vm.ui.value.writer!!, false))
        assertEquals(WriterSettings(compression = false, delta = false), v.writerOptions())

        // Vault-scoped, like the encrypted core row: lock keeps it, Forget erases it.
        v.lock()
        v.unlock_with_password(FakeVault.PASSWORD)
        assertEquals(WriterSettings(compression = false, delta = false), v.writerOptions())
        v.reset()
        v.configure("http://x", FakeVault.SERVER_TOKEN, "t")
        v.unlock_with_password(FakeVault.PASSWORD)
        assertEquals(WriterSettings(), v.writerOptions())
    }

    @Test fun refusedChangeKeepsTheDisplayedValueAndReportsTheError() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = fake { op -> if (op == "set_writer_options") SsyncError.Locked() else null }
        val vm = StorageViewModel(v, MemorySettings(), { 0L }, d, CoroutineScope(d))
        vm.load()
        val before = vm.ui.value.writer
        vm.setWriterOptions(WriterSettings(compression = false, delta = true))
        assertEquals(before, vm.ui.value.writer)
        assertTrue(vm.ui.value.error is SsyncError.Locked)
        assertEquals(WriterSettings(), v.writerOptions())
    }

    @Test fun lockedVaultRefusesBothCalls() {
        val v = fake()
        v.lock()
        assertThrows(SsyncError.Locked::class.java) { v.writerOptions() }
        assertThrows(SsyncError.Locked::class.java) { v.setWriterOptions(WriterSettings()) }
    }

    @Test fun togglesMapToTheirOwnField() {
        val base = WriterSettings(compression = true, delta = true)
        assertEquals(WriterSettings(false, true), WriterToggle.Compression.with(base, false))
        assertEquals(WriterSettings(true, false), WriterToggle.Delta.with(base, false))
        assertEquals(false, WriterToggle.Compression.get(WriterSettings(false, true)))
        assertEquals(false, WriterToggle.Delta.get(WriterSettings(true, false)))
    }
}
