package io.acaz.ssync

import android.content.Context
import android.content.SharedPreferences
import android.os.SystemClock
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/** Holds the vault session key, wrapped. [save] borrows its argument; [load] returns an owned buffer to erase. */
interface SessionKeyStore {
    fun save(key: ByteArray)
    fun load(): ByteArray?
    fun clear()
}

/** Independent erasures: any one durable success prevents a later automatic restore. */
abstract class RevocableSessionStore : SessionKeyStore {
    protected abstract fun lockedMark(): Boolean
    protected abstract fun unwrap(): ByteArray?
    protected abstract fun deleteAlias()
    protected abstract fun deleteWrapper()
    protected abstract fun markLocked()
    final override fun load() = if (lockedMark()) null else unwrap()
    final override fun clear() {
        var recorded = false
        for (action in listOf(::deleteAlias, ::deleteWrapper, ::markLocked)) {
            try { action(); recorded = true } catch (_: Exception) { /* still try both other stores */ }
        }
        if (!recorded) throw SsyncError.SessionEraseFailed()
    }
}

/** AES-GCM wrap with a non-exportable Android Keystore key; only IV and ciphertext reach SharedPreferences. */
class KeystoreSessionKeyStore(
    private val context: Context,
    val slotId: String = HostInstanceSlot.DEFAULT_ID,
) : RevocableSessionStore() {
    private val markName: String =
        if (slotId == HostInstanceSlot.DEFAULT_ID) "session-locked" else "session-locked-$slotId"
    private val prefsName: String =
        if (slotId == HostInstanceSlot.DEFAULT_ID) "session" else "session_$slotId"
    private val keyAlias: String =
        if (slotId == HostInstanceSlot.DEFAULT_ID) ALIAS else "${ALIAS}_$slotId"
    private val mark get() = context.noBackupFilesDir.resolve(markName)
    override fun lockedMark() = !java.nio.file.Files.notExists(mark.toPath())
    private val prefs: SharedPreferences = context.getSharedPreferences(prefsName, Context.MODE_PRIVATE)

    private fun wrapKey(): SecretKey {
        val ks = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (ks.getKey(keyAlias, null) as? SecretKey)?.let { return it }
        val gen = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        gen.init(
            KeyGenParameterSpec.Builder(keyAlias, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build(),
        )
        return gen.generateKey()
    }

    override fun save(key: ByteArray) {
        val c = Cipher.getInstance(TRANSFORM)
        c.init(Cipher.ENCRYPT_MODE, wrapKey())
        val ct = c.doFinal(key)
        val saved = prefs.edit()
            .putString("iv", Base64.encodeToString(c.iv, Base64.NO_WRAP))
            .putString("ct", Base64.encodeToString(ct, Base64.NO_WRAP))
            .commit()
        if (!saved) throw SsyncError.Io("Could not save session")
        java.nio.file.Files.deleteIfExists(mark.toPath())
    }

    override fun unwrap(): ByteArray? {
        val iv = prefs.getString("iv", null) ?: return null
        val ct = prefs.getString("ct", null) ?: return null
        return try {
            val c = Cipher.getInstance(TRANSFORM)
            val alias = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }.getKey(keyAlias, null) ?: return null
            c.init(Cipher.DECRYPT_MODE, alias, GCMParameterSpec(128, Base64.decode(iv, Base64.NO_WRAP)))
            c.doFinal(Base64.decode(ct, Base64.NO_WRAP))
        } catch (e: java.security.GeneralSecurityException) {
            clear()
            null
        }
    }

    override fun deleteAlias() { KeyStore.getInstance("AndroidKeyStore").apply { load(null); deleteEntry(keyAlias) } }
    override fun deleteWrapper() {
        if (!prefs.edit().clear().commit()) throw SsyncError.Io("Could not clear session")
    }
    override fun markLocked() { mark.outputStream().use { it.fd.sync() } }

    private companion object {
        const val ALIAS = "ssync_session_wrap"
        const val TRANSFORM = "AES/GCM/NoPadding"
    }
}

/** Decides which top-level screen to show and keeps the wrapped session key in step with the vault. */
class SessionGate(private val vault: SsyncVault, private val keys: SessionKeyStore,
                  private val onReset: () -> Unit = {}, private val onLock: () -> Unit = {},
                  private val onUnlock: () -> Unit = {}, private val retire: () -> Unit = {},
                  private val renew: () -> Unit = {}, private val drain: () -> Unit = {},
                  private val passwordOnly: () -> Unit = {}, private val beforeReset: (abandonUnresolved: Boolean) -> Unit = {},
                  private val resetFinished: () -> Unit = {},
                  private val pendingForget: () -> (() -> Unit)? = { null },
                  private val cleanupVault: SsyncVault = vault,
                  private val onStateChanged: () -> Unit = {}) {
    // Same lifetime as the application's gate. An accepted command outlives its window;
    // its captured epoch/readers still decide whether it may act on the installation.
    internal val commands = kotlinx.coroutines.CoroutineScope(kotlinx.coroutines.SupervisorJob() + kotlinx.coroutines.Dispatchers.IO)
    internal val state = kotlinx.coroutines.flow.MutableStateFlow<VaultState?>(null)
    internal val idleDeadline = IdleDeadline()
    internal val epoch = kotlinx.coroutines.flow.MutableStateFlow(0L)
    private val failure = kotlinx.coroutines.flow.MutableStateFlow<SsyncError?>(null)
    internal val error: kotlinx.coroutines.flow.StateFlow<SsyncError?> get() = failure
    private var suppressRestore = false
    private var cold = true
    internal val retryForget = kotlinx.coroutines.flow.MutableStateFlow(false)
    /** Set only while [retryAbandoningUnresolved] replays the approved Forget. */
    private var abandonUnresolved = false

    /** Blocking. Tries the wrapped session key when the vault is locked. */
    @Synchronized fun resolve(): VaultState {
        return try {
            // Replacing windows runs resolve again. Never turn a persistent cleanup fault
            // into an automatic reset loop, or admit a worker while it is outstanding.
            if (retryForget.value) return VaultState.Locked
            if (cold) {
                val cleanup = try { pendingForget() } catch (e: SsyncError) { retryForget.value = true; throw e }
                cold = false
                // A worker may already hold the startup owner. Replay through precisely the
                // same retire/drain/renew boundary as the original confirmed command.
                if (cleanup != null) try { resetApproved(cleanup) }
                catch (e: SsyncError) { retryForget.value = true; throw e }
            }
            restore().also {
                if (it == VaultState.Unlocked && state.value != VaultState.Unlocked) {
                    onUnlock()
                    publishUnlocked()
                } else publishState(it)
            }
        } catch (e: SsyncError) { publishState(VaultState.Locked); failure.value = e; throw e }
    }

    @Synchronized internal fun retryApproved(window: Long) = fromWindow(window) {
        if (retryForget.value) {
            cold = true
            retryForget.value = false
            resolve()
        }
    }

    /** Retry of the approved Forget with the separately confirmed abandonment of the unresolved
     * export creations it named. Exactly the replay of [retryApproved], except that the export
     * half is told to abandon. The plain retry, the cleanup-only unlock and the cold replay of a
     * later process never abandon anything. */
    @Synchronized internal fun retryAbandoningUnresolved(window: Long) = fromWindow(window) {
        if (!retryForget.value) return@fromWindow
        abandonUnresolved = true
        try { retryApproved(window) } finally { abandonUnresolved = false }
    }

    /** The naming confirmation of the unresolved export creations. Authenticates like
     * [unlockForForget] when the wrapped key is gone (an explicit lock discards it), then replays
     * exactly as [retryAbandoningUnresolved]. Never publishes Unlocked or keeps the secret. */
    @Synchronized internal fun abandonUnresolvedForForget(window: Long, secret: String, recovery: Boolean) = fromWindow(window) {
        if (!retryForget.value) return@fromWindow
        try {
            drain()
            if (secret.isNotEmpty()) {
                if (recovery) cleanupVault.unlock_with_recovery_key(secret) else cleanupVault.unlock_with_password(secret)
            }
            retryAbandoningUnresolved(window)
        } catch (e: SsyncError) {
            failure.value = e
            throw e
        } finally { cleanupVault.lock(); onLock() }
    }

    /** Cleanup-only authentication. Never publishes Unlocked or schedules transfers. The existing
     * wrapped key may be used, but an explicitly locked/password-only session stays password-only. */
    @Synchronized internal fun forgetSessionKey(): ByteArray {
        if (cleanupVault.state() == VaultState.Unlocked) return cleanupVault.export_session_key()
        val key = try { keys.load() } catch (_: Exception) { null } ?: throw SsyncError.Locked()
        try {
            cleanupVault.unlock_with_session_key(key)
            return cleanupVault.export_session_key()
        } finally { key.fill(0); cleanupVault.lock() }
    }

    @Synchronized internal fun unlockForForget(window: Long, secret: String, recovery: Boolean) = fromWindow(window) {
        if (!retryForget.value) return@fromWindow
        try {
            drain()
            if (recovery) cleanupVault.unlock_with_recovery_key(secret) else cleanupVault.unlock_with_password(secret)
            retryApproved(window)
        } catch (e: SsyncError) {
            failure.value = e
            throw e
        } finally {
            cleanupVault.lock()
            onLock()
        }
    }

    @Synchronized internal fun regrantForForget(window: Long, secret: String, recovery: Boolean,
                                               regrant: (() -> ByteArray) -> Unit) = fromWindow(window) {
        if (!retryForget.value) return@fromWindow
        try {
            drain()
            if (secret.isNotEmpty()) {
                if (recovery) cleanupVault.unlock_with_recovery_key(secret) else cleanupVault.unlock_with_password(secret)
            }
            regrant(::forgetSessionKey)
            retryApproved(window)
        } catch (e: SsyncError) { failure.value = e; throw e }
        finally { cleanupVault.lock(); onLock() }
    }

    /** Admission and resolve (which can itself publish a gate error) are atomic with reset. */
    @Synchronized internal fun admitWorker(installation: Installation) = installation.current && resolve() == VaultState.Unlocked && installation.current

    /** A dispatched window action may enter IO only after its root has been replaced. */
    @Synchronized internal fun fromWindow(window: Long, action: () -> Unit) {
        if (window != epoch.value) return
        try { action() } catch (_: SsyncError) { /* resolve/lock/reset published under this monitor */ }
    }

    private fun restore(): VaultState {
        val s = vault.state()
        if (s != VaultState.Locked) return s
        if (suppressRestore) return s
        val key = try { keys.load() } catch (_: Exception) {
            suppressRestore = true
            try { keys.clear() } catch (_: Exception) { /* remain password-only */ }
            null
        } ?: return s
        return try {
            drain()
            vault.unlock_with_session_key(key)
            VaultState.Unlocked
        } catch (e: SsyncError.WrongPassword) {
            discard(); VaultState.Locked
        } catch (e: SsyncError.Corrupt) {
            discard(); throw e
        } catch (e: SsyncError.Locked) {
            VaultState.Locked
        } finally {
            key.fill(0)
        }
    }

    /** Serialize the password call and wrapper update with worker restore and explicit Lock.
     * Returning false means an unlocked, password-only session (for example a failed KeyStore save).
     */
    @Synchronized fun unlock(secret: String, recovery: Boolean, window: Long = epoch.value): Boolean {
        if (window != epoch.value) throw SsyncError.Cancelled()
        drain()
        if (recovery) vault.unlock_with_recovery_key(secret) else vault.unlock_with_password(secret)
        onUnlock()
        val saved = try { remember(); true } catch (_: Exception) { discard(); passwordOnly(); false }
        publishUnlocked()
        return saved
    }

    /** Biometric unlock: [key] was unwrapped by a BiometricPrompt-authorized cipher. Always erased. */
    @Synchronized fun unlockWithSessionKey(key: ByteArray, window: Long = epoch.value): Boolean {
        try {
            if (window != epoch.value) throw SsyncError.Cancelled()
            drain()
            vault.unlock_with_session_key(key)
        } finally { key.fill(0) }
        onUnlock()
        val saved = try { remember(); true } catch (_: Exception) { discard(); passwordOnly(); false }
        publishUnlocked()
        return saved
    }

    /** Session key for biometric enrollment; the caller must erase it. */
    @Synchronized fun exportSessionKey(): ByteArray = vault.export_session_key()

    @Synchronized internal fun canReturnToDocuments(owner: Installation): Boolean =
        owner.current && state.value == VaultState.Unlocked && !suppressRestore

    /** After a successful password or recovery key unlock. */
    @Synchronized fun remember() {
        val key = vault.export_session_key()
        try {
            keys.save(key)
            suppressRestore = false
            failure.value = null
        } finally {
            key.fill(0)
        }
    }

    private fun discard() {
        suppressRestore = true
        try { keys.clear() } catch (_: Exception) { /* access remains disabled */ }
    }

    private fun closeSession() {
        suppressRestore = true
        try { keys.clear() } catch (_: Exception) {
            throw SsyncError.SessionEraseFailed()
        } finally {
            try { vault.lock() } finally {
                publishState(VaultState.Locked)
                onLock()
            }
        }
    }

    private inline fun replaceWindows(action: () -> Unit) {
        retire()
        try { action() } catch (e: SsyncError) { failure.value = e; throw e }
        finally { renew(); epoch.value++ }
    }

    private fun publishUnlocked() {
        idleDeadline.reset(SystemClock.elapsedRealtime())
        publishState(VaultState.Unlocked)
    }

    private fun publishState(next: VaultState) {
        val changed = state.value != next
        state.value = next
        if (changed) onStateChanged()
    }

    @Synchronized internal fun lockIfIdle(ticket: Long) {
        if (state.value == VaultState.Unlocked && idleDeadline.isExpired(ticket)) fromWindow(epoch.value) { lock() }
    }

    @Synchronized fun lock() = replaceWindows { closeSession() }

    @Synchronized fun reset() = resetApproved {}

    /** Re-check and retire the approval's owner under the gate, not at dialog dismissal. */
    @Synchronized internal fun confirmReset(window: Long, authorize: () -> Boolean, cleanup: () -> Unit): Boolean {
        if (window != epoch.value) return true // the confirming window no longer exists
        if (!authorize()) return false
        try { resetApproved(cleanup) } catch (_: SsyncError) {
            // The journal, not whatever notifications are visible now, is the approval.
            retryForget.value = try { pendingForget() != null } catch (_: SsyncError) { true }
            if (retryForget.value) publishState(VaultState.Locked)
        }
        return true
    }

    private fun resetApproved(cleanup: () -> Unit) = replaceWindows {
        beforeReset(abandonUnresolved)
        closeSession()
        drain()
        vault.reset()
        try {
            try { onReset() } finally { cleanup() }
            resetFinished()
        } finally { publishState(VaultState.NotConfigured) }
        retryForget.value = false
        failure.value = null
    }
}
