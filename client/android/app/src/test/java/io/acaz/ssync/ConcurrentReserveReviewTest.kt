package io.acaz.ssync

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import org.junit.Assert.assertEquals
import org.junit.Test
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong

class ConcurrentReserveReviewTest {
    @Test fun twoStorageWindowsAgreeWithTheEffectiveReserve() = runBlocking {
        val base = fake()
        val settings = MemorySettings()
        val firstApplied = CountDownLatch(1)
        val newerPersisted = CountDownLatch(1)
        val effective = AtomicLong()
        val vault = object : SsyncVault by base {
            override fun set_space_reserve(bytes: ULong) {
                effective.set(bytes.toLong())
                if (bytes == GIB.toULong()) {
                    // The native call has applied the setting. Suspend this caller before the prefs write.
                    firstApplied.countDown()
                    // A serialized implementation cannot reach the second write yet. Release
                    // the test hook eventually in that case, rather than deadlocking the suite.
                    newerPersisted.await(30, TimeUnit.SECONDS)
                }
            }
        }
        fun window() = StorageViewModel(vault, settings, { 16 * GIB })
        val a = window(); val b = window()
        val first = async(Dispatchers.Default) { a.setMinFree(GIB) }
        withContext(Dispatchers.IO) { check(firstApplied.await(90, TimeUnit.SECONDS)) }
        try { b.setMinFree(2 * GIB) } finally { newerPersisted.countDown() }
        first.await()
        assertEquals("displayed/saved reserve differs from the active admission policy", effective.get(), settings.minFreeBytes)
    }
}
