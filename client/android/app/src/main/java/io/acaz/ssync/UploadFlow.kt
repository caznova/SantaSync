package io.acaz.ssync

import android.net.Uri
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.res.stringResource
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.util.concurrent.atomic.AtomicReference
import kotlin.coroutines.CoroutineContext

/** Pre-upload duplicate check -> [UploadConflictDialog] -> durable upload queue. Never copies plaintext to disk. */
class UploadFlow internal constructor(
    private val start: (String, List<Uri>?, Uri?, List<java.io.File>?) -> Unit,
) {
    fun files(parentId: String, uris: List<Uri>) { if (uris.isNotEmpty()) start(parentId, uris, null, null) }
    fun tree(parentId: String, tree: Uri) = start(parentId, null, tree, null)
    fun localPaths(parentId: String, paths: List<java.io.File>) { if (paths.isNotEmpty()) start(parentId, null, null, paths) }
    fun deviceSelection(parentId: String, uris: List<Uri>, paths: List<java.io.File>) {
        if (uris.isNotEmpty() || paths.isNotEmpty()) {
            start(parentId, uris.takeIf { it.isNotEmpty() }, null, paths.takeIf { it.isNotEmpty() })
        }
    }
}

/**
 * Moves a plan produced on [io] to [receive] on the caller's context. Keep the handoff slot until
 * the receiver returns normally, so cancellation on resume or receiver failure can call [abandon].
 * [abandon] must be a no-op if ownership already transferred before the receiver threw.
 * A failing [produce] leaves nothing to abandon; it must release whatever it opened itself.
 */
internal suspend fun <P : Any> handOffPlan(
    io: CoroutineContext,
    produce: () -> P,
    abandon: (P) -> Unit,
    receive: (P) -> Unit,
) {
    val slot = AtomicReference<P?>(null)
    try {
        withContext(io) { slot.set(produce()) }
        receive(slot.get() ?: return)
        slot.set(null)
    } finally {
        slot.getAndSet(null)?.let(abandon)
    }
}

@Composable
fun rememberUploadFlow(app: VaultApp, onQueued: () -> Unit = {}): UploadFlow {
    val owner = LocalWindow.current.readers.owner
    val scope = rememberCoroutineScope()
    var plan by remember { mutableStateOf<TransferManager.UploadPlan?>(null) }
    var busy by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<SsyncError?>(null) }
    val manager = app.transferManager
    // A dismissed review or a torn-down composition must not leave the plan's open provider cursor.
    DisposableEffect(plan) {
        val held = plan
        onDispose { held?.abandon() }
    }
    plan?.let { p ->
        UploadConflictDialog(p.conflicts, p.files.size, onCancelAll = { p.abandon(); plan = null }) { choices ->
            plan = null
            manager.startPlan(p, choices)
            onQueued()
        }
    }
    if (busy) AlertDialog(onDismissRequest = {}, text = { Text(stringResource(R.string.upload_checking)) }, confirmButton = {})
    error?.let { e ->
        AlertDialog(onDismissRequest = { error = null }, text = { ErrorLine(e) },
            confirmButton = { TextButton(onClick = { error = null }) { Text(stringResource(R.string.ok)) } })
    }
    return remember(manager, owner) {
        UploadFlow { parentId, uris, tree, localPaths ->
            if (owner.current && !busy) scope.launch {
                busy = true
                try {
                    handOffPlan(
                        io = Dispatchers.IO,
                        produce = {
                            when {
                                !uris.isNullOrEmpty() && !localPaths.isNullOrEmpty() ->
                                    manager.planUploadMixed(owner, parentId, uris, localPaths)
                                localPaths != null -> manager.planUploadLocalPaths(owner, parentId, localPaths)
                                tree != null -> manager.planUploadTree(owner, parentId, tree)
                                else -> manager.planUploads(owner, parentId, uris.orEmpty())
                            }
                        },
                        abandon = { it.abandon() },
                    ) { p ->
                        when {
                            p.files.isEmpty() -> p.abandon()
                            p.conflicts.isEmpty() -> { manager.startPlan(p, emptyMap()); onQueued() }
                            else -> plan = p
                        }
                    }
                } catch (e: CancellationException) { throw e }
                catch (e: SsyncError) { error = e }
                catch (_: Exception) { error = SsyncError.Io("Could not read the selection") }
                finally { busy = false }
            }
        }
    }
}
