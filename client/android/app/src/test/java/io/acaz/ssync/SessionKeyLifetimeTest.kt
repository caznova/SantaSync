package io.acaz.ssync

import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test

class SessionKeyLifetimeTest {
    @Test fun biometricBytesAreErasedEvenIfCancelledBeforeIoStarts() = runTest {
        val vault = fake().also { it.lock() }
        val gate = SessionGate(vault, MemorySessionKeyStore())
        val model = SetupViewModel(vault, gate, StandardTestDispatcher(testScheduler))
        val key = FakeVault.SESSION_KEY.copyOf()
        val queued = launch(start = CoroutineStart.UNDISPATCHED) { model.unlockBiometric(key) }
        queued.cancel()
        queued.join()
        assertArrayEquals(ByteArray(key.size), key)
        assertEquals(VaultState.Locked, vault.state())
    }

    @Test fun clearsTemporarySessionBytesEvenIfWrappingFails() {
        val vault = fake()
        lateinit var borrowed: ByteArray
        val unwrap = FakeVault.SESSION_KEY.copyOf()
        val keys = object : SessionKeyStore {
            override fun save(key: ByteArray) {
                assertArrayEquals(FakeVault.SESSION_KEY, key)
                borrowed = key
                throw IllegalStateException("wrapping failed")
            }
            override fun load() = unwrap
            override fun clear() = Unit
        }
        val gate = SessionGate(vault, keys)
        assertThrows(IllegalStateException::class.java) { gate.remember() }
        assertArrayEquals(ByteArray(32), borrowed)
        vault.lock()
        assertEquals(VaultState.Unlocked, gate.resolve())
        assertArrayEquals(ByteArray(32), unwrap)
    }
}
