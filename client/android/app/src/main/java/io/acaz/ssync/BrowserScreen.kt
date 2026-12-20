package io.acaz.ssync

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.rememberLazyGridState
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.InsertDriveFile
import androidx.compose.material.icons.automirrored.rounded.ViewList
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.AudioFile
import androidx.compose.material.icons.rounded.CheckCircle
import androidx.compose.material.icons.rounded.ChevronRight
import androidx.compose.material.icons.rounded.CreateNewFolder
import androidx.compose.material.icons.rounded.Description
import androidx.compose.material.icons.rounded.DriveFolderUpload
import androidx.compose.material.icons.rounded.Folder
import androidx.compose.material.icons.rounded.GridView
import androidx.compose.material.icons.rounded.Home
import androidx.compose.material.icons.rounded.Image
import androidx.compose.material.icons.rounded.MoreVert
import androidx.compose.material.icons.rounded.Movie
import androidx.compose.material.icons.rounded.PhotoLibrary
import androidx.compose.material.icons.rounded.PictureAsPdf
import androidx.compose.material.icons.rounded.PlayArrow
import androidx.compose.material.icons.rounded.PushPin
import androidx.compose.material.icons.rounded.Search
import androidx.compose.material.icons.rounded.SwapVert
import androidx.compose.material.icons.rounded.UploadFile
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FloatingActionButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.navigation.NavBackStackEntry
import androidx.navigation.NavHostController
import androidx.navigation.compose.currentBackStackEntryAsState
import coil3.compose.AsyncImage

private fun open(nav: NavHostController, n: Node, ui: BrowserUi) {
    if (n.kind == NodeKind.Dir) nav.navigate(Routes.browser(n.id))
    else if (n.isViewable()) nav.navigate(Routes.viewer(n.id, ui.sort, ui.descending, ui.offset + ui.items.indexOf(n)))
}

/** Pending selection-driven action that needs a picker or confirmation. */
private sealed class BrowserDialog {
    data object NewFolder : BrowserDialog()
    data class Rename(val node: Node) : BrowserDialog()
    data class Delete(val nodes: List<Node>) : BrowserDialog()
    data class Move(val nodes: List<Node>) : BrowserDialog()
    data class Details(val node: Node) : BrowserDialog()
    data class Versions(val subject: VersionSubject) : BrowserDialog()
}

@OptIn(ExperimentalMaterial3Api::class, ExperimentalFoundationApi::class)
@Composable
fun BrowserScreen(app: VaultApp, appVm: AppViewModel, nav: NavHostController, folderId: String) {
    BrowserScreen(
        app, appVm, nav, folderId, LocalLifecycleOwner.current as NavBackStackEntry,
        rememberBrowserThumbnails(app, nav),
    )
}

@OptIn(ExperimentalMaterial3Api::class, ExperimentalFoundationApi::class)
@Composable
internal fun BrowserScreen(
    app: VaultApp, appVm: AppViewModel, nav: NavHostController, folderId: String,
    entry: NavBackStackEntry, thumbnails: BrowserThumbnails,
) {
    val readers = LocalWindow.current.readers
    val vm = vm(key = "browser-$folderId") { readers.browser(folderId) }
    val ui by vm.ui.collectAsState()
    val admitted = readers.owner
    val share = rememberShareAction()
    var menu by remember { mutableStateOf(false) }
    var sortMenu by remember { mutableStateOf(false) }
    var fabMenu by remember { mutableStateOf(false) }
    var actionFor by remember { mutableStateOf<Node?>(null) }
    var selection by remember { mutableStateOf<Map<String, Node>>(emptyMap()) }
    var selecting by remember { mutableStateOf(false) }
    var dialog by remember { mutableStateOf<BrowserDialog?>(null) }
    var exportOne by remember { mutableStateOf<Node?>(null) }
    var exportMany by remember { mutableStateOf<List<Node>>(emptyList()) }
    val activeTransfers by app.transferManager.activeCount.collectAsState()
    val upload = rememberUploadFlow(app)
    val listState = rememberLazyListState()
    val gridState = rememberLazyGridState()
    val focus by app.browserFocus.selection.collectAsState()
    val invalidation by readers.index.invalidations.collectAsState()
    val currentEntry by nav.currentBackStackEntryAsState()
    LaunchedEffect(vm) { vm.observePages() }
    LaunchedEffect(vm, entry, thumbnails) {
        snapshotFlow {
            if (currentEntry !== entry) return@snapshotFlow null
            val visible = if (ui.grid) gridState.layoutInfo.visibleItemsInfo.map { it.index }
            else listState.layoutInfo.visibleItemsInfo.map { it.index }
            ThumbnailViewport(
                visible.mapNotNull { index -> ui.items.getOrNull(index - ui.offset) }
                    .filter { it.kind == NodeKind.File && it.has_thumb }.map { it.id }.distinct().take(256),
                invalidation,
            )
        }.collect { viewport -> if (viewport != null) thumbnails.update(entry, viewport) }
    }
    LaunchedEffect(ui.error) { ui.error?.let { appVm.onVaultError(it) } }

    fun mutate(block: SsyncVault.() -> Unit) = app.command(admitted, WindowAction.Mutate) {
        kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) { readers.index.block() }
    }
    fun endSelection() { selecting = false; selection = emptyMap() }
    fun toggle(n: Node) { selection = if (n.id in selection) selection - n.id else selection + (n.id to n) }

    val pickFiles = rememberLauncherForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
        upload.files(folderId, uris)
    }
    val pickFolder = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        uri?.let { upload.tree(folderId, it) }
    }
    val pickDeviceStorage = rememberDeviceStoragePicker(
        app = app,
        onPickedFiles = { paths -> upload.localPaths(folderId, paths) },
        onPickedUris = { uris -> upload.files(folderId, uris) },
        onPickedMixed = { uris, paths -> upload.deviceSelection(folderId, uris, paths) },
    )
    val createDoc = rememberLauncherForActivityResult(ActivityResultContracts.CreateDocument("*/*")) { uri ->
        val n = exportOne; exportOne = null
        if (uri != null && n != null) app.transferManager.enqueueExportFile(n, uri, admitted)
    }
    val exportTree = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        val nodes = exportMany; exportMany = emptyList()
        if (uri != null && nodes.isNotEmpty()) app.transferManager.enqueueExportTree(nodes, uri, admitted)
    }
    fun export(nodes: List<Node>) {
        val single = nodes.singleOrNull()
        if (single != null && single.kind == NodeKind.File) {
            exportOne = single
            app.autoLock.launchExternalActivity { createDoc.launch(single.display_name) }
        } else if (nodes.isNotEmpty()) {
            exportMany = nodes
            app.autoLock.launchExternalActivity { exportTree.launch(null) }
        }
    }

    val lastVisible by remember {
        derivedStateOf {
            if (ui.grid) gridState.layoutInfo.visibleItemsInfo.lastOrNull()?.index ?: 0
            else listState.layoutInfo.visibleItemsInfo.lastOrNull()?.index ?: 0
        }
    }
    val first = if (ui.grid) gridState.firstVisibleItemIndex else listState.firstVisibleItemIndex
    LaunchedEffect(first / 8, lastVisible / 8, ui.total, ui.grid) {
        vm.around(if (first < ui.offset) first else lastVisible)
    }
    androidx.activity.compose.BackHandler(enabled = selecting) { endSelection() }

    Scaffold(
        topBar = {
            if (selecting) {
                val chosen = selection.values.toList()
                val totalSelectedBytes = chosen.filter { it.kind == NodeKind.File }.sumOf { it.size.toLong() }
                TopAppBar(
                    colors = TopAppBarDefaults.topAppBarColors(
                        containerColor = MaterialTheme.colorScheme.surfaceVariant,
                    ),
                    title = {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Text(
                                stringResource(R.string.selected_count, chosen.size),
                                style = MaterialTheme.typography.titleMedium,
                                maxLines = 1,
                                softWrap = false,
                                overflow = TextOverflow.Ellipsis,
                            )
                            if (chosen.isNotEmpty()) {
                                Text(
                                    "· ${formatBytes(totalSelectedBytes)}",
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    maxLines = 1,
                                    softWrap = false,
                                )
                            }
                        }
                    },
                    navigationIcon = {
                        TextButton(
                            onClick = { endSelection() },
                            contentPadding = PaddingValues(horizontal = 10.dp, vertical = 6.dp),
                        ) {
                            Text(stringResource(R.string.clear), maxLines = 1, softWrap = false)
                        }
                    },
                )
            } else {
                TopAppBar(
                    title = {
                        Column {
                            Text(
                                ui.folder?.display_name ?: stringResource(R.string.app_name),
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                                style = MaterialTheme.typography.titleLarge,
                            )
                            if (ui.total > 0) {
                                Text(
                                    stringResource(R.string.items_count, ui.total),
                                    style = MaterialTheme.typography.labelSmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                        }
                    },
                    navigationIcon = { if (folderId != ROOT_ID) BackButton { nav.popBackStack() } },
                    actions = {
                        IconButton(onClick = { nav.navigate(Routes.SEARCH) }) {
                            Icon(Icons.Rounded.Search, contentDescription = null)
                            // Keep invisible text token so existing DeviceTest `tap("🔍")` continues to match.
                            Text("🔍", Modifier.size(0.dp).alpha(0f))
                        }
                        IconButton(onClick = { vm.toggleGrid() }) {
                            Icon(
                                if (ui.grid) Icons.AutoMirrored.Rounded.ViewList else Icons.Rounded.GridView,
                                contentDescription = null,
                            )
                        }
                        IconButton(onClick = { nav.navigate(Routes.TRANSFERS) }) {
                            BadgedBox(badge = {
                                if (activeTransfers > 0) Badge { Text("$activeTransfers") }
                            }) {
                                Icon(Icons.Rounded.SwapVert, contentDescription = null)
                                Text("⇅", Modifier.size(0.dp).alpha(0f))
                            }
                        }
                        TextButton(onClick = { sortMenu = true }) { Text(stringResource(R.string.sort)) }
                        DropdownMenu(sortMenu, { sortMenu = false }) {
                            for ((k, label) in listOf(
                                SortKey.Name to R.string.sort_name, SortKey.Mtime to R.string.sort_date,
                                SortKey.Size to R.string.sort_size, SortKey.TakenAt to R.string.sort_taken,
                            )) {
                                DropdownMenuItem(
                                    text = { Text((if (ui.sort == k) (if (ui.descending) "▼ " else "▲ ") else "") + stringResource(label)) },
                                    onClick = {
                                        sortMenu = false
                                        vm.launch { vm.setSort(k, if (ui.sort == k) !ui.descending else false) }
                                    },
                                )
                            }
                        }
                        TextButton(onClick = { menu = true }) { Text(stringResource(R.string.menu)) }
                        DropdownMenu(menu, { menu = false }) {
                            DropdownMenuItem(
                                text = { Text(stringResource(if (ui.grid) R.string.view_list else R.string.view_grid)) },
                                onClick = { menu = false; vm.toggleGrid() },
                            )
                            DropdownMenuItem(text = { Text(stringResource(R.string.new_folder)) }, onClick = { menu = false; dialog = BrowserDialog.NewFolder })
                            DropdownMenuItem(text = { Text(stringResource(R.string.upload_device_storage)) }, onClick = { menu = false; pickDeviceStorage() })
                            DropdownMenuItem(text = { Text(stringResource(R.string.upload_files)) }, onClick = { menu = false; app.autoLock.launchExternalActivity { pickFiles.launch(arrayOf("*/*")) } })
                            DropdownMenuItem(text = { Text(stringResource(R.string.upload_folder)) }, onClick = { menu = false; app.autoLock.launchExternalActivity { pickFolder.launch(null) } })
                            DropdownMenuItem(text = { Text(stringResource(R.string.sync_now)) }, onClick = { menu = false; readers.refresh(vm) })
                            DropdownMenuItem(text = { Text(stringResource(R.string.select_multiple)) }, onClick = { menu = false; selecting = true })
                            HorizontalDivider()
                            DropdownMenuItem(text = { Text(stringResource(R.string.menu_trash)) }, onClick = { menu = false; nav.navigate(Routes.TRASH) })
                            DropdownMenuItem(text = { Text(stringResource(R.string.transfers_title)) }, onClick = { menu = false; nav.navigate(Routes.TRANSFERS) })
                            DropdownMenuItem(text = { Text(stringResource(R.string.menu_offline)) }, onClick = { menu = false; nav.navigate(Routes.OFFLINE) })
                            DropdownMenuItem(text = { Text(stringResource(R.string.menu_storage)) }, onClick = { menu = false; nav.navigate(Routes.STORAGE) })
                            DropdownMenuItem(
                                text = { Text(stringResource(R.string.menu_lock)) },
                                onClick = { menu = false; appVm.requestLock() },
                            )
                        }
                    },
                )
            }
        },
        bottomBar = {
            if (selecting) {
                val chosen = selection.values.toList()
                val enabled = chosen.isNotEmpty()
                val allPinned = enabled && chosen.all { it.pin != PinState.None }
                Surface(
                    color = MaterialTheme.colorScheme.surfaceVariant,
                    tonalElevation = 3.dp,
                ) {
                    Column(Modifier.fillMaxWidth().navigationBarsPadding()) {
                        HorizontalDivider()
                        Row(
                            Modifier
                                .fillMaxWidth()
                                .horizontalScroll(rememberScrollState())
                                .padding(horizontal = 8.dp, vertical = 2.dp),
                            horizontalArrangement = Arrangement.SpaceEvenly,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            TextButton(
                                onClick = { dialog = BrowserDialog.Move(chosen) },
                                enabled = enabled,
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 6.dp),
                            ) {
                                Text(stringResource(R.string.move), maxLines = 1, softWrap = false)
                            }
                            TextButton(
                                onClick = {
                                    val pin = !allPinned
                                    mutate { chosen.filter { it.pin != PinState.Inherited }.forEach { set_pinned(it.id, pin) } }
                                    if (pin) admitted.publish { Jobs.enqueuePins(app, app.settings) }
                                    endSelection()
                                },
                                enabled = enabled,
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 6.dp),
                            ) {
                                Text(stringResource(if (allPinned) R.string.unpin_short else R.string.pin_short), maxLines = 1, softWrap = false)
                            }
                            TextButton(
                                onClick = { export(chosen); endSelection() },
                                enabled = enabled,
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 6.dp),
                            ) {
                                Text(stringResource(R.string.export), maxLines = 1, softWrap = false)
                            }
                            TextButton(
                                onClick = { dialog = BrowserDialog.Delete(chosen) },
                                enabled = enabled,
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 6.dp),
                            ) {
                                Text(
                                    stringResource(R.string.delete),
                                    color = if (enabled) MaterialTheme.colorScheme.error else Color.Unspecified,
                                    maxLines = 1,
                                    softWrap = false,
                                )
                            }
                        }
                    }
                }
            }
        },
        floatingActionButton = {
            if (!selecting) {
                Box {
                    FloatingActionButton(
                        onClick = { fabMenu = true },
                        containerColor = MaterialTheme.colorScheme.primary,
                        contentColor = MaterialTheme.colorScheme.onPrimary,
                    ) {
                        Icon(Icons.Rounded.Add, contentDescription = null)
                    }
                    DropdownMenu(fabMenu, { fabMenu = false }) {
                        DropdownMenuItem(
                            leadingIcon = { Icon(Icons.Rounded.Folder, contentDescription = null) },
                            text = { Text(stringResource(R.string.upload_device_storage)) },
                            onClick = { fabMenu = false; pickDeviceStorage() },
                        )
                        DropdownMenuItem(
                            leadingIcon = { Icon(Icons.Rounded.UploadFile, contentDescription = null) },
                            text = { Text(stringResource(R.string.upload_files)) },
                            onClick = { fabMenu = false; app.autoLock.launchExternalActivity { pickFiles.launch(arrayOf("*/*")) } },
                        )
                        DropdownMenuItem(
                            leadingIcon = { Icon(Icons.Rounded.DriveFolderUpload, contentDescription = null) },
                            text = { Text(stringResource(R.string.upload_folder)) },
                            onClick = { fabMenu = false; app.autoLock.launchExternalActivity { pickFolder.launch(null) } },
                        )
                        DropdownMenuItem(
                            leadingIcon = { Icon(Icons.Rounded.CreateNewFolder, contentDescription = null) },
                            text = { Text(stringResource(R.string.new_folder)) },
                            onClick = { fabMenu = false; dialog = BrowserDialog.NewFolder },
                        )
                    }
                }
            }
        },
    ) { pad ->
        Column(Modifier.padding(pad).fillMaxSize()) {
            Breadcrumb(ui.crumbs, ui.folder, nav)
            ui.folder?.takeIf {
                it.pin != PinState.None && focus?.owner == thumbnails.owner && focus?.folder == it.id
            }?.let { folder ->
                Text(
                    stringResource(R.string.foreground_pin_group, folder.display_name),
                    Modifier.padding(horizontal = 16.dp, vertical = 4.dp),
                    style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.primary,
                )
            }
            if (ui.rejected > 0u) Text(stringResource(R.string.rejected_records, ui.rejected.toLong()), Modifier.padding(horizontal = 16.dp))
            ui.error?.let { e ->
                if (e is SsyncError.Network) OfflineBanner(ui.syncing) { vm.clearError(); readers.refresh(vm) }
                else ErrorLine(e, onRetry = { vm.clearError(); vm.launch { vm.load() } }, onDismiss = { vm.clearError() })
            }
            PullToRefreshBox(isRefreshing = ui.syncing, onRefresh = { readers.refresh(vm) }, modifier = Modifier.fillMaxSize()) {
                val click: (Node) -> Unit = { n -> if (selecting) toggle(n) else open(nav, n, ui) }
                val long: (Node) -> Unit = { n -> if (selecting) toggle(n) else actionFor = n }
                if (ui.items.isEmpty() && !ui.loading && ui.error == null) {
                    // PullToRefreshBox needs a scrollable child to receive the pull.
                    LazyColumn(
                        Modifier.fillMaxSize(),
                        verticalArrangement = Arrangement.Center,
                        horizontalAlignment = Alignment.CenterHorizontally,
                    ) {
                        item {
                            Column(
                                Modifier.padding(32.dp),
                                horizontalAlignment = Alignment.CenterHorizontally,
                                verticalArrangement = Arrangement.spacedBy(12.dp),
                            ) {
                                Surface(
                                    shape = CircleShape,
                                    color = MaterialTheme.colorScheme.surfaceVariant,
                                    modifier = Modifier.size(72.dp),
                                ) {
                                    Box(contentAlignment = Alignment.Center) {
                                        Icon(
                                            Icons.Rounded.PhotoLibrary,
                                            contentDescription = null,
                                            tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                            modifier = Modifier.size(34.dp),
                                        )
                                    }
                                }
                                Text(
                                    stringResource(R.string.empty_folder),
                                    style = MaterialTheme.typography.titleMedium,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                        }
                    }
                } else if (ui.grid) {
                    LazyVerticalGrid(
                        GridCells.Adaptive(124.dp),
                        Modifier.fillMaxSize(),
                        gridState,
                        contentPadding = PaddingValues(10.dp),
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        items(ui.total.coerceAtMost(Int.MAX_VALUE.toLong()).toInt()) { index ->
                            val n = ui.items.getOrNull(index - ui.offset)
                            if (n == null) Box(Modifier.aspectRatio(0.88f))
                            else GridCell(n, { click(n) }, { long(n) }, if (selecting) n.id in selection else null)
                        }
                    }
                } else {
                    LazyColumn(
                        Modifier.fillMaxSize(),
                        listState,
                        contentPadding = PaddingValues(vertical = 4.dp),
                    ) {
                        items(ui.total.coerceAtMost(Int.MAX_VALUE.toLong()).toInt()) { index ->
                            val n = ui.items.getOrNull(index - ui.offset)
                            if (n == null) Box(Modifier.size(72.dp))
                            else NodeRow(n, { click(n) }, { long(n) }, if (selecting) n.id in selection else null)
                            HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.5f))
                        }
                    }
                }
            }
        }
    }
    actionFor?.let { selection -> ui.items.find { it.id == selection.id } }?.let { n ->
        val unavailable by app.schedulerUnavailable.collectAsState()
        NodeActions(
            n, unavailable, share, onDismiss = { actionFor = null },
            onTogglePin = {
                actionFor = null
                app.command(admitted, WindowAction.Pin) { vm.togglePin(n) { admitted.publish { Jobs.enqueuePins(app, app.settings) } } }
            },
            onSelect = { actionFor = null; selecting = true; selection = mapOf(n.id to n) },
            onPreview = { actionFor = null; open(nav, n, ui) },
            onDetails = { actionFor = null; dialog = BrowserDialog.Details(n) },
            onVersions = { actionFor = null; dialog = BrowserDialog.Versions(VersionSubject.fromNode(n)) },
            onRename = { actionFor = null; dialog = BrowserDialog.Rename(n) },
            onMove = { actionFor = null; dialog = BrowserDialog.Move(listOf(n)) },
            onExport = { actionFor = null; export(listOf(n)) },
            onDelete = { actionFor = null; dialog = BrowserDialog.Delete(listOf(n)) },
        )
    }
    when (val d = dialog) {
        null -> Unit
        BrowserDialog.NewFolder -> NameDialog(
            stringResource(R.string.new_folder), "", stringResource(R.string.create),
            siblings = { name -> readers.index.lookupExactChildren(folderId, name).isNotEmpty() },
            onDismiss = { dialog = null },
        ) { name ->
            dialog = null
            mutate { createFolder(folderId, name) }
        }
        is BrowserDialog.Rename -> NameDialog(
            stringResource(R.string.rename), d.node.display_name, stringResource(R.string.rename),
            selectBase = d.node.kind == NodeKind.File,
            siblings = { name -> readers.index.lookupExactChildren(d.node.parent_id, name).any { it.id != d.node.id } },
            onDismiss = { dialog = null },
        ) { name ->
            dialog = null
            if (name != d.node.display_name) mutate { renameNode(d.node.id, name) }
        }
        is BrowserDialog.Delete -> AlertDialog(
            onDismissRequest = { dialog = null },
            title = { Text(stringResource(R.string.delete_title, d.nodes.size)) },
            text = {
                Text(
                    if (d.nodes.size == 1) stringResource(R.string.delete_one_message, d.nodes[0].display_name)
                    else stringResource(R.string.delete_many_message, d.nodes.size)
                )
            },
            confirmButton = {
                TextButton(onClick = {
                    dialog = null; endSelection()
                    mutate { trashNodes(d.nodes.map { it.id }) }
                }) { Text(stringResource(R.string.delete), color = MaterialTheme.colorScheme.error) }
            },
            dismissButton = { TextButton(onClick = { dialog = null }) { Text(stringResource(R.string.cancel)) } },
        )
        is BrowserDialog.Move -> MoveNodesSheet(readers.index, d.nodes, onDismiss = { dialog = null }) { dest ->
            dialog = null; endSelection()
            mutate { moveNodes(d.nodes.map { it.id }, dest) }
        }
        is BrowserDialog.Details -> DetailsSheet(
            readers.index,
            d.node,
            onDismiss = { dialog = null },
            onVersions = { dialog = BrowserDialog.Versions(VersionSubject.fromNode(d.node)) },
        )
        is BrowserDialog.Versions -> VersionHistorySheet(
            app = app,
            vault = readers.index,
            subject = d.subject,
            onDismiss = { dialog = null },
            appVm = appVm,
        )
    }
}

/** Inline Offline/Reconnecting banner shown when the last network call failed. */
@Composable
fun OfflineBanner(reconnecting: Boolean, onRetry: () -> Unit) {
    Surface(color = MaterialTheme.colorScheme.errorContainer, modifier = Modifier.fillMaxWidth()) {
        Row(Modifier.padding(horizontal = 14.dp, vertical = 6.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(
                stringResource(if (reconnecting) R.string.banner_reconnecting else R.string.banner_offline),
                Modifier.weight(1f),
                color = MaterialTheme.colorScheme.onErrorContainer,
                style = MaterialTheme.typography.bodySmall,
            )
            TextButton(onClick = onRetry, enabled = !reconnecting) { Text(stringResource(R.string.retry)) }
        }
    }
}

/** Range of the base name before the last extension, so typing replaces "photo" in "photo.jpg". */
internal fun baseNameRange(name: String): IntRange {
    val dot = name.lastIndexOf('.')
    return if (dot > 0) 0 until dot else name.indices
}

@Composable
internal fun NameDialog(
    title: String, initial: String, confirm: String, selectBase: Boolean = false,
    siblings: (String) -> Boolean, onDismiss: () -> Unit, onConfirm: (String) -> Unit,
) {
    val range = if (selectBase) baseNameRange(initial) else initial.indices
    var value by remember {
        mutableStateOf(
            TextFieldValue(
                initial,
                TextRange(range.first.coerceAtLeast(0), (range.last + 1).coerceAtLeast(0)),
            )
        )
    }
    val normalized = normalizeName(value.text)
    var taken by remember { mutableStateOf(false) }
    LaunchedEffect(normalized) {
        taken = normalized != null && normalized != initial && try {
            kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) { siblings(normalized) }
        } catch (_: SsyncError) { false }
    }
    val focus = remember { FocusRequester() }
    LaunchedEffect(Unit) { focus.requestFocus() }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(title) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                OutlinedTextField(
                    value, { value = it }, Modifier.fillMaxWidth().focusRequester(focus), singleLine = true,
                    shape = RoundedCornerShape(12.dp),
                    isError = value.text.isNotEmpty() && (normalized == null || taken),
                )
                if (value.text.isNotEmpty() && normalized == null) Text(stringResource(R.string.name_invalid), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall)
                else if (taken) Text(stringResource(R.string.name_taken), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall)
            }
        },
        confirmButton = { TextButton(onClick = { normalized?.let(onConfirm) }, enabled = normalized != null && !taken) { Text(confirm) } },
        dismissButton = { TextButton(onClick = { onDismiss() }) { Text(stringResource(R.string.cancel)) } },
    )
}

/** Details inspector for a file or folder. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun DetailsSheet(vault: SsyncVault, n: Node, onDismiss: () -> Unit, onVersions: (() -> Unit)? = null) {
    var stats by remember(n.id) { mutableStateOf<FolderStats?>(null) }
    var path by remember(n.id) { mutableStateOf("") }
    LaunchedEffect(n.id) {
        try {
            kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) {
                path = "/" + (vault.ancestors(n.id).filter { it.id != ROOT_ID }.map { it.display_name } + n.display_name).joinToString("/")
                if (n.kind == NodeKind.Dir) stats = vault.folder_stats(n.id)
            }
        } catch (_: SsyncError) { /* best effort */ }
    }
    ModalBottomSheet(onDismissRequest = onDismiss) {
        Column(Modifier.fillMaxWidth().padding(horizontal = 20.dp, vertical = 12.dp).padding(bottom = 24.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(n.display_name, style = MaterialTheme.typography.titleLarge)
            HorizontalDivider()
            @Composable fun line(label: Int, value: String) {
                if (value.isNotEmpty()) Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                    Text(stringResource(label), style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
                    Text(value, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.padding(start = 16.dp), maxLines = 3, overflow = TextOverflow.Ellipsis)
                }
            }
            line(R.string.details_kind, stringResource(if (n.kind == NodeKind.Dir) R.string.kind_folder else R.string.kind_file))
            line(R.string.details_location, path)
            if (n.kind == NodeKind.File) {
                line(R.string.details_size, formatBytes(n.size.toLong()))
                line(R.string.details_type, n.inferredMimeType() ?: n.mime)
                if (n.width > 0u && n.height > 0u) line(R.string.details_dimensions, "${n.width} × ${n.height}")
                if (n.duration_ms > 0u) line(R.string.details_duration, formatDuration(n.duration_ms.toLong()))
                if (n.taken_at_ms > 0) line(R.string.details_taken, formatDate(n.taken_at_ms))
                localLabel(n)?.let { line(R.string.details_local, it) }
            }
            stats?.let {
                line(R.string.details_contents, stringResource(R.string.details_contents_value, it.file_count.toLong(), it.dir_count.toLong()))
                line(R.string.details_size, formatBytes(it.total_bytes.toLong()))
                line(R.string.details_local, formatBytes(it.local_bytes.toLong()))
            }
            line(R.string.details_modified, formatDate(n.mtime_ms))
            pinLabel(n)?.let { line(R.string.details_pin, it) }
            if (onVersions != null) {
                HorizontalDivider()
                TextButton(onClick = onVersions) {
                    Text(stringResource(R.string.version_history))
                }
            }
        }
    }
}

internal interface BreadcrumbStackNavigator {
    fun currentBrowserFolderId(): String?
    fun previousBrowserFolderId(): String?
    fun hasPreviousEntry(): Boolean
    fun pop(): Boolean
    fun replaceToHome()
    fun pushFolder(folderId: String)
}

internal fun BreadcrumbStackNavigator.navigateToBreadcrumb(targetId: String) {
    if (currentBrowserFolderId() == targetId) return

    if (targetId == ROOT_ID) {
        while (hasPreviousEntry() && currentBrowserFolderId() != ROOT_ID) {
            if (!pop()) break
        }
        if (currentBrowserFolderId() != ROOT_ID) {
            replaceToHome()
        }
        return
    }

    while (currentBrowserFolderId() != targetId) {
        val prevFolder = previousBrowserFolderId()
        if (prevFolder == null) {
            val cur = currentBrowserFolderId()
            if (hasPreviousEntry() && cur != null && cur != ROOT_ID) {
                pop()
            }
            break
        }
        if (prevFolder == ROOT_ID) {
            // `targetId` was not pushed between Home and the current descendant; replace the descendant
            // so a subsequent Back press from `targetId` returns cleanly to Home.
            pop()
            break
        }
        if (!pop()) break
    }
    if (currentBrowserFolderId() != targetId) {
        pushFolder(targetId)
    }
}

/**
 * Navigates to `targetId` in the folder breadcrumb hierarchy by inspecting `NavBackStackEntry`
 * `"id"` arguments directly (`NavDestination.route` is `"browser/{id}"`, so `popBackStack(concreteRoute)`
 * would never match). Tapping `Home` (`ROOT_ID`) pops all intermediate screens in one action.
 */
internal fun NavHostController.navigateToBreadcrumbFolder(targetId: String) {
    fun browserFolderId(entry: androidx.navigation.NavBackStackEntry?): String? {
        if (entry?.destination?.route != Routes.BROWSER) return null
        return entry.arguments?.getString("id") ?: ROOT_ID
    }
    object : BreadcrumbStackNavigator {
        override fun currentBrowserFolderId(): String? = browserFolderId(currentBackStackEntry)
        override fun previousBrowserFolderId(): String? = browserFolderId(previousBackStackEntry)
        override fun hasPreviousEntry(): Boolean = previousBackStackEntry != null
        override fun pop(): Boolean = popBackStack()
        override fun replaceToHome() {
            navigate(Routes.browser(ROOT_ID)) {
                popUpTo(graph.id) { inclusive = false }
                launchSingleTop = true
            }
        }
        override fun pushFolder(folderId: String) {
            navigate(Routes.browser(folderId)) {
                launchSingleTop = true
            }
        }
    }.navigateToBreadcrumb(targetId)
}

@Composable
private fun Breadcrumb(crumbs: List<Node>, folder: Node?, nav: NavHostController) {
    if (folder == null) return
    Surface(
        color = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.45f),
        modifier = Modifier.fillMaxWidth(),
    ) {
        LazyRow(
            Modifier.fillMaxWidth().padding(horizontal = 10.dp, vertical = 2.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            item {
                TextButton(onClick = { nav.navigateToBreadcrumbFolder(ROOT_ID) }) {
                    Icon(Icons.Rounded.Home, contentDescription = null, modifier = Modifier.size(16.dp))
                    Spacer(Modifier.width(4.dp))
                    Text(stringResource(R.string.home))
                }
            }
            items(crumbs, key = { it.id }) { c ->
                Icon(Icons.Rounded.ChevronRight, contentDescription = null, tint = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.size(16.dp))
                TextButton(onClick = { nav.navigateToBreadcrumbFolder(c.id) }) {
                    Text(c.display_name, maxLines = 1, overflow = TextOverflow.Ellipsis)
                }
            }
            item {
                Icon(Icons.Rounded.ChevronRight, contentDescription = null, tint = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.size(16.dp))
                Text(
                    folder.display_name,
                    style = MaterialTheme.typography.labelLarge,
                    color = MaterialTheme.colorScheme.primary,
                    modifier = Modifier.padding(horizontal = 8.dp),
                )
            }
        }
    }
}

@Composable
private fun NodeActions(
    n: Node, unavailable: Boolean, share: (Node, Boolean) -> Unit, onDismiss: () -> Unit, onTogglePin: () -> Unit,
    onSelect: () -> Unit, onPreview: () -> Unit, onDetails: () -> Unit, onVersions: () -> Unit, onRename: () -> Unit,
    onMove: () -> Unit, onExport: () -> Unit, onDelete: () -> Unit,
) {
    DropdownMenu(true, onDismiss) {
        if (n.pin == PinState.Inherited) {
            Text(stringResource(R.string.pinned_inherited_note), Modifier.padding(16.dp).fillMaxWidth(0.8f))
        } else {
            DropdownMenuItem(
                text = { Text(stringResource(if (n.pin == PinState.Pinned) R.string.unpin else R.string.pin)) },
                onClick = onTogglePin,
                enabled = n.pin == PinState.Pinned || !unavailable,
            )
            if (unavailable && n.pin == PinState.None) {
                Text(stringResource(R.string.scheduler_unavailable), Modifier.padding(16.dp).fillMaxWidth(0.8f))
            }
        }
        if (n.kind == NodeKind.File) {
            DropdownMenuItem(text = { Text(stringResource(R.string.open_with)) }, onClick = {
                onDismiss(); share(n, false)
            })
            DropdownMenuItem(text = { Text(stringResource(R.string.share)) }, onClick = {
                onDismiss(); share(n, true)
            })
        }
        HorizontalDivider()
        DropdownMenuItem(text = { Text(stringResource(R.string.select_multiple)) }, onClick = onSelect)
        if (n.kind == NodeKind.Dir || n.isViewable()) DropdownMenuItem(text = { Text(stringResource(R.string.preview)) }, onClick = onPreview)
        DropdownMenuItem(text = { Text(stringResource(R.string.details)) }, onClick = onDetails)
        DropdownMenuItem(text = { Text(stringResource(R.string.version_history)) }, onClick = onVersions)
        DropdownMenuItem(text = { Text(stringResource(R.string.rename)) }, onClick = onRename)
        DropdownMenuItem(text = { Text(stringResource(R.string.move_to)) }, onClick = onMove)
        DropdownMenuItem(text = { Text(stringResource(R.string.export)) }, onClick = onExport)
        DropdownMenuItem(text = { Text(stringResource(R.string.delete), color = MaterialTheme.colorScheme.error) }, onClick = onDelete)
    }
}

@Composable
private fun NodeTypeIcon(n: Node, modifier: Modifier = Modifier.size(28.dp)) {
    val (icon, tint) = when {
        n.kind == NodeKind.Dir -> Icons.Rounded.Folder to MaterialTheme.colorScheme.primary
        n.isImage() -> Icons.Rounded.Image to Color(0xFF4F9CF9)
        n.isVideo() -> Icons.Rounded.Movie to Color(0xFFA78BFA)
        n.isAudio() -> Icons.Rounded.AudioFile to Color(0xFFF472B6)
        n.isPdf() -> Icons.Rounded.PictureAsPdf to Color(0xFFF87171)
        n.isText() -> Icons.Rounded.Description to Color(0xFF34D399)
        else -> Icons.AutoMirrored.Rounded.InsertDriveFile to MaterialTheme.colorScheme.onSurfaceVariant
    }
    Icon(icon, contentDescription = null, tint = tint, modifier = modifier)
}

@Composable
fun Thumb(n: Node, modifier: Modifier, scale: ContentScale = ContentScale.Crop, focused: Boolean = false) {
    Box(
        modifier.background(
            if (n.isVideo() && !n.has_thumb) {
                Brush.linearGradient(listOf(Color(0xFF1A2032), Color(0xFF0E121D)))
            } else {
                Brush.linearGradient(
                    listOf(
                        MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.7f),
                        MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.45f),
                    )
                )
            }
        ),
        contentAlignment = Alignment.Center,
    ) {
        if (n.kind == NodeKind.Dir) {
            NodeTypeIcon(n, Modifier.size(34.dp))
        } else if (n.has_thumb || n.isVideo() || (n.isImage() && n.size <= 32uL * 1024uL * 1024uL)) {
            androidx.compose.runtime.key(n.id, LocalWindow.current.readers.index.invalidations.collectAsState().value) {
                // An id survives content replacement. Dispose the old painter (and its status) on sync.
                var failure by remember(n.id) { mutableStateOf<Int?>(null) }
                var ready by remember(n.id) { mutableStateOf(false) }
                if (!ready && failure == null) {
                    NodeTypeIcon(n, Modifier.size(26.dp))
                }
                AsyncImage(
                    WindowImage(
                        LocalWindow.current.readers.index,
                        VaultImage(
                            id = n.id,
                            focused = focused && n.has_thumb,
                            isVideo = n.isVideo() && !n.has_thumb,
                            isImage = n.isImage() && !n.has_thumb,
                        ),
                    ),
                    if (ready) stringResource(R.string.thumbnail) else null,
                    Modifier.fillMaxSize(),
                    contentScale = scale,
                    onSuccess = { ready = true; failure = null },
                    onError = { failure = mediaError(it.result.throwable) },
                )
                failure?.let { NodeTypeIcon(n, Modifier.size(26.dp)) }
            }
        } else {
            NodeTypeIcon(n, Modifier.size(28.dp))
        }

        if (n.isVideo()) {
            Surface(
                shape = CircleShape,
                color = Color.Black.copy(alpha = 0.58f),
                modifier = Modifier.size(28.dp),
            ) {
                Box(contentAlignment = Alignment.Center) {
                    Icon(
                        Icons.Rounded.PlayArrow,
                        contentDescription = null,
                        tint = Color.White,
                        modifier = Modifier.size(18.dp),
                    )
                }
            }
        }
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun NodeRow(n: Node, onClick: () -> Unit, onLong: () -> Unit, selected: Boolean? = null) {
    Row(
        Modifier
            .fillMaxWidth()
            .combinedClickable(onClick = onClick, onLongClick = onLong)
            .then(if (selected == true) Modifier.background(MaterialTheme.colorScheme.secondaryContainer.copy(alpha = 0.65f)) else Modifier)
            .padding(horizontal = 14.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        if (selected != null) Checkbox(selected, { onClick() })
        Thumb(n, Modifier.size(54.dp).clip(RoundedCornerShape(12.dp)), focused = true)
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(
                n.display_name,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
                style = MaterialTheme.typography.bodyLarge.copy(fontWeight = FontWeight.Medium),
            )
            val meta = buildList {
                if (n.kind == NodeKind.File) add(formatBytes(n.size.toLong()))
                if (n.duration_ms > 0u) add(formatDuration(n.duration_ms.toLong()))
                add(formatDate(n.mtime_ms))
            }.joinToString(" · ")
            Text(meta, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            val badges = listOfNotNull(pinLabel(n), localLabel(n)).joinToString(" · ")
            if (badges.isNotEmpty()) {
                Text(badges, style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.primary)
            }
        }
        IconButton(onClick = onLong) {
            Icon(
                Icons.Rounded.MoreVert,
                contentDescription = null,
                tint = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            // Keep invisible text token so ParityUiTest `onAllNodesWithText("⋮")` matches in list mode.
            Text("⋮", Modifier.size(0.dp).alpha(0f))
        }
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun GridCell(n: Node, onClick: () -> Unit, onLong: () -> Unit, selected: Boolean? = null) {
    val isSelected = selected == true
    Card(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(14.dp))
            .then(
                if (isSelected) Modifier.border(2.dp, MaterialTheme.colorScheme.primary, RoundedCornerShape(14.dp))
                else Modifier
            )
            .combinedClickable(onClick = onClick, onLongClick = onLong),
        shape = RoundedCornerShape(14.dp),
        colors = CardDefaults.cardColors(
            containerColor = if (isSelected) MaterialTheme.colorScheme.secondaryContainer else MaterialTheme.colorScheme.surface,
        ),
        elevation = CardDefaults.cardElevation(defaultElevation = 1.dp),
    ) {
        Column {
            Box(Modifier.fillMaxWidth().aspectRatio(1.06f)) {
                Thumb(n, Modifier.fillMaxSize(), focused = true)
                if (selected != null) {
                    Checkbox(selected, { onClick() }, Modifier.align(Alignment.TopStart))
                } else if (n.kind == NodeKind.File) {
                    val ext = n.fileExtension().uppercase()
                    if (ext.isNotEmpty() && ext.length <= 5 && (n.isImage() || n.isVideo() || n.isPdf())) {
                        Surface(
                            modifier = Modifier.align(Alignment.TopStart).padding(6.dp),
                            shape = RoundedCornerShape(6.dp),
                            color = Color.Black.copy(alpha = 0.58f),
                        ) {
                            Text(
                                ext,
                                Modifier.padding(horizontal = 5.dp, vertical = 2.dp),
                                color = Color.White,
                                style = MaterialTheme.typography.labelSmall,
                            )
                        }
                    }
                }

                Row(
                    Modifier.align(Alignment.TopEnd).padding(6.dp),
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    if (n.pin != PinState.None) {
                        Surface(shape = CircleShape, color = Color.Black.copy(alpha = 0.55f), modifier = Modifier.size(22.dp)) {
                            Box(contentAlignment = Alignment.Center) {
                                Icon(Icons.Rounded.PushPin, contentDescription = null, tint = Color(0xFFFFB74D), modifier = Modifier.size(13.dp))
                            }
                        }
                    }
                    if (n.kind == NodeKind.File && n.local == LocalState.Full) {
                        Surface(shape = CircleShape, color = Color.Black.copy(alpha = 0.55f), modifier = Modifier.size(22.dp)) {
                            Box(contentAlignment = Alignment.Center) {
                                Icon(Icons.Rounded.CheckCircle, contentDescription = null, tint = Color(0xFF4ADE80), modifier = Modifier.size(13.dp))
                            }
                        }
                    }
                }

                if (n.isVideo() && n.duration_ms > 0u) {
                    Surface(
                        modifier = Modifier.align(Alignment.BottomEnd).padding(6.dp),
                        shape = RoundedCornerShape(6.dp),
                        color = Color.Black.copy(alpha = 0.68f),
                    ) {
                        Text(
                            formatDuration(n.duration_ms.toLong()),
                            Modifier.padding(horizontal = 6.dp, vertical = 2.dp),
                            color = Color.White,
                            style = MaterialTheme.typography.labelSmall,
                        )
                    }
                }
            }
            Column(Modifier.padding(horizontal = 10.dp, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(
                    n.display_name,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    style = MaterialTheme.typography.labelLarge,
                )
                Text(
                    if (n.kind == NodeKind.Dir) stringResource(R.string.kind_folder) else formatBytes(n.size.toLong()),
                    maxLines = 1,
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}
