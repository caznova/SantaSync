package io.acaz.ssync

import kotlinx.coroutines.*
import kotlinx.coroutines.test.runTest
import java.util.concurrent.CountDownLatch
import org.junit.Assert.*
import org.junit.Test

class SessionAndSearchTest {
    @Test fun whiteSpacePasswordAndBrokenWrapperStillGivePasswordOnlySession() = runTest {
        val base = fake().also { it.lock() }
        val v = object : SsyncVault by base {
            override fun unlock_with_password(password: String) {
                assertEquals("   ", password); base.unlock_with_password(FakeVault.PASSWORD)
            }
        }
        val keys = object : SessionKeyStore {
            override fun save(key: ByteArray) { throw java.security.ProviderException() }
            override fun load(): ByteArray? = error("must not retry uncertain session")
            override fun clear() = Unit
        }
        val gate = SessionGate(v, keys)
        val m = SetupViewModel(v, gate)
        m.unlock("   ", false)
        assertTrue(m.ui.value.unlocked); assertFalse(m.ui.value.sessionSaved)
        assertEquals(VaultState.Unlocked, base.state())
        base.lock(); assertEquals(VaultState.Locked, gate.resolve())
    }

    @Test fun oldBlockingSearchDoesNotDelayOrReplaceNewQuery() = runTest {
        val base = fake(); val started = CompletableDeferred<Unit>(); val release = CountDownLatch(1)
        val vault = object : SsyncVault by base {
            override fun search(query: String, offset: UInt, limit: UInt): List<Node> {
                if (query == "old") { started.complete(Unit); release.await() }
                return base.search(query, offset, limit)
            }
        }
        val model = SearchViewModel(vault)
        val old = launch { model.setQuery("old") }
        try {
            started.await(); model.setQuery("readme")
            assertEquals("readme.txt", model.ui.value.results.single().name)
        } finally { release.countDown() }
        old.join(); assertEquals("readme.txt", model.ui.value.results.single().name)
    }
}
