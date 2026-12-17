package io.acaz.ssync

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertNotNull
import org.junit.Test

class StorageEstimateReviewTest {
    @Test fun unavailableFilesystemEstimateDoesNotEscapeTheStorageScreen() = runTest {
        val model = StorageViewModel(fake(), MemorySettings(), {
            // StatFs(path) uses IllegalArgumentException when it cannot stat the volume.
            throw IllegalArgumentException("statvfs unavailable")
        }, StandardTestDispatcher(testScheduler))
        model.load()
        assertNotNull("Storage must remain usable or explain the error", model.ui.value.stats ?: model.ui.value.error)
    }
}
