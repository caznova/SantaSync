package io.acaz.ssync

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.navigation.NavHostController
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/** Auto-lock choices in seconds; 0 = off (matches iOS 5/15/30/60 min + 1 min). */
val AUTO_LOCK_CHOICES: List<Long> = listOf(0L, 60L, 300L, 900L, 1800L, 3600L)

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun VaultSecurityControls(
    app: VaultApp,
    nav: NavHostController,
    showLockActions: Boolean = true,
) {
    val session = LocalWindow.current
    val admitted = session.readers.owner
    val context = LocalContext.current
    val available = remember { biometricAvailable(context) }
    var biometric by remember(app.currentSlotId) {
        mutableStateOf(app.settings.biometricEnabled && app.biometricStore.hasEnrolled())
    }
    var lockOnBackground by remember { mutableStateOf(app.settings.lockOnBackground) }
    var autoLock by remember { mutableStateOf(app.settings.autoLockSeconds) }
    var error by remember { mutableStateOf<Int?>(null) }
    val title = stringResource(R.string.biometric_enroll_title)
    val cancel = stringResource(R.string.cancel)

    fun enroll() {
        error = null
        val activity = context.fragmentActivity() ?: return
        val cipher = app.biometricStore.enrollPromptCipher() ?: run { error = R.string.biometric_failed; return }
        promptBiometric(activity, cipher, title, cancel, onSuccess = { authorized ->
            app.command(admitted, WindowAction.Security) {
                val ok = withContext(Dispatchers.IO) {
                    try {
                        val key = app.gate.exportSessionKey()
                        app.biometricStore.completeEnroll(authorized, key) // erases key
                        true
                    } catch (_: Exception) { false }
                }
                admitted.publish {
                    biometric = ok; app.settings.biometricEnabled = ok
                    if (!ok) error = R.string.biometric_failed
                }
            }
        }, onFailure = { biometric = false })
    }

    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text(stringResource(R.string.biometric_unlock))
            Text(
                stringResource(if (available) R.string.biometric_note else R.string.biometric_unavailable),
                style = MaterialTheme.typography.bodySmall,
            )
        }
        Switch(
            checked = biometric,
            onCheckedChange = { on ->
                if (on) enroll() else {
                    biometric = false
                    app.settings.biometricEnabled = false
                    app.biometricStore.clear()
                }
            },
            modifier = Modifier.testTag("biometric-unlock"),
            enabled = available || biometric,
        )
    }
    error?.let { Text(stringResource(it), color = MaterialTheme.colorScheme.error) }

    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text(stringResource(R.string.lock_on_background))
            Text(stringResource(R.string.lock_on_background_note), style = MaterialTheme.typography.bodySmall)
        }
        Switch(
            checked = lockOnBackground,
            onCheckedChange = { enabled ->
                lockOnBackground = enabled
                app.settings.lockOnBackground = enabled
            },
            modifier = Modifier.testTag("lock-on-background"),
        )
    }

    Text(stringResource(R.string.auto_lock), style = MaterialTheme.typography.titleSmall)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        for (c in AUTO_LOCK_CHOICES) {
            FilterChip(
                selected = autoLock == c,
                onClick = {
                    autoLock = c
                    app.settings.autoLockSeconds = c
                    app.autoLock.recordActivity()
                },
                label = {
                    Text(
                        if (c == 0L) stringResource(R.string.auto_lock_off)
                        else stringResource(R.string.auto_lock_minutes, c / 60),
                    )
                },
            )
        }
    }
    Text(stringResource(R.string.auto_lock_note), style = MaterialTheme.typography.bodySmall)

    Button(
        onClick = { nav.navigate(Routes.CHANGE_PASSWORD) },
        modifier = Modifier.fillMaxWidth(),
    ) {
        Text(stringResource(R.string.change_password_title))
    }

    OutlinedButton(
        onClick = { nav.navigate(Routes.ROTATE_RECOVERY_KEY) },
        modifier = Modifier.fillMaxWidth(),
    ) {
        Text(stringResource(R.string.rotate_recovery_title))
    }

    if (showLockActions) {
        Row(
            Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            OutlinedButton(
                onClick = {
                    app.command(admitted, WindowAction.Security) {
                        withContext(Dispatchers.IO) { app.gate.fromWindow(session.epoch) { app.gate.lock() } }
                    }
                },
                modifier = Modifier.weight(1f),
            ) {
                Text(stringResource(R.string.lock_now))
            }
            OutlinedButton(
                onClick = {
                    app.command(admitted, WindowAction.Security) {
                        withContext(Dispatchers.IO) { app.lockAndRequirePassword(session.epoch) }
                    }
                },
                modifier = Modifier.weight(1f),
            ) {
                Text(stringResource(R.string.lock_require_password))
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
fun VaultSecurityScreen(app: VaultApp, nav: NavHostController) {
    Scaffold { pad ->
        Column(
            Modifier.padding(pad).fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                BackButton { nav.popBackStack() }
                Text(stringResource(R.string.vault_security_title), style = MaterialTheme.typography.titleLarge)
            }
            VaultSecurityControls(app, nav, showLockActions = true)
        }
    }
}
