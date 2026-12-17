package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class StorageFreeSpaceTest {
    @Test fun failedSampleClearsEarlierEstimateButKeepsAllCoreStats() = runTest {
        val vault = fake()
        var available = true
        val vm = StorageViewModel(vault, MemorySettings(), {
            if (!available) throw IllegalArgumentException("volume unavailable")
            0L // A real zero is not an unknown estimate.
        }, StandardTestDispatcher(testScheduler))
        vm.load(); assertEquals(0L, vm.ui.value.freeBytes)
        available = false
        vm.load()
        assertNull(vm.ui.value.freeBytes)
        assertEquals(vault.storage_stats(), vm.ui.value.stats)
    }
}
