package io.acaz.ssync

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
class DevicePairingTest {
    private val link = "ssync://pair?u=https%3A%2F%2Fvault.example%2Fv&c=AB12-CD34"

    private fun joined(): FakeVault = FakeVault(tmp(), tmp()).also {
        it.joinWithPairingUri(link, "Tablet")
        it.unlock_with_password(FakeVault.PASSWORD)
    }

    @Test fun pairingUriParserMirrorsTheCore() {
        assertEquals("https://vault.example/v" to "AB12-CD34", parsePairingUri(link))
        assertEquals("https://h/v" to "x", parsePairingUri("  ssync://pair?c=x&u=https%3A%2F%2Fh%2Fv  "))
        assertEquals("https://h/a+b" to "x", parsePairingUri("ssync://pair?u=https%3A%2F%2Fh%2Fa%2Bb&c=x"))
        for (bad in listOf("", "ssync://pair", "ssync://pair?u=https%3A%2F%2Fx", "ssync://pair?c=x",
            "ssync://pair?u=javascript%3Aalert(1)&c=x", "ssync://pair?u=https%3A%2F%2Fh&c=%ZZ",
            "https://example.com/?u=https%3A%2F%2Fh&c=x", "ssync://evil?u=https%3A%2F%2Fh&c=x")) {
            assertNull(bad, parsePairingUri(bad))
        }
    }

    @Test fun joiningWithAPairingUriConfiguresThisDeviceWithItsOwnTokenAndStaysLocked() {
        val v = FakeVault(tmp(), tmp())
        val claimed = v.joinWithPairingUri(link, "Tablet")
        assertEquals("https://vault.example/v", claimed.server_url)
        assertEquals("Tablet", claimed.device_name)
        assertNotEquals(FakeVault.SERVER_TOKEN, claimed.token)
        // The claim is not an unlock: only the vault password (or recovery key) opens it.
        assertEquals(VaultState.Locked, v.state())
        assertThrows(SsyncError.WrongPassword::class.java) { v.unlock_with_password("nope") }
        assertThrows(SsyncError.Locked::class.java) { v.listDevices() }
        v.unlock_with_password(FakeVault.PASSWORD)
        assertEquals(VaultState.Unlocked, v.state())
        assertEquals("Tablet", v.listDevices().single().name)
    }

    @Test fun setupJoinAsksOnlyForThePasswordAfterwards() = runTest {
        val d = StandardTestDispatcher(testScheduler)
        val v = FakeVault(tmp(), tmp())
        val m = SetupViewModel(v, SessionGate(v, MemorySessionKeyStore()), d, kotlinx.coroutines.CoroutineScope(d))
        m.start()
        m.joinWithPairingUri("not a link", "Tablet")
        assertEquals(SetupStep.Server, m.ui.value.step)
        assertTrue(m.ui.value.error is SsyncError.InvalidArgument)
        assertEquals(VaultState.NotConfigured, v.state())
        m.joinWithPairingUri(link, "Tablet")
        assertEquals(SetupStep.Unlock, m.ui.value.step)
        assertNull(m.ui.value.error)
        m.unlock(FakeVault.PASSWORD, false)
        assertTrue(m.ui.value.unlocked)
    }

    @Test fun listDevicesReportsThisDeviceAndLastSyncTimes() = runBlocking {
        val v = joined()
        assertNull(v.lastSyncAtMs())
        assertNull(v.listDevices().single().last_sync_at_ms)
        v.sync_now()
        val local = v.lastSyncAtMs()!!
        assertTrue(local > 0)
        assertEquals(local.toULong(), v.listDevices().single().last_sync_at_ms)
        v.addDevice("Laptop", lastSyncAtMs = 7L)
        assertEquals(7uL, v.listDevices().single { it.name == "Laptop" }.last_sync_at_ms)
        // Another device's clock is reported as-is; only this device tracks the local sync.
        assertEquals(local.toULong(), v.listDevices().single { it.is_current }.last_sync_at_ms)
    }

    @Test fun revokeRemovesOnlyTheNamedDevice() = runBlocking<Unit> {
        val v = joined()
        val laptop = v.addDevice("Laptop")
        v.addDevice("Laptop 2", revocable = false)
        val m = DevicesViewModel(v)
        m.load()
        assertEquals(listOf("Tablet", "Laptop", "Laptop 2"), m.ui.value.devices!!.map { it.name })
        assertTrue(m.ui.value.devices!!.single { it.name == "Laptop" }.canRevoke())
        assertFalse(m.ui.value.devices!!.single { it.name == "Tablet" }.canRevoke())
        assertFalse(m.ui.value.devices!!.single { it.name == "Laptop 2" }.canRevoke())
        m.revoke(laptop.device_id)
        assertEquals(listOf("Tablet", "Laptop 2"), m.ui.value.devices!!.map { it.name })
        assertEquals(listOf("Tablet", "Laptop 2"), v.listDevices().map { it.name })
        assertThrows(SsyncError.NotFound::class.java) { v.revokeDevice(laptop.device_id) }
        assertThrows(SsyncError.Locked::class.java) { FakeVault(tmp(), tmp()).also { it.configure("https://x", FakeVault.SERVER_TOKEN, "t") }.listDevices() }
    }

    @Test fun pairNewDeviceProducesASquareMatrixAndExpires() = runBlocking<Unit> {
        val v = joined()
        val m = DevicesViewModel(v)
        m.createPairing()
        val qr = m.ui.value.pairing!!
        assertEquals("rw", qr.role)
        assertTrue(qr.expires_at_ms > System.currentTimeMillis())
        val n = qr.width.toInt()
        assertEquals(n * n, qr.modules.size)
        assertEquals("https://vault.example/v" to qr.pairing_code, parsePairingUri(qr.uri))
        // corner finder patterns are dark, and the quiet zone is not part of the matrix
        assertTrue(qr.modules[0] && qr.modules[n - 7] && qr.modules[(n - 7) * n])
        m.dismissPairing()
        assertNull(m.ui.value.pairing)
        assertThrows(SsyncError.InvalidArgument::class.java) { v.createDevicePairing(null, "admin", PAIRING_TTL_SECONDS) }
    }

    @Test fun scopedVaultAdmitsDeviceCallsUntilTheWindowRetires() {
        val owner = Installation()
        val scoped = ScopedVault(joined(), owner)
        val other = scoped.listDevices().single()
        scoped.revokeDevice(other.device_id)
        assertTrue(scoped.listDevices().isEmpty())
        owner.retire()
        assertThrows(SsyncError.Cancelled::class.java) { scoped.lastSyncAtMs() }
    }

    @Test fun serverQuotaIsOptionalAndMapped() {
        // A plain server: an older ServerStats/ServerInfo without quota stays valid.
        assertNull(ServerStats(1u, "x", true).quota_bytes)
        assertNull(ServerStats(1u, "x", true).used_bytes)
        assertNull(ServerInfo(1u, "x", true).quota_bytes)
        val v = joined()
        val plain = v.serverStats()
        assertNull(plain.quota_bytes)
        assertNull(plain.used_bytes)
        v.server_quota_bytes = 10_000uL
        v.server_used_bytes = 2_500uL
        assertEquals(10_000uL, v.serverStats().quota_bytes)
        assertEquals(2_500uL, v.serverStats().used_bytes)
        assertEquals(25, percent(2_500L, 10_000L))
    }
}
