package io.acaz.ssync

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.PrimaryTabRow
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Tab
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.navigation.NavHostController
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/** Validation for the new password pair; null when acceptable. */
internal fun newPasswordProblem(new: String, confirm: String, current: String?): Int? = when {
    new.length < MIN_PASSWORD -> R.string.password_too_short
    new != confirm -> R.string.password_mismatch
    current != null && new == current -> R.string.password_same
    else -> null
}

@Composable
fun ChangePasswordScreen(app: VaultApp, nav: NavHostController) {
    val readers = LocalWindow.current.readers
    val admitted = readers.owner
    var useRecovery by remember { mutableStateOf(false) }
    var credential by remember { mutableStateOf("") }
    var new by remember { mutableStateOf("") }
    var confirm by remember { mutableStateOf("") }
    var busy by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<SsyncError?>(null) }
    var done by remember { mutableStateOf(false) }
    fun zeroize() { credential = ""; new = ""; confirm = "" }
    // Secrets never outlive this screen (back, lock or window replacement).
    DisposableEffect(Unit) { onDispose { zeroize() } }
    val problem = if (new.isEmpty()) null else newPasswordProblem(new, confirm, credential.takeUnless { useRecovery })

    Scaffold { pad ->
        Column(Modifier.padding(pad).fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                BackButton { zeroize(); nav.popBackStack() }
                Text(stringResource(R.string.change_password_title), style = MaterialTheme.typography.titleLarge)
            }
            if (done) {
                Text(stringResource(R.string.change_password_done))
                Button(onClick = { nav.popBackStack() }) { Text(stringResource(R.string.ok)) }
                return@Column
            }
            PrimaryTabRow(selectedTabIndex = if (useRecovery) 1 else 0) {
                Tab(!useRecovery, { useRecovery = false; credential = "" }, text = { Text(stringResource(R.string.current_password)) })
                Tab(useRecovery, { useRecovery = true; credential = "" }, text = { Text(stringResource(R.string.unlock_recovery)) })
            }
            OutlinedTextField(credential, { credential = it }, Modifier.fillMaxWidth(), singleLine = true,
                label = { Text(stringResource(if (useRecovery) R.string.unlock_recovery else R.string.current_password)) },
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password), visualTransformation = PasswordVisualTransformation())
            OutlinedTextField(new, { new = it }, Modifier.fillMaxWidth(), singleLine = true,
                label = { Text(stringResource(R.string.new_password)) },
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password), visualTransformation = PasswordVisualTransformation())
            OutlinedTextField(confirm, { confirm = it }, Modifier.fillMaxWidth(), singleLine = true,
                label = { Text(stringResource(R.string.confirm_password)) }, isError = confirm.isNotEmpty() && confirm != new,
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password), visualTransformation = PasswordVisualTransformation())
            problem?.let { Text(if (it == R.string.password_too_short) stringResource(it, MIN_PASSWORD) else stringResource(it), color = MaterialTheme.colorScheme.error) }
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                TextButton(onClick = { zeroize(); nav.popBackStack() }) { Text(stringResource(R.string.cancel)) }
                Button(onClick = {
                    val auth = if (useRecovery) PasswordChangeAuth.RecoveryKey(credential) else PasswordChangeAuth.CurrentPassword(credential)
                    val password = new
                    zeroize()
                    busy = true; error = null
                    app.command(admitted, WindowAction.Security) {
                        try {
                            withContext(Dispatchers.IO) { readers.index.changePassword(auth, password) }
                            admitted.publish { done = true }
                        } catch (e: SsyncError) {
                            admitted.publish { error = e }
                        } finally { admitted.publish { busy = false } }
                    }
                }, enabled = !busy && credential.isNotEmpty() && new.isNotEmpty() && problem == null) {
                    Text(stringResource(R.string.change_password_action))
                }
            }
            if (busy) CircularProgressIndicator()
            error?.let { ErrorLine(it) }
        }
    }
}

@Composable
fun RotateRecoveryKeyScreen(app: VaultApp, nav: NavHostController) {
    val readers = LocalWindow.current.readers
    val admitted = readers.owner
    var useRecovery by remember { mutableStateOf(false) }
    var credential by remember { mutableStateOf("") }
    var busy by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<SsyncError?>(null) }
    fun zeroize() { credential = "" }
    DisposableEffect(Unit) { onDispose { zeroize() } }
    val valid = if (useRecovery) credential.trim().isNotEmpty() else credential.isNotEmpty()

    Scaffold { pad ->
        Column(
            Modifier.padding(pad).fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                BackButton { zeroize(); nav.popBackStack() }
                Text(stringResource(R.string.rotate_recovery_title), style = MaterialTheme.typography.titleLarge)
            }
            Text(stringResource(R.string.rotate_recovery_note), style = MaterialTheme.typography.bodyMedium)
            PrimaryTabRow(selectedTabIndex = if (useRecovery) 1 else 0) {
                Tab(!useRecovery, { useRecovery = false; credential = "" }, text = { Text(stringResource(R.string.current_password)) })
                Tab(useRecovery, { useRecovery = true; credential = "" }, text = { Text(stringResource(R.string.unlock_recovery)) })
            }
            OutlinedTextField(
                credential,
                { credential = it },
                Modifier.fillMaxWidth(),
                singleLine = true,
                label = { Text(stringResource(if (useRecovery) R.string.unlock_recovery else R.string.current_password)) },
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                visualTransformation = PasswordVisualTransformation(),
            )
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                TextButton(onClick = { zeroize(); nav.popBackStack() }) { Text(stringResource(R.string.cancel)) }
                Button(
                    onClick = {
                        val auth = if (useRecovery) PasswordChangeAuth.RecoveryKey(credential.trim())
                        else PasswordChangeAuth.CurrentPassword(credential)
                        zeroize()
                        busy = true; error = null
                        app.command(admitted, WindowAction.Security) {
                            try {
                                val rotated = withContext(Dispatchers.IO) { readers.index.rotateRecoveryKey(auth) }
                                admitted.publish {
                                    nav.popBackStack()
                                    app.recoveryKey.value = rotated
                                }
                            } catch (e: SsyncError) {
                                admitted.publish { error = e }
                            } finally {
                                admitted.publish { busy = false }
                            }
                        }
                    },
                    enabled = !busy && valid,
                ) {
                    Text(stringResource(R.string.rotate_recovery_action))
                }
            }
            if (busy) CircularProgressIndicator()
            error?.let { ErrorLine(it) }
        }
    }
}
