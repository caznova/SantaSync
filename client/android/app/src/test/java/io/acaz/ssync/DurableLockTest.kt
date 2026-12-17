package io.acaz.ssync

import org.junit.Assert.*
import org.junit.Test

class DurableLockTest {
    @Test fun resumedInteractionAfterIdleActuallyLocksCoreAndRevokesRestore() {
        val vault = fake()
        val keys = MemorySessionKeyStore()
        val owner = Installation()
        val gate = SessionGate(vault, keys, retire = owner::retire)
        assertEquals(VaultState.Unlocked, gate.resolve())
        gate.remember()
        gate.idleDeadline.reset(10_000)
        assertNull(gate.idleDeadline.check(18_000, 10, interaction = false))
        assertNull(gate.idleDeadline.check(19_999, 10, interaction = false))
        val expired = checkNotNull(gate.idleDeadline.check(20_000, 10, interaction = true))
        gate.lockIfIdle(expired)
        assertFalse(owner.current)
        assertEquals(VaultState.Locked, vault.state())
        assertNull(keys.load())
        assertEquals(VaultState.Locked, SessionGate(vault, keys).resolve())
    }

    @Test fun actualActivityExtendsDeadlineButAnOldExpiryCannotLockAReplacement() {
        val vault = fake()
        val gate = SessionGate(vault, MemorySessionKeyStore())
        gate.resolve()
        gate.idleDeadline.reset(1000)
        assertNull(gate.idleDeadline.check(2000, 0, interaction = false))
        assertNull(gate.idleDeadline.check(2500, 2, interaction = true))
        assertNull(gate.idleDeadline.check(4499, 2, interaction = false))
        val old = checkNotNull(gate.idleDeadline.check(4500, 2, interaction = false))
        gate.lock()
        gate.unlock(FakeVault.PASSWORD, false)
        val now = checkNotNull(gate.idleDeadline.check(10_000, 2, interaction = false))
        assertNotEquals(old, now)
        gate.lockIfIdle(old)
        assertEquals(VaultState.Unlocked, vault.state())
        gate.lockIfIdle(now)
        assertEquals(VaultState.Locked, vault.state())
    }

    @Test fun restartAfterEveryCombinationOfEraseFailures() {
        for (mask in 0..7) {
            val vault = fake()
            var alias = true; var wrapped = FakeVault.SESSION_KEY.copyOf(); var mark = false
            val attempted = mutableListOf<Int>()
            fun attempt(bit: Int, action: () -> Unit) { attempted += bit; if (mask and bit != 0) error("unavailable"); action() }
            fun store() = object : RevocableSessionStore() {
                override fun save(key: ByteArray) { wrapped = key.copyOf(); alias = true; mark = false }
                override fun lockedMark() = mark
                override fun unwrap() = if (alias && wrapped.isNotEmpty()) wrapped.copyOf() else null
                override fun deleteAlias() = attempt(1) { alias = false }
                override fun deleteWrapper() = attempt(2) { wrapped = byteArrayOf() }
                override fun markLocked() = attempt(4) { mark = true }
            }
            val gate = SessionGate(vault, store()); gate.remember()
            val failure = runCatching { gate.lock() }.exceptionOrNull()
            assertEquals(listOf(1, 2, 4), attempted)
            assertEquals(mask == 7, failure != null)
            assertEquals(VaultState.Locked, gate.resolve())
            assertEquals(if (mask == 7) VaultState.Unlocked else VaultState.Locked, SessionGate(vault, store()).resolve())
        }
    }
}
