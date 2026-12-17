package io.acaz.ssync

import android.content.Context
import android.content.SharedPreferences
import android.os.Build
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyPermanentlyInvalidatedException
import android.security.keystore.KeyProperties
import android.util.Base64
import java.security.GeneralSecurityException
import java.security.KeyStore
import java.security.UnrecoverableKeyException
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Wraps the vault session key behind a biometric prompt.
 *
 * The AES-256-GCM key (`ssync_biometric_wrap`) never leaves the Android Keystore: it requires a
 * strong biometric for every use and is permanently invalidated when the biometric enrollment
 * changes. Only the Base64 `iv` and `ct` of the wrapped key reach `SharedPreferences`; the
 * plaintext session key exists only in the short-lived buffers this class returns, and never
 * appears in a log, an exception message or a preference.
 *
 * Enrolling: [enrollPromptCipher] -> BiometricPrompt(CryptoObject) -> [completeEnroll].
 * Unlocking: [unlockPromptCipher] -> BiometricPrompt(CryptoObject) -> [unwrap].
 */
class BiometricSessionStore(
    private val context: Context,
    val slotId: String = HostInstanceSlot.DEFAULT_ID,
) {
    private val prefsName: String =
        if (slotId == HostInstanceSlot.DEFAULT_ID) "biometric_session" else "biometric_session_$slotId"
    private val keyAlias: String =
        if (slotId == HostInstanceSlot.DEFAULT_ID) ALIAS else "${ALIAS}_$slotId"
    private val prefs: SharedPreferences =
        context.getSharedPreferences(prefsName, Context.MODE_PRIVATE)

    /** True when a biometric-wrapped session key is stored on this device. */
    fun hasEnrolled(): Boolean = prefs.contains("iv") && prefs.contains("ct")

    private fun wrapKey(): SecretKey {
        val ks = KeyStore.getInstance(ANDROID_KEY_STORE).apply { load(null) }
        (ks.getKey(keyAlias, null) as? SecretKey)?.let { return it }
        val gen = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, ANDROID_KEY_STORE)
        val builder = KeyGenParameterSpec.Builder(keyAlias, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
            .setUserAuthenticationRequired(true)
            .setInvalidatedByBiometricEnrollment(true)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            builder.setUserAuthenticationParameters(0, KeyProperties.AUTH_BIOMETRIC_STRONG)
        } else {
            // API 29: every use must be authorized by a fresh user authentication.
            @Suppress("DEPRECATION")
            builder.setUserAuthenticationValidityDurationSeconds(-1)
        }
        gen.init(builder.build())
        return gen.generateKey()
    }

    /** A ready-to-prompt ENCRYPT cipher for the enrollment dialog; null when the Keystore fails. */
    fun enrollPromptCipher(): Cipher? = try {
        Cipher.getInstance(TRANSFORM).apply { init(Cipher.ENCRYPT_MODE, wrapKey()) }
    } catch (_: Exception) {
        null
    }

    /** Stores the session key wrapped by the prompt-authenticated [cipher]. Always erases [sessionKey]. */
    fun completeEnroll(cipher: Cipher, sessionKey: ByteArray) {
        try {
            val ct = cipher.doFinal(sessionKey)
            val saved = prefs.edit()
                .putString("iv", Base64.encodeToString(cipher.iv, Base64.NO_WRAP))
                .putString("ct", Base64.encodeToString(ct, Base64.NO_WRAP))
                .commit()
            if (!saved) throw SsyncError.Io("Could not save the biometric session")
        } finally {
            sessionKey.fill(0)
        }
    }

    /**
     * A ready-to-prompt DECRYPT cipher for the unlock dialog. Returns null when nothing is
     * enrolled or when the key was permanently invalidated (new fingerprint/face); the stale
     * wrapper is cleared in that case so the next unlock asks for the password.
     */
    fun unlockPromptCipher(): Cipher? {
        val iv = prefs.getString("iv", null) ?: return null
        return try {
            val ks = KeyStore.getInstance(ANDROID_KEY_STORE).apply { load(null) }
            val key = ks.getKey(keyAlias, null) as? SecretKey ?: return null
            Cipher.getInstance(TRANSFORM).apply {
                init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, Base64.decode(iv, Base64.NO_WRAP)))
            }
        } catch (_: KeyPermanentlyInvalidatedException) {
            clear(); null
        } catch (_: UnrecoverableKeyException) {
            clear(); null
        } catch (_: GeneralSecurityException) {
            null
        }
    }

    /** Unwraps the session key with the prompt-authenticated [cipher]; null when there is none. */
    fun unwrap(cipher: Cipher): ByteArray? {
        val ct = prefs.getString("ct", null) ?: return null
        return try {
            cipher.doFinal(Base64.decode(ct, Base64.NO_WRAP))
        } catch (_: GeneralSecurityException) {
            null
        }
    }

    /** Drops the Keystore key and the wrapper. Erasing either half leaves nothing usable behind. */
    fun clear() {
        try { KeyStore.getInstance(ANDROID_KEY_STORE).apply { load(null); deleteEntry(keyAlias) } }
        catch (_: Exception) { /* the wrapper alone is useless without the key */ }
        try { prefs.edit().clear().commit() }
        catch (_: Exception) { /* a stale wrapper is never accepted: unwrap needs the Keystore key */ }
    }

    private companion object {
        const val ALIAS = "ssync_biometric_wrap"
        const val ANDROID_KEY_STORE = "AndroidKeyStore"
        const val TRANSFORM = "AES/GCM/NoPadding"
    }
}
