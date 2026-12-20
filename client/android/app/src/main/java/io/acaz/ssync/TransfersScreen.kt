package io.acaz.ssync

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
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
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.navigation.NavHostController

private val FILTER_LABELS = listOf(
    TransferFilter.All to R.string.filter_all, TransferFilter.Active to R.string.filter_active,
    TransferFilter.Uploads to R.string.filter_uploads, TransferFilter.Downloads to R.string.filter_downloads,
    TransferFilter.Issues to R.string.filter_issues,
)

internal const val FOCUS_PRIORITY_TAG = "transfer-focus-priority"

/**
 * Durable upload jobs whose destination is the folder of the current, accepted browser focus lease.
 * Core orders these first (CLIENT_API §7.2); this is a priority hint, not admission or completion.
 * No lease, an unaccepted/rejected revision (`folder == null`) or root focus (every job is in the
 * same tier) yields nothing. A superseded owner cannot reach here: [BrowserFocus] ignores it.
 * Only a direct parent match is labelled; jobs deeper in the focused subtree are also ordered first
 * but are left unlabelled rather than resolved through a UI-thread ancestry lookup.
 */
internal fun focusPriorityJobs(focus: BrowserFocus.Selection?, jobs: List<TransferJobInfo>): Set<ULong> {
    val folder = focus?.folder ?: return emptySet()
    if (folder == ROOT_ID) return emptySet()
    return jobs.asSequence()
        .filter { it.parentId == folder && (it.state == TransferJobState.Queued || it.state == TransferJobState.Running) }
        .map { it.id }
        .toSet()
}

internal fun TransferItem.showsFocusPriority(prioritized: Set<ULong>): Boolean =
    kind == TransferKind.Upload && jobId != null && jobId in prioritized &&
        (status == TransferStatus.Pending || status == TransferStatus.Running)

@Composable
internal fun TransferFocusPriority() {
    Text(
        stringResource(R.string.transfer_focus_priority),
        Modifier.testTag(FOCUS_PRIORITY_TAG),
        style = MaterialTheme.typography.labelSmall,
        color = MaterialTheme.colorScheme.primary,
    )
}

@Composable
fun TransfersScreen(app: VaultApp, nav: NavHostController, manager: TransferManager = app.transferManager) {
    val items by manager.rows.collectAsState()
    val shown by manager.shown.collectAsState()
    val filter by manager.filter.collectAsState()
    val overall by manager.overallProgress.collectAsState()
    val speed by manager.speedBps.collectAsState()
    val paused by manager.pausedFlow.collectAsState()
    val policyBlocked by manager.policyBlock.collectAsState()
    val owner = LocalWindow.current.readers.owner
    val issue by manager.queueIssue.collectAsState()
    val admitting by manager.admitting.collectAsState()
    val focus by app.browserFocus.selection.collectAsState()
    val jobs by manager.jobs.collectAsState()
    val prioritized = remember(focus, jobs) { focusPriorityJobs(focus, jobs) }
    LaunchedEffect(owner) { manager.refreshDurableQueue(owner) }
    val active = items.filter { it.active }
    val remaining = active.sumOf { (it.bytesTotal - it.bytesDone).coerceAtLeast(0) }
    val eta = if (speed > 0) remaining / speed else 0L
    // A failed job whose source was lost is picked again; the journal stays and the upload resumes.
    var relinkFor by remember { mutableStateOf<String?>(null) }
    val pickSource = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        val id = relinkFor
        relinkFor = null
        if (uri != null && id != null) manager.relink(id, uri, owner)
    }
    val pickExportFile = rememberLauncherForActivityResult(ActivityResultContracts.CreateDocument("*/*")) { uri ->
        val id = relinkFor
        relinkFor = null
        if (uri != null && id != null) manager.relinkExport(id, uri, owner)
    }
    val pickExportTree = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        val id = relinkFor
        relinkFor = null
        if (uri != null && id != null) manager.relinkExport(id, uri, owner)
    }
    Scaffold { pad ->
        Column(Modifier.padding(pad).fillMaxSize().padding(horizontal = 16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                BackButton { nav.popBackStack() }
                Text(stringResource(R.string.transfers_title), style = MaterialTheme.typography.titleLarge)
            }
            LazyRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                items(FILTER_LABELS) { (f, label) ->
                    FilterChip(selected = filter == f, onClick = { manager.setFilter(f) }, label = { Text(stringResource(label)) })
                }
            }
            if (active.isNotEmpty()) {
                LinearProgressIndicator(progress = { overall / 100f }, modifier = Modifier.fillMaxWidth())
                Text(buildString {
                    append(stringResource(R.string.transfers_overall, active.size, overall))
                    if (paused) append(" · ").append(stringResource(R.string.transfers_paused))
                    else if (speed > 0) {
                        append(" · ").append(formatSpeed(speed))
                        if (eta > 0) append(" · ").append(stringResource(R.string.transfers_eta, formatEta(eta)))
                    }
                }, style = MaterialTheme.typography.bodySmall)
            }
            FlowRow(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                TextButton(onClick = { if (paused) manager.resume(owner) else manager.pause(owner) }, enabled = active.isNotEmpty() || paused) {
                    Text(stringResource(if (paused) R.string.transfers_resume else R.string.transfers_pause))
                }
                TextButton(onClick = { manager.cancelAll(owner) }, enabled = active.isNotEmpty()) { Text(stringResource(R.string.transfers_cancel_all)) }
                // Pending-only stop: closes staged admissions and cancels unstarted rows; running and finished rows stay.
                TextButton(onClick = { manager.cancelPending(owner) }, enabled = admitting || items.any { it.status == TransferStatus.Pending }) {
                    Text(stringResource(R.string.transfers_stop_pending))
                }
                TextButton(onClick = { manager.clearFinished(owner) }, enabled = items.any { !it.active }) { Text(stringResource(R.string.transfers_clear_finished)) }
            }
            // Real policy state from the core (`transfer_policy_block`), not a local guess.
            policyBlocked?.let { reason ->
                Text(
                    stringResource(when (reason) {
                        PolicyBlockReason.Paused -> R.string.policy_block_paused
                        PolicyBlockReason.Network -> R.string.policy_block_network
                        PolicyBlockReason.Schedule -> R.string.policy_block_schedule
                    }),
                    style = MaterialTheme.typography.bodySmall,
                )
            }
            issue?.let {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text(stringResource(it), Modifier.weight(1f), color = MaterialTheme.colorScheme.error)
                    TextButton(onClick = { manager.retryDrain(owner) }) { Text(stringResource(R.string.retry)) }
                }
            }
            HorizontalDivider()
            if (shown.isEmpty()) Text(stringResource(R.string.transfers_empty), Modifier.padding(24.dp), style = MaterialTheme.typography.bodyMedium)
            LazyColumn(Modifier.fillMaxSize()) {
                items(shown, key = { it.id }) { t ->
                    TransferRow(
                        t,
                        prioritized = t.showsFocusPriority(prioritized),
                        onCancel = { manager.cancelItem(t.id, owner) },
                        onRetry = { manager.retryItem(t.id, owner) },
                        onRelink = {
                            relinkFor = t.id
                            app.autoLock.launchExternalActivity {
                                when {
                                    t.kind == TransferKind.Export && manager.isTreeExport(t.id) -> pickExportTree.launch(null)
                                    t.kind == TransferKind.Export -> pickExportFile.launch(t.displayName)
                                    else -> pickSource.launch(arrayOf("*/*"))
                                }
                            }
                        },
                        onRemove = { manager.removeItem(t.id, owner) },
                    )
                    HorizontalDivider()
                }
            }
        }
    }
}

@Composable
internal fun TransferRow(t: TransferItem, prioritized: Boolean, onCancel: () -> Unit, onRetry: () -> Unit, onRelink: () -> Unit, onRemove: () -> Unit) {
    Column(Modifier.fillMaxWidth().padding(vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text(if (t.kind == TransferKind.Upload) "↑" else "↓", Modifier.padding(end = 8.dp))
            Text(t.displayName, Modifier.weight(1f), maxLines = 1, overflow = TextOverflow.Ellipsis)
            when {
                // A lost source is picked again; the journaled chunks are kept and the upload resumes.
                t.relink -> TextButton(onClick = onRelink) { Text(stringResource(R.string.transfer_relink)) }
                t.active -> TextButton(onClick = onCancel) { Text(stringResource(R.string.cancel)) }
                t.status == TransferStatus.Failed || t.status == TransferStatus.Cancelled -> TextButton(onClick = onRetry) { Text(stringResource(R.string.retry)) }
            }
        }
        if (t.active) LinearProgressIndicator(progress = { t.progress / 100f }, modifier = Modifier.fillMaxWidth())
        val status = when (t.status) {
            TransferStatus.Pending -> stringResource(R.string.status_pending)
            TransferStatus.Running -> stringResource(R.string.status_running)
            TransferStatus.Paused -> stringResource(R.string.transfers_paused)
            TransferStatus.Completed -> stringResource(R.string.status_completed)
            TransferStatus.Failed -> stringResource(R.string.status_failed)
            TransferStatus.Cancelled -> stringResource(R.string.status_cancelled)
        }
        Text(buildString {
            append(status).append(" · ").append(formatBytes(t.bytesDone)).append(" / ").append(formatBytes(t.bytesTotal))
            if (t.status == TransferStatus.Running && t.speedBps > 0) append(" · ").append(formatSpeed(t.speedBps))
            if (t.status == TransferStatus.Running && t.etaSeconds > 0) append(" · ").append(formatEta(t.etaSeconds))
        }, style = MaterialTheme.typography.bodySmall)
        if (prioritized) TransferFocusPriority()
        t.issue?.let { Text(stringResource(it), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
        if (t.transient) Text(stringResource(R.string.transfer_source_transient), style = MaterialTheme.typography.bodySmall)
        if (t.terminal) TextButton(onClick = onRemove, contentPadding = PaddingValues(0.dp)) { Text(stringResource(R.string.transfer_remove), style = MaterialTheme.typography.bodySmall) }
    }
}
