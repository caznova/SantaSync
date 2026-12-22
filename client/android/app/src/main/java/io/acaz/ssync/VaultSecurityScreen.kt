package io.acaz.ssync

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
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
            ConnectedDevices(app)
        }
    }
}

/** Every device of this vault with its own token; the one place another device can be signed out. */
@Composable
private fun ConnectedDevices(app: VaultApp) {
    val readers = LocalWindow.current.readers
    val admitted = readers.owner
    val vm = vm { DevicesViewModel(readers.index) }
    val ui by vm.ui.collectAsState()
    LaunchedEffect(vm) { vm.load() }
    val never = stringResource(R.string.server_never)
    val thisDevice = stringResource(R.string.device_this)
    val lastSync = stringResource(R.string.last_sync)
    var confirm by remember { mutableStateOf<RegisteredDevice?>(null) }
    confirm?.let { d ->
        AlertDialog(
            onDismissRequest = { confirm = null },
            title = { Text(stringResource(R.string.device_revoke_title, d.name.ifBlank { d.device_id })) },
            text = { Text(stringResource(R.string.device_revoke_message)) },
            confirmButton = {
                TextButton(onClick = {
                    confirm = null
                    app.command(admitted, WindowAction.Security) { vm.revoke(d.device_id) }
                }) { Text(stringResource(R.string.device_revoke), color = MaterialTheme.colorScheme.error) }
            },
            dismissButton = { TextButton(onClick = { confirm = null }) { Text(stringResource(R.string.cancel)) } },
        )
    }
    Text(stringResource(R.string.devices_title), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.devices_note), style = MaterialTheme.typography.bodySmall)
    ui.error?.let { ErrorLine(it) { vm.launch { vm.load() } } }
    for (d in ui.devices.orEmpty()) {
        // Name and badges share one text node, as elsewhere, so values never collide in UI tests.
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f)) {
                Text(d.name.ifBlank { d.device_id } + if (d.is_current) " · $thisDevice" else "", style = MaterialTheme.typography.bodyMedium)
                Text(
                    d.role.uppercase() + " · $lastSync: " + (d.last_sync_at_ms?.let { formatDateTime(it.toLong()) } ?: never),
                    style = MaterialTheme.typography.bodySmall,
                )
            }
            if (d.canRevoke()) {
                TextButton(onClick = { confirm = d }) { Text(stringResource(R.string.device_revoke), color = MaterialTheme.colorScheme.error) }
            }
        }
    }
    OutlinedButton(
        onClick = { app.command(admitted, WindowAction.Security) { vm.createPairing() } },
        enabled = !ui.busy,
        modifier = Modifier.fillMaxWidth(),
    ) { Text(stringResource(R.string.device_pair_new)) }
    ui.pairing?.let { PairingDialog(it, onDismiss = vm::dismissPairing) }
}

private const val PAIRING_CLIP_LABEL = "sSync pairing link"

/** The code is a live capability: it is shown, copied as sensitive, and forgotten on dismiss or lock. */
@Composable
private fun PairingDialog(qr: QrCodeData, onDismiss: () -> Unit) {
    val context = LocalContext.current
    var copied by remember { mutableStateOf(false) }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.device_pair_title)) },
        text = {
            Column(horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(8.dp)) {
                QrCode(qr)
                Text(stringResource(R.string.device_pair_expires, formatDateTime(qr.expires_at_ms)), style = MaterialTheme.typography.bodySmall)
                if (copied) Text(stringResource(R.string.device_pair_copied), style = MaterialTheme.typography.bodySmall)
            }
        },
        confirmButton = {
            TextButton(onClick = { copySensitive(context, PAIRING_CLIP_LABEL, qr.uri); copied = true }) {
                Text(stringResource(R.string.device_pair_copy))
            }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.ok)) } },
    )
}

/** [QrCodeData.modules] is `width x width` (true = dark). Whole-pixel modules and a 4-module quiet zone keep it crisp. */
@Composable
private fun QrCode(qr: QrCodeData) {
    val description = stringResource(R.string.device_pair_qr_description)
    Canvas(
        Modifier
            .size(240.dp)
            .background(Color.White, RoundedCornerShape(8.dp))
            .padding(8.dp)
            .semantics { contentDescription = description },
    ) {
        val n = qr.width.toInt()
        if (n <= 0 || qr.modules.size != n * n) return@Canvas
        val unit = (size.minDimension / (n + 8)).toInt().toFloat()
        val origin = ((size.minDimension - unit * n) / 2f).toInt().toFloat()
        for ((i, dark) in qr.modules.withIndex()) {
            if (dark) drawRect(Color.Black, Offset(origin + (i % n) * unit, origin + (i / n) * unit), Size(unit, unit))
        }
    }
}
