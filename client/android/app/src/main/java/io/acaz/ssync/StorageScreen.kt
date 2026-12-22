package io.acaz.ssync

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SuggestionChip
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.navigation.NavHostController
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.withContext

@OptIn(ExperimentalLayoutApi::class)
@Composable
fun StorageScreen(app: VaultApp, nav: NavHostController) {
    val session = LocalWindow.current
    val readers = session.readers
    val vm = vm { StorageViewModel(readers.index, app.settings, app::freeSpace, changeReserve = { bytes ->
        // The durable preference write belongs to the same admission as the core update.
        readers.owner.call { app.settings.applyReserve(readers.index, bytes) }
    }) }
    val ui by vm.ui.collectAsState()
    val reserve by app.settings.reserve.collectAsState()
    val unavailable by app.schedulerUnavailable.collectAsState()
    val context = LocalContext.current
    val admitted = readers.owner
    var mobile by remember { mutableStateOf(app.settings.allowMobileData) }
    var server by remember { mutableStateOf<ServerStats?>(null) }
    var serverError by remember { mutableStateOf<SsyncError?>(null) }
    var serverAttempt by remember { mutableIntStateOf(0) }
    var confirmReset by remember { mutableStateOf(false) }
    var confirmGc by remember { mutableStateOf(false) }
    var confirmSweep by remember { mutableStateOf(false) }
    var lastSync by remember { mutableStateOf<Long?>(null) }
    LaunchedEffect(vm) { readers.index.invalidations.collect { vm.load() } }
    LaunchedEffect(serverAttempt) {
        serverError = null
        try { server = withContext(Dispatchers.IO) { readers.index.serverStats() } }
        catch (e: SsyncError) { serverError = e }
    }
    // The local last-sync time moves with every finished sync, not only with a server refresh.
    LaunchedEffect(vm, readers.index.invalidations.value) {
        lastSync = withContext(Dispatchers.IO) { runCatching { readers.index.lastSyncAtMs() }.getOrNull() }
    }
    if (confirmReset) ForgetDialog(app, onDismiss = { confirmReset = false }) { approval ->
        confirmReset = false
        app.command(admitted, WindowAction.Forget) {
            withContext(Dispatchers.IO) { app.gate.confirmReset(session.epoch, { approval.authorize(app, admitted) }, { approval.clear(app) }) }
        }
    }
    if (confirmGc) GcConfirmDialog(app, admitted, vm, ui) { confirmGc = false }
    if (confirmSweep) SweepConfirmDialog(app, admitted, vm, ui.managed) { confirmSweep = false }
    Scaffold { pad ->
        Column(Modifier.padding(pad).fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                BackButton { nav.popBackStack() }
                Text(stringResource(R.string.storage_title), style = MaterialTheme.typography.titleLarge)
            }
            // Keep policy touch targets above asynchronously expanding storage statistics.
            Section(R.string.transfers_card) {
                TransferSettingsControls(app, readers, vm, ui.writer)
                Text(stringResource(R.string.transfer_saved_access), style = MaterialTheme.typography.bodySmall)
                // Pins download over mobile data only when this setting allows it.
                val mobileLabel = stringResource(R.string.settings_mobile)
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text(mobileLabel)
                        Text(stringResource(if (unavailable) R.string.scheduler_unavailable else R.string.settings_mobile_note), style = MaterialTheme.typography.bodySmall)
                    }
                    Switch(mobile, { allow -> admitted.publish {
                        mobile = allow; app.settings.allowMobileData = allow; Jobs.reschedulePins(context, app.settings)
                    } }, modifier = Modifier.testTag("pin-mobile-data").semantics { contentDescription = mobileLabel }, enabled = !unavailable)
                }
            }

            ui.error?.let { ErrorLine(it) { vm.launch { vm.load() } } }
            if (ui.paused) Text(stringResource(R.string.storage_paused), color = MaterialTheme.colorScheme.error)

            VersionHistorySettingsCard(app, readers, vm, ui, nav)

            Card(Modifier.fillMaxWidth()) {
                Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        stringResource(R.string.vault_security_title),
                        style = MaterialTheme.typography.titleMedium,
                        modifier = Modifier.fillMaxWidth().clickable { nav.navigate(Routes.VAULT_SECURITY) },
                    )
                    VaultSecurityControls(app, nav, showLockActions = true)
                }
            }

            HostInstancesCard(app, admitted)

            Section(R.string.server_card) {
                val s = server
                when {
                    serverError != null && s == null -> {
                        Text(stringResource(R.string.server_unavailable), style = MaterialTheme.typography.bodySmall)
                        TextButton(onClick = { serverAttempt++ }) { Text(stringResource(R.string.retry)) }
                    }
                    s == null -> Text(stringResource(R.string.loading), style = MaterialTheme.typography.bodySmall)
                    else -> {
                        Labeled(R.string.last_sync, lastSync?.let(::formatDateTime) ?: stringResource(R.string.server_never))
                        s.quota_bytes?.let { quota ->
                            val used = (s.used_bytes ?: (s.blob_bytes + s.log_bytes)).toLong()
                            LinearProgressIndicator(
                                progress = { percent(used, quota.toLong()) / 100f },
                                modifier = Modifier.fillMaxWidth(),
                            )
                            Text(stringResource(R.string.server_quota, formatBytes(used), formatBytes(quota.toLong())))
                        }
                        Labeled(R.string.server_vault_bytes, formatBytes(s.blob_bytes.toLong() + s.log_bytes.toLong()))
                        Labeled(R.string.server_blob_count, s.blob_count.toString())
                        Labeled(R.string.server_log_head, s.log_head.toString())
                        s.disk_free_bytes?.let { free ->
                            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                Labeled(R.string.server_disk_free, formatBytes(free.toLong()) +
                                    (s.disk_total_bytes?.let { " / " + formatBytes(it.toLong()) } ?: ""))
                                if (s.disk_warning == true) SuggestionChip(onClick = {}, label = {
                                    Text(stringResource(R.string.server_disk_warning), color = MaterialTheme.colorScheme.error)
                                })
                            }
                        }
                        Labeled(R.string.server_last_scrub, s.last_scrub_ms?.let(::formatDate) ?: stringResource(R.string.server_never))
                        s.scrub_corrupt_count?.takeIf { it > 0u }?.let {
                            Text(stringResource(R.string.server_corrupt, it.toLong()), color = MaterialTheme.colorScheme.error)
                        }
                        Text(stringResource(R.string.server_version, s.server_version), style = MaterialTheme.typography.bodySmall)
                        if (serverError != null) TextButton(onClick = { serverAttempt++ }) { Text(stringResource(R.string.retry)) }
                        else TextButton(onClick = { serverAttempt++ }) { Text(stringResource(R.string.server_refresh)) }
                    }
                }
            }

            Section(R.string.device_card) {
                ui.stats?.let { s ->
                    SegmentedBar(listOf(
                        s.pinned_bytes.toLong() to MaterialTheme.colorScheme.primary,
                        s.cache_bytes.toLong() to MaterialTheme.colorScheme.tertiary,
                        s.thumb_bytes.toLong() to MaterialTheme.colorScheme.secondary,
                        s.index_bytes.toLong() to MaterialTheme.colorScheme.outline,
                    ))
                    Line(R.string.storage_pinned, formatBytes(s.pinned_bytes.toLong()), MaterialTheme.colorScheme.primary)
                    Line(R.string.storage_cache, formatBytes(s.cache_bytes.toLong()), MaterialTheme.colorScheme.tertiary)
                    Line(R.string.storage_thumbs, formatBytes(s.thumb_bytes.toLong()), MaterialTheme.colorScheme.secondary)
                    Line(R.string.storage_index, formatBytes(s.index_bytes.toLong()), MaterialTheme.colorScheme.outline)
                }
                Line(R.string.storage_free, ui.freeBytes?.let(::formatBytes) ?: stringResource(R.string.storage_unavailable))
                Button(onClick = { app.command(admitted, WindowAction.Cache) { vm.clearCache() } }) { Text(stringResource(R.string.storage_clear_cache)) }
                Text(stringResource(R.string.storage_clear_note), style = MaterialTheme.typography.bodySmall)
                ui.freedByClear?.let { Text(stringResource(R.string.storage_cleared, formatBytes(it))) }
                Text(stringResource(R.string.storage_min_free), style = MaterialTheme.typography.titleSmall)
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    for (c in MIN_FREE_CHOICES) {
                        FilterChip(selected = reserve == c, onClick = { app.command(admitted, WindowAction.Reserve) { vm.setMinFree(c) } }, label = { Text(formatBytes(c)) })
                    }
                }
                Text(stringResource(R.string.storage_min_free_note), style = MaterialTheme.typography.bodySmall)
                Text(stringResource(R.string.storage_saf_note), style = MaterialTheme.typography.bodySmall)
            }

            ui.features?.let { features -> MaintenanceCard(app, admitted, vm, features, ui) { confirmGc = true } }

            // The sealed sweep is its own action on a managed store (§11). It is offered always and
            // answers with a type: a plain v1 server has no such route and says so.
            SweepCard(app, admitted, vm, ui) { confirmSweep = true }

            Section(R.string.settings_card) {
                OutlinedButton(onClick = { nav.navigate(Routes.TRANSFERS) }, Modifier.fillMaxWidth()) { Text(stringResource(R.string.transfers_title)) }
                Button(onClick = { nav.navigate("connection") }, Modifier.fillMaxWidth()) { Text(stringResource(R.string.change_server)) }
                Text(stringResource(R.string.connection_note), style = MaterialTheme.typography.bodySmall)
                TextButton(onClick = { confirmReset = true }) { Text(stringResource(R.string.reset_title), color = MaterialTheme.colorScheme.error) }
            }
        }
    }
}

@Composable
private fun HostInstancesCard(app: VaultApp, admitted: Installation) {
    val hostInstances by app.settings.hostInstances.collectAsState()
    val activeSlotId = app.currentSlotId
    var stealth by remember { mutableStateOf(app.settings.stealthLockScreen) }
    var aliasDraft by remember(activeSlotId, hostInstances) { mutableStateOf(app.settings.activeInstanceAlias()) }
    var newAlias by remember { mutableStateOf("") }

    Section(R.string.host_instances_card) {
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f)) {
                Text(stringResource(R.string.stealth_lock_screen))
                Text(stringResource(R.string.stealth_lock_screen_note), style = MaterialTheme.typography.bodySmall)
            }
            Switch(
                checked = stealth,
                onCheckedChange = { enabled ->
                    stealth = enabled
                    app.settings.stealthLockScreen = enabled
                    if (enabled) app.lockScreenExplicitSlotId = null
                },
                modifier = Modifier.testTag("stealth-lock-screen"),
            )
        }
        HorizontalDivider()
        Row(
            Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            OutlinedTextField(
                value = aliasDraft,
                onValueChange = { aliasDraft = it },
                modifier = Modifier.weight(1f),
                singleLine = true,
                label = { Text(stringResource(R.string.host_active_alias)) },
            )
            OutlinedButton(
                onClick = {
                    app.settings.renameHostInstance(activeSlotId, aliasDraft)
                    aliasDraft = app.settings.activeInstanceAlias()
                },
                enabled = aliasDraft.isNotBlank(),
            ) {
                Text(stringResource(R.string.host_save_alias))
            }
        }
        for (slot in hostInstances) {
            Row(
                Modifier.fillMaxWidth().padding(vertical = 2.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Text(slot.alias, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f))
                if (slot.id == activeSlotId) {
                    SuggestionChip(
                        onClick = {},
                        label = { Text(stringResource(R.string.host_active_badge)) },
                    )
                } else {
                    TextButton(
                        onClick = {
                            app.command(admitted, WindowAction.Security) {
                                withContext(Dispatchers.IO) { app.switchHostInstance(slot.id) }
                            }
                        },
                    ) {
                        Text(stringResource(R.string.host_switch))
                    }
                }
            }
        }
        Row(
            Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            OutlinedTextField(
                value = newAlias,
                onValueChange = { newAlias = it },
                modifier = Modifier.weight(1f),
                singleLine = true,
                label = { Text(stringResource(R.string.host_new_alias_hint)) },
            )
            Button(
                onClick = {
                    val requestedAlias = newAlias.trim().ifEmpty { null }
                    newAlias = ""
                    app.command(admitted, WindowAction.Connect) {
                        withContext(Dispatchers.IO) { app.beginAddHostInstance(requestedAlias) }
                    }
                },
            ) {
                Text(stringResource(R.string.host_add))
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun TransferSettingsControls(app: VaultApp, readers: WindowReaders, vm: StorageViewModel, writer: WriterSettings?) {
    val bandwidth by app.settings.bandwidth.collectAsState()
    var pending by remember(readers.owner) { mutableStateOf<Job?>(null) }
    val applying = pending
    LaunchedEffect(applying) {
        if (applying != null) {
            applying.join()
            pending = null
        }
    }
    Text(stringResource(R.string.bandwidth_limit), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.bandwidth_note), style = MaterialTheme.typography.bodySmall)
    val selected = BandwidthPreset.matching(bandwidth)
    if (selected == null) {
        // A saved pair no preset matches (e.g. asymmetric) is shown, not hidden behind unselected chips.
        Text(
            stringResource(R.string.bandwidth_custom, bandwidthRateLabel(bandwidth.uploadBps), bandwidthRateLabel(bandwidth.downloadBps)),
            style = MaterialTheme.typography.bodySmall,
        )
    }
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        for (preset in BandwidthPreset.entries) {
            FilterChip(
                selected = preset == selected,
                enabled = pending == null,
                onClick = {
                    if (pending == null) {
                        pending = app.command(readers.owner, WindowAction.Transfer) {
                            withContext(Dispatchers.IO) {
                                app.settings.applyBandwidth(readers.owner, preset.bandwidth, readers.index::setTransferLimits)
                            }
                        }
                    }
                },
                label = {
                    Text(when (preset) {
                        BandwidthPreset.Unlimited -> stringResource(R.string.bandwidth_unlimited)
                        else -> stringResource(R.string.bandwidth_mib_per_second, preset.mibPerSecond)
                    })
                },
            )
        }
    }
    WriterControls(app, readers, vm, writer)
    TransferPolicyControls(app, readers)
}

/** Compression and same-file delta, persisted per vault by the core. Disabled until read. */
@Composable
private fun WriterControls(app: VaultApp, readers: WindowReaders, vm: StorageViewModel, writer: WriterSettings?) {
    var pending by remember(readers.owner) { mutableStateOf<Job?>(null) }
    LaunchedEffect(pending) {
        for (job in listOfNotNull(pending)) {
            job.join()
            pending = null
        }
    }
    for (toggle in WriterToggle.entries) {
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f)) {
                Text(stringResource(toggle.title), style = MaterialTheme.typography.titleSmall)
                Text(stringResource(toggle.explanation), style = MaterialTheme.typography.bodySmall)
            }
            Switch(
                writer?.let(toggle::get) ?: false,
                { enabled ->
                    val current = writer
                    if (pending == null && current != null) {
                        pending = app.command(readers.owner, WindowAction.Transfer) {
                            vm.setWriterOptions(toggle.with(current, enabled))
                        }
                    }
                },
                modifier = Modifier.testTag(toggle.tag),
                enabled = writer != null && pending == null,
            )
        }
    }
}

/**
 * Phase 3 transfer policy (CLIENT_API §7.2), edited here and applied to the core in the same
 * admission as the preference write: the Wi‑Fi/LAN-only switch and the daily windows. Windows
 * are **UTC** in the integrated contract, so the fields say so and the current UTC and local
 * clocks are shown next to them; the device's calendar and DST are never consulted. Every
 * change re-decides the queue's gate and schedules the matching wake.
 */
@Composable
private fun TransferPolicyControls(app: VaultApp, readers: WindowReaders) {
    val policy by app.settings.transferPolicy.collectAsState()
    var pending by remember(readers.owner) { mutableStateOf<Job?>(null) }
    var draft by remember { mutableStateOf(WindowDraft()) }
    var invalid by remember { mutableStateOf(false) }
    LaunchedEffect(pending) {
        for (job in listOfNotNull(pending)) {
            job.join()
            pending = null
        }
    }
    fun apply(edit: (TransferPolicyConfig) -> TransferPolicyConfig) {
        PolicyEditTrace.event(if (pending == null) "click-ready" else "click-pending")
        if (pending == null) pending = app.command(readers.owner, WindowAction.Transfer) {
            PolicyEditTrace.event("command-admitted")
            withContext(Dispatchers.IO) {
                app.settings.editTransferPolicy(readers.owner, readers.index::setTransferPolicy, edit)
                app.transferManager.onPolicyChanged(readers.owner)
            }
        }
    }
    HorizontalDivider()
    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text(stringResource(R.string.policy_wifi_lan_only))
            Text(stringResource(R.string.policy_wifi_lan_note), style = MaterialTheme.typography.bodySmall)
        }
        Switch(policy.wifiLanOnly, { enabled -> apply { it.copy(wifiLanOnly = enabled) } },
            modifier = Modifier.testTag("transfer-wifi-lan"), enabled = pending == null)
    }
    Text(stringResource(R.string.transfer_schedule), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.policy_schedule_note), style = MaterialTheme.typography.bodySmall)
    val now = System.currentTimeMillis()
    Text(stringResource(R.string.policy_now_utc, utcClock(utcMinute(now).toUShort()),
        java.text.SimpleDateFormat("HH:mm", java.util.Locale.ROOT).format(java.util.Date(now))), style = MaterialTheme.typography.bodySmall)
    for (w in policy.windows) {
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
            Text(stringResource(R.string.policy_window_entry, utcClock(w.startMinute), utcClock(w.endMinute)), Modifier.weight(1f), style = MaterialTheme.typography.bodyMedium)
            TextButton(onClick = { apply { it.copy(windows = it.windows - w) } }, enabled = pending == null) { Text(stringResource(R.string.policy_window_remove)) }
        }
    }
    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        OutlinedTextField(draft.start, { draft = draft.copy(start = it); invalid = false }, Modifier.weight(1f), singleLine = true,
            label = { Text(stringResource(R.string.policy_window_start)) }, enabled = pending == null, isError = invalid)
        OutlinedTextField(draft.end, { draft = draft.copy(end = it); invalid = false }, Modifier.weight(1f), singleLine = true,
            label = { Text(stringResource(R.string.policy_window_end)) }, enabled = pending == null, isError = invalid)
        TextButton(onClick = {
            val w = draft.window()
            if (w == null) invalid = true else { apply { it.copy(windows = (it.windows + w).distinct()) }; draft = WindowDraft() }
        }, enabled = pending == null) { Text(stringResource(R.string.policy_window_add)) }
    }
    if (invalid) Text(stringResource(R.string.policy_window_invalid), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall)
    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text(stringResource(R.string.policy_paused_toggle))
            Text(stringResource(R.string.policy_paused_note), style = MaterialTheme.typography.bodySmall)
        }
        Switch(
            checked = policy.paused,
            onCheckedChange = { paused -> apply { it.copy(paused = paused) } },
            modifier = Modifier.testTag("transfer-paused"),
            enabled = pending == null,
        )
    }
}

@Composable
private fun bandwidthRateLabel(bps: ULong): String = when {
    bps == 0uL -> stringResource(R.string.bandwidth_unlimited)
    bps % MIB.toULong() == 0uL && bps / MIB.toULong() <= Int.MAX_VALUE.toULong() ->
        stringResource(R.string.bandwidth_mib_per_second, (bps / MIB.toULong()).toInt())
    else -> formatSpeed(bps.toLong())
}

/**
 * The sealed sweep (§11): seal to look — which reclaims nothing — then confirm that one seal.
 * Everything the confirmation is about is on screen before it can be pressed: the sealed
 * entries, the bytes a reclaim would cover, and how many entries are not listed.
 */
@Composable
private fun SweepCard(app: VaultApp, admitted: Installation, vm: StorageViewModel, ui: StorageUi, onConfirm: () -> Unit) {
    val sealed = (ui.managed as? ManagedPreview.Done)?.manifest
    val running = ui.managedSweeping
    Section(R.string.storage_sweep_title) {
        Text(stringResource(R.string.storage_sweep_note), style = MaterialTheme.typography.bodySmall)
        if (ui.sweepPending.isNotEmpty()) {
            Text(stringResource(R.string.storage_sweep_pending, ui.sweepPending.size), style = MaterialTheme.typography.bodySmall)
        }
        if (sealed == null) {
            OutlinedButton(
                onClick = { app.command(admitted, WindowAction.Maintenance) { vm.sealSweep() } },
                enabled = !running,
            ) { Text(stringResource(R.string.storage_sweep_seal)) }
        } else {
            val empty = sealed.entries.isEmpty()
            Labeled(R.string.storage_sweep_entries, sealed.entries.size.toString())
            // The number the consent is about, before anything can be pressed.
            Labeled(R.string.storage_sweep_bytes, formatBytes(sealed.totalBytes))
            Labeled(R.string.storage_sweep_sealed_at, formatDate(sealed.sealed_at * 1000))
            Text(stringResource(R.string.storage_sweep_manifest, sealed.manifest.take(16)), style = MaterialTheme.typography.bodySmall)
            if (empty) Text(stringResource(R.string.storage_sweep_empty), style = MaterialTheme.typography.bodySmall)
            val hidden = sealed.entries.size - sealed.shownEntries.size
            if (hidden > 0) Text(stringResource(R.string.storage_sweep_more_entries, hidden), style = MaterialTheme.typography.bodySmall)
            // One explicit confirmation per seal; disabled while a reclaim is in flight.
            Button(onClick = onConfirm, enabled = !running && !empty) {
                Text(stringResource(if (running) R.string.storage_sweep_running else R.string.storage_sweep_confirm))
            }
            TextButton(
                onClick = { app.command(admitted, WindowAction.Maintenance) { vm.sweepCancel() } },
                enabled = !running,
            ) { Text(stringResource(R.string.storage_sweep_cancel)) }
            OutlinedButton(
                onClick = { app.command(admitted, WindowAction.Maintenance) { vm.sealSweep() } },
                enabled = !running,
            ) { Text(stringResource(R.string.storage_sweep_reseal)) }
        }
        ui.sweepNote?.let { Text(stringResource(it), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
        (ui.sweepOutcome as? ManagedSweepOutcome.Done)?.let { done ->
            val receipt = done.receipt
            Text(stringResource(R.string.storage_sweep_done, formatBytes(receipt.reclaimedBytes), receipt.entries.size))
            Labeled(R.string.storage_sweep_reclaimed_at, formatDate(receipt.reclaimed_at * 1000))
            Text(stringResource(R.string.storage_sweep_request, receipt.request.take(16)), style = MaterialTheme.typography.bodySmall)
        }
    }
}

/** Consent before the one action that reclaims server storage. */
@Composable
private fun SweepConfirmDialog(app: VaultApp, admitted: Installation, vm: StorageViewModel, managed: ManagedPreview?, onDismiss: () -> Unit) {
    val sealed = (managed as? ManagedPreview.Done)?.manifest
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.storage_sweep_confirm_title)) },
        text = {
            Text(
                if (sealed == null) stringResource(R.string.storage_sweep_empty)
                else stringResource(R.string.storage_sweep_confirm_message, formatBytes(sealed.totalBytes), sealed.entries.size),
            )
        },
        confirmButton = {
            TextButton(
                onClick = {
                    onDismiss()
                    app.command(admitted, WindowAction.Maintenance) { vm.sweepConfirm() }
                },
                enabled = sealed != null,
            ) { Text(stringResource(R.string.storage_sweep_confirm_ok)) }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.cancel)) } },
    )
}

/** Server maintenance offered by a storage-extension server; hidden on a plain v1 peer. */
@Composable
private fun MaintenanceCard(app: VaultApp, admitted: Installation, vm: StorageViewModel, features: StorageFeatures, ui: StorageUi, onDeclare: () -> Unit) {
    Section(R.string.storage_maintenance_card) {
        Text(stringResource(R.string.storage_maintenance_note), style = MaterialTheme.typography.bodySmall)
        Text(stringResource(R.string.storage_checkpoint_title), style = MaterialTheme.typography.titleSmall)
        Text(stringResource(R.string.storage_checkpoint_note), style = MaterialTheme.typography.bodySmall)
        ui.checkpointSeq?.let { Labeled(R.string.storage_checkpoint_published, it.toString()) }
        ui.checkpointNote?.let { Text(stringResource(it), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
        Button(onClick = { app.command(admitted, WindowAction.Maintenance) { vm.publishCheckpoint() } }) {
            Text(stringResource(R.string.storage_checkpoint_publish))
        }
        // Bootstrap consent: a checkpoint is another device's claim about
        // history. The shared bearer alone never earns the right to install
        // one; the operator opts in per session (reset on lock).
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f)) {
                Text(stringResource(R.string.storage_checkpoint_trust))
                Text(stringResource(R.string.storage_checkpoint_trust_note), style = MaterialTheme.typography.bodySmall)
            }
            Switch(ui.checkpointTrusted, { allow ->
                app.command(admitted, WindowAction.Maintenance) { vm.setCheckpointTrust(allow) }
            }, modifier = Modifier.testTag("checkpoint-trust"))
        }

        Text(stringResource(R.string.storage_gc_title), style = MaterialTheme.typography.titleSmall)
        Text(stringResource(R.string.storage_gc_note), style = MaterialTheme.typography.bodySmall)
        // A sweep-mode server is described but never driven: this client only declares plans.
        if (features.gc == GcMode.Sweep) Text(stringResource(R.string.storage_sweep_note), style = MaterialTheme.typography.bodySmall)
        ui.gcPreview?.let { preview ->
            Labeled(R.string.storage_gc_live, preview.live_ids.toString())
            ui.gcReport?.let { report -> GcReportLines(report) }
            ui.gcNote?.let { Text(stringResource(it), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
            Button(onClick = onDeclare) { Text(stringResource(R.string.storage_gc_declare)) }
        } ?: OutlinedButton(onClick = { app.command(admitted, WindowAction.Maintenance) { vm.gcPreview() } }) {
            Text(stringResource(R.string.storage_gc_preview))
        }
    }
}

@Composable
private fun GcReportLines(report: GcReport) {
    Labeled(R.string.storage_gc_declared, "${report.declared_ids}")
    Labeled(R.string.storage_gc_pages, "${report.pages}")
    Text(stringResource(R.string.storage_gc_digest, report.digest.take(16)), style = MaterialTheme.typography.bodySmall)
    if (report.candidate_count > 0) {
        Text(stringResource(R.string.storage_gc_candidates, report.candidate_count), style = MaterialTheme.typography.bodySmall)
    }
    Text(stringResource(R.string.storage_gc_sweepable, stringResource(if (report.status.sweepable) R.string.storage_gc_yes else R.string.storage_gc_no)) +
        (report.status.reason?.let { " ($it)" } ?: ""), style = MaterialTheme.typography.bodySmall)
    if (report.candidates_truncated) {
        Text(stringResource(R.string.storage_gc_truncated), style = MaterialTheme.typography.bodySmall)
    }
}

/** Consent before the one mutating action this screen offers: the declaration itself. */
@Composable
private fun GcConfirmDialog(app: VaultApp, admitted: Installation, vm: StorageViewModel, ui: StorageUi, onDismiss: () -> Unit) {
    val live = ui.gcPreview?.live_ids ?: 0
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.storage_gc_confirm_title)) },
        text = {
            Text(stringResource(R.string.storage_gc_confirm_message, live))
        },
        confirmButton = {
            TextButton(onClick = {
                onDismiss()
                app.command(admitted, WindowAction.Maintenance) { vm.gcDeclare() }
            }) { Text(stringResource(R.string.storage_gc_confirm_ok)) }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.cancel)) } },
    )
}

@Composable
private fun Section(title: Int, content: @Composable ColumnScope.() -> Unit) {
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(stringResource(title), style = MaterialTheme.typography.titleMedium)
            content()
        }
    }
}

@Composable
private fun SegmentedBar(parts: List<Pair<Long, Color>>) {
    val total = parts.sumOf { it.first }.coerceAtLeast(1)
    Row(Modifier.fillMaxWidth().height(12.dp).clip(RoundedCornerShape(6.dp)).background(MaterialTheme.colorScheme.surfaceVariant)) {
        for ((bytes, color) in parts) if (bytes > 0) Box(Modifier.weight(bytes.toFloat() / total).fillMaxHeight().background(color))
    }
}

/** Label and value in one text node, so a value never collides with a chip label in UI tests. */
@Composable
private fun Labeled(label: Int, value: String) {
    Text(stringResource(label) + ": " + value, style = MaterialTheme.typography.bodyMedium)
}

@Composable
private fun Line(label: Int, value: String, swatch: Color? = null) {
    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween, verticalAlignment = Alignment.CenterVertically) {
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            swatch?.let { Box(Modifier.size(10.dp).clip(RoundedCornerShape(2.dp)).background(it)) }
            Text(stringResource(label))
        }
        Text(value)
    }
}
