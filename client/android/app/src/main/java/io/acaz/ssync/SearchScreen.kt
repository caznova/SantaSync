package io.acaz.ssync

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.History
import androidx.compose.material.icons.rounded.Search
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.navigation.NavHostController

@Composable
fun SearchScreen(app: VaultApp, appVm: AppViewModel, nav: NavHostController) {
    val index = LocalWindow.current.readers.index
    val vm = vm { SearchViewModel(index) }
    val ui by vm.ui.collectAsState()
    val activeSyncs by index.activeSyncs.collectAsState()
    val q = ui.query
    val state = rememberLazyListState()
    var versionSubject by remember { mutableStateOf<VersionSubject?>(null) }
    LaunchedEffect(q, ui.relocations) { state.scrollToItem(0) }
    val last by remember { derivedStateOf { state.layoutInfo.visibleItemsInfo.lastOrNull()?.index ?: 0 } }
    val first = state.firstVisibleItemIndex
    LaunchedEffect(first, last, ui.discovered) {
        vm.around(if (first < ui.offset) first else last)
    }
    LaunchedEffect(ui.error) { ui.error?.let { appVm.onVaultError(it) } }

    Scaffold { pad ->
        Column(Modifier.padding(pad).fillMaxSize()) {
            Row(
                Modifier.padding(horizontal = 8.dp, vertical = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                BackButton { nav.popBackStack() }
                OutlinedTextField(
                    q,
                    { vm.launch { vm.setQuery(it) } },
                    Modifier.weight(1f).padding(end = 8.dp),
                    singleLine = true,
                    shape = RoundedCornerShape(14.dp),
                    leadingIcon = { Icon(Icons.Rounded.Search, contentDescription = null) },
                    trailingIcon = {
                        if (q.isNotEmpty()) {
                            IconButton(onClick = { vm.launch { vm.setQuery("") } }) {
                                Icon(Icons.Rounded.Close, contentDescription = null)
                            }
                        }
                    },
                    placeholder = { Text(stringResource(R.string.search_hint)) },
                )
            }
            Text(
                stringResource(R.string.search_note),
                Modifier.padding(horizontal = 16.dp, vertical = 2.dp),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            ui.error?.let { ErrorLine(it) }
            if (q.isNotBlank() && activeSyncs == 0 && !ui.loading && ui.endReached && ui.discovered == 0 && ui.error == null) {
                Text(
                    stringResource(R.string.search_empty),
                    Modifier.padding(20.dp),
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            LazyColumn(Modifier.fillMaxSize(), state) {
                items(ui.discovered + if (!ui.endReached) 1 else 0) { index ->
                    val n = ui.results.getOrNull(index - ui.offset)
                    if (n == null) {
                        Box(Modifier.size(64.dp))
                        return@items
                    }
                    Row(
                        Modifier
                            .fillMaxWidth()
                            .clickable {
                                if (n.kind == NodeKind.Dir) nav.navigate(Routes.browser(n.id))
                                else nav.navigate(Routes.browser(n.parent_id))
                            }
                            .padding(horizontal = 14.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(14.dp),
                    ) {
                        Thumb(n, Modifier.size(52.dp).clip(RoundedCornerShape(12.dp)))
                        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                            Text(
                                n.display_name,
                                maxLines = 2,
                                overflow = TextOverflow.Ellipsis,
                                style = MaterialTheme.typography.bodyLarge.copy(fontWeight = FontWeight.Medium),
                            )
                            if (n.kind == NodeKind.File) {
                                Text(
                                    formatBytes(n.size.toLong()) + " · " + stringResource(R.string.open_containing_folder),
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                        }
                        IconButton(onClick = { versionSubject = VersionSubject.fromNode(n) }) {
                            Icon(
                                Icons.Rounded.History,
                                contentDescription = stringResource(R.string.version_history),
                                tint = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                    }
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.5f))
                }
            }
        }
    }
    versionSubject?.let { subject ->
        VersionHistorySheet(
            app = app,
            vault = index,
            subject = subject,
            onDismiss = { versionSubject = null },
            appVm = appVm,
        )
    }
}
