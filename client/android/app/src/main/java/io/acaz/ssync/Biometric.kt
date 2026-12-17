package io.acaz.ssync

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.content.ContextWrapper
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.PersistableBundle
import androidx.biometric.BiometricManager
import androidx.biometric.BiometricPrompt
import androidx.core.content.ContextCompat
import androidx.fragment.app.FragmentActivity
import javax.crypto.Cipher

internal tailrec fun Context.fragmentActivity(): FragmentActivity? = when (this) {
    is FragmentActivity -> this
    is ContextWrapper -> baseContext.fragmentActivity()
    else -> null
}

/** True when a strong biometric is enrolled and usable on this device. */
internal fun biometricAvailable(context: Context): Boolean =
    BiometricManager.from(context).canAuthenticate(BiometricManager.Authenticators.BIOMETRIC_STRONG) ==
        BiometricManager.BIOMETRIC_SUCCESS

/**
 * Shows a BiometricPrompt bound to [cipher] (CryptoObject). [onSuccess] receives the authorized cipher;
 * [onFailure] is called on a hard error or cancel. Nothing secret is logged or shown.
 */
internal fun promptBiometric(
    activity: FragmentActivity,
    cipher: Cipher,
    title: String,
    negative: String,
    onSuccess: (Cipher) -> Unit,
    onFailure: () -> Unit,
) {
    val prompt = BiometricPrompt(activity, ContextCompat.getMainExecutor(activity), object : BiometricPrompt.AuthenticationCallback() {
        override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
            val authorized = result.cryptoObject?.cipher
            if (authorized != null) onSuccess(authorized) else onFailure()
        }
        override fun onAuthenticationError(errorCode: Int, errString: CharSequence) = onFailure()
    })
    val info = BiometricPrompt.PromptInfo.Builder()
        .setTitle(title)
        .setNegativeButtonText(negative)
        .setAllowedAuthenticators(BiometricManager.Authenticators.BIOMETRIC_STRONG)
        .build()
    prompt.authenticate(info, BiometricPrompt.CryptoObject(cipher))
}

/** Copies a secret, marks it sensitive (API 33+) and clears the clipboard after [clearAfterMs] if unchanged. */
internal fun copySensitive(context: Context, label: String, secret: String, clearAfterMs: Long = 60_000L) {
    val cm = context.getSystemService(ClipboardManager::class.java) ?: return
    val clip = ClipData.newPlainText(label, secret)
    clip.description.extras = PersistableBundle().apply {
        if (Build.VERSION.SDK_INT >= 33) putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true)
        else putBoolean("android.content.extra.IS_SENSITIVE", true)
    }
    cm.setPrimaryClip(clip)
    Handler(Looper.getMainLooper()).postDelayed({ clearClipboardIf(cm, label) }, clearAfterMs)
}

internal fun clearClipboardIf(cm: ClipboardManager, label: String) {
    try {
        val current = cm.primaryClipDescription ?: return
        if (current.label?.toString() == label) {
            if (Build.VERSION.SDK_INT >= 28) cm.clearPrimaryClip() else cm.setPrimaryClip(ClipData.newPlainText("", ""))
        }
    } catch (_: SecurityException) { /* not focused; the sensitive flag still hides the preview */ }
}

internal const val RECOVERY_CLIP_LABEL = "sSync recovery key"
