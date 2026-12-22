package io.acaz.ssync

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.AddCircleOutline
import androidx.compose.material.icons.rounded.CloudSync
import androidx.compose.material.icons.rounded.Dns
import androidx.compose.material.icons.rounded.Fingerprint
import androidx.compose.material.icons.rounded.Key
import androidx.compose.material.icons.rounded.Lock
import androidx.compose.material.icons.rounded.LockOpen
import androidx.compose.material.icons.rounded.QrCodeScanner
import androidx.compose.material.icons.rounded.Shield
import androidx.compose.material.icons.rounded.Smartphone
import androidx.compose.material.icons.rounded.Visibility
import androidx.compose.material.icons.rounded.VisibilityOff
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

private enum class SetupAction { Join, Create, Pair }

@OptIn(ExperimentalLayoutApi::class)
@Composable
fun SetupScreen(app: VaultApp, editing: Boolean = false, appError: SsyncError? = null, onConnected: (() -> Unit)? = null) {
    val session = LocalWindow.current
    val admitted = session.readers.owner
    val retryForget by app.gate.retryForget.collectAsState()
    if (retryForget && !editing) {
        PendingForgetScreen(app, session.epoch, appError)
        return
    }
    val vm = vm {
        SetupViewModel(
            session.readers.index,
            app.gate,
            window = session.epoch,
            unlockWithRouting = { secret, recovery, autoRoute, window ->
                app.unlockAutoRouting(secret, recovery, autoRoute = autoRoute, window = window)
            },
        )
    }
    val ui by vm.ui.collectAsState()
    val state by app.gate.state.collectAsState()
    LaunchedEffect(state) { if (!editing) vm.start() }
    // Navigation belongs to the editor, not to the durable configure command.
    LaunchedEffect(editing, ui.step) { if (editing && ui.step == SetupStep.Unlock) onConnected?.invoke() }
    val defaultServerUrl = stringResource(R.string.private_default_server_url)
    var url by remember { mutableStateOf(defaultServerUrl) }
    var token by remember { mutableStateOf("") }
    var device by remember { mutableStateOf(android.os.Build.MODEL ?: "") }
    var secret by remember { mutableStateOf("") }
    var showToken by remember { mutableStateOf(false) }
    var showSecret by remember { mutableStateOf(false) }
    var confirmReset by remember { mutableStateOf(false) }
    if (confirmReset) ForgetDialog(app, onDismiss = { confirmReset = false }) { approval ->
        confirmReset = false
        app.command(admitted, WindowAction.Forget) {
            if (!vm.confirmedReset({ approval.authorize(app, admitted) }, { approval.clear(app) })) confirmReset = true
        }
    }
    var recovery by remember { mutableStateOf(false) }
    var createMode by remember { mutableStateOf(false) }
    var pairMode by remember { mutableStateOf(false) }
    var pairingUri by remember { mutableStateOf("") }
    var pasteMiss by remember { mutableStateOf(false) }
    val pendingPairing by app.pendingPairingUri.collectAsState()
    // A scanned link only pre-fills this form: the user still sees the server and confirms the claim.
    // On a configured vault it waits in RAM until an unconfigured Setup appears (e.g. after Add vault).
    LaunchedEffect(pendingPairing, ui.step) {
        val link = pendingPairing ?: return@LaunchedEffect
        if (!editing && ui.step == SetupStep.Server) {
            pairingUri = link; pairMode = true; createMode = false
            app.clearPendingPairingUri()
        }
    }
    var newPassword by remember { mutableStateOf("") }
    var confirmPassword by remember { mutableStateOf("") }
    var active by remember { mutableStateOf(true) }
    var confirmHttp by remember { mutableStateOf<Pair<SetupAction, String>?>(null) }
    LaunchedEffect(ui.step) {
        if (ui.step != SetupStep.Server) {
            token = ""; newPassword = ""; confirmPassword = ""; confirmHttp = null; showToken = false
            pairingUri = ""; pairMode = false
        }
    }
    DisposableEffect(Unit) {
        onDispose {
            active = false
            token = ""; secret = ""; newPassword = ""; confirmPassword = ""; confirmHttp = null
        }
    }
    fun submit(action: SetupAction, address: String) {
        if (!active || ui.busy || device.isBlank()) return
        if (action != SetupAction.Pair && token.isBlank()) return
        if (action == SetupAction.Create && (newPassword.length < MIN_PASSWORD || newPassword != confirmPassword)) return
        val bearer = token; val name = device; val pw = newPassword
        token = ""; newPassword = ""; confirmPassword = ""
        app.command(admitted, WindowAction.Connect) {
            when (action) {
                SetupAction.Join -> vm.connect(address, bearer, name)
                SetupAction.Pair -> vm.joinWithPairingUri(address, name)
                SetupAction.Create -> vm.create(address, bearer, name, pw) { key ->
                    admitted.publish { app.recoveryKey.value = key }
                }
            }
        }
    }
    fun request(action: SetupAction) {
        val address = url.trim()
        if (address.startsWith("http:", ignoreCase = true)) confirmHttp = action to address else submit(action, address)
    }
    confirmHttp?.let { (action, address) ->
        AlertDialog(
            onDismissRequest = { confirmHttp = null },
            text = { Text(stringResource(R.string.http_warning)) },
            confirmButton = {
                TextButton(onClick = {
                    confirmHttp = null
                    if (url.trim() == address && ui.step == SetupStep.Server && !ui.busy) submit(action, address)
                }) { Text(stringResource(R.string.ok)) }
            },
            dismissButton = { TextButton(onClick = { confirmHttp = null }) { Text(stringResource(R.string.cancel)) } },
        )
    }
    val context = androidx.compose.ui.platform.LocalContext.current
    // ZXing Barcode Scanner shares its result as SCAN_RESULT; without it the paste field is the fallback.
    val scanIntent = remember { android.content.Intent("com.google.zxing.client.android.SCAN").putExtra("SCAN_FORMATS", "QR_CODE") }
    val scanner = remember { scanIntent.resolveActivity(context.packageManager) }
    val scan = androidx.activity.compose.rememberLauncherForActivityResult(
        androidx.activity.result.contract.ActivityResultContracts.StartActivityForResult(),
    ) { result ->
        if (result.resultCode == android.app.Activity.RESULT_OK) {
            result.data?.getStringExtra("SCAN_RESULT")?.trim()?.let { pairingUri = it; pasteMiss = false }
        }
    }
    fun pastePairingLink() {
        val clip = context.getSystemService(android.content.ClipboardManager::class.java)?.primaryClip
            ?.getItemAt(0)?.coerceToText(context)?.toString()?.trim().orEmpty()
        if (parsePairingUri(clip) != null) { pairingUri = clip; pasteMiss = false } else pasteMiss = true
    }
    val hostInstances by app.settings.hostInstances.collectAsState()
    val stealthMode = remember(ui.step, session.epoch) { app.settings.stealthLockScreen }
    var explicitSlotId by remember(session.epoch, stealthMode) {
        mutableStateOf(
            if (stealthMode) null
            else app.lockScreenExplicitSlotId?.takeIf { id -> hostInstances.any { it.id == id } },
        )
    }
    val biometricReady = remember(ui.step, session.epoch, explicitSlotId) {
        app.settings.biometricEnabled && app.biometricStore.hasEnrolled() && biometricAvailable(context)
    }
    val promptTitle = stringResource(R.string.biometric_prompt_title)
    val promptCancel = stringResource(R.string.cancel)
    fun biometricUnlock() {
        val activity = context.fragmentActivity() ?: return
        val cipher = app.biometricStore.unlockPromptCipher() ?: run { app.settings.biometricEnabled = false; return }
        promptBiometric(activity, cipher, promptTitle, promptCancel, onSuccess = { authorized ->
            app.command(admitted, WindowAction.Unlock) {
                if (!active) return@command
                val key = app.biometricStore.unwrap(authorized) ?: return@command
                vm.unlockBiometric(key)
            }
        }, onFailure = {})
    }

    Box(
        Modifier
            .fillMaxSize()
            .background(MaterialTheme.colorScheme.background)
            .statusBarsPadding(),
        contentAlignment = Alignment.TopCenter,
    ) {
        Column(
            Modifier
                .widthIn(max = 460.dp)
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp, vertical = 28.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(16.dp),
        ) {
            // Hero Vault Header
            Surface(
                shape = CircleShape,
                color = MaterialTheme.colorScheme.primaryContainer,
                modifier = Modifier.size(68.dp),
            ) {
                Box(contentAlignment = Alignment.Center) {
                    Icon(
                        if (ui.step == SetupStep.Server) Icons.Rounded.Shield else Icons.Rounded.Lock,
                        contentDescription = null,
                        tint = MaterialTheme.colorScheme.primary,
                        modifier = Modifier.size(34.dp),
                    )
                }
            }
            Column(horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text(
                    stringResource(if (ui.step == SetupStep.Server) R.string.setup_title else R.string.unlock_title),
                    style = MaterialTheme.typography.headlineSmall,
                )
                Text(
                    stringResource(R.string.app_name),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            appError?.let { ErrorLine(it) }

            Card(
                modifier = Modifier.fillMaxWidth(),
                shape = RoundedCornerShape(22.dp),
                colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface),
                elevation = CardDefaults.cardElevation(defaultElevation = 2.dp),
            ) {
                Column(
                    Modifier.fillMaxWidth().padding(20.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    if (ui.step == SetupStep.Server) {
                        if (!editing) {
                            if (hostInstances.size > 1) {
                                Row(
                                    Modifier.fillMaxWidth(),
                                    horizontalArrangement = Arrangement.SpaceBetween,
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Text(
                                        stringResource(R.string.host_configuring_label, app.settings.activeInstanceAlias()),
                                        style = MaterialTheme.typography.labelLarge,
                                        color = MaterialTheme.colorScheme.primary,
                                    )
                                    TextButton(
                                        onClick = {
                                            app.command(admitted, WindowAction.Connect) {
                                                withContext(Dispatchers.IO) { app.cancelUnconfiguredHostInstance() }
                                            }
                                        },
                                        enabled = !ui.busy,
                                    ) {
                                        Text(stringResource(R.string.host_back_to_vaults))
                                    }
                                }
                            }
                            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                FilterChip(
                                    selected = !createMode && !pairMode,
                                    onClick = { createMode = false; pairMode = false; newPassword = ""; confirmPassword = "" },
                                    leadingIcon = { Icon(Icons.Rounded.CloudSync, contentDescription = null, modifier = Modifier.size(18.dp)) },
                                    label = { Text(stringResource(R.string.setup_mode_join)) },
                                )
                                FilterChip(
                                    selected = createMode,
                                    onClick = { createMode = true; pairMode = false },
                                    leadingIcon = { Icon(Icons.Rounded.AddCircleOutline, contentDescription = null, modifier = Modifier.size(18.dp)) },
                                    label = { Text(stringResource(R.string.setup_mode_create)) },
                                )
                                FilterChip(
                                    selected = pairMode,
                                    onClick = { pairMode = true; createMode = false; token = "" },
                                    leadingIcon = { Icon(Icons.Rounded.QrCodeScanner, contentDescription = null, modifier = Modifier.size(18.dp)) },
                                    label = { Text(stringResource(R.string.setup_mode_pair)) },
                                )
                            }
                        }
                        if (pairMode) {
                            Text(stringResource(R.string.setup_pair_help), style = MaterialTheme.typography.bodySmall)
                            OutlinedTextField(
                                pairingUri,
                                { pairingUri = it; pasteMiss = false },
                                Modifier.fillMaxWidth(),
                                minLines = 2,
                                maxLines = 4,
                                shape = RoundedCornerShape(12.dp),
                                leadingIcon = { Icon(Icons.Rounded.QrCodeScanner, contentDescription = null) },
                                label = { Text(stringResource(R.string.setup_pair_link)) },
                                isError = pairingUri.isNotEmpty() && parsePairingUri(pairingUri) == null,
                                supportingText = {
                                    // The server the link points at is on screen before it can be claimed.
                                    val target = parsePairingUri(pairingUri)
                                    if (pairingUri.isNotEmpty()) {
                                        if (target == null) Text(stringResource(R.string.setup_pair_link_bad))
                                        else Text(stringResource(R.string.setup_pair_server, target.first))
                                    }
                                },
                                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri),
                            )
                            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                if (scanner != null) {
                                    OutlinedButton(
                                        onClick = { app.autoLock.launchExternalActivity { scan.launch(scanIntent) } },
                                        enabled = !ui.busy,
                                    ) { Text(stringResource(R.string.setup_pair_scan)) }
                                }
                                OutlinedButton(onClick = { pastePairingLink() }, enabled = !ui.busy) {
                                    Text(stringResource(R.string.setup_pair_paste))
                                }
                            }
                            if (pasteMiss) Text(stringResource(R.string.setup_pair_clipboard_empty), style = MaterialTheme.typography.bodySmall)
                        } else {
                            OutlinedTextField(
                                url,
                                { url = it },
                                Modifier.fillMaxWidth(),
                                singleLine = true,
                                shape = RoundedCornerShape(12.dp),
                                leadingIcon = { Icon(Icons.Rounded.Dns, contentDescription = null) },
                                label = { Text(stringResource(R.string.setup_server)) },
                                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri),
                            )
                            OutlinedTextField(
                                token,
                                { token = it },
                                Modifier.fillMaxWidth(),
                                singleLine = true,
                                shape = RoundedCornerShape(12.dp),
                                leadingIcon = { Icon(Icons.Rounded.Key, contentDescription = null) },
                                trailingIcon = {
                                    IconButton(onClick = { showToken = !showToken }) {
                                        Icon(
                                            if (showToken) Icons.Rounded.VisibilityOff else Icons.Rounded.Visibility,
                                            contentDescription = null,
                                        )
                                    }
                                },
                                label = { Text(stringResource(R.string.setup_token)) },
                                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                                visualTransformation = if (showToken) VisualTransformation.None else PasswordVisualTransformation(),
                            )
                        }
                        OutlinedTextField(
                            device,
                            { device = it },
                            Modifier.fillMaxWidth(),
                            singleLine = true,
                            shape = RoundedCornerShape(12.dp),
                            leadingIcon = { Icon(Icons.Rounded.Smartphone, contentDescription = null) },
                            label = { Text(stringResource(R.string.setup_device)) },
                        )
                        if (pairMode) {
                            Button(
                                onClick = { submit(SetupAction.Pair, pairingUri) },
                                modifier = Modifier.fillMaxWidth().height(48.dp),
                                shape = RoundedCornerShape(12.dp),
                                enabled = !ui.busy && device.isNotBlank() && parsePairingUri(pairingUri) != null,
                            ) { Text(stringResource(R.string.setup_pair_continue)) }
                        } else if (createMode && !editing) {
                            OutlinedTextField(
                                newPassword,
                                { newPassword = it },
                                Modifier.fillMaxWidth(),
                                singleLine = true,
                                shape = RoundedCornerShape(12.dp),
                                leadingIcon = { Icon(Icons.Rounded.Lock, contentDescription = null) },
                                label = { Text(stringResource(R.string.new_password)) },
                                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                                visualTransformation = PasswordVisualTransformation(),
                            )
                            OutlinedTextField(
                                confirmPassword,
                                { confirmPassword = it },
                                Modifier.fillMaxWidth(),
                                singleLine = true,
                                shape = RoundedCornerShape(12.dp),
                                leadingIcon = { Icon(Icons.Rounded.Lock, contentDescription = null) },
                                label = { Text(stringResource(R.string.confirm_password)) },
                                isError = confirmPassword.isNotEmpty() && confirmPassword != newPassword,
                                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                                visualTransformation = PasswordVisualTransformation(),
                            )
                            if (newPassword.isNotEmpty() && newPassword.length < MIN_PASSWORD) {
                                Text(stringResource(R.string.password_too_short, MIN_PASSWORD), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall)
                            } else if (confirmPassword.isNotEmpty() && confirmPassword != newPassword) {
                                Text(stringResource(R.string.password_mismatch), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall)
                            }
                            Button(
                                onClick = { request(SetupAction.Create) },
                                modifier = Modifier.fillMaxWidth().height(48.dp),
                                shape = RoundedCornerShape(12.dp),
                                enabled = !ui.busy && url.isNotBlank() && token.isNotBlank() && device.isNotBlank() &&
                                    newPassword.length >= MIN_PASSWORD && newPassword == confirmPassword,
                            ) { Text(stringResource(R.string.setup_create)) }
                        } else {
                            if (ui.notInitialized) {
                                Text(stringResource(R.string.setup_not_initialized), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall)
                            }
                            Button(
                                onClick = { request(SetupAction.Join) },
                                modifier = Modifier.fillMaxWidth().height(48.dp),
                                shape = RoundedCornerShape(12.dp),
                                enabled = !ui.busy && url.isNotBlank() && token.isNotBlank() && device.isNotBlank(),
                            ) { Text(stringResource(R.string.setup_connect)) }
                        }
                    } else if (ui.step == SetupStep.Unlock && !editing) {
                        if (!stealthMode) {
                            FlowRow(
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                                verticalArrangement = Arrangement.spacedBy(4.dp),
                            ) {
                                FilterChip(
                                    selected = explicitSlotId == null,
                                    onClick = {
                                        explicitSlotId = null
                                        app.lockScreenExplicitSlotId = null
                                    },
                                    enabled = !ui.busy,
                                    label = { Text(stringResource(R.string.host_auto_by_password)) },
                                )
                                for (slot in hostInstances) {
                                    FilterChip(
                                        selected = explicitSlotId == slot.id,
                                        onClick = {
                                            explicitSlotId = slot.id
                                            app.lockScreenExplicitSlotId = slot.id
                                            if (app.currentSlotId != slot.id) {
                                                app.command(admitted, WindowAction.Unlock) {
                                                    withContext(Dispatchers.IO) { app.switchHostInstance(slot.id) }
                                                }
                                            }
                                        },
                                        enabled = !ui.busy,
                                        label = { Text(slot.alias) },
                                    )
                                }
                                FilterChip(
                                    selected = false,
                                    onClick = {
                                        app.lockScreenExplicitSlotId = null
                                        app.command(admitted, WindowAction.Connect) {
                                            withContext(Dispatchers.IO) { app.beginAddHostInstance() }
                                        }
                                    },
                                    enabled = !ui.busy,
                                    leadingIcon = { Icon(Icons.Rounded.AddCircleOutline, contentDescription = null, modifier = Modifier.size(16.dp)) },
                                    label = { Text(stringResource(R.string.host_add)) },
                                )
                            }
                        }
                        OutlinedTextField(
                            secret,
                            { secret = it },
                            Modifier.fillMaxWidth(),
                            singleLine = true,
                            shape = RoundedCornerShape(12.dp),
                            leadingIcon = { Icon(if (recovery) Icons.Rounded.Key else Icons.Rounded.Lock, contentDescription = null) },
                            trailingIcon = {
                                IconButton(onClick = { showSecret = !showSecret }) {
                                    Icon(
                                        if (showSecret) Icons.Rounded.VisibilityOff else Icons.Rounded.Visibility,
                                        contentDescription = null,
                                    )
                                }
                            },
                            label = { Text(stringResource(if (recovery) R.string.unlock_recovery else R.string.unlock_password)) },
                            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                            visualTransformation = if (showSecret) VisualTransformation.None else PasswordVisualTransformation(),
                        )
                        Button(
                            onClick = {
                                val input = secret; val useRecovery = recovery; secret = ""
                                val autoRoute = stealthMode || explicitSlotId == null
                                app.command(admitted, WindowAction.Unlock) { vm.unlock(input, useRecovery, autoRoute = autoRoute) }
                            },
                            modifier = Modifier.fillMaxWidth().height(48.dp),
                            shape = RoundedCornerShape(12.dp),
                            enabled = !ui.busy && secret.isNotEmpty(),
                        ) {
                            Icon(Icons.Rounded.LockOpen, contentDescription = null, modifier = Modifier.size(18.dp))
                            Spacer(Modifier.width(8.dp))
                            Text(stringResource(R.string.unlock_action))
                        }
                        if (biometricReady && !recovery) {
                            FilledTonalButton(
                                onClick = { biometricUnlock() },
                                modifier = Modifier.fillMaxWidth().height(46.dp),
                                shape = RoundedCornerShape(12.dp),
                                enabled = !ui.busy,
                            ) {
                                Icon(Icons.Rounded.Fingerprint, contentDescription = null, modifier = Modifier.size(20.dp))
                                Spacer(Modifier.width(8.dp))
                                Text(stringResource(R.string.unlock_biometric))
                            }
                        }
                        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                            TextButton(onClick = { recovery = !recovery; secret = "" }) {
                                Text(stringResource(if (recovery) R.string.unlock_use_password else R.string.unlock_use_recovery))
                            }
                            if (ui.canChangeServer) {
                                TextButton(onClick = { vm.backToServer() }) {
                                    Text(stringResource(R.string.change_server))
                                }
                            }
                        }
                    }
                }
            }

            if (!editing && ui.step != SetupStep.Server) {
                TextButton(onClick = { confirmReset = true }, enabled = !ui.busy) {
                    Text(stringResource(R.string.reset_title), color = MaterialTheme.colorScheme.error)
                }
            }
            if (ui.busy) CircularProgressIndicator(Modifier.size(28.dp), strokeWidth = 2.5.dp)
            ui.error?.let { ErrorLine(it) }
        }
    }
}

/** No normal unlock/export is admitted while a confirmed cleanup is outstanding. Passwords are
 * window-local, not saveable, and cleared on dispatch (including a cancelled picker). */
@Composable
private fun PendingForgetScreen(app: VaultApp, window: Long, error: SsyncError?) {
    var secret by remember { mutableStateOf("") }
    DisposableEffect(Unit) { onDispose { secret = "" } }
    var recovery by remember { mutableStateOf(false) }
    val unresolved by app.transferManager.unresolvedForForget.collectAsState()
    val picker = androidx.activity.compose.rememberLauncherForActivityResult(
        androidx.activity.result.contract.ActivityResultContracts.OpenDocumentTree(),
    ) { uri ->
        val input = secret; secret = ""
        if (uri != null) app.gate.commands.launch {
            app.gate.regrantForForget(window, input, recovery) { key -> app.transferManager.regrantForForget(uri, key) }
        }
    }
    Column(
        Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(24.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text(stringResource(R.string.forget_pending_title), style = MaterialTheme.typography.headlineSmall)
        Text(stringResource(if (unresolved == null) R.string.forget_pending_help else R.string.forget_unresolved_help))
        error?.let { ErrorLine(it) }
        OutlinedTextField(
            secret, { secret = it }, Modifier.fillMaxWidth(), singleLine = true,
            label = { Text(stringResource(if (recovery) R.string.unlock_recovery else R.string.unlock_password)) },
            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
            visualTransformation = PasswordVisualTransformation(),
        )
        TextButton(onClick = { recovery = !recovery; secret = "" }) {
            Text(stringResource(if (recovery) R.string.unlock_use_password else R.string.unlock_use_recovery))
        }
        if (unresolved != null) {
            UnresolvedExports(app, unresolved!!) {
                val input = secret; secret = ""
                app.gate.commands.launch { app.gate.abandonUnresolvedForForget(window, input, recovery) }
            }
            return@Column
        }
        Button(onClick = {
            val input = secret; secret = ""
            app.gate.commands.launch {
                if (input.isEmpty()) app.gate.retryApproved(window)
                else app.gate.unlockForForget(window, input, recovery)
            }
        }) { Text(stringResource(R.string.retry)) }
        Button(onClick = { app.autoLock.launchExternalActivity { picker.launch(null) } }) { Text(stringResource(R.string.forget_regrant)) }
    }
}

@Composable
private fun UnresolvedExports(app: VaultApp, items: List<UncertainCreation>, confirmed: () -> Unit) {
    var confirm by remember { mutableStateOf(false) }
    @Composable fun labels() {
        for (item in items) {
            Text(if (item.folder) stringResource(R.string.forget_unresolved_folder, item.name) else item.name)
        }
    }
    labels()
    Text(stringResource(R.string.forget_abandon_warning))
    Button(onClick = { confirm = true }) { Text(stringResource(R.string.forget_abandon)) }
    if (confirm) AlertDialog(
        onDismissRequest = { confirm = false },
        title = { Text(stringResource(R.string.forget_abandon_title)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(stringResource(R.string.forget_abandon_message))
                labels()
            }
        },
        confirmButton = {
            TextButton(onClick = {
                confirm = false
                confirmed()
            }) { Text(stringResource(R.string.ok)) }
        },
        dismissButton = { TextButton(onClick = { confirm = false }) { Text(stringResource(R.string.cancel)) } },
    )
}

const val MIN_PASSWORD = 8

/** One-time recovery key: FLAG_SECURE, sensitive copy with 60 s auto-clear, explicit confirmation before it leaves RAM. */
@Composable
fun RecoveryKeyScreen(app: VaultApp) {
    val key by app.recoveryKey.collectAsState()
    val context = androidx.compose.ui.platform.LocalContext.current
    var saved by remember { mutableStateOf(false) }
    var copied by remember { mutableStateOf(false) }
    DisposableEffect(Unit) {
        val window = (context.fragmentActivity())?.window
        window?.addFlags(android.view.WindowManager.LayoutParams.FLAG_SECURE)
        onDispose { /* MainActivity keeps FLAG_SECURE for every vault screen */ }
    }
    val secret = key ?: return
    Column(
        Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(24.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text(stringResource(R.string.recovery_title), style = MaterialTheme.typography.headlineSmall)
        Text(stringResource(R.string.recovery_message))
        Card(Modifier.fillMaxWidth()) {
            androidx.compose.foundation.text.selection.DisableSelection {
                Text(
                    secret, Modifier.padding(16.dp), fontFamily = FontFamily.Monospace,
                    style = MaterialTheme.typography.titleMedium,
                )
            }
        }
        OutlinedButton(onClick = { copySensitive(context, RECOVERY_CLIP_LABEL, secret); copied = true }) {
            Text(stringResource(R.string.recovery_copy))
        }
        if (copied) Text(stringResource(R.string.recovery_copied), style = MaterialTheme.typography.bodySmall)
        Row(verticalAlignment = Alignment.CenterVertically) {
            Checkbox(saved, { saved = it })
            Text(stringResource(R.string.recovery_saved_check))
        }
        Button(onClick = {
            context.getSystemService(android.content.ClipboardManager::class.java)?.let { clearClipboardIf(it, RECOVERY_CLIP_LABEL) }
            app.recoveryKey.value = null
        }, enabled = saved) { Text(stringResource(R.string.recovery_confirm)) }
    }
}
