package io.acaz.ssync

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/** Why a destination is refused; null means the move is allowed. Pure so it can be reasoned about without UI. */
internal fun moveBlocked(moving: List<Node>, destination: String, path: List<String>): Int? {
    if (moving.isEmpty()) return R.string.move_nothing
    if (moving.any { it.id == destination }) return R.string.move_into_self
    // Any ancestor on the browsed path that is itself being moved means destination is a descendant.
    val ids = moving.mapTo(HashSet()) { it.id }
    if (path.any { it in ids }) return R.string.move_into_descendant
    if (moving.all { it.parent_id == destination }) return R.string.move_same_parent
    return null
}

/** Folder tree browser starting at the vault root; returns the chosen folder id to [onPick]. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun FolderPickerSheet(
    vault: SsyncVault,
    title: String,
    cta: String,
    onDismiss: () -> Unit,
    blocked: (destination: String, path: List<String>) -> Int? = { _, _ -> null },
    onPick: (String) -> Unit,
) {
    val sheet = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    // Breadcrumb path of (id, name); the root is implicit.
    var path by remember { mutableStateOf(listOf<Pair<String, String>>()) }
    val current = path.lastOrNull()?.first ?: ROOT_ID
    var folders by remember { mutableStateOf<List<Node>>(emptyList()) }
    var error by remember { mutableStateOf<SsyncError?>(null) }
    var loading by remember { mutableStateOf(false) }
    LaunchedEffect(current) {
        loading = true
        error = null
        folders = try {
            withContext(Dispatchers.IO) {
                buildList {
                    var offset = 0
                    while (size < 2_000) {
                        val page = vault.list_children(current, SortKey.Name, false, offset.toUInt(), PAGE_SIZE.toUInt())
                        page.filterTo(this) { it.kind == NodeKind.Dir }
                        if (page.size < PAGE_SIZE) break
                        offset += page.size
                    }
                }
            }
        } catch (e: SsyncError) { error = e; emptyList() }
        loading = false
    }
    val reason = blocked(current, path.map { it.first })
    ModalBottomSheet(onDismissRequest = onDismiss, sheetState = sheet) {
        Column(Modifier.fillMaxWidth().padding(horizontal = 16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(title, style = MaterialTheme.typography.titleLarge)
            LazyRow(verticalAlignment = Alignment.CenterVertically) {
                item { TextButton(onClick = { path = emptyList() }) { Text(stringResource(R.string.vault_root)) } }
                items(path.size) { i ->
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text("›")
                        TextButton(onClick = { path = path.take(i + 1) }) {
                            Text(path[i].second, maxLines = 1, overflow = TextOverflow.Ellipsis)
                        }
                    }
                }
            }
            error?.let { ErrorLine(it) }
            LazyColumn(Modifier.fillMaxWidth().heightIn(max = 360.dp)) {
                if (folders.isEmpty() && !loading && error == null) item {
                    Text(stringResource(R.string.no_subfolders), Modifier.padding(16.dp), style = MaterialTheme.typography.bodySmall)
                }
                items(folders, key = { it.id }) { f ->
                    val self = blocked(f.id, path.map { it.first } + current) == R.string.move_into_self ||
                        blocked(f.id, path.map { it.first } + current) == R.string.move_into_descendant
                    Row(
                        Modifier.fillMaxWidth().clickable(enabled = !self) { path = path + (f.id to f.display_name) }.padding(12.dp),
                        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Text("📁")
                        Text(f.display_name, Modifier.weight(1f), maxLines = 1, overflow = TextOverflow.Ellipsis,
                            color = if (self) MaterialTheme.colorScheme.outline else MaterialTheme.colorScheme.onSurface)
                        if (!self) Text("›")
                    }
                    HorizontalDivider()
                }
            }
            reason?.let { Text(stringResource(it), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
            Row(Modifier.fillMaxWidth().padding(bottom = 24.dp), horizontalArrangement = Arrangement.End) {
                TextButton(onClick = onDismiss) { Text(stringResource(R.string.cancel)) }
                Button(onClick = { onPick(current) }, enabled = reason == null && !loading) { Text(cta) }
            }
        }
    }
}

/** Move picker: blocks moving into self, a descendant, or the current parent; primary CTA "Move Here". */
@Composable
fun MoveNodesSheet(vault: SsyncVault, moving: List<Node>, onDismiss: () -> Unit, onMove: (String) -> Unit) {
    FolderPickerSheet(
        vault,
        title = stringResource(R.string.move_title, moving.size),
        cta = stringResource(R.string.move_here),
        onDismiss = onDismiss,
        blocked = { dest, path -> moveBlocked(moving, dest, path) },
        onPick = onMove,
    )
}
