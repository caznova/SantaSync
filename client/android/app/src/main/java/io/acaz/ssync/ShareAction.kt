package io.acaz.ssync

import android.content.Intent
import android.os.Handler
import android.os.Looper
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.*

@Composable
internal fun rememberShareAction(): (Node, Boolean) -> Unit {
    val context = LocalContext.current
    val readers = LocalWindow.current.readers
    val scope = rememberCoroutineScope()
    val admitted = readers.owner
    val owner = LocalLifecycleOwner.current
    var error by remember { mutableStateOf<SsyncError?>(null) }
    var job by remember { mutableStateOf<Job?>(null) }
    DisposableEffect(owner) {
        val observer = LifecycleEventObserver { _, event -> if (event == Lifecycle.Event.ON_STOP) job?.cancel() }
        owner.lifecycle.addObserver(observer)
        onDispose { owner.lifecycle.removeObserver(observer); job?.cancel() }
    }
    if (job != null) AlertDialog(onDismissRequest = { job?.cancel() }, text = { Text(stringResource(R.string.loading)) },
        confirmButton = { TextButton(onClick = { job?.cancel() }) { Text(stringResource(R.string.cancel)) } })
    error?.let { e -> AlertDialog(onDismissRequest = { error = null }, text = { ErrorLine(e) },
        confirmButton = { TextButton(onClick = { error = null }) { Text(stringResource(R.string.ok)) } }) }
    return { node, send -> if (job == null) job = scope.launch {
        // Keep ownership even if withContext's prompt cancellation drops its return value.
        var owned: String? = null
        try {
            val id = withContext(Dispatchers.IO) { readers.tickets.issue(node) { ensureActive() }.also { owned = it } }
            admitted.publish {
                val autoLock = (context.applicationContext as? VaultApp)?.autoLock
                autoLock?.allowExternalActivity()
                try {
                    context.startActivity(Intent.createChooser(VaultProvider.intentFor(context, node, id, send), null))
                } catch (t: Throwable) {
                    autoLock?.cancelExternalActivityAllowance()
                    throw t
                }
                Handler(Looper.getMainLooper()).postDelayed({ readers.tickets.remove(id) }, ShareTickets.TTL)
                owned = null
            }
        } catch (e: CancellationException) { throw e }
        catch (e: SsyncError) { admitted.publish { error = e } }
        catch (_: Exception) { admitted.publish { error = SsyncError.Io("Could not prepare share") } }
        finally { owned?.let(readers.tickets::remove); job = null }
    } }
}
