package io.acaz.ssync

import android.content.Context
import android.util.Log
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import java.util.UUID
import java.util.concurrent.atomic.AtomicInteger
import javax.crypto.Cipher
import org.junit.After
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

/** Local-only RealVault preconditions: every call fails before any socket is opened. */
class RealVaultOfflinePreconditionDeviceTest {
    private val context = InstrumentationRegistry.getInstrumentation().targetContext
    private lateinit var root: File

    @Before
    fun dirs() {
        root = File(context.cacheDir, "realvault-offline-${UUID.randomUUID()}")
        assertTrue(File(root, "data").mkdirs() && File(root, "cache").mkdirs())
    }

    @After
    fun cleanup() {
        assertTrue(root.deleteRecursively())
    }

    @Test
    fun freshStoreMapsLocalPreconditionsAndPersistsNothing() {
        val vault = SsyncVault.open(File(root, "data").path, File(root, "cache").path)
        assertEquals(VaultState.NotConfigured, vault.state())

        fun notConfigured(call: () -> Unit) = assertThrows(SsyncError.NotConfigured::class.java, call)
        notConfigured { vault.unlock_with_password("synthetic-password") }
        notConfigured { vault.unlock_with_recovery_key("synthetic-recovery") }
        notConfigured { vault.unlock_with_session_key(ByteArray(32)) }
        notConfigured { vault.unlock_with_session_key(ByteArray(16)) }
        notConfigured { vault.unlock_with_session_key(ByteArray(31)) }
        notConfigured { vault.export_session_key() }
        notConfigured { vault.changePassword(PasswordChangeAuth.CurrentPassword("synthetic-old"), "synthetic-new") }
        notConfigured { vault.changePassword(PasswordChangeAuth.RecoveryKey("synthetic-recovery"), "synthetic-new") }

        val url = "https://fixture.invalid"
        val token = "fixtureonlytoken0123456789abcdef"
        fun invalid(message: String, call: () -> Unit) =
            assertEquals(message, assertThrows(SsyncError.InvalidArgument::class.java, call).message)
        invalid("invalid bearer token") { vault.probe_server(url, "fixture-only-token") }
        invalid("invalid bearer token") { vault.probe_server(url, "$token.") }
        invalid("invalid server URL") { vault.probe_server("ftp://fixture.invalid", token) }
        invalid("invalid server URL") { vault.probe_server("$url/$token", token) }
        invalid("invalid bearer token") { vault.createVault(url, "fixture-only-token", "dev", "synthetic-password") }
        invalid("invalid bearer token") { vault.configure(url, "fixture-only-token", "dev") }

        assertEquals(VaultState.NotConfigured, vault.state())
        assertFalse(File(root, "data/header").exists())
    }

    @Test
    fun preCancelledQueueDrainIsCancelledBeforeNativePreconditionAndOpensNoSource() {
        val vault = SsyncVault.open(File(root, "data").path, File(root, "cache").path)
        assertEquals(VaultState.NotConfigured, vault.state())
        val opened = AtomicInteger()
        // Control: the same drain, not cancelled, reaches the native precondition.
        val control = assertThrows(SsyncError.NotConfigured::class.java) {
            vault.transferRunQueue(1u, { opened.incrementAndGet(); error("source opened") }, null, UploadCancel { false })
        }
        val thrown = assertThrows(SsyncError.Cancelled::class.java) {
            vault.transferRunQueue(1u, { opened.incrementAndGet(); error("source opened") }, null, UploadCancel { true })
        }
        Log.i(TAG, "queue admission control=${control.javaClass.name} preCancelled=${thrown.javaClass.name} opened=${opened.get()}")
        assertEquals(0, opened.get())
        assertEquals(VaultState.NotConfigured, vault.state())
        assertFalse(File(root, "data/header").exists())
    }

    @Test
    fun completeEnrollWithUninitializedAesGcmFailsAndPersistsNothing() {
        val isolated = InstrumentationRegistry.getInstrumentation().context
        val prefs = isolated.getSharedPreferences("biometric_session", Context.MODE_PRIVATE)
        val store = BiometricSessionStore(isolated)
        assertFalse(prefs.contains("iv"))
        assertFalse(prefs.contains("ct"))
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        val key = ByteArray(32) { 0x5A }
        val thrown = assertThrows(IllegalStateException::class.java) { store.completeEnroll(cipher, key) }
        Log.i(TAG, "completeEnroll uninitialized failure: ${thrown.javaClass.name}")
        assertArrayEquals(ByteArray(32), key)
        assertFalse(prefs.contains("iv"))
        assertFalse(prefs.contains("ct"))
    }

    private companion object { const val TAG = "RealVaultOffline" }
}
