package io.acaz.ssync

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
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
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.navigation.NavHostController

@Composable
fun OfflineScreen(app: VaultApp, nav: NavHostController) {
    val readers = LocalWindow.current.readers
    val vm = vm { OfflineViewModel(readers.index, app.settings) }
    val ui by vm.ui.collectAsState()
    val context = LocalContext.current
    val unavailable by app.schedulerUnavailable.collectAsState()
    val admitted = readers.owner
    LaunchedEffect(vm) { readers.index.invalidations.collect { vm.load() } }
    LaunchedEffect(unavailable) {
        if (!unavailable) try {
            androidx.work.WorkManager.getInstance(context).getWorkInfosForUniqueWorkFlow(Jobs.PINS)
                .collect { vm.load() }
        } catch (e: kotlinx.coroutines.CancellationException) { throw e }
        catch (_: Exception) { app.schedulerFailed(admitted) }
    }
    val list = androidx.compose.foundation.lazy.rememberLazyListState()
    LaunchedEffect(list, ui.count) {
        androidx.compose.runtime.snapshotFlow {
            list.firstVisibleItemIndex to (list.layoutInfo.visibleItemsInfo.lastOrNull()?.index ?: 0)
        }.collect { (first, last) -> vm.around(first, last) }
    }
    Scaffold { pad ->
        Column(Modifier.padding(pad).fillMaxSize()) {
            Row(Modifier.padding(8.dp), verticalAlignment = Alignment.CenterVertically) {
                BackButton { nav.popBackStack() }
                Text(stringResource(R.string.offline_title), style = MaterialTheme.typography.titleLarge, modifier = Modifier.weight(1f))
                TextButton(enabled = !unavailable, onClick = { admitted.publish { Jobs.enqueuePins(context, app.settings) }; vm.launch { vm.load() } }) {
                    Text(stringResource(R.string.offline_download_now))
                }
            }
            if (unavailable) Text(stringResource(R.string.scheduler_unavailable), Modifier.padding(horizontal = 16.dp))
            if (ui.paused) Text(stringResource(R.string.offline_paused), Modifier.padding(16.dp), color = MaterialTheme.colorScheme.error)
            ui.error?.let { ErrorLine(it) { vm.launch { vm.load() } } }
            if (ui.pins.isEmpty() && ui.error == null) Text(stringResource(R.string.offline_empty), Modifier.padding(16.dp))
            LazyColumn(Modifier.fillMaxSize(), state = list) {
                items(ui.count, key = { i -> ui.pins.getOrNull(i - ui.offset)?.node?.id ?: i }) { i ->
                    val p = ui.pins.getOrNull(i - ui.offset)
                    if (p == null) { androidx.compose.foundation.layout.Spacer(Modifier.padding(40.dp)); return@items }
                    Column(Modifier.fillMaxWidth().padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Row(verticalAlignment = Alignment.CenterVertically) {
                            Text(p.node.display_name, Modifier.weight(1f), maxLines = 2, overflow = TextOverflow.Ellipsis)
                            TextButton(onClick = { app.command(admitted, WindowAction.Pin) { vm.unpin(p.node.id) } }) { Text(stringResource(R.string.unpin)) }
                        }
                        val total = p.total_bytes.toLong()
                        val local = p.local_bytes.toLong()
                        val pct = percent(local, total)
                        LinearProgressIndicator(progress = { pct / 100f }, modifier = Modifier.fillMaxWidth())
                        Text(stringResource(R.string.offline_progress, formatBytes(local), formatBytes(total), pct), style = MaterialTheme.typography.bodySmall)
                        Text(stringResource(R.string.offline_files, p.local_file_count.toInt(), p.file_count.toInt()), style = MaterialTheme.typography.bodySmall)
                    }
                    HorizontalDivider()
                }
            }
        }
    }
}
