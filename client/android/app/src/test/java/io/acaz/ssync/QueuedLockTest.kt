package io.acaz.ssync

import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.viewmodel.initializer
import androidx.lifecycle.viewmodel.viewModelFactory
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.UnconfinedTestDispatcher
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.Assert.assertEquals
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
class QueuedLockTest {
    @Test fun recreatedRootCarriesOutLockPressedBeforeIoDispatch() = runTest {
        val io = StandardTestDispatcher(testScheduler)
        Dispatchers.setMain(UnconfinedTestDispatcher(testScheduler))
        val store = ViewModelStore()
        try {
            val gate = SessionGate(fake(), MemorySessionKeyStore())
            fun root() = ViewModelProvider.create(store, viewModelFactory {
                initializer { AppViewModel(gate, io) }
            })[AppViewModel::class]
            val old = root()
            old.refresh()
            old.requestLock() // press on Main; the IO dispatcher hasn't run
            assertEquals(VaultState.Unlocked, gate.state.value)
            store.clear() // MainActivity installs the recreated window's root
            root().refresh()
            assertEquals("clearing the window discarded its accepted Lock", VaultState.Locked, gate.state.value)
        } finally { store.clear(); Dispatchers.resetMain() }
    }
}
